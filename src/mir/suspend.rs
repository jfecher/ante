//! This module contains the code which suspends the body of a handle, which lets a case hold
//! resume as a value while the operation it handles waits. There is only one stack, so a body
//! suspends by returning through each of its functions, which save what they still need to the
//! heap on the way out.
//!
//! - The operation sets the thread's unwind marker to a value which is no handle's frame, then
//!   returns. Calls which may unwind already check the marker, so a call which never suspends
//!   costs nothing extra.
//! - A caller which sees the marker is suspending saves the variables it still needs into a frame
//!   on the heap, adds the frame to the list of saved frames, then returns as well.
//! - Each frame holds the function which continues it. This is a copy of the original definition
//!   which keeps its variables in the frame, so it can be entered at any of its calls.
//! - Saved frames are run again from the innermost one out. Each one stores its result where the
//!   frame after it expects it.
//!
//! A stack slot whose address escapes can't move into a frame later, so a definition which may
//! suspend allocates such slots on the heap from the start.
//!
//! Only calls which may reach a suspension get any of this, which [Program::suspending] finds for
//! the whole program. A call's effects alone can't tell us this since a resume carries the
//! capabilities its body started with, so a function without an effect may still suspend a
//! handle for it by calling a resume.
//!
//! [RUN] is where suspending stops, just as a handle is where unwinding to it stops.
//!
//! This module is used by `lower_unwind` in `unwind.rs`, which calls
//! [Definition::check_suspensions], [Definition::stabilize_slots] and
//! [Definition::split_at_suspensions] in order.

use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{iterator_extensions::mapvec, lexer::token::IntegerKind, mir::types::next_definition_id, vecmap::VecMap};

use super::{
    Callee, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, ExprId, IntConstant, Prim, Program, Type,
    TypeKind, UnaryOp, Value, Var,
    edit::{
        Binding, bind, field_pointer, function_value, is_null, load_field, null_pointer, runtime, store_field, type_in,
        undefined, usz,
    },
    handlers::dispatch_on_tag,
    resolve::{Lets, Resolver},
    types::TypeId,
};

/// The function running a body's saved frames, which only programs that suspend have
pub(super) const RUN: &str = "$coroutine_run";

/// The fields every saved frame starts with
pub(super) mod frame {
    /// The caller's frame, run after this one returns
    pub(crate) const NEXT: u32 = 0;
    /// The `fn (frame: Pointer) (out: Pointer) -> Unit` continuing this frame
    pub(crate) const RESUME: u32 = 1;
    /// Where the callee's frame stores its result
    pub(crate) const OUT: u32 = 2;
    pub(crate) const FIELDS: u32 = 3;
}

/// The fields of the thread's state after the unwind marker
pub(super) mod thread {
    /// The message the body last suspended with
    pub(crate) const MESSAGE: u32 = 1;
    /// The innermost saved frame
    pub(crate) const HEAD: u32 = 2;
    /// The outermost frame saved so far
    pub(crate) const LAST: u32 = 3;
    /// Set by a handler case which resumed in tail position
    pub(crate) const RESUMED: u32 = 4;
    /// Must match ANTE_THREAD_FIELDS in runtime/runtime.c
    pub(crate) const COUNT: u32 = 5;
}

/// Which call a suspended frame stopped at
const SITE: u32 = frame::FIELDS;

pub(super) fn header() -> [Type; 3] {
    [Type::POINTER, resume_type(), Type::POINTER]
}

pub(super) fn header_type() -> Type {
    frame_type([])
}

/// The type of a saved frame which holds the given fields after its header
pub(super) fn frame_type(fields: impl IntoIterator<Item = Type>) -> Type {
    Type::tuple(header().into_iter().chain(fields).collect())
}

/// The type of the function continuing a saved frame
pub(super) fn resume_type() -> Type {
    Type::function(vec![Type::POINTER, Type::POINTER], Type::UNIT)
}

