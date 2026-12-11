//! Lowers [Expr::Handle] away. How a handle expression and its cases are compiled is decided by
//! how the source uses resume, which the type checker records on each case as its [ResumeUse].
//!
//! When the use is [ResumeUse::Scoped], no case uses resume as a value. The body of the handle
//! then runs as an ordinary call on the current stack, and each case is compiled to a function
//! which is called directly whenever its operation is performed. How that function ends
//! depends on the case.
//! - A case which resumes in tail position jumps to [ContId::RETURN], returning to the performer.
//! - A case which exits jumps to [ContId::EXIT], storing its result in the frame of the handle
//!   and unwinding to it.
//! - A case with code left to run after a [Callee::Resume] call is split at that call. Its
//!   function runs the code before the resume, pushes a frame holding what the remaining code
//!   needs onto the frame stack of its handle, and returns the resumed value to the performer.
//!   Once the body of the handle finishes, the frames are popped and each one runs its
//!   remaining code on the result.
//!
//! For any other use, the body runs in a coroutine.
//!
//! Every case can be compiled the way its [ResumeUse] says, so nothing here depends on what
//! else is known about the program.
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    iterator_extensions::mapvec, lexer::token::IntegerKind, mir::types::FunctionType, mir::types::next_definition_id,
};

use super::{
    Callee, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, ExprId, IntConstant, Prim, Program,
    ResumeUse, Type, TypeKind, UnaryOp, Value, Var, coroutine,
    edit::{
        Binding, bind, call, call_value, catch_at_frame, field_pointer, function_value, instantiate, is_null,
        load_field, load_field_into, new_definition, null_pointer, store_field,
    },
    frames::{self, FrameStack, State, field},
    resolve::{Lets, Resolver},
};

/// What the continuations of a handler case are used for
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CaseShape {
    /// Only resumes in tail position
    TailResumptive,
    /// May also exit, but never resumes outside of tail position
    Exits,
    /// Has a [Callee::Resume] call
    Resumes,
}

/// How a handler case's definition is rewritten
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Lowering {
    /// Called by the code performing the operation
    Direct,
    /// Called by the code performing the operation and split at each resume
    Split,
    /// Called by a coroutine's drive loop with resume as a value
    Reify,
}

#[derive(Clone, Copy)]
pub(super) struct CaseInfo {
    pub(super) resume_use: ResumeUse,
    pub(super) shape: CaseShape,
}

impl CaseInfo {
    pub(super) fn lowering(&self) -> Lowering {
        match (self.resume_use, self.shape) {
            (ResumeUse::Scoped, CaseShape::Resumes) => Lowering::Split,
            (ResumeUse::Scoped, _) | (ResumeUse::Driven, CaseShape::TailResumptive) => Lowering::Direct,
            (ResumeUse::Driven | ResumeUse::Value, _) => Lowering::Reify,
        }
    }

    /// True if the case can be copied to where its operation is performed
    pub(super) fn is_inlinable(&self) -> bool {
        self.resume_use == ResumeUse::Scoped && self.shape != CaseShape::Resumes
    }
}

/// Every handler case of the program
pub(crate) struct Cases(FxHashMap<DefinitionId, CaseInfo>);

