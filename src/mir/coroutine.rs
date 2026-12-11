//! Compiles a handle with a case which uses resume as a value by running its body in a coroutine.
//!
//! - Performing an operation suspends the body's coroutine, leaving a message for the handler.
//! - The handle drives the coroutine by resuming it and, each time it suspends, running the case
//!   the message names. A message for another handle is passed on to the coroutine this one
//!   runs in.
//! - Calling resume stores its argument where the performer expects the operation's result and
//!   drives the coroutine again. A case which resumes in tail position returns to the drive loop
//!   which ran it instead, and that loop goes on. Handling any number of operations this way
//!   takes constant stack space.
//!
//! Since resume may outlive the handle, nothing the body or resume needs lives on the stack
//! of the function containing it.
//! - The capability, the slot for the body's result and what their closures point to are built
//!   on the coroutine's own stack.
//! - The other capabilities the body uses are those of whoever is driving it. The drive loop
//!   copies them into the coroutine's state each time it resumes the body, and the evidence of the
//!   body points into that state, so code suspended in the body uses those of the next resume
//!   once it runs again. Copying them each time also keeps up with a driver whose own
//!   capabilities change, which happens when it runs in the body of another coroutine.
//! - A case is given the evidence of the drive loop running it. Calling or dropping resume
//!   replaces the capabilities in the state and may free it, so a case never reads those.
//! - The coroutine belongs to whichever drive loop is running it, which frees it once the body
//!   finishes. While a case holds resume it belongs to that instead, and dropping resume calls
//!   the function at the start of the state it points to.
//! - That state is allocated once per coroutine and freed with it. The body is suspended in one
//!   operation at a time and resume is called at most once, so no two resume values of a
//!   coroutine are ever alive together.
//! - A body which will not be resumed is unwound before its coroutine is freed.
//!
//! A case which only ever resumes in tail position and never uses resume as a value is called
//! by the performer directly, as in any other handle. Every other case is run by the drive loop
//! and given a resume closure, which it drops on each path where it does not call it.
use crate::{iterator_extensions::mapvec, lexer::token::IntegerKind, mir::types::next_definition_id};

use std::sync::Arc;

use rustc_hash::FxHashSet;

use super::{
    Callee, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, ExprId, GenericBindings, IntConstant,
    Prim, Type, TypeKind, UnaryOp, Value,
    edit::{
        Binding, bind, call, call_value, field_pointer, free, function_value, instantiate, is_null, load_field, malloc,
        new_definition, null_pointer, pointers_equal, runtime, store_field, undefined,
    },
    handlers::{Case, CaseSignature, Context, Lowering, case_function, pack_operation},
    resolve::{Lets, Resolver},
};

type Bindings = Vec<Binding>;

/// Every message holds its target coroutine, a case index, a pointer to the arguments and a
/// pointer to the result. The last message of a coroutine has no target since its body finished,
/// and the result of the body is behind the pointer to the arguments.
fn message_type() -> Type {
    Type::tuple(vec![Type::POINTER, Type::int(IntegerKind::U32), Type::POINTER, Type::POINTER])
}

/// Builds a message out of the given fields and suspends the coroutine with it
fn send(d: &mut Definition, b: &mut Bindings, coroutine: Value, fields: Vec<Value>) {
    let message = bind(d, b, message_type(), Prim::MakeTuple(fields));
    let message = bind(d, b, Type::POINTER, Prim::StackAlloc { value: message, immutable: false });
    suspend_with(d, b, coroutine, message);
}

/// Suspends the running coroutine, leaving a message for whoever resumes it
fn suspend_with(d: &mut Definition, b: &mut Bindings, coroutine: Value, message: Value) {
    runtime(d, b, "mco_coro_set_message", vec![coroutine, message], Type::UNIT);
    runtime(d, b, "mco_coro_suspend", vec![coroutine], Type::UNIT);
}

/// A case run by the drive loop
struct Driven {
    /// The case as given to the handle
    handler: Value,
    /// The type of the case as the drive loop calls it
    handler_type: Type,
    is_closure: bool,
    argument_types: Vec<Type>,
    operation_result: Type,
    /// The parameters of resume, which are the operation's result followed by its evidence
    resume_parameters: Vec<Type>,
}