fn thread_type() -> Type {
    Type::tuple(vec![Type::POINTER; thread::COUNT as usize])
}

pub(super) fn load_thread(d: &mut Definition, b: &mut Vec<Binding>, marker: Value, field: u32) -> Value {
    load_field(d, b, marker, &thread_type(), field, Type::POINTER)
}

pub(super) fn store_thread(d: &mut Definition, b: &mut Vec<Binding>, marker: Value, field: u32, value: Value) {
    store_field(d, b, marker, &thread_type(), field, value);
}

/// The unwind marker's value while a body is suspending
pub(super) fn suspending(d: &mut Definition, b: &mut Vec<Binding>) -> Value {
    bind(d, b, Type::POINTER, Prim::Unary(UnaryOp::Transmute, usz(1)))
}

/// Starts suspending with `saved` as the innermost frame
pub(super) fn start_suspending(d: &mut Definition, b: &mut Vec<Binding>, marker: Value, saved: Value) {
    store_thread(d, b, marker, thread::HEAD, saved);
    store_thread(d, b, marker, thread::LAST, saved);
    let suspending = suspending(d, b);
    bind(d, b, Type::UNIT, Prim::Store { pointer: marker, value: suspending });
}

/// Appends a frame to those saved so far
fn link(d: &mut Definition, b: &mut Vec<Binding>, marker: Value, saved: Value) {
    let last = load_thread(d, b, marker, thread::LAST);
    store_field(d, b, last, &header_type(), frame::NEXT, saved);
    store_thread(d, b, marker, thread::LAST, saved);
}

/// Allocates a frame, or other heap storage for suspending, of the given type
pub(super) fn allocate(d: &mut Definition, b: &mut Vec<Binding>, typ: Type) -> Value {
    let size = bind(d, b, Type::USZ, Prim::SizeOf(typ));
    runtime(d, b, "ante_frame_alloc", vec![size], Type::POINTER)
}

/// Allocates a frame continued by `resume`
pub(super) fn new_frame(d: &mut Definition, b: &mut Vec<Binding>, frame_type: Type, resume: Value) -> Value {
    let frame = allocate(d, b, frame_type);
    store_field(d, b, frame, &frame_type, frame::RESUME, resume);
    frame
}

/// Frees what was allocated for the given type
pub(super) fn release(d: &mut Definition, b: &mut Vec<Binding>, pointer: Value, typ: Type) {
    let size = bind(d, b, Type::USZ, Prim::SizeOf(typ));
    release_sized(d, b, pointer, size);
}

/// Frees what was allocated with the given size
fn release_sized(d: &mut Definition, b: &mut Vec<Binding>, pointer: Value, size: Value) {
    runtime(d, b, "ante_frame_free", vec![pointer, size], Type::UNIT);
}

/// The definitions and effects which may suspend
#[derive(Default)]
pub(super) struct Suspending {
    definitions: FxHashSet<DefinitionId>,
    /// Effects with a case which may suspend, by capability type
    capabilities: FxHashSet<TypeId>,
}

/// When a call may suspend
enum Reach {
    Always,
    /// If its callee may
    Definition(DefinitionId),
    /// If any of these effects may
    Capabilities(Vec<TypeId>),
}

impl Reach {
    const NEVER: Reach = Reach::Capabilities(Vec::new());
}

impl Suspending {
    fn holds(&self, reach: &Reach) -> bool {
        match reach {
            Reach::Always => true,
            Reach::Definition(id) => self.definitions.contains(id),
            Reach::Capabilities(capabilities) => capabilities.iter().any(|id| self.capabilities.contains(id)),
        }
    }
}

/// One definition's contribution to [Suspending]
struct Summary {
    id: DefinitionId,
    /// When each of its calls may suspend
    calls: Vec<Reach>,
    /// When each capability it builds has a case which may suspend
    capabilities: Vec<(TypeId, Reach)>,
}

