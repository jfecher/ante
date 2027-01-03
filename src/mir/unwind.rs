//! Unwinding is how a handler case which exits gets from the code performing its operation back
//! to its handle expression, running what each function in between has to drop on the way.
//!
//! Until it is lowered this is explicit in the IR. A function unwinds by jumping to its
//! [ContId::UNWIND] and each call says where its caller continues if it does.
//! Inlining turns both into plain jumps. What is left crosses a real function boundary, which is
//! lowered here.
//! - Unwinding stores its argument in a thread-local marker and returns normally. The argument
//!   is the frame of the handle being exited.
//! - A call with somewhere to unwind to is followed by a check of the marker. If it is set, the
//!   marker is cleared and its value passed on to where the call unwinds to, or the caller
//!   returns in turn if it has nothing to do there but unwind further.
//!
//! So the marker is only ever set while returning from the function which unwound to a caller
//! with something to do about it.
use crate::mir::{PrimitiveType, TypeKind};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{mir::types::are_identity_bindings, vecmap::VecMap};

use super::{
    BinaryOp, Callee, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, ExprId, Prim, Type, UnaryOp,
    Value, Var,
    edit::{Binding, bind, is_null, null_pointer, pointers_equal, undefined},
    resolve::{Lets, Resolver},
    suspend::{DefinitionTypes, Saves, Suspending, suspending},
};

/// What the parameter of a continuation taking a single value may be, as far as folding frame
/// tests can tell
#[derive(Clone, Default)]
struct Reaching {
    /// The private stack slots it may be, passed to it directly or through other such parameters
    slots: Vec<Var>,
    /// Whether it may be anything else, such as an unwind target read from the marker
    other: bool,
}

/// False if no value of the type can hold a pointer
fn may_hold_pointer(typ: Type) -> bool {
    match typ.kind() {
        TypeKind::Primitive(primitive) => matches!(primitive, PrimitiveType::Pointer | PrimitiveType::ResumeEnv),
        TypeKind::Tuple(fields) | TypeKind::Union(fields) => fields.iter().any(|field| may_hold_pointer(*field)),
        TypeKind::Array { element, .. } => may_hold_pointer(*element),
        TypeKind::U32(_) => false,
        _ => true,
    }
}

impl Definition {
    /// Removes the unwinding checks tail calls don't need and turns self tail calls into loops.
    /// This runs on each definition as it is built.
    pub(crate) fn prepare_tail_calls(&mut self) {
        self.drop_tail_checks();
        self.self_tail_calls_to_loops();
    }

    /// True if the expression is a call whose result is returned as is
    pub(super) fn is_tail_call(&self, expr: ExprId) -> bool {
        let Expr::Call { result, rest, .. } = &self.exprs[expr] else { return false };
        self.passes_to(*rest, *result, ContId::RETURN)
    }

    /// True if all the continuation does is unwind further with its argument
    pub(super) fn only_unwinds(&self, cont: ContId) -> bool {
        if cont == ContId::UNWIND {
            return true;
        }
        let cont = &self.conts[cont];
        let (Some(body), [parameter]) = (cont.body, cont.parameters.as_slice()) else { return false };
        self.passes_to(body, *parameter, ContId::UNWIND)
    }

    /// A tail call with nothing to do when it unwinds needs no check, since returning its result
    /// already leaves the unwinding to our caller. This keeps such calls tail calls.
    fn needs_no_check(&self, expr: ExprId) -> bool {
        matches!(&self.exprs[expr], Expr::Call { unwind: Some(unwind), .. } if self.only_unwinds(*unwind))
            && self.is_tail_call(expr)
    }

    fn drop_tail_checks(&mut self) {
        for expr in self.reachable_exprs() {
            if self.needs_no_check(expr)
                && let Expr::Call { unwind, .. } = &mut self.exprs[expr]
            {
                *unwind = None;
            }
        }
    }

