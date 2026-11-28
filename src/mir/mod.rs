//! The Medium-level Intermediate Representation (MIR) is Ante's representation for code after
//! monomorphization/boxing occurs. After type-checking, ante will either implicitly box generics
//! (when running in debug mode) or monomorphize them away (when in release mode). Both of these
//! passes will output MIR, although the form will slightly differ. In general, MIR:
//! - Contains no generics. Generics are monomorphized away or replaced with opaque pointers
//! - Has no mutable variables (they are translated into values of a mutable reference type)
//! - Has explicit drops
//! - Makes all arguments explicit
//! - Replaces higher-level control-flow constructs with basic blocks and jumps.
//!
//! This file contains the various types which comprise the IR. See the submodules for the
//! passes that translate the cst to the IR.

use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use inc_complete::DbGet;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    cli::GenericsStrategy,
    incremental::{GetCrateGraph, GetItem, GetItemRaw, GetTypeBody, Parse, TypeCheck},
    iterator_extensions::mapvec,
    lexer::token::{F64, FloatKind, IntegerKind},
    mir::builder::build_initial_mir_with_shared_map,
    parser::{
        cst::Name,
        ids::{TopLevelId, TopLevelName},
    },
    vecmap::VecMap,
};

pub(crate) mod builder;
mod cfg;
mod display;
mod effects;
pub(crate) mod evidence;
pub(crate) mod existentialization;
mod inline;
mod lower_closures;
mod lower_evidence;
pub(crate) mod monomorphization;
mod remove_unreachable;
mod row_specialization;
mod tail_calls;
mod validation;

#[derive(Default)]
pub struct Mir {
    pub(crate) definitions: Definitions,

    /// Any extern symbols used but not defined in this [Mir]
    pub(crate) externals: FxHashMap<DefinitionId, Extern>,

    /// Effect op → position-within-effect mappings recovered from Handles removed by
    /// [crate::mir::effects::tail_resume_optimization], so [crate::mir::effects::effect_lowering]
    /// can still resolve `Perform`s that lived inside an optimized Handle's body.
    pub(crate) preserved_op_indices: FxHashMap<DefinitionId, u32>,
}

#[derive(Debug)]
pub struct Extern {
    pub(crate) name: Name,
    pub(crate) typ: Type,
}

pub(crate) type Definitions = FxHashMap<DefinitionId, Definition>;

impl Mir {
    pub fn extend(mut self, other: Mir) -> Mir {
        self.definitions.extend(other.definitions);
        self.externals.extend(other.externals);
        self.preserved_op_indices.extend(other.preserved_op_indices);
        self
    }

    fn get(&self, id: DefinitionId) -> Option<&Definition> {
        self.definitions.get(&id)
    }

    pub fn get_name(&self, id: DefinitionId) -> Option<&Name> {
        self.get(id).map(|def| &def.name).or_else(|| self.externals.get(&id).map(|ext| &ext.name))
    }

    /// Returns the type of the given value given that the value originates in the given [Definition].
    pub fn type_of_value(&self, value: &Value, definition: &Definition) -> Type {
        definition
            .try_type_of_value(value, &self.externals, &self.definitions)
            .unwrap_or_else(|| panic!("\n{self}\n\nNo type for {value} in definition {}", definition.id))
    }

    /// Remove any entries in `self.externals` which are also present in `self.definitions`
    pub fn remove_internal_externs(mut self) -> Self {
        self.externals.retain(|k, _| !self.definitions.contains_key(k));
        self
    }
}

/// Lower the whole program's generics away with the given strategy
pub(crate) fn lower_generics<Db>(compiler: &Db, strategy: crate::cli::GenericsStrategy) -> Mir
where
    Db: inc_complete::DbGet<crate::incremental::TypeCheck>
        + inc_complete::DbGet<crate::incremental::GetItem>
        + inc_complete::DbGet<crate::incremental::GetItemRaw>
        + inc_complete::DbGet<crate::incremental::GetTypeBody>
        + inc_complete::DbGet<crate::incremental::GetCrateGraph>
        + inc_complete::DbGet<crate::incremental::Parse>
        + inc_complete::DbGet<crate::incremental::TargetPointerSize>
        + inc_complete::DbGet<crate::incremental::OverflowChecks>
        + Sync,
{
    match strategy {
        crate::cli::GenericsStrategy::Mono => monomorphization::monomorphize(compiler),
        crate::cli::GenericsStrategy::Existential => existentialization::existentialize(compiler),
    }
}

/// Collect all items in the program.
/// This is discouraged since it limits parallelism but required for certain passes like
/// monomorphization which need access to the entire program.
pub(crate) fn collect_all_items<Db>(compiler: &Db) -> Vec<TopLevelId>
where
    Db: DbGet<GetCrateGraph> + DbGet<Parse>,
{
    let mut items = Vec::new();

    for crate_ in GetCrateGraph.get(compiler).values() {
        for file in crate_.source_files().values() {
            let parse = Parse(*file).get(compiler);
            for item in parse.cst.top_level_items.iter() {
                items.push(item.id);
            }
        }
    }
    items
}

/// The whole program's effect-lowered MIR, the input to both monomorphization and existentialization
pub(crate) fn build_effect_lowered_mir<Db>(compiler: &Db, generics: GenericsStrategy) -> Mir
where
    Db: DbGet<TypeCheck>
        + DbGet<GetItem>
        + DbGet<GetItemRaw>
        + DbGet<GetTypeBody>
        + DbGet<GetCrateGraph>
        + DbGet<Parse>
        + DbGet<crate::incremental::OverflowChecks>
        + Sync,
{
    collect_all_items(compiler)
        .into_par_iter()
        .flat_map(|item| build_initial_mir_with_shared_map(compiler, item))
        .fold(Mir::default, Mir::extend)
        .reduce(Mir::default, Mir::extend)
        .remove_internal_externs()
        .remove_unreachable_functions()
        .inline_higher_order_functions()
        .optimize_local_handlers()
        .specialize_handle_lambdas()
        .optimize_and_lower_effects(generics == GenericsStrategy::Existential)
        .inline_small_functions()
}

impl std::ops::Index<DefinitionId> for Mir {
    type Output = Definition;

    fn index(&self, index: DefinitionId) -> &Self::Output {
        &self.definitions[&index]
    }
}

/// A Definition may be a function or global. Globals are represented
/// as single blocks with no parameters to account for them needing to
/// construct tuples which are instructions in this IR. Additionally, the
/// terminator of a global's block is always `Result`.
#[derive(Clone)]
pub struct Definition {
    pub(crate) name: Name,

    /// The unique DefinitionId identifying this function
    pub(crate) id: DefinitionId,

    /// The number of generic type arguments of this definition
    pub(crate) generic_count: u32,

    /// The type of this Definition.
    pub(crate) typ: Type,

    /// A function's blocks are always non-empty, consisting of at least an entry
    /// block with `BlockId(0)`
    pub(crate) blocks: VecMap<BlockId, Block>,

    /// Each instruction in the function, in no particular order.
    /// `Function::blocks` contains the logical order of each instruction. This
    /// field is for storing instruction data itself so instructions may be assigned
    /// unique IDs within a function.
    pub(crate) instructions: VecMap<InstructionId, Instruction>,

    /// The result type of each instruction in this function
    instruction_result_types: VecMap<InstructionId, Type>,
}

impl Definition {
    fn new(name: Name, id: DefinitionId, generic_count: u32, typ: Type) -> Definition {
        let mut blocks = VecMap::default();
        let entry = blocks.push(Block::new(Vec::new()));
        assert_eq!(entry, BlockId::ENTRY_BLOCK);

        Definition {
            name,
            id,
            blocks,
            typ,
            generic_count,
            instructions: VecMap::default(),
            instruction_result_types: VecMap::default(),
        }
    }

    /// True if this [Definition] is a global value rather than a function.
    /// Note that this includes globals whose types are functions.
    pub fn is_global(&self) -> bool {
        self.blocks.len() == 1 && matches!(&self.entry_block().terminator, Some(TerminatorInstruction::Result(_)))
    }

    /// Clone this definition but with a new id
    fn clone_with_id(&self, new_id: DefinitionId) -> Self {
        let mut clone = self.clone();
        clone.id = new_id;
        clone
    }