/// The effect a capability of the given type is for
fn capability_id(typ: Type) -> Option<TypeId> {
    match typ.kind() {
        TypeKind::Named(named) => Some(named.id),
        _ => None,
    }
}

impl Program {
    /// Finds what may suspend, as the least fixed point of every definition's summary
    pub(super) fn suspending(&self) -> Suspending {
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
        let summaries: Vec<Summary> =
            self.definitions.par_iter().map(|(_, definition)| definition.summarize()).collect();
        let mut suspending = Suspending::default();
        let mut changed = true;
        while changed {
            changed = false;
            for summary in &summaries {
                if !suspending.definitions.contains(&summary.id)
                    && summary.calls.iter().any(|reach| suspending.holds(reach))
                {
                    changed |= suspending.definitions.insert(summary.id);
                }
                for (capability, reach) in &summary.capabilities {
                    if suspending.holds(reach) {
                        changed |= suspending.capabilities.insert(*capability);
                    }
                }
            }
        }
        suspending
    }
}

impl Definition {
    fn summarize(&self) -> Summary {
        let lets = Lets::new(self);
        let resolver = Resolver { definition: self, lets: &lets };
        let mut calls = Vec::new();
        let mut capabilities = Vec::new();
        if self.name.as_str() == RUN {
            return Summary { id: self.id, calls, capabilities };
        }
        for expr in self.reachable_exprs() {
            match &self.exprs[expr] {
                // Before unwinding is lowered, only suspending code uses the marker
                Expr::Let { value: Prim::UnwindMarker, .. } => calls.push(Reach::Always),
                Expr::Let { var, value, .. } => {
                    let Some(capability) = capability_id(self.vars[*var].typ) else { continue };
                    match value {
                        Prim::MakeTuple(fields) => {
                            let is_function = |field: &&Value| match field {
                                Value::Definition(_) => true,
                                _ => self
                                    .local_type(field)
                                    .is_some_and(|typ| matches!(typ.kind(), TypeKind::Function(_))),
                            };
                            capabilities.extend(fields.iter().filter(is_function).map(|field| {
                                let function = resolver.known_function(*field);
                                (capability, function.map_or(Reach::Always, |function| Reach::Definition(function.id)))
                            }));
                        },
                        // These pass along a capability built elsewhere
                        Prim::LookupEvidence { .. } | Prim::IndexTuple { .. } | Prim::Unary(UnaryOp::Deref, _) => (),
                        _ => capabilities.push((capability, Reach::Always)),
                    }
                },
                // Every call, tail or not, may suspend its caller
                Expr::Call { .. } => calls.push(self.reach(resolver, expr)),
                _ => (),
            }
        }
        Summary { id: self.id, calls, capabilities }
    }

    /// When the call may suspend
    fn reach(&self, resolver: Resolver, call: ExprId) -> Reach {
        let Expr::Call { callee, .. } = &self.exprs[call] else { unreachable!() };
        let (Callee::Function(function) | Callee::Closure(function)) = callee else { return Reach::Always };
        if let Some(function) = resolver.known_function(*function) {
            return Reach::Definition(function.id);
        }
        match resolver.prim(*function) {
            Some((_, Prim::Extern(_))) => Reach::NEVER,
            // An operation may suspend if its effect has a case which may
            Some((_, Prim::IndexTuple { tuple, .. })) => match self.local_type(tuple).and_then(capability_id) {
                Some(capability) => Reach::Capabilities(vec![capability]),
                None => Reach::Always,
            },
            _ => Reach::Always,
        }
    }

    /// True if the call may suspend
    fn may_suspend(&self, resolver: Resolver, call: ExprId, suspending: &Suspending) -> bool {
        suspending.holds(&self.reach(resolver, call))
    }