impl Cases {
    pub(super) fn get(&self, id: DefinitionId) -> Option<CaseInfo> {
        self.0.get(&id).copied()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A case of a handle expression being lowered
pub(super) struct Case {
    pub(super) id: DefinitionId,
    pub(super) info: CaseInfo,
    /// The case as given to the handle. This is a closure if the case has an environment and
    /// its function otherwise.
    pub(super) handler: Value,
    pub(super) function: Value,
    pub(super) generics: Option<Arc<Vec<Type>>>,
    pub(super) environment: Option<Value>,
    /// The variable holding the case as a closure, and the expression binding it
    closure: Option<(Var, ExprId)>,
    /// The case's type as seen from the handle
    pub(super) case_type: Type,
    pub(super) operation_type: Type,
}

impl Case {
    /// The case's old closure is unused once the case's function changes type
    pub(super) fn retire_closure(&self, definition: &mut Definition) {
        if let Some((closure, binding)) = self.closure {
            definition.vars[closure].typ = Type::UNIT;
            let unit = Prim::Unary(UnaryOp::Transmute, Value::Unit);
            match &mut definition.exprs[binding] {
                Expr::Let { var, value, .. } if *var == closure => *value = unit,
                // Moved by a rewrite since
                _ => definition.rebind(closure, unit),
            }
        }
    }

    /// The case's function is about to become the function its capability holds for the operation
    pub(super) fn retype_as_operation(&self, definition: &mut Definition) {
        if let Value::Var(function) = self.function {
            definition.vars[function].typ = self.operation_type;
        }
        self.retire_closure(definition);
    }

    /// The function the capability holds for this case's operation when the case is called by
    /// the code performing it. It is packed with the frame of its handle and the frame stack
    /// of that handle, which is null if there is none.
    pub(super) fn direct_operation(
        &self, definition: &mut Definition, bindings: &mut Vec<Binding>, frame: Value, frames: Value,
    ) -> Value {
        self.retype_as_operation(definition);
        let environment = self.environment.unwrap_or(Value::Unit);
        pack_operation(definition, bindings, self.function, environment, frame, frames, self.operation_type)
    }
}

/// Packs a function with the record read by a case which is called by the code performing its
/// operation. The record holds the frame of its handle, the frame stack of that handle, and the
/// case's environment.
pub(super) fn pack_operation(
    definition: &mut Definition, bindings: &mut Vec<Binding>, function: Value, environment: Value, frame: Value,
    frames: Value, operation_type: Type,
) -> Value {
    let environment_type = definition.local_type(&environment).expect("an environment is local");
    let record = Prim::MakeTuple(vec![frame, frames, environment]);
    let record = bind(definition, bindings, record_type(environment_type), record);
    let record = bind(definition, bindings, Type::POINTER, Prim::StackAlloc { value: record, immutable: false });
    bind(definition, bindings, operation_type, Prim::PackClosure { function, environment: record })
}

/// What a case called by the code performing its operation finds through the pointer it is given
/// in place of an environment. This is the frame of its handle, the frame stack of that handle,
/// and the case's own environment. The frame stack is null if no case of the handle pushes frames.
pub(super) fn record_type(environment: Type) -> Type {
    Type::tuple(vec![Type::POINTER, Type::POINTER, environment])
}

mod record {
    pub(super) const HANDLE_FRAME: u32 = 0;
    pub(super) const FRAME_STACK: u32 = 1;
    pub(super) const ENVIRONMENT: u32 = 2;
}

/// A [Callee::Resume] call a case is split at
struct Site {
    /// The `result = resume(argument); rest` call
    call: ExprId,
    argument: Value,
    result: Var,
    rest: ExprId,

    /// Each continuation defined before resume which the code after it uses as well
    shared: Vec<ContId>,

    /// Where the resume call unwinds to, if that does more than unwinding further by dropping
    /// what the case owns across the call
    cleanup: Option<ContId>,

    /// Each variable defined before resume and used after it
    live: Vec<Var>,
}

/// Where to split a case which resumes outside of tail position
pub(super) struct Split {
    sites: Vec<Site>,

    /// Each stack slot the code after a resume may still use, which is moved into the frame.
    /// An entry holds where the slot is allocated, the variable pointing to it and the type it
    /// holds. The slots are in the order of their fields in the frame type.
    slots: Vec<(ExprId, Var, Type)>,

    /// The other variables live across any resume, in the order of their fields in
    /// the frame type after the slots
    live: Vec<Var>,

    /// A tuple of the slots followed by the live variables, in terms of the case's generics
    frame_type: Type,
}

/// What the handle of a split case decides for it. Copies of one handle expression share its
/// cases and decide the same.
struct Plan {
    /// The new definition for the code after each resume
    afters: Vec<DefinitionId>,
    /// The new definition running the cleanup of each site, for a frame which is never resumed into
    abandons: Vec<Option<DefinitionId>>,
    /// The tag of the case's first resume among those of its handle, if there are several
    first_tag: Option<u32>,
    /// The frame type of the handle in terms of this case's generics, if it can be expressed in them
    frame_type: Option<Type>,
}

impl Plan {
    fn new(split: &Split, first_tag: Option<u32>, frame_type: Option<Type>) -> Plan {
        let afters = mapvec(&split.sites, |_| next_definition_id());
        let abandons = mapvec(&split.sites, |site| site.cleanup.is_some().then(next_definition_id));
        Plan { afters, abandons, first_tag, frame_type }
    }
}

pub(super) fn case_function(case_type: &Type) -> &'static FunctionType {
    let TypeKind::Function(function) = case_type.kind() else { unreachable!("a handler case is a function") };
    function
}

/// The parts of the type `fn arguments.. resume [evidence] [environment] -> result` of a handler
/// case. A case takes evidence if the body of its handle runs in a coroutine, since whoever resumes
/// the body decides the capabilities the case goes on with.
pub(super) struct CaseSignature {
    pub(super) function: &'static FunctionType,
    /// The index of resume among the parameters, which follows the operation's arguments
    pub(super) resume_index: usize,
    pub(super) resume: &'static FunctionType,
    pub(super) evidence: Option<Type>,
}

impl CaseSignature {
    pub(super) fn new(case_type: &Type, resume_use: ResumeUse) -> Self {
        let function = case_function(case_type);
        let evidence = resume_use.in_coroutine().then(|| *function.parameters.last().unwrap());
        let resume_index = function.parameters.len() - 1 - evidence.is_some() as usize;
        let TypeKind::Function(resume) = function.parameters[resume_index].kind() else {
            unreachable!("`resume` is a function")
        };
        Self { function, resume_index, resume, evidence }
    }

    /// The types of the operation's arguments
    pub(super) fn arguments(&self) -> &'static [Type] {
        &self.function.parameters[..self.resume_index]
    }

    /// The type of the operation's result, which resume is called with
    pub(super) fn operation_result(&self) -> Type {
        self.resume.parameters.first().cloned().unwrap_or(Type::UNIT)
    }

    /// The type of the function a capability holds for the operation, which is
    /// `fn arguments.. [Pointer] -> operation_result`. The pointer is to whatever the lowered case
    /// needs.
    pub(super) fn operation_type(&self) -> Type {
        let (parameters, return_type) = (self.arguments().to_vec(), self.operation_result());
        Type::from(FunctionType { parameters, environment: Type::POINTER, return_type })
    }
}

impl Program {
    /// Finds the shape of every handler case and how it will be lowered
    pub(crate) fn classify_cases(&self) -> Cases {
        let mut cases = FxHashMap::default();
        for definition in self.definitions.values() {
            let DefinitionKind::HandlerCase(resume_use) = definition.kind else { continue };
            cases.insert(definition.id, CaseInfo { resume_use, shape: definition.case_shape() });
        }
        Cases(cases)
    }

