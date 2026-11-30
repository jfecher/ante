//! Translates a single top-level item into MIR, in parallel with other items. See [super] for MIR itself.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock},
};

use dashmap::DashMap;
use inc_complete::DbGet;
use rustc_hash::FxHashMap;

use crate::{
    incremental::{GetItem, GetItemRaw, GetTypeBody, OverflowChecks, RawItem, TypeCheck},
    iterator_extensions::mapvec,
    lexer::token::{FloatKind, Integer, IntegerKind},
    mir::{
        Block, BlockId, Definition, DefinitionId, EffectKey, EvidenceEntry, EvidenceItem, FloatConstant, FunctionType,
        Generic, GenericBindings, Instruction, IntConstant, Mir, PrimitiveType, TerminatorInstruction, Type, Value,
        evidence, next_definition_id,
    },
    name_resolution::Origin,
    parser::{
        cst::{self, Literal, Name, SequenceItem},
        get_item::TraitDefinition,
        ids::{ExprId, NameId, PathId, PatternId, TopLevelId, TopLevelName},
    },
    type_inference::{
        self,
        dependency_graph::TypeCheckResult,
        dictionary_coercions::{CoercionSource, DictionaryCoercion, MemberCoercion},
        fresh_expr::{BuiltinDictionary, DropSlot, ExtendedTopLevelContext},
        patterns::{Case, Constructor, DecisionTree},
        types::Type as TCType,
    },
};

mod intrinsics;
mod types;

use types::Effects;

/// A key for a definition which may be referenced from multiple top-level items
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DefinitionKey {
    Name(TopLevelName),

    /// The method at the given field index of the given impl's dictionary. These are referred to
    /// outside of the impl when adapting a dictionary to wider effects.
    ImplMethod(TopLevelName, u32),

    /// The entry point of the program. Usually `Std.Prelude.run_main`.
    EntryPoint(TopLevelName),
}

/// The name of each program entry point
pub(crate) const ENTRY_POINT_NAME: &str = "$pre_main";

/// Maps each [DefinitionKey] to a unique DefinitionId
pub(crate) type SharedIdsMap = DashMap<DefinitionKey, DefinitionId>;

/// Shared between concurrent calls of [build_initial_mir].
static NAME_IDS: LazyLock<SharedIdsMap> = LazyLock::new(DashMap::new);

/// Look up the MIR function for the entry point of the program whose `main` function is `main`
pub(crate) fn lookup_entry_point_id(main: &TopLevelName) -> Option<DefinitionId> {
    NAME_IDS.get(&DefinitionKey::EntryPoint(*main)).map(|entry| *entry.value())
}

/// Builds the MIR with the default shared global [SharedIdsMap].
pub(crate) fn build_initial_mir_with_shared_map<T>(compiler: &T, item_id: TopLevelId) -> Option<Mir>
where
    T: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<OverflowChecks>,
{
    build_initial_mir(compiler, &NAME_IDS, item_id)
}

/// Convert the given item to an initial MIR representation. This may be done in parallel with all
/// other items in the program.
///
/// The initial MIR representation has no special handling of generics and requires another pass
/// afterward to reshape them into something the runtime can handle. Examples include either
/// monomorphization to specialize generics out of the code or an existential generics approach
/// which will pass around unsized values by reference.
pub(crate) fn build_initial_mir<T>(compiler: &T, ids: &SharedIdsMap, item_id: TopLevelId) -> Option<Mir>
where
    T: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<OverflowChecks>,
{
    let types = TypeCheck(item_id).get(compiler);
    let (item, _) = GetItem(item_id).get(compiler);
    let mut context = Context::new(compiler, &types, item_id, ids, OverflowChecks.get(compiler));

    match &item.kind {
        cst::TopLevelItemKind::Definition(definition) => {
            match definition.impl_info.as_deref().filter(|impl_info| context.impl_trait(impl_info).is_some()) {
                Some(impl_info) => context.impl_definition(definition, impl_info),
                None => {
                    context.definition(definition, true);
                    if let Some(call) = context.context().entry_point() {
                        context.entry_point(definition, call);
                    }
                },
            }
            Some(context.finish())
        },
        cst::TopLevelItemKind::TypeDefinition(type_definition) => {
            context.type_definition(type_definition);
            Some(context.finish())
        },
        cst::TopLevelItemKind::TraitDefinition(_) | cst::TopLevelItemKind::EffectDefinition(_) => {
            unreachable!("Traits/effects should be desugared to types")
        },
        cst::TopLevelItemKind::TraitImpl(_) => unreachable!("TraitImpls should be desugared to definitions"),
        cst::TopLevelItemKind::Comptime(_) => None,
    }
}

enum LhsKind {
    LocalVar(NameId),
    DerefCall(ExprId),
    Annotation(ExprId),
    FieldAccess(ExprId, ExprId),
    Other,
}

/// True if `typ` is a function whose return type is `Never`. Checked before `convert_type`
/// erases `Never`, since we need the divergence info to emit `Unreachable` after the call.
fn function_returns_never<'a>(mut typ: &'a TCType, bindings: &'a type_inference::types::TypeBindings) -> bool {
    use type_inference::types::PrimitiveType::Never;
    loop {
        typ = typ.follow(bindings);
        match typ {
            TCType::Forall(_, inner) => typ = inner,
            TCType::Function(f) => {
                return matches!(f.return_type.follow(bindings), TCType::Primitive(Never));
            },
            _ => return false,
        }
    }
}

/// A value being matched on, or a pointer to it when matching through a reference
#[derive(Clone)]
struct Matched {
    value: Value,
    /// The layout `value` points to, if it is a pointer
    pointee: Option<Type>,
}

/// The impl of a trait whose methods are currently being lowered
struct ImplContext<'a> {
    info: &'a cst::ImplInfo,

    /// See [cst::Definition::impl_parameters]
    parameters: &'a [cst::Parameter],

    /// The impl's data. See [types::ConvertTypeContext::impl_data_type].
    data_type: Type,
}

/// The MIR signature of a lambda, see [Context::lambda_signature]
struct LambdaSignature {
    /// The effects of the lambda's type
    effects: TCType,
    parameter_types: Vec<Type>,
    evidence_type: Type,

    /// A function taking each of `parameter_types`, followed by the evidence if it takes any
    function_type: Type,
}

/// What an evidence adapter calls, see [Context::evidence_adapter_definition]
enum AdaptedCallee {
    /// The adapter's environment, a closure of the narrower row
    Environment,

    /// The definition `id`, instantiated with `bindings` if there are any, called with the adapter's
    /// arguments. This is the method of a known impl, see [CoercionSource::Direct].
    Definition { id: DefinitionId, bindings: Arc<GenericBindings> },

    /// Method `index` of the dictionary of type `dictionary_type` which the adapter's first argument
    /// points to. The method is passed a pointer to that dictionary's impl data in its place.
    /// See [CoercionSource::Wrapped].
    WrappedMethod { dictionary_type: Type, index: u32 },
}

/// Saved/restored around building a definition in isolation. See [Context::take_scope].
struct SavedScope {
    local_variables: FxHashMap<NameId, Value>,
    slot_locals: rustc_hash::FxHashSet<NameId>,
    capabilities: Vec<(EffectKey, Value)>,
    own_evidence: Option<Value>,
    primitive_resume: Option<Value>,
    chain_targets: Vec<BlockId>,
}

/// The per-[TopLevelId] context. Intended for each top-level item convert to MIR in parallel.
struct Context<'local, Db> {
    compiler: &'local Db,
    types: &'local TypeCheckResult,

    top_level_id: TopLevelId,

    generics_in_scope: FxHashMap<type_inference::generics::Generic, Generic>,

    current_function: Option<Definition>,
    current_block: BlockId,

    global_variables: FxHashMap<Origin, Value>,
    local_variables: FxHashMap<NameId, Value>,

    /// Locals stored in a stack slot, so their MIR value is a pointer to the slot rather than the
    /// value itself. This includes each `var`, each variable captured by reference in a closure,
    /// and each temporary that had a reference taken of it.
    slot_locals: rustc_hash::FxHashSet<NameId>,

    /// If we're building a handler branch, this is its `resume` parameter. Despite what its type
    /// says, `resume` is a coroutine primitive which takes no evidence. See
    /// [Self::captured_resume].
    primitive_resume: Option<Value>,

    /// Stack of `else` blocks for each enclosing [cst::Chain]. Innermost chain is last.
    chain_targets: Vec<BlockId>,

    /// Cache of methods already built for each [BuiltinDictionary]. These are keyed on the method
    /// type, impl data type, and number of generics in scope since each combination needs its own method.
    builtin_methods: FxHashMap<(std::mem::Discriminant<BuiltinDictionary>, Type, Type, u32), DefinitionId>,

    /// Every local captured by reference in some closure. This is computed lazily the first time
    /// a local is bound.
    reference_captures: std::cell::OnceCell<rustc_hash::FxHashSet<NameId>>,

    finished_functions: FxHashMap<DefinitionId, Definition>,
    name_to_id: &'local SharedIdsMap,

    /// Any external items will have their name & type stored here
    external: FxHashMap<DefinitionId, super::Extern>,

    /// Position of each effect op within its ability's body. Propagated to [Mir::preserved_op_indices]
    /// so [crate::mir::effects::effect_lowering] can look up the slot of an op in the capability tuple.
    effect_op_indices: FxHashMap<DefinitionId, u32>,

    /// The capabilities in scope
    capabilities: Vec<(EffectKey, Value)>,

    /// The evidence value holding this function's own row generics
    own_evidence: Option<Value>,

    /// Lower the `AddInt`/`SubInt`/`MulInt` intrinsics to their trapping instructions
    overflow_checks: bool,
}

impl<'local, Db> Context<'local, Db> {
    fn new(
        compiler: &'local Db, types: &'local TypeCheckResult, top_level_id: TopLevelId,
        name_mappings: &'local SharedIdsMap, overflow_checks: bool,
    ) -> Self {
        Self {
            compiler,
            types,
            top_level_id,
            generics_in_scope: Default::default(),
            global_variables: FxHashMap::default(),
            local_variables: FxHashMap::default(),
            slot_locals: Default::default(),
            chain_targets: Vec::new(),
            builtin_methods: Default::default(),
            reference_captures: Default::default(),
            current_block: BlockId::ENTRY_BLOCK,
            current_function: None,
            finished_functions: Default::default(),
            name_to_id: name_mappings,
            external: Default::default(),
            effect_op_indices: Default::default(),
            capabilities: Default::default(),
            own_evidence: None,
            primitive_resume: None,
            overflow_checks,
        }
    }

    /// Panics if there is no current function.
    fn current_function(&mut self) -> &mut Definition {
        self.current_function.as_mut().unwrap()
    }

    fn type_of_value(&self, value: &Value) -> Type {
        self.current_function.as_ref().unwrap().type_of_value(value, &self.external, &self.finished_functions)
    }

    /// Panics if there is no current function.
    fn current_block(&mut self) -> &mut Block {
        &mut self.current_function.as_mut().unwrap().blocks[self.current_block]
    }

    fn context(&self) -> &'local ExtendedTopLevelContext {
        &self.types.result.context
    }
}