    /// If the call is a tail call of this same definition with the same generics, returns one
    /// argument per parameter. A closure's environment is its last parameter.
    fn self_tail_call_arguments(&self, resolver: Resolver, call: ExprId) -> Option<Vec<Value>> {
        let Expr::Call { callee, arguments, unwind: None, .. } = &self.exprs[call] else { return None };
        let (function, is_closure) = callee.function()?;
        if !self.is_tail_call(call) {
            return None;
        }
        let function = resolver.known_function(function)?;
        let same_generics = function.generics.is_none_or(|generics| are_identity_bindings(&generics));
        if function.id != self.id || !same_generics || function.environment.is_some() != is_closure {
            return None;
        }
        let mut arguments = arguments.clone();
        arguments.extend(function.environment);
        (arguments.len() == self.parameters.len()).then_some(arguments)
    }

    /// Returns the variables which may hold a pointer into this definition's own stack frame.
    /// These are its stack slots, anything built from one, the result of a call given one, and
    /// continuation parameters. A load only counts if the definition stores such a pointer
    /// somewhere, since we assume a callee may return a pointer it is given but never keeps one.
    fn stack_pointers(&self, reachable: &[ExprId]) -> VecMap<Var, bool> {
        let mut tainted = VecMap::filled(self.vars.len(), false);
        let mut stored = false;
        let mut changed = true;
        let is = |tainted: &VecMap<Var, bool>, value: &Value| matches!(value, Value::Var(var) if tainted[*var]);
        // True if the variable is newly tainted
        let taint = |tainted: &mut VecMap<Var, bool>, var: Var, holds: bool| {
            let new = holds && !tainted[var] && may_hold_pointer(self.vars[var].typ);
            tainted[var] |= new;
            new
        };
        while changed {
            changed = false;
            for expr in reachable {
                let mut uses_one = false;
                self.exprs[*expr].for_each_value(|value| uses_one |= is(&tainted, value));
                match &self.exprs[*expr] {
                    Expr::Let { var, value, .. } => {
                        let stores = match value {
                            Prim::StackAlloc { value, .. }
                            | Prim::Store { value, .. }
                            | Prim::AtomicStore { value, .. }
                            | Prim::AtomicRmw { value, .. }
                            | Prim::AtomicCmpxchg { desired: value, .. } => is(&tainted, value),
                            _ => false,
                        };
                        changed |= stores && !stored;
                        stored |= stores;
                        let holds = match value {
                            _ if value.is_stack_alloc() => true,
                            Prim::Unary(UnaryOp::Deref, _)
                            | Prim::AtomicLoad { .. }
                            | Prim::AtomicRmw { .. }
                            | Prim::AtomicCmpxchg { .. } => stored,
                            _ => uses_one,
                        };
                        changed |= taint(&mut tainted, *var, holds);
                    },
                    Expr::Call { result, .. } => changed |= taint(&mut tainted, *result, uses_one),
                    Expr::Jump { cont, arguments } if self.conts[*cont].kind != ContKind::Parameter => {
                        for (parameter, argument) in self.conts[*cont].parameters.iter().zip(arguments) {
                            let holds = is(&tainted, argument);
                            changed |= taint(&mut tainted, *parameter, holds);
                        }
                    },
                    _ => (),
                }
            }
        }
        tainted
    }