    pub(crate) fn lower_handlers(&mut self, cases: &Cases) {
        let mut splits = FxHashMap::default();
        for (id, info) in &cases.0 {
            if info.lowering() == Lowering::Split
                && let Some(definition) = self.definitions.get(id)
            {
                splits.insert(*id, definition.split_at_resumes(self));
            }
        }

        let frame_stack = (!splits.is_empty()).then(|| FrameStack::new(self));
        let mut context = Context {
            cases,
            splits,
            frame_stack,
            plans: FxHashMap::default(),
            new_definitions: Vec::new(),
            coroutine_entry: None,
            unowned_resume_drop: None,
        };

        for id in self.definitions_with_handles() {
            let mut definition = self.definitions.remove(&id).unwrap();
            // Nothing can perform the operations of a handle whose capability is unused, which
            // leaves only its body
            definition.remove_unused_bindings();
            for expr in definition.reachable_exprs() {
                if matches!(definition.exprs[expr], Expr::Handle { .. }) {
                    self.lower_handle(&mut context, &mut definition, expr);
                }
            }
            self.definitions.insert(id, definition);
        }

        for (id, info) in &cases.0 {
            let Some(definition) = self.definitions.get_mut(id) else { continue };
            match info.lowering() {
                Lowering::Direct => {
                    let dropped = definition.binds_resume().then(|| context.unowned_resume_drop());
                    let never_called = definition.lower_case(info.shape, dropped);
                    context.new_definitions.extend(never_called);
                },
                Lowering::Split => {
                    let split = &context.splits[id];
                    // Without a plan no handle is left which uses the case
                    let plan = context.plans.remove(id).unwrap_or_else(|| Plan::new(split, None, None));
                    context.new_definitions.extend(definition.lower_split_case(
                        split,
                        plan,
                        context.frame_stack.unwrap(),
                    ));
                },
                Lowering::Reify => definition.reify_resume(),
            }
        }
        for definition in context.new_definitions.drain(..) {
            self.definitions.insert(definition.id, definition);
        }
    }

    /// The cases of a handle of the given definition. Each is a known definition since the
    /// handle was built with them.
    fn handle_cases(&self, context: &Context, definition: &Definition, cases: &[super::HandlerCase]) -> Vec<Case> {
        let lets = Lets::new(definition);
        let resolver = Resolver { definition, lets: &lets };
        mapvec(cases, |case| {
            let handler = resolver.resolve(case.handler);
            let (function, closure) = match resolver.prim(handler) {
                Some((var, Prim::PackClosure { function, .. })) => {
                    (resolver.resolve(*function), Some((var, lets.binding(var).unwrap())))
                },
                _ => (handler, None),
            };
            let known = resolver.known_function(handler);
            let known = known
                .unwrap_or_else(|| panic!("a case of a `handle` in `{}` is not a known function", definition.name));
            let info = context.cases.get(known.id).expect("a case of a `handle` is a handler case");
            let case_type = self.definitions[&known.id].typ.substitute_optional(known.generics.as_deref());
            let operation_type = CaseSignature::new(&case_type, info.resume_use).operation_type();
            Case {
                id: known.id,
                info,
                handler: case.handler,
                function,
                generics: known.generics,
                environment: known.environment,
                closure,
                case_type,
                operation_type,
            }
        })
    }

    /// Replaces the handle expression with code building its capability and running its body
    fn lower_handle(&self, context: &mut Context, definition: &mut Definition, handle: ExprId) {
        let Expr::Handle { capability, frame, landing, further, cases, body, exit } = definition.exprs[handle].clone()
        else {
            unreachable!()
        };

        let found = self.handle_cases(context, definition, &cases);
        if found.iter().any(|case| case.info.resume_use != ResumeUse::Scoped) {
            let Expr::Call { callee, .. } = definition.exprs[body] else {
                unreachable!("the body of a `handle` is a call")
            };
            let body_type = self.type_of(definition, &callee.function().unwrap().0);
            let capability_type = definition.vars[capability].typ;
            let handle = coroutine::Handle { expr: handle, further, body, exit, capability_type };
            return coroutine::lower_handle(context, definition, handle, &found, &body_type);
        }

        let mut bindings = Vec::new();
        let result_type = definition.parameter_type(exit);
        let split: Vec<&Case> = found.iter().filter(|case| case.info.lowering() == Lowering::Split).collect();

        let frames = (!split.is_empty()).then(|| {
            let frame_types = mapvec(&split, |case| {
                context.splits[&case.id].frame_type.substitute_optional(case.generics.as_deref())
            });
            let frame_type = frames::frame_type(frame_types);
            let (state, stride) = frames::new_stack(definition, &mut bindings, frame_type);
            Frames { state, stride, frame_type, pop: context.frame_stack.unwrap().pop }
        });

        // The frame type is always the same if only one case pushes frames or no frame mentions
        // generics. The case can then use its size and tag offset as constants.
        let static_frame_type = (split.len() == 1
            || split.iter().all(|case| !context.splits[&case.id].frame_type.contains_generics()))
        .then(|| {
            let frame_types = mapvec(&split, |case| context.splits[&case.id].frame_type);
            frames::frame_type(frame_types)
        });

        // The functions running the code after each resume, and dropping what a frame which is
        // never resumed into owns, as seen from here. Each is found by the tag of its frame.
        let after_type = Type::function(vec![Type::POINTER, result_type], result_type);
        let abandon_type = Type::function(vec![Type::POINTER], Type::POINTER);
        let site_count: usize = split.iter().map(|case| context.splits[&case.id].sites.len()).sum();
        let tagged = site_count > 1;
        let mut afters = Vec::new();
        let mut abandons = Vec::new();
        for case in &split {
            let first_tag = tagged.then_some(afters.len() as u32);
            let case_split = &context.splits[&case.id];
            let plan =
                context.plans.entry(case.id).or_insert_with(|| Plan::new(case_split, first_tag, static_frame_type));
            assert_eq!(plan.first_tag, first_tag, "a handler case is shared by different `handle` expressions");
            let mut value =
                |id: DefinitionId, typ: &Type| instantiate(definition, &mut bindings, id, case.generics.clone(), *typ);
            for (after, abandon) in plan.afters.iter().zip(&plan.abandons) {
                afters.push(value(*after, &after_type));
                abandons.push(abandon.map(|abandon| value(abandon, &abandon_type)));
            }
        }

        let frame_stack = match &frames {
            Some(frames) => frames.state,
            None => null_pointer(definition, &mut bindings),
        };
        let operations = mapvec(&found, |case| case.direct_operation(definition, &mut bindings, frame, frame_stack));
        bindings.push(Binding::Let(capability, Prim::MakeTuple(operations)));
        let rest = match frames {
            Some(frames) => {
                let handle = HandleEnds { frame, landing, further, body, exit };
                definition.run_frames(handle, frames, &afters, &abandons)
            },
            None => body,
        };
        definition.replace(handle, bindings, rest);
    }
}