/// How the capability's function for an operation is built
enum Operation {
    /// The case always resumes in tail position, so the code performing the operation calls it.
    /// Its environment, if it has one, is in the coroutine's user data.
    Direct {
        function: DefinitionId,
        generics: Option<Arc<GenericBindings>>,
        function_type: Type,
        has_environment: bool,
    },
    /// A wrapper which suspends the coroutine with a message for the case
    Driven { wrapper: DefinitionId, wrapper_type: Type },
}

/// The state of a coroutine, which every resume of its handle points to. It holds the function
/// dropping a resume, the coroutine, the result slot of the operation the body is suspended
/// in, where to tell the drive loop running the case that it resumed in tail position, a pointer
/// to its capabilities, each case the drive loop runs, then the capabilities for the given evidence.
///
/// The result slot and where to tell the drive loop are set each time an operation is passed to
/// a case.
fn resume_state_type(handler_types: &[Type], evidence: Type) -> Type {
    let handlers = handler_types.iter().cloned();
    Type::tuple(state_header().into_iter().chain(handlers).chain([Type::capabilities(evidence)]).collect())
}

fn state_header() -> [Type; 5] {
    [drop_type(), Type::POINTER, Type::POINTER, Type::POINTER, Type::POINTER]
}

/// The pointer to the capabilities of the coroutine with the given state
pub(super) fn cell(d: &mut Definition, b: &mut Bindings, state: Value) -> Value {
    load_field(d, b, state, &state_header_type(), state::CELL, Type::POINTER)
}

/// The evidence made of the capabilities held by the coroutine with the given state
fn state_evidence(d: &mut Definition, b: &mut Bindings, state: Value, evidence_type: Type) -> Value {
    let cell = cell(d, b, state);
    bind(d, b, evidence_type, Prim::EvidenceInto(cell))
}

/// Make the capabilities of the given evidence those of the coroutine whose cell this is
fn store_capabilities(d: &mut Definition, b: &mut Bindings, cell: Value, evidence: Value, evidence_type: Type) {
    let capabilities = bind(d, b, Type::capabilities(evidence_type), Prim::ReadCapabilities(evidence));
    bind(d, b, Type::UNIT, Prim::Store { pointer: cell, value: capabilities });
}

/// The fields of a coroutine's state which do not depend on its handle. A case only knows these.
fn state_header_type() -> Type {
    Type::tuple(state_header().to_vec())
}

/// The type of the code dropping a resume, given the state resume points to and a pointer to
/// the evidence of whoever drops it. The drop method the builder provides for resume reads it
/// from the start of that state.
pub(super) fn drop_type() -> Type {
    Type::function(vec![Type::POINTER, Type::POINTER], Type::UNIT)
}

mod state {
    pub(super) const DROP: u32 = 0;
    pub(super) const COROUTINE: u32 = 1;
    pub(super) const RESULT_SLOT: u32 = 2;
    pub(super) const RESUMED: u32 = 3;
    pub(super) const CELL: u32 = 4;
    pub(super) const HANDLERS: u32 = 5;
}

/// The handle expression to lower
pub(super) struct Handle {
    pub(super) expr: ExprId,
    /// Where unwinding continues, since nothing exits a handle lowered this way through its frame
    pub(super) further: ContId,
    pub(super) body: ExprId,
    pub(super) exit: ContId,
    pub(super) capability_type: Type,
}