    /// Makes each non-tail call which may suspend unwind. Returns false if nothing changed.
    pub(super) fn check_suspensions(&mut self, suspending: &Suspending) -> bool {
        if self.kind != DefinitionKind::Function || !suspending.definitions.contains(&self.id) {
            return false;
        }
        let reachable = self.reachable_exprs();
        let lets = Lets::new(self);
        let resolver = Resolver { definition: self, lets: &lets };
        let unchecked: Vec<ExprId> = reachable
            .into_iter()
            .filter(|expr| {
                matches!(self.exprs[*expr], Expr::Call { unwind: None, .. })
                    && !self.is_tail_call(*expr)
                    && self.may_suspend(resolver, *expr, suspending)
            })
            .collect();
        for call in &unchecked {
            let Expr::Call { unwind, .. } = &mut self.exprs[*call] else { unreachable!() };
            *unwind = Some(ContId::UNWIND);
        }
        !unchecked.is_empty()
    }
}

/// What each call runs when it returns suspending
#[derive(Default)]
pub(super) struct Saves(FxHashMap<ExprId, ExprId>);

impl Saves {
    pub(super) fn get(&self, call: ExprId) -> Option<ExprId> {
        self.0.get(&call).copied()
    }
}

/// A call which may suspend
#[derive(Clone, Copy)]
struct Site {
    call: ExprId,
    /// The code after the call in the copy continuing a frame
    after: ContId,
    result: Var,
    unwind: ContId,
}

/// A continuation of the copy continuing a frame, which reads its free variables from the frame
struct Body {
    cont: ContId,
    exprs: Vec<ExprId>,
    /// The variables it uses but doesn't bind
    free: Vec<Var>,
}

pub(super) type DefinitionTypes = FxHashMap<DefinitionId, Type>;

impl Definition {
    /// The kept variables in scope at each call, before its result is bound
    fn scopes_at(&self, calls: &FxHashSet<ExprId>, keep: impl Fn(Var) -> bool) -> FxHashMap<ExprId, Vec<Var>> {
        let mut scopes = FxHashMap::default();
        let mut scope: Vec<Var> = self.parameters.iter().copied().filter(|var| keep(*var)).collect();
        let mut stack = vec![(self.body, scope.len(), Vec::new())];
        while let Some((expr, length, parameters)) = stack.pop() {
            scope.truncate(length);
            scope.extend(parameters.into_iter().filter(|var| keep(*var)));
            if calls.contains(&expr) {
                scopes.insert(expr, scope.clone());
            }
            if let Some(var) = self.exprs[expr].bound_var()
                && keep(var)
            {
                scope.push(var);
            }
            let length = scope.len();
            self.exprs[expr].for_each_sub_expr(|sub| stack.push((sub, length, Vec::new())));
            if let Expr::LetCont { conts, .. } = &self.exprs[expr] {
                for cont in conts {
                    let cont = &self.conts[*cont];
                    stack.extend(cont.body.map(|body| (body, length, cont.parameters.clone())));
                }
            }
        }
        scopes
    }

    /// Each reachable stack slot's allocation, variable, and type within a struct
    pub(super) fn stack_slots(
        &self, reachable: &[ExprId], type_of: impl Fn(&Value) -> Type,
    ) -> Vec<(ExprId, Var, Type)> {
        let mut slots = Vec::new();
        for expr in reachable {
            let Expr::Let { var, value, .. } = &self.exprs[*expr] else { continue };
            match value {
                Prim::StackAlloc { value, .. } => slots.push((*expr, *var, type_of(value))),
                // At least a byte, since its address may identify it
                Prim::StackAllocUninit(typ) => {
                    slots.push((*expr, *var, Type::union(vec![*typ, Type::int(IntegerKind::U8)])))
                },
                Prim::StackAllocBytes(_) => {
                    unreachable!("only existentialization allocates a dynamic number of bytes")
                },
                _ => (),
            }
        }
        slots
    }