/// The parts of a handle expression its lowering is built around
struct HandleEnds {
    frame: Value,
    landing: ContId,
    further: ContId,
    body: ExprId,
    exit: ContId,
}

/// The frame stack of a handle being lowered
struct Frames {
    /// The pointer to the state of its frame stack
    state: Value,
    /// The size of a frame
    stride: Value,
    frame_type: Type,
    pop: DefinitionId,
}

impl Definition {
    /// Returns the body of the handle followed by the code which runs its frames. Once the body
    /// finishes, each frame is popped and the result passed through the code after its resume.
    ///
    /// For each tag a frame may have, afters holds the function running that code and abandons
    /// the function dropping what such a frame owns if it is never resumed into.
    fn run_frames(
        &mut self, handle: HandleEnds, frames: Frames, afters: &[Value], abandons: &[Option<Value>],
    ) -> ExprId {
        let definition = self;
        let HandleEnds { frame, landing, further, body, exit } = handle;
        let result_type = definition.parameter_type(exit);
        let result = definition.new_var(result_type);
        let finish = definition.new_cont(ContKind::Loop, vec![result]);
        let result = Value::Var(result);
        let pop_frame = |definition: &mut Definition, bindings: &mut Vec<Binding>| {
            let pop = Value::Definition(frames.pop);
            let frame = call(definition, bindings, Type::POINTER, pop, vec![frames.state, frames.stride]);
            (frame, is_null(definition, bindings, frame))
        };

        let frame_tag = |definition: &mut Definition, bindings: &mut Vec<Binding>, frame: Value| {
            load_field(definition, bindings, frame, &frames.frame_type, frames::TAG, Type::int(IntegerKind::U32))
        };

        // A case exiting this handle ends its body early with the result it stored. Any resume
        // a case is waiting on returns that result, so the frames are run with it as if the body
        // had finished.
        //
        // Unwinding to any other handle abandons the frames. Each is popped and, in place
        // of the code after its resume, drops what its case owned across the resume.
        // If that unwinds in turn, the remaining frames are abandoned for its target instead.
        let target = definition.new_var(Type::POINTER);
        let abandon = definition.new_cont(ContKind::Join, vec![target]);
        let drain = definition.new_cont(ContKind::Loop, Vec::new());
        let mut pop = Vec::new();
        let (abandoned, is_empty) = pop_frame(definition, &mut pop);
        let unwound = definition.push(Expr::Jump { cont: further, arguments: vec![Value::Var(target)] });
        let clean = |definition: &mut Definition, cleanup: Option<Value>| {
            let mut bindings = Vec::new();
            if let Some(cleanup) = cleanup {
                let callee = Callee::Function(cleanup);
                call_value(definition, &mut bindings, Type::POINTER, callee, vec![abandoned], Some(abandon));
            }
            let again = definition.push(Expr::Jump { cont: drain, arguments: Vec::new() });
            definition.prepend(bindings, again)
        };
        let again = if abandons.iter().all(Option::is_none) {
            clean(definition, None)
        } else {
            dispatch_on_tag(
                definition,
                abandons,
                |definition, bindings| frame_tag(definition, bindings, abandoned),
                clean,
            )
        };
        let branch = definition.push(Expr::If { condition: is_empty, then: unwound, else_: again });
        definition.conts[drain].body = Some(definition.prepend(pop, branch));
        let start = definition.push(Expr::Jump { cont: drain, arguments: Vec::new() });
        let start = definition.push(Expr::LetCont { conts: vec![drain], rest: start });
        let caught = catch_at_frame(definition, Value::Var(target), frame, result_type, finish, start);
        definition.conts[abandon].body = Some(caught);

        definition.redirect_conts(body, exit, finish);
        definition.redirect_conts(body, landing, abandon);

        let mut pop = Vec::new();
        let (frame, is_empty) = pop_frame(definition, &mut pop);
        let done = definition.push(Expr::Jump { cont: exit, arguments: vec![result] });

        let run = |definition: &mut Definition, after: Value| {
            let mut bindings = Vec::new();
            let arguments = vec![frame, result];
            let callee = Callee::Function(after);
            let result = call_value(definition, &mut bindings, result_type, callee, arguments, Some(abandon));
            let next = definition.push(Expr::Jump { cont: finish, arguments: vec![result] });
            definition.prepend(bindings, next)
        };
        let dispatch =
            dispatch_on_tag(definition, afters, |definition, bindings| frame_tag(definition, bindings, frame), run);
        let branch = definition.push(Expr::If { condition: is_empty, then: done, else_: dispatch });
        definition.conts[finish].body = Some(definition.prepend(pop, branch));
        definition.push(Expr::LetCont { conts: vec![finish, abandon], rest: body })
    }
}