    /// Guarantees that a function calling itself in tail position runs in constant stack space,
    /// by turning each such call into a jump back to the start of the function. A loop relies on
    /// this since it is a local function which calls itself, as does a while loop since
    /// Std.Stream.(while) calls itself once per iteration.
    fn self_tail_calls_to_loops(&mut self) {
        if self.kind != DefinitionKind::Function {
            return;
        }
        // Most definitions never mention themselves
        let mut mentions_self = false;
        self.for_each_referenced_definition(|id| mentions_self |= id == self.id);
        if !mentions_self {
            return;
        }

        let mut lets = Lets::new(self);
        let resolver = Resolver { definition: self, lets: &lets };
        let reachable = self.reachable_exprs();
        let mut calls: Vec<(ExprId, Vec<Value>)> = reachable
            .iter()
            .filter_map(|expr| Some((*expr, self.self_tail_call_arguments(resolver, *expr)?)))
            .collect();
        if calls.is_empty() {
            return;
        }
        // As a loop, every iteration shares one copy of each stack slot, so a pointer to one
        // would refer to the next iteration's value instead of this one's
        let stack_pointers = self.stack_pointers(&reachable);
        let is_stack_pointer = |argument: &Value| matches!(argument, Value::Var(var) if stack_pointers[*var]);
        calls.retain(|(_, arguments)| !arguments.iter().any(is_stack_pointer));
        if calls.is_empty() {
            return;
        }

        // We only need slots for the parameters which are given a new value by some call
        let unchanged = |i: usize, argument: Value| {
            self.vars[self.parameters[i]].typ == Type::UNIT
                || resolver.resolve(argument) == Value::Var(self.parameters[i])
        };
        let changed: Vec<usize> = (0..self.parameters.len())
            .filter(|i| calls.iter().any(|(_, arguments)| !unchanged(*i, arguments[*i])))
            .collect();

        // The body becomes a loop which reads each changed parameter from its slot
        let slots: Vec<Var> = changed.iter().map(|_| self.new_var(Type::POINTER)).collect();
        let loaded: FxHashMap<Var, Var> = changed
            .iter()
            .map(|i| {
                let parameter = self.parameters[*i];
                (parameter, self.new_var(self.vars[parameter].typ))
            })
            .collect();
        let reachable = self.reachable_exprs();
        self.substitute_vars(&reachable, |var| loaded.get(&var).map(|loaded| Value::Var(*loaded)));

        let header = self.new_cont(ContKind::Loop, Vec::new());
        for (call, _) in calls {
            // Read again since any parameters among the arguments now refer to what the loop loads
            let Expr::Call { callee, arguments, .. } = &self.exprs[call] else { unreachable!() };
            let mut arguments = arguments.clone();
            if let Callee::Closure(closure) = callee {
                lets.update(self);
                let known = Resolver { definition: self, lets: &lets }.known_function(*closure);
                arguments.extend(known.and_then(|known| known.environment));
            }
            let mut stores = Vec::new();
            for (i, slot) in changed.iter().zip(&slots) {
                bind(self, &mut stores, Type::UNIT, Prim::Store { pointer: Value::Var(*slot), value: arguments[*i] });
            }
            let again = self.push(Expr::Jump { cont: header, arguments: Vec::new() });
            self.replace(call, stores, again);
        }

        let mut loads = Vec::new();
        for (i, slot) in changed.iter().zip(&slots) {
            let load = Prim::Unary(UnaryOp::Deref, Value::Var(*slot));
            loads.push(Binding::Let(loaded[&self.parameters[*i]], load));
        }
        self.conts[header].body = Some(self.prepend(loads, self.body));

        let mut entry = Vec::new();
        for (i, slot) in changed.iter().zip(&slots) {
            let value = Value::Var(self.parameters[*i]);
            entry.push(Binding::Let(*slot, Prim::StackAlloc { value, immutable: false }));
        }
        let start = self.push(Expr::Jump { cont: header, arguments: Vec::new() });
        let start = self.push(Expr::LetCont { conts: vec![header], rest: start });
        self.body = self.prepend(entry, start);
    }

