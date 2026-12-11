//! Translates each top-level item into [Mir](super), in parallel with other items.
//!
//! Each definition is first built as basic blocks, which are natural to build while walking the
//! syntax tree since a block can be jumped to before it is filled in. Once an item is finished, its
//! blocks are turned into nested continuations.
use crate::mir::TypeKind;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock},
};

use dashmap::DashMap;
use inc_complete::DbGet;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    incremental::{GetItem, GetItemRaw, GetTypeBody, OverflowChecks, RawItem, TypeCheck},
    iterator_extensions::mapvec,
    lexer::token::{FloatKind, Integer, IntegerKind},
    mir::{
        Callee, EvidenceItem, HandlerCase, Prim, ResumeUse, UnaryOp, Value, Var, evidence,
        resolve::{Lets, Resolver},
        types::{
            DefinitionId, EffectKey, EvidenceEntry, FloatConstant, FunctionType, Generic, GenericBindings, IntConstant,
            PrimitiveType, Type, identity_bindings, next_definition_id,
        },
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

mod flat;
mod intrinsics;
mod nest;
mod types;

use flat::{Block, BlockId, Definition, FlatProgram, HandleStep, Step, Terminator};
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

/// Shared between the items being built concurrently.
static NAME_IDS: LazyLock<SharedIdsMap> = LazyLock::new(DashMap::new);

/// Look up the Mir function for the entry point of the program with the given main function
pub(crate) fn lookup_entry_point_id(main: &TopLevelName) -> Option<DefinitionId> {
    NAME_IDS.get(&DefinitionKey::EntryPoint(*main)).map(|entry| *entry.value())
}

/// Builds a single item on its own, with the default shared global [SharedIdsMap]
pub(crate) fn build_item<T>(compiler: &T, item_id: TopLevelId) -> Option<crate::mir::Program>
where
    T: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<OverflowChecks>,
{
    let named = types::NamedTypes::default();
    let (flat, _) = build_flat_item(compiler, &NAME_IDS, &named, item_id)?;
    Some(flat.to_mir(named.table))
}

/// Builds every item of the program, with the default shared global [SharedIdsMap]
pub(crate) fn build_program<T>(compiler: &T, items: Vec<TopLevelId>) -> crate::mir::Program
where
    T: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<OverflowChecks> + Sync,
{
    use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
    let named = types::NamedTypes::default();
    let build = |item: &TopLevelId| build_flat_item(compiler, &NAME_IDS, &named, *item);

    // Most of a program is library code it never uses, so only build what main refers to. Without a
    // main there is nowhere to start from, and everything is built.
    let mentions_main = |item: &TopLevelId| {
        let RawItem(_, context) = GetItemRaw(*item).get(compiler);
        context.names.values().any(|name| name.as_str() == "main")
    };
    let mut next: Vec<TopLevelId> = items.iter().copied().filter(mentions_main).collect();
    let build_all = next.is_empty();
    if build_all {
        next = items;
    }

    let mut program = FlatProgram::default();
    let mut seen: FxHashSet<TopLevelId> = next.iter().copied().collect();
    while !next.is_empty() {
        let built: Vec<(FlatProgram, Vec<TopLevelId>)> = next.par_iter().filter_map(build).collect();
        next.clear();
        for (flat, referenced) in built {
            program = program.extend(flat);
            next.extend(referenced.into_iter().filter(|item| !build_all && seen.insert(*item)));
        }
    }
    program.remove_internal_externs().to_mir(named.table)
}

/// Convert the given item to an initial Mir representation. This may be done in parallel with all
/// other items in the program.
///
/// The initial Mir representation has no special handling of generics and requires another pass
/// afterward to reshape them into something the runtime can handle. Examples include either
/// monomorphization to specialize generics out of the code or an existential generics approach
/// which will pass around unsized values by reference.
fn build_flat_item<T>(
    compiler: &T, ids: &SharedIdsMap, named: &types::NamedTypes, item_id: TopLevelId,
) -> Option<(FlatProgram, Vec<TopLevelId>)>
where
    T: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<OverflowChecks>,
{
    let types = TypeCheck(item_id).get(compiler);
    let (item, _) = GetItem(item_id).get(compiler);
    let mut context = Context::new(compiler, &types, item_id, ids, named, OverflowChecks.get(compiler));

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
        },
        cst::TopLevelItemKind::TypeDefinition(type_definition) => context.type_definition(type_definition),
        cst::TopLevelItemKind::TraitDefinition(_) | cst::TopLevelItemKind::EffectDefinition(_) => {
            unreachable!("Traits/effects should be desugared to types")
        },
        cst::TopLevelItemKind::TraitImpl(_) => unreachable!("TraitImpls should be desugared to definitions"),
        cst::TopLevelItemKind::Comptime(_) => return None,
    }
    let referenced = context.referenced_items.take().into_iter().filter(|item| *item != item_id).collect();
    Some((context.finish(), referenced))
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

    /// The parameters of the impl
    parameters: &'a [cst::Parameter],

    /// The type of the impl's data, which holds the value of each of its parameters
    data_type: Type,
}

/// The definition an unwind block is in, the drops it runs, and the frame of each return point it
/// may land in
type UnwindBlockKey = (DefinitionId, Vec<ExprId>, Vec<Value>);

/// The key in evidence of [crate::name_resolution::builtin::Builtin::NonLocalReturn] for returning
/// a value of the given type
fn non_local_return_key(returned: Type) -> EffectKey {
    EffectKey { effect: crate::mir::types::EffectName::NonLocalReturn, args: vec![returned] }
}

/// What a lambda is built as
#[derive(Clone, Copy, PartialEq, Eq)]
enum LambdaKind {
    Closure,
    /// The body of a handle whose handler is named by this. It takes the capability of the handled
    /// effect as its first parameter.
    HandleBody(NameId),
    HandlerCase(ResumeUse),
}

/// The Mir signature of a lambda
struct LambdaSignature {
    /// The effects of the lambda's type
    effects: TCType,
    parameter_types: Vec<Type>,
    evidence_type: Type,

    /// A function taking each of `parameter_types`, followed by the evidence if it takes any
    function_type: Type,
}

/// What an evidence adapter calls
enum AdaptedCallee {
    /// The adapter's environment, a closure of the narrower row
    Environment,

    /// The given definition, instantiated with its bindings if there are any, called with the
    /// adapter's arguments. This is the method of a known impl.
    Definition { id: DefinitionId, bindings: Arc<GenericBindings> },

    /// Method `index` of the dictionary of type `dictionary_type` which the adapter's first argument
    /// points to. The method is passed a pointer to that dictionary's impl data in its place.
    /// This is the method of a dictionary created from an unknown impl.
    WrappedMethod { dictionary_type: Type, index: u32 },
}

/// What is in scope within the definition being built, which another definition built in the
/// middle of it starts without.
#[derive(Default)]
struct Scope {
    local_variables: FxHashMap<NameId, Value>,

    /// Locals stored in a stack slot, so their Mir value is a pointer to the slot rather than the
    /// value itself. This includes each var, each variable captured by reference in a closure, and
    /// each temporary that had a reference taken of it.
    slot_locals: FxHashSet<NameId>,

    /// The capabilities in scope
    capabilities: Vec<(EffectKey, Value)>,

    /// The evidence value holding this function's own row generics
    own_evidence: Option<Value>,

    /// Stack of else blocks for each enclosing [cst::Chain]. Innermost chain is last.
    chain_targets: Vec<BlockId>,

    /// Each [cst::ReturnPoint] whose body is being built. Each has the frame identifying it, in
    /// which a return stores its value, and the block it lands in. Innermost is last.
    return_points: Vec<(Value, BlockId)>,
}

/// The per-[TopLevelId] context. Intended for each top-level item convert to Mir in parallel.
struct Context<'local, Db> {
    compiler: &'local Db,
    types: &'local TypeCheckResult,

    top_level_id: TopLevelId,

    generics_in_scope: FxHashMap<type_inference::generics::Generic, Generic>,
    named_types: &'local types::NamedTypes,

    current_function: Option<Definition>,
    current_block: BlockId,

    global_variables: FxHashMap<Origin, Value>,
    scope: Scope,

    /// Cache of methods already built for each [BuiltinDictionary]. These are keyed on the method
    /// type, impl data type, and number of generics in scope since each combination needs its own method.
    builtin_methods: FxHashMap<(std::mem::Discriminant<BuiltinDictionary>, Type, Type, Option<Type>, u32), DefinitionId>,

    /// The type returned to each [cst::ReturnPoint] whose body is being built. Unlike the scope,
    /// this is kept across the lambdas within the body, whose returns go to the innermost point.
    returned_types: Vec<Type>,

    /// Every local captured by reference in some closure. This is computed lazily the first time
    /// a local is bound.
    reference_captures: std::cell::OnceCell<FxHashSet<NameId>>,

    finished_functions: FxHashMap<DefinitionId, Definition>,
    name_to_id: &'local SharedIdsMap,

    /// Each item with a definition which was referred to, so that only those are built
    referenced_items: std::cell::RefCell<FxHashSet<TopLevelId>>,

    /// Any external items will have their name & type stored here
    external: FxHashMap<DefinitionId, super::Extern>,

    /// The block already built for each list of drops to run while unwinding
    unwind_blocks: FxHashMap<UnwindBlockKey, BlockId>,

    /// The keys of the unwind blocks in the order they were added, so that those added since some
    /// point can be forgotten again
    unwind_block_keys: Vec<UnwindBlockKey>,

    /// Lower the `AddInt`/`SubInt`/`MulInt` intrinsics to their trapping instructions
    overflow_checks: bool,
}

impl<'local, Db> Context<'local, Db> {
    fn new(
        compiler: &'local Db, types: &'local TypeCheckResult, top_level_id: TopLevelId,
        name_mappings: &'local SharedIdsMap, named_types: &'local types::NamedTypes, overflow_checks: bool,
    ) -> Self {
        Self {
            compiler,
            types,
            top_level_id,
            generics_in_scope: Default::default(),
            named_types,
            global_variables: FxHashMap::default(),
            scope: Scope::default(),
            builtin_methods: Default::default(),
            returned_types: Vec::new(),
            reference_captures: Default::default(),
            current_block: BlockId::ENTRY,
            current_function: None,
            finished_functions: Default::default(),
            name_to_id: name_mappings,
            referenced_items: Default::default(),
            external: Default::default(),
            unwind_blocks: Default::default(),
            unwind_block_keys: Vec::new(),
            overflow_checks,
        }
    }

    /// Panics if there is no current function.
    fn current_function(&mut self) -> &mut Definition {
        self.current_function.as_mut().unwrap()
    }