/// Runs the given function on the only entry, or on the entry the tag selects if there are several
fn dispatch_on_tag<T: Copy>(
    definition: &mut Definition, entries: &[T], tag: impl FnOnce(&mut Definition, &mut Vec<Binding>) -> Value,
    mut each: impl FnMut(&mut Definition, T) -> ExprId,
) -> ExprId {
    if let [entry] = entries {
        return each(definition, *entry);
    }
    let mut dispatch = Vec::new();
    let tag = tag(definition, &mut dispatch);
    let cases = mapvec(entries.iter().enumerate(), |(i, entry)| (i as u64, each(definition, *entry)));
    let default = definition.push(Expr::Unreachable);
    let switch = definition.push(Expr::Switch { value: tag, cases, default });
    definition.prepend(dispatch, switch)
}

pub(super) struct Context<'a> {
    pub(super) cases: &'a Cases,
    splits: FxHashMap<DefinitionId, Split>,
    frame_stack: Option<FrameStack>,
    plans: FxHashMap<DefinitionId, Plan>,

    /// Definitions generated along the way, to be added to the program
    pub(super) new_definitions: Vec<Definition>,

    coroutine_entry: Option<DefinitionId>,
    unowned_resume_drop: Option<DefinitionId>,
}

impl Context<'_> {
    /// A `fn (state: Pointer) (evidence: Pointer) -> Unit` which does nothing, used as the code
    /// dropping a resume which owns nothing
    fn unowned_resume_drop(&mut self) -> DefinitionId {
        *self.unowned_resume_drop.get_or_insert_with(|| {
            let parameters = vec![Type::POINTER, Type::POINTER];
            let (mut drop, _) =
                new_definition("drop_unowned_resume", 0, parameters, Type::NO_CLOSURE_ENV, Type::UNIT);
            drop.body = drop.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![Value::Unit] });
            let id = drop.id;
            self.new_definitions.push(drop);
            id
        })
    }

    /// The function every coroutine starts in
    pub(super) fn coroutine_entry(&mut self) -> DefinitionId {
        *self.coroutine_entry.get_or_insert_with(|| {
            let entry = coroutine::coroutine_entry();
            let id = entry.id;
            self.new_definitions.push(entry);
            id
        })
    }
}

impl Definition {
    /// Resuming and then exiting with the result is the same as returning to the code which
    /// performed the operation, so `x = resume(v); jump exit(x)` becomes `jump return(v)`.
    pub(super) fn resumes_to_returns(&mut self) {
        for expr in self.reachable_exprs() {
            if let Expr::Call { result, callee: Callee::Resume, arguments, rest, .. } = &self.exprs[expr]
                && arguments.len() == 1
                && self.passes_to(*rest, *result, ContId::EXIT)
            {
                self.exprs[expr] = Expr::Jump { cont: ContId::RETURN, arguments: arguments.clone() };
            }
        }
    }

    fn case_shape(&self) -> CaseShape {
        let mut shape = CaseShape::TailResumptive;
        for expr in self.reachable_exprs() {
            match &self.exprs[expr] {
                Expr::Call { callee: Callee::Resume, .. } => return CaseShape::Resumes,
                Expr::Jump { cont: ContId::EXIT, .. } => shape = CaseShape::Exits,
                _ => (),
            }
        }
        shape
    }

    /// Finds each resume this case is split at and what its frame must hold
    fn split_at_resumes(&self, program: &Program) -> Split {
        let reachable = self.reachable_exprs();
        let is_resume = |expr: &ExprId| matches!(self.exprs[*expr], Expr::Call { callee: Callee::Resume, .. });
        let mut calls: Vec<ExprId> = reachable.iter().copied().filter(is_resume).collect();
        calls.sort();
        let mut after = FxHashSet::default();
        let sites = mapvec(calls, |call| self.resume_site(call, &mut after));

        let mut live = Vec::new();
        for var in sites.iter().flat_map(|site| &site.live) {
            if !live.contains(var) {
                live.push(*var);
            }
        }

        // A stack slot allocated anywhere else moves into the frame if the code after a resume
        // may use it. That is the case if its pointer is live across one or may have been kept
        // somewhere.
        let escaping = self.escaping_pointers(&reachable);
        let mut slots = Vec::new();
        for expr in reachable {
            let Expr::Let { var, value, .. } = &self.exprs[expr] else { continue };
            if after.contains(&expr) || !(live.contains(var) || escaping.contains(var)) {
                continue;
            }
            match value {
                Prim::StackAlloc { value, .. } => slots.push((expr, *var, program.type_of(self, value))),
                Prim::StackAllocUninit(typ) => slots.push((expr, *var, *typ)),
                Prim::StackAllocBytes(_) => {
                    unreachable!("only existentialization allocates a dynamic number of bytes")
                },
                _ => (),
            }
        }
        // A slot in the frame is found there, so its pointer is not saved as well
        live.retain(|var| !slots.iter().any(|(_, slot, _)| slot == var));
        let field_types = slots.iter().map(|(_, _, typ)| *typ);
        let field_types = field_types.chain(live.iter().map(|var| self.vars[*var].typ)).collect();
        Split { sites, slots, live, frame_type: Type::tuple(field_types) }
    }