    /// Invoke `f` once for each [DefinitionId] this definition references
    pub fn for_each_referenced_definition(&self, mut f: impl FnMut(DefinitionId)) {
        self.for_each_used_value(|value| {
            if let Value::Definition(id) = value {
                f(*id);
            }
        });
        for instruction in self.instructions.values() {
            match instruction {
                Instruction::Instantiate(id, _) | Instruction::GlobalAddress(id) => f(*id),
                Instruction::Perform { effect_op, .. } => f(*effect_op),
                Instruction::Handle { cases, .. } => {
                    for case in cases {
                        f(case.effect_op);
                    }
                },
                _ => (),
            }
        }
    }

    /// The definition `value` refers to, with the bindings of its [Instruction::Instantiate] if any
    pub fn definition_of(&self, value: Value) -> Option<(DefinitionId, Option<Arc<GenericBindings>>)> {
        match self.follow_ids(value) {
            Value::Definition(id) => Some((id, None)),
            Value::InstructionResult(id) => match &self.instructions[id] {
                Instruction::Instantiate(id, bindings) => Some((*id, Some(bindings.clone()))),
                _ => None,
            },
            _ => None,
        }
    }

    /// The function of field `index` of this global, if it is a constant tuple and the field is a
    /// known function, such as the method of a trait impl. If the field is a closure, the closure's
    /// environment is returned as well.
    pub fn constant_function_field(&self, index: u32) -> Option<(Value, Option<ConstantEnvironment>)> {
        let Some(TerminatorInstruction::Result(result)) = &self.entry_block().terminator else { return None };
        let Value::InstructionResult(result) = self.follow_ids(*result) else { return None };
        let Instruction::MakeTuple(fields) = &self.instructions[result] else { return None };
        let field = self.follow_ids(*fields.get(index as usize)?);
        if self.definition_of(field).is_some() {
            return Some((field, None));
        }
        let Value::InstructionResult(field) = field else { return None };
        let Instruction::PackClosure { function, environment } = &self.instructions[field] else { return None };
        let environment = match self.follow_ids(*environment) {
            Value::InstructionResult(id) => match &self.instructions[id] {
                Instruction::Transmute(constant) if constant.is_constant() => {
                    ConstantEnvironment::Transmuted(*constant, id)
                },
                _ => ConstantEnvironment::Runtime,
            },
            constant if constant.is_constant() => ConstantEnvironment::Constant(constant),
            _ => ConstantEnvironment::Runtime,
        };
        Some((*function, Some(environment)))
    }

    /// Invoke `f` on each value used by an instruction or terminator of this definition
    pub fn for_each_used_value(&self, mut f: impl FnMut(&Value)) {
        self.instructions.values().for_each(|instruction| instruction.for_each_value(&mut f));
        for block in self.blocks.values() {
            block.terminator.iter().for_each(|terminator| terminator.for_each_value(&mut f));
        }
    }

    /// Invoke `f` mutably on each value used by an instruction or terminator of this definition
    pub fn for_each_used_value_mut(&mut self, mut f: impl FnMut(&mut Value)) {
        self.instructions.values_mut().for_each(|instruction| instruction.for_each_value_mut(&mut f));
        for block in self.blocks.values_mut() {
            block.terminator.iter_mut().for_each(|terminator| terminator.for_each_value_mut(&mut f));
        }
    }

    /// Follow `value` through any chain of [Instruction::Id]s
    pub fn follow_ids(&self, mut value: Value) -> Value {
        while let Value::InstructionResult(id) = value
            && let Instruction::Id(inner) = &self.instructions[id]
        {
            value = *inner;
        }
        value
    }

    pub fn entry_block(&self) -> &Block {
        &self.blocks[BlockId::ENTRY_BLOCK]
    }

    pub fn parameters(&self) -> impl Iterator<Item = (Value, &Type)> {
        let entry = self.entry_block();
        entry.parameter_types.iter().enumerate().map(|(i, typ)| (Value::Parameter(BlockId::ENTRY_BLOCK, i as u32), typ))
    }

    pub fn instruction_result_type(&self, id: InstructionId) -> &Type {
        &self.instruction_result_types[id]
    }

    /// The type of a value defined within this definition, `None` for constants and definitions
    pub fn local_value_type(&self, value: &Value) -> Option<&Type> {
        match value {
            Value::InstructionResult(id) => self.instruction_result_types.get(*id),
            Value::Parameter(block, index) => self.blocks.get(*block)?.parameter_types.get(*index as usize),
            _ => None,
        }
    }

    /// Invoke `f` on each type this definition's blocks and instructions carry, excluding its own [Definition::typ]
    pub fn for_each_type(&self, mut f: impl FnMut(&Type)) {
        for block in self.blocks.values() {
            block.parameter_types.iter().for_each(&mut f);
        }
        self.instruction_result_types.values().for_each(&mut f);
        for instruction in self.instructions.values() {
            instruction.for_each_type(&mut f);
        }
    }

    /// Same as [Self::for_each_type] but with mutable access to each type
    pub fn for_each_type_mut(&mut self, mut f: impl FnMut(&mut Type)) {
        for block in self.blocks.values_mut() {
            block.parameter_types.iter_mut().for_each(&mut f);
        }
        self.instruction_result_types.values_mut().for_each(&mut f);
        for instruction in self.instructions.values_mut() {
            instruction.for_each_type_mut(&mut f);
        }
    }

    pub fn type_of_value(
        &self, value: &Value, externals: &FxHashMap<DefinitionId, Extern>,
        definitions: &FxHashMap<DefinitionId, Definition>,
    ) -> Type {
        self.try_type_of_value(value, externals, definitions)
            .unwrap_or_else(|| panic!("\n{}\nexterns = {externals:?}\n\nNo type for {value}", self.display(None)))
    }

    fn try_type_of_value(
        &self, value: &Value, externals: &FxHashMap<DefinitionId, Extern>,
        definitions: &FxHashMap<DefinitionId, Definition>,
    ) -> Option<Type> {
        Some(match value {
            Value::Error => Type::ERROR,
            Value::Unit => Type::UNIT,
            Value::Bool(_) => Type::BOOL,
            Value::Char(_) => Type::CHAR,
            Value::Integer(constant) => Type::int(constant.kind()),
            Value::Float(constant) => Type::float(constant.kind()),
            Value::InstructionResult(id) => self.instruction_result_types[*id].clone(),
            // Out-of-bounds parameters are errors: a lambda body may reference a captured outer
            // parameter that was not declared as a block parameter before closure conversion.
            Value::Parameter(..) => self.local_value_type(value).cloned().unwrap_or(Type::ERROR),
            Value::Definition(definition_id) => {
                if let Some(definition) = definitions.get(definition_id) {
                    definition.typ.clone()
                } else if let Some(external) = externals.get(definition_id) {
                    external.typ.clone()
                } else if *definition_id == self.id {
                    self.typ.clone()
                } else {
                    return None;
                }
            },
        })
    }

    /// Returns a topological sort of the blocks in this function.
    /// This ordering is beneficial to consumers as it will ensure
    /// all values are defined before they are used when iterating
    /// blocks in this order.
    ///
    /// Note that in the presense of loops a strict topological ordering is typically undefined.
    /// In this case, loop blocks will be ordered before blocks after the loop.
    pub fn topological_sort(&self) -> Vec<BlockId> {
        let mut stack = vec![BlockId::ENTRY_BLOCK];

        let mut order = Vec::new();
        let mut visited = FxHashSet::<BlockId>::default();
        let mut merge_points = Vec::<(BlockId, Vec<BlockId>)>::new();

        while let Some(block) = stack.pop() {
            // Place `else` branches before branch ends and keep loop bodies before their ends.
            if merge_points.last().is_some_and(|(merge, _)| *merge == block) {
                let remaining_branch_blocks = &merge_points.last().unwrap().1;
                if !remaining_branch_blocks.iter().all(|remaining| visited.contains(remaining)) {
                    continue;
                }
                merge_points.pop();
            }

            if !visited.insert(block) {
                continue;
            }

            order.push(block);

            match &self.blocks[block].terminator {
                Some(TerminatorInstruction::Jmp((target, _))) => {
                    stack.push(*target);
                },
                Some(TerminatorInstruction::If { condition: _, then, else_, end }) => {
                    stack.push(*end);
                    stack.push(else_.0);
                    stack.push(then.0);
                    if else_.0 != *end {
                        merge_points.push((*end, vec![else_.0]));
                    }
                },
                Some(TerminatorInstruction::Switch { int_value: _, cases, else_, end }) => {
                    let mut blocks = Vec::with_capacity(cases.len() + 1);
                    stack.push(*end);
                    stack.push(else_.0);
                    blocks.push(else_.0);
                    for (_, case) in cases.iter().rev() {
                        stack.push(case.0);
                        blocks.push(case.0);
                    }
                    merge_points.push((*end, blocks));
                },
                Some(TerminatorInstruction::Unreachable) => (),
                Some(TerminatorInstruction::Return(_)) => (),
                Some(TerminatorInstruction::Result(_)) => (),
                None => unreachable!("Function::topological_sort: block {block} has no terminator"),
            }
        }

        assert_eq!(merge_points, Vec::new());
        assert_eq!(visited.len(), self.blocks.len());
        order
    }