    fn type_of_value(&self, value: &Value) -> Type {
        let function = &self.current_function.as_ref().unwrap().out;
        let Value::Definition(id) = value else { return function.local_type(value).unwrap() };
        match (self.finished_functions.get(id), self.external.get(id)) {
            (Some(definition), _) => definition.out.typ,
            (_, Some(external)) => external.typ,
            _ if *id == function.id => function.typ,
            _ => panic!("no type for {id} in `{}`", function.name),
        }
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
    fn is_terminated(&mut self) -> bool {
        self.current_block().terminator.is_some()
    }

    /// Binds the value in the current block. Unreachable code binds nothing.
    fn push(&mut self, value: Prim, typ: Type) -> Value {
        if self.is_terminated() {
            return Value::Unit;
        }
        let block = self.current_block;
        self.current_function().push(block, value, typ)
    }

    /// Calls the function, as a closure if its type says it is one
    fn call_value(&mut self, function: Value, arguments: Vec<Value>, typ: Type) -> Value {
        let is_closure = self.type_of_value(&function).is_closure();
        self.push_call(Callee::new(function, is_closure), arguments, typ)
    }

    fn push_call(&mut self, callee: Callee, arguments: Vec<Value>, typ: Type) -> Value {
        if self.is_terminated() {
            return Value::Unit;
        }
        let block = self.current_block;
        self.current_function().push_call(block, callee, arguments, typ)
    }

    fn new_var(&mut self, typ: Type) -> Var {
        self.current_function().out.new_var(typ)
    }

    fn push_block(&mut self, parameter_types: Vec<Type>) -> BlockId {
        let parameters = mapvec(parameter_types, |typ| self.new_var(typ));
        self.current_function().blocks.push(Block { parameters, ..Block::default() })
    }

    fn push_block_no_params(&mut self) -> BlockId {
        self.push_block(Vec::new())
    }

    /// The only parameter of the block
    fn block_parameter(&mut self, block: BlockId) -> Value {
        Value::Var(self.current_function().blocks[block].parameters[0])
    }

    fn switch_to_block(&mut self, block: BlockId) {
        self.current_block = block;
    }

    fn push_parameter(&mut self, parameter_type: Type) -> Value {
        let var = self.new_var(parameter_type);
        self.current_block().parameters.push(var);
        Value::Var(var)
    }

    fn push_parameters(&mut self, parameters: &[Type]) -> Vec<Value> {
        mapvec(parameters, |typ| self.push_parameter(*typ))
    }

    fn terminate_block(&mut self, terminator: Terminator) {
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
            Some(inner_layout) => self.push(Prim::Unary(UnaryOp::Deref, value), inner_layout),
            None => value,
        }
    }

    fn field_access_target(&mut self, element: &TCType, ptr: Value) -> (Value, Type) {
        match self.shared_inner_layout_of(element) {
            Some(inner_layout) => (self.push(Prim::Unary(UnaryOp::Deref, ptr), Type::POINTER), inner_layout),
            None => (ptr, self.convert_type(element, None)),
        }
    }