    /// The stack slots whose address only flows into comparisons, loads and stores through it,
    /// unwinding to the caller, and jumps to continuations taking only that address whose
    /// parameter is used the same way. Nothing else can learn one, so an unwind target read from
    /// the marker is never one of these. A target unwound to the caller is only compared with the
    /// caller's own frames, which are never ours.
    fn private_slots(&self, reachable: &[ExprId]) -> VecMap<Var, bool> {
        let mut escapes = VecMap::filled(self.vars.len(), false);
        let mut aliases = Vec::new();
        for expr in reachable {
            let expr = &self.exprs[*expr];
            let mut harmless = match expr {
                Expr::Let { value: Prim::Binary(BinaryOp::EqInt, a, b), .. } => [Some(*a), Some(*b)],
                Expr::Let { value: Prim::Store { pointer, .. } | Prim::Unary(UnaryOp::Deref, pointer), .. } => {
                    [Some(*pointer), None]
                },
                Expr::Jump { cont, arguments } if self.takes_one_value(*cont) => {
                    if let Value::Var(var) = arguments[0] {
                        aliases.push((var, self.conts[*cont].parameters[0]));
                    }
                    [Some(arguments[0]), None]
                },
                Expr::Jump { cont: ContId::UNWIND, arguments } => [arguments.first().copied(), None],
                _ => [None, None],
            };
            expr.for_each_value(|value| {
                let Value::Var(var) = value else { return };
                match harmless.iter_mut().find(|use_| **use_ == Some(*value)) {
                    Some(use_) => *use_ = None,
                    None => escapes[*var] = true,
                }
            });
        }
        let mut changed = true;
        while changed {
            changed = false;
            for (from, to) in &aliases {
                if escapes[*to] && !escapes[*from] {
                    escapes[*from] = true;
                    changed = true;
                }
            }
        }

        let mut private = VecMap::filled(self.vars.len(), false);
        for expr in reachable {
            if let Expr::Let { var, value: Prim::StackAllocUninit(_), .. } = &self.exprs[*expr] {
                private[*var] = !escapes[*var];
            }
        }
        private
    }

    /// True if this is a local continuation with a single parameter
    fn takes_one_value(&self, cont: ContId) -> bool {
        let cont = &self.conts[cont];
        cont.kind != ContKind::Parameter && cont.parameters.len() == 1
    }

