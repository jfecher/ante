//! This module lowers a handle with a case which uses resume as a value. The body of such a
//! handle is made suspendable so that the case can run while the operation it handles waits.
//!
//! - The body runs on the normal stack. Performing an operation leaves a message for the handler
//!   and suspends the body, which saves each of its functions to a frame on the heap. See
//!   [super::suspend] for how.
//! - The handle drives the body by running its saved frames, then running the case named by each
//!   message the body suspends with. A message for another handle is forwarded by suspending the
//!   body this handle is in.
//! - Calling resume stores the operation's result and drives the body again. A case which resumes
//!   in tail position returns to the drive loop which called it instead, so handling any number
//!   of operations this way takes constant stack space.
//!
//! Since resume may outlive the handle, nothing the body or resume needs is kept on the stack.
//! - The state of the handle is allocated once and holds the body's saved frames, its cases and
//!   its result.
//! - The state belongs to the drive loop running the body, which frees it once the body
//!   finishes. While a case holds resume the state belongs to resume instead, and dropping resume
//!   calls the drop function at the start of the state.
//! - The body is suspended in one operation at a time and resume is called at most once, so only
//!   one resume value of a handle is ever alive.
//! - A body which won't be resumed is unwound before its state is freed.
//!
//! A case which only resumes in tail position and never uses resume as a value is called
//! directly by the operation, as in any other handle. Every other case is run by the drive loop
//! and given a resume closure, which it drops on each path where it doesn't call it.
//!
//! The entry point to this module is [lower_handle].

use crate::{iterator_extensions::mapvec, lexer::token::IntegerKind, mir::types::next_definition_id};

use std::sync::Arc;

use rustc_hash::FxHashSet;

use super::{
    Callee, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, ExprId, GenericBindings, IntConstant,
    Prim, Type, TypeKind, UnaryOp, Value,
    edit::{
        Binding, bind, call, call_value, field_pointer, function_value, instantiate, is_null, load_field,
        new_definition, null_pointer, pointers_equal, store_field, undefined,
    },
    handlers::{
        Case, Context, Lowering, case_function, operation_record, record_type, resume_signature, split_case_type,
    },
    resolve::{Lets, Resolver},
    suspend::{self, frame, thread},
};

/// A message holds its handle's state, a case index, and pointers to its arguments and result
fn message_type() -> Type {
    Type::tuple(vec![Type::POINTER, Type::int(IntegerKind::U32), Type::POINTER, Type::POINTER])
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
    /// The case always resumes in tail position, so the operation calls it directly
    Direct { function: DefinitionId, generics: Option<Arc<GenericBindings>>, function_type: Type, record: u32 },
    /// A wrapper which suspends the body with a message for the case
    Driven { wrapper: DefinitionId, wrapper_type: Type },
}

/// A handle's state: its drop function, saved frames, result slot, driven cases and body result
fn resume_state_type(handler_types: &[Type], result_type: &Type) -> Type {
    let fields = state_header().into_iter().chain(handler_types.iter().cloned());
    Type::tuple(fields.chain(std::iter::once(*result_type)).collect())
}

/// The index and type of the body's result in a handle's state
fn state_result(state_type: &Type) -> (u32, Type) {
    let TypeKind::Tuple(fields) = state_type.kind() else { unreachable!("the state of a handle is a tuple") };
    (fields.len() as u32 - 1, *fields.last().unwrap())
}

fn state_header() -> [Type; 3] {
    [drop_type(), Type::POINTER, Type::POINTER]
}

/// The fields every handle's state starts with
fn state_header_type() -> Type {
    Type::tuple(state_header().to_vec())
}

/// The type of the code dropping a resume, given the state resume points to. The drop
/// method the builder provides for resume reads it from the start of that state.
pub(super) fn drop_type() -> Type {
    Type::function(vec![Type::POINTER], Type::UNIT)
}