    /// Each variable used other than to load from or store to what it points to. A pointer which
    /// is not among these is never copied anywhere, passed on or offset.
    fn escaping_pointers(&self, exprs: &[ExprId]) -> FxHashSet<Var> {
        let mut escaping = FxHashSet::default();
        for expr in exprs {
            let through = match &self.exprs[*expr] {
                Expr::Let { value: Prim::Unary(UnaryOp::Deref, pointer), .. } => Some(*pointer),
                Expr::Let { value: Prim::Store { pointer, value }, .. } if pointer != value => Some(*pointer),
                _ => None,
            };
            self.exprs[*expr].for_each_value(|value| {
                if let Value::Var(var) = value
                    && Some(*value) != through
                {
                    escaping.insert(*var);
                }
            });
        }
        escaping
    }

    /// Finds what the code after the resume at the given call needs. The expressions nested in
    /// that code are added to the given set.
    ///
    /// The type checker has resume called at most once on any path through a case, and never
    /// in a loop or a closure, which is what makes splitting at each call possible.
    fn resume_site(&self, call: ExprId, after_set: &mut FxHashSet<ExprId>) -> Site {
        let Expr::Call { result, arguments, rest, unwind, .. } = &self.exprs[call] else { unreachable!() };
        let [argument] = arguments.as_slice() else { unreachable!("`resume` takes one argument") };
        let cleanup = unwind.filter(|unwind| !self.only_unwinds(*unwind));

        debug_assert!(
            !self.conts.values().any(|cont| {
                cont.kind == ContKind::Loop && cont.body.is_some_and(|body| self.exprs_within(body).contains(&call))
            }),
            "`resume` is called in a loop in `{}`",
            self.name
        );

        let mut after = self.exprs_within(*rest);
        after_set.extend(after.iter().copied());

        // The code after resume may still use continuations defined before it, such as those
        // dropping what the case owns when it unwinds, which it then needs a copy of
        let mut shared = Vec::new();
        let mut local_conts = FxHashSet::default();
        let mut checked = 0;
        // A frame which is never resumed into runs the cleanup, so the frame holds what that uses
        if let Some(cleanup) = cleanup {
            shared.push(cleanup);
            after.extend(self.exprs_within(self.conts[cleanup].body.expect("a call unwinds to a local continuation")));
        }
        while checked < after.len() {
            for expr in &after[checked..] {
                if let Expr::LetCont { conts, .. } = &self.exprs[*expr] {
                    local_conts.extend(conts.iter().copied());
                }
            }
            let mut added = Vec::new();
            for expr in &after[checked..] {
                let resumes = matches!(&self.exprs[*expr], Expr::Call { callee: Callee::Resume, .. });
                assert!(!resumes || *expr == call, "`{}` resumes twice", self.name);
                for cont in self.exprs[*expr].conts_used().into_iter().flatten() {
                    let known = matches!(cont, ContId::EXIT | ContId::UNWIND) || local_conts.contains(&cont);
                    if known || shared.contains(&cont) {
                        continue;
                    }
                    let body = self.conts[cont].body.unwrap_or_else(|| panic!("`{}` resumes twice", self.name));
                    shared.push(cont);
                    added.extend(self.exprs_within(body));
                }
            }
            checked = after.len();
            after.extend(added);
        }

        let mut defined = FxHashSet::default();
        defined.insert(*result);
        for cont in local_conts.iter().chain(&shared) {
            defined.extend(self.conts[*cont].parameters.iter().copied());
        }
        defined.extend(after.iter().filter_map(|expr| self.exprs[*expr].bound_var()));
        let mut live = Vec::new();
        for expr in &after {
            self.exprs[*expr].for_each_value(|value| {
                if let Value::Var(var) = value
                    && !defined.contains(var)
                    && !live.contains(var)
                {
                    live.push(*var);
                }
            });
        }
        Site { call, argument: *argument, result: *result, rest: *rest, shared, cleanup, live }
    }

    /// Replaces this case's environment parameter with the pointer to its record, binding
    /// the environment to what it finds there. Returns the pointer and the type it points to.
    fn take_record(&mut self, bindings: &mut Vec<Binding>) -> (Value, Type) {
        let case_type = case_function(&self.typ);
        let environment = case_type.environment().map(|typ| (self.parameters.pop().unwrap(), *typ));
        let pointer = self.new_var(Type::POINTER);
        self.parameters.push(pointer);
        let pointer = Value::Var(pointer);
        let record_type = record_type(environment.as_ref().map_or(Type::UNIT, |(_, typ)| *typ));
        if let Some((environment, environment_type)) = environment {
            let field = load_field_into(self, bindings, environment, pointer, &record_type, record::ENVIRONMENT);
            self.read_fields_in_place(environment, field, environment_type);
        }
        (pointer, record_type)
    }

    /// Reads each field taken from the given tuple out of the storage it was loaded from
    /// instead, which is never written to. A tuple only used for its fields is then never
    /// copied as a whole.
    fn read_fields_in_place(&mut self, tuple: Var, pointer: Value, tuple_type: Type) {
        for expr in self.reachable_exprs() {
            if let Expr::Let { var, value: Prim::IndexTuple { tuple: from, index }, rest } = self.exprs[expr]
                && from == Value::Var(tuple)
            {
                let mut b = Vec::new();
                load_field_into(self, &mut b, var, pointer, &tuple_type, index);
                self.replace(expr, b, rest);
            }
        }
    }