impl<'local, Db> Context<'local, Db>
where
    Db: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody>,
{
    fn push_instruction(&mut self, instruction: Instruction, result_type: Type) -> Value {
        if self.current_block().terminator.is_some() {
            return Value::Unit;
        }
        let current_block = self.current_block;
        let function = self.current_function();
        let id = function.instructions.push(instruction);
        function.instruction_result_types.push_existing(id, result_type);
        function.blocks[current_block].instructions.push(id);
        Value::InstructionResult(id)
    }

    fn push_block(&mut self, parameter_types: Vec<Type>) -> BlockId {
        self.current_function.as_mut().unwrap().blocks.push(Block::new(parameter_types))
    }

    fn push_block_no_params(&mut self) -> BlockId {
        self.push_block(Vec::new())
    }

    fn switch_to_block(&mut self, block: BlockId) {
        self.current_block = block;
    }

    fn push_parameter(&mut self, parameter_type: Type) {
        self.current_block().parameter_types.push(parameter_type);
    }

    /// Pushes a parameter and returns the `Value` referring to it.
    fn push_capability_parameter(&mut self, parameter_type: Type) -> Value {
        self.push_parameter(parameter_type);
        let index = self.current_block().parameter_types.len() as u32 - 1;
        Value::Parameter(self.current_block, index)
    }

    /// Pushes a capability parameter for each of `parameters`, in order.
    fn push_capability_parameters(&mut self, parameters: &[Type]) -> Vec<Value> {
        mapvec(parameters, |typ| self.push_capability_parameter(typ.clone()))
    }

    fn terminate_block(&mut self, terminator: TerminatorInstruction) {
        let block = self.current_block();
        if block.terminator.is_none() {
            block.terminator = Some(terminator);
        }
    }

    fn expr_type(&self, expr: ExprId) -> Type {
        let typ = &self.types.result.maps.expr_types[&expr];
        self.convert_type(typ, None)
    }

    /// If `typ` is a `shared` user-defined type, dereference `value`, otherwise return it unchanged.
    fn deref_if_shared(&mut self, value: Value, typ: &TCType) -> Value {
        match self.shared_inner_layout_of(typ) {
            Some(inner_layout) => self.push_instruction(Instruction::Deref(value), inner_layout),
            None => value,
        }
    }

    fn field_access_target(&mut self, element: &TCType, ptr: Value) -> (Value, Type) {
        match self.shared_inner_layout_of(element) {
            Some(inner_layout) => (self.push_instruction(Instruction::Deref(ptr), Type::POINTER), inner_layout),
            None => (ptr, self.convert_type(element, None)),
        }
    }

    fn define_variable(&mut self, origin: Origin, value: Value) {
        match origin {
            Origin::Local(name) => {
                self.local_variables.insert(name, value);
                // Variables captured by reference are given a slot up front so that each closure
                // capturing them points to the same variable
                let captured = self.reference_captures.get_or_init(|| self.context().names_captured_by_reference());
                if captured.contains(&name) {
                    self.give_slot(name);
                }
            },
            other => {
                self.global_variables.insert(other, value);
            },
        }
    }

    /// Move the local `name` into a stack slot if it isn't in one already
    fn give_slot(&mut self, name: NameId) {
        if self.slot_locals.insert(name) {
            let value = *self.local_variables.get(&name).expect("a local is bound before it is given a slot");
            // If this is `resume` we need to wrap it first so that the slot holds a value of the
            // variable's type
            let value = self.captured_resume(name, value);
            let immutable = !self.context().is_mutable_name(name);
            let slot = self.push_instruction(Instruction::StackAlloc { value, immutable }, Type::POINTER);
            self.local_variables.insert(name, slot);
        }
    }

    /// Retrieves the corresponding [DefinitionId] for a particular [TopLevelName].
    /// Note that this uses a shared [DashMap] internally and the resulting id will be
    /// nondeterministic across multiple compiler runs.
    fn get_definition_id(&self, name: &TopLevelName) -> DefinitionId {
        self.definition_id(DefinitionKey::Name(*name))
    }

    /// Retrieves the [DefinitionId] of the method at the given field index of the given impl
    fn get_impl_method_id(&self, impl_name: TopLevelName, field_index: u32) -> DefinitionId {
        self.definition_id(DefinitionKey::ImplMethod(impl_name, field_index))
    }

    fn definition_id(&self, key: DefinitionKey) -> DefinitionId {
        *self.name_to_id.entry(key).or_insert_with(next_definition_id)
    }

    fn get_definition_name(&self, name: &TopLevelName) -> Name {
        let RawItem(_, context) = GetItemRaw(name.top_level_item).get(self.compiler);
        context.names[name.local_name_id].clone()
    }

    fn make_definition_value(&mut self, id: DefinitionId, name: Name, typ: Type) -> Value {
        self.reference_definition(id, name, typ);
        Value::Definition(id)
    }

    fn reference_definition(&mut self, id: DefinitionId, name: Name, typ: Type) {
        if !self.finished_functions.contains_key(&id) && self.current_function.as_ref().is_none_or(|def| def.id != id) {
            self.external.insert(id, super::Extern { name, typ });
        }
    }

    fn expression(&mut self, expr: ExprId) -> Value {
        let value = self.expression_without_drops(expr);
        self.bind_temporary(expr, value);
        self.run_drops_at(DropSlot::After(expr));
        value
    }

    /// If the borrow checker named the temporary `expr`, bind that name to `value`
    fn bind_temporary(&mut self, expr: ExprId, value: Value) {
        if let Some(name) = self.context().drops().temporary(expr) {
            self.local_variables.insert(name, value);
        }
    }

    fn run_drops_at(&mut self, slot: DropSlot) {
        self.run_drops(self.context().drops().get(slot));
    }

    /// Evaluate each of `drops`. The borrow checker only records drops in reachable code, so the
    /// current block should never be terminated here.
    fn run_drops(&mut self, drops: &[ExprId]) {
        for drop in drops {
            assert!(self.current_block().terminator.is_none(), "a drop was recorded after its block ended");
            self.expression(*drop);
        }
    }

    fn expression_without_drops(&mut self, expr: ExprId) -> Value {
        if let Some(builtin) = self.context().builtin_dictionary(expr) {
            return self.builtin_dictionary(expr, builtin);
        }
        let value = self.expression_inner(expr);
        if let Some(expected) = self.types.result.context.get_function_coercion(expr) {
            let target = self.convert_type(expected, None);
            self.coerce_function_value(value, expr, target)
        } else if let Some((expected, coercion)) = self.context().get_dictionary_coercion(expr) {
            let target = self.convert_type(expected, None);
            let actual = &self.types.result.maps.expr_types[&expr];
            self.coerce_dictionary(value, actual, target, coercion)
        } else {
            value
        }
    }

    fn expression_inner(&mut self, expr: ExprId) -> Value {
        match &self.context()[expr] {
            cst::Expr::Error => unreachable!("Error expression encountered while generating boxed mir"),
            cst::Expr::Literal(literal) => self.literal(literal, expr),
            cst::Expr::Variable(path_id) => self.variable(*path_id),
            cst::Expr::Sequence(sequence) => self.sequence(sequence),
            cst::Expr::Definition(definition) => self.definition(definition, false),
            cst::Expr::MemberAccess(member_access) => self.member_access(member_access, expr),
            cst::Expr::Call(call) => self.call(call, expr),
            cst::Expr::Lambda(lambda) => self.lambda(lambda, None, None, expr, false),
            cst::Expr::If(if_) => self.if_(if_, expr),
            cst::Expr::Match(_) => self.match_(expr),
            cst::Expr::Is(_) => unreachable!("Expr::Is should be desugared during GetItem"),
            cst::Expr::Do(_) => unreachable!("Expr::Do should be desugared during GetItem"),
            cst::Expr::Handle(handle) => self.handle(handle, expr),
            cst::Expr::Reference(reference) => self.reference(reference),
            cst::Expr::TypeAnnotation(type_annotation) => self.expression(type_annotation.lhs),
            cst::Expr::Constructor(constructor) => self.constructor(constructor, expr),
            cst::Expr::Quoted(quoted) => self.quoted(quoted),
            cst::Expr::Loop(_) | cst::Expr::While(_) | cst::Expr::For(_) | cst::Expr::Break | cst::Expr::Continue => {
                unreachable!("Loops should be desugared before MIR generation")
            },
            cst::Expr::Chain(chain) => self.chain(chain, expr),
            cst::Expr::Fallthrough => self.fallthrough(expr),
            cst::Expr::Return(return_) => self.return_(return_.expression, expr),
            cst::Expr::Assignment(assignment) => self.assignment(assignment, expr),
            cst::Expr::Extern(extern_) => self.extern_(extern_, expr),
            cst::Expr::InterpolatedString(_) => {
                unreachable!("InterpolatedString should be desugared before MIR generation")
            },
            cst::Expr::ArrayLiteral(elements) => self.array_literal(elements, expr),
        }
    }

    fn array_literal(&mut self, elements: &[ExprId], expr: ExprId) -> Value {
        let result_type = self.expr_type(expr);
        let values = elements.iter().map(|e| self.expression(*e)).collect();
        self.push_instruction(Instruction::MakeArray(values), result_type)
    }

    fn literal(&mut self, literal: &Literal, expr: ExprId) -> Value {
        match literal {
            Literal::Unit => Value::Unit,
            Literal::Bool(x) => Value::Bool(*x),
            Literal::Integer(x, None) => {
                let kind = match self.expr_type(expr) {
                    Type::Primitive(crate::mir::PrimitiveType::Int(kind)) => kind,
                    _ => IntegerKind::I32,
                };
                Self::integer(*x, kind)
            },
            Literal::Integer(x, Some(kind)) => Self::integer(*x, *kind),
            Literal::Float(x, None) => {
                match self.expr_type(expr) {
                    Type::Primitive(crate::mir::PrimitiveType::Float(FloatKind::F32)) => {
                        Value::Float(FloatConstant::F32(*x))
                    },
                    // Defaults to F64 if the type variable is still unbound
                    _ => Value::Float(FloatConstant::F64(*x)),
                }
            },
            Literal::Float(x, Some(FloatKind::F32)) => Value::Float(FloatConstant::F32(*x)),
            Literal::Float(x, Some(FloatKind::F64)) => Value::Float(FloatConstant::F64(*x)),
            Literal::String(x) => self.string_literal(x),
            Literal::Char(x) => Value::Char(*x),
        }
    }

    /// Lower a string literal to the prelude String representation:
    /// `(data: Ptr Char, refcount: Ptr U32, length: U32, offset: U32)`.
    fn string_literal(&mut self, s: &str) -> Value {
        let len = s.len() as u32;

        let mut bytes = Vec::with_capacity(s.len() + 1);
        bytes.extend_from_slice(s.as_bytes());
        bytes.push(0);

        let data_ptr = self.push_instruction(Instruction::MakeBytes(bytes), Type::POINTER);
        let null_rc = self.push_instruction(Instruction::Transmute(Value::Integer(IntConstant::Usz(0))), Type::POINTER);
        let length = Value::Integer(IntConstant::U32(len));
        let offset = Value::Integer(IntConstant::U32(0));

        self.push_instruction(Instruction::MakeTuple(vec![data_ptr, null_rc, length, offset]), Type::string())
    }

    fn integer(value: Integer, kind: IntegerKind) -> Value {
        let m = value.magnitude;
        match kind {
            IntegerKind::I8 => {
                Value::Integer(IntConstant::I8(if value.negative { (m as i8).wrapping_neg() } else { m as i8 }))
            },
            IntegerKind::I16 => {
                Value::Integer(IntConstant::I16(if value.negative { (m as i16).wrapping_neg() } else { m as i16 }))
            },
            IntegerKind::I32 => {
                Value::Integer(IntConstant::I32(if value.negative { (m as i32).wrapping_neg() } else { m as i32 }))
            },
            IntegerKind::I64 => {
                Value::Integer(IntConstant::I64(if value.negative { (m as i64).wrapping_neg() } else { m as i64 }))
            },
            IntegerKind::Isz => {
                Value::Integer(IntConstant::Isz(if value.negative { (m as isize).wrapping_neg() } else { m as isize }))
            },
            IntegerKind::U8 => Value::Integer(IntConstant::U8(m as u8)),
            IntegerKind::U16 => Value::Integer(IntConstant::U16(m as u16)),
            IntegerKind::U32 => Value::Integer(IntConstant::U32(m as u32)),
            IntegerKind::U64 => Value::Integer(IntConstant::U64(m)),
            IntegerKind::Usz => Value::Integer(IntConstant::Usz(m as usize)),
        }
    }

    fn variable(&mut self, path_id: PathId) -> Value {
        // An effect operation as a first-class value gets its capability through its own evidence.
        if let Some((effect_op, op_index)) = self.try_resolve_effect_op(path_id) {
            self.effect_op_indices.insert(effect_op, op_index);
            return self.effect_op_value_wrapper(path_id, op_index);
        }

        // Deliberately allow us to reference variables not in the context.
        // This allows us to convert all definitions to MIR in parallel, trusting
        // that the links will work out later.
        let mut value =
            match self.context().path_origin(path_id) {
                Some(Origin::TopLevelDefinition(name)) => {
                    let id = self.get_definition_id(&name);
                    let is_extern = self.name_is_extern(&name);
                    let name = self.get_definition_name(&name);
                    if is_extern {
                        let tc_type = &self.types.result.maps.path_types[&path_id];
                        let c_type = self.convert_context().convert_c_function_type(tc_type);
                        let target = self.make_definition_value(id, name.clone(), c_type);
                        self.extern_evidence_wrapper(target, name, self.convert_path_type(path_id))
                    } else {
                        let typ = self.convert_path_type(path_id);
                        self.make_definition_value(id, name, typ)
                    }
                },
                Some(Origin::Local(name)) => {
                    let ptr = *self.local_variables.get(&name).unwrap_or_else(|| {
                        panic!("No cached variable for {} with name {name}", self.context()[path_id])
                    });
                    if self.slot_locals.contains(&name) {
                        // Mutable locals are StackAlloc'd pointers; auto-deref to load the value.
                        let val_type = self.convert_path_type(path_id);
                        self.push_instruction(Instruction::Deref(ptr), val_type)
                    } else {
                        ptr
                    }
                },
                Some(origin @ Origin::Builtin(_)) => *self.global_variables.get(&origin).unwrap_or_else(|| {
                    panic!("No cached variable for {} with origin {origin}", self.context()[path_id])
                }),
                Some(Origin::TypeResolution | Origin::ArgumentResolution) => {
                    unreachable!("Unresolved TypeResolution or ArgumentResolution origin found")
                },
                Some(Origin::EffectOperation { .. }) => unreachable!("Effect operations are handled above"),
                Some(Origin::TraitMember(_)) => {
                    unreachable!("Trait members are rewritten to member accesses by type inference")
                },
                // This is possible if there were errors during name resolution
                None => Value::Error,
            };

        // If this type was instantiated, then we need to recover the pre-instantiated
        // type and make an explicit [Instruction::Instantiate]. We cannot check this only in the
        // `Origin::TopLevelDefinition` case because local lambdas may also be polymorphic.
        // TODO: Closures may be wrapped in an Instruction result which would break this check
        if let Value::Definition(id) = value
            && let Some(bindings) = self.types.result.context.get_instantiation(path_id)
        {
            let typ = self.convert_path_type(path_id);
            let instruction = Instruction::Instantiate(id, self.convert_bindings(bindings));
            value = self.push_instruction(instruction, typ);
        }

        value
    }

    fn sequence(&mut self, sequence: &[SequenceItem]) -> Value {
        let mut result = Value::Unit;
        for item in sequence {
            result = self.expression(item.expr);
        }
        result
    }

    fn definition(&mut self, definition: &cst::Definition, is_global: bool) -> Value {
        let (name, name_id) = match self.try_find_name(definition.pattern) {
            Some((name, name_id)) => (name, Some(name_id)),
            None => (Arc::new("global".to_string()), None),
        };

        if is_global {
            let typ = self.types.get_generalized(name_id.unwrap());
            self.set_generics_in_scope(&typ);
        }

        let previous_state = self.is_non_function_global(definition).then(|| {
            let generic_count = self.generics_in_scope.len() as u32;
            // Extern globals hold C-shaped function values: no evidence parameter.
            let pattern_type = &self.types.result.maps.pattern_types[&definition.pattern];
            let typ = match self.rhs_is_extern(definition.rhs) {
                true => self.convert_context().convert_c_function_type(pattern_type),
                false => self.convert_pattern_type(definition.pattern),
            };
            self.start_global(self.definition_id_for(name_id), name, generic_count, typ)
        });

        let value = match &self.context()[definition.rhs] {
            cst::Expr::Lambda(lambda) => {
                let name = self.try_find_name(definition.pattern).map(|(name, _)| name);
                self.lambda(lambda, name_id, name, definition.rhs, is_global)
            },
            _ => self.expression(definition.rhs),
        };

        self.bind_pattern(definition.pattern, value);

        // TODO: Globals should probably never be stack allocated
        if definition.mutable {
            let mut names = Vec::new();
            self.collect_pattern_names(definition.pattern, &mut names);
            for name in names {
                self.give_slot(name);
            }
        }

        if let Some(state) = previous_state {
            self.terminate_block(TerminatorInstruction::Result(value));
            self.end_global(state);
        }
        Value::Unit
    }

    /// True if the given definition is syntactically a global non-function variable.
    fn is_non_function_global(&self, definition: &cst::Definition) -> bool {
        self.current_function.is_none() && !matches!(self.context()[definition.rhs], cst::Expr::Lambda(_))
    }

    fn member_access(&mut self, member_access: &cst::MemberAccess, expr: ExprId) -> Value {
        let index = self.context().member_access_index(expr).unwrap_or(u32::MAX);

        // If the object has a reference/pointer type, the MIR value is a pointer, so use GetFieldPtr instead.
        let object_expr = member_access.object;
        let object_type = self.types.result.maps.expr_types[&object_expr].follow(&self.types.bindings);
        let reference_element = object_type.reference_or_pointer_element(&self.types.bindings).cloned();

        if let Some(element) = reference_element {
            let struct_ptr = self.expression(object_expr);
            let (element, struct_ptr) = self.innermost_referent(element, struct_ptr);
            let (struct_ptr, struct_type) = self.field_access_target(&element, struct_ptr);
            self.field_pointer(struct_ptr, &struct_type, index)
        } else {
            let value = self.expression(object_expr);
            let tuple = self.deref_if_shared(value, object_type);
            let element_type = match self.type_of_value(&tuple) {
                Type::Tuple(elements) => elements.get(index as usize).cloned().unwrap_or(Type::ERROR),
                _ => Type::ERROR,
            };
            self.push_instruction(Instruction::IndexTuple { tuple, index }, element_type)
        }
    }

    fn call(&mut self, call: &cst::Call, id: ExprId) -> Value {
        // Intrinsic calls must lower to concrete instructions here, not a function wrapper.
        if let Some(result) = self.try_lower_intrinsic(call, id) {
            return result;
        }

        let diverges = self.callee_diverges(call.function);
        let result_type = if diverges { Type::UNIT } else { self.expr_type(id) };

        // Effect operation calls dispatch through `IndexTuple cap op_index + CallClosure`.
        if let cst::Expr::Variable(path_id) = &self.context()[call.function]
            && let Some((effect_op, op_index)) = self.try_resolve_effect_op(*path_id)
        {
            let arguments = mapvec(&call.arguments, |expr| self.expression(expr.expr));
            // Check if an argument diverged
            if self.current_block().terminator.is_some() {
                return Value::Unit;
            }
            // Before jumping out of a loop we need to drop anything owned by the loop condition or
            // body we're in
            self.run_drops_at(DropSlot::BeforeCall(id));
            return self.emit_effect_op_call(call.function, effect_op, op_index, arguments, result_type, diverges);
        }

        let callee = match self.direct_extern_callee(call.function) {
            Some(function) => (function, None, None),
            None => self.callee(call.function),
        };
        let arguments = mapvec(&call.arguments, |arg| self.expression(arg.expr));

        // Check if an argument diverged
        if self.current_block().terminator.is_some() {
            return Value::Unit;
        }

        // A handler resuming in tail position needs to drop what it owns before resuming
        self.run_drops_at(DropSlot::BeforeCall(id));
        let value = self.emit_callee_call(call.function, callee, arguments, result_type);
        if diverges {
            self.terminate_block(TerminatorInstruction::Unreachable);
        }
        value
    }

    /// Call the callee `callee_expr` evaluated to, as returned by [Self::callee], with `arguments`.
    /// Its impl data, if any, is passed before them and its evidence after.
    fn emit_callee_call(
        &mut self, callee_expr: ExprId, (function, impl_data, effects): (Value, Option<Value>, Option<TCType>),
        arguments: Vec<Value>, result_type: Type,
    ) -> Value {
        let mut arguments: Vec<_> = impl_data.into_iter().chain(arguments).collect();
        self.append_evidence_argument(callee_expr, &function, effects, &mut arguments);

        let instruction = if self.type_of_value(&function).is_closure() {
            Instruction::CallClosure { closure: function, arguments }
        } else {
            Instruction::Call { function, arguments }
        };
        self.push_instruction(instruction, result_type)
    }

    /// Evaluate a callee, returning it along with the reference to its impl data it must be called
    /// with before the call's own arguments if it is a trait method, and the effects of the callee if
    /// they differ from its type's.
    ///
    /// A trait method is called directly with evidence for the effects its dictionary's type gives
    /// it, which may be narrower than the effects of the callee's type.
    fn callee(&mut self, callee: ExprId) -> (Value, Option<Value>, Option<TCType>) {
        let Some((object, index, dictionary_type, through_reference)) = self.dictionary_method_callee(callee) else {
            return (self.expression(callee), None, None);
        };
        let members = self.convert_context().trait_members(&dictionary_type);
        let effects = self.function_effects(&types::trait_fields(&members)[index as usize].1);

        let (method, data) = self.trait_method(object, index, &dictionary_type, through_reference);
        (method, Some(data), effects)
    }

    /// If `callee` is `dictionary.method`, a method of a trait dictionary or of a reference or pointer
    /// to one which is called directly, return the dictionary's expression, the method's index, the
    /// dictionary's type and whether it is accessed through a reference or pointer.
    fn dictionary_method_callee(&self, callee: ExprId) -> Option<(ExprId, u32, TCType, bool)> {
        let cst::Expr::MemberAccess(access) = &self.context()[callee] else { return None };
        let index = self.context().member_access_index(callee)?;
        let object_type = self.types.result.maps.expr_types.get(&access.object)?.follow(&self.types.bindings);
        let reference_element = object_type.reference_or_pointer_element(&self.types.bindings);
        let dictionary = reference_element.unwrap_or(object_type);
        let (trait_, _) = dictionary.trait_application(&self.types.bindings, self.compiler)?;
        if !trait_.is_method(index as usize, self.compiler) {
            return None;
        }
        Some((access.object, index, dictionary.clone(), reference_element.is_some()))
    }

    /// Returns the method at the given index of the dictionary `object`, or of the dictionary of type
    /// `dictionary_type` which `object` refers to if `through_reference` is set, and a reference to
    /// its impl data
    fn trait_method(
        &mut self, object: ExprId, index: u32, dictionary_type: &TCType, through_reference: bool,
    ) -> (Value, Value) {
        let dictionary = self.expression(object);
        if through_reference {
            let (dictionary, dictionary_type) = self.field_access_target(dictionary_type, dictionary);
            let method_type = Self::tuple_field_type(&dictionary_type, index as usize);
            return self.method_through_pointer(dictionary, &dictionary_type, index, method_type);
        }
        let dictionary_type = self.type_of_value(&dictionary);
        let method_type = Self::tuple_field_type(&dictionary_type, index as usize);

        // Indexing the dictionary directly lets later passes see which method a global dictionary holds
        let method = self.push_instruction(Instruction::IndexTuple { tuple: dictionary, index }, method_type);

        // The impl data is copied to the stack so it can be passed to the method by reference
        let impl_data_index = Self::impl_data_index(&dictionary_type);
        let impl_data_type = Self::tuple_field_type(&dictionary_type, impl_data_index as usize);
        let impl_data = Instruction::IndexTuple { tuple: dictionary, index: impl_data_index };
        let impl_data = self.push_instruction(impl_data, impl_data_type);
        // Methods only ever read their impl's data, so the slot can be immutable
        (method, self.push_instruction(Instruction::immutable_slot(impl_data), Type::POINTER))
    }

    /// Returns the method at the given index of the dictionary of type `dictionary_type` which
    /// `dictionary` points to, along with a reference to its impl data
    fn method_through_pointer(
        &mut self, dictionary: Value, dictionary_type: &Type, index: u32, method_type: Type,
    ) -> (Value, Value) {
        let method = self.load_field(dictionary, dictionary_type, index, method_type);
        (method, self.impl_data_pointer(dictionary, dictionary_type))
    }

    /// Returns a pointer to the impl data of the dictionary of type `dictionary_type` which `dictionary` points to
    fn impl_data_pointer(&mut self, dictionary: Value, dictionary_type: &Type) -> Value {
        self.field_pointer(dictionary, dictionary_type, Self::impl_data_index(dictionary_type))
    }

    /// Returns a pointer to field `index` of the struct of type `struct_type` which `struct_ptr` points to
    fn field_pointer(&mut self, struct_ptr: Value, struct_type: &Type, index: u32) -> Value {
        let field = Instruction::GetFieldPtr { struct_ptr, struct_type: struct_type.clone(), index };
        self.push_instruction(field, Type::POINTER)
    }

    /// Load field `index` of the struct of type `struct_type` which `struct_ptr` points to
    fn load_field(&mut self, struct_ptr: Value, struct_type: &Type, index: u32, field_type: Type) -> Value {
        let address = self.field_pointer(struct_ptr, struct_type, index);
        self.push_instruction(Instruction::Deref(address), field_type)
    }

    /// A directly called extern is called as the C function itself rather than through its wrapper
    fn direct_extern_callee(&mut self, callee: ExprId) -> Option<Value> {
        let cst::Expr::Variable(path_id) = &self.context()[callee] else { return None };
        let Some(Origin::TopLevelDefinition(name)) = self.context().path_origin(*path_id) else { return None };
        let uncoerced = self.types.result.context.get_function_coercion(callee).is_none();
        let uninstantiated = self.types.result.context.get_instantiation(*path_id).is_none();
        if !uncoerced || !uninstantiated || !self.name_is_extern(&name) {
            return None;
        }
        let id = self.get_definition_id(&name);
        let tc_type = &self.types.result.maps.path_types[path_id];
        let c_type = self.convert_context().convert_c_function_type(tc_type);
        let name = self.get_definition_name(&name);
        Some(self.make_definition_value(id, name, c_type))
    }

    /// A first-class effect operation: projects the operation out of the capability within its own evidence.
    fn effect_op_value_wrapper(&mut self, path_id: PathId, op_index: u32) -> Value {
        let uniform_type = self.convert_path_type(path_id);
        let Type::Function(uniform_ft) = &uniform_type else { return Value::Error };
        let parameters = uniform_ft.parameters.clone();
        let return_type = uniform_ft.return_type.clone();
        let surface_count = parameters.len() - 1;

        let generics_count = self.generics_in_scope.len() as u32;
        let name = Arc::new("effect_op".to_string());
        let id = next_definition_id();
        self.new_isolated_definition(id, name.clone(), generics_count, uniform_type.clone(), |this| {
            let params = this.push_capability_parameters(&parameters);
            let effect = this.effect_of_operation(&this.types.result.maps.path_types[&path_id]);
            let key = this.convert_context().effect_key(&effect);
            let evidence = params[surface_count];
            let slot = evidence::slot_index(evidence::entries(&this.type_of_value(&evidence)), key.effect, 0)
                .unwrap_or_else(|| panic!("effect operation: `{evidence}` holds no {key}"));
            let capability = this.lookup_slot(evidence, slot);
            let method = this.index_capability_method(capability, op_index);
            let arguments = params[..surface_count].to_vec();
            let instruction = Instruction::CallClosure { closure: method, arguments };
            let result = this.push_instruction(instruction, return_type.clone());
            this.terminate_block(TerminatorInstruction::Return(result));
        });
        self.make_definition_value(id, name, uniform_type)
    }

    /// The effect an operation of type `typ` performs
    fn effect_of_operation(&self, typ: &TCType) -> TCType {
        let Some(row) = self.function_row(typ) else { panic!("effect operation is not a function") };
        row.effects().next().unwrap_or_else(|| panic!("effect operation has an empty row")).clone()
    }

    /// Returns the capability stored in slot `index` of the given evidence value
    fn lookup_slot(&mut self, evidence: Value, index: usize) -> Value {
        let evidence_type = self.type_of_value(&evidence);
        let entries = evidence::entries(&evidence_type);
        let EvidenceEntry::Capability { key, capability } = &entries[index] else {
            panic!("lookup_slot: slot {index} of `{evidence}` is a row generic")
        };
        let prefix = evidence::prefix(entries, index);
        let instruction = Instruction::LookupEvidence { evidence, key: key.clone(), prefix };
        self.push_instruction(instruction, capability.clone())
    }

    /// Returns the evidence for the row generic in slot `index` of the given evidence value
    fn rest_evidence(&mut self, evidence: Value, index: usize) -> Value {
        let evidence_type = self.type_of_value(&evidence);
        let entries = evidence::entries(&evidence_type);
        let Some(generic) = entries[index].rest_generic() else {
            panic!("rest_evidence: slot {index} of `{evidence}` is a capability")
        };
        let prefix = evidence::prefix(entries, index);
        let typ = Type::evidence(vec![EvidenceEntry::Rest { generic }]);
        self.push_instruction(Instruction::RestEvidence { evidence, prefix }, typ)
    }

    /// Wraps a C-shaped extern function value into the uniform evidence convention.
    fn extern_evidence_wrapper(&mut self, target: Value, name: Name, uniform_type: Type) -> Value {
        let Type::Function(uniform_ft) = &uniform_type else { return target };
        let parameters = uniform_ft.parameters.clone();
        let return_type = uniform_ft.return_type.clone();
        let surface_count = parameters.len().saturating_sub(1);
        let Value::Definition(target_id) = target else { return target };

        let generics_count = self.generics_in_scope.len() as u32;
        let name = Arc::new(format!("{name}_wrapper"));
        let id = next_definition_id();
        self.new_isolated_definition(id, name.clone(), generics_count, uniform_type.clone(), |this| {
            let params = this.push_capability_parameters(&parameters);
            let arguments = params[..surface_count].to_vec();
            let function = Value::Definition(target_id);
            let result = this.push_instruction(Instruction::Call { function, arguments }, return_type.clone());
            this.terminate_block(TerminatorInstruction::Return(result));
        });
        self.make_definition_value(id, name, uniform_type)
    }

    /// Whether an expression is (an annotation of) an `extern` declaration.
    fn rhs_is_extern(&self, expr: ExprId) -> bool {
        match &self.context()[expr] {
            cst::Expr::Extern(_) => true,
            cst::Expr::TypeAnnotation(annotation) => self.rhs_is_extern(annotation.lhs),
            _ => false,
        }
    }

    /// Whether a top-level name is defined as an `extern` symbol.
    fn name_is_extern(&self, name: &TopLevelName) -> bool {
        let (item, context) = GetItem(name.top_level_item).get(self.compiler);
        let cst::TopLevelItemKind::Definition(definition) = &item.kind else { return false };
        let mut expr = definition.rhs;
        loop {
            match &context[expr] {
                cst::Expr::Extern(_) => return true,
                cst::Expr::TypeAnnotation(annotation) => expr = annotation.lhs,
                _ => return false,
            }
        }
    }

    /// The callee's type as type inference solved it at this call site, after any coercion of the callee value.
    fn callee_tc_type(&self, callee_expr: ExprId) -> &TCType {
        if let Some(expected) = self.types.result.context.get_function_coercion(callee_expr) {
            return expected;
        }
        match &self.context()[callee_expr] {
            cst::Expr::Variable(path_id) => &self.types.result.maps.path_types[path_id],
            _ => &self.types.result.maps.expr_types[&callee_expr],
        }
    }

    /// The callee's raw effects row.
    fn callee_effects(&self, callee_expr: ExprId) -> TCType {
        self.function_effects(self.callee_tc_type(callee_expr)).unwrap_or_else(TCType::pure)
    }

    /// The effects row of `typ` if it is a function type
    fn function_effects(&self, typ: &TCType) -> Option<TCType> {
        match typ.follow(&self.types.bindings) {
            TCType::Function(function_type) => Some(function_type.effects.clone()),
            _ => None,
        }
    }

    /// Wraps a function value type inference coerced to a wider row in a closure of the coerced type.
    /// For example, a pure function `f` may be used in a context where `can Fail` was expected.
    /// This will create a wrapper which ignores the additional capability: `fn fail -> f ()`
    ///
    /// If the type we're coercing to has no environment then the value must be a definition, so the
    /// wrapper can call it directly.
    fn coerce_function_value(&mut self, value: Value, expr: ExprId, target: Type) -> Value {
        let value_type = self.type_of_value(&value);
        let Type::Function(expected_ft) = &target else { return value };
        if !expected_ft.is_closure() && value_type == target {
            return value;
        }
        let actual = &self.types.result.maps.expr_types[&expr];
        let Some(value_row) = self.function_row(actual) else { return value };
        let name = Arc::new("evidence_adapter".to_string());

        if !expected_ft.is_closure() {
            // Type inference only allows coercing to a type without an environment when the value
            // is a definition
            let Some((id, bindings)) = self.current_function().definition_of(value) else {
                panic!("coerced function without an environment is not a definition: {value}")
            };
            let callee = AdaptedCallee::Definition { id, bindings: bindings.unwrap_or_default() };
            let id = self.evidence_adapter_definition(&name, &target, value_type, &value_row, callee);
            return self.make_definition_value(id, name, target);
        }
        assert_eq!(
            expected_ft.environment, value_type,
            "coerced function's environment does not match the value being coerced"
        );

        // The value is the adapter's environment, so the callee is the environment parameter itself
        let callee = AdaptedCallee::Environment;
        let id = self.evidence_adapter_definition(&name, &target, value_type, &value_row, callee);
        let adapter = self.make_definition_value(id, name, target.clone());
        self.push_instruction(Instruction::PackClosure { function: adapter, environment: value }, target)
    }

    /// Rebuilds the trait dictionary `value` of the type `actual` whose effect args type inference
    /// widened to the MIR type `target`, adapting each method whose row changed to take the wider
    /// evidence as decided by `coercion`. For example, a `Stream s a e i` dictionary may be passed
    /// where `Stream s a (Fail, e) i` is expected. See [DictionaryCoercion].
    fn coerce_dictionary(
        &mut self, value: Value, actual: &TCType, target: Type, coercion: &DictionaryCoercion,
    ) -> Value {
        let value_type = self.type_of_value(&value);
        if target == value_type {
            return value;
        }
        let (Type::Tuple(expected_fields), Type::Tuple(value_fields)) = (&target, &value_type) else {
            panic!("dictionary coercion from `{value_type}` to `{target}` is not between dictionaries");
        };
        assert_eq!(expected_fields.len(), value_fields.len(), "dictionary coercion changes the member count");
        assert_eq!(coercion.members.len() + 1, value_fields.len(), "dictionary coercion of the wrong trait");

        let actual_members = self.convert_context().trait_members(actual);
        let actual_fields = types::trait_fields(&actual_members);
        let bindings = match &coercion.source {
            CoercionSource::Direct { bindings, .. } => self.convert_bindings(bindings),
            CoercionSource::Wrapped => Arc::default(),
        };

        // Each member is followed by the impl data, which isn't a member
        let members = coercion.members.iter().map(Some).chain([None]);
        let fields = expected_fields.iter().zip(value_fields.iter()).zip(members).enumerate();
        let fields = mapvec(fields, |(i, ((expected, field), member))| {
            let index = i as u32;
            match (&coercion.source, member) {
                (CoercionSource::Wrapped, None) => value,
                (CoercionSource::Wrapped, Some(MemberCoercion::Method)) => {
                    // Call the original dictionary's method with a reference to the original dictionary's impl data
                    let callee = AdaptedCallee::WrappedMethod { dictionary_type: value_type.clone(), index };
                    self.method_adapter(field.clone(), &actual_fields[i].1, expected.clone(), callee)
                },
                _ if expected == field => {
                    self.push_instruction(Instruction::IndexTuple { tuple: value, index }, field.clone())
                },
                (CoercionSource::Direct { impl_name, .. }, Some(MemberCoercion::Method)) => {
                    let method = self.get_impl_method_id(*impl_name, index);
                    let method_name = actual_fields[i].0.clone();

                    // Like any other reference to a definition of another item, its type is the type it is used at
                    self.reference_definition(method, method_name, field.clone());
                    let callee = AdaptedCallee::Definition { id: method, bindings: bindings.clone() };
                    self.method_adapter(field.clone(), &actual_fields[i].1, expected.clone(), callee)
                },
                (_, Some(MemberCoercion::Nested(member_coercion))) => {
                    let field = self.push_instruction(Instruction::IndexTuple { tuple: value, index }, field.clone());
                    self.coerce_dictionary(field, &actual_fields[i].1, expected.clone(), member_coercion)
                },
                _ => panic!("dictionary coercion changes the type of constant field {i} to `{expected}`"),
            }
        });
        self.push_instruction(Instruction::MakeTuple(fields), target)
    }

    /// Builds the compiler-provided dictionary for `expr`, used where there is no impl to point
    /// to. See [BuiltinDictionary].
    fn builtin_dictionary(&mut self, expr: ExprId, builtin: BuiltinDictionary) -> Value {
        let target = self.convert_type(&self.types.result.maps.expr_types[&expr], None);
        let method_type = Self::tuple_field_type(&target, 0);
        let Type::Function(method) = &method_type else {
            panic!("the only member of the builtin dictionary `{target}` is not a method")
        };
        let parameters = method.parameters.clone();
        let return_type = method.return_type.clone();
        let environment_type = method.environment().cloned();

        let impl_data = match builtin {
            BuiltinDictionary::DropEnvironment(dictionary) => self.expression(dictionary),
            BuiltinDictionary::Copy | BuiltinDictionary::DropNothing => Value::Unit,
        };
        let impl_data_type = self.type_of_value(&impl_data);

        let name = Arc::new("builtin_method".to_string());
        let generics_count = self.generics_in_scope.len() as u32;

        // The method depends on its own type and the impl data's type, so we cache one for each
        let key = (std::mem::discriminant(&builtin), method_type.clone(), impl_data_type.clone(), generics_count);
        if let Some(id) = self.builtin_methods.get(&key).copied() {
            let method = self.instantiate_in_scope(id, name, method_type);
            return self.push_instruction(Instruction::MakeTuple(vec![method, impl_data]), target);
        }
        let id = next_definition_id();
        self.builtin_methods.insert(key, id);
        self.new_isolated_definition(id, name.clone(), generics_count, method_type.clone(), |this| {
            // Parameters are a pointer to the impl data, the method's own parameter, then its evidence
            let params = this.push_capability_parameters(&parameters);
            if let Some(environment_type) = environment_type {
                this.push_capability_parameter(environment_type);
            }
            let result = match builtin {
                BuiltinDictionary::Copy => this.push_instruction(Instruction::Deref(params[1]), return_type),
                BuiltinDictionary::DropNothing => Value::Unit,
                BuiltinDictionary::DropEnvironment(_) => {
                    let Type::Function(function) = &parameters[1] else {
                        panic!("`{}` is dropped as a function", parameters[1])
                    };
                    let environment = Instruction::ClosureEnvironment(params[1]);
                    let environment = this.push_instruction(environment, function.environment.clone());

                    // The impl data here is the dictionary used to drop the environment
                    let drop_type = Self::tuple_field_type(&impl_data_type, 0);
                    let is_closure = matches!(&drop_type, Type::Function(drop) if drop.is_closure());
                    let (drop, data) = this.method_through_pointer(params[0], &impl_data_type, 0, drop_type);
                    let mut arguments = vec![data, environment];
                    arguments.extend_from_slice(&params[2..]);
                    let call = match is_closure {
                        true => Instruction::CallClosure { closure: drop, arguments },
                        false => Instruction::Call { function: drop, arguments },
                    };
                    this.push_instruction(call, return_type)
                },
            };
            this.terminate_block(TerminatorInstruction::Return(result));
        });
        let method = self.instantiate_in_scope(id, name, method_type);
        self.push_instruction(Instruction::MakeTuple(vec![method, impl_data]), target)
    }

    /// Builds a function of the wider `target` type calling `callee`, a method of the type
    /// `method_type`, with the evidence it needs projected out of the evidence it is given.
    /// See [Self::evidence_adapter_definition].
    fn method_adapter(&mut self, method_type: Type, actual: &TCType, target: Type, callee: AdaptedCallee) -> Value {
        let Some(method_row) = self.function_row(actual) else {
            panic!("dictionary method coercion from `{method_type}` to `{target}` is not between functions")
        };
        let name = Arc::new("dictionary_adapter".to_string());
        let id = self.evidence_adapter_definition(&name, &target, method_type, &method_row, callee);
        self.instantiate_in_scope(id, name, target)
    }

    /// Builds a definition of the function type `target` around `callee`, of the narrower row
    /// `callee_row`. It is called with the adapter's arguments and the evidence `callee_row` needs
    /// projected out of the evidence `target` provides.
    fn evidence_adapter_definition(
        &mut self, name: &Name, target: &Type, callee_type: Type, callee_row: &Effects, callee: AdaptedCallee,
    ) -> DefinitionId {
        let (Type::Function(target_ft), Type::Function(callee_ft)) = (target, &callee_type) else {
            panic!("evidence adapter from `{callee_type}` to `{target}` is not between functions");
        };
        assert!(
            callee_ft.parameters.split_last().map(|(_, p)| p) == target_ft.parameters.split_last().map(|(_, p)| p)
                && callee_ft.return_type == target_ft.return_type,
            "evidence adapter changes more than the evidence: `{callee_type}` to `{target}`"
        );
        let callee_is_closure = callee_ft.is_closure();
        let return_type = target_ft.return_type.clone();
        let parameters = target_ft.parameters.clone();
        let environment_type = target_ft.environment().cloned();
        let surface_count = parameters.len() - 1;

        let generics_count = self.generics_in_scope.len() as u32;
        let id = next_definition_id();
        self.new_isolated_definition(id, name.clone(), generics_count, target.clone(), |this| {
            let params = this.push_capability_parameters(&parameters);
            let env = environment_type.map(|environment_type| this.push_capability_parameter(environment_type));
            let mut arguments: Vec<Value> = params[..surface_count].to_vec();
            let callee = match callee {
                AdaptedCallee::Environment => env.expect("an adapter calling its environment is a closure"),
                AdaptedCallee::Definition { id, bindings } if bindings.is_empty() => Value::Definition(id),
                AdaptedCallee::Definition { id, bindings } => {
                    this.push_instruction(Instruction::Instantiate(id, bindings), callee_type.clone())
                },
                AdaptedCallee::WrappedMethod { dictionary_type, index } => {
                    let dictionary = arguments[0];
                    let (method, data) =
                        this.method_through_pointer(dictionary, &dictionary_type, index, callee_type.clone());
                    arguments[0] = data;
                    method
                },
            };

            let evidence = this.project_evidence(params[surface_count], callee_row);
            arguments.push(evidence);
            let instruction = if callee_is_closure {
                Instruction::CallClosure { closure: callee, arguments }
            } else {
                Instruction::Call { function: callee, arguments }
            };
            let result = this.push_instruction(instruction, return_type);
            this.terminate_block(TerminatorInstruction::Return(result));
        });
        id
    }

    /// Convert the type checker's instantiation `bindings` of a definition, which are in the order of
    /// the generics of the definition's generalized type, to MIR types
    fn convert_bindings(&self, bindings: &[TCType]) -> Arc<GenericBindings> {
        Arc::new(mapvec(bindings, |binding| self.convert_type(binding, None)))
    }

    /// The row of a function value as type inference solved it, `None` unless it is a function type
    fn function_row(&self, value: &TCType) -> Option<Effects> {
        let TCType::Function(value) = value.follow(&self.types.bindings) else { return None };
        Some(self.convert_context().split_row(&value.effects))
    }

    /// Build the evidence described by `needed` from the wider evidence value `provided`. Each
    /// entry is taken from whichever slot of `provided` it resolves to. See [evidence::resolve].
    fn project_evidence(&mut self, provided: Value, needed: &Effects) -> Value {
        let entries = self.convert_context().row_evidence_entries(needed);
        let slots = evidence::resolve(&entries, evidence::entries(&self.type_of_value(&provided)));

        let items = mapvec(entries.iter().zip(slots), |(entry, slot)| {
            let slot = slot.unwrap_or_else(|| panic!("project_evidence: `{provided}` holds no {entry:?}"));
            match entry {
                EvidenceEntry::Capability { key, .. } => {
                    EvidenceItem::Capability(key.clone(), self.lookup_slot(provided, slot))
                },
                EvidenceEntry::Rest { .. } => EvidenceItem::Splice(self.rest_evidence(provided, slot)),
            }
        });
        self.push_instruction(Instruction::MakeEvidence(items), Type::evidence(entries))
    }

    /// Appends the callee's evidence argument. A callee whose value type has no evidence
    /// slot (externs, `resume`, effect operations) takes none. The evidence is built for the
    /// callee's effects which are taken from its type unless `effects` is given.
    fn append_evidence_argument(
        &mut self, callee_expr: ExprId, callee_value: &Value, effects: Option<TCType>, arguments: &mut Vec<Value>,
    ) {
        let callee_type = self.type_of_value(callee_value);
        let expected_evidence_type = match &callee_type {
            Type::Function(function_type) if function_type.parameters.len() <= arguments.len() => return,
            Type::Function(function_type) => function_type.parameters.last().cloned(),
            _ => None,
        };
        let effects = effects.unwrap_or_else(|| self.callee_effects(callee_expr));
        let evidence = self.build_evidence(&effects);

        if let Some(expected) = expected_evidence_type {
            assert_eq!(
                self.type_of_value(&evidence),
                expected,
                "the evidence built for calling `{:?}` (row {:?}) does not match the callee's evidence parameter",
                self.context()[callee_expr],
                effects.follow_all(&self.types.bindings)
            );
        }
        arguments.push(evidence);
    }

    /// Builds the evidence value for an effect row from the capabilities in scope and this
    /// function's own evidence for each row generic it forwards.
    ///
    /// A function body can only see one capability per effect (the nearest handler's), so if an
    /// effect is repeated in the row we use that same capability for each repeat. Row generics are
    /// taken from whichever slot of the function's own evidence they resolve to, see
    /// [evidence::resolve].
    fn build_evidence(&mut self, effects: &TCType) -> Value {
        let row = self.convert_context().split_row(effects);
        let entries = self.convert_context().row_evidence_entries(&row);
        let own = self.own_evidence;
        // Row generics are the only entries we need the function's own evidence for
        let own_slots = match own {
            Some(own) if entries.iter().any(|entry| entry.rest_generic().is_some()) => {
                evidence::resolve(&entries, evidence::entries(&self.type_of_value(&own)))
            },
            _ => vec![None; entries.len()],
        };

        let items = mapvec(entries.iter().zip(own_slots), |(entry, slot)| match entry {
            EvidenceEntry::Capability { key, .. } => EvidenceItem::Capability(key.clone(), self.capability(key)),
            EvidenceEntry::Rest { generic } => {
                let (Some(own), Some(slot)) = (own, slot) else {
                    panic!("no evidence in scope holds the row generic {generic:?}")
                };
                EvidenceItem::Splice(self.rest_evidence(own, slot))
            },
        });
        self.push_instruction(Instruction::MakeEvidence(items), Type::evidence(entries))
    }

    /// The evidence value holding this function's own row generics
    fn own_evidence_value(&self) -> Value {
        self.own_evidence.unwrap_or_else(|| panic!("no evidence in scope holds this function's row generics"))
    }

    /// The capability in scope for a row entry
    fn capability_of(&self, effect: &TCType) -> Value {
        let key = self.convert_context().effect_key(effect);
        self.capability(&key)
    }

    /// The capability in scope for `key`
    fn capability(&self, key: &EffectKey) -> Value {
        self.capabilities
            .iter()
            .find(|(owned, _)| owned == key)
            .map(|(_, value)| *value)
            .unwrap_or_else(|| panic!("no capability for {key} in scope at this call site"))
    }

    /// The effect the handler named `handler_name` discharges
    fn handled_effect(&self, handler_name: NameId) -> TCType {
        let h_tc_type = self.types.result.maps.name_types[&handler_name].follow_all(&self.types.bindings);
        let handled = self.convert_context().split_row(&h_tc_type);
        let mut handled = handled.effects();
        let (Some(effect), None) = (handled.next(), handled.next()) else {
            panic!("a handler handles exactly one effect, found {h_tc_type:?}")
        };
        effect.clone()
    }

    /// The capabilities a handler branch needs from the enclosing scope.
    /// A body excludes its own handled effect while a branch excludes nothing.
    fn suppressed_lambda_needed_capabilities(
        &self, tc_effects: &TCType, handle_body_handler_name: Option<NameId>,
    ) -> Vec<(EffectKey, Value)> {
        let row = self.convert_context().split_row(tc_effects);
        let handled =
            handle_body_handler_name.map(|name| self.convert_context().effect_key(&self.handled_effect(name)));

        let mut needed = Vec::new();
        for effect in row.effects() {
            let key = self.convert_context().effect_key(effect);
            let repeated = needed.iter().any(|(previous, _): &(EffectKey, Value)| *previous == key);
            if handled.as_ref() != Some(&key) && !repeated {
                let value = self.capability(&key);
                needed.push((key, value));
            }
        }
        needed
    }

    /// Extends a lambda's environment type with trailing fields.
    fn extend_environment_with_fields(&self, full_type: Type, extra_fields: impl IntoIterator<Item = Type>) -> Type {
        let Type::Function(ft) = &full_type else { unreachable!("Lambda does not have a function type") };
        let mut env_fields: Vec<Type> = match &ft.environment {
            Type::Tuple(fields) => (**fields).clone(),
            _ => Vec::new(),
        };
        let before = env_fields.len();
        env_fields.extend(extra_fields);
        if env_fields.len() == before {
            return full_type;
        }
        Type::Function(Arc::new(FunctionType {
            parameters: ft.parameters.clone(),
            environment: Type::tuple(env_fields),
            return_type: ft.return_type.clone(),
        }))
    }

    /// Extends a lambda's environment type with a trailing field per needed capability value.
    fn extend_environment_with_capabilities(&self, full_type: Type, needed_capability_values: &[Value]) -> Type {
        if needed_capability_values.is_empty() {
            return full_type;
        }
        self.extend_environment_with_fields(full_type, needed_capability_values.iter().map(|v| self.type_of_value(v)))
    }

    /// Extracts the `op_index`'th method out of a capability/dictionary tuple value.
    fn index_capability_method(&mut self, cap_value: Value, op_index: u32) -> Value {
        let cap_type = self.type_of_value(&cap_value);
        let method_type = match &cap_type {
            Type::Tuple(fields) => fields.get(op_index as usize).cloned().unwrap_or_else(|| {
                panic!("ability method call: cap tuple has no slot {op_index} (cap_type = {cap_type})")
            }),
            // Single-method abilities can collapse to a bare function when type inference
            // strips the surrounding tuple. Fall back to the call's expected result-type wiring.
            _ => cap_type.clone(),
        };
        self.push_instruction(Instruction::IndexTuple { tuple: cap_value, index: op_index }, method_type)
    }

    /// Emits the `IndexTuple cap op_index + CallClosure` sequence for an effect operation call.
    fn emit_indexed_method_call(
        &mut self, cap_value: Value, op_index: u32, arguments: Vec<Value>, result_type: Type, diverges: bool,
    ) -> Value {
        let method = self.index_capability_method(cap_value, op_index);
        let method_type = self.type_of_value(&method);

        let instruction = if method_type.is_closure() {
            Instruction::CallClosure { closure: method, arguments }
        } else {
            Instruction::Call { function: method, arguments }
        };

        let value = self.push_instruction(instruction, result_type);
        if diverges {
            self.terminate_block(TerminatorInstruction::Unreachable);
        }
        value
    }

    fn emit_effect_op_call(
        &mut self, callee_expr: ExprId, effect_op: DefinitionId, op_index: u32, arguments: Vec<Value>,
        result_type: Type, diverges: bool,
    ) -> Value {
        self.effect_op_indices.insert(effect_op, op_index);
        let effect = self.effect_of_operation(&self.types.result.maps.expr_types[&callee_expr]);
        let cap_value = self.capability_of(&effect);
        self.emit_indexed_method_call(cap_value, op_index, arguments, result_type, diverges)
    }

    /// Resolves a `split_row` entry to its capability tuple type.
    fn effect_capability_tuple_type_of(&self, effect: &TCType) -> Type {
        self.convert_context().effect_capability_tuple_type_of(effect)
    }

    /// If `path` resolves to an effect operation declaration, return its [DefinitionId] and
    /// its position within its effect's body.
    fn try_resolve_effect_op(&mut self, path: PathId) -> Option<(DefinitionId, u32)> {
        let Origin::EffectOperation { name, index } = self.context().path_origin(path)? else { return None };
        Some((self.get_definition_id(&name), index))
    }

    /// Looks up a variable callee via `path_types` rather than `expr_types`: the latter is overwritten
    /// with the post-unification expected type, which may have erased `Never`.
    fn callee_diverges(&self, callee_expr: ExprId) -> bool {
        // TODO: Test whether this and `Never` handling in MIR in general holds up for generic functions.
        // if a return type is a generic bound to Never by monomorphization we won't find it here.
        let typ = match &self.context()[callee_expr] {
            cst::Expr::Variable(path_id) => self.types.result.maps.path_types.get(path_id),
            _ => self.types.result.maps.expr_types.get(&callee_expr),
        };
        typ.is_some_and(|typ| function_returns_never(typ, &self.types.bindings))
    }

    fn try_find_name(&self, pattern: PatternId) -> Option<(Name, NameId)> {
        match &self.context()[pattern] {
            cst::Pattern::Error => None,
            cst::Pattern::Literal(_) => None,
            cst::Pattern::Constructor(..) => None,
            cst::Pattern::TypeAnnotation(pattern, _) => self.try_find_name(*pattern),
            cst::Pattern::Variable(name) | cst::Pattern::Alias(name, _) => Some((self.context()[*name].clone(), *name)),
            cst::Pattern::ConstructorRest(_, args, name) => {
                if args.is_empty() {
                    name.map(|name| (self.context()[name].clone(), name))
                } else {
                    None
                }
            },
            cst::Pattern::Or(alts) => alts.first().and_then(|alt| self.try_find_name(*alt)),
        }
    }

    fn collect_pattern_names(&self, pattern: PatternId, out: &mut Vec<NameId>) {
        match &self.context()[pattern] {
            cst::Pattern::Error | cst::Pattern::Literal(_) => (),
            cst::Pattern::Variable(name) => {
                out.push(*name);
            },
            cst::Pattern::TypeAnnotation(pattern, _) => self.collect_pattern_names(*pattern, out),
            cst::Pattern::Constructor(_, arguments) => {
                for argument in arguments {
                    self.collect_pattern_names(*argument, out);
                }
            },
            cst::Pattern::ConstructorRest(_, args, name) => {
                for arg in args {
                    self.collect_pattern_names(*arg, out);
                }
                if let Some(name) = name {
                    out.push(*name);
                }
            },
            // Each alternative of a valid OR-pattern binds the same names, so we only
            // need to inspect the first alternative.
            cst::Pattern::Or(alts) => {
                if let Some(alt) = alts.first() {
                    self.collect_pattern_names(*alt, out);
                }
            },
            cst::Pattern::Alias(name, inner) => {
                out.push(*name);
                self.collect_pattern_names(*inner, out);
            },
        }
    }

    /// Builds the entry point of the program which calls `main`.
    fn entry_point(&mut self, main: &cst::Definition, call: ExprId) {
        let (_, main) = self.try_find_name(main.pattern).expect("main is a variable");
        let id = self.definition_id(DefinitionKey::EntryPoint(TopLevelName::new(self.top_level_id, main)));

        let evidence_type = self.convert_context().evidence_type(&TCType::pure());
        let function_type = FunctionType {
            parameters: vec![evidence_type.clone()],
            environment: Type::NO_CLOSURE_ENV,
            return_type: Type::UNIT,
        };
        let typ = Type::Function(Arc::new(function_type));

        self.new_isolated_definition(id, Arc::new(ENTRY_POINT_NAME.to_string()), 0, typ, |this| {
            this.bind_own_evidence(evidence_type);
            this.expression(call);
            this.terminate_block(TerminatorInstruction::Return(Value::Unit));
        });
    }

    /// Save the current function state, create the new function `id`,
    /// run `f` to fill in the function's body, then restore the previous state.
    fn new_definition(
        &mut self, id: DefinitionId, name: Name, generic_count: u32, typ: Type, f: impl FnOnce(&mut Self),
    ) {
        let state = self.start_global(id, name, generic_count, typ);
        f(self);
        self.end_global(state);
    }

    /// Builds a new isolated top-level definition, saving and restoring this builder's local
    /// scope state (locals, mutability, capabilities, loops) around it.
    fn new_isolated_definition(
        &mut self, id: DefinitionId, name: Name, generic_count: u32, typ: Type, f: impl FnOnce(&mut Self),
    ) {
        let saved = self.take_scope();
        self.new_definition(id, name, generic_count, typ, f);
        self.restore_scope(saved);
    }

    /// Takes this builder's local scope state, leaving it empty. Paired with [Self::restore_scope].
    fn take_scope(&mut self) -> SavedScope {
        SavedScope {
            local_variables: std::mem::take(&mut self.local_variables),
            slot_locals: std::mem::take(&mut self.slot_locals),
            capabilities: std::mem::take(&mut self.capabilities),
            own_evidence: self.own_evidence.take(),
            primitive_resume: self.primitive_resume.take(),
            chain_targets: std::mem::take(&mut self.chain_targets),
        }
    }

    /// Restores local scope state previously taken by [Self::take_scope].
    fn restore_scope(&mut self, saved: SavedScope) {
        self.local_variables = saved.local_variables;
        self.slot_locals = saved.slot_locals;
        self.capabilities = saved.capabilities;
        self.own_evidence = saved.own_evidence;
        self.primitive_resume = saved.primitive_resume;
        self.chain_targets = saved.chain_targets;
    }

    /// The id of a new definition for the given name, or a fresh id if there is no name
    fn definition_id_for(&self, name_id: Option<NameId>) -> DefinitionId {
        match name_id {
            Some(name_id) => self.get_definition_id(&TopLevelName::new(self.top_level_id, name_id)),
            None => next_definition_id(),
        }
    }

    fn start_global(
        &mut self, definition_id: DefinitionId, name: Name, generic_count: u32, typ: Type,
    ) -> (Option<Definition>, BlockId) {
        // Safety: This function must always be paired with [Self::end_global]
        let previous_function = self.current_function.take();
        let previous_block = std::mem::replace(&mut self.current_block, BlockId::ENTRY_BLOCK);

        // This definition may have been referenced before it was defined
        self.external.remove(&definition_id);

        self.current_function = Some(Definition::new(name, definition_id, generic_count, typ));
        (previous_function, previous_block)
    }

    fn end_global(&mut self, start_global_state: (Option<Definition>, BlockId)) -> DefinitionId {
        // Safety: This function must always be paired with [Self::start_global]
        let mut finished_function = std::mem::replace(&mut self.current_function, start_global_state.0).unwrap();
        finished_function.self_tail_calls_to_jumps();

        let definition_id = finished_function.id;
        self.current_block = start_global_state.1;

        self.finished_functions.insert(definition_id, finished_function);
        definition_id
    }

    fn lambda(
        &mut self, lambda: &cst::Lambda, name_id: Option<NameId>, name: Option<Name>, expr: ExprId, is_global: bool,
    ) -> Value {
        self.lambda_impl(lambda, name_id, name, expr, is_global, None, false)
    }

    /// When `handle_body_handler_name` is `Some(h)`, this lambda is the body of a `handle` expression.
    /// Inject a prelude that loads the capability from the coroutine's user_data and binds it
    /// to `h` in `local_variables` so the body's references to `h` resolve.
    ///
    /// `is_handler_branch` and `handle_body_handler_name` both suppress capability parameters.
    fn lambda_impl(
        &mut self, lambda: &cst::Lambda, name_id: Option<NameId>, name: Option<Name>, expr: ExprId, is_global: bool,
        handle_body_handler_name: Option<NameId>, is_handler_branch: bool,
    ) -> Value {
        let name = name.unwrap_or_else(|| Arc::new("lambda".to_string()));
        let suppress_capabilities = handle_body_handler_name.is_some() || is_handler_branch;

        // A suppressed lambda routes capabilities through the environment instead of an evidence parameter.
        let signature = self.lambda_signature(expr, lambda, is_handler_branch, !suppress_capabilities);
        let LambdaSignature { effects, parameter_types, evidence_type, function_type: full_type } = signature;

        // Resolved against the enclosing scope's still-current tables, before they're taken below.
        let needed_capabilities = if suppress_capabilities {
            self.suppressed_lambda_needed_capabilities(&effects, handle_body_handler_name)
        } else {
            Vec::new()
        };

        let needed_capability_values = mapvec(&needed_capabilities, |(_, v)| *v);

        // A suppressed lambda must use its environment to capture the evidence holding the row
        // generics it forwards.
        let forwards_generics = evidence::rest_count(evidence::entries(&evidence_type)) > 0;
        let forwarded_evidence = (suppress_capabilities && forwards_generics).then(|| self.own_evidence_value());
        let forwarded_evidence_type = forwarded_evidence.map(|value| self.type_of_value(&value));

        let full_type = self.extend_environment_with_capabilities(full_type, &needed_capability_values);
        let full_type = self.extend_environment_with_fields(full_type, forwarded_evidence_type.clone());
        let Type::Function(function_type) = &full_type else { unreachable!("Lambda does not have a function type") };

        // Lambdas aren't really generic but they may capture generics from their containing
        // function. Marking them as generic here effectively hoists out the generic parameters.
        // It also means we have to instantiate lambdas when they're used with the current generic
        // parameters.
        let generics_count = self.generics_in_scope.len() as u32;

        // A closure holds its own copy of each variable it captures by value. If the original
        // variable has a slot, the copy needs one too since it may be assigned to or captured by
        // reference in a nested closure.
        let context = self.context();
        let reference_captures = self.reference_captures.get_or_init(|| context.names_captured_by_reference());
        let needs_slot = |name: &NameId| self.slot_locals.contains(name) || reference_captures.contains(name);
        let captured = context.get_closure_environment(expr).into_iter().flatten();
        let (copied, by_reference): (Vec<NameId>, Vec<NameId>) =
            captured.copied().partition(|name| context.captures_by_value(expr, *name));
        let copied_slots: Vec<NameId> = copied.into_iter().filter(|name| needs_slot(name)).collect();

        let saved_scope = self.take_scope();

        let mut captured_values = needed_capability_values.clone();
        captured_values.extend(forwarded_evidence);

        let id = self.definition_id_for(name_id);
        self.new_definition(id, name.clone(), generics_count, full_type.clone(), |this| {
            // This needs to be set first since binding `resume` may already move it into a slot
            if is_handler_branch {
                let resume = lambda.parameters.len() as u32 - 1;
                this.primitive_resume = Some(Value::Parameter(this.current_block, resume));
            }
            let parameters = this.bind_lambda_parameters(&lambda.parameters, &parameter_types);
            assert!(!is_handler_branch || this.primitive_resume == parameters.last().copied());

            if !suppress_capabilities {
                this.bind_own_evidence(evidence_type.clone());
            }

            let free_vars = this.context().get_closure_environment(expr);
            let has_captures = free_vars.is_some() || !needed_capabilities.is_empty() || forwarded_evidence.is_some();
            let pushed_capability_count = if suppress_capabilities { 0 } else { 1 };
            let env_param_index = lambda.parameters.len() as u32 + pushed_capability_count;
            if has_captures {
                if let Some(env) = function_type.environment() {
                    this.push_parameter(env.clone());
                }

                let empty_free_vars = BTreeSet::new();
                let free_vars = free_vars.unwrap_or(&empty_free_vars);
                let environment = Value::Parameter(this.current_block, env_param_index);
                this.unpack_closure_environment(
                    free_vars.iter().copied(),
                    &needed_capabilities,
                    forwarded_evidence_type.as_ref(),
                    environment,
                    !suppress_capabilities,
                );

                // Variables captured by reference are pointers to the original variable
                this.slot_locals.extend(by_reference.iter().copied());
                for var in &copied_slots {
                    this.give_slot(*var);
                }
            }

            // For a `handle` expression's body lambda, bind `h` to a placeholder [Instruction::Capability].
            // The lowering passes are responsible for replacing it.
            if let Some(handler_name) = handle_body_handler_name {
                let handled = this.handled_effect(handler_name);
                let h_type = this.effect_capability_tuple_type_of(&handled);
                let cap = this.push_instruction(Instruction::Capability, h_type);
                this.local_variables.insert(handler_name, cap);
                this.capabilities.push((this.convert_context().effect_key(&handled), cap));
            }

            // Bind the self-reference so recursive calls within the body can resolve to Origin::Local.
            if let Some(self_name_id) = name_id {
                let self_def_id = this.current_function.as_ref().unwrap().id;
                let mut self_value = Value::Definition(self_def_id);
                if has_captures {
                    let environment = Value::Parameter(this.current_block, env_param_index);
                    self_value = this.push_instruction(
                        Instruction::PackClosure { function: self_value, environment },
                        full_type.clone(),
                    );
                }
                this.local_variables.insert(self_name_id, self_value);
            }

            let return_value = this.expression(lambda.body);
            this.terminate_block(TerminatorInstruction::Return(return_value));
        });

        self.restore_scope(saved_scope);

        // Re-read the type from the finished definition rather than reusing the one computed
        // before the body was built.
        let full_type = self.finished_functions[&id].typ.clone();

        // Generic lambdas inherit generics from the surrounding context; instantiate manually.
        let mut value = if is_global {
            self.make_definition_value(id, name, full_type.clone())
        } else {
            self.instantiate_in_scope(id, name, full_type.clone())
        };
        let free_vars = self.context().get_closure_environment(expr).cloned();
        if free_vars.is_some() || !captured_values.is_empty() {
            let free_vars = free_vars.unwrap_or_default();
            let environment = self.pack_closure_environment(expr, &free_vars, &captured_values, !suppress_capabilities);
            value = self.push_instruction(Instruction::PackClosure { function: value, environment }, full_type);
        }
        value
    }

    /// Packs each given variable, plus any needed capability values, into a closure environment tuple.
    ///
    /// If `nested` is set, this is a closure's environment rather than that of a `handle` body or
    /// branch. These are laid out to match their type: either the single capture, or a pair of the
    /// first capture and the environment of the remaining captures.
    fn pack_closure_environment(
        &mut self, closure: ExprId, free_vars: &BTreeSet<NameId>, capability_values: &[Value], nested: bool,
    ) -> Value {
        assert!(!free_vars.is_empty() || !capability_values.is_empty());

        let mut values = mapvec(free_vars, |var| {
            let value = *self.local_variables.get(var).unwrap();
            let has_slot = self.slot_locals.contains(var);
            let value = if has_slot { value } else { self.captured_resume(*var, value) };
            let by_reference = !self.context().captures_by_value(closure, *var);

            match (by_reference, has_slot) {
                (true, true) | (false, false) => value,
                // This only happens for variables bound without a pattern, such as a `for` loop variable,
                // which won't have a slot yet. We give it one here, but the variable still owns the value
                // since the closure only reads it.
                (true, false) => self.push_instruction(Instruction::immutable_slot(value), Type::POINTER),
                // Captured by value: load the variable's current value from its slot
                (false, true) => {
                    let tc_type = &self.types.result.maps.name_types[var];
                    let val_type = self.convert_type(tc_type, None);
                    self.push_instruction(Instruction::Deref(value), val_type)
                },
            }
        });
        if nested {
            assert!(capability_values.is_empty(), "only a `handle` captures capabilities");
            let mut values = values.into_iter().rev();
            let last = values.next().expect("a closure captures at least one value");
            return values.fold(last, |rest, value| self.make_tuple(vec![value, rest]));
        }
        values.extend_from_slice(capability_values);
        self.make_tuple(values)
    }

    /// A handler branch's `resume` is a coroutine primitive which takes no evidence, despite what
    /// its type says. Code calling `resume` directly accounts for this, but a lambda capturing it
    /// only knows its type. So if `value` (the variable `name`) is that `resume`, we return a
    /// closure matching its type to be captured instead.
    fn captured_resume(&mut self, name: NameId, value: Value) -> Value {
        if self.primitive_resume != Some(value) {
            return value;
        }
        let primitive_type = self.type_of_value(&value);
        let uniform_type = self.convert_type(&self.types.result.maps.name_types[&name], None);
        let (Type::Function(primitive), Type::Function(uniform)) = (&primitive_type, &uniform_type) else {
            unreachable!("`resume` is not a function")
        };
        let parameters = uniform.parameters.clone();
        let return_type = uniform.return_type.clone();
        let argument_count = primitive.parameters.len();

        // The closure's environment is a pointer, so store `resume` in the branch's frame for it to
        // read from
        let slot = self.push_instruction(Instruction::immutable_slot(value), Type::POINTER);
        let wrapper_type = Type::Function(Arc::new(FunctionType {
            parameters: parameters.clone(),
            environment: Type::POINTER,
            return_type: return_type.clone(),
        }));

        let generics_count = self.generics_in_scope.len() as u32;
        let wrapper_name = Arc::new("resume_wrapper".to_string());
        let id = next_definition_id();
        self.new_isolated_definition(id, wrapper_name.clone(), generics_count, wrapper_type.clone(), |this| {
            let arguments = this.push_capability_parameters(&parameters)[..argument_count].to_vec();
            this.push_parameter(Type::POINTER);
            let environment = Value::Parameter(this.current_block, parameters.len() as u32);
            let resume = this.push_instruction(Instruction::Deref(environment), primitive_type.clone());
            let call = Instruction::CallClosure { closure: resume, arguments };
            let result = this.push_instruction(call, return_type.clone());
            this.terminate_block(TerminatorInstruction::Return(result));
        });
        let function = self.instantiate_in_scope(id, wrapper_name, wrapper_type);
        self.push_instruction(Instruction::PackClosure { function, environment: slot }, uniform_type)
    }

    /// Unpack a closure environment parameter, binding each captured name, needed capability and
    /// forwarded evidence to its value. Each unpacked capability is pushed onto `self.capabilities` in order.
    fn unpack_closure_environment(
        &mut self, free_vars: impl ExactSizeIterator<Item = NameId>, capabilities: &[(EffectKey, Value)],
        forwarded_evidence: Option<&Type>, env_value: Value, nested: bool,
    ) {
        let free_vars_len = free_vars.len();
        if nested {
            // See [Self::pack_closure_environment]
            let mut rest = env_value;
            for (i, var) in free_vars.enumerate() {
                let value = if i + 1 == free_vars_len {
                    rest
                } else {
                    let Type::Tuple(pair) = self.type_of_value(&rest) else { unreachable!() };
                    let first =
                        self.push_instruction(Instruction::IndexTuple { tuple: rest, index: 0 }, pair[0].clone());
                    rest = self.push_instruction(Instruction::IndexTuple { tuple: rest, index: 1 }, pair[1].clone());
                    first
                };
                let existing = self.local_variables.insert(var, value);
                assert!(existing.is_none(), "Closure is overwriting values from the outer scope");
            }
            return;
        }
        let Type::Tuple(env_fields) = self.type_of_value(&env_value) else { unreachable!() };
        let expected_len = free_vars_len + capabilities.len() + forwarded_evidence.is_some() as usize;
        assert_eq!(env_fields.len(), expected_len);

        for (i, (var, env_field)) in free_vars.zip(env_fields.iter().cloned()).enumerate() {
            let index = Instruction::IndexTuple { tuple: env_value, index: i as u32 };
            let result = self.push_instruction(index, env_field);
            let existing = self.local_variables.insert(var, result);
            assert!(existing.is_none(), "Closure is overwriting values from the outer scope");
        }
        for (i, (key, _)) in capabilities.iter().enumerate() {
            let field_ty = env_fields[free_vars_len + i].clone();
            let index = Instruction::IndexTuple { tuple: env_value, index: (free_vars_len + i) as u32 };
            let result = self.push_instruction(index, field_ty);
            self.capabilities.push((key.clone(), result));
        }
        if forwarded_evidence.is_some() {
            let index = free_vars_len + capabilities.len();
            let field_type = env_fields[index].clone();
            let instruction = Instruction::IndexTuple { tuple: env_value, index: index as u32 };
            self.own_evidence = Some(self.push_instruction(instruction, field_type));
        }
    }

    fn if_(&mut self, if_: &cst::If, expr: ExprId) -> Value {
        let condition = self.expression(if_.condition);

        // Without an `else` we still may need to run drops on the implicit else branch, so we
        // always create an else block and have both branches join after it
        let otherwise = self.context().drops().get(DropSlot::Otherwise(expr));
        let then = self.push_block_no_params();
        let else_ = self.push_block_no_params();
        let end = if if_.else_.is_some() || !otherwise.is_empty() { self.push_block_no_params() } else { else_ };
        self.terminate_block(TerminatorInstruction::if_(condition, then, else_, end));

        self.switch_to_block(then);
        let then_value = self.expression(if_.then);

        if let Some(else_expr) = if_.else_ {
            let result_type = self.expr_type(expr);
            self.terminate_block(TerminatorInstruction::jmp(end, then_value));

            self.switch_to_block(else_);
            let else_value = self.expression(else_expr);
            self.terminate_block(TerminatorInstruction::jmp(end, else_value));
            self.switch_to_block(end);
            self.push_parameter(result_type);
            Value::Parameter(end, 0)
        } else {
            self.terminate_block(TerminatorInstruction::jmp_no_args(end));
            if end != else_ {
                self.switch_to_block(else_);
                self.run_drops(otherwise);
                self.terminate_block(TerminatorInstruction::jmp_no_args(end));
            }
            self.switch_to_block(end);
            Value::Unit
        }
    }

    /// Compile a chain. Each [cst::Expr::Fallthrough] within `chain.body` jumps to `chain.else_`.
    fn chain(&mut self, chain: &cst::Chain, expr: ExprId) -> Value {
        let else_ = self.push_block_no_params();
        let end = self.push_block_no_params();
        let result_type = self.expr_type(expr);

        self.chain_targets.push(else_);
        let body_value = self.expression(chain.body);
        self.chain_targets.pop();
        self.terminate_block(TerminatorInstruction::jmp(end, body_value));

        self.switch_to_block(else_);
        let else_value = self.expression(chain.else_);
        self.terminate_block(TerminatorInstruction::jmp(end, else_value));

        self.switch_to_block(end);
        self.push_parameter(result_type);
        Value::Parameter(end, 0)
    }

    fn fallthrough(&mut self, expr: ExprId) -> Value {
        let else_ = *self.chain_targets.last().expect("`Fallthrough` outside of a chain");
        self.run_drops_at(DropSlot::BeforeJump(expr));
        self.terminate_block(TerminatorInstruction::jmp_no_args(else_));
        Value::Error
    }

    fn match_(&mut self, expr: ExprId) -> Value {
        match self.context().decision_tree(expr) {
            Some((define_match_var, tree)) => {
                self.expression(*define_match_var);
                self.decision_tree(tree.clone(), expr)
            },
            None => Value::Error,
        }
    }

    fn decision_tree(&mut self, tree: DecisionTree, match_expr: ExprId) -> Value {
        match tree {
            DecisionTree::Success(expr) => self.expression(expr),
            // Expect an error to already be issued
            DecisionTree::Failure { .. } => Value::Error,
            DecisionTree::Guard { condition, then, else_ } => self.match_if_guard(condition, then, *else_, match_expr),
            DecisionTree::Switch(tag, cases, else_) => self.switch(tag, cases, else_, match_expr),
        }
    }

    /// Almost identical to an if-then-else, the main difference being the else is required
    /// and is of type [DecisionTree]
    fn match_if_guard(
        &mut self, condition: ExprId, then_expr: ExprId, else_tree: DecisionTree, match_expr: ExprId,
    ) -> Value {
        let then = self.push_block_no_params();
        let else_ = self.push_block_no_params();

        let result_type = self.expr_type(match_expr);
        let end = self.push_block(vec![result_type]);

        let condition = self.expression(condition);
        self.terminate_block(TerminatorInstruction::if_(condition, then, else_, else_));

        self.switch_to_block(then);
        let then_value = self.expression(then_expr);
        self.terminate_block(TerminatorInstruction::jmp(end, then_value));

        self.switch_to_block(else_);
        let else_value = self.decision_tree(else_tree, match_expr);
        self.terminate_block(TerminatorInstruction::jmp(end, else_value));

        self.switch_to_block(end);
        Value::Parameter(end, 0)
    }

    fn switch(&mut self, tag: PathId, cases: Vec<Case>, else_: Option<Box<DecisionTree>>, match_expr: ExprId) -> Value {
        let path_type = self.types.result.maps.path_types[&tag].clone();
        let value = self.variable(tag);
        let outer = self.matched(value, &path_type);
        let matched_type = path_type.reference_element(&self.types.bindings).map_or(path_type, |(_, element)| element);
        let with_field_count = self.convert_context().common_field_count_of_type(&matched_type);
        let value_being_matched = self.unwrap_hoisted_common_fields(&outer, with_field_count);
        let int_value = self.extract_tag_value(&value_being_matched);
        let start = self.current_block;

        // The case key must be the actual value to compare against `int_value`. For variants
        // the tag value is the variant index; for int constants it's the constant itself.
        let case_blocks = mapvec(cases.iter(), |case| {
            let key = match &case.constructor {
                Constructor::False | Constructor::Unit => 0,
                Constructor::True => 1,
                Constructor::Int(value) => *value,
                Constructor::Variant(_, variant_index) => *variant_index as u64,
                // Range constructors aren't lowered through a Switch directly; if we ever
                // encounter one here it's a compiler bug.
                Constructor::Range(_, _) => unreachable!("Range constructor in MIR switch lowering"),
            };
            (key, (self.push_block_no_params(), None))
        });

        let result_type = self.expr_type(match_expr);
        let end = self.push_block(vec![result_type]);

        for ((_, (case_block, _)), case) in case_blocks.iter().zip(cases) {
            self.switch_to_block(*case_block);

            if !case.arguments.is_empty() || case.whole_value.is_some() {
                let Constructor::Variant(_, variant_index) = &case.constructor else {
                    unreachable!("For this constructor to define arguments it must be a Constructor::Variant")
                };

                // Cast the whole value being matched `(tag, union)` to `(tag, this_variant)`
                // and extract the variant from the tuple.
                let variant = self.extract_variant(&value_being_matched, *variant_index);
                // `case.arguments` has one entry per declared field, including any from a with-clause
                let own_count = case.arguments.len() - with_field_count;

                // `Circle ..c` binds the whole variant directly
                if let Some(whole_value) = case.whole_value
                    && let Some(origin) = self.context().path_origin(whole_value)
                {
                    let whole =
                        self.reconstruct_whole_variant(&variant, &outer, own_count, with_field_count, whole_value);
                    self.define_variable(origin, whole);
                }

                // And for each variable, extract the relevant field of the variant.
                // with-clause fields get extracted from outer_value instead
                for (i, argument) in case.arguments.iter().enumerate() {
                    if let Some(origin) = self.context().path_origin(*argument) {
                        let field = if i < own_count {
                            self.matched_field(&variant, i as u32)
                        } else {
                            self.matched_field(&outer, (i - own_count) as u32)
                        };
                        self.define_variable(origin, field.value);
                    }
                }
            }

            let result = self.decision_tree(case.body, match_expr);
            self.terminate_block(TerminatorInstruction::jmp(end, result));
        }

        let else_block = self.push_block_no_params();
        self.switch_to_block(else_block);
        let terminator = match else_ {
            Some(else_) => {
                let result = self.decision_tree(*else_, match_expr);
                TerminatorInstruction::jmp(end, result)
            },
            None => TerminatorInstruction::Unreachable,
        };
        self.terminate_block(terminator);

        self.switch_to_block(start);
        self.terminate_block(TerminatorInstruction::Switch {
            int_value,
            cases: case_blocks,
            else_: (else_block, None),
            end,
        });
        self.switch_to_block(end);
        Value::Parameter(end, 0)
    }

    /// `value` of type `typ` to match on, or a pointer to it if `typ` is a reference
    fn matched(&mut self, value: Value, typ: &TCType) -> Matched {
        match typ.reference_element(&self.types.bindings) {
            Some((_, element)) => {
                let (value, layout) = self.field_access_target(&element, value);
                Matched { value, pointee: Some(layout) }
            },
            None => Matched { value: self.deref_if_shared(value, typ), pointee: None },
        }
    }

    /// The layout of the value `matched` holds or points to
    fn matched_layout(&self, matched: &Matched) -> Type {
        matched.pointee.clone().unwrap_or_else(|| self.type_of_value(&matched.value))
    }

    /// Field `index` of `matched`, or a pointer to it if `matched` is a pointer
    fn matched_field(&mut self, matched: &Matched, index: u32) -> Matched {
        let layout = self.matched_layout(matched);
        let field_type = Self::tuple_field_type(&layout, index as usize);
        match matched.pointee {
            None => {
                let value = self.push_instruction(Instruction::IndexTuple { tuple: matched.value, index }, field_type);
                Matched { value, pointee: None }
            },
            Some(_) => {
                let value = self.field_pointer(matched.value, &layout, index);
                Matched { value, pointee: Some(field_type) }
            },
        }
    }

    /// The value `matched` holds or points to
    fn load_matched(&mut self, matched: Matched) -> Value {
        match matched.pointee {
            Some(pointee) => self.push_instruction(Instruction::Deref(matched.value), pointee),
            None => matched.value,
        }
    }

    fn extract_tag_value(&mut self, matched: &Matched) -> Value {
        match self.matched_layout(matched) {
            Type::Primitive(PrimitiveType::Unit) => Value::tag_value(0),
            Type::Primitive(_) => self.load_matched(matched.clone()),
            Type::Tuple(fields) => {
                if fields.is_empty() {
                    unreachable!("Cannot match on an empty tuple")
                }
                // Tagged unions have the form `(u8_tag, Union[...])`. For product
                // types (pairs, structs) there is always exactly one case, so return
                // a constant 0 so the switch always selects case 0.
                if fields.len() == 2 && matches!(fields[1], Type::Union(_)) {
                    let tag = self.matched_field(matched, 0);
                    self.load_matched(tag)
                } else {
                    Value::tag_value(0)
                }
            },
            Type::Union(_) => unreachable!("Cannot match on a raw union type"),
            Type::Function(_) => unreachable!("Cannot match on a function type"),
            Type::Generic(_) => unreachable!("Cannot match on a generic type"),
            Type::Evidence(_) => unreachable!("Cannot match on evidence"),
            Type::Array { .. } => unreachable!("Cannot match on an array type"),
            Type::U32(_) => unreachable!("Cannot match on a type-level integer"),
        }
    }

    /// Cast & Extract the variant value from the given `(tag, union)` tuple,
    /// or return the product type value directly if it has no union tag.
    /// Returns the variant (as a tuple, no longer a union).
    fn extract_variant(&mut self, matched: &Matched, variant_index: usize) -> Matched {
        let Type::Tuple(fields) = self.matched_layout(matched) else {
            unreachable!("Only `(tag, union)` tuples may have fields to extract")
        };

        // Tagged unions have the form `(u8_tag, Union[...])` while
        // product types are plain tuples and should be returned directly
        let Some(Type::Union(variants)) = fields.get(1).filter(|_| fields.len() == 2) else {
            return matched.clone();
        };

        let variant_type = variants
            .get(variant_index)
            .unwrap_or_else(|| {
                unreachable!("Expected variant index {variant_index} but only had {} variants", variants.len())
            })
            .clone();

        let union = self.matched_field(matched, 1);
        match union.pointee {
            // Each variant starts at the union's address
            Some(_) => Matched { value: union.value, pointee: Some(variant_type) },
            None => {
                let value = self.push_instruction(Instruction::Transmute(union.value), variant_type);
                Matched { value, pointee: None }
            },
        }
    }

    /// If hoisted, indexes into the last field to get the inner `(tag, Union)` pair.
    /// Callers should pass the result to `extract_tag_value`/`extract_variant`.
    fn unwrap_hoisted_common_fields(&mut self, outer: &Matched, with_field_count: usize) -> Matched {
        if with_field_count == 0 {
            return outer.clone();
        }
        let Type::Tuple(fields) = self.matched_layout(outer) else {
            unreachable!("A union type with common fields must convert to a hoisted tuple layout")
        };
        self.matched_field(outer, (fields.len() - 1) as u32)
    }

    /// Combines `variant` with the with-clause fields in `outer`
    fn reconstruct_whole_variant(
        &mut self, variant: &Matched, outer: &Matched, own_count: usize, with_field_count: usize, target_path: PathId,
    ) -> Value {
        if with_field_count == 0 {
            return variant.value;
        }
        debug_assert!(matches!(self.matched_layout(outer), Type::Tuple(fields) if fields.len() > with_field_count));

        let mut fields = Vec::with_capacity(own_count + with_field_count);
        for i in 0..own_count {
            let field = self.matched_field(variant, i as u32);
            fields.push(self.load_matched(field));
        }
        for j in 0..with_field_count {
            let field = self.matched_field(outer, j as u32);
            fields.push(self.load_matched(field));
        }

        let target_type = self.convert_path_type(target_path);
        self.push_instruction(Instruction::MakeTuple(fields), target_type)
    }

    fn handle(&mut self, handle: &cst::Handle, expr: ExprId) -> Value {
        let result_type = self.expr_type(expr);

        // The parser wraps the handled expression in `fn () -> <body>` so it can serve as a
        // coroutine entry. Build that body lambda with a prelude that loads `h` from the
        // coroutine's user_data.
        let body = match &self.context()[handle.expression] {
            cst::Expr::Lambda(body_lambda) => {
                let body_lambda = body_lambda.clone();
                self.lambda_impl(&body_lambda, None, None, handle.expression, false, Some(handle.handler_name), false)
            },
            _ => unreachable!("handle.expression should be a Lambda after parsing"),
        };

        let mut cases = mapvec(&handle.cases, |(pattern, branch)| {
            let (effect_op, op_index) =
                self.try_resolve_effect_op(pattern.function).expect("Couldn't find effect op in MIR handle");
            self.effect_op_indices.insert(effect_op, op_index);
            let handler = match &self.context()[*branch] {
                cst::Expr::Lambda(branch_lambda) => {
                    let branch_lambda = branch_lambda.clone();
                    self.lambda_impl(&branch_lambda, None, None, *branch, false, None, true)
                },
                _ => unreachable!("handler branch should be a Lambda after parsing"),
            };
            (op_index, crate::mir::HandlerCase { effect_op, handler })
        });
        cases.sort_by_key(|(op_index, _)| *op_index);
        let cases = mapvec(cases, |(_, case)| case);

        self.push_instruction(Instruction::Handle { body, cases }, result_type)
    }

    fn reference(&mut self, reference: &cst::Reference) -> Value {
        let rhs = reference.rhs;
        if reference.implicit {
            let bindings = &self.types.bindings;
            if self.types.result.maps.expr_types[&rhs].reference_element(bindings).is_some() {
                return self.expression(rhs);
            }
        }
        if self.is_addressable(rhs) {
            return self.address_of(rhs);
        }

        // Not addressable, likely a temporary, so stack-allocate it
        let value = self.expression(rhs);
        let slot = self.push_instruction(Instruction::slot(value), Type::POINTER);

        // The temporary may be mutated through the reference, so we drop it from its slot
        // rather than dropping the original value
        if let Some(name) = self.context().drops().temporary(rhs) {
            self.local_variables.insert(name, slot);
            self.slot_locals.insert(name);
        }
        slot
    }

    /// True if `expr` denotes existing addressable storage
    fn is_addressable(&self, expr: ExprId) -> bool {
        match self.classify_lhs(expr) {
            LhsKind::LocalVar(name) => self.slot_locals.contains(&name),
            LhsKind::Annotation(inner) | LhsKind::FieldAccess(inner, _) => self.is_addressable(inner),
            LhsKind::DerefCall(_) | LhsKind::Other => false,
        }
    }

    /// Classify an assignment/reference-target expression shape.
    fn classify_lhs(&self, expr: ExprId) -> LhsKind {
        match &self.context()[expr] {
            cst::Expr::Variable(path_id) => match self.context().path_origin(*path_id) {
                Some(Origin::Local(name)) => LhsKind::LocalVar(name),
                _ => LhsKind::Other,
            },
            cst::Expr::Call(call) => LhsKind::DerefCall(call.arguments[0].expr),
            cst::Expr::TypeAnnotation(ta) => LhsKind::Annotation(ta.lhs),
            cst::Expr::MemberAccess(ma) => LhsKind::FieldAccess(ma.object, expr),
            _ => LhsKind::Other,
        }
    }

    /// The pointer an assignment to `lhs` stores into
    fn lhs_as_pointer(&mut self, lhs: ExprId) -> Value {
        let lhs_type = self.types.result.maps.expr_types[&lhs].follow(&self.types.bindings);
        let already_pointer = self.shared_mut_inner_layout_of(lhs_type).is_some()
            || lhs_type.reference_or_pointer_element(&self.types.bindings).is_some();
        if already_pointer {
            return self.expression(lhs);
        }
        self.address_of(lhs)
    }

    /// Follow each reference in `element` to find the innermost non-reference type, returning it
    /// along with a pointer to it. This lets a field access on a reference to a reference reach
    /// the fields of the innermost value.
    fn innermost_referent(&mut self, mut element: TCType, mut pointer: Value) -> (TCType, Value) {
        while let Some(inner) = element.follow(&self.types.bindings).reference_or_pointer_element(&self.types.bindings)
        {
            let inner = inner.clone();
            pointer = self.push_instruction(Instruction::Deref(pointer), Type::POINTER);
            element = inner;
        }
        (element, pointer)
    }

    /// The address of the existing storage `expr` denotes. This never reads through a reference
    /// stored in `expr`, so for a `var` holding a reference it yields the variable's own slot.
    fn address_of(&mut self, expr: ExprId) -> Value {
        match self.classify_lhs(expr) {
            LhsKind::LocalVar(name) => {
                *self.local_variables.get(&name).expect("address_of: mutable local variable not found")
            },
            LhsKind::DerefCall(ptr_expr) => self.expression(ptr_expr),
            LhsKind::Annotation(inner) => self.address_of(inner),
            LhsKind::FieldAccess(object_expr, field_expr) => {
                let struct_ptr = self.lhs_as_pointer(object_expr);
                let index = self.context().member_access_index(field_expr).unwrap_or(u32::MAX);

                let struct_type = self.types.result.maps.expr_types[&object_expr].follow(&self.types.bindings);
                let (struct_ptr, struct_type) = if let Some(inner) = self.shared_mut_inner_layout_of(struct_type) {
                    (struct_ptr, inner)
                } else {
                    let element = struct_type.reference_or_pointer_element(&self.types.bindings).unwrap_or(struct_type);
                    let (element, struct_ptr) = self.innermost_referent(element.clone(), struct_ptr);
                    self.field_access_target(&element, struct_ptr)
                };
                self.field_pointer(struct_ptr, &struct_type, index)
            },
            LhsKind::Other => todo!("unhandled assignment LHS"),
        }
    }

    fn assignment(&mut self, assignment: &cst::Assignment, expr: ExprId) -> Value {
        let pointer = self.lhs_as_pointer(assignment.lhs);

        let value = if let Some((_, op_expr)) = assignment.op {
            // Compound assignment: load current value, apply operator, then store.
            let value_type = self.compound_assign_value_type(assignment.lhs);
            let current = self.push_instruction(Instruction::Deref(pointer), value_type.clone());
            let rhs = self.expression(assignment.rhs);

            let callee = self.callee(op_expr);
            self.emit_callee_call(op_expr, callee, vec![current, rhs], value_type)
        } else {
            let rhs = self.expression(assignment.rhs);

            // Overwriting a whole `shared mut` cell: copy the RHS's contents into the LHS rather than rebinding the pointer.
            let lhs_type = self.types.result.maps.expr_types[&assignment.lhs].follow(&self.types.bindings);
            match self.shared_mut_inner_layout_of(lhs_type) {
                Some(inner_layout) => self.push_instruction(Instruction::Deref(rhs), inner_layout),
                None => rhs,
            }
        };

        // Drop the old value only after evaluating the new one since the new value may read it
        self.run_drops_at(DropSlot::BeforeStore(expr));
        self.push_instruction(Instruction::Store { pointer, value }, Type::UNIT);
        Value::Unit
    }

    /// Get the value type for the LHS of a compound assignment.
    /// If the LHS has a reference type, returns the inner element type.
    fn compound_assign_value_type(&self, lhs: ExprId) -> Type {
        let lhs_type = &self.types.result.maps.expr_types[&lhs];

        match lhs_type.reference_element(&self.types.bindings) {
            Some((_, element)) => self.convert_type(&element, None),
            None => self.convert_type(lhs_type, None),
        }
    }

    fn constructor(&mut self, constructor: &cst::Constructor, expr: ExprId) -> Value {
        let field_values = self.constructor_fields(constructor, expr, |this, _, field, _| this.expression(field));
        self.make_tuple(field_values)
    }

    /// Lower each field of the constructor `expr` with `lower_field`, which is given the field's name,
    /// expression and index in the type's declaration order. Returns the fields in declaration order.
    fn constructor_fields(
        &mut self, constructor: &cst::Constructor, expr: ExprId,
        mut lower_field: impl FnMut(&mut Self, NameId, ExprId, u32) -> Value,
    ) -> Vec<Value> {
        // We must be careful here so that we can still produce MIR even if type-checking failed
        let no_order = BTreeMap::new();
        let field_order = self.context().constructor_field_order(expr).unwrap_or(&no_order);

        // Side-effects are executed in source order but the type must
        // be packed in declaration order. So re-order fields afterward.
        let mut fields = mapvec(&constructor.fields, |(name, field)| {
            let index = field_order.get(name).copied().unwrap_or(0);
            (index, lower_field(self, *name, *field, index))
        });
        fields.sort_unstable_by_key(|(index, _)| *index);
        mapvec(fields, |(_, value)| value)
    }

    /// Pack `values` into a tuple
    fn make_tuple(&mut self, values: Vec<Value>) -> Value {
        let tuple_type = Type::tuple(mapvec(&values, |value| self.type_of_value(value)));
        self.push_instruction(Instruction::MakeTuple(values), tuple_type)
    }

    /// Lower the top-level definition of an impl of a trait. An impl without parameters is a global
    /// dictionary, otherwise it is a function taking the impl's parameters and returning a dictionary.
    /// Either way the dictionary is created by [Self::impl_constructor].
    fn impl_definition(&mut self, definition: &cst::Definition, impl_info: &cst::ImplInfo) {
        let name_id = impl_info.name.local_name_id;
        let name = self.context()[name_id].clone();
        let typ = self.types.get_generalized(name_id);
        self.set_generics_in_scope(&typ);
        let generic_count = self.generics_in_scope.len() as u32;
        let id = self.get_definition_id(&impl_info.name);

        let cst::Expr::Lambda(lambda) = &self.context()[definition.rhs] else {
            let typ = self.convert_pattern_type(definition.pattern);
            self.new_definition(id, name, generic_count, typ, |this| {
                let dictionary = this.impl_constructor(impl_info, &[], &[]);
                this.terminate_block(TerminatorInstruction::Result(dictionary));
            });
            return;
        };

        let signature = self.lambda_signature(definition.rhs, lambda, false, true);
        self.new_definition(id, name, generic_count, signature.function_type, |this| {
            let values = this.bind_lambda_parameters(&lambda.parameters, &signature.parameter_types);
            this.bind_own_evidence(signature.evidence_type);
            let dictionary = this.impl_constructor(impl_info, &lambda.parameters, &values);
            this.terminate_block(TerminatorInstruction::Return(dictionary));
        });
    }

    /// Lower the constructor of an impl of a trait. The resulting dictionary holds each of the
    /// trait's members followed by the impl's data, which holds the `values` of the impl's `parameters`.
    /// Each method is lowered to a function taking a pointer to the impl's data as its first
    /// parameter. See [types::ConvertTypeContext::dictionary_type].
    fn impl_constructor(
        &mut self, impl_info: &cst::ImplInfo, parameters: &[cst::Parameter], values: &[Value],
    ) -> Value {
        let expr = impl_info.constructor;
        let cst::Expr::Constructor(constructor) = &self.context()[expr] else {
            unreachable!("an impl's constructor is always a constructor expression")
        };
        let maps = &self.types.result.maps;
        let parameter_types = mapvec(parameters, |parameter| maps.pattern_types[&parameter.pattern].clone());
        let data_type = self.convert_context().impl_data_type(&parameter_types);
        let impl_ = ImplContext { info: impl_info, parameters, data_type };
        let methods =
            self.impl_trait(impl_info).map_or_else(Default::default, |trait_| trait_.method_flags(self.compiler));

        let mut field_values = self.constructor_fields(constructor, expr, |this, name, field, index| {
            if methods.get(index as usize) == Some(true) {
                let name = this.context()[name].clone();
                this.impl_method(field, name, &impl_, index)
            } else {
                this.expression(field)
            }
        });
        field_values.push(self.push_instruction(Instruction::MakeTuple(values.to_vec()), impl_.data_type));
        self.make_tuple(field_values)
    }

    /// The trait an impl implements, if it is an impl of a trait. An impl of any other type is an
    /// ordinary definition, see [type_inference::get_type::trait_impl_of].
    fn impl_trait(&self, impl_info: &cst::ImplInfo) -> Option<TraitDefinition> {
        let typ = self.types.result.maps.expr_types.get(&impl_info.constructor)?;
        typ.trait_application(&self.types.bindings, self.compiler).map(|(trait_, _)| trait_)
    }

    /// Lower an impl's method to a function taking a reference to the impl's data as its first
    /// parameter, followed by the method's own parameters and evidence. Each of the impl's
    /// parameters is read from the impl's data rather than being captured by the method.
    fn impl_method(&mut self, expr: ExprId, name: Name, impl_: &ImplContext, field_index: u32) -> Value {
        let cst::Expr::Lambda(lambda) = &self.context()[expr] else {
            unreachable!("impl methods are lambdas after type inference")
        };
        let signature = self.lambda_signature(expr, lambda, false, true);
        let full_type = types::method_field_type(signature.function_type);

        // The method is generic over the generics in scope
        let id = self.get_impl_method_id(impl_.info.name, field_index);
        let generic_count = self.generics_in_scope.len() as u32;
        self.new_isolated_definition(id, name.clone(), generic_count, full_type.clone(), |this| {
            let data = this.push_capability_parameter(Type::POINTER);
            this.bind_impl_parameters(data, impl_);

            this.bind_lambda_parameters(&lambda.parameters, &signature.parameter_types);
            this.bind_own_evidence(signature.evidence_type);

            let return_value = this.expression(lambda.body);
            this.terminate_block(TerminatorInstruction::Return(return_value));
        });
        self.instantiate_in_scope(id, name, full_type)
    }

    /// Bind each of an impl's parameters to the corresponding field of the impl's data, which `data`
    /// points to. A mutable parameter is copied to the stack, so each call mutates its own copy.
    fn bind_impl_parameters(&mut self, data: Value, impl_: &ImplContext) {
        let Type::Tuple(field_types) = &impl_.data_type else { return };

        for (index, (parameter, field_type)) in impl_.parameters.iter().zip(field_types.iter()).enumerate() {
            let value = self.load_field(data, &impl_.data_type, index as u32, field_type.clone());
            self.bind_parameter(parameter, value);
        }
    }

    /// The signature of the lambda `lambda`, which is the expression `expr`. Its function type takes
    /// the evidence after its parameters if `with_evidence` is set. A handler branch's trailing
    /// `resume` parameter is a coroutine primitive: C-shaped, no evidence.
    fn lambda_signature(
        &self, expr: ExprId, lambda: &cst::Lambda, is_handler_branch: bool, with_evidence: bool,
    ) -> LambdaSignature {
        let tc_function_type = match self.types.result.maps.expr_types[&expr].follow(&self.types.bindings) {
            TCType::Function(tc_function_type) => tc_function_type,
            _ => unreachable!("Lambda does not have a function type"),
        };
        let own_row = self.convert_context().split_row(&tc_function_type.effects);
        let parameter_types = mapvec(lambda.parameters.iter().enumerate(), |(i, parameter)| {
            let parameter_type = &self.types.result.maps.pattern_types[&parameter.pattern];
            if is_handler_branch && i + 1 == lambda.parameters.len() {
                self.convert_context().convert_c_function_type(parameter_type)
            } else {
                self.convert_type(parameter_type, None)
            }
        });
        let evidence_type = self.convert_context().row_evidence_type(&own_row);

        let mut parameters = parameter_types.clone();
        if with_evidence {
            parameters.push(evidence_type.clone());
        }
        let function_type = self.convert_context().build_function_type(tc_function_type, parameters);
        let effects = tc_function_type.effects.clone();
        LambdaSignature { effects, parameter_types, evidence_type, function_type }
    }

    /// Push a parameter for each of a lambda's parameters and bind its pattern to it, returning each
    /// parameter. Mutable parameters are copied to the stack so they can be mutated.
    fn bind_lambda_parameters(&mut self, parameters: &[cst::Parameter], parameter_types: &[Type]) -> Vec<Value> {
        mapvec(parameters.iter().zip(parameter_types), |(parameter, parameter_type)| {
            let parameter_value = self.push_capability_parameter(parameter_type.clone());
            self.bind_parameter(parameter, parameter_value);
            parameter_value
        })
    }

    /// Bind the parameter's pattern to `value`, copying it to the stack if the parameter is mutable
    fn bind_parameter(&mut self, parameter: &cst::Parameter, value: Value) {
        self.bind_pattern(parameter.pattern, value);

        if parameter.is_mutable
            && let Some((_, name_id)) = self.try_find_name(parameter.pattern)
        {
            self.give_slot(name_id);
        }
    }

    /// Push the evidence parameter and register the capability of each effect it holds
    fn bind_own_evidence(&mut self, evidence_type: Type) {
        let evidence = self.push_capability_parameter(evidence_type.clone());
        for (index, entry) in evidence::entries(&evidence_type).iter().enumerate() {
            // A body can't distinguish between several slots for the same effect. The first is the
            // nearest handler, so that is the only one we register.
            if let EvidenceEntry::Capability { key, .. } = entry
                && !self.capabilities.iter().any(|(previous, _)| previous == key)
            {
                let capability = self.lookup_slot(evidence, index);
                self.capabilities.push((key.clone(), capability));
            }
        }
        self.own_evidence = Some(evidence);
    }

    /// Refer to the definition `id` which was created within the current scope and is generic over
    /// the same generics, instantiating it with them.
    fn instantiate_in_scope(&mut self, id: DefinitionId, name: Name, typ: Type) -> Value {
        let value = self.make_definition_value(id, name, typ.clone());
        if self.generics_in_scope.is_empty() {
            value
        } else {
            let bindings = Arc::new(mapvec(0..self.generics_in_scope.len() as u32, |i| Type::Generic(Generic(i))));
            self.push_instruction(Instruction::Instantiate(id, bindings), typ)
        }
    }

    fn quoted(&self, _quoted: &cst::Quoted) -> Value {
        unreachable!("Should never convert a Quoted expr to mir")
    }

    fn return_(&mut self, returned_expression: ExprId, expr: ExprId) -> Value {
        let value = self.expression(returned_expression);
        self.run_drops_at(DropSlot::BeforeJump(expr));
        self.terminate_block(TerminatorInstruction::Return(value));
        // TODO: We'll need to try to filter these return blocks from
        // matches & ifs, and potentially check for instructions after returns.
        Value::Error
    }

    fn extern_(&mut self, extern_: &cst::Extern, id: ExprId) -> Value {
        let typ = self.convert_context().convert_c_function_type(&self.types.result.maps.expr_types[&id]);
        self.push_instruction(Instruction::Extern(extern_.name.clone()), typ)
    }

    /// Deconstructs `matched` as a tuple, binding each element to the corresponding pattern in `args`.
    /// Does nothing if `args` is empty, since there is then nothing to deconstruct.
    fn deconstruct_tuple_pattern_args(&mut self, matched: &Matched, args: &[PatternId]) {
        if args.is_empty() {
            return;
        }
        match self.matched_layout(matched) {
            Type::Union(_variants) => todo!("Deconstruct union"),
            Type::Tuple(_) => {
                for (i, argument) in args.iter().enumerate() {
                    let field = self.matched_field(matched, i as u32);
                    self.bind_pattern(*argument, field.value);
                }
            },
            other => unreachable!("Expected tuple or union when deconstructing pattern, found {other}"),
        }
    }

    /// Bind the given value to the given pattern
    fn bind_pattern(&mut self, pattern: PatternId, value: Value) {
        match &self.context()[pattern] {
            cst::Pattern::Error => unreachable!("Error pattern encountered in bind_pattern"),
            cst::Pattern::Variable(name) => {
                // This may be `None` if we had errors during name resolution
                if let Some(origin) = self.context().name_origin(*name) {
                    self.define_variable(origin, value);
                }
            },
            cst::Pattern::Literal(_) => (),
            cst::Pattern::Constructor(_type, arguments) => {
                let pattern_tc_type = self.types.result.maps.pattern_types[&pattern].clone();
                let matched = self.matched(value, &pattern_tc_type);
                self.deconstruct_tuple_pattern_args(&matched, arguments);
            },
            cst::Pattern::ConstructorRest(_path, args, name) => {
                let pattern_tc_type = self.types.result.maps.pattern_types[&pattern].clone();
                let matched = self.matched(value, &pattern_tc_type);
                self.deconstruct_tuple_pattern_args(&matched, args);

                if let Some(name) = name {
                    if let Some(origin) = self.context().name_origin(*name) {
                        self.define_variable(origin, matched.value);
                    }
                }
            },
            cst::Pattern::TypeAnnotation(pattern, _) => self.bind_pattern(*pattern, value),
            cst::Pattern::Or(_) => {
                unreachable!("OR-patterns must be expanded by the decision tree compiler before MIR lowering")
            },
            cst::Pattern::Alias(name, inner) => {
                if let Some(origin) = self.context().name_origin(*name) {
                    self.define_variable(origin, value);
                }
                self.bind_pattern(*inner, value);
            },
        }
    }

    fn finish(self) -> Mir {
        Mir {
            definitions: self.finished_functions,
            externals: self.external,
            preserved_op_indices: self.effect_op_indices,
        }
        .remove_internal_externs()
    }

    /// Sets [self.generics_in_scope] to a map mapping each generic from the given type to a
    /// `[mir::Generic]` used when translating [type_inference::types::Type]s into [crate::mir::Type]s.
    fn set_generics_in_scope(&mut self, definition_type: &TCType) {
        use type_inference::types::Type;
        self.generics_in_scope.clear();

        if let Type::Forall(generics, _) = definition_type {
            for (i, generic) in generics.iter().enumerate() {
                self.generics_in_scope.insert(*generic, Generic(i as u32));
            }
        }
    }

    /// For type definitions we need to define their constructors. Traits have none since only an
    /// impl can create a dictionary, and effects have no values.
    fn type_definition(&mut self, type_definition: &cst::TypeDefinition) {
        if type_definition.kind.is_ability() {
            return;
        }

        let constructors = match &type_definition.body {
            cst::TypeDefinitionBody::Struct(_) => vec![(type_definition.name, None)],
            cst::TypeDefinitionBody::Enum(variants, _) => {
                if variants.len() == 1 {
                    // `type_body` translates single constructor enums into products, we need to mirror that here
                    vec![(variants[0].0, None)]
                } else {
                    mapvec(variants.iter().enumerate(), |(i, (name, _))| (*name, Some(i.try_into().unwrap())))
                }
            },
            // Aliases are already desugared
            cst::TypeDefinitionBody::Alias(_)
            | cst::TypeDefinitionBody::EffectAlias(_)
            | cst::TypeDefinitionBody::Error => {
                return;
            },
        };

        let with_field_count = type_definition.body.common_fields().len();

        for (constructor_name, tag) in constructors {
            let constructor_type = self.types.get_generalized(constructor_name);
            self.set_generics_in_scope(&constructor_type);

            let parameters = match constructor_type.ignore_forall() {
                TCType::Function(function) => function.parameters.as_slice(),
                _ => &[],
            };

            let shared = type_definition.shared;
            self.define_type_constructor(
                constructor_name,
                &constructor_type,
                parameters,
                tag,
                shared,
                with_field_count,
            );
        }
    }

    fn define_type_constructor(
        &mut self, name_id: NameId, constructor_type: &TCType,
        field_types: &[crate::type_inference::types::ParameterType], tag: Option<u8>, shared: bool,
        with_field_count: usize,
    ) {
        let top_level_name = TopLevelName::new(self.top_level_id, name_id);
        let name = self.context()[name_id].clone();
        let typ = self.convert_type(constructor_type, None);

        // The unboxed layout constructor body builds. For non-shared types this is the same as
        // the final type. For shared types, we wrap this in a pointer at the end.
        let payload_type = if shared {
            let return_typ =
                constructor_type.ignore_forall().return_type().unwrap_or_else(|| constructor_type.ignore_forall());
            self.shared_inner_layout_of(return_typ).unwrap_or_else(|| {
                let name = self.context()[name_id].clone();
                panic!("shared constructor {name} has no inner layout")
            })
        } else {
            typ.function_return_type().cloned().unwrap_or_else(|| typ.clone())
        };

        // A single-variant enum collapses to a flat `Product` regardless of `with_field_count`.
        let with_field_count = if tag.is_some() { with_field_count } else { 0 };

        let raw_union_type = payload_type.without_union_tag_hoisted(with_field_count);
        let generic_count = self.generics_in_scope.len() as u32;
        let is_zero_arg = field_types.is_empty();

        let id = self.get_definition_id(&top_level_name);
        self.new_definition(id, name, generic_count, typ, |this| {
            let mut result = this.build_constructor_payload(
                field_types,
                tag,
                &payload_type,
                raw_union_type,
                name_id,
                with_field_count,
            );
            if shared {
                result = this.push_instruction(Instruction::AllocShared(result), Type::POINTER);
            }

            // 0-arg constructors are globals (`Result` terminator → `is_global()` is true).
            // For shared 0-arg constructors the AllocShared lowers to a backing static in
            // the constant codegen path.
            let terminator = if is_zero_arg { TerminatorInstruction::Result } else { TerminatorInstruction::Return };
            this.terminate_block(terminator(result));
        });
    }

    /// Build the value a constructor returns before any shared-pointer wrap.
    /// Materializes block parameters, packs them into a tuple, and for sum-type
    /// variants transmutes & wraps `(tag, union)`. Trailing with-field parameters
    /// are split off and wrapped around the tagged result instead.
    fn build_constructor_payload(
        &mut self, field_types: &[crate::type_inference::types::ParameterType], tag: Option<u8>, payload_type: &Type,
        raw_union_type: Option<Type>, name_id: NameId, with_field_count: usize,
    ) -> Value {
        let mut field_types = mapvec(field_types, |param| self.convert_type(&param.typ, None));
        let mut fields = mapvec(field_types.iter().enumerate(), |(i, field_type)| {
            self.push_parameter(field_type.clone());
            Value::Parameter(BlockId::ENTRY_BLOCK, i as u32)
        });
        // The (ignored) evidence parameter every function takes.
        if !field_types.is_empty() {
            self.push_parameter(Type::evidence(Vec::new()));
        }

        let k = with_field_count;
        let own_count = fields.len() - k;
        let with_fields = fields.split_off(own_count);
        field_types.truncate(own_count);

        let mut payload = self.push_instruction(Instruction::MakeTuple(fields), Type::tuple(field_types));

        if let Some(tag) = tag {
            let raw_union_type = raw_union_type.unwrap_or_else(|| {
                let name = self.context()[name_id].clone();
                panic!("Failed to unwrap raw union type. Full result type is: {payload_type} for constructor {name}")
            });
            let casted = self.push_instruction(Instruction::Transmute(payload), raw_union_type);
            let tagged_type = if k == 0 {
                payload_type.clone()
            } else {
                match payload_type {
                    Type::Tuple(outer) => outer.last().unwrap().clone(),
                    _ => unreachable!("hoisted union payload type must be a tuple"),
                }
            };
            payload = self.push_instruction(Instruction::MakeTuple(vec![Value::tag_value(tag), casted]), tagged_type);
        }

        if k > 0 {
            let mut outer = with_fields;
            outer.push(payload);
            payload = self.push_instruction(Instruction::MakeTuple(outer), payload_type.clone());
        }

        payload
    }
}