    /// Allocates the given stack slots as the first fields of the struct `pointer` points to
    pub(super) fn move_slots_into(&mut self, slots: &[(ExprId, Var, Type)], pointer: Value, struct_type: Type) {
        for (index, (slot, ..)) in slots.iter().enumerate() {
            let Expr::Let { var, value, rest } = self.exprs[*slot].clone() else { unreachable!() };
            let field = Prim::GetFieldPtr { struct_ptr: pointer, struct_type, index: index as u32 };
            let mut b = vec![Binding::Let(var, field)];
            if let Prim::StackAlloc { value, .. } = value {
                bind(self, &mut b, Type::UNIT, Prim::Store { pointer: Value::Var(var), value });
            }
            self.replace(*slot, b, rest);
        }
    }

    /// Runs what `f` adds before each return or unwind out of this definition
    fn before_each_exit(
        &mut self, reachable: &[ExprId], mut f: impl FnMut(&mut Definition, &mut Vec<Binding>, ContId, &mut Vec<Value>),
    ) {
        for expr in reachable {
            let Expr::Jump { cont: cont @ (ContId::RETURN | ContId::UNWIND), arguments } = &self.exprs[*expr] else {
                continue;
            };
            let (cont, mut arguments) = (*cont, arguments.clone());
            let mut b = Vec::new();
            f(self, &mut b, cont, &mut arguments);
            let leave = self.push(Expr::Jump { cont, arguments });
            self.replace(*expr, b, leave);
        }
    }

    /// Moves escaping stack slots to the heap if this may suspend. Returns false if none moved.
    pub(super) fn stabilize_slots(&mut self, types: &DefinitionTypes, suspending: &Suspending) -> bool {
        if self.kind != DefinitionKind::Function || !suspending.definitions.contains(&self.id) {
            return false;
        }
        let reachable = self.reachable_exprs();
        let lets = Lets::new(self);
        let resolver = Resolver { definition: self, lets: &lets };
        let mut suspends = false;
        // Other calls which may suspend already unwind somewhere
        let mut tails = Vec::new();
        for expr in &reachable {
            if let Expr::Call { unwind, .. } = &self.exprs[*expr]
                && self.may_suspend(resolver, *expr, suspending)
            {
                suspends = true;
                if unwind.is_none() {
                    tails.push(*expr);
                }
            }
        }
        if !suspends {
            return false;
        }

        let escaping = self.escaping_pointers(&reachable);
        let mut slots = self.stack_slots(&reachable, |value| type_in(types, self, value));
        slots.retain(|(_, var, _)| escaping.contains(var));
        if slots.is_empty() {
            return false;
        }

        let block_type = Type::tuple(mapvec(&slots, |(_, _, typ)| *typ));
        let mut entry = Vec::new();
        let block = allocate(self, &mut entry, block_type);
        self.move_slots_into(&slots, block, block_type);
        self.before_each_exit(&reachable, |d, b, _, _| release(d, b, block, block_type));

        // Free the slots before unwinding out of a call, including tail calls which may suspend
        let mut b = Vec::new();
        release(self, &mut b, block, block_type);
        let unwound = self.unwinding_after(b);
        let mut used = false;
        for expr in &reachable {
            let Expr::Call { unwind, .. } = &mut self.exprs[*expr] else { continue };
            if *unwind == Some(ContId::UNWIND) || tails.contains(expr) {
                *unwind = Some(unwound);
                used = true;
            }
        }
        let mut body = self.body;
        if used {
            body = self.push(Expr::LetCont { conts: vec![unwound], rest: body });
        }
        self.body = self.prepend(entry, body);
        true
    }