/// Replaces the handle expression with code running its body in a coroutine
pub(super) fn lower_handle(
    context: &mut Context, definition: &mut Definition, handle: Handle, cases: &[Case], body_type: &Type,
) {
    let Handle { expr: handle, further, body, exit, capability_type } = handle;
    let generic_count = definition.generic_count;
    let result_type = definition.parameter_type(exit);
    let Expr::Call { callee, ref arguments, .. } = definition.exprs[body] else {
        unreachable!("the body of a `handle` is a call")
    };
    let (body_value, body_is_closure) = callee.function().unwrap();
    // The body starts with the capabilities of the handle
    let handle_evidence = *arguments.last().unwrap();
    let evidence_type = *case_function(body_type).parameters.last().unwrap();

    let driven: Vec<Driven> = cases
        .iter()
        .filter(|case| case.info.lowering() == Lowering::Reify)
        .map(|case| {
            let signature = CaseSignature::new(&case.case_type, case.info.resume_use);
            Driven {
                handler: case.handler,
                handler_type: case.case_type,
                is_closure: signature.function.environment().is_some(),
                argument_types: signature.arguments().to_vec(),
                operation_result: signature.operation_result(),
                resume_parameters: signature.resume.parameters.clone(),
            }
        })
        .collect();

    // The definitions shared by this handle
    let wrappers = mapvec(driven.iter().enumerate(), |(index, case)| {
        let wrapper = operation_wrapper(index as u32, case, generic_count);
        let value = (wrapper.id, wrapper.typ);
        context.new_definitions.push(wrapper);
        value
    });
    let handler_types = mapvec(&driven, |case| case.handler_type);
    let state_type = resume_state_type(&handler_types, evidence_type);
    let drive_type = Type::function(vec![Type::POINTER, evidence_type], result_type);
    let drive_id = next_definition_id();
    let resumes = mapvec(&driven, |case| {
        let resume = resume_function(case, drive_id, &drive_type, &result_type, generic_count);
        let value = (resume.id, resume.typ);
        context.new_definitions.push(resume);
        value
    });
    let drop = resume_drop_function(drive_id, &drive_type, &result_type, evidence_type, generic_count);
    let drop_value = (drop.id, drop.typ);
    context.new_definitions.push(drop);
    let drive = drive_function(drive_id, &driven, &resumes, &result_type, evidence_type, generic_count);
    context.new_definitions.push(drive);

    let mut bindings = Vec::new();
    let b = &mut bindings;

    // The state lives as long as the coroutine, which resume may keep alive past this function
    let size = bind(definition, b, Type::USZ, Prim::SizeOf(state_type));
    let state = malloc(definition, b, size);
    let drop = function_value(definition, b, drop_value.0, drop_value.1);
    store_field(definition, b, state, &state_type, state::DROP, drop);
    for (index, case) in driven.iter().enumerate() {
        store_field(definition, b, state, &state_type, state::HANDLERS + index as u32, case.handler);
    }
    let cell = field_pointer(definition, b, state, &state_type, state::HANDLERS + driven.len() as u32);
    store_field(definition, b, state, &state_type, state::CELL, cell);

    // The body wrapper may be generic, and so need type information C cannot pass when starting
    // the coroutine. So every coroutine starts in one shared entry function, which calls the
    // wrapper it finds at the start of the user data.
    let wrapper_type = Type::function(vec![Type::POINTER], Type::UNIT);
    let mut user_data_types = vec![wrapper_type, *body_type, Type::POINTER];
    let mut user_data = vec![body_value, state];

    let mut next_wrapper = wrappers.iter();
    let operations = mapvec(cases, |case| {
        if case.info.lowering() == Lowering::Reify {
            let (wrapper, wrapper_type) = *next_wrapper.next().unwrap();
            return Operation::Driven { wrapper, wrapper_type };
        }
        case.retype_as_operation(definition);
        if let Some(environment) = case.environment {
            user_data.push(environment);
            user_data_types.push(definition.local_type(&environment).expect("an environment is local"));
        }
        Operation::Direct {
            function: case.id,
            generics: case.generics.clone(),
            function_type: case.operation_type,
            has_environment: case.environment.is_some(),
        }
    });

    let user_data_type = Type::tuple(user_data_types);
    let body = Body { typ: body_type, is_closure: body_is_closure, result_type: &result_type, evidence_type };
    let body_wrapper = body_wrapper(&user_data_type, &operations, &capability_type, body, generic_count);
    let wrapper = function_value(definition, b, body_wrapper.id, wrapper_type);
    context.new_definitions.push(body_wrapper);

    user_data.insert(0, wrapper);
    let entry = Value::Definition(context.coroutine_entry());
    // Only read as the coroutine starts, which is before the drive loop first returns
    let user_data = bind(definition, b, user_data_type, Prim::MakeTuple(user_data));
    let user_data = bind(definition, b, Type::POINTER, Prim::StackAlloc { value: user_data, immutable: false });
    let entry = bind(definition, b, Type::POINTER, Prim::Unary(UnaryOp::Transmute, entry));
    let coroutine = runtime(definition, b, "mco_coro_init", vec![entry, user_data], Type::POINTER);
    store_field(definition, b, state, &state_type, state::COROUTINE, coroutine);
    let drive = function_value(definition, b, drive_id, drive_type);

    // The coroutine is the drive loop's from here on. The body or a case may unwind past this
    // handle, which continues unwinding as for any other call.
    let arguments = vec![state, handle_evidence];
    let result = call_value(definition, b, result_type, Callee::Function(drive), arguments, Some(further));
    let done = definition.push(Expr::Jump { cont: exit, arguments: vec![result] });
    definition.replace(handle, bindings, done);
}