mod state {
    pub(super) const DROP: u32 = 0;
    pub(super) const FRAMES: u32 = 1;
    pub(super) const RESULT_SLOT: u32 = 2;
    pub(super) const HANDLERS: u32 = 3;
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

/// Replaces the handle expression with code driving its body
pub(super) fn lower_handle(
    context: &mut Context, definition: &mut Definition, handle: Handle, cases: &[Case], body_type: &Type,
) {
    let Handle { expr: handle, further, body, exit, capability_type } = handle;
    let generic_count = definition.generic_count;
    let result_type = definition.parameter_type(exit);
    let Expr::Call { callee, .. } = definition.exprs[body] else { unreachable!("the body of a `handle` is a call") };
    let (body_value, body_is_closure) = callee.function().unwrap();

    let driven: Vec<Driven> = cases
        .iter()
        .filter(|case| case.info.lowering() == Lowering::Reify)
        .map(|case| {
            let (function, argument_types, operation_result) = split_case_type(&case.case_type);
            let resume = resume_signature(&case.case_type);
            Driven {
                handler: case.handler,
                handler_type: case.case_type,
                is_closure: function.environment().is_some(),
                argument_types,
                operation_result,
                resume_parameters: resume.parameters.clone(),
            }
        })
        .collect();

    // The definitions shared by this handle
    let wrappers = mapvec(driven.iter().enumerate(), |(index, case)| {
        let (wrapper, resume) = operation_wrapper(index as u32, case, generic_count);
        let value = (wrapper.id, wrapper.typ);
        context.new_definitions.extend([wrapper, resume]);
        value
    });
    let handler_types = mapvec(&driven, |case| case.handler_type);
    let state_type = resume_state_type(&handler_types, &result_type);
    let drive_type = Type::function(vec![Type::POINTER], result_type);
    let drive_id = next_definition_id();
    let resumes = mapvec(&driven, |case| {
        let resume = resume_function(case, drive_id, &drive_type, &result_type, generic_count);
        let value = (resume.id, resume.typ);
        context.new_definitions.push(resume);
        value
    });
    let drop = resume_drop_function(drive_id, &drive_type, &result_type, generic_count);
    let drop_value = (drop.id, drop.typ);
    context.new_definitions.push(drop);
    let (run, suspend) = context.coroutine_functions();
    let drive = drive_function(drive_id, &driven, &resumes, &state_type, run, suspend, generic_count);
    context.new_definitions.push(drive);

    let mut bindings = Vec::new();
    let b = &mut bindings;

    // The body may outlive this function, so its first frame holds what it needs
    let mut start_fields = vec![Type::POINTER, *body_type];
    let mut records = Vec::new();
    let mut next_wrapper = wrappers.iter();
    let operations = mapvec(cases, |case| {
        if case.info.lowering() == Lowering::Reify {
            let (wrapper, wrapper_type) = *next_wrapper.next().unwrap();
            return Operation::Driven { wrapper, wrapper_type };
        }
        case.retype_as_operation(definition);
        let environment = case.environment.unwrap_or(Value::Unit);
        let environment_type = definition.local_type(&environment).expect("an environment is local");
        let record = frame::FIELDS + start_fields.len() as u32;
        start_fields.push(record_type(environment_type));
        records.push((record, environment));
        Operation::Direct {
            function: case.id,
            generics: case.generics.clone(),
            function_type: case.operation_type,
            record,
        }
    });
    let start_type = suspend::frame_type(start_fields);

    let body = Body { typ: body_type, is_closure: body_is_closure, result_type: &result_type };
    let body_start = body_start(&start_type, &state_type, &operations, &capability_type, body, generic_count);
    let start_function = function_value(definition, b, body_start.id, suspend::resume_type());
    context.new_definitions.push(body_start);

    // The state may outlive this function, so it goes on the heap
    let state = suspend::allocate(definition, b, state_type);
    let drop = function_value(definition, b, drop_value.0, drop_value.1);
    store_field(definition, b, state, &state_type, state::DROP, drop);
    for (index, case) in driven.iter().enumerate() {
        store_field(definition, b, state, &state_type, state::HANDLERS + index as u32, case.handler);
    }

    let start = suspend::new_frame(definition, b, start_type, start_function);
    let none = null_pointer(definition, b);
    store_field(definition, b, start, &start_type, frame::NEXT, none);
    store_field(definition, b, start, &start_type, frame::OUT, none);
    store_field(definition, b, start, &start_type, start::STATE, state);
    store_field(definition, b, start, &start_type, start::BODY, body_value);
    for (record, environment) in records {
        let fields = operation_record(definition, b, environment, none, none);
        store_field(definition, b, start, &start_type, record, fields);
    }
    store_field(definition, b, state, &state_type, state::FRAMES, start);
    let drive = function_value(definition, b, drive_id, drive_type);

    // The drive loop owns the state from here on
    let result = call_value(definition, b, result_type, Callee::Function(drive), vec![state], Some(further));
    let done = definition.push(Expr::Jump { cont: exit, arguments: vec![result] });
    definition.replace(handle, bindings, done);
}

/// The fields of a body's first frame after its header
mod start {
    use super::frame;
    pub(super) const STATE: u32 = frame::FIELDS;
    pub(super) const BODY: u32 = frame::FIELDS + 1;
}

/// The fields of an operation's frame after its header
mod operation {
    use super::frame;
    pub(super) const MESSAGE: u32 = frame::FIELDS;
    pub(super) const ARGUMENTS: u32 = frame::FIELDS + 1;
    pub(super) const RESULT: u32 = frame::FIELDS + 2;
}

/// `fn arguments.. [Pointer] -> result`, which suspends to a driven case, and its continuation
fn operation_wrapper(index: u32, case: &Driven, generic_count: u32) -> (Definition, Definition) {
    let arguments_type = Type::tuple(case.argument_types.clone());
    let frame_type = suspend::frame_type([message_type(), arguments_type, case.operation_result]);

    // Continues the operation once its case has resumed, or unwinds if it never will
    let name = format!("handle_operation_{index}_resume");
    let (mut resume, parameters) =
        new_definition(&name, generic_count, vec![Type::POINTER, Type::POINTER], Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut resume;
    let (saved, out) = (parameters[0], parameters[1]);
    let mut b = Vec::new();
    let marker = bind(d, &mut b, Type::POINTER, Prim::UnwindMarker);
    let target = bind(d, &mut b, Type::POINTER, Prim::Unary(UnaryOp::Deref, marker));
    let resumed = is_null(d, &mut b, target);
    let mut finish = Vec::new();
    let result = load_field(d, &mut finish, saved, &frame_type, operation::RESULT, case.operation_result);
    suspend::release(d, &mut finish, saved, frame_type);
    if case.operation_result != Type::UNIT {
        bind(d, &mut finish, Type::UNIT, Prim::Store { pointer: out, value: result });
    }
    let finish = d.returning(finish, Value::Unit);
    let mut unwind = Vec::new();
    suspend::release(d, &mut unwind, saved, frame_type);
    let unwind = d.returning(unwind, Value::Unit);
    let branch = d.push(Expr::If { condition: resumed, then: finish, else_: unwind });
    d.body = d.prepend(b, branch);
    let resume_id = resume.id;

    let name = format!("handle_operation_{index}");
    let (mut definition, mut parameters) =
        new_definition(&name, generic_count, case.argument_types.clone(), Type::POINTER, case.operation_result);
    let d = &mut definition;
    let state = parameters.pop().unwrap();

    let mut b = Vec::new();
    let function = function_value(d, &mut b, resume_id, suspend::resume_type());
    let saved = suspend::new_frame(d, &mut b, frame_type, function);
    let arguments = field_pointer(d, &mut b, saved, &frame_type, operation::ARGUMENTS);
    if !parameters.is_empty() {
        let tuple = bind(d, &mut b, arguments_type, Prim::MakeTuple(parameters));
        bind(d, &mut b, Type::UNIT, Prim::Store { pointer: arguments, value: tuple });
    }
    let result = field_pointer(d, &mut b, saved, &frame_type, operation::RESULT);
    let fields = vec![state, Value::Integer(IntConstant::U32(index)), arguments, result];
    let message = bind(d, &mut b, message_type(), Prim::MakeTuple(fields));
    let message_slot = field_pointer(d, &mut b, saved, &frame_type, operation::MESSAGE);
    bind(d, &mut b, Type::UNIT, Prim::Store { pointer: message_slot, value: message });

    let marker = bind(d, &mut b, Type::POINTER, Prim::UnwindMarker);
    suspend::store_thread(d, &mut b, marker, thread::MESSAGE, message_slot);
    suspend::start_suspending(d, &mut b, marker, saved);
    let ignored = undefined(d, &mut b, case.operation_result);
    d.body = d.returning(b, ignored);
    (definition, resume)
}

/// The body of a handle, as it is first called
#[derive(Clone, Copy)]
struct Body<'a> {
    typ: &'a Type,
    is_closure: bool,
    result_type: &'a Type,
}

/// `fn (start: Pointer) (out: Pointer) -> Unit`, which calls the body and stores its result
fn body_start(
    start_type: &Type, state_type: &Type, operations: &[Operation], capability_type: &Type, body: Body,
    generic_count: u32,
) -> Definition {
    let parameters = vec![Type::POINTER, Type::POINTER];
    let (mut definition, parameters) =
        new_definition("handle_body_start", generic_count, parameters, Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut definition;
    let start = parameters[0];

    let mut b = Vec::new();
    let state = load_field(d, &mut b, start, start_type, start::STATE, Type::POINTER);
    let body_value = load_field(d, &mut b, start, start_type, start::BODY, *body.typ);

    let operations = mapvec(operations, |operation| match operation {
        Operation::Direct { function, generics, function_type, record } => {
            // The case's generics are given in terms of the handle's, which this function shares
            let function = instantiate(d, &mut b, *function, generics.clone(), *function_type);
            let record = field_pointer(d, &mut b, start, start_type, *record);
            bind(d, &mut b, *function_type, Prim::PackClosure { function, environment: record })
        },
        Operation::Driven { wrapper, wrapper_type } => {
            let function = function_value(d, &mut b, *wrapper, *wrapper_type);
            bind(d, &mut b, *wrapper_type, Prim::PackClosure { function, environment: state })
        },
    });
    let capability = bind(d, &mut b, *capability_type, Prim::MakeTuple(operations));

    // An unwinding body has no result, and whoever it unwinds to frees the state
    let mut leave = Vec::new();
    suspend::release(d, &mut leave, start, *start_type);
    let unwound = d.unwinding_after(leave);

    // The body takes its capability then the unit argument of the lambda it was written as
    let unit_arguments = case_function(body.typ).parameters.len() - 1;
    let arguments = std::iter::once(capability).chain(std::iter::repeat_n(Value::Unit, unit_arguments)).collect();
    let callee = Callee::new(body_value, body.is_closure);
    let result = call_value(d, &mut b, *body.result_type, callee, arguments, Some(unwound));
    store_field(d, &mut b, state, state_type, state_result(state_type).0, result);
    suspend::release(d, &mut b, start, *start_type);
    let done = d.returning(b, Value::Unit);
    d.body = d.push(Expr::LetCont { conts: vec![unwound], rest: done });
    definition
}

/// `fn (state: Pointer) -> Unit`, which runs a body's saved frames until it suspends or finishes
pub(super) fn coroutine_run() -> Definition {
    let (mut definition, parameters) =
        new_definition(suspend::RUN, 0, vec![Type::POINTER], Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut definition;
    let state = parameters[0];
    let header = state_header_type();
    let frame_type = suspend::header_type();

    let mut entry = Vec::new();
    let marker = bind(d, &mut entry, Type::POINTER, Prim::UnwindMarker);
    let frames = field_pointer(d, &mut entry, state, &header, state::FRAMES);
    let suspending = suspend::suspending(d, &mut entry);
    let none = null_pointer(d, &mut entry);
    let again = d.new_cont(ContKind::Loop, Vec::new());

    let mut b = Vec::new();
    let saved = bind(d, &mut b, Type::POINTER, Prim::Unary(UnaryOp::Deref, frames));
    let finished = pointers_equal(d, &mut b, saved, none);
    let done = d.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![Value::Unit] });

    // From here the frame's function frees or saves it again
    let mut run = Vec::new();
    let next = load_field(d, &mut run, saved, &frame_type, frame::NEXT, Type::POINTER);
    bind(d, &mut run, Type::UNIT, Prim::Store { pointer: frames, value: next });
    let last = pointers_equal(d, &mut run, next, none);
    let out = d.new_var(Type::POINTER);
    let call_frame = d.new_cont(ContKind::Join, vec![out]);

    let mut resume = Vec::new();
    let function = load_field(d, &mut resume, saved, &frame_type, frame::RESUME, suspend::resume_type());
    call(d, &mut resume, Type::UNIT, function, vec![saved, Value::Var(out)]);
    let target = bind(d, &mut resume, Type::POINTER, Prim::Unary(UnaryOp::Deref, marker));
    let suspended = pointers_equal(d, &mut resume, target, suspending);
    // Put the newly saved frames ahead of the remaining ones
    let mut keep = Vec::new();
    let rest = bind(d, &mut keep, Type::POINTER, Prim::Unary(UnaryOp::Deref, frames));
    let last_saved = suspend::load_thread(d, &mut keep, marker, thread::LAST);
    store_field(d, &mut keep, last_saved, &frame_type, frame::NEXT, rest);
    let first_saved = suspend::load_thread(d, &mut keep, marker, thread::HEAD);
    bind(d, &mut keep, Type::UNIT, Prim::Store { pointer: frames, value: first_saved });
    bind(d, &mut keep, Type::UNIT, Prim::Store { pointer: marker, value: none });
    let keep = d.returning(keep, Value::Unit);
    let next_frame = d.push(Expr::Jump { cont: again, arguments: Vec::new() });
    let branch = d.push(Expr::If { condition: suspended, then: keep, else_: next_frame });
    d.conts[call_frame].body = Some(d.prepend(resume, branch));

    let no_out = d.push(Expr::Jump { cont: call_frame, arguments: vec![none] });
    let mut find = Vec::new();
    let next_out = load_field(d, &mut find, next, &frame_type, frame::OUT, Type::POINTER);
    let some_out = d.push(Expr::Jump { cont: call_frame, arguments: vec![next_out] });
    let some_out = d.prepend(find, some_out);
    let branch = d.push(Expr::If { condition: last, then: no_out, else_: some_out });
    let run = d.prepend(run, branch);
    let run = d.push(Expr::LetCont { conts: vec![call_frame], rest: run });

    let branch = d.push(Expr::If { condition: finished, then: done, else_: run });
    d.conts[again].body = Some(d.prepend(b, branch));
    let start = d.push(Expr::Jump { cont: again, arguments: Vec::new() });
    let start = d.push(Expr::LetCont { conts: vec![again], rest: start });
    d.body = d.prepend(entry, start);
    definition
}

/// `fn () -> Unit`, which suspends the current body with an empty frame, and its continuation
pub(super) fn coroutine_suspend() -> (Definition, Definition) {
    let parameters = vec![Type::POINTER, Type::POINTER];
    let (mut resume, parameters) =
        new_definition("$coroutine_suspended", 0, parameters, Type::NO_CLOSURE_ENV, Type::UNIT);
    let mut b = Vec::new();
    suspend::release(&mut resume, &mut b, parameters[0], suspend::header_type());
    resume.body = resume.returning(b, Value::Unit);

    let (mut definition, _) = new_definition("$coroutine_suspend", 0, Vec::new(), Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut definition;
    let mut b = Vec::new();
    let frame_type = suspend::header_type();
    let saved = suspend::new_frame(d, &mut b, frame_type, Value::Definition(resume.id));
    let marker = bind(d, &mut b, Type::POINTER, Prim::UnwindMarker);
    suspend::start_suspending(d, &mut b, marker, saved);
    d.body = d.returning(b, Value::Unit);
    (definition, resume)
}

/// Unwinds the suspended body, which will never be resumed, then runs `then`
fn abandon(
    d: &mut Definition, drive: Value, result_type: &Type, state: Value, then: ExprId,
    unwound: impl FnOnce(&mut Definition, Value) -> ExprId,
) -> ExprId {
    let after = d.new_cont(ContKind::Join, Vec::new());
    d.conts[after].body = Some(then);

    let target = d.new_var(Type::POINTER);
    let landed = d.new_cont(ContKind::Join, vec![target]);
    let target = Value::Var(target);
    let mut b = Vec::new();
    let finished = pointers_equal(d, &mut b, target, state);
    let done = d.push(Expr::Jump { cont: after, arguments: Vec::new() });
    let further = unwound(d, target);
    let branch = d.push(Expr::If { condition: finished, then: done, else_: further });
    d.conts[landed].body = Some(d.prepend(b, branch));

    // The state is no handle's frame, so unwinding to it only stops at the end of the body
    let mut b = Vec::new();
    let marker = bind(d, &mut b, Type::POINTER, Prim::UnwindMarker);
    bind(d, &mut b, Type::UNIT, Prim::Store { pointer: marker, value: state });
    call_value(d, &mut b, *result_type, Callee::Function(drive), vec![state], Some(landed));
    let done = d.push(Expr::Jump { cont: after, arguments: Vec::new() });
    let run = d.prepend(b, done);
    d.push(Expr::LetCont { conts: vec![after, landed], rest: run })
}

/// `fn (state: Pointer) -> Unit`, which drops a handle's resume by ending its body
fn resume_drop_function(drive: DefinitionId, drive_type: &Type, result_type: &Type, generic_count: u32) -> Definition {
    let (mut definition, parameters) =
        new_definition("handle_resume_drop", generic_count, vec![Type::POINTER], Type::NO_CLOSURE_ENV, Type::UNIT);
    let d = &mut definition;
    let state = parameters[0];

    let mut b = Vec::new();
    let drive = function_value(d, &mut b, drive, *drive_type);

    // Whoever drops resume goes on afterward even if a case run on the way exits some handle
    let done = |d: &mut Definition| d.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![Value::Unit] });
    let then = done(d);
    let ended = abandon(d, drive, result_type, state, then, |d, _| done(d));
    d.body = d.prepend(b, ended);
    definition
}