    /// A handle catches an exit by comparing the frame unwound to with its own. Lowering
    /// handlers leaves that comparison in place even when no call can unwind to the frame any
    /// more. This folds such comparisons when nothing else holds a pointer to the frame, since
    /// a target read from the marker is then never that frame. Doing so shortens the path from
    /// each call to what it drops, and often leaves nothing there but unwinding further, which
    /// needs a cheaper check or none. Returns true if anything was folded.
    pub(crate) fn fold_frame_tests(&mut self) -> bool {
        let reachable = self.reachable_exprs();
        let private = self.private_slots(&reachable);
        if !private.values().any(|private| *private) {
            return false;
        }

        let mut owner: VecMap<Var, Option<ContId>> = VecMap::filled(self.vars.len(), None);
        for (cont, data) in self.conts.iter() {
            if data.body.is_some() && self.takes_one_value(cont) {
                owner[data.parameters[0]] = Some(cont);
            }
        }

        let mut reaching = VecMap::filled(self.conts.len(), Reaching::default());
        let mut passed_on = Vec::new();
        for expr in &reachable {
            match &self.exprs[*expr] {
                Expr::Call { unwind: Some(cont), .. } => reaching[*cont].other = true,
                Expr::Jump { cont, arguments } if self.takes_one_value(*cont) => match arguments[0] {
                    Value::Var(var) if private[var] => {
                        if !reaching[*cont].slots.contains(&var) {
                            reaching[*cont].slots.push(var);
                        }
                    },
                    Value::Var(var) if owner[var].is_some() => passed_on.push((owner[var].unwrap(), *cont)),
                    _ => reaching[*cont].other = true,
                },
                _ => (),
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for (from, to) in &passed_on {
                let from = reaching[*from].clone();
                let to = &mut reaching[*to];
                changed |= from.other && !to.other;
                to.other |= from.other;
                for slot in from.slots {
                    if !to.slots.contains(&slot) {
                        to.slots.push(slot);
                        changed = true;
                    }
                }
            }
        }

        let mut known: VecMap<Var, Option<Value>> = VecMap::filled(self.vars.len(), None);
        let mut any_known = false;
        for expr in &reachable {
            let Expr::Let { var, value: Prim::Binary(BinaryOp::EqInt, Value::Var(a), Value::Var(b)), .. } =
                &self.exprs[*expr]
            else {
                continue;
            };
            let outcome = match (private[*a], private[*b]) {
                (true, true) => Some(a == b),
                (false, false) => None,
                (a_is_slot, _) => {
                    let (value, slot) = if a_is_slot { (*b, *a) } else { (*a, *b) };
                    owner[value].and_then(|cont| {
                        let reaching = &reaching[cont];
                        if !reaching.slots.contains(&slot) {
                            Some(false)
                        } else {
                            (!reaching.other && reaching.slots == [slot]).then_some(true)
                        }
                    })
                },
            };
            if let Some(outcome) = outcome {
                known[*var] = Some(Value::Bool(outcome));
                any_known = true;
            }
        }
        if any_known {
            self.substitute_vars(&reachable, |var| known[var]);
        }
        any_known
    }

    /// True if this definition takes evidence as its last parameter
    pub(crate) fn takes_evidence(&self) -> bool {
        takes_evidence(&self.typ)
    }

    /// True if the call may unwind, which a callee given evidence only does through a capability
    fn can_unwind(&self, call: ExprId, unwinds_without_evidence: &FxHashSet<DefinitionId>) -> bool {
        let Expr::Call { callee, arguments, .. } = &self.exprs[call] else { return false };
        let is_capability = |argument: &Value| self.local_type(argument).is_some_and(|typ| typ.holds_capabilities());
        self.callee_unwinds_without_evidence(callee, unwinds_without_evidence) || arguments.iter().any(is_capability)
    }

    /// True if the callee may unwind without evidence, as a resume or the case of a handler may
    fn callee_unwinds_without_evidence(
        &self, callee: &Callee, unwinds_without_evidence: &FxHashSet<DefinitionId>,
    ) -> bool {
        match callee {
            Callee::Resume => true,
            Callee::Function(Value::Definition(id)) | Callee::Closure(Value::Definition(id)) => {
                unwinds_without_evidence.contains(id)
            },
            Callee::Function(function) | Callee::Closure(function) => {
                !self.local_type(function).is_some_and(|typ| takes_evidence(&typ))
            },
        }
    }

    /// Lowers unwinding into marker checks, returning this definition's resume copy if it has one
    pub(super) fn lower_unwind(
        &mut self, unwinds_without_evidence: &FxHashSet<DefinitionId>,
        suspending: Option<&(DefinitionTypes, Suspending)>,
    ) -> Option<Definition> {
        // Checked over what was reachable before dropping edges, which includes all that still is
        let (mut any_unwinds, mut changed) = self.drop_unwind_edges(unwinds_without_evidence);
        let (mut resume, mut saves) = (None, Saves::default());
        if let Some((types, suspending)) = suspending {
            if self.check_suspensions(suspending) {
                (any_unwinds, changed) = (true, true);
            }
            // Also gives each tail call which may suspend somewhere to unwind to
            if self.stabilize_slots(types, suspending) {
                (any_unwinds, changed) = (true, true);
            }
            if let Some((mut copy, own, resumed)) = self.split_at_suspensions(types, suspending) {
                copy.lower_unwind_checks(&resumed);
                copy.remove_unused_bindings();
                copy.compact();
                (resume, saves) = (Some(copy), own);
            }
        }
        if any_unwinds {
            self.lower_unwind_checks(&saves);
        }
        if any_unwinds || changed {
            self.remove_unused_bindings();
            self.compact();
        }
        resume
    }

    /// Drops unneeded unwind edges, returning whether anything still unwinds and whether this changed
    fn drop_unwind_edges(&mut self, unwinds_without_evidence: &FxHashSet<DefinitionId>) -> (bool, bool) {
        // Lowering handlers has made tail calls of some calls which were not when they were built
        let mut any_unwinds = false;
        let mut dropped_edges = false;
        for expr in self.reachable_exprs() {
            if (!self.can_unwind(expr, unwinds_without_evidence) || self.needs_no_check(expr))
                && let Expr::Call { unwind: unwind @ Some(_), .. } = &mut self.exprs[expr]
            {
                *unwind = None;
                dropped_edges = true;
            }
            any_unwinds |= matches!(
                &self.exprs[expr],
                Expr::Call { unwind: Some(_), .. } | Expr::Jump { cont: ContId::UNWIND, .. }
            );
        }
        (any_unwinds, dropped_edges)
    }

    /// Lowers what still unwinds into marker checks, running `saves` for calls which suspend
    fn lower_unwind_checks(&mut self, saves: &Saves) {
        let return_type = match self.typ.kind() {
            TypeKind::Function(function) if self.kind == DefinitionKind::Function => function.return_type,
            _ => {
                assert!(self.is_global(), "only a function or a global can unwind, not {}", self.name);
                // A global is pure since its own handlers catch everything it performs
                for expr in self.reachable_exprs() {
                    if matches!(self.exprs[expr], Expr::Jump { cont: ContId::UNWIND, .. }) {
                        self.exprs[expr] = Expr::Unreachable;
                    }
                }
                self.typ
            },
        };
        let reachable = self.reachable_exprs();

        let mut entry = Vec::new();
        let marker = bind(self, &mut entry, Type::POINTER, Prim::UnwindMarker);
        let none = null_pointer(self, &mut entry);
        let suspending = suspending(self, &mut entry);

        // Calls are lowered first because a call may unwind to [ContId::UNWIND] itself, which adds
        // a jump for the second pass to lower
        for expr in reachable {
            let Expr::Call { unwind: unwind @ Some(_), rest, .. } = &mut self.exprs[expr] else { continue };
            let (unwind, after) = (unwind.take().unwrap(), *rest);
            let mut check = Vec::new();
            let target = bind(self, &mut check, Type::POINTER, Prim::Unary(UnaryOp::Deref, marker));
            let returned = is_null(self, &mut check, target);

            // Where all there is to do is unwind further, the marker is left set for our caller
            let mut leave = Vec::new();
            let unwound = if self.only_unwinds(unwind) {
                let returned = undefined(self, &mut leave, return_type);
                self.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![returned] })
            } else {
                bind(self, &mut leave, Type::UNIT, Prim::Store { pointer: marker, value: none });
                self.push(Expr::Jump { cont: unwind, arguments: vec![target] })
            };
            let mut unwound = self.prepend(leave, unwound);
            if let Some(save) = saves.get(expr) {
                let mut test = Vec::new();
                let suspended = pointers_equal(self, &mut test, target, suspending);
                let branch = self.push(Expr::If { condition: suspended, then: save, else_: unwound });
                unwound = self.prepend(test, branch);
            }

            let branch = self.push(Expr::If { condition: returned, then: after, else_: unwound });
            let checked = self.prepend(check, branch);
            let Expr::Call { rest, .. } = &mut self.exprs[expr] else { unreachable!() };
            *rest = checked;
        }
        for expr in self.reachable_exprs() {
            let Expr::Jump { cont: ContId::UNWIND, arguments } = &self.exprs[expr] else { continue };
            let mut unwind = Vec::new();
            bind(self, &mut unwind, Type::UNIT, Prim::Store { pointer: marker, value: arguments[0] });
            // Nothing reads what an unwinding function returns
            let returned = undefined(self, &mut unwind, return_type);
            let done = self.returning(unwind, returned);
            self.splice(expr, done);
        }
        self.body = self.prepend(entry, self.body);
    }
}

/// True if a function of the given type takes evidence as its last parameter
fn takes_evidence(typ: &Type) -> bool {
    match typ.kind() {
        TypeKind::Function(function) => {
            function.parameters.last().is_some_and(|last| matches!(last.kind(), TypeKind::Evidence(_)))
        },
        _ => false,
    }
}