/// `fn arguments.. [Pointer] -> result`, the function a capability holds for an operation whose
/// case is run by the drive loop. Its environment points to the coroutine of its handle. It
/// leaves a message for that coroutine's drive loop and suspends the coroutine it is running in.
/// Whichever case handles the message stores the result where the message says before resuming.
fn operation_wrapper(index: u32, case: &Driven, generic_count: u32) -> Definition {
    let name = format!("handle_operation_{index}");
    let (mut definition, mut parameters) =
        new_definition(&name, generic_count, case.argument_types.clone(), Type::POINTER, case.operation_result);
    let d = &mut definition;
    let environment = parameters.pop().unwrap();

    let mut b = Vec::new();
    let target = bind(d, &mut b, Type::tuple(vec![Type::POINTER]), Prim::Unary(UnaryOp::Deref, environment));
    let target = bind(d, &mut b, Type::POINTER, Prim::IndexTuple { tuple: target, index: 0 });
    let current = runtime(d, &mut b, "mco_coro_running", Vec::new(), Type::POINTER);

    let arguments = if parameters.is_empty() {
        null_pointer(d, &mut b)
    } else {
        let arguments = bind(d, &mut b, Type::tuple(case.argument_types.clone()), Prim::MakeTuple(parameters));
        bind(d, &mut b, Type::POINTER, Prim::StackAlloc { value: arguments, immutable: false })
    };
    let result = bind(d, &mut b, Type::POINTER, Prim::StackAllocUninit(case.operation_result));

    send(d, &mut b, current, vec![target, Value::Integer(IntConstant::U32(index)), arguments, result]);

    let result = bind(d, &mut b, case.operation_result, Prim::Unary(UnaryOp::Deref, result));
    d.body = d.returning(b, result);
    definition
}

/// The body of a handle, as its coroutine calls it
#[derive(Clone, Copy)]
struct Body<'a> {
    typ: &'a Type,
    is_closure: bool,
    result_type: &'a Type,
    /// The type of the evidence the body takes last
    evidence_type: Type,
}