    /// True if this function is not generic over any type variables
    fn is_monomorphic(&self) -> bool {
        self.generic_count == 0
    }

    /// Each generic definition this definition refers to without an `Instantiate`. A bare
    /// `Value::Definition(g)` of a generic `g` within a generic definition implicitly instantiates
    /// `g` with this definition's own generics, see [inline::copy_body].
    pub(crate) fn implicit_instantiations(&self, definitions: &Definitions) -> Vec<DefinitionId> {
        let mut targets = Vec::new();
        self.for_each_used_value(|value| {
            if let Value::Definition(id) = value
                && is_generic(definitions, id)
                && !targets.contains(id)
            {
                targets.push(*id);
            }
        });
        targets
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId(u32);

impl BlockId {
    pub const ENTRY_BLOCK: BlockId = BlockId(0);
}

impl From<BlockId> for usize {
    fn from(value: BlockId) -> usize {
        value.0 as usize
    }
}

impl From<usize> for BlockId {
    fn from(value: usize) -> Self {
        Self(value as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstructionId(u32);

impl From<InstructionId> for usize {
    fn from(value: InstructionId) -> usize {
        value.0 as usize
    }
}

impl From<usize> for InstructionId {
    fn from(value: usize) -> Self {
        Self(value as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Value {
    Error,
    Unit,
    Bool(bool),
    Char(char),
    Integer(IntConstant),
    Float(FloatConstant),

    /// Each Instruction defines exactly 1 Value
    InstructionResult(InstructionId),

    /// The Nth parameter of the given block (starting from 0)
    /// If the block is the entry block, these are the function parameters
    Parameter(BlockId, u32),

    /// A global, often a function
    Definition(DefinitionId),
}

impl Value {
    pub(crate) fn is_constant(&self) -> bool {
        !matches!(self, Value::InstructionResult(_) | Value::Parameter(..) | Value::Definition(_) | Value::Error)
    }

    /// Returns a value representing a union's tag.
    /// This should always be of type [Type::tag_type()]
    pub fn tag_value(value: u8) -> Value {
        Value::Integer(IntConstant::U8(value))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DefinitionId(pub u32);

/// The alignment of every [Instruction::StackAllocBytes], enough for any type
pub(crate) const MAX_ALIGNMENT: u32 = 16;

/// DefinitionIds are assigned in monotonically increasing order. These IDs are nondeterministic in
/// practice due to this counter being used concurrently. As a result, anything using these ids
/// should not be used as the input or result of an incremental computation.
static NEXT_DEFINITION_ID: AtomicU32 = AtomicU32::new(0);

fn next_definition_id() -> DefinitionId {
    // Relaxed ordering since we only care the resulting id is unique
    DefinitionId(NEXT_DEFINITION_ID.fetch_add(1, Ordering::Relaxed))
}

/// Return the next definition id without incrementing it
fn peek_next_definition_id() -> u32 {
    NEXT_DEFINITION_ID.load(Ordering::Relaxed)
}

/// A basic block with linear control-flow until the terminator instruction which may branch.
#[derive(Clone)]
pub struct Block {
    pub parameter_types: Vec<Type>,
    pub instructions: Vec<InstructionId>,
    pub terminator: Option<TerminatorInstruction>,
}

impl Block {
    fn new(parameter_types: Vec<Type>) -> Block {
        Block { parameter_types, instructions: Default::default(), terminator: None }
    }

    pub fn parameters(&self, block_id: BlockId) -> impl ExactSizeIterator<Item = (Value, Type)> {
        self.parameter_types.iter().enumerate().map(move |(i, typ)| (Value::Parameter(block_id, i as u32), typ.clone()))
    }
}

/// Memory ordering for atomic operations
/// TODO: Use other variants besides SeqCst
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtomicOrdering {
    #[allow(dead_code)]
    Relaxed,
    #[allow(dead_code)]
    Acquire,
    #[allow(dead_code)]
    Release,
    #[allow(dead_code)]
    AcqRel,
    SeqCst,
}

/// The read-modify-write operation performed by [Instruction::AtomicRmw].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtomicRmwOp {
    Xchg,
    Add,
    Sub,
    And,
    Or,
    Xor,
}

#[derive(Debug, Clone)]
pub enum Instruction {
    Call {
        function: Value,
        arguments: Vec<Value>,
    },
    /// Similar to `Call` but expects a closure tuple of `(function, environment)`
    /// instead of a raw function value. The environment should not be added to the
    /// arguments but the function referred to should have an environment parameter.
    ///
    /// These instructions should be removed before codegen.
    CallClosure {
        closure: Value,
        arguments: Vec<Value>,
    },
    /// Transfers control to the handler for `effect_op` somewhere up the call stack.
    ///
    /// This instruction will later be removed by either the tail resume optimization pass
    /// (if its handler uses resume in a tail position) or the effect lowering pass otherwise.
    ///
    /// Currently unconstructed: ability-method calls are lowered directly to
    /// `IndexTuple cap op_index + CallClosure` at MIR build time, since the cap value
    /// (whether an ability impl or a handler-installed wrapper tuple) carries the operation
    /// closures. Kept here so the optimization passes' lowering for legacy Perform-shaped
    /// MIR continues to compile; can be removed when those passes are revisited.
    #[allow(dead_code)]
    Perform {
        effect_op: DefinitionId,
        arguments: Vec<Value>,
    },
    /// Run `body: fn () [env] -> r`. Any `Perform` instructions to an `effect_op` in this
    /// handle's cases will transfer control to that case.
    ///
    /// Each case contains a closure of type `fn (op_args...) (fn r -> r2) [env] -> r2` where the
    /// last function argument is the `resume` or continuation function.
    Handle {
        body: Value,
        cases: Vec<HandlerCase>,
    },
    /// Placeholder bound to the handler binding `h` inside a `handle` body lambda. Emitted by
    /// the MIR builder so the body can reference `h` without committing to a particular lowering
    /// strategy. The body's lowering pass is responsible for replacing each `Capability` with the
    /// appropriate value: [crate::mir::effect_lowering] expands it into a coroutine `user_data`
    /// fetch, and [crate::mir::tail_resume_optimization] rewrites it to `Id(cap)` where `cap` is
    /// a directly-built capability tuple. Must be removed before LLVM codegen.
    Capability,

    /// Retrieves the capability for `key`'s effect from the slot of `evidence` which comes after
    /// `prefix`. `prefix` is the evidence type of everything ahead of that slot. See [evidence].
    LookupEvidence {
        evidence: Value,
        key: EffectKey,
        prefix: Type,
    },

    /// Retrieves the evidence for the row generic of `evidence` which comes after `prefix`.
    /// `prefix` is the evidence type of everything ahead of that row generic.
    RestEvidence {
        evidence: Value,
        prefix: Type,
    },

    /// Creates evidence holding each item in order
    MakeEvidence(Vec<EvidenceItem>),

    /// Returns a closure value after packing the function with the given environment.
    /// This is equivalent to a `MakeTuple` instruction but is distinguished because the
    /// compiler will optimize closure values & calls into free functions, removing the
    /// environment after monomorphization.
    PackClosure {
        function: Value,
        environment: Value,
    },
    /// Returns the environment a closure value was packed with by [Instruction::PackClosure]
    ClosureEnvironment(Value),
    IndexTuple {
        tuple: Value,
        index: u32,
    },
    /// Embed an immutable byte array into the binary and return a [`Type::POINTER`] to it.
    /// Used for string literals.
    MakeBytes(Vec<u8>),
    MakeTuple(Vec<Value>),
    MakeArray(Vec<Value>),

    // TODO: Should we remove this in favor of StackAllocUninit + Store?
    StackAlloc {
        value: Value,
        /// True if this slot is never stored to afterward, meaning any read of it always yields
        /// `value`. This is the case for the slots of immutable bindings.
        immutable: bool,
    },
    StackAllocUninit(Type),

    /// Allocate a runtime number of bytes on the stack aligned to [MAX_ALIGNMENT], returning a `Pointer`
    StackAllocBytes(Value),

    /// A `Pointer` to immutable static storage holding the value of the global definition
    GlobalAddress(DefinitionId),

    /// Copy `size` bytes from `source` to `destination`, which must not partially overlap
    MemCopy {
        destination: Value,
        source: Value,
        size: Value,
    },

    /// A `Pointer` `offset` (a `Usz`) bytes past `pointer`
    PointerOffset {
        pointer: Value,
        offset: Value,
    },

    /// Heap-allocate and store a shared value, returning its pointer.
    AllocShared(Value),

    /// Store a value into a pointer location. Returns unit.
    Store {
        pointer: Value,
        value: Value,
    },

    /// Get a pointer to a field at `index` within the struct pointed to by `struct_ptr`.
    /// `struct_type` is the type of the struct being pointed to (needed for GEP codegen).
    /// Returns a `Pointer` to the field.
    GetFieldPtr {
        struct_ptr: Value,
        struct_type: Type,
        index: u32,
    },

    /// Reinterpret one value as another type.
    /// The destination type is given by the type of the resulting value.
    /// Requires the destination type's size to be less than or equal to the original type's size.
    Transmute(Value),

    /// Instantiate a polymorphic value with concrete types. The actual bindings are not given
    /// but can be found from the result type.
    Instantiate(DefinitionId, Arc<GenericBindings>),

    /// Returns the given value as-is. Used by monomorphization to replace `Instantiate` instructions.
    Id(Value),

    /// Returns the value of the given external symbol. Its type is given by the result type of
    /// this instruction. Note that "extern" here refers to an external definition such as the C
    /// function `puts` rather than a definition which is just excluded from the current Mir
    /// compilation unit.
    Extern(String),

    AddInt(Value, Value),
    OverflowingAddInt(Value, Value),
    /// Like [Instruction::AddInt] but exits the program on overflow
    TrappingAddInt(Value, Value),
    AddFloat(Value, Value),
    SubInt(Value, Value),
    OverflowingSubInt(Value, Value),
    TrappingSubInt(Value, Value),
    SubFloat(Value, Value),
    MulInt(Value, Value),
    OverflowingMulInt(Value, Value),
    TrappingMulInt(Value, Value),
    MulFloat(Value, Value),
    DivSigned(Value, Value),
    DivUnsigned(Value, Value),
    DivFloat(Value, Value),
    ModSigned(Value, Value),
    ModUnsigned(Value, Value),
    ModFloat(Value, Value),
    LessSigned(Value, Value),
    LessUnsigned(Value, Value),
    LessFloat(Value, Value),
    EqInt(Value, Value),
    EqFloat(Value, Value),

    BitwiseAnd(Value, Value),
    BitwiseOr(Value, Value),
    BitwiseXor(Value, Value),
    BitwiseNot(Value),
    BitwiseShl(Value, Value),
    BitwiseShr(Value, Value),

    SignExtend(Value),
    ZeroExtend(Value),
    SignedToFloat(Value),
    UnsignedToFloat(Value),
    FloatToSigned(Value),
    FloatToUnsigned(Value),
    FloatPromote(Value),
    FloatDemote(Value),

    Truncate(Value),
    Deref(Value),
    /// Static byte size of a type. Resolved to a `Usz` constant during monomorphization.
    SizeOf(Type),
    /// Static length of an array. Resolved to a `Usz` constant during monomorphization.
    ArrayLen(Type),

    /// Atomic load from `pointer`. The result type is the loaded value's type.
    AtomicLoad {
        pointer: Value,
        ordering: AtomicOrdering,
    },
    /// Atomic store of `value` into `pointer`. Returns unit.
    AtomicStore {
        pointer: Value,
        value: Value,
        ordering: AtomicOrdering,
    },
    /// Atomic read-modify-write. Returns the previous value.
    AtomicRmw {
        op: AtomicRmwOp,
        pointer: Value,
        value: Value,
        ordering: AtomicOrdering,
    },
    /// Atomic compare-and-exchange. Compares `pointer.*` with `expected` and on equality stores
    /// `desired`. Returns the previous value.
    AtomicCmpxchg {
        pointer: Value,
        expected: Value,
        desired: Value,
        success: AtomicOrdering,
        failure: AtomicOrdering,
    },

    /// `_setjmp(buffer): I32`: saves the current execution context into the given buffer.
    /// Returns 0 initially and nonzero when returning a second time via [Instruction::LongJmp].
    SetJmp(Value),

    /// Jump back to the [Instruction::SetJmp] which saved `buffer`, making it return 1. Any
    /// coroutines entered since then are torn down until `coroutine` is running again.
    /// `coroutine` is either the `SetJmp` coroutine or null if there was none.
    LongJmp {
        buffer: Value,
        coroutine: Value,
    },
}

/// The environment of a closure stored in a constant global, see [Definition::constant_function_field]
pub enum ConstantEnvironment {
    Constant(Value),
    /// A constant transmuted to the environment's type by the given instruction
    Transmuted(Value, InstructionId),
    /// Only known at runtime, so it must be read out of the function value
    Runtime,
}

/// A handler case attached to an [Instruction::Handle]. Maps an effect operation
/// (identified by its top-level [DefinitionId]) to the function that handles it.
#[derive(Debug, Clone)]
pub struct HandlerCase {
    pub effect_op: DefinitionId,
    pub handler: Value,
}

/// The shared body of [Instruction::for_each_type] and [Instruction::for_each_type_mut].
/// `$bindings` is used to access the bindings of an `Instantiate`.
macro_rules! for_each_instruction_type {
    ($self:expr, $f:ident, $iter:ident, $bindings:path) => {
        match $self {
            Instruction::StackAllocUninit(typ) | Instruction::SizeOf(typ) | Instruction::ArrayLen(typ) => $f(typ),
            Instruction::GetFieldPtr { struct_type, .. } => $f(struct_type),
            Instruction::Instantiate(_, bindings) => $bindings(bindings).$iter().for_each(&mut $f),
            Instruction::LookupEvidence { key, prefix, .. } => key.args.$iter().chain([prefix]).for_each($f),
            Instruction::RestEvidence { prefix, .. } => $f(prefix),
            Instruction::MakeEvidence(items) => {
                for item in items {
                    if let EvidenceItem::Capability(key, _) = item {
                        key.args.$iter().for_each(&mut $f);
                    }
                }
            },
            _ => (),
        }
    };
}

/// Visits each operand of an instruction, by reference or mutable reference
macro_rules! for_each_instruction_value {
    ($self:expr, $f:expr, $iter:ident $(, $mut:tt)?) => {{
        let mut f = $f;
        let mut two = |a, b| {
            f(a);
            f(b);
        };
        match $self {
            Instruction::Call { function, arguments } => {
                f(function);
                arguments.$iter().for_each(f);
            },
            Instruction::CallClosure { closure: function, arguments } => {
                f(function);
                arguments.$iter().for_each(f);
            },
            Instruction::Perform { effect_op: _, arguments } => arguments.$iter().for_each(f),
            Instruction::Handle { body, cases } => {
                f(body);
                for case in cases {
                    f(& $($mut)? case.handler);
                }
            },
            Instruction::Capability => (),
            Instruction::LookupEvidence { evidence, .. } | Instruction::RestEvidence { evidence, .. } => f(evidence),
            Instruction::MakeEvidence(items) => items.$iter().for_each(|item| match item {
                EvidenceItem::Capability(_, value) | EvidenceItem::Splice(value) => f(value),
            }),
            Instruction::PackClosure { function, environment } => two(function, environment),
            Instruction::ClosureEnvironment(closure) => f(closure),
            Instruction::IndexTuple { tuple, index: _ } => f(tuple),
            Instruction::MakeBytes(_) => (),
            Instruction::MakeTuple(elements) => elements.$iter().for_each(f),
            Instruction::MakeArray(elements) => elements.$iter().for_each(f),
            Instruction::StackAlloc { value, .. } => f(value),
            Instruction::StackAllocUninit(_) => (),
            Instruction::StackAllocBytes(size) => f(size),
            Instruction::GlobalAddress(_) => (),
            Instruction::MemCopy { destination, source, size } => {
                f(destination);
                f(source);
                f(size);
            },
            Instruction::PointerOffset { pointer, offset } => two(pointer, offset),
            Instruction::AllocShared(value) => f(value),
            Instruction::Store { pointer, value } => two(pointer, value),
            Instruction::Transmute(value) => f(value),
            Instruction::Instantiate(_, _) => (),
            Instruction::Id(value) => f(value),
            Instruction::AddInt(a, b) => two(a, b),
            Instruction::OverflowingAddInt(a, b) => two(a, b),
            Instruction::TrappingAddInt(a, b) => two(a, b),
            Instruction::AddFloat(a, b) => two(a, b),
            Instruction::SubInt(a, b) => two(a, b),
            Instruction::OverflowingSubInt(a, b) => two(a, b),
            Instruction::TrappingSubInt(a, b) => two(a, b),
            Instruction::SubFloat(a, b) => two(a, b),
            Instruction::MulInt(a, b) => two(a, b),
            Instruction::OverflowingMulInt(a, b) => two(a, b),
            Instruction::TrappingMulInt(a, b) => two(a, b),
            Instruction::MulFloat(a, b) => two(a, b),
            Instruction::DivSigned(a, b) => two(a, b),
            Instruction::DivUnsigned(a, b) => two(a, b),
            Instruction::DivFloat(a, b) => two(a, b),
            Instruction::ModSigned(a, b) => two(a, b),
            Instruction::ModUnsigned(a, b) => two(a, b),
            Instruction::ModFloat(a, b) => two(a, b),
            Instruction::LessSigned(a, b) => two(a, b),
            Instruction::LessUnsigned(a, b) => two(a, b),
            Instruction::LessFloat(a, b) => two(a, b),
            Instruction::EqInt(a, b) => two(a, b),
            Instruction::EqFloat(a, b) => two(a, b),
            Instruction::BitwiseAnd(a, b) => two(a, b),
            Instruction::BitwiseOr(a, b) => two(a, b),
            Instruction::BitwiseXor(a, b) => two(a, b),
            Instruction::BitwiseNot(value) => f(value),
            Instruction::BitwiseShl(a, b) => two(a, b),
            Instruction::BitwiseShr(a, b) => two(a, b),
            Instruction::SignExtend(value) => f(value),
            Instruction::ZeroExtend(value) => f(value),
            Instruction::SignedToFloat(value) => f(value),
            Instruction::UnsignedToFloat(value) => f(value),
            Instruction::FloatToSigned(value) => f(value),
            Instruction::FloatToUnsigned(value) => f(value),
            Instruction::FloatPromote(value) => f(value),
            Instruction::FloatDemote(value) => f(value),
            Instruction::Truncate(value) => f(value),
            Instruction::Deref(value) => f(value),
            Instruction::SizeOf(_typ) => (),
            Instruction::ArrayLen(_typ) => (),
            Instruction::GetFieldPtr { struct_ptr, .. } => f(struct_ptr),
            Instruction::Extern(_) => (),
            Instruction::AtomicLoad { pointer, .. } => f(pointer),
            Instruction::AtomicStore { pointer, value, .. } => two(pointer, value),
            Instruction::AtomicRmw { pointer, value, .. } => two(pointer, value),
            Instruction::AtomicCmpxchg { pointer, expected, desired, .. } => {
                f(pointer);
                f(expected);
                f(desired);
            },
            Instruction::SetJmp(buffer) => f(buffer),
            Instruction::LongJmp { buffer, coroutine } => two(buffer, coroutine),
        }
    }};
}

impl Instruction {
    /// Creates a [Instruction::StackAlloc] which may be stored to afterward
    pub(crate) fn slot(value: Value) -> Instruction {
        Instruction::StackAlloc { value, immutable: false }
    }

    /// Creates a [Instruction::StackAlloc] which is never stored to afterward
    pub(crate) fn immutable_slot(value: Value) -> Instruction {
        Instruction::StackAlloc { value, immutable: true }
    }

    pub fn for_each_value(&self, f: impl FnMut(&Value)) {
        for_each_instruction_value!(self, f, iter)
    }

    pub fn for_each_value_mut(&mut self, f: impl FnMut(&mut Value)) {
        for_each_instruction_value!(self, f, iter_mut, mut)
    }

    /// Invoke `f` on each type this instruction carries, excluding its result type
    pub fn for_each_type(&self, mut f: impl FnMut(&Type)) {
        for_each_instruction_type!(self, f, iter, std::convert::identity)
    }

    /// Same as [Self::for_each_type] but with mutable access to each type
    pub fn for_each_type_mut(&mut self, mut f: impl FnMut(&mut Type)) {
        for_each_instruction_type!(self, f, iter_mut, Arc::make_mut)
    }
}

/// A [JmpTarget] is a block to jump to with arguments for that block.
/// A block's arguments is MIR's equivalent of PHI values in other SSA-based IRs.
type JmpTarget = (BlockId, Option<Value>);

#[derive(Clone)]
pub enum TerminatorInstruction {
    Jmp(JmpTarget),
    If {
        condition: Value,
        then: JmpTarget,
        else_: JmpTarget,
        /// The block expected to merge the then and else paths after the if
        end: BlockId,
    },
    Switch {
        int_value: Value,
        /// Each case's value is stored as raw bits, truncated to the width of `int_value`'s type
        cases: Vec<(/*tag_to_match*/ u64, JmpTarget)>,
        else_: JmpTarget,
        end: BlockId,
    },
    #[allow(unused)]
    Unreachable,
    Return(Value),

    /// Similar to `Return` but for non-function globals. Such globals do not correspond to an
    /// actual return instruction. Instead, they result in a value that is put into storage.
    Result(Value),
}

/// Visits each value a terminator passes on, by reference or mutable reference
macro_rules! for_each_terminator_value {
    ($self:expr, $f:expr $(, $mut:tt)?) => {{
        let mut f = $f;
        match $self {
            TerminatorInstruction::Jmp((_, Some(value))) => f(value),
            TerminatorInstruction::Jmp((_, None)) => (),
            TerminatorInstruction::If { condition, then, else_, end: _ } => {
                f(condition);
                if let Some(then) = & $($mut)? then.1 {
                    f(then);
                }
                if let Some(else_) = & $($mut)? else_.1 {
                    f(else_);
                }
            },
            TerminatorInstruction::Switch { int_value, cases, else_, end: _ } => {
                f(int_value);
                for (_, (_, case_value)) in cases {
                    if let Some(value) = case_value {
                        f(value);
                    }
                }
                if let Some(else_value) = & $($mut)? else_.1 {
                    f(else_value);
                }
            },
            TerminatorInstruction::Unreachable => (),
            TerminatorInstruction::Return(value) => f(value),
            TerminatorInstruction::Result(value) => f(value),
        }
    }};
}

impl TerminatorInstruction {
    fn jmp(target: BlockId, arg: Value) -> Self {
        TerminatorInstruction::Jmp((target, Some(arg)))
    }

    fn jmp_no_args(target: BlockId) -> Self {
        TerminatorInstruction::Jmp((target, None))
    }

    fn if_(condition: Value, then: BlockId, else_: BlockId, end: BlockId) -> Self {
        TerminatorInstruction::If { condition, then: (then, None), else_: (else_, None), end }
    }

    pub fn for_each_value(&self, f: impl FnMut(&Value)) {
        for_each_terminator_value!(self, f)
    }

    pub fn for_each_value_mut(&mut self, f: impl FnMut(&mut Value)) {
        for_each_terminator_value!(self, f, mut)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntConstant {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    Usz(usize),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    Isz(isize),
}

impl IntConstant {
    pub fn kind(self) -> IntegerKind {
        match self {
            IntConstant::U8(_) => IntegerKind::U8,
            IntConstant::U16(_) => IntegerKind::U16,
            IntConstant::U32(_) => IntegerKind::U32,
            IntConstant::U64(_) => IntegerKind::U64,
            IntConstant::Usz(_) => IntegerKind::Usz,
            IntConstant::I8(_) => IntegerKind::I8,
            IntConstant::I16(_) => IntegerKind::I16,
            IntConstant::I32(_) => IntegerKind::I32,
            IntConstant::I64(_) => IntegerKind::I64,
            IntConstant::Isz(_) => IntegerKind::Isz,
        }
    }

    /// Create a constant of the given kind from raw bits, truncating them to the kind's width
    pub(crate) fn from_bits(kind: IntegerKind, bits: u64) -> IntConstant {
        match kind {
            IntegerKind::U8 => IntConstant::U8(bits as u8),
            IntegerKind::U16 => IntConstant::U16(bits as u16),
            IntegerKind::U32 => IntConstant::U32(bits as u32),
            IntegerKind::U64 => IntConstant::U64(bits),
            IntegerKind::Usz => IntConstant::Usz(bits as usize),
            IntegerKind::I8 => IntConstant::I8(bits as i8),
            IntegerKind::I16 => IntConstant::I16(bits as i16),
            IntegerKind::I32 => IntConstant::I32(bits as i32),
            IntegerKind::I64 => IntConstant::I64(bits as i64),
            IntegerKind::Isz => IntConstant::Isz(bits as isize),
        }
    }

    /// Bitcast this value to a u64
    pub(crate) fn as_u64(&self) -> u64 {
        match self {
            IntConstant::U8(x) => *x as u64,
            IntConstant::U16(x) => *x as u64,
            IntConstant::U32(x) => *x as u64,
            IntConstant::U64(x) => *x,
            IntConstant::Usz(x) => *x as u64,
            IntConstant::I8(x) => *x as u64,
            IntConstant::I16(x) => *x as u64,
            IntConstant::I32(x) => *x as u64,
            IntConstant::I64(x) => *x as u64,
            IntConstant::Isz(x) => *x as u64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatConstant {
    F32(F64),
    F64(F64),
}

impl FloatConstant {
    fn kind(self) -> FloatKind {
        match self {
            FloatConstant::F32(_) => FloatKind::F32,
            FloatConstant::F64(_) => FloatKind::F64,
        }
    }
}

/// TODO: This is very similar to [crate::type_inference::types::Type] - do we really need both?
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Type {
    Primitive(PrimitiveType),
    Tuple(Arc<Vec<Type>>),
    Function(Arc<FunctionType>),

    /// A C-style union of the given types. Sum types are encoded as this + a tag.
    Union(Arc<Vec<Type>>),

    Array {
        length: Arc<Type>,
        element: Arc<Type>,
    },

    /// A type-level U32
    U32(u32),

    Generic(Generic),

    /// The evidence for an effect row: one capability for each effect in order, plus the evidence
    /// of each row generic. This is always kept canonical, see [evidence::normalize].
    /// [lower_evidence] lowers this to a tuple of capabilities once every row generic is
    /// substituted.
    Evidence(Arc<Vec<EvidenceEntry>>),
}

/// Identifies an effect within evidence by its definition and type arguments. Evidence may hold
/// several slots for the same effect, in which case they are distinguished by their order. See
/// [evidence].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectKey {
    pub effect: TopLevelName,
    pub args: Vec<Type>,
}

/// A single item given to an [Instruction::MakeEvidence]. Items are added to the resulting evidence
/// in order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EvidenceItem {
    /// The capability for this key's effect
    Capability(EffectKey, Value),
    /// Copies every slot of this evidence value into the new evidence
    Splice(Value),
}

/// One slot of an effect row's evidence, see [Type::Evidence]
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EvidenceEntry {
    Capability {
        key: EffectKey,
        capability: Type,
    },
    /// The evidence for a row generic. Once the generic is substituted, the evidence it is bound to
    /// is spliced in at this position.
    Rest {
        generic: Generic,
    },
}

impl Type {
    pub const ERROR: Type = Type::Primitive(PrimitiveType::Error);
    pub const UNIT: Type = Type::Primitive(PrimitiveType::Unit);
    pub const BOOL: Type = Type::Primitive(PrimitiveType::Bool);
    pub const POINTER: Type = Type::Primitive(PrimitiveType::Pointer);
    pub const CHAR: Type = Type::Primitive(PrimitiveType::Char);
    pub const NO_CLOSURE_ENV: Type = Type::Primitive(PrimitiveType::NoClosureEnv);

    pub fn int(kind: IntegerKind) -> Type {
        Type::Primitive(PrimitiveType::Int(kind))
    }

    pub fn float(kind: FloatKind) -> Type {
        Type::Primitive(PrimitiveType::Float(kind))
    }

    /// The type of a string: this needs to be updated whenever the repr of a string is changed in
    /// Std.String.
    pub fn string() -> Type {
        Type::Tuple(Arc::new(vec![
            Type::POINTER,
            Type::POINTER,
            Type::int(IntegerKind::U32),
            Type::int(IntegerKind::U32),
        ]))
    }

    pub fn generic(index: u32) -> Type {
        Type::Generic(Generic(index))
    }

    /// The type of a tagged-union's tag
    pub fn tag_type() -> Type {
        Type::int(IntegerKind::U8)
    }

    pub fn tuple(fields: Vec<Type>) -> Type {
        Type::Tuple(Arc::new(fields))
    }

    /// A function type without a closure environment
    pub fn function(parameters: Vec<Type>, return_type: Type) -> Type {
        Type::Function(Arc::new(FunctionType { parameters, environment: Type::NO_CLOSURE_ENV, return_type }))
    }

    /// Creates a canonical evidence type from the given entries. See [evidence::normalize].
    pub fn evidence(entries: Vec<EvidenceEntry>) -> Type {
        Type::Evidence(Arc::new(evidence::normalize(entries)))
    }

    /// Rebuilds evidence entries with `substitute` applied to each, splicing the evidence a
    /// [EvidenceEntry::Rest] generic maps to. `None` when `substitute` changed nothing.
    pub(crate) fn substitute_evidence(
        entries: &[EvidenceEntry], substitute: impl Fn(&Type) -> Option<Type>,
    ) -> Option<Type> {
        evidence::substitute(entries, substitute).map(|entries| Type::Evidence(Arc::new(entries)))
    }

    /// True if this is the evidence of one row generic and nothing else
    pub(crate) fn is_single_rest(&self) -> bool {
        matches!(self, Type::Evidence(entries) if entries.len() == 1 && entries[0].rest_generic().is_some())
    }

    /// The capabilities of fully substituted evidence, in canonical order
    pub(crate) fn evidence_capabilities(entries: &[EvidenceEntry]) -> impl Iterator<Item = (&EffectKey, &Type)> {
        entries.iter().map(|entry| match entry {
            EvidenceEntry::Capability { key, capability } => (key, capability),
            EvidenceEntry::Rest { generic } => panic!("evidence still holds the row generic {generic:?}"),
        })
    }

    pub fn union(variants: Vec<Type>) -> Type {
        Type::Union(Arc::new(variants))
    }

    pub fn array_with_length(length: Type, element: Type) -> Type {
        Type::Array { length: Arc::new(length), element: Arc::new(element) }
    }

    fn function_return_type(&self) -> Option<&Type> {
        match self {
            Type::Function(function) => Some(&function.return_type),
            _ => None,
        }
    }

    /// If this is a tagged-union type in the form `(tag, {union})`, return `{union}`
    /// otherwise return None.
    fn without_union_tag(&self) -> Option<Self> {
        match self {
            Type::Tuple(fields) if fields.len() == 2 => fields.get(1).cloned(),
            _ => None,
        }
    }

    /// Like `without_union_tag`, but first unwraps `common_field_count` leading hoisted fields.
    fn without_union_tag_hoisted(&self, common_field_count: usize) -> Option<Self> {
        if common_field_count == 0 {
            return self.without_union_tag();
        }
        match self {
            Type::Tuple(fields) if fields.len() > common_field_count => fields.last()?.without_union_tag(),
            _ => None,
        }
    }

    /// Substitute in the given generic arguments. Replacing each `Generic(i)` with `generic_args[i]`.
    fn substitute(&self, generic_args: &Vec<Type>) -> Type {
        match self {
            Type::Primitive(primitive) => Type::Primitive(*primitive),
            Type::Generic(generic) if (generic.0 as usize) < generic_args.len() => {
                generic_args[generic.0 as usize].clone()
            },
            Type::Generic(generic) => Type::Generic(*generic),
            Type::U32(n) => Type::U32(*n),
            Type::Tuple(elements) => Type::Tuple(Arc::new(mapvec(elements.iter(), |typ| typ.substitute(generic_args)))),
            Type::Function(function_type) => {
                let parameters = mapvec(&function_type.parameters, |typ| typ.substitute(generic_args));
                let environment = function_type.environment.substitute(generic_args);
                let return_type = function_type.return_type.substitute(generic_args);
                Type::Function(Arc::new(FunctionType { parameters, environment, return_type }))
            },
            Type::Union(variants) => Type::Union(Arc::new(mapvec(variants.iter(), |typ| typ.substitute(generic_args)))),
            Type::Array { length, element } => Type::Array {
                length: Arc::new(length.substitute(generic_args)),
                element: Arc::new(element.substitute(generic_args)),
            },
            Type::Evidence(entries) => Type::substitute_evidence(entries, |typ| Some(typ.substitute(generic_args)))
                .unwrap_or_else(|| self.clone()),
        }
    }

    /// [Type::substitute] the given bindings, if any
    fn substitute_optional(&self, bindings: Option<&GenericBindings>) -> Type {
        match bindings {
            Some(bindings) => self.substitute(bindings),
            None => self.clone(),
        }
    }

    /// True if this type mentions any generic, including the row generics of evidence
    fn contains_generics(&self) -> bool {
        match self {
            Type::Primitive(_) | Type::U32(_) => false,
            Type::Generic(_) => true,
            Type::Tuple(fields) | Type::Union(fields) => fields.iter().any(Type::contains_generics),
            Type::Function(function) => {
                function.parameters.iter().any(Type::contains_generics)
                    || function.environment.contains_generics()
                    || function.return_type.contains_generics()
            },
            Type::Array { length, element } => length.contains_generics() || element.contains_generics(),
            Type::Evidence(entries) => entries.iter().any(|entry| match entry {
                EvidenceEntry::Capability { key, capability } => {
                    key.args.iter().any(Type::contains_generics) || capability.contains_generics()
                },
                EvidenceEntry::Rest { .. } => true,
            }),
        }
    }

    /// Retrieves the size in bytes of this type as it sits in memory, including any
    /// trailing alignment padding (the equivalent of LLVM's `getTypeAllocSize`).
    /// Result depends on the target machine.
    ///
    /// Panics if there is a generic within this type.
    pub(crate) fn size_in_bytes(&self, ptr_size: u32) -> u32 {
        match self {
            Type::Primitive(primitive) => primitive.size_in_bytes(ptr_size),
            Type::Tuple(fields) => {
                let offsets = Type::field_offsets(fields, ptr_size);
                let end = offsets.last().zip(fields.last());
                let end = end.map_or(0, |(offset, field)| offset + field.size_in_bytes(ptr_size));
                let align = self.align_in_bytes(ptr_size).max(1);
                // empty tuples are emitted as one byte struct in C backend
                // so we clamp to 1 minimum to match
                end.next_multiple_of(align).max(1)
            },
            Type::Function(function) => match function.environment() {
                Some(environment) => {
                    let environment_offset = ptr_size.next_multiple_of(environment.align_in_bytes(ptr_size).max(1));
                    let end = environment_offset + environment.size_in_bytes(ptr_size);
                    end.next_multiple_of(self.align_in_bytes(ptr_size))
                },
                None => ptr_size,
            },
            // This is a raw union so the tag isn't counted here
            Type::Union(variants) => {
                let size = variants.iter().map(|typ| typ.size_in_bytes(ptr_size)).max().unwrap_or(0);
                size.next_multiple_of(self.align_in_bytes(ptr_size))
            },
            Type::Array { length, element } => {
                let length = match length.as_ref() {
                    Type::U32(n) => *n,
                    other => panic!("size_in_bytes called on Array with non-constant length: {other}"),
                };
                element.stride(ptr_size) * length
            },
            Type::U32(_) => 0,
            Type::Generic(_) => panic!("size_in_bytes called on Type::Generic"),
            Type::Evidence(_) => panic!("size_in_bytes called on Type::Evidence"),
        }
    }

    /// Natural alignment of this type in bytes (LLVM's `getABITypeAlignment`).
    /// For tuples this is the maximum alignment of any field. Panics on generics.
    pub(crate) fn align_in_bytes(&self, ptr_size: u32) -> u32 {
        match self {
            Type::Primitive(primitive) => primitive.size_in_bytes(ptr_size).max(1),
            Type::Tuple(fields) => fields.iter().map(|f| f.align_in_bytes(ptr_size)).max().unwrap_or(1),
            // A closure is its function pointer followed by its environment, see `lower_closures`
            Type::Function(function) => match function.environment() {
                Some(environment) => environment.align_in_bytes(ptr_size).max(ptr_size),
                None => ptr_size,
            },
            Type::Union(variants) => variants.iter().map(|v| v.align_in_bytes(ptr_size)).max().unwrap_or(1),
            Type::Array { length: _, element } => element.align_in_bytes(ptr_size),
            Type::U32(_) => 1,
            Type::Generic(_) => panic!("align_in_bytes called on Type::Generic"),
            Type::Evidence(_) => panic!("align_in_bytes called on Type::Evidence"),
        }
    }

    /// The offset of each field of a tuple
    pub(crate) fn field_offsets(fields: &[Type], ptr_size: u32) -> Vec<u32> {
        let mut offset = 0u32;
        mapvec(fields, |field| {
            let field_offset = offset.next_multiple_of(field.align_in_bytes(ptr_size).max(1));
            offset = field_offset + field.size_in_bytes(ptr_size);
            field_offset
        })
    }

    /// The distance between consecutive array elements of this type
    pub(crate) fn stride(&self, ptr_size: u32) -> u32 {
        self.size_in_bytes(ptr_size).next_multiple_of(self.align_in_bytes(ptr_size).max(1))
    }

    /// True if the underlying representation of this type can be treated as an integer,
    /// often for casting intrinsics.
    fn can_be_used_as_integer(&self) -> bool {
        matches!(self, Type::Primitive(PrimitiveType::Int(_) | PrimitiveType::Bool | PrimitiveType::Char))
    }

    fn is_int(&self) -> bool {
        matches!(self, Type::Primitive(PrimitiveType::Int(_)))
    }

    fn is_float(&self) -> bool {
        matches!(self, Type::Primitive(PrimitiveType::Float(_)))
    }

    fn is_unsigned_int(&self) -> bool {
        match self {
            Type::Primitive(PrimitiveType::Int(kind)) => !kind.is_signed(),
            _ => false,
        }
    }

    pub(crate) fn is_signed_int(&self) -> bool {
        match self {
            Type::Primitive(PrimitiveType::Int(kind)) => kind.is_signed(),
            _ => false,
        }
    }

    fn is_closure(&self) -> bool {
        match self {
            Type::Function(function) => function.is_closure(),
            _ => false,
        }
    }
}

/// Generics are represented as their index into their function's generic_count
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Generic(u32);

/// Each nth item in the bindings Vec corresponds to the nth generic of a definition.
pub(crate) type GenericBindings = Vec<Type>;

/// `[Generic(0), Generic(1), ..., Generic(N-1)]`. Used inside generated
/// definitions whose `generic_count == N` to forward identity bindings to
/// other generated defs that share the same generics.
pub(crate) fn identity_bindings(generic_count: u32) -> Option<Arc<GenericBindings>> {
    let bindings = mapvec(0..generic_count, Type::generic);
    (!bindings.is_empty()).then(|| Arc::new(bindings))
}

/// True if `bindings` binds each generic to itself
pub(crate) fn are_identity_bindings(bindings: &GenericBindings) -> bool {
    bindings.iter().enumerate().all(|(index, binding)| *binding == Type::generic(index as u32))
}

/// True if `id` is a definition with generics of its own
pub(crate) fn is_generic(definitions: &Definitions, id: &DefinitionId) -> bool {
    definitions.get(id).is_some_and(|definition| !definition.is_monomorphic())
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PrimitiveType {
    Error,
    Unit,
    Bool,
    /// An opaque pointer type
    Pointer,
    Char,
    Int(IntegerKind),
    Float(FloatKind),
    NoClosureEnv,
}

impl PrimitiveType {
    fn size_in_bytes(self, ptr_size: u32) -> u32 {
        match self {
            PrimitiveType::Error | PrimitiveType::NoClosureEnv => 0,
            PrimitiveType::Unit => 1,
            PrimitiveType::Bool => 1,
            PrimitiveType::Pointer => ptr_size,
            PrimitiveType::Char => 1,
            PrimitiveType::Int(kind) => kind.size_in_bytes(ptr_size),
            PrimitiveType::Float(kind) => kind.size_in_bytes(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FunctionType {
    pub parameters: Vec<Type>,

    /// If this is anything other than Type::NO_CLOSURE_ENV, then this function is a closure
    pub environment: Type,
    pub return_type: Type,
}

impl FunctionType {
    pub fn is_closure(&self) -> bool {
        !matches!(self.environment, Type::NO_CLOSURE_ENV)
    }

    /// Returns `Some(env)` if the environment is not `Type::NO_CLOSURE_ENV`,
    /// otherwise returns `None`
    pub fn environment(&self) -> Option<&Type> {
        match &self.environment {
            Type::Primitive(PrimitiveType::NoClosureEnv) => None,
            other => Some(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, sync::Arc};

    use crate::mir::{
        Block, BlockId, Definition, Definitions, Instruction, TerminatorInstruction, Type, Value, inline,
        next_definition_id,
    };

    /// Create an empty function for testing
    fn make_function() -> Definition {
        Definition::new(Arc::new(String::new()), next_definition_id(), 0, Type::ERROR)
    }

    #[test]
    fn instantiating_makes_implicit_instantiations_explicit() {
        let target = Definition::new(Arc::new("target".to_string()), next_definition_id(), 1, Type::ERROR);
        let mut referrer = Definition::new(Arc::new("referrer".to_string()), next_definition_id(), 1, Type::ERROR);
        let entry = BlockId::ENTRY_BLOCK;
        referrer.push_instruction_in(entry, Instruction::Id(Value::Definition(target.id)), Type::ERROR);
        referrer.blocks[entry].terminator = Some(TerminatorInstruction::Return(Value::Unit));

        let mut definitions = Definitions::default();
        definitions.insert(target.id, target);
        let bindings = Arc::new(vec![Type::UNIT]);
        let substitution = inline::Substitution { bindings: &bindings, definitions: &definitions };
        let instance = inline::instantiate(Cow::Borrowed(&referrer), next_definition_id(), substitution, 0);

        // The referrer's own generics are substituted into its reference to `target`
        let instantiated = instance.block_instructions().find_map(|id| match &instance.instructions[id] {
            Instruction::Instantiate(_, bindings) => Some(bindings.clone()),
            _ => None,
        });
        assert_eq!(instantiated.as_deref(), Some(&vec![Type::UNIT]));
    }

    #[test]
    fn topological_sort_if_else() {
        // b0(v0):
        //   if false then b1 else b2 end b3
        // b1():
        //   jmp b3
        // b2():
        //   jmp b3()
        // b3():
        //   return
        let mut function = make_function();

        let b0 = BlockId::ENTRY_BLOCK;
        let b1 = function.blocks.push(Block::new(Vec::new()));
        let b2 = function.blocks.push(Block::new(Vec::new()));
        let b3 = function.blocks.push(Block::new(Vec::new()));

        function.blocks[b0].terminator = Some(TerminatorInstruction::If {
            condition: Value::Bool(false),
            then: (b1, None),
            else_: (b2, None),
            end: b3,
        });

        function.blocks[b1].terminator = Some(TerminatorInstruction::jmp_no_args(b3));
        function.blocks[b2].terminator = Some(TerminatorInstruction::jmp_no_args(b3));
        function.blocks[b3].terminator = Some(TerminatorInstruction::Return(Value::Unit));

        let order = function.topological_sort();
        assert_eq!(order, vec![b0, b1, b2, b3]);
    }

    #[test]
    fn topological_sort_if() {
        // b0(v0):
        //   if false then b1 else b2 end b2
        // b1():
        //   jmp b2
        // b2():
        //   return
        let mut function = make_function();

        let b0 = BlockId::ENTRY_BLOCK;
        let b1 = function.blocks.push(Block::new(Vec::new()));
        let b2 = function.blocks.push(Block::new(Vec::new()));

        function.blocks[b0].terminator = Some(TerminatorInstruction::If {
            condition: Value::Bool(false),
            then: (b1, None),
            else_: (b2, None),
            end: b2,
        });

        function.blocks[b1].terminator = Some(TerminatorInstruction::jmp_no_args(b2));
        function.blocks[b2].terminator = Some(TerminatorInstruction::Return(Value::Unit));

        let order = function.topological_sort();
        assert_eq!(order, vec![b0, b1, b2]);
    }

    #[test]
    fn topological_sort_nested_if_else() {
        // b0(v0):
        //   if false then b1 else b2 end b3
        // b1():
        //   if false then b4 else b5 end b6
        // b2():
        //   if false then b7 else b8 end b9
        // b3():
        //   return
        // b4():
        //   jmp b6()
        // b5():
        //   jmp b6()
        // b6():
        //   jmp b3()
        // b7():
        //   jmp b9()
        // b8():
        //   jmp b9()
        // b9():
        //   jmp b3()
        let mut function = make_function();

        let b0 = BlockId::ENTRY_BLOCK;
        let b1 = function.blocks.push(Block::new(Vec::new()));
        let b2 = function.blocks.push(Block::new(Vec::new()));
        let b3 = function.blocks.push(Block::new(Vec::new()));
        let b4 = function.blocks.push(Block::new(Vec::new()));
        let b5 = function.blocks.push(Block::new(Vec::new()));
        let b6 = function.blocks.push(Block::new(Vec::new()));
        let b7 = function.blocks.push(Block::new(Vec::new()));
        let b8 = function.blocks.push(Block::new(Vec::new()));
        let b9 = function.blocks.push(Block::new(Vec::new()));

        function.blocks[b0].terminator = Some(TerminatorInstruction::If {
            condition: Value::Bool(false),
            then: (b1, None),
            else_: (b2, None),
            end: b3,
        });

        function.blocks[b1].terminator = Some(TerminatorInstruction::If {
            condition: Value::Bool(false),
            then: (b4, None),
            else_: (b5, None),
            end: b6,
        });

        function.blocks[b2].terminator = Some(TerminatorInstruction::If {
            condition: Value::Bool(false),
            then: (b7, None),
            else_: (b8, None),
            end: b9,
        });

        function.blocks[b3].terminator = Some(TerminatorInstruction::Return(Value::Unit));
        function.blocks[b4].terminator = Some(TerminatorInstruction::jmp_no_args(b6));
        function.blocks[b5].terminator = Some(TerminatorInstruction::jmp_no_args(b6));
        function.blocks[b6].terminator = Some(TerminatorInstruction::jmp_no_args(b3));
        function.blocks[b7].terminator = Some(TerminatorInstruction::jmp_no_args(b9));
        function.blocks[b8].terminator = Some(TerminatorInstruction::jmp_no_args(b9));
        function.blocks[b9].terminator = Some(TerminatorInstruction::jmp_no_args(b3));

        let order = function.topological_sort();
        assert_eq!(order, vec![b0, b1, b4, b5, b6, b2, b7, b8, b9, b3]);
    }

    #[test]
    fn topological_sort_switch() {
        // b0(v0):
        //   switch ()
        //   | 0 -> b1
        //   | 1 -> b2
        //   | 2 -> b3
        //   | _ -> b4
        //   end b5
        // b1():
        //   jmp b5
        // b2():
        //   jmp b5
        // b3():
        //   jmp b6   // b3 has an extra block
        // b4():
        //   jmp b5
        // b5():
        //   return
        // b6():
        //   jmp b5
        let mut function = make_function();

        let b0 = BlockId::ENTRY_BLOCK;
        let b1 = function.blocks.push(Block::new(Vec::new()));
        let b2 = function.blocks.push(Block::new(Vec::new()));
        let b3 = function.blocks.push(Block::new(Vec::new()));
        let b4 = function.blocks.push(Block::new(Vec::new()));
        let b5 = function.blocks.push(Block::new(Vec::new()));
        let b6 = function.blocks.push(Block::new(Vec::new()));

        function.blocks[b0].terminator = Some(TerminatorInstruction::Switch {
            int_value: Value::Unit,
            cases: vec![(0, (b1, None)), (1, (b2, None)), (2, (b3, None))],
            else_: (b4, None),
            end: b5,
        });

        function.blocks[b1].terminator = Some(TerminatorInstruction::jmp_no_args(b5));
        function.blocks[b2].terminator = Some(TerminatorInstruction::jmp_no_args(b5));
        function.blocks[b3].terminator = Some(TerminatorInstruction::jmp_no_args(b6));
        function.blocks[b4].terminator = Some(TerminatorInstruction::jmp_no_args(b5));
        function.blocks[b5].terminator = Some(TerminatorInstruction::Return(Value::Unit));
        function.blocks[b6].terminator = Some(TerminatorInstruction::jmp_no_args(b5));

        let order = function.topological_sort();
        assert_eq!(order, vec![b0, b1, b2, b3, b6, b4, b5]);
    }
}