    /// Exiting stores the result in the frame of the handle and unwinds to it
    pub(super) fn exit_through(&mut self, handle_frame: Value, value: Value, unwind: ContId) -> ExprId {
        let mut store = Vec::new();
        bind(self, &mut store, Type::UNIT, Prim::Store { pointer: handle_frame, value });
        let unwind = self.push(Expr::Jump { cont: unwind, arguments: vec![handle_frame] });
        self.prepend(store, unwind)
    }

    /// True if this case has resume as a value
    fn binds_resume(&self) -> bool {
        self.exprs.values().any(|expr| matches!(expr, Expr::Let { value: Prim::ReifyResume, .. }))
    }

    /// Turns this handler case into the function its capability holds for the operation.
    ///
    /// A [ResumeUse::Driven] case drops resume where it does not resume, as the cases next to
    /// it must, but called this way its resume owns nothing. It is then a closure which is
    /// never called and which does nothing when dropped. The function it closes over is
    /// returned, to be added to the program.
    fn lower_case(&mut self, shape: CaseShape, unowned_resume_drop: Option<DefinitionId>) -> Option<Definition> {
        let mut bindings = Vec::new();
        let (record, record_type) = self.take_record(&mut bindings);
        // The code performing the operation passes no evidence. A case of a handle whose body runs
        // in a coroutine finds it in the coroutine's state, which its record holds.
        let signature = self.case_signature();
        if signature.evidence.is_some() {
            let evidence = self.parameters.remove(signature.resume_index);
            let state = load_field(self, &mut bindings, record, &record_type, record::HANDLE_FRAME, Type::POINTER);
            let cell = coroutine::cell(self, &mut bindings, state);
            bindings.push(Binding::Let(evidence, Prim::EvidenceInto(cell)));
        }
        let mut never_called = None;
        for expr in self.reachable_exprs() {
            let Expr::Let { var, value: Prim::ReifyResume, rest } = self.exprs[expr] else { continue };
            let drop = Value::Definition(
                unowned_resume_drop.expect("a case which binds `resume` is given the code to drop it"),
            );
            let mut resume = Vec::new();
            let state = bind(self, &mut resume, Type::tuple(vec![coroutine::drop_type()]), Prim::MakeTuple(vec![drop]));
            let state = bind(self, &mut resume, Type::POINTER, Prim::StackAlloc { value: state, immutable: true });
            let resume_type = self.vars[var].typ;
            let function = never_called.get_or_insert_with(|| self.never_called_resume(resume_type)).id;
            let function = function_value(self, &mut resume, function, resume_type);
            resume.push(Binding::Let(var, Prim::PackClosure { function, environment: state }));
            self.replace(expr, resume, rest);
        }
        if shape == CaseShape::Exits {
            let handle_frame =
                load_field(self, &mut bindings, record, &record_type, record::HANDLE_FRAME, Type::POINTER);
            for expr in self.reachable_exprs() {
                if let Expr::Jump { cont: ContId::EXIT, arguments } = &self.exprs[expr] {
                    let exit = self.exit_through(handle_frame, arguments[0], ContId::UNWIND);
                    self.splice(expr, exit);
                }
            }
        }
        self.finish_as_operation(bindings);
        never_called
    }

    /// The function of an unowned resume of this case, which shares its generics
    fn never_called_resume(&self, resume_type: Type) -> Definition {
        let TypeKind::Function(resume) = resume_type.kind() else { unreachable!("`resume` is a function") };
        let parameters = resume.parameters.clone();
        new_definition("never_called_resume", self.generic_count, parameters, resume.environment, resume.return_type).0
    }

    /// Makes this case the function its capability holds for the operation, which starts by
    /// running the given bindings
    fn finish_as_operation(&mut self, bindings: Vec<Binding>) {
        self.body = self.prepend(bindings, self.body);
        self.typ = self.case_signature().operation_type();
        self.kind = DefinitionKind::Function;
    }

    /// The signature of this handler case
    pub(super) fn case_signature(&self) -> CaseSignature {
        let DefinitionKind::HandlerCase(resume_use) = self.kind else {
            unreachable!("`{}` is not a handler case", self.name)
        };
        CaseSignature::new(&self.typ, resume_use)
    }

    /// Splits this handler case at each resume. It becomes the function its capability holds
    /// for the operation, which pushes a frame as it starts. Reaching a resume returns the
    /// value it resumes with, leaving the frame for the code after it. Leaving any other way
    /// pops the frame again.
    ///
    /// The code after each resume is returned as a new `fn (frame: Pointer) (result: r) -> r`
    /// definition, along with a `fn (frame: Pointer) -> Pointer` running its cleanup if
    /// there is one.
    fn lower_split_case(&mut self, split: &Split, plan: Plan, frame_stack: FrameStack) -> Vec<Definition> {
        let case_type = case_function(&self.typ);
        let frame_field = |frame: Value, index: usize| Prim::GetFieldPtr {
            struct_ptr: frame,
            struct_type: split.frame_type,
            index: index as u32,
        };
        let slot_field = |var: Var| split.slots.iter().position(|(_, slot, _)| *slot == var);
        let live_field = |var: Var| split.slots.len() + split.live.iter().position(|live| *live == var).unwrap();

        // A copy of this case which starts by finding each variable live at a site in its frame
        let part = |site: &Site, id: DefinitionId, suffix: &str, typ: Type| {
            let mut part = self.clone();
            part.id = id;
            part.name = Arc::new(format!("{}_{suffix}", self.name));
            part.kind = DefinitionKind::Function;
            part.typ = typ;
            let frame = part.new_var(Type::POINTER);
            part.parameters = vec![frame];
            let mut bindings = Vec::new();
            for live in &site.live {
                if let Some(slot) = slot_field(*live) {
                    bindings.push(Binding::Let(*live, frame_field(Value::Var(frame), slot)));
                    continue;
                }
                let index = live_field(*live) as u32;
                load_field_into(&mut part, &mut bindings, *live, Value::Var(frame), &split.frame_type, index);
            }
            (part, bindings)
        };

        let return_type = case_type.return_type;
        let after_type = Type::function(vec![Type::POINTER, return_type], return_type);
        let mut parts = Vec::new();
        for (i, site) in split.sites.iter().enumerate() {
            // The code after resume returns where it exited
            let (mut after, bindings) = part(site, plan.afters[i], "after_resume", after_type);
            after.parameters.push(site.result);
            let mut rest = site.rest;
            if !site.shared.is_empty() {
                rest = after.push(Expr::LetCont { conts: site.shared.clone(), rest });
            }
            after.redirect_conts(rest, ContId::EXIT, ContId::RETURN);
            after.body = after.prepend(bindings, rest);
            parts.push(after);

            // The cleanup returns where it would unwind further
            let Some(id) = plan.abandons[i] else { continue };
            let cleanup = site.cleanup.expect("only a `resume` with a cleanup is given an id for it");
            let (mut abandon, mut bindings) =
                part(site, id, "abandon", Type::function(vec![Type::POINTER], Type::POINTER));
            let target = abandon.new_var(Type::POINTER);
            let done = abandon.new_cont(ContKind::Join, vec![target]);
            abandon.conts[done].body =
                Some(abandon.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![Value::Var(target)] }));