/// `fn (coroutine: Pointer) -> Unit`, where the coroutine starts. Builds the capability from the
/// coroutine's user data, calls the body with it and evidence pointing into the coroutine's
/// state, then suspends with the result as the coroutine's last message.
///
/// Everything it allocates is on the coroutine's stack, which lives as long as the body may run.
/// The user data is only valid as the coroutine starts, so it is copied out first. It suspends
/// rather than returns in the end since the result is read from its stack, which the code the
/// coroutine returns into would overwrite.
fn body_wrapper(
    user_data_type: &Type, operations: &[Operation], capability_type: &Type, body: Body, generic_count: u32,
) -> Definition {
    let (mut definition, parameters) =
        new_definition("handle_body_wrapper", generic_count, vec![Type::POINTER], Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut definition;
    let coroutine = parameters[0];

    let mut b = Vec::new();
    let user_data = runtime(d, &mut b, "mco_coro_get_user_data", vec![coroutine], Type::POINTER);
    let user_data = bind(d, &mut b, *user_data_type, Prim::Unary(UnaryOp::Deref, user_data));
    let TypeKind::Tuple(fields) = user_data_type.kind() else { unreachable!() };
    // The first field is this wrapper itself, which the coroutine's entry function calls
    let mut next_field = 1;
    let mut field = |d: &mut Definition, b: &mut Bindings| {
        let index = next_field;
        next_field += 1;
        bind(d, b, fields[index as usize], Prim::IndexTuple { tuple: user_data, index })
    };
    let body_value = field(d, &mut b);
    let state = field(d, &mut b);

    // The operations run by the drive loop find the coroutine through their environment
    let coroutine_slot = bind(d, &mut b, Type::tuple(vec![Type::POINTER]), Prim::MakeTuple(vec![coroutine]));
    let coroutine_slot = bind(d, &mut b, Type::POINTER, Prim::StackAlloc { value: coroutine_slot, immutable: false });
    let operations = mapvec(operations, |operation| match operation {
        Operation::Direct { function, generics, function_type, has_environment } => {
            // Such a case neither exits nor pushes frames, so it only finds its environment and
            // the state holding its capabilities here. The wrapper shares the generics of the
            // handle's definition, which the case's are given in terms of.
            let function = instantiate(d, &mut b, *function, generics.clone(), *function_type);
            let environment = if *has_environment { field(d, &mut b) } else { Value::Unit };
            let none = null_pointer(d, &mut b);
            pack_operation(d, &mut b, function, environment, state, none, *function_type)
        },
        Operation::Driven { wrapper, wrapper_type } => {
            let function = function_value(d, &mut b, *wrapper, *wrapper_type);
            bind(d, &mut b, *wrapper_type, Prim::PackClosure { function, environment: coroutine_slot })
        },
    });
    let capability = bind(d, &mut b, *capability_type, Prim::MakeTuple(operations));
    let result_slot = bind(d, &mut b, Type::POINTER, Prim::StackAllocUninit(*body.result_type));

    // The body takes its capability, the unit argument of the lambda it was written as, then its
    // evidence
    let evidence = state_evidence(d, &mut b, state, body.evidence_type);
    let units = std::iter::repeat_n(Value::Unit, case_function(body.typ).parameters.len() - 2);
    let arguments = std::iter::once(capability).chain(units).chain([evidence]).collect();
    let callee = Callee::new(body_value, body.is_closure);
    let result = call_value(d, &mut b, *body.result_type, callee, arguments, None);
    bind(d, &mut b, Type::UNIT, Prim::Store { pointer: result_slot, value: result });
    let no_target = null_pointer(d, &mut b);
    send(d, &mut b, coroutine, vec![no_target, Value::Integer(IntConstant::U32(0)), result_slot, no_target]);

    d.body = d.returning(b, Value::Unit);
    definition
}

/// The non-generic `fn (coroutine: Pointer) -> Unit` which calls the body wrapper at the start
/// of the coroutine's user data
pub(super) fn coroutine_entry() -> Definition {
    let (mut definition, parameters) =
        new_definition("coroutine_entry", 0, vec![Type::POINTER], Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut definition;
    let coroutine = parameters[0];

    let mut b = Vec::new();
    let wrapper_type = Type::function(vec![Type::POINTER], Type::UNIT);
    let user_data = runtime(d, &mut b, "mco_coro_get_user_data", vec![coroutine], Type::POINTER);
    let wrapper = bind(d, &mut b, wrapper_type, Prim::Unary(UnaryOp::Deref, user_data));
    call(d, &mut b, Type::UNIT, wrapper, vec![coroutine]);
    d.body = d.returning(b, Value::Unit);
    definition
}

/// Ends the suspended coroutine, whose body will not be resumed with a result, then runs the
/// given expression.
///
/// The body is unwound first so that it drops what it owns. The drive loop runs it again with
/// the abort marker set, and the operation it is suspended in returns into code which unwinds.
/// The coroutine itself is the target, which identifies no handle, so the unwinding only stops
/// at the end of the body, where the drive loop frees the coroutine. Going through the drive
/// loop means an operation performed while dropping is handled like any other.
///
/// If that unwinds to some handle in turn, a case run on the way exited one. The unwound
/// expression is then run with its target instead.
///
/// The marker is set here rather than by a capability the drive loop is given, so it is also read
/// back here once the drive loop returns.
fn abandon(
    d: &mut Definition, drive: Value, result_type: &Type, coroutine: Value, drive_arguments: Vec<Value>, then: ExprId,
    unwound: impl FnOnce(&mut Definition, Value) -> ExprId,
) -> ExprId {
    let mut b = Vec::new();
    let marker = bind(d, &mut b, Type::POINTER, Prim::UnwindMarker);
    bind(d, &mut b, Type::UNIT, Prim::Store { pointer: marker, value: coroutine });
    call_value(d, &mut b, *result_type, Callee::Function(drive), drive_arguments, None);

    let target = bind(d, &mut b, Type::POINTER, Prim::Unary(UnaryOp::Deref, marker));
    let none = null_pointer(d, &mut b);
    bind(d, &mut b, Type::UNIT, Prim::Store { pointer: marker, value: none });
    let finished = pointers_equal(d, &mut b, target, coroutine);
    let further = unwound(d, target);
    let branch = d.push(Expr::If { condition: finished, then, else_: further });
    d.prepend(b, branch)
}

/// `fn (state: Pointer) (evidence: Pointer) -> Unit`, the code dropping the resume of one handle.
/// It runs when resume is dropped instead of called and ends the coroutine, which frees the state
/// with it. The body drops what it holds with the capabilities of whoever drops resume.
fn resume_drop_function(
    drive: DefinitionId, drive_type: &Type, result_type: &Type, evidence_type: Type, generic_count: u32,
) -> Definition {
    let parameters = vec![Type::POINTER, Type::POINTER];
    let (mut definition, parameters) =
        new_definition("handle_resume_drop", generic_count, parameters, Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut definition;
    let state = parameters[0];

    let mut b = Vec::new();
    let evidence = bind(d, &mut b, evidence_type, Prim::Unary(UnaryOp::Deref, parameters[1]));
    // Read before the drive loop frees the state
    let coroutine = load_field(d, &mut b, state, &state_header_type(), state::COROUTINE, Type::POINTER);
    let drive = function_value(d, &mut b, drive, *drive_type);

    // Whoever drops resume goes on afterward even if a case run on the way exits some handle
    let done = |d: &mut Definition| d.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![Value::Unit] });
    let then = done(d);
    let ended = abandon(d, drive, result_type, coroutine, vec![state, evidence], then, |d, _| done(d));
    d.body = d.prepend(b, ended);
    definition
}

/// `resume: fn operation_result evidence [Pointer] -> result`. Its environment points to the
/// state of its coroutine. It stores its argument into the performer's result slot, then drives
/// the coroutine again with the evidence of its caller.
fn resume_function(
    case: &Driven, drive: DefinitionId, drive_type: &Type, result_type: &Type, generic_count: u32,
) -> Definition {
    let parameters = case.resume_parameters.clone();
    let (mut definition, parameters) =
        new_definition("handle_resume", generic_count, parameters, Type::POINTER, *result_type);
    let d = &mut definition;
    let (value, state) = (parameters[0], parameters[parameters.len() - 1]);

    let mut b = Vec::new();
    let result_slot = load_field(d, &mut b, state, &state_header_type(), state::RESULT_SLOT, Type::POINTER);
    bind(d, &mut b, Type::UNIT, Prim::Store { pointer: result_slot, value });

    let drive = function_value(d, &mut b, drive, *drive_type);
    let result = call(d, &mut b, *result_type, drive, vec![state, parameters[1]]);
    d.body = d.returning(b, result);
    definition
}

/// `fn (state: Pointer) evidence -> result`, which resumes the body's coroutine until it finishes
/// or a case exits, running the case named by each message it suspends with. The evidence is that
/// of whoever is driving the body, which the body goes on with and each case is run with.
///
/// It owns the coroutine, which it ends along with its state before returning unless it hands
/// both to a resume. A case which returns having resumed in tail position hands them back,
/// and the loop goes on.
fn drive_function(
    id: DefinitionId, cases: &[Driven], resumes: &[(DefinitionId, Type)], result_type: &Type, evidence_type: Type,
    generic_count: u32,
) -> Definition {
    let parameters = vec![Type::POINTER, evidence_type];
    let (mut definition, parameters) =
        new_definition("handle_drive", generic_count, parameters, Type::NO_CLOSURE_ENV, *result_type);
    definition.id = id;
    let d = &mut definition;
    let (state, evidence) = (parameters[0], parameters[1]);
    let header = d.new_cont(ContKind::Loop, Vec::new());

    // The state may be freed by the time a case returns, so nothing is read from it after that
    let handler_types = mapvec(cases, |case| case.handler_type);
    let state_type = resume_state_type(&handler_types, evidence_type);
    let mut entry = Vec::new();
    let coroutine = load_field(d, &mut entry, state, &state_type, state::COROUTINE, Type::POINTER);
    let cell = cell(d, &mut entry, state);
    let handlers = mapvec(handler_types.iter().enumerate(), |(i, handler_type)| {
        load_field(d, &mut entry, state, &state_type, state::HANDLERS + i as u32, *handler_type)
    });
    let resumed = Prim::StackAlloc { value: Value::Bool(false), immutable: false };
    let resumed = bind(d, &mut entry, Type::POINTER, resumed);

    // The body goes on with the capabilities its driver has by now, then suspends with a message
    let mut resume = Vec::new();
    store_capabilities(d, &mut resume, cell, evidence, evidence_type);
    runtime(d, &mut resume, "mco_coro_resume", vec![coroutine], Type::UNIT);
    let message = runtime(d, &mut resume, "mco_coro_get_message", vec![coroutine], Type::POINTER);
    let fields = bind(d, &mut resume, message_type(), Prim::Unary(UnaryOp::Deref, message));
    let mut field = |d: &mut Definition, index: u32, typ: Type| {
        bind(d, &mut resume, typ, Prim::IndexTuple { tuple: fields, index })
    };
    let target = field(d, 0, Type::POINTER);
    let case_index = field(d, 1, Type::int(IntegerKind::U32));
    let arguments = field(d, 2, Type::POINTER);
    let result_slot = field(d, 3, Type::POINTER);
    let finished = is_null(d, &mut resume, target);

    // The body finished, so copy its result off the coroutine's stack before freeing that
    let mut complete = Vec::new();
    let result = bind(d, &mut complete, *result_type, Prim::Unary(UnaryOp::Deref, arguments));
    runtime(d, &mut complete, "mco_coro_free", vec![coroutine], Type::UNIT);
    free(d, &mut complete, state);
    let complete = d.returning(complete, result);

    // The body performed an operation
    let mut dispatch = Vec::new();
    let is_ours = pointers_equal(d, &mut dispatch, target, coroutine);

    let switch_cases = mapvec(cases.iter().enumerate(), |(i, case)| {
        let mut b = Vec::new();
        // Copy the arguments out of the message now, since resuming the performer invalidates it
        let mut handler_arguments = Vec::new();
        if !case.argument_types.is_empty() {
            let tuple = Type::tuple(case.argument_types.clone());
            let tuple = bind(d, &mut b, tuple, Prim::Unary(UnaryOp::Deref, arguments));
            for (index, typ) in case.argument_types.iter().enumerate() {
                let argument = Prim::IndexTuple { tuple, index: index as u32 };
                handler_arguments.push(bind(d, &mut b, *typ, argument));
            }
        }
        let callee = Callee::new(handlers[i], case.is_closure);

        // Here resume is a closure which stores the operation's result and drives the coroutine
        // again. The coroutine is its to end from here on.
        let (resume, resume_type) = &resumes[i];
        store_field(d, &mut b, state, &state_type, state::RESULT_SLOT, result_slot);
        bind(d, &mut b, Type::UNIT, Prim::Store { pointer: resumed, value: Value::Bool(false) });
        store_field(d, &mut b, state, &state_type, state::RESUMED, resumed);
        let function = function_value(d, &mut b, *resume, *resume_type);
        let resume = bind(d, &mut b, *resume_type, Prim::PackClosure { function, environment: state });
        handler_arguments.extend([resume, evidence]);
        let result = call_value(d, &mut b, *result_type, callee, handler_arguments, None);

        // A case which resumed in tail position left the rest to this loop
        let was_resumed = bind(d, &mut b, Type::BOOL, Prim::Unary(UnaryOp::Deref, resumed));
        let again = d.push(Expr::Jump { cont: header, arguments: Vec::new() });
        let exited = d.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![result] });
        let branch = d.push(Expr::If { condition: was_resumed, then: again, else_: exited });
        (i as u64, d.prepend(b, branch))
    });
    let default = d.push(Expr::Unreachable);
    let ours = d.push(Expr::Switch { value: case_index, cases: switch_cases, default });

    // A message for another handle is passed to the coroutine we're running in. The body is
    // resumed once we are resumed ourselves.
    let mut forward = Vec::new();
    let parent = runtime(d, &mut forward, "mco_coro_running", Vec::new(), Type::POINTER);
    suspend_with(d, &mut forward, parent, message);
    let again = d.push(Expr::Jump { cont: header, arguments: Vec::new() });
    let forward = d.prepend(forward, again);

    let dispatch_branch = d.push(Expr::If { condition: is_ours, then: ours, else_: forward });
    let dispatch = d.prepend(dispatch, dispatch_branch);

    let branch = d.push(Expr::If { condition: finished, then: complete, else_: dispatch });
    d.conts[header].body = Some(d.prepend(resume, branch));

    let start = d.push(Expr::Jump { cont: header, arguments: Vec::new() });
    let start = d.push(Expr::LetCont { conts: vec![header], rest: start });
    d.body = d.prepend(entry, start);
    definition
}