/// `resume: fn operation_result [Pointer] -> result`, which stores its argument and drives the body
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
    let result = call(d, &mut b, *result_type, drive, vec![state]);
    d.body = d.returning(b, result);
    definition
}

/// `fn (state: Pointer) -> result`, which runs the body and its cases until one of them returns
fn drive_function(
    id: DefinitionId, cases: &[Driven], resumes: &[(DefinitionId, Type)], state_type: &Type, run: DefinitionId,
    suspend: DefinitionId, generic_count: u32,
) -> Definition {
    let (result_field, result_type) = state_result(state_type);
    let (mut definition, parameters) =
        new_definition("handle_drive", generic_count, vec![Type::POINTER], Type::NO_CLOSURE_ENV, result_type);
    definition.id = id;
    let d = &mut definition;
    let state = parameters[0];
    let header = d.new_cont(ContKind::Loop, Vec::new());

    // The state may be freed by the time a case returns, so nothing is read from it after that
    let mut entry = Vec::new();
    let handlers = mapvec(cases.iter().enumerate(), |(i, case)| {
        load_field(d, &mut entry, state, state_type, state::HANDLERS + i as u32, case.handler_type)
    });
    let marker = bind(d, &mut entry, Type::POINTER, Prim::UnwindMarker);
    let none = null_pointer(d, &mut entry);

    // The body either finished or suspended with a message
    let mut resume = Vec::new();
    call(d, &mut resume, Type::UNIT, Value::Definition(run), vec![state]);
    let frames = load_field(d, &mut resume, state, state_type, state::FRAMES, Type::POINTER);
    let finished = pointers_equal(d, &mut resume, frames, none);

    // The body finished or unwound, leaving the marker set for our caller
    let mut complete = Vec::new();
    let result = load_field(d, &mut complete, state, state_type, result_field, result_type);
    suspend::release(d, &mut complete, state, *state_type);
    let complete = d.returning(complete, result);

    // The body performed an operation
    let mut dispatch = Vec::new();
    let message = suspend::load_thread(d, &mut dispatch, marker, thread::MESSAGE);
    let fields = bind(d, &mut dispatch, message_type(), Prim::Unary(UnaryOp::Deref, message));
    let mut field = |d: &mut Definition, index: u32, typ: Type| {
        bind(d, &mut dispatch, typ, Prim::IndexTuple { tuple: fields, index })
    };
    let target = field(d, 0, Type::POINTER);
    let case_index = field(d, 1, Type::int(IntegerKind::U32));
    let arguments = field(d, 2, Type::POINTER);
    let result_slot = field(d, 3, Type::POINTER);
    let is_ours = pointers_equal(d, &mut dispatch, target, state);

    let switch_cases = mapvec(cases.iter().enumerate(), |(i, case)| {
        let mut b = Vec::new();
        // Copy the arguments now since resuming frees the message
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

        // From here on resume owns the state
        let (resume, resume_type) = &resumes[i];
        store_field(d, &mut b, state, state_type, state::RESULT_SLOT, result_slot);
        let function = function_value(d, &mut b, *resume, *resume_type);
        let resume = bind(d, &mut b, *resume_type, Prim::PackClosure { function, environment: state });
        handler_arguments.push(resume);
        // The case may suspend the body this loop runs in, or unwind past it
        let result = call_value(d, &mut b, result_type, callee, handler_arguments, Some(ContId::UNWIND));

        // A case which resumed in tail position left the rest to this loop
        let was_resumed = suspend::load_thread(d, &mut b, marker, thread::RESUMED);
        suspend::store_thread(d, &mut b, marker, thread::RESUMED, none);
        let exits = pointers_equal(d, &mut b, was_resumed, none);
        let again = d.push(Expr::Jump { cont: header, arguments: Vec::new() });
        let exited = d.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![result] });
        let branch = d.push(Expr::If { condition: exits, then: exited, else_: again });
        (i as u64, d.prepend(b, branch))
    });
    let default = d.push(Expr::Unreachable);
    let ours = d.push(Expr::Switch { value: case_index, cases: switch_cases, default });

    // If we're unwound instead of resumed, our body is run so it unwinds too
    let target = d.new_var(Type::POINTER);
    let unwound = d.new_cont(ContKind::Join, vec![target]);
    let mut set = Vec::new();
    bind(d, &mut set, Type::UNIT, Prim::Store { pointer: marker, value: Value::Var(target) });
    let again = d.push(Expr::Jump { cont: header, arguments: Vec::new() });
    d.conts[unwound].body = Some(d.prepend(set, again));

    // Forward a message for another handle by suspending the body we're running in
    let mut forward = Vec::new();
    call_value(d, &mut forward, Type::UNIT, Callee::Function(Value::Definition(suspend)), Vec::new(), Some(unwound));
    let again = d.push(Expr::Jump { cont: header, arguments: Vec::new() });
    let forward = d.prepend(forward, again);
    let forward = d.push(Expr::LetCont { conts: vec![unwound], rest: forward });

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
    /// Turns this case into a function taking resume last, which its drive loop calls
    pub(super) fn reify_resume(&mut self) {
        let function = case_function(&self.typ);
        let resume_type = *function.parameters.last().unwrap();
        let resume_var = self.new_var(resume_type);
        self.parameters.insert(function.parameters.len() - 1, resume_var);
        let resume = Value::Var(resume_var);

        // Since resume is pure, calling it as a closure passes it empty evidence
        let evidence_type = resume_signature(&self.typ).parameters.get(1).cloned();
        let call_resume = |definition: &mut Definition, expr, result, mut arguments: Vec<Value>, unwind, rest| {
            let mut b = Vec::new();
            if let Some(typ) = evidence_type {
                arguments.push(bind(definition, &mut b, typ, Prim::MakeEvidence(Vec::new())));
            }
            b.push(Binding::Call(result, Callee::Closure(resume), arguments, unwind));
            definition.replace(expr, b, rest);
        };

        // Resuming in tail position returns to the drive loop rather than starting another
        let return_type = function.return_type;
        let resume_in_tail = |definition: &mut Definition, value: Value| {
            let mut b = Vec::new();
            let header = state_header_type();
            let state = bind(definition, &mut b, Type::POINTER, Prim::ClosureEnvironment(resume));
            let result_slot = load_field(definition, &mut b, state, &header, state::RESULT_SLOT, Type::POINTER);
            bind(definition, &mut b, Type::UNIT, Prim::Store { pointer: result_slot, value });
            let marker = bind(definition, &mut b, Type::POINTER, Prim::UnwindMarker);
            suspend::store_thread(definition, &mut b, marker, thread::RESUMED, state);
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