    /// Returns the copy continuing this definition's frames, and what each runs when calls suspend
    pub(super) fn split_at_suspensions(
        &mut self, types: &DefinitionTypes, suspending: &Suspending,
    ) -> Option<(Definition, Saves, Saves)> {
        let TypeKind::Function(function) = self.typ.kind() else { return None };
        if self.kind != DefinitionKind::Function || !suspending.definitions.contains(&self.id) {
            return None;
        }
        let return_type = function.return_type;
        let reachable = self.reachable_exprs();
        let lets = Lets::new(self);
        let resolver = Resolver { definition: self, lets: &lets };
        let is_site = |expr: &&ExprId| {
            matches!(self.exprs[**expr], Expr::Call { unwind: Some(_), .. })
                && self.may_suspend(resolver, **expr, suspending)
        };
        let calls: Vec<ExprId> = reachable.iter().filter(is_site).copied().collect();
        if calls.is_empty() {
            return None;
        }

        // Slots which don't escape move into the frame
        let escaping = self.escaping_pointers(&reachable);
        let mut slots = self.stack_slots(&reachable, |value| type_in(types, self, value));
        slots.retain(|(_, var, _)| !escaping.contains(var));

        let mut g = self.clone();
        g.id = next_definition_id();
        g.name = Arc::new(format!("{}_resume", self.name));
        g.typ = resume_type();
        let saved = g.new_var(Type::POINTER);
        let out = g.new_var(Type::POINTER);
        g.parameters = vec![saved, out];
        let (saved, out) = (Value::Var(saved), Value::Var(out));
        // Bound once the fields of the frame are known
        let frame_size = g.new_var(Type::USZ);
        let free_frame = |g: &mut Definition, b: &mut Vec<Binding>| {
            release_sized(g, b, saved, Value::Var(frame_size));
        };

        // Returning stores the result for the next frame and frees this one
        g.before_each_exit(&reachable, |g, b, cont, arguments| {
            if cont == ContId::RETURN {
                if return_type != Type::UNIT {
                    bind(g, b, Type::UNIT, Prim::Store { pointer: out, value: arguments[0] });
                }
                *arguments = vec![Value::Unit];
            }
            free_frame(g, b);
        });

        // The code after each call becomes a continuation to resume at
        let sites = mapvec(&calls, |call| {
            let Expr::Call { result, unwind, rest, .. } = &g.exprs[*call] else { unreachable!() };
            let (result, unwind, rest) = (*result, unwind.unwrap(), *rest);
            let returned = g.new_var(g.vars[result].typ);
            let after = g.new_cont(ContKind::Join, vec![result]);
            g.conts[after].body = Some(rest);
            let jump = g.push(Expr::Jump { cont: after, arguments: vec![Value::Var(returned)] });
            let Expr::Call { result, rest, .. } = &mut g.exprs[*call] else { unreachable!() };
            (*result, *rest) = (returned, jump);
            Site { call: *call, after, result: g.conts[after].parameters[0], unwind }
        });

        // Free the frame before unwinding further
        let mut b = Vec::new();
        free_frame(&mut g, &mut b);
        let unwound = g.unwinding_after(b);
        for expr in &reachable {
            if let Expr::Call { unwind: unwind @ Some(ContId::UNWIND), .. } = &mut g.exprs[*expr] {
                *unwind = Some(unwound);
            }
        }

        // Hoist every continuation to the top, since a frame may resume inside any of them
        let (reached, live) = g.reachable();
        let conts: Vec<ContId> =
            g.conts.iter().filter(|(cont, data)| live[*cont] && data.body.is_some()).map(|(cont, _)| cont).collect();
        for expr in &reached {
            if let Expr::LetCont { conts, .. } = &mut g.exprs[*expr] {
                conts.clear();
            }
        }
        for (slot, var, _) in &slots {
            let unused = g.new_var(Type::UNIT);
            let Expr::Let { var: bound, value, .. } = &mut g.exprs[*slot] else { unreachable!() };
            *value = match value {
                Prim::StackAlloc { value, .. } => Prim::Store { pointer: Value::Var(*var), value: *value },
                _ => Prim::Unary(UnaryOp::Transmute, Value::Unit),
            };
            *bound = unused;
        }

        // The marker is thread-local and a frame may resume on another thread, so reload it
        let marker = g.new_var(Type::POINTER);
        let markers: FxHashSet<Var> = (reached.iter())
            .filter_map(|expr| match &g.exprs[*expr] {
                Expr::Let { var, value: Prim::UnwindMarker, .. } => Some(*var),
                _ => None,
            })
            .collect();
        if !markers.is_empty() {
            g.substitute_vars(&reached, |var| markers.contains(&var).then_some(Value::Var(marker)));
        }

        // Each continuation reads its free variables from the frame
        let mut is_global = VecMap::filled(g.vars.len(), false);
        for var in [g.parameters[0], g.parameters[1], frame_size, marker] {
            is_global[var] = true;
        }
        slots.iter().for_each(|(_, var, _)| is_global[*var] = true);
        let mut in_frame = VecMap::filled(g.vars.len(), false);
        let mut frame_vars = Vec::new();
        let bodies = mapvec(&conts, |cont| {
            let exprs = g.exprs_within(g.conts[*cont].body.unwrap());
            let mut bound = is_global.clone();
            g.conts[*cont].parameters.iter().for_each(|parameter| bound[*parameter] = true);
            for var in exprs.iter().filter_map(|expr| g.exprs[*expr].bound_var()) {
                bound[var] = true;
            }
            let mut free = Vec::new();
            for expr in &exprs {
                g.exprs[*expr].for_each_value(|value| {
                    if let Value::Var(var) = value
                        && !std::mem::replace(&mut bound[*var], true)
                    {
                        free.push(*var);
                    }
                });
            }
            for var in &free {
                if !std::mem::replace(&mut in_frame[*var], true) {
                    frame_vars.push(*var);
                }
            }
            Body { cont: *cont, exprs, free }
        });
        // Each call's result needs a field since its callee stores it there
        for site in &sites {
            if !in_frame[site.result] {
                frame_vars.push(site.result);
            }
        }

        let mut field_of = FxHashMap::default();
        let mut field_types = header().to_vec();
        field_types.push(Type::int(IntegerKind::U32));
        for var in &frame_vars {
            field_of.insert(*var, field_types.len() as u32);
            field_types.push(g.vars[*var].typ);
        }
        for (_, var, typ) in &slots {
            field_of.insert(*var, field_types.len() as u32);
            field_types.push(*typ);
        }
        let frame_type = Type::tuple(field_types);

        for body in &bodies {
            let mut b = Vec::new();
            let store = |g: &mut Definition, b: &mut Vec<Binding>, var: Var| {
                store_field(g, b, saved, &frame_type, field_of[&var], Value::Var(var));
            };
            for parameter in g.conts[body.cont].parameters.clone() {
                if in_frame[parameter] {
                    store(&mut g, &mut b, parameter);
                }
            }
            let mut loaded = FxHashMap::default();
            for var in &body.free {
                let typ = g.vars[*var].typ;
                let value = load_field(&mut g, &mut b, saved, &frame_type, field_of[var], typ);
                loaded.insert(*var, value);
            }
            g.substitute_vars(&body.exprs, |var| loaded.get(&var).copied());

            for expr in &body.exprs {
                let Some(var) = g.exprs[*expr].bound_var() else { continue };
                if !in_frame.get(var).copied().unwrap_or(false) {
                    continue;
                }
                let (Expr::Let { rest, .. } | Expr::Call { rest, .. }) = &g.exprs[*expr] else { unreachable!() };
                let old_rest = *rest;
                let mut after = Vec::new();
                store(&mut g, &mut after, var);
                let new_rest = g.prepend(after, old_rest);
                let (Expr::Let { rest, .. } | Expr::Call { rest, .. }) = &mut g.exprs[*expr] else { unreachable!() };
                *rest = new_rest;
            }
            let root = g.conts[body.cont].body.unwrap();
            g.conts[body.cont].body = Some(g.prepend(b, root));
        }

        // The copy starts by jumping to the call its frame stopped at
        let mut top =
            vec![Binding::Let(frame_size, Prim::SizeOf(frame_type)), Binding::Let(marker, Prim::UnwindMarker)];
        let marker = Value::Var(marker);
        let none = null_pointer(&mut g, &mut top);
        for (_, var, _) in &slots {
            let field = Prim::GetFieldPtr { struct_ptr: saved, struct_type: frame_type, index: field_of[var] };
            top.push(Binding::Let(*var, field));
        }
        let target = bind(&mut g, &mut top, Type::POINTER, Prim::Unary(UnaryOp::Deref, marker));
        let returned = is_null(&mut g, &mut top, target);
        let stopped_at = |g: &mut Definition, b: &mut Vec<Binding>| {
            load_field(g, b, saved, &frame_type, SITE, Type::int(IntegerKind::U32))
        };
        let dispatch = dispatch_on_tag(&mut g, &sites, stopped_at, |g, site| {
            let mut b = Vec::new();
            let typ = g.vars[site.result].typ;
            let result = load_field(g, &mut b, saved, &frame_type, field_of[&site.result], typ);
            let after = g.push(Expr::Jump { cont: site.after, arguments: vec![result] });
            let after = g.prepend(b, after);

            let mut b = Vec::new();
            let unwound = if site.unwind == ContId::UNWIND {
                // The marker is left set for whichever frame is run next
                free_frame(g, &mut b);
                g.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![Value::Unit] })
            } else {
                bind(g, &mut b, Type::UNIT, Prim::Store { pointer: marker, value: none });
                g.push(Expr::Jump { cont: site.unwind, arguments: vec![target] })
            };
            let unwound = g.prepend(b, unwound);
            g.push(Expr::If { condition: returned, then: after, else_: unwound })
        });
        let dispatch = g.push(Expr::LetCont { conts, rest: dispatch });
        g.body = g.prepend(top, dispatch);

        // Suspending the copy again only records where it stopped
        let mut resumed_saves = Saves::default();
        let mut saves = Saves::default();
        // Records which call a frame stopped at and where its result goes
        let stop_at = |d: &mut Definition, b: &mut Vec<Binding>, frame: Value, index: usize, site: &Site| {
            store_field(d, b, frame, &frame_type, SITE, Value::Integer(IntConstant::U32(index as u32)));
            let result = field_pointer(d, b, frame, &frame_type, field_of[&site.result]);
            store_field(d, b, frame, &frame_type, frame::OUT, result);
        };
        let slot_types: FxHashMap<Var, Type> = slots.iter().map(|(_, var, typ)| (*var, *typ)).collect();
        let saved_at = calls.iter().copied().collect();
        let scopes = self.scopes_at(&saved_at, |var| in_frame[var] || slot_types.contains_key(&var));
        for (index, site) in sites.iter().enumerate() {
            let mut b = Vec::new();
            stop_at(&mut g, &mut b, saved, index, site);
            link(&mut g, &mut b, marker, saved);
            resumed_saves.0.insert(site.call, g.returning(b, Value::Unit));

            // The original allocates a new frame and saves each variable in scope into it
            let d = &mut *self;
            let mut b = Vec::new();
            let function = function_value(d, &mut b, g.id, resume_type());
            let new = new_frame(d, &mut b, frame_type, function);
            stop_at(d, &mut b, new, index, site);
            for var in &scopes[&site.call] {
                let value = match slot_types.get(var) {
                    Some(typ) => bind(d, &mut b, *typ, Prim::Unary(UnaryOp::Deref, Value::Var(*var))),
                    None => Value::Var(*var),
                };
                store_field(d, &mut b, new, &frame_type, field_of[var], value);
            }
            let marker = bind(d, &mut b, Type::POINTER, Prim::UnwindMarker);
            link(d, &mut b, marker, new);
            let ignored = undefined(d, &mut b, return_type);
            saves.0.insert(site.call, d.returning(b, ignored));
        }
        Some((g, saves, resumed_saves))
    }
}