impl Definition {
    /// Turns this handler case into a function taking resume as its last parameter, which the
    /// drive loop of its handle calls.
    ///
    /// Where the case resumes in tail position it does not call resume, which would run
    /// another drive loop on top of the one which called the case, one for every operation
    /// handled this way. It stores the value where the performer expects it, tells its drive loop
    /// that it resumed, and returns to it. The result of the case is then whatever that loop
    /// goes on to return.
    pub(super) fn reify_resume(&mut self) {
        let CaseSignature { function, resume_index, .. } = self.case_signature();
        let resume_type = function.parameters[resume_index];
        let resume_var = self.new_var(resume_type);
        self.parameters.insert(resume_index, resume_var);
        let resume = Value::Var(resume_var);

        // The case's evidence holds the capabilities resume goes on with
        let evidence = Value::Var(self.parameters[resume_index + 1]);
        let call_resume = |definition: &mut Definition, expr, result, mut arguments: Vec<Value>, unwind, rest| {
            arguments.push(evidence);
            let call = Binding::Call(result, Callee::Closure(resume), arguments, unwind);
            definition.replace(expr, vec![call], rest);
        };

        let return_type = function.return_type;
        let resume_in_tail = |definition: &mut Definition, value: Value| {
            let mut b = Vec::new();
            let header = state_header_type();
            let state = bind(definition, &mut b, Type::POINTER, Prim::ClosureEnvironment(resume));
            let result_slot = load_field(definition, &mut b, state, &header, state::RESULT_SLOT, Type::POINTER);
            bind(definition, &mut b, Type::UNIT, Prim::Store { pointer: result_slot, value });
            let resumed = load_field(definition, &mut b, state, &header, state::RESUMED, Type::POINTER);
            bind(definition, &mut b, Type::UNIT, Prim::Store { pointer: resumed, value: Value::Bool(true) });
            let ignored = undefined(definition, &mut b, return_type);
            definition.returning(b, ignored)
        };

        let reachable = self.reachable_exprs();
        let tail_calls = self.tail_resume_calls(&reachable);
        // Each variable resume is reified into is only another name for it
        let mut reified = Vec::new();
        let mut reified_vars = FxHashSet::default();
        for expr in reachable {
            match &mut self.exprs[expr] {
                Expr::Jump { cont: ContId::RETURN, arguments } => {
                    let argument = arguments[0];
                    let resumed = resume_in_tail(self, argument);
                    self.splice(expr, resumed);
                },
                Expr::Call { arguments, .. } if tail_calls.contains(&expr) => {
                    let argument = arguments[0];
                    let resumed = resume_in_tail(self, argument);
                    self.splice(expr, resumed);
                },
                Expr::Jump { cont: cont @ ContId::EXIT, .. } => *cont = ContId::RETURN,
                Expr::Call { result, callee: Callee::Resume, arguments, unwind, rest, .. } => {
                    let (result, arguments, unwind, rest) = (*result, std::mem::take(arguments), *unwind, *rest);
                    call_resume(self, expr, result, arguments, unwind, rest);
                },
                Expr::Let { var, value: Prim::ReifyResume, .. } if self.vars[*var].typ == resume_type => {
                    if self.vars[resume_var].name.is_none() {
                        self.vars[resume_var].name = self.vars[*var].name.clone();
                    }
                    reified_vars.insert(*var);
                    reified.push(expr);
                },
                Expr::Let { value: value @ Prim::ReifyResume, .. } => *value = Prim::Unary(UnaryOp::Transmute, resume),
                _ => (),
            }
        }
        if !reified.is_empty() {
            let reachable = self.reachable_exprs();
            self.inline_lets(&reachable, &reified, |var| reified_vars.contains(&var).then_some(resume));
        }
        self.kind = DefinitionKind::Function;
    }

    /// Each call of resume among the given expressions whose result is all this case exits with,
    /// and which has nothing to drop if it unwinds. These resume in tail position, which
    /// inlining what the case passed resume to has left for us to see.
    fn tail_resume_calls(&self, exprs: &[ExprId]) -> FxHashSet<ExprId> {
        let lets = Lets::new(self);
        let resolver = Resolver { definition: self, lets: &lets };
        let is_resume = |callee: &Callee| match callee {
            Callee::Resume => true,
            Callee::Closure(closure) => {
                matches!(resolver.prim(resolver.resolve(*closure)), Some((_, Prim::ReifyResume)))
            },
            Callee::Function(_) => false,
        };
        let is_tail_resume = |expr: &&ExprId| match &self.exprs[**expr] {
            Expr::Call { result, callee, unwind, rest, .. } => {
                is_resume(callee)
                    && unwind.is_none_or(|unwind| self.only_unwinds(unwind))
                    && self.passes_to(*rest, *result, ContId::EXIT)
            },
            _ => false,
        };
        exprs.iter().filter(is_tail_resume).copied().collect()
    }
}