    fn define_variable(&mut self, origin: Origin, value: Value) {
        match origin {
            Origin::Local(name) => {
                self.scope.local_variables.insert(name, value);
                self.name_value(name, value);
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
        if self.scope.slot_locals.insert(name) {
            let value = *self.scope.local_variables.get(&name).expect("a local is bound before it is given a slot");
            let immutable = !self.context().is_mutable_name(name);
            let slot = self.push(Prim::StackAlloc { value, immutable }, Type::POINTER);
            self.scope.local_variables.insert(name, slot);
            self.name_value(name, slot);
        }
    }

    /// Remembers that the value holds the source variable with the given name
    fn name_value(&mut self, name: NameId, value: Value) {
        if let Value::Var(var) = value {
            let name = self.context()[name].clone();
            self.current_function().out.vars[var].name.get_or_insert(name);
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
        let (DefinitionKey::Name(name) | DefinitionKey::ImplMethod(name, _) | DefinitionKey::EntryPoint(name)) = key;
        self.referenced_items.borrow_mut().insert(name.top_level_item);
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
        if !self.finished_functions.contains_key(&id)
            && self.current_function.as_ref().is_none_or(|def| def.out.id != id)
        {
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
            self.scope.local_variables.insert(name, value);
        }
    }

    fn run_drops_at(&mut self, slot: DropSlot) {
        self.run_drops(self.context().drops().get(slot));
    }

    /// Evaluate each of `drops`. The borrow checker only records drops in reachable code, so the
    /// current block should never be terminated here.
    fn run_drops(&mut self, drops: &[ExprId]) {
        for drop in drops {
            assert!(!self.is_terminated(), "a drop was recorded after its block ended");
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
            cst::Expr::Error => unreachable!("Error expression encountered while building Mir"),
            cst::Expr::Literal(literal) => self.literal(literal, expr),
            cst::Expr::Variable(path_id) => self.variable(*path_id),
            cst::Expr::Sequence(sequence) => self.sequence(sequence),
            cst::Expr::Definition(definition) => self.definition(definition, false),
            cst::Expr::MemberAccess(member_access) => self.member_access(member_access, expr),
            cst::Expr::Call(call) => self.call(call, expr),
            cst::Expr::Lambda(lambda) => self.lambda(lambda, None, None, expr, false, LambdaKind::Closure, None),
            cst::Expr::If(if_) => self.if_(if_, expr),
            cst::Expr::Match(_) => self.match_(expr),
            cst::Expr::Is(_) => unreachable!("Expr::Is should be desugared during GetItem"),
            cst::Expr::Do(_) => unreachable!("Expr::Do should be desugared during GetItem"),
            cst::Expr::Handle(handle) => self.handle(handle, expr),
            cst::Expr::Reference(reference) => self.reference(reference),
            cst::Expr::TypeAnnotation(type_annotation) => self.expression(type_annotation.lhs),
            cst::Expr::Constructor(constructor) => self.constructor(constructor, expr),
            cst::Expr::Quoted(_) => unreachable!("Should never convert a Quoted expr to Mir"),
            cst::Expr::Loop(_) | cst::Expr::While(_) | cst::Expr::For(_) | cst::Expr::Break | cst::Expr::Continue => {
                unreachable!("Loops should be desugared before Mir generation")
            },
            cst::Expr::Chain(chain) => self.chain(chain, expr),
            cst::Expr::Fallthrough => self.fallthrough(expr),
            cst::Expr::Return(return_) => self.return_(return_, expr),
            cst::Expr::ReturnPoint(point) => self.return_point(point, expr),
            cst::Expr::Assignment(assignment) => self.assignment(assignment, expr),
            cst::Expr::Extern(extern_) => self.extern_(extern_, expr),
            cst::Expr::InterpolatedString(_) => {
                unreachable!("InterpolatedString should be desugared before Mir generation")
            },
            cst::Expr::ArrayLiteral(elements) => self.array_literal(elements, expr),
        }
    }

    fn array_literal(&mut self, elements: &[ExprId], expr: ExprId) -> Value {
        let result_type = self.expr_type(expr);
        let values = elements.iter().map(|e| self.expression(*e)).collect();
        self.push(Prim::MakeArray(values), result_type)
    }

    fn literal(&mut self, literal: &Literal, expr: ExprId) -> Value {
        match literal {
            Literal::Unit => Value::Unit,
            Literal::Bool(x) => Value::Bool(*x),
            Literal::Integer(x, None) => {
                let kind = match self.expr_type(expr).kind() {
                    TypeKind::Primitive(PrimitiveType::Int(kind)) => *kind,
                    _ => IntegerKind::I32,
                };
                Self::integer(*x, kind)
            },
            Literal::Integer(x, Some(kind)) => Self::integer(*x, *kind),
            Literal::Float(x, None) => {
                match self.expr_type(expr).kind() {
                    TypeKind::Primitive(PrimitiveType::Float(FloatKind::F32)) => Value::Float(FloatConstant::F32(*x)),
                    // Defaults to F64 if the type variable is still unbound
                    _ => Value::Float(FloatConstant::F64(*x)),
                }
            },
            Literal::Float(x, Some(FloatKind::F32)) => Value::Float(FloatConstant::F32(*x)),
            Literal::Float(x, Some(FloatKind::F64)) => Value::Float(FloatConstant::F64(*x)),
            Literal::String(x) => self.string_literal(x, self.expr_type(expr)),
            Literal::Char(x) => Value::Char(*x),
        }
    }

    /// Lower a string literal to the prelude String representation:
    /// `(data: Ptr Char, refcount: Ptr U32, length: U32, offset: U32)`.
    fn string_literal(&mut self, s: &str, string_type: Type) -> Value {
        let len = s.len() as u32;

        let mut bytes = Vec::with_capacity(s.len() + 1);
        bytes.extend_from_slice(s.as_bytes());
        bytes.push(0);

        let data_ptr = self.push(Prim::MakeBytes(bytes), Type::POINTER);
        let null_rc = self.push(crate::mir::edit::null(), Type::POINTER);
        let length = Value::Integer(IntConstant::U32(len));
        let offset = Value::Integer(IntConstant::U32(0));

        self.push(Prim::MakeTuple(vec![data_ptr, null_rc, length, offset]), string_type)
    }

    fn integer(value: Integer, kind: IntegerKind) -> Value {
        let bits = if value.negative && kind.is_signed() { value.magnitude.wrapping_neg() } else { value.magnitude };
        Value::Integer(IntConstant::from_bits(kind, bits))
    }

    fn variable(&mut self, path_id: PathId) -> Value {
        // An effect operation as a first-class value gets its capability through its own evidence.
        if let Some((_, op_index)) = self.try_resolve_effect_op(path_id) {
            return self.effect_op_value_wrapper(path_id, op_index);
        }

        // Deliberately allow us to reference variables not in the context.
        // This allows us to convert all definitions to Mir in parallel, trusting
        // that the links will work out later.
        let mut value = match self.context().path_origin(path_id) {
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
                let ptr =
                    *self.scope.local_variables.get(&name).unwrap_or_else(|| {
                        panic!("No cached variable for {} with name {name}", self.context()[path_id])
                    });
                if self.scope.slot_locals.contains(&name) {
                    // Mutable locals are StackAlloc'd pointers; auto-deref to load the value.
                    let val_type = self.convert_path_type(path_id);
                    self.push(Prim::Unary(UnaryOp::Deref, ptr), val_type)
                } else {
                    ptr
                }
            },
            Some(origin @ Origin::Builtin(_)) => *self
                .global_variables
                .get(&origin)
                .unwrap_or_else(|| panic!("No cached variable for {} with origin {origin}", self.context()[path_id])),
            Some(Origin::TypeResolution | Origin::ArgumentResolution) => {
                unreachable!("Unresolved TypeResolution or ArgumentResolution origin found")
            },
            Some(Origin::EffectOperation { .. }) => unreachable!("Effect operations are handled above"),
            Some(Origin::TraitMember(_)) => {
                unreachable!("Trait members are rewritten to member accesses by type inference")
            },
            None => unreachable!("`{}` has no origin, which only a program with errors has", self.context()[path_id]),
        };

        // If this type was instantiated, then we need to recover the pre-instantiated
        // type and make an explicit [Prim::Instantiate]. We cannot check this only in the
        // `Origin::TopLevelDefinition` case because local lambdas may also be polymorphic.
        // TODO: A closure is bound to a variable, which this check does not look through
        if let Value::Definition(id) = value
            && let Some(bindings) = self.types.result.context.get_instantiation(path_id)
        {
            let typ = self.convert_path_type(path_id);
            let origin = self.context().path_origin(path_id);
            let instantiate = Prim::Instantiate(id, self.convert_bindings(bindings, origin));
            value = self.push(instantiate, typ);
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
                self.lambda(lambda, name_id, name, definition.rhs, is_global, LambdaKind::Closure, None)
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
            self.terminate_block(Terminator::Result(value));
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

        // If the object has a reference/pointer type, the Mir value is a pointer, so use GetFieldPtr instead.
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
            let element_type = self.tuple_field_type(&self.type_of_value(&tuple), index as usize);
            self.push(Prim::IndexTuple { tuple, index }, element_type)
        }
    }

    fn call(&mut self, call: &cst::Call, id: ExprId) -> Value {
        // Intrinsic calls must lower to concrete instructions here, not a function wrapper.
        if let Some(result) = self.try_lower_intrinsic(call, id) {
            return result;
        }

        let diverges = self.callee_diverges(call.function);
        let result_type = if diverges { Type::UNIT } else { self.expr_type(id) };

        // Effect operation calls dispatch through `IndexTuple cap op_index` and a closure call
        if let cst::Expr::Variable(path_id) = &self.context()[call.function]
            && let Some((_, op_index)) = self.try_resolve_effect_op(*path_id)
        {
            let arguments = mapvec(&call.arguments, |expr| self.expression(expr.expr));
            // Check if an argument diverged
            if self.is_terminated() {
                return Value::Unit;
            }
            // Before jumping out of a loop we need to drop anything owned by the loop condition or
            // body we're in
            self.run_drops_at(DropSlot::BeforeCall(id));
            return self.emit_effect_op_call(call.function, op_index, arguments, result_type, diverges, id);
        }

        // A callee held elsewhere is read as it is called, so the arguments may still assign to it
        let callee = (!self.is_place(call.function)).then(|| self.callee_or_extern(call.function));
        let arguments = mapvec(&call.arguments, |arg| self.expression(arg.expr));
        let callee = callee.unwrap_or_else(|| self.callee_or_extern(call.function));

        // Check if an argument diverged
        if self.is_terminated() {
            return Value::Unit;
        }

        // A handler resuming in tail position needs to drop what it owns before resuming
        self.run_drops_at(DropSlot::BeforeCall(id));
        let value = self.emit_callee_call(call.function, callee, arguments, result_type, Some(id));
        if diverges {
            self.terminate_block(Terminator::Unreachable);
        }
        value
    }

    /// Calls what the callee expression evaluated to with the given arguments. Its impl data, if
    /// any, is passed before them and its evidence after.
    ///
    /// The site is the call expression this is for, if any, whose drops are run if the call
    /// unwinds.
    fn emit_callee_call(
        &mut self, callee_expr: ExprId, (function, impl_data, effects): (Value, Option<Value>, Option<TCType>),
        arguments: Vec<Value>, result_type: Type, site: Option<ExprId>,
    ) -> Value {
        let mut arguments: Vec<_> = impl_data.into_iter().chain(arguments).collect();
        let passes_capabilities = self.append_evidence_argument(callee_expr, &function, effects, &mut arguments);

        let result = self.call_value(function, arguments, result_type);

        // A callee can only reach a handler case which exits through a capability it was given.
        // Resuming runs the rest of the handled code, which can also reach one through the
        // capabilities of its handle.
        let resume = self.current_function.as_ref().and_then(|function| function.resume);
        let resumes = resume.is_some_and(|(resume, _)| function == Value::Var(resume)) && {
            let effects = self.callee_effects(callee_expr);
            self.convert_context().evidence_type(&effects).holds_capabilities()
        };
        if passes_capabilities || resumes {
            debug_assert!(
                self.types.result.maps.expr_types[&callee_expr].call_may_unwind(&self.types.bindings),
                "the borrow checker recorded no drops for a call which is checked for unwinding"
            );
            self.check_unwinding(site);
        }
        result
    }

    /// Placed after a call or handle which may unwind. If it does, this runs what the function has
    /// to drop when leaving from the site and unwinds out of the function in turn.
    fn check_unwinding(&mut self, site: Option<ExprId>) {
        let is_function = matches!(
            self.current_function.as_ref().map(|function| function.out.typ.kind()),
            Some(TypeKind::Function(_))
        );
        if !is_function || self.is_terminated() {
            return;
        }
        let drops = site.map_or(Vec::new(), |site| self.context().drops().get(DropSlot::OnAbort(site)).to_vec());
        let cleanup = self.unwind_block(&drops);
        let step = self.current_block().steps.last_mut().expect("unwinding is only checked after a call or `handle`");
        let (Step::Expr { unwind, .. } | Step::Handle { unwind, .. }) = step;
        *unwind = Some(cleanup);
    }

    /// The block which runs each of the given drops and then unwinds out of the current function,
    /// unless it unwinds to a return point whose body is being built. Its parameter is the argument
    /// to unwind with.
    ///
    /// The block for a list of drops runs the first and jumps to the block for the rest. A
    /// function owns more as it goes on, so the places it may unwind from share most of this.
    fn unwind_block(&mut self, drops: &[ExprId]) -> BlockId {
        let points = mapvec(&self.scope.return_points, |(frame, _)| *frame);
        let key = (self.current_function().out.id, drops.to_vec(), points);
        if let Some(block) = self.unwind_blocks.get(&key) {
            return *block;
        }
        let block = self.push_block(vec![Type::POINTER]);
        self.unwind_blocks.insert(key.clone(), block);
        self.unwind_block_keys.push(key);
        let target = self.block_parameter(block);

        let previous = std::mem::replace(&mut self.current_block, block);
        match drops.split_first() {
            Some((first, rest)) => {
                self.expression(*first);
                let next = self.unwind_block(rest);
                self.terminate_block(Terminator::jump(next, target));
            },
            None => self.land_or_unwind(target),
        }
        self.current_block = previous;
        block
    }

    /// Unwinds to the target, which is the frame of a handle or return point. This lands in the
    /// return point if it is one whose body is being built, and keeps unwinding otherwise.
    fn land_or_unwind(&mut self, target: Value) {
        for (frame, landing) in self.scope.return_points.clone().into_iter().rev() {
            let is_ours = self.push(Prim::Binary(crate::mir::BinaryOp::EqInt, target, frame), Type::BOOL);
            let further = self.push_block_no_params();
            self.terminate_block(Terminator::if_(is_ours, landing, further, further));
            self.switch_to_block(further);
        }
        self.terminate_block(Terminator::Unwind(target));
    }

    /// Evaluates the body of the point in place. The point is a frame holding the value returned to
    /// it, which is the capability of the
    /// [crate::name_resolution::builtin::Builtin::NonLocalReturn] effect within the body. A return
    /// within its lambdas stores the returned value in the frame and unwinds with the frame as the
    /// argument, so each function in between drops what it owns. When the unwinding reaches this
    /// function, each unwind block within the body lands in the point instead of unwinding further.
    /// There, the point returns the value from this function, or returns it to the point it is
    /// itself within.
    ///
    /// Inlining turns the unwinding into jumps.
    fn return_point(&mut self, point: &cst::ReturnPoint, expr: ExprId) -> Value {
        if self.is_terminated() {
            return Value::Unit;
        }
        let returned = &self.types.result.maps.name_types[&point.returned];
        let returned_type = self.convert_type(returned, None);
        let frame = self.push(Prim::StackAllocUninit(returned_type), Type::POINTER);

        let landing = self.push_block_no_params();
        self.scope.return_points.push((frame, landing));
        // The point shadows the one around it, if any, which its landing returns to
        let record = self.push(Prim::MakeTuple(vec![frame]), types::non_local_return_record());
        let capability = self.push(Prim::StackAlloc { value: record, immutable: true }, Type::POINTER);
        let key = non_local_return_key(returned_type);
        let around = self.replace_capability(key.clone(), Some(capability));
        self.returned_types.push(returned_type);
        let value = self.expression(point.body);
        self.returned_types.pop();
        self.replace_capability(key, around);
        self.scope.return_points.pop();
        let end = self.push_block(vec![self.expr_type(expr)]);
        self.terminate_block(Terminator::jump(end, value));

        self.switch_to_block(landing);
        let returned = self.push(Prim::Unary(UnaryOp::Deref, frame), returned_type);
        self.return_value(returned, point.non_local);

        self.switch_to_block(end);
        self.block_parameter(end)
    }

    /// Returns the value from the current function, or to the innermost return point around it if
    /// non_local is set. If that point's body is being built in this function, this jumps straight
    /// to its landing, which only happens for a return within its body but not within its lambdas.
    fn return_value(&mut self, value: Value, non_local: bool) {
        if !non_local {
            return self.terminate_block(Terminator::Return(value));
        }
        let returned = *self.returned_types.last().expect("a non-local return is within a return point");
        let capability = self.capability(&non_local_return_key(returned));
        let record = self.push(Prim::Unary(UnaryOp::Deref, capability), types::non_local_return_record());
        let frame = self.push(Prim::IndexTuple { tuple: record, index: 0 }, Type::POINTER);
        self.push(Prim::Store { pointer: frame, value }, Type::UNIT);
        match self.scope.return_points.last() {
            Some((_, landing)) => self.terminate_block(Terminator::Jump(*landing, None)),
            None => self.terminate_block(Terminator::Unwind(frame)),
        }
    }

    /// Makes the capability in scope for the given key the given one, or removes it if there is
    /// none. Returns the previous one.
    fn replace_capability(&mut self, key: EffectKey, capability: Option<Value>) -> Option<Value> {
        let capabilities = &mut self.scope.capabilities;
        let previous = capabilities.iter().position(|(existing, _)| *existing == key).map(|i| capabilities.remove(i).1);
        if let Some(capability) = capability {
            capabilities.push((key, capability));
        }
        previous
    }

    /// True if `expr` is a variable or a chain of fields of one. Evaluating one only reads the value
    /// held there.
    fn is_place(&self, expr: ExprId) -> bool {
        match &self.context()[expr] {
            cst::Expr::Variable(_) => true,
            cst::Expr::TypeAnnotation(annotation) => self.is_place(annotation.lhs),
            cst::Expr::MemberAccess(access) => self.is_place(access.object),
            _ => false,
        }
    }

    /// Evaluate a callee which may be an extern function called directly
    fn callee_or_extern(&mut self, callee: ExprId) -> (Value, Option<Value>, Option<TCType>) {
        match self.direct_extern_callee(callee) {
            Some(function) => (function, None, None),
            None => self.callee(callee),
        }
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
            let method_type = self.tuple_field_type(&dictionary_type, index as usize);
            return self.method_through_pointer(dictionary, &dictionary_type, index, method_type);
        }
        let dictionary_type = self.type_of_value(&dictionary);
        let method_type = self.tuple_field_type(&dictionary_type, index as usize);

        // Indexing the dictionary directly lets later passes see which method a global dictionary holds
        let method = self.push(Prim::IndexTuple { tuple: dictionary, index }, method_type);

        // The impl data is copied to the stack so it can be passed to the method by reference
        let impl_data_index = self.impl_data_index(&dictionary_type);
        let impl_data_type = self.tuple_field_type(&dictionary_type, impl_data_index as usize);
        let impl_data = Prim::IndexTuple { tuple: dictionary, index: impl_data_index };
        let impl_data = self.push(impl_data, impl_data_type);
        // Methods only ever read their impl's data, so the slot can be immutable
        (method, self.push(Prim::StackAlloc { value: impl_data, immutable: true }, Type::POINTER))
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
        self.field_pointer(dictionary, dictionary_type, self.impl_data_index(dictionary_type))
    }

    /// Returns a pointer to field `index` of the struct of type `struct_type` which `struct_ptr` points to
    fn field_pointer(&mut self, struct_ptr: Value, struct_type: &Type, index: u32) -> Value {
        let field = Prim::GetFieldPtr { struct_ptr, struct_type: *struct_type, index };
        self.push(field, Type::POINTER)
    }

    /// Load field `index` of the struct of type `struct_type` which `struct_ptr` points to
    fn load_field(&mut self, struct_ptr: Value, struct_type: &Type, index: u32, field_type: Type) -> Value {
        let address = self.field_pointer(struct_ptr, struct_type, index);
        self.push(Prim::Unary(UnaryOp::Deref, address), field_type)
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
        let TypeKind::Function(uniform_ft) = &uniform_type.kind() else {
            unreachable!("the effect operation `{}` has the type `{uniform_type}`", self.context()[path_id])
        };
        let parameters = uniform_ft.parameters.clone();
        let return_type = uniform_ft.return_type;
        let surface_count = parameters.len() - 1;

        let generics_count = self.generics_in_scope.len() as u32;
        let name = Arc::new("effect_op".to_string());
        let id = next_definition_id();
        self.new_isolated_definition(id, name.clone(), generics_count, uniform_type, |this| {
            let params = this.push_parameters(&parameters);
            let effect = this.effect_of_operation(&this.types.result.maps.path_types[&path_id]);
            let key = this.convert_context().effect_key(&effect);
            let evidence = params[surface_count];
            let slot = evidence::slot_index(evidence::entries(&this.type_of_value(&evidence)), key.effect, 0)
                .unwrap_or_else(|| panic!("effect operation: `{evidence:?}` holds no {key}"));
            let capability = this.lookup_slot(evidence, slot);
            let record_type = this.convert_context().effect_capability_tuple_type_of(&effect);
            let method = this.index_capability_method(capability, record_type, op_index);
            let result = this.push_call(Callee::Closure(method), params[..surface_count].to_vec(), return_type);
            this.terminate_block(Terminator::Return(result));
        });
        self.make_definition_value(id, name, uniform_type)
    }

    /// The effect an operation of type `typ` performs
    fn effect_of_operation(&self, typ: &TCType) -> TCType {
        let Some(row) = self.function_row(typ) else { panic!("effect operation is not a function") };
        row.effects().next().unwrap_or_else(|| panic!("effect operation has an empty row")).clone()
    }

    /// Returns the pointer to the capability in slot `index` of the given evidence value
    fn lookup_slot(&mut self, evidence: Value, index: usize) -> Value {
        let evidence_type = self.type_of_value(&evidence);
        let entries = evidence::entries(&evidence_type);
        let EvidenceEntry::Capability { key, .. } = &entries[index] else {
            panic!("lookup_slot: slot {index} of `{evidence:?}` is a row generic")
        };
        let prefix = evidence::prefix(entries, index);
        let lookup = Prim::LookupEvidence { evidence, key: key.clone(), prefix };
        self.push(lookup, Type::POINTER)
    }

    /// Returns the evidence for the row generic in slot `index` of the given evidence value
    fn rest_evidence(&mut self, evidence: Value, index: usize) -> Value {
        let evidence_type = self.type_of_value(&evidence);
        let entries = evidence::entries(&evidence_type);
        let Some(generic) = entries[index].rest_generic() else {
            panic!("rest_evidence: slot {index} of `{evidence:?}` is a capability")
        };
        let prefix = evidence::prefix(entries, index);
        let typ = Type::evidence(vec![EvidenceEntry::Rest { generic }]);
        self.push(Prim::RestEvidence { evidence, prefix }, typ)
    }

    /// Wraps a C-shaped extern function value into the uniform evidence convention.
    fn extern_evidence_wrapper(&mut self, target: Value, name: Name, uniform_type: Type) -> Value {
        let TypeKind::Function(uniform_ft) = &uniform_type.kind() else { return target };
        let parameters = uniform_ft.parameters.clone();
        let return_type = uniform_ft.return_type;
        let surface_count = parameters.len().saturating_sub(1);
        let Value::Definition(target_id) = target else { return target };

        let generics_count = self.generics_in_scope.len() as u32;
        let name = Arc::new(format!("{name}_wrapper"));
        let id = next_definition_id();
        self.new_isolated_definition(id, name.clone(), generics_count, uniform_type, |this| {
            let params = this.push_parameters(&parameters);
            let function = Callee::Function(Value::Definition(target_id));
            let result = this.push_call(function, params[..surface_count].to_vec(), return_type);
            this.terminate_block(Terminator::Return(result));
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
        let TypeKind::Function(expected_ft) = &target.kind() else { return value };
        if !expected_ft.is_closure() && value_type == target {
            return value;
        }
        let actual = &self.types.result.maps.expr_types[&expr];
        let Some(value_row) = self.function_row(actual) else { return value };
        let name = Arc::new("evidence_adapter".to_string());

        if !expected_ft.is_closure() {
            // Type inference only allows coercing to a type without an environment when the value
            // is a definition
            let definition = &self.current_function().out;
            let Some((id, bindings)) = Resolver { definition, lets: &Lets::new(definition) }.definition_of(value)
            else {
                panic!("coerced function without an environment is not a definition: {value:?}")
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
        let adapter = self.make_definition_value(id, name, target);
        self.push(Prim::PackClosure { function: adapter, environment: value }, target)
    }

    /// Rebuilds a trait dictionary whose effect args type inference widened to the target Mir type,
    /// adapting each method whose row changed to take the wider evidence as decided by the
    /// coercion. For example, a `Stream s a e i` dictionary may be passed where `Stream s a (Fail,
    /// e) i` is expected.
    fn coerce_dictionary(
        &mut self, value: Value, actual: &TCType, target: Type, coercion: &DictionaryCoercion,
    ) -> Value {
        let value_type = self.type_of_value(&value);
        if target == value_type {
            return value;
        }
        let (expected, value_layout) = (self.unfold(&target), self.unfold(&value_type));
        let (TypeKind::Tuple(expected_fields), TypeKind::Tuple(value_fields)) = (expected.kind(), value_layout.kind())
        else {
            panic!("dictionary coercion from `{value_type}` to `{target}` is not between dictionaries");
        };
        assert_eq!(expected_fields.len(), value_fields.len(), "dictionary coercion changes the member count");
        assert_eq!(coercion.members.len() + 1, value_fields.len(), "dictionary coercion of the wrong trait");

        let actual_members = self.convert_context().trait_members(actual);
        let actual_fields = types::trait_fields(&actual_members);
        let bindings = match &coercion.source {
            CoercionSource::Direct { bindings, impl_name } => {
                self.convert_bindings(bindings, Some(Origin::TopLevelDefinition(*impl_name)))
            },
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
                    let callee = AdaptedCallee::WrappedMethod { dictionary_type: value_type, index };
                    self.method_adapter(*field, &actual_fields[i].1, *expected, callee)
                },
                _ if expected == field => self.push(Prim::IndexTuple { tuple: value, index }, *field),
                (CoercionSource::Direct { impl_name, .. }, Some(MemberCoercion::Method)) => {
                    let method = self.get_impl_method_id(*impl_name, index);
                    let method_name = actual_fields[i].0.clone();

                    // Like any other reference to a definition of another item, its type is the type it is used at
                    self.reference_definition(method, method_name, *field);
                    let callee = AdaptedCallee::Definition { id: method, bindings: bindings.clone() };
                    self.method_adapter(*field, &actual_fields[i].1, *expected, callee)
                },
                (_, Some(MemberCoercion::Nested(member_coercion))) => {
                    let field = self.push(Prim::IndexTuple { tuple: value, index }, *field);
                    self.coerce_dictionary(field, &actual_fields[i].1, *expected, member_coercion)
                },
                _ => panic!("dictionary coercion changes the type of constant field {i} to `{expected}`"),
            }
        });
        self.push(Prim::MakeTuple(fields), target)
    }

    /// Builds the compiler-provided dictionary for the expression, used where there is no impl to
    /// point to.
    fn builtin_dictionary(&mut self, expr: ExprId, builtin: BuiltinDictionary) -> Value {
        let target = self.convert_type(&self.types.result.maps.expr_types[&expr], None);
        let method_type = self.tuple_field_type(&target, 0);
        let TypeKind::Function(method) = &method_type.kind() else {
            panic!("the only member of the builtin dictionary `{target}` is not a method")
        };
        let parameters = method.parameters.clone();
        let return_type = method.return_type;
        let environment_type = method.environment().cloned();

        let impl_data = match builtin {
            BuiltinDictionary::DropEnvironment(dictionary) => self.expression(dictionary),
            BuiltinDictionary::Copy
            | BuiltinDictionary::DropNothing
            | BuiltinDictionary::DropResume
            | BuiltinDictionary::DropResumeEnvironment => Value::Unit,
        };
        let impl_data_type = self.type_of_value(&impl_data);

        // A dropped resume needs capabilities for everything resuming performs
        let resume_effects = match builtin {
            BuiltinDictionary::DropResume | BuiltinDictionary::DropResumeEnvironment => {
                Some(self.dropped_resume_effects(expr))
            },
            _ => None,
        };
        let resume_evidence = resume_effects.as_ref().map(|effects| self.convert_context().evidence_type(effects));

        let name = Arc::new("builtin_method".to_string());
        let generics_count = self.generics_in_scope.len() as u32;

        // The method depends on its own type, the impl data's type and the effects of a dropped
        // resume, so we cache one for each
        let key = (std::mem::discriminant(&builtin), method_type, impl_data_type, resume_evidence, generics_count);
        if let Some(id) = self.builtin_methods.get(&key).copied() {
            let method = self.instantiate_in_scope(id, name, method_type);
            return self.push(Prim::MakeTuple(vec![method, impl_data]), target);
        }
        let id = next_definition_id();
        self.builtin_methods.insert(key, id);
        self.new_isolated_definition(id, name.clone(), generics_count, method_type, |this| {
            // Parameters are a pointer to the impl data, the method's own parameter, then its evidence
            let params = this.push_parameters(&parameters);
            if let Some(environment_type) = environment_type {
                this.push_parameter(environment_type);
            }
            let result = match builtin {
                BuiltinDictionary::Copy => this.push(Prim::Unary(UnaryOp::Deref, params[1]), return_type),
                BuiltinDictionary::DropNothing => Value::Unit,
                // The environment of resume points to what it resumes
                BuiltinDictionary::DropResume | BuiltinDictionary::DropResumeEnvironment => {
                    let environment = match builtin {
                        BuiltinDictionary::DropResume => this.push(Prim::ClosureEnvironment(params[1]), Type::POINTER),
                        _ => params[1],
                    };
                    // The rest of the handled computation drops what it holds with the capabilities
                    // of whoever drops resume. These may be for a wider row than resuming needs.
                    if let Some(evidence) = params.get(2) {
                        this.use_own_evidence(*evidence);
                    }
                    let evidence = this.build_evidence(resume_effects.as_ref().unwrap());
                    let evidence = this.push(Prim::StackAlloc { value: evidence, immutable: true }, Type::POINTER);

                    // What resume points to starts with the code which abandons it
                    let drop_type = Type::function(vec![Type::POINTER, Type::POINTER], Type::UNIT);
                    let drop = this.push(Prim::Unary(UnaryOp::Deref, environment), drop_type);
                    this.push_call(Callee::Function(drop), vec![environment, evidence], Type::UNIT)
                },
                BuiltinDictionary::DropEnvironment(_) => {
                    let TypeKind::Function(function) = &parameters[1].kind() else {
                        panic!("`{}` is dropped as a function", parameters[1])
                    };
                    let environment = Prim::ClosureEnvironment(params[1]);
                    let environment = this.push(environment, function.environment);

                    // The impl data here is the dictionary used to drop the environment
                    let drop_type = this.tuple_field_type(&impl_data_type, 0);
                    let (drop, data) = this.method_through_pointer(params[0], &impl_data_type, 0, drop_type);
                    let mut arguments = vec![data, environment];
                    arguments.extend_from_slice(&params[2..]);
                    this.call_value(drop, arguments, return_type)
                },
            };
            this.terminate_block(Terminator::Return(result));
        });
        let method = self.instantiate_in_scope(id, name, method_type);
        self.push(Prim::MakeTuple(vec![method, impl_data]), target)
    }

    /// Builds a function of the wider `target` type calling `callee`, a method of the type
    /// `method_type`, with the evidence it needs projected out of the evidence it is given.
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
        let (TypeKind::Function(target_ft), TypeKind::Function(callee_ft)) = (target.kind(), callee_type.kind()) else {
            panic!("evidence adapter from `{callee_type}` to `{target}` is not between functions");
        };
        assert!(
            callee_ft.parameters.split_last().map(|(_, p)| p) == target_ft.parameters.split_last().map(|(_, p)| p)
                && callee_ft.return_type == target_ft.return_type,
            "evidence adapter changes more than the evidence: `{callee_type}` to `{target}`"
        );
        let callee_is_closure = callee_ft.is_closure();
        let return_type = target_ft.return_type;
        let parameters = target_ft.parameters.clone();
        let environment_type = target_ft.environment().cloned();
        let surface_count = parameters.len() - 1;

        let generics_count = self.generics_in_scope.len() as u32;
        let id = next_definition_id();
        self.new_isolated_definition(id, name.clone(), generics_count, *target, |this| {
            let params = this.push_parameters(&parameters);
            let env = environment_type.map(|environment_type| this.push_parameter(environment_type));
            let mut arguments: Vec<Value> = params[..surface_count].to_vec();
            let callee = match callee {
                AdaptedCallee::Environment => env.expect("an adapter calling its environment is a closure"),
                AdaptedCallee::Definition { id, bindings } if bindings.is_empty() => Value::Definition(id),
                AdaptedCallee::Definition { id, bindings } => this.push(Prim::Instantiate(id, bindings), callee_type),
                AdaptedCallee::WrappedMethod { dictionary_type, index } => {
                    let dictionary = arguments[0];
                    let (method, data) = this.method_through_pointer(dictionary, &dictionary_type, index, callee_type);
                    arguments[0] = data;
                    method
                },
            };

            let evidence = this.project_evidence(params[surface_count], callee_row);
            arguments.push(evidence);
            let callee = Callee::new(callee, callee_is_closure);
            let result = this.push_call(callee, arguments, return_type);
            this.terminate_block(Terminator::Return(result));
        });
        id
    }

    /// Converts the type checker's bindings for an instantiation of a definition to Mir types. They
    /// are in the order of the generics of the definition's generalized type, and the origin names
    /// that definition. A place has no representation in Mir, so any type standing for one is bound
    /// to Unit.
    fn convert_bindings(&self, bindings: &[TCType], origin: Option<Origin>) -> Arc<GenericBindings> {
        let generalized = match origin {
            Some(Origin::TopLevelDefinition(name)) => {
                Some(TypeCheck(name.top_level_item).get(self.compiler).get_generalized(name.local_name_id))
            },
            Some(Origin::Local(name)) => Some(self.types.get_generalized(name)),
            _ => None,
        };
        let kinds = match &generalized {
            Some(TCType::Forall(generics, _)) => generics.kinds(),
            _ => &[],
        };
        Arc::new(mapvec(bindings.iter().enumerate(), |(i, binding)| match kinds.get(i) {
            Some(type_inference::kinds::Kind::Place) => Type::UNIT,
            _ => self.convert_type(binding, None),
        }))
    }

    /// The row of a function value as type inference solved it, `None` unless it is a function type
    fn function_row(&self, value: &TCType) -> Option<Effects> {
        let TCType::Function(value) = value.follow(&self.types.bindings) else { return None };
        Some(self.convert_context().split_row(&value.effects))
    }

    /// Builds the needed evidence from the wider evidence value provided. Each entry is taken from
    /// whichever slot of the provided evidence it resolves to.
    fn project_evidence(&mut self, provided: Value, needed: &Effects) -> Value {
        let entries = self.convert_context().row_evidence_entries(needed);
        let slots = evidence::resolve(&entries, evidence::entries(&self.type_of_value(&provided)));

        let items = mapvec(entries.iter().zip(slots), |(entry, slot)| {
            let slot = slot.unwrap_or_else(|| panic!("project_evidence: `{provided:?}` holds no {entry:?}"));
            match entry {
                EvidenceEntry::Capability { key, .. } => {
                    EvidenceItem::Capability(key.clone(), self.lookup_slot(provided, slot))
                },
                EvidenceEntry::Rest { .. } => EvidenceItem::Splice(self.rest_evidence(provided, slot)),
            }
        });
        self.push(Prim::MakeEvidence(items), Type::evidence(entries))
    }

    /// Appends the callee's evidence argument. A callee whose value type has no evidence
    /// slot (externs, `resume`, effect operations) takes none. The evidence is built for the
    /// callee's effects which are taken from its type unless `effects` is given.
    ///
    /// Returns true if the evidence holds anything.
    fn append_evidence_argument(
        &mut self, callee_expr: ExprId, callee_value: &Value, effects: Option<TCType>, arguments: &mut Vec<Value>,
    ) -> bool {
        let callee_type = self.type_of_value(callee_value);
        let expected_evidence_type = match &callee_type.kind() {
            TypeKind::Function(function_type) if function_type.parameters.len() <= arguments.len() => return false,
            TypeKind::Function(function_type) => function_type.parameters.last().cloned(),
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
        // The evidence is a placeholder if we're building unreachable code
        self.type_of_value(&evidence).holds_capabilities()
    }

    /// Builds the evidence value for an effect row from the capabilities in scope and this
    /// function's own evidence for each row generic it forwards.
    ///
    /// A function body can only see one capability per effect (the nearest handler's), so if an
    /// effect is repeated in the row we use that same capability for each repeat. Row generics are
    /// taken from whichever slot of the function's own evidence they resolve to.
    fn build_evidence(&mut self, effects: &TCType) -> Value {
        let row = self.convert_context().split_row(effects);
        let entries = self.convert_context().row_evidence_entries(&row);
        let own = self.scope.own_evidence;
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
        self.push(Prim::MakeEvidence(items), Type::evidence(entries))
    }

    /// The evidence value holding this function's own row generics
    fn own_evidence_value(&self) -> Value {
        self.scope.own_evidence.unwrap_or_else(|| panic!("no evidence in scope holds this function's row generics"))
    }

    /// The capability in scope for a row entry
    fn capability_of(&self, effect: &TCType) -> Value {
        let key = self.convert_context().effect_key(effect);
        self.capability(&key)
    }

    /// The capability in scope for `key`
    fn capability(&self, key: &EffectKey) -> Value {
        self.scope
            .capabilities
            .iter()
            .find(|(owned, _)| owned == key)
            .map(|(_, value)| *value)
            .unwrap_or_else(|| panic!("no capability for {key} in scope at this call site"))
    }

    /// The effects of resuming the resume, or the resume environment, which the `Drop` dictionary
    /// `dictionary` drops
    fn dropped_resume_effects(&self, dictionary: ExprId) -> TCType {
        let bindings = &self.types.bindings;
        let TCType::Application(_, args) = self.types.result.maps.expr_types[&dictionary].follow(bindings) else {
            unreachable!("a `Drop` dictionary has a trait type")
        };
        let effects = args[0].resume_effects(bindings).or_else(|| args[0].resume_env_effects(bindings));
        effects.expect("only a resume or its environment is dropped this way")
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

    /// The capabilities in scope which a handle body or case with the given effects captures. A
    /// body excludes the effect it handles.
    fn needed_capabilities(&self, tc_effects: &TCType, handled: Option<&EffectKey>) -> Vec<(EffectKey, Value)> {
        let row = self.convert_context().split_row(tc_effects);
        let mut needed = Vec::new();
        for effect in row.effects() {
            let key = self.convert_context().effect_key(effect);
            let repeated = needed.iter().any(|(previous, _): &(EffectKey, Value)| *previous == key);
            if handled != Some(&key) && !repeated {
                let value = self.capability(&key);
                needed.push((key, value));
            }
        }
        needed
    }

    /// Extends a lambda's environment type with trailing fields.
    fn extend_environment_with_fields(&self, full_type: Type, extra_fields: impl IntoIterator<Item = Type>) -> Type {
        let TypeKind::Function(ft) = &full_type.kind() else { unreachable!("Lambda does not have a function type") };
        let mut env_fields: Vec<Type> = match &ft.environment.kind() {
            TypeKind::Tuple(fields) => fields.clone(),
            _ => Vec::new(),
        };
        let before = env_fields.len();
        env_fields.extend(extra_fields);
        if env_fields.len() == before {
            return full_type;
        }
        Type::from(FunctionType {
            parameters: ft.parameters.clone(),
            environment: Type::tuple(env_fields),
            return_type: ft.return_type,
        })
    }

    /// Extracts the `op_index`'th operation out of the capability record `capability` points to
    fn index_capability_method(&mut self, capability: Value, record_type: Type, op_index: u32) -> Value {
        let cap_value = self.push(Prim::Unary(UnaryOp::Deref, capability), record_type);
        let cap_type = self.unfold(&record_type);
        let method_type = match &cap_type.kind() {
            TypeKind::Tuple(fields) => fields.get(op_index as usize).cloned().unwrap_or_else(|| {
                panic!("ability method call: cap tuple has no slot {op_index} (cap_type = {cap_type})")
            }),
            // Single-method abilities can collapse to a bare function when type inference
            // strips the surrounding tuple. Fall back to the call's expected result-type wiring.
            _ => cap_type,
        };
        self.push(Prim::IndexTuple { tuple: cap_value, index: op_index }, method_type)
    }

    /// Emits the `IndexTuple cap op_index` and closure call of an effect operation call
    fn emit_indexed_method_call(
        &mut self, capability: Value, record_type: Type, op_index: u32, arguments: Vec<Value>, result_type: Type,
        diverges: bool, site: Option<ExprId>,
    ) -> Value {
        let method = self.index_capability_method(capability, record_type, op_index);
        let value = self.call_value(method, arguments, result_type);
        // The case handling the operation may exit rather than resume us
        self.check_unwinding(site);
        if diverges {
            self.terminate_block(Terminator::Unreachable);
        }
        value
    }

    fn emit_effect_op_call(
        &mut self, callee_expr: ExprId, op_index: u32, arguments: Vec<Value>, result_type: Type, diverges: bool,
        site: ExprId,
    ) -> Value {
        let effect = self.effect_of_operation(&self.types.result.maps.expr_types[&callee_expr]);
        let capability = self.capability_of(&effect);
        let record_type = self.convert_context().effect_capability_tuple_type_of(&effect);
        self.emit_indexed_method_call(capability, record_type, op_index, arguments, result_type, diverges, Some(site))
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
        // TODO: Test whether this and `Never` handling in Mir in general holds up for generic functions.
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
        let typ = Type::from(FunctionType {
            parameters: vec![evidence_type],
            environment: Type::NO_CLOSURE_ENV,
            return_type: Type::UNIT,
        });

        self.new_isolated_definition(id, Arc::new(ENTRY_POINT_NAME.to_string()), 0, typ, |this| {
            this.bind_own_evidence(evidence_type);
            this.expression(call);
            this.terminate_block(Terminator::Return(Value::Unit));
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
        let saved = std::mem::take(&mut self.scope);
        self.new_definition(id, name, generic_count, typ, f);
        self.scope = saved;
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
        // Safety: Each global which is started must be ended
        let previous_function = self.current_function.take();
        let previous_block = std::mem::replace(&mut self.current_block, BlockId::ENTRY);

        // This definition may have been referenced before it was defined
        self.external.remove(&definition_id);

        self.current_function = Some(Definition::new(name, definition_id, generic_count, typ));
        (previous_function, previous_block)
    }

    fn end_global(&mut self, start_global_state: (Option<Definition>, BlockId)) -> DefinitionId {
        // Safety: Only a global which was started can be ended
        let finished_function = std::mem::replace(&mut self.current_function, start_global_state.0).unwrap();

        let definition_id = finished_function.out.id;
        self.current_block = start_global_state.1;

        self.finished_functions.insert(definition_id, finished_function);
        definition_id
    }

    /// Build a lambda. The body and cases of a handle capture capabilities in their environment
    /// unless the body runs in a coroutine. Whoever resumes it then gives them the capabilities to
    /// use, as for any other closure. These are for `evidence_row`, which is everything the handle
    /// performs.
    fn lambda(
        &mut self, lambda: &cst::Lambda, name_id: Option<NameId>, name: Option<Name>, expr: ExprId, is_global: bool,
        kind: LambdaKind, evidence_row: Option<&TCType>,
    ) -> Value {
        let name = name.unwrap_or_else(|| Arc::new("lambda".to_string()));
        let takes_evidence = kind == LambdaKind::Closure || evidence_row.is_some();
        // Only a closure's environment is a chain of pairs, as its type says
        let nested = kind == LambdaKind::Closure;
        let handled = match kind {
            LambdaKind::HandleBody(name) => Some((name, self.handled_effect(name))),
            _ => None,
        };
        let handled_key = handled.as_ref().map(|(_, effect)| self.convert_context().effect_key(effect));
        let signature = self.lambda_signature(expr, lambda, takes_evidence, evidence_row);
        let LambdaSignature { effects, parameter_types, evidence_type, function_type: full_type } = signature;
        let needed_capabilities =
            if takes_evidence { Vec::new() } else { self.needed_capabilities(&effects, handled_key.as_ref()) };

        // Without evidence, the evidence holding the row generics it forwards is captured too
        let forwards_generics = evidence::rest_count(evidence::entries(&evidence_type)) > 0;
        let forwarded_evidence = (!takes_evidence && forwards_generics).then(|| self.own_evidence_value());
        let forwarded_evidence_type = forwarded_evidence.map(|value| self.type_of_value(&value));
        let mut captured_values = mapvec(&needed_capabilities, |(_, value)| *value);
        captured_values.extend(forwarded_evidence);

        let captured_types = mapvec(&captured_values, |value| self.type_of_value(value));
        let mut full_type = self.extend_environment_with_fields(full_type, captured_types);
        let capability_type = handled.as_ref().map(|(_, effect)| {
            let capability_type = self.convert_context().effect_capability_tuple_type_of(effect);
            let TypeKind::Function(function) = full_type.kind() else {
                unreachable!("Lambda does not have a function type")
            };
            let mut function = function.clone();
            function.parameters.insert(0, capability_type);
            full_type = function.into();
            capability_type
        });
        let TypeKind::Function(function_type) = full_type.kind() else {
            unreachable!("Lambda does not have a function type")
        };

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
        let needs_slot = |name: &NameId| self.scope.slot_locals.contains(name) || reference_captures.contains(name);
        let free_vars = context.get_closure_environment(expr);
        let (copied, by_reference): (Vec<NameId>, Vec<NameId>) =
            free_vars.into_iter().flatten().copied().partition(|name| context.captures_by_value(expr, *name));
        let copied_slots: Vec<NameId> = copied.into_iter().filter(|name| needs_slot(name)).collect();
        let has_captures = free_vars.is_some() || !captured_values.is_empty();

        let saved_scope = std::mem::take(&mut self.scope);
        let id = self.definition_id_for(name_id);
        self.new_definition(id, name.clone(), generics_count, full_type, |this| {
            let capability = capability_type.map(|typ| this.push_parameter(typ));
            let parameters = this.push_parameters(&parameter_types);
            // This needs to be set first since binding `resume` may already move it into a slot
            if let LambdaKind::HandlerCase(resume_use) = kind {
                let Some(Value::Var(resume)) = parameters.last() else { unreachable!("a handler case takes `resume`") };
                this.current_function().resume = Some((*resume, resume_use));
            }
            this.bind_parameters(&lambda.parameters, &parameters);
            // The handled capability comes first so that a capability for the same effect in the
            // evidence does not hide it
            if let (Some((handler_name, _)), Some(key), Some(capability)) = (handled, handled_key, capability) {
                this.scope.local_variables.insert(handler_name, capability);
                // Evidence refers to each capability rather than holding a copy of it
                let slot = this.push(Prim::StackAlloc { value: capability, immutable: true }, Type::POINTER);
                this.scope.capabilities.push((key, slot));
            }
            if takes_evidence {
                this.bind_own_evidence(evidence_type);
            }

            let mut environment = None;
            if has_captures {
                let env = function_type.environment().expect("a lambda with captures has an environment");
                let env = this.push_parameter(*env);
                environment = Some(env);
                let free_vars = free_vars.into_iter().flatten().copied().collect::<Vec<_>>().into_iter();
                let evidence = forwarded_evidence_type.as_ref();
                this.unpack_closure_environment(free_vars, &needed_capabilities, evidence, env, nested);

                // Variables captured by reference are pointers to the original variable
                this.scope.slot_locals.extend(by_reference.iter().copied());
                for var in &copied_slots {
                    this.give_slot(*var);
                }
            }

            // Bind the self-reference so recursive calls within the body can resolve to Origin::Local.
            if let Some(self_name_id) = name_id {
                let mut self_value = Value::Definition(id);
                if let Some(environment) = environment {
                    self_value = this.push(Prim::PackClosure { function: self_value, environment }, full_type);
                }
                this.scope.local_variables.insert(self_name_id, self_value);
            }

            let return_value = this.expression(lambda.body);
            this.terminate_block(Terminator::Return(return_value));
        });
        self.scope = saved_scope;

        // Re-read the type from the finished definition rather than reusing the one computed
        // before the body was built.
        let full_type = self.finished_functions[&id].out.typ;

        // Generic lambdas inherit generics from the surrounding context; instantiate manually.
        let mut value = if is_global {
            self.make_definition_value(id, name, full_type)
        } else {
            self.instantiate_in_scope(id, name, full_type)
        };
        if has_captures {
            let free_vars = free_vars.cloned().unwrap_or_default();
            let TypeKind::Function(function) = full_type.kind() else { unreachable!("a lambda has a function type") };
            let environment = function.environment;
            let environment =
                self.pack_closure_environment(expr, &free_vars, &captured_values, nested, environment);
            value = self.push(Prim::PackClosure { function: value, environment }, full_type);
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
        environment_type: Type,
    ) -> Value {
        assert!(!free_vars.is_empty() || !capability_values.is_empty());

        let mut values = mapvec(free_vars, |var| {
            let value = *self.scope.local_variables.get(var).unwrap();
            let has_slot = self.scope.slot_locals.contains(var);
            let by_reference = !self.context().captures_by_value(closure, *var);

            match (by_reference, has_slot) {
                (true, true) | (false, false) => value,
                // This only happens for variables bound without a pattern, such as a `for` loop variable,
                // which won't have a slot yet. We give it one here, but the variable still owns the value
                // since the closure only reads it.
                (true, false) => self.push(Prim::StackAlloc { value, immutable: true }, Type::POINTER),
                // Captured by value: load the variable's current value from its slot
                (false, true) => {
                    let tc_type = &self.types.result.maps.name_types[var];
                    let val_type = self.convert_type(tc_type, None);
                    self.push(Prim::Unary(UnaryOp::Deref, value), val_type)
                },
            }
        });
        if nested {
            assert!(capability_values.is_empty(), "only a `handle` captures capabilities");
            // The type of the pair holding each capture and those after it
            let mut pair_types = vec![environment_type];
            while pair_types.len() + 1 < values.len() {
                pair_types.push(self.tuple_field_type(pair_types.last().unwrap(), 1));
            }
            let last = values.pop().expect("a closure captures at least one value");
            return values
                .into_iter()
                .zip(pair_types)
                .rev()
                .fold(last, |rest, (value, pair_type)| self.push(Prim::MakeTuple(vec![value, rest]), pair_type));
        }
        values.extend_from_slice(capability_values);
        self.make_tuple(values)
    }

    /// Unpack a closure environment parameter, binding each captured name, needed capability and
    /// forwarded evidence to its value. Each unpacked capability is pushed onto the capabilities in
    /// scope, in order.
    fn unpack_closure_environment(
        &mut self, free_vars: impl ExactSizeIterator<Item = NameId>, capabilities: &[(EffectKey, Value)],
        forwarded_evidence: Option<&Type>, env_value: Value, nested: bool,
    ) {
        let free_vars_len = free_vars.len();
        if nested {
            // The environment is a chain of nested pairs, unpacked in the order it was packed
            let mut rest = env_value;
            for (i, var) in free_vars.enumerate() {
                let value = if i + 1 == free_vars_len {
                    rest
                } else {
                    let TypeKind::Tuple(pair) = self.unfold(&self.type_of_value(&rest)).kind() else { unreachable!() };
                    let first = self.push(Prim::IndexTuple { tuple: rest, index: 0 }, pair[0]);
                    rest = self.push(Prim::IndexTuple { tuple: rest, index: 1 }, pair[1]);
                    first
                };
                let existing = self.scope.local_variables.insert(var, value);
                assert!(existing.is_none(), "Closure is overwriting values from the outer scope");
            }
            return;
        }
        let TypeKind::Tuple(env_fields) = self.type_of_value(&env_value).kind() else { unreachable!() };
        let expected_len = free_vars_len + capabilities.len() + forwarded_evidence.is_some() as usize;
        assert_eq!(env_fields.len(), expected_len);

        for (i, (var, env_field)) in free_vars.zip(env_fields.iter().cloned()).enumerate() {
            let index = Prim::IndexTuple { tuple: env_value, index: i as u32 };
            let result = self.push(index, env_field);
            let existing = self.scope.local_variables.insert(var, result);
            assert!(existing.is_none(), "Closure is overwriting values from the outer scope");
        }
        for (i, (key, _)) in capabilities.iter().enumerate() {
            let field_ty = env_fields[free_vars_len + i];
            let index = Prim::IndexTuple { tuple: env_value, index: (free_vars_len + i) as u32 };
            let result = self.push(index, field_ty);
            self.scope.capabilities.push((key.clone(), result));
        }
        if forwarded_evidence.is_some() {
            let index = free_vars_len + capabilities.len();
            let field_type = env_fields[index];
            let field = Prim::IndexTuple { tuple: env_value, index: index as u32 };
            self.scope.own_evidence = Some(self.push(field, field_type));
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
        self.terminate_block(Terminator::if_(condition, then, else_, end));

        self.switch_to_block(then);
        let then_value = self.expression(if_.then);

        if let Some(else_expr) = if_.else_ {
            let result_type = self.expr_type(expr);
            self.terminate_block(Terminator::jump(end, then_value));

            self.switch_to_block(else_);
            let else_value = self.expression(else_expr);
            self.terminate_block(Terminator::jump(end, else_value));
            self.switch_to_block(end);
            self.push_parameter(result_type)
        } else {
            self.terminate_block(Terminator::Jump(end, None));
            if end != else_ {
                self.switch_to_block(else_);
                self.run_drops(otherwise);
                self.terminate_block(Terminator::Jump(end, None));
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

        self.scope.chain_targets.push(else_);
        let body_value = self.expression(chain.body);
        self.scope.chain_targets.pop();
        self.terminate_block(Terminator::jump(end, body_value));

        self.switch_to_block(else_);
        let else_value = self.expression(chain.else_);
        self.terminate_block(Terminator::jump(end, else_value));

        self.switch_to_block(end);
        self.push_parameter(result_type)
    }

    fn fallthrough(&mut self, expr: ExprId) -> Value {
        let else_ = *self.scope.chain_targets.last().expect("`Fallthrough` outside of a chain");
        self.run_drops_at(DropSlot::BeforeJump(expr));
        self.terminate_block(Terminator::Jump(else_, None));
        // Never used, since nothing follows the jump
        Value::Unit
    }

    fn match_(&mut self, expr: ExprId) -> Value {
        match self.context().decision_tree(expr) {
            Some((define_match_var, tree)) => {
                self.expression(*define_match_var);
                self.decision_tree(tree.clone(), expr)
            },
            None => unreachable!("a `match` without a decision tree, which only a program with errors has"),
        }
    }

    fn decision_tree(&mut self, tree: DecisionTree, match_expr: ExprId) -> Value {
        match tree {
            DecisionTree::Success(expr) => self.match_leaf(expr),
            DecisionTree::Failure { .. } => unreachable!("a `match` missing a case, which is reported as an error"),
            DecisionTree::Guard { condition, then, else_ } => self.match_if_guard(condition, then, *else_, match_expr),
            DecisionTree::Switch(tag, cases, else_) => self.switch(tag, cases, else_, match_expr),
        }
    }

    /// An expression at a leaf of a decision tree. The tree may hold it several times, and each
    /// time it is built it defines its own values. A block dropping some of those when a call
    /// unwinds belongs to that one copy, so the blocks made for it are forgotten afterward
    /// instead of being shared with the next.
    fn match_leaf(&mut self, expr: ExprId) -> Value {
        let known = self.unwind_block_keys.len();
        let value = self.expression(expr);
        for key in self.unwind_block_keys.drain(known..) {
            self.unwind_blocks.remove(&key);
        }
        value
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

        let condition = self.match_leaf(condition);
        self.terminate_block(Terminator::if_(condition, then, else_, else_));

        self.switch_to_block(then);
        let then_value = self.match_leaf(then_expr);
        self.terminate_block(Terminator::jump(end, then_value));

        self.switch_to_block(else_);
        let else_value = self.decision_tree(else_tree, match_expr);
        self.terminate_block(Terminator::jump(end, else_value));

        self.switch_to_block(end);
        self.block_parameter(end)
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
                Constructor::Range(_, _) => unreachable!("Range constructor in Mir switch lowering"),
            };
            (key, self.push_block_no_params())
        });

        let result_type = self.expr_type(match_expr);
        let end = self.push_block(vec![result_type]);

        for ((_, case_block), case) in case_blocks.iter().zip(cases) {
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
            self.terminate_block(Terminator::jump(end, result));
        }

        let else_block = self.push_block_no_params();
        self.switch_to_block(else_block);
        let terminator = match else_ {
            Some(else_) => {
                let result = self.decision_tree(*else_, match_expr);
                Terminator::jump(end, result)
            },
            None => Terminator::Unreachable,
        };
        self.terminate_block(terminator);

        self.switch_to_block(start);
        self.terminate_block(Terminator::Switch { value: int_value, cases: case_blocks, default: else_block, end });
        self.switch_to_block(end);
        self.block_parameter(end)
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

    /// The layout of the matched value, or of what it points to, with a named type unfolded
    fn matched_layout(&self, matched: &Matched) -> Type {
        self.unfold(&matched.pointee.unwrap_or_else(|| self.type_of_value(&matched.value)))
    }

    /// Field `index` of `matched`, or a pointer to it if `matched` is a pointer
    fn matched_field(&mut self, matched: &Matched, index: u32) -> Matched {
        let layout = self.matched_layout(matched);
        let field_type = self.tuple_field_type(&layout, index as usize);
        match matched.pointee {
            None => {
                let value = self.push(Prim::IndexTuple { tuple: matched.value, index }, field_type);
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
            Some(pointee) => self.push(Prim::Unary(UnaryOp::Deref, matched.value), pointee),
            None => matched.value,
        }
    }

    fn extract_tag_value(&mut self, matched: &Matched) -> Value {
        match self.matched_layout(matched).kind() {
            TypeKind::Primitive(PrimitiveType::Unit) => tag_value(0),
            TypeKind::Primitive(_) => self.load_matched(matched.clone()),
            TypeKind::Tuple(fields) => {
                // Tagged unions have the form `(u8_tag, Union[...])`. Product types such as pairs,
                // structs, and enums with one fieldless variant always have exactly one case, so
                // return a constant 0 for the switch to select.
                if fields.len() == 2 && matches!(fields[1].kind(), TypeKind::Union(_)) {
                    let tag = self.matched_field(matched, 0);
                    self.load_matched(tag)
                } else {
                    tag_value(0)
                }
            },
            TypeKind::Union(_) => unreachable!("Cannot match on a raw union type"),
            TypeKind::Function(_) => unreachable!("Cannot match on a function type"),
            TypeKind::Generic(_) => unreachable!("Cannot match on a generic type"),
            TypeKind::Evidence(_) | TypeKind::Capabilities(_) => unreachable!("Cannot match on evidence"),
            TypeKind::Array { .. } => unreachable!("Cannot match on an array type"),
            TypeKind::U32(_) => unreachable!("Cannot match on a type-level integer"),
            TypeKind::Named(_) => unreachable!("the matched layout is unfolded"),
            TypeKind::Apply(..) => unreachable!("Cannot match on a value of an unknown type constructor"),
        }
    }

    /// Cast & Extract the variant value from the given `(tag, union)` tuple,
    /// or return the product type value directly if it has no union tag.
    /// Returns the variant (as a tuple, no longer a union).
    fn extract_variant(&mut self, matched: &Matched, variant_index: usize) -> Matched {
        let TypeKind::Tuple(fields) = self.matched_layout(matched).kind() else {
            unreachable!("Only `(tag, union)` tuples may have fields to extract")
        };

        // Tagged unions have the form `(u8_tag, Union[...])` while
        // product types are plain tuples and should be returned directly
        let Some(TypeKind::Union(variants)) = fields.get(1).filter(|_| fields.len() == 2).map(|field| field.kind())
        else {
            return matched.clone();
        };

        let variant_type = *variants.get(variant_index).unwrap_or_else(|| {
            unreachable!("Expected variant index {variant_index} but only had {} variants", variants.len())
        });

        let union = self.matched_field(matched, 1);
        match union.pointee {
            // Each variant starts at the union's address
            Some(_) => Matched { value: union.value, pointee: Some(variant_type) },
            None => {
                let value = self.push(Prim::Unary(UnaryOp::Transmute, union.value), variant_type);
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
        let TypeKind::Tuple(fields) = self.matched_layout(outer).kind() else {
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
        debug_assert!(
            matches!(self.matched_layout(outer).kind(), TypeKind::Tuple(fields) if fields.len() > with_field_count)
        );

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
        self.push(Prim::MakeTuple(fields), target_type)
    }

    fn handle(&mut self, handle: &cst::Handle, expr: ExprId) -> Value {
        let result_type = self.expr_type(expr);

        // One branch using resume as a value puts the body in a coroutine, which decides how every
        // case of this handle is compiled
        let context = self.context();
        let is_value = |pattern: &cst::HandlePattern| context.resume_is_value(pattern.resume_name);
        let in_coroutine = handle.cases.iter().any(|(pattern, _)| is_value(pattern));
        // The body and cases then take the capabilities for everything the handle performs
        let effects = in_coroutine.then(|| self.types.result.maps.handle_effects[&handle.expression].clone());

        // The parser wraps the handled expression in `fn () -> <body>`. Built as a
        // [LambdaKind::HandleBody], it takes the capability as its first parameter.
        let body = match &self.context()[handle.expression] {
            cst::Expr::Lambda(body_lambda) => {
                let body_lambda = body_lambda.clone();
                let kind = LambdaKind::HandleBody(handle.handler_name);
                self.lambda(&body_lambda, None, None, handle.expression, false, kind, effects.as_ref())
            },
            _ => unreachable!("handle.expression should be a Lambda after parsing"),
        };
        let mut cases = mapvec(&handle.cases, |(pattern, branch)| {
            let (effect_op, op_index) =
                self.try_resolve_effect_op(pattern.function).expect("Couldn't find effect op in Mir handle");
            let resume_use = match (in_coroutine, is_value(pattern)) {
                (false, _) => ResumeUse::Scoped,
                (true, false) => ResumeUse::Driven,
                (true, true) => ResumeUse::Value,
            };
            let handler = match &self.context()[*branch] {
                cst::Expr::Lambda(branch_lambda) => {
                    let branch_lambda = branch_lambda.clone();
                    let kind = LambdaKind::HandlerCase(resume_use);
                    self.lambda(&branch_lambda, None, None, *branch, false, kind, effects.as_ref())
                },
                _ => unreachable!("handler branch should be a Lambda after parsing"),
            };
            (op_index, HandlerCase { effect_op, handler })
        });
        cases.sort_by_key(|(op_index, _)| *op_index);
        let cases = mapvec(cases, |(_, case)| case);

        if self.is_terminated() {
            return Value::Unit;
        }
        let TypeKind::Function(body_type) = self.type_of_value(&body).kind() else {
            unreachable!("a `handle` body is a function")
        };
        let capability = self.new_var(body_type.parameters[0]);
        let mut arguments = vec![Value::Var(capability)];
        let units = body_type.parameters.len() - 1 - in_coroutine as usize;
        arguments.extend(std::iter::repeat_n(Value::Unit, units));
        // A body in a coroutine starts with the capabilities of the handle
        if let Some(effects) = &effects {
            arguments.push(self.build_evidence(effects));
        }
        let callee = Callee::new(body, body_type.environment().is_some());
        let result = self.new_var(result_type);
        let handle = Step::Handle { handle: HandleStep { result, capability, callee, arguments, cases }, unwind: None };
        self.current_block().steps.push(handle);
        // The body or a case may exit a handle outside of this one
        self.check_unwinding(Some(expr));
        // If the body and every case diverge, nothing follows the handle
        if *self.types.result.maps.expr_types[&expr].follow(&self.types.bindings) == TCType::NEVER {
            self.terminate_block(Terminator::Unreachable);
        }
        Value::Var(result)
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
        let slot = self.push(Prim::StackAlloc { value, immutable: false }, Type::POINTER);

        // The temporary may be mutated through the reference, so we drop it from its slot
        // rather than dropping the original value
        if let Some(name) = self.context().drops().temporary(rhs) {
            self.scope.local_variables.insert(name, slot);
            self.scope.slot_locals.insert(name);
        }
        slot
    }

    /// True if `expr` denotes existing addressable storage
    fn is_addressable(&self, expr: ExprId) -> bool {
        match self.classify_lhs(expr) {
            LhsKind::LocalVar(name) => self.scope.slot_locals.contains(&name),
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
            pointer = self.push(Prim::Unary(UnaryOp::Deref, pointer), Type::POINTER);
            element = inner;
        }
        (element, pointer)
    }

    /// The address of the existing storage `expr` denotes. This never reads through a reference
    /// stored in `expr`, so for a `var` holding a reference it yields the variable's own slot.
    fn address_of(&mut self, expr: ExprId) -> Value {
        match self.classify_lhs(expr) {
            LhsKind::LocalVar(name) => {
                *self.scope.local_variables.get(&name).expect("address_of: mutable local variable not found")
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
            let current = self.push(Prim::Unary(UnaryOp::Deref, pointer), value_type);
            let rhs = self.expression(assignment.rhs);

            let callee = self.callee(op_expr);
            self.emit_callee_call(op_expr, callee, vec![current, rhs], value_type, Some(expr))
        } else {
            let rhs = self.expression(assignment.rhs);

            // Overwriting a whole `shared mut` cell: copy the RHS's contents into the LHS rather than rebinding the pointer.
            let lhs_type = self.types.result.maps.expr_types[&assignment.lhs].follow(&self.types.bindings);
            match self.shared_mut_inner_layout_of(lhs_type) {
                Some(inner_layout) => self.push(Prim::Unary(UnaryOp::Deref, rhs), inner_layout),
                None => rhs,
            }
        };

        // Drop the old value only after evaluating the new one since the new value may read it
        self.run_drops_at(DropSlot::BeforeStore(expr));
        self.push(Prim::Store { pointer, value }, Type::UNIT);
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
        let typ = self.expr_type(expr);
        self.push(Prim::MakeTuple(field_values), typ)
    }

    /// Lower each field of the constructor `expr` with `lower_field`, which is given the field's name,
    /// expression and index in the type's declaration order. Returns the fields in declaration order.
    fn constructor_fields(
        &mut self, constructor: &cst::Constructor, expr: ExprId,
        mut lower_field: impl FnMut(&mut Self, NameId, ExprId, u32) -> Value,
    ) -> Vec<Value> {
        // We must be careful here so that we can still produce Mir even if type-checking failed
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
        self.push(Prim::MakeTuple(values), tuple_type)
    }

    /// Lower the top-level definition of an impl of a trait. An impl without parameters is a global
    /// dictionary, otherwise it is a function taking the impl's parameters and returning a dictionary.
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
                this.terminate_block(Terminator::Result(dictionary));
            });
            return;
        };

        let signature = self.lambda_signature(definition.rhs, lambda, true, None);
        self.new_definition(id, name, generic_count, signature.function_type, |this| {
            let values = this.bind_lambda_parameters(&lambda.parameters, &signature.parameter_types);
            this.bind_own_evidence(signature.evidence_type);
            let dictionary = this.impl_constructor(impl_info, &lambda.parameters, &values);
            this.terminate_block(Terminator::Return(dictionary));
        });
    }

    /// Lower the constructor of an impl of a trait. The resulting dictionary holds each of the
    /// trait's members followed by the impl's data, which holds the `values` of the impl's `parameters`.
    /// Each method is lowered to a function taking a pointer to the impl's data as its first
    /// parameter.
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
        field_values.push(self.push(Prim::MakeTuple(values.to_vec()), impl_.data_type));
        let dictionary_type = self.expr_type(expr);
        self.push(Prim::MakeTuple(field_values), dictionary_type)
    }

    /// The trait an impl implements, if it is an impl of a trait. An impl of any other type is an
    /// ordinary definition.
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
        let signature = self.lambda_signature(expr, lambda, true, None);
        let full_type = types::method_field_type(signature.function_type);

        // The method is generic over the generics in scope
        let id = self.get_impl_method_id(impl_.info.name, field_index);
        let generic_count = self.generics_in_scope.len() as u32;
        self.new_isolated_definition(id, name.clone(), generic_count, full_type, |this| {
            let data = this.push_parameter(Type::POINTER);
            this.bind_impl_parameters(data, impl_);

            this.bind_lambda_parameters(&lambda.parameters, &signature.parameter_types);
            this.bind_own_evidence(signature.evidence_type);

            let return_value = this.expression(lambda.body);
            this.terminate_block(Terminator::Return(return_value));
        });
        self.instantiate_in_scope(id, name, full_type)
    }

    /// Bind each of an impl's parameters to the corresponding field of the impl's data, which `data`
    /// points to. A mutable parameter is copied to the stack, so each call mutates its own copy.
    fn bind_impl_parameters(&mut self, data: Value, impl_: &ImplContext) {
        let TypeKind::Tuple(field_types) = &impl_.data_type.kind() else { return };

        for (index, (parameter, field_type)) in impl_.parameters.iter().zip(field_types.iter()).enumerate() {
            let value = self.load_field(data, &impl_.data_type, index as u32, *field_type);
            self.bind_parameter(parameter, value);
        }
    }

    /// The signature of the lambda `lambda`, which is the expression `expr`. Its function type takes
    /// the evidence after its parameters if `with_evidence` is set. A handler branch's trailing
    /// `resume` parameter is a coroutine primitive: C-shaped, no evidence.
    /// The evidence a lambda takes, if `with_evidence` is set, is for `evidence_row` if given and
    /// for its own row otherwise
    fn lambda_signature(
        &self, expr: ExprId, lambda: &cst::Lambda, with_evidence: bool, evidence_row: Option<&TCType>,
    ) -> LambdaSignature {
        let tc_function_type = match self.types.result.maps.expr_types[&expr].follow(&self.types.bindings) {
            TCType::Function(tc_function_type) => tc_function_type,
            _ => unreachable!("Lambda does not have a function type"),
        };
        let own_row = self.convert_context().split_row(evidence_row.unwrap_or(&tc_function_type.effects));
        let parameter_types = mapvec(&lambda.parameters, |parameter| {
            self.convert_type(&self.types.result.maps.pattern_types[&parameter.pattern], None)
        });
        let evidence_type = self.convert_context().row_evidence_type(&own_row);

        let mut parameters = parameter_types.clone();
        if with_evidence {
            parameters.push(evidence_type);
        }
        let function_type = self.convert_context().build_function_type(tc_function_type, parameters);
        let effects = tc_function_type.effects.clone();
        LambdaSignature { effects, parameter_types, evidence_type, function_type }
    }

    /// Push a parameter for each of a lambda's parameters and bind its pattern to it, returning each
    /// parameter. Mutable parameters are copied to the stack so they can be mutated.
    fn bind_lambda_parameters(&mut self, parameters: &[cst::Parameter], parameter_types: &[Type]) -> Vec<Value> {
        let values = self.push_parameters(parameter_types);
        self.bind_parameters(parameters, &values);
        values
    }

    fn bind_parameters(&mut self, parameters: &[cst::Parameter], values: &[Value]) {
        for (parameter, value) in parameters.iter().zip(values) {
            self.bind_parameter(parameter, *value);
        }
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
        let evidence = self.push_parameter(evidence_type);
        self.use_own_evidence(evidence);
    }

    /// Register the capability of each effect the given evidence holds, making it this function's own
    fn use_own_evidence(&mut self, evidence: Value) {
        let evidence_type = self.type_of_value(&evidence);
        for (index, entry) in evidence::entries(&evidence_type).iter().enumerate() {
            // A body can't distinguish between several slots for the same effect. The first is the
            // nearest handler, so that is the only one we register.
            if let EvidenceEntry::Capability { key, .. } = entry
                && !self.scope.capabilities.iter().any(|(previous, _)| previous == key)
            {
                let capability = self.lookup_slot(evidence, index);
                self.scope.capabilities.push((key.clone(), capability));
            }
        }
        self.scope.own_evidence = Some(evidence);
    }

    /// Refer to the definition `id` which was created within the current scope and is generic over
    /// the same generics, instantiating it with them.
    fn instantiate_in_scope(&mut self, id: DefinitionId, name: Name, typ: Type) -> Value {
        let value = self.make_definition_value(id, name, typ);
        match identity_bindings(self.generics_in_scope.len() as u32) {
            Some(bindings) => self.push(Prim::Instantiate(id, bindings), typ),
            None => value,
        }
    }

    fn return_(&mut self, return_: &cst::Return, expr: ExprId) -> Value {
        let value = self.expression(return_.expression);
        self.run_drops_at(DropSlot::BeforeJump(expr));
        self.return_value(value, return_.non_local);
        // Never used, since nothing follows the return
        Value::Unit
    }

    fn extern_(&mut self, extern_: &cst::Extern, id: ExprId) -> Value {
        let typ = self.convert_context().convert_c_function_type(&self.types.result.maps.expr_types[&id]);
        self.push(Prim::Extern(extern_.name.clone()), typ)
    }

    /// Deconstructs `matched` as a tuple, binding each element to the corresponding pattern in `args`.
    /// Does nothing if `args` is empty, since there is then nothing to deconstruct.
    fn deconstruct_tuple_pattern_args(&mut self, matched: &Matched, args: &[PatternId]) {
        if args.is_empty() {
            return;
        }
        match self.matched_layout(matched).kind() {
            TypeKind::Union(_variants) => todo!("Deconstruct union"),
            TypeKind::Tuple(_) => {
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
                unreachable!("OR-patterns must be expanded by the decision tree compiler before Mir lowering")
            },
            cst::Pattern::Alias(name, inner) => {
                if let Some(origin) = self.context().name_origin(*name) {
                    self.define_variable(origin, value);
                }
                self.bind_pattern(*inner, value);
            },
        }
    }

    fn finish(self) -> FlatProgram {
        let program = FlatProgram { definitions: self.finished_functions, externals: self.external };
        program.remove_internal_externs()
    }

    /// Sets [self.generics_in_scope] to a map mapping each generic from the given type to a
    /// [Generic] used when translating [type_inference::types::Type]s into [Type]s.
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
            typ.function_return_type().cloned().unwrap_or_else(|| typ)
        };

        // A single-variant enum collapses to a flat `Product` regardless of `with_field_count`.
        let with_field_count = if tag.is_some() { with_field_count } else { 0 };

        let raw_union_type = self.unfold(&payload_type).without_union_tag_hoisted(with_field_count);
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
                result = this.push(Prim::AllocShared(result), Type::POINTER);
            }

            // 0-arg constructors are globals (`Result` terminator → `is_global()` is true).
            // For shared 0-arg constructors the AllocShared lowers to a backing static in
            // the constant codegen path.
            let terminator = if is_zero_arg { Terminator::Result } else { Terminator::Return };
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
        let mut fields = self.push_parameters(&field_types);
        // The (ignored) evidence parameter every function takes.
        if !field_types.is_empty() {
            self.push_parameter(Type::evidence(Vec::new()));
        }

        let k = with_field_count;
        let own_count = fields.len() - k;
        let with_fields = fields.split_off(own_count);
        field_types.truncate(own_count);

        // A struct's fields are its whole value, while a variant's are one case of its union
        let variant_type = if tag.is_none() && k == 0 { *payload_type } else { Type::tuple(field_types) };
        let mut payload = self.push(Prim::MakeTuple(fields), variant_type);

        if let Some(tag) = tag {
            let raw_union_type = raw_union_type.unwrap_or_else(|| {
                let name = self.context()[name_id].clone();
                panic!("Failed to unwrap raw union type. Full result type is: {payload_type} for constructor {name}")
            });
            let casted = self.push(Prim::Unary(UnaryOp::Transmute, payload), raw_union_type);
            let tagged_type = if k == 0 {
                *payload_type
            } else {
                match self.unfold(payload_type).kind() {
                    TypeKind::Tuple(outer) => *outer.last().unwrap(),
                    _ => unreachable!("hoisted union payload type must be a tuple"),
                }
            };
            payload = self.push(Prim::MakeTuple(vec![tag_value(tag), casted]), tagged_type);
        }

        if k > 0 {
            let mut outer = with_fields;
            outer.push(payload);
            payload = self.push(Prim::MakeTuple(outer), *payload_type);
        }

        payload
    }
}

/// A union's tag, of type [Type::tag_type()]
fn tag_value(value: u8) -> Value {
    Value::Integer(IntConstant::U8(value))
}