            let no_target = null_pointer(&mut abandon, &mut bindings);
            let start = abandon.push(Expr::Jump { cont: cleanup, arguments: vec![no_target] });
            let start = abandon.push(Expr::LetCont { conts: site.shared.clone(), rest: start });
            abandon.redirect_conts(start, ContId::UNWIND, done);
            let start = abandon.push(Expr::LetCont { conts: vec![done], rest: start });
            abandon.body = abandon.prepend(bindings, start);
            parts.push(abandon);
        }

        let mut bindings = Vec::new();
        let (record, record_type) = self.take_record(&mut bindings);
        let handle_frame = load_field(self, &mut bindings, record, &record_type, record::HANDLE_FRAME, Type::POINTER);
        let state = load_field(self, &mut bindings, record, &record_type, record::FRAME_STACK, Type::POINTER);

        // The size of a frame and where its tag is are constants if the frame type is known
        // here, and read from the frame stack otherwise
        let frame_type = plan.frame_type.ok_or_else(|| State::load(self, &mut bindings, state));
        let stride = match frame_type {
            Ok(frame_type) => bind(self, &mut bindings, Type::USZ, Prim::SizeOf(frame_type)),
            Err(loaded) => loaded.get(self, &mut bindings, field::STRIDE),
        };
        let push = Value::Definition(frame_stack.push);
        let frame = call(self, &mut bindings, Type::POINTER, push, vec![state, stride]);
        // The tag of the case's first resume, and where a frame's tag is stored
        let tag = plan.first_tag.map(|first_tag| {
            let pointer = match frame_type {
                Ok(frame_type) => field_pointer(self, &mut bindings, frame, &frame_type, frames::TAG),
                Err(loaded) => {
                    let offset = loaded.get(self, &mut bindings, field::TAG_OFFSET);
                    bind(self, &mut bindings, Type::POINTER, Prim::PointerOffset { pointer: frame, offset })
                },
            };
            (first_tag, pointer)
        });

        // Allocate each stack slot in the frame instead
        for (i, (slot, ..)) in split.slots.iter().enumerate() {
            let Expr::Let { var, value, rest } = self.exprs[*slot].clone() else { unreachable!() };
            let mut b = vec![Binding::Let(var, frame_field(frame, i))];
            if let Prim::StackAlloc { value, .. } = value {
                bind(self, &mut b, Type::UNIT, Prim::Store { pointer: Value::Var(var), value });
            }
            self.replace(*slot, b, rest);
        }

        // Each resume tags the frame, saves what the code after it needs, then returns the
        // value it was called with
        let mut resumed = FxHashSet::default();
        for (i, site) in split.sites.iter().enumerate() {
            let mut save = Vec::new();
            if let Some((first_tag, pointer)) = tag {
                let value = Value::Integer(IntConstant::U32(first_tag + i as u32));
                bind(self, &mut save, Type::UNIT, Prim::Store { pointer, value });
            }
            for live in site.live.iter().filter(|live| slot_field(**live).is_none()) {
                store_field(self, &mut save, frame, &split.frame_type, live_field(*live) as u32, Value::Var(*live));
            }
            let resume = self.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![site.argument] });
            self.replace(site.call, save, resume);
            resumed.extend([resume, site.call]);
        }

        // Any other way out leaves no code to come back to, so the frame is popped again
        for expr in self.reachable_exprs() {
            let Expr::Jump { cont: cont @ (ContId::RETURN | ContId::EXIT | ContId::UNWIND), arguments } =
                &self.exprs[expr]
            else {
                continue;
            };
            if resumed.contains(&expr) {
                continue;
            }
            let (cont, arguments) = (*cont, arguments.clone());
            let mut pop = Vec::new();
            call(self, &mut pop, Type::POINTER, Value::Definition(frame_stack.pop), vec![state, stride]);
            let leave = match cont {
                ContId::EXIT => self.exit_through(handle_frame, arguments[0], ContId::UNWIND),
                _ => self.push(Expr::Jump { cont, arguments }),
            };
            self.replace(expr, pop, leave);
        }

        self.finish_as_operation(bindings);
        parts
    }
}
