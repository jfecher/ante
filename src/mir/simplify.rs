//! The reductions run on a definition after inlining into it

use rustc_hash::{FxHashMap, FxHashSet};

use crate::vecmap::VecMap;

use super::{
    ContId, ContKind, Definition, Expr, ExprId, Prim, Type, UnaryOp, Value, Var,
    resolve::{KnownSlot, Lets, Resolver},
    types::evidence,
};

impl Definition {
    /// Cleans up after inlining. What is now known statically is used directly, continuations
    /// which only pass control on are removed, and so is whatever is left unused.
    pub(crate) fn simplify(&mut self) {
        let mut reachable = self.reachable_exprs();
        self.fold_known_values(&reachable);
        if self.fold_constant_branches(&reachable) {
            reachable = self.reachable_exprs();
        }
        if self.simplify_conts(&reachable) {
            reachable = self.reachable_exprs();
        }
        if self.shortcut_local_exits(&reachable) {
            reachable = self.reachable_exprs();
        }
        // Removing a handle leaves its exit with a single jump to it
        if self.remove_unused_bindings_in(reachable) {
            let reachable = self.reachable_exprs();
            self.simplify_conts(&reachable);
        }
        self.compact();
    }

    /// Replaces each branch on a constant among the given expressions with the branch it always
    /// takes. Returns true if any was replaced.
    fn fold_constant_branches(&mut self, exprs: &[ExprId]) -> bool {
        let mut changed = false;
        for expr in exprs {
            let taken = match &self.exprs[*expr] {
                Expr::If { condition: Value::Bool(condition), then, else_ } => {
                    if *condition {
                        *then
                    } else {
                        *else_
                    }
                },
                Expr::Switch { value, cases, default } => {
                    let tag = match value {
                        Value::Integer(constant) if !constant.kind().is_signed() => constant.as_u64(),
                        Value::Char(char) => *char as u8 as u64,
                        _ => continue,
                    };
                    cases.iter().find(|(case, _)| *case == tag).map_or(*default, |(_, body)| *body)
                },
                _ => continue,
            };
            self.splice(*expr, taken);
            changed = true;
        }
        changed
    }

    /// Removes the continuations inlining leaves behind, given every reachable expression.
    /// - A continuation which only passes its parameters on to another is replaced by that one
    /// - A continuation jumped to from a single place is moved there, with the jump's arguments
    ///   in place of its parameters
    /// - A continuation nothing jumps to is no longer defined
    ///
    /// Returns false if what is reachable is unchanged.
    fn simplify_conts(&mut self, reachable: &[ExprId]) -> bool {
        let forwards = self.forwarding_conts(reachable);
        let any_forwards = forwards.iter().any(|(_, target)| target.is_some());
        let resolve = |start: ContId| {
            let mut cont = start;
            while let Some(target) = forwards[cont] {
                cont = target;
                // Continuations forwarding to each other in a cycle lead nowhere else
                if cont == start {
                    break;
                }
            }
            cont
        };

        // A forwarder nothing jumps to any more is no place to jump from either
        let dead_jumps: FxHashSet<ExprId> = forwards
            .iter()
            .filter(|(forwarder, target)| target.is_some() && resolve(*forwarder) != *forwarder)
            .filter_map(|(forwarder, _)| self.conts[forwarder].body)
            .collect();

        // Where each continuation is jumped to from, once every jump skips the forwarders
        let mut sites = VecMap::filled(self.conts.len(), Sites::None);
        for expr in reachable {
            match &mut self.exprs[*expr] {
                Expr::Jump { cont, .. } => {
                    *cont = resolve(*cont);
                    if !dead_jumps.contains(expr) {
                        sites[*cont].add(*expr);
                    }
                },
                // These continuations have other uses to come, or aren't jumped to directly
                Expr::Handle { landing, further, exit, .. } => {
                    *further = resolve(*further);
                    sites[*exit] = Sites::Many;
                    sites[*landing] = Sites::Many;
                    sites[*further] = Sites::Many;
                },
                Expr::Call { unwind: Some(unwind), .. } => {
                    *unwind = resolve(*unwind);
                    sites[*unwind] = Sites::Many;
                },
                _ => (),
            }
        }

        // A parameter of a continuation which was moved is the argument it was jumped to with
        let mut substitutions: VecMap<Var, Option<Value>> = VecMap::filled(self.vars.len(), None);
        let mut any_moved = false;
        // An expression which was moved is found at the jump which replaced it
        let mut new_position: FxHashMap<ExprId, ExprId> = FxHashMap::default();
        for index in 0..self.conts.len() {
            let cont = ContId::from(index);
            let Sites::One(mut site) = sites[cont] else { continue };
            let data = &self.conts[cont];
            let Some(body) = data.body else { continue };
            if data.kind == ContKind::Loop {
                continue;
            }
            while let Some(position) = new_position.get(&site) {
                site = *position;
            }
            let Expr::Jump { arguments, .. } = &self.exprs[site] else { unreachable!() };
            if arguments.len() != data.parameters.len() {
                continue;
            }
            for (parameter, argument) in data.parameters.iter().zip(arguments) {
                substitutions[*parameter] = Some(*argument);
            }
            self.splice(site, body);
            new_position.insert(body, site);
            sites[cont] = Sites::None;
            any_moved = true;
        }

        for expr in reachable {
            if let Expr::LetCont { conts, .. } = &mut self.exprs[*expr] {
                conts.retain(|cont| sites[*cont] != Sites::None);
            }
        }
        if any_moved {
            self.substitute_vars(reachable, |var| substitutions[var]);
        }
        any_forwards || any_moved
    }

    /// Where each continuation which only jumps on with its own parameters jumps to
    fn forwarding_conts(&self, reachable: &[ExprId]) -> VecMap<ContId, Option<ContId>> {
        // The body of a handle has to keep finishing at its exit and unwinding to its landing,
        // which is how lowering the handle finds where it does
        let mut kept = VecMap::filled(self.conts.len(), false);
        for expr in reachable {
            if let Expr::Handle { landing, exit, .. } = &self.exprs[*expr] {
                kept[*landing] = true;
                kept[*exit] = true;
            }
        }

        let mut forwards = VecMap::filled(self.conts.len(), None);
        for (cont, data) in self.conts.iter() {
            if data.kind != ContKind::Loop
                && !kept[cont]
                && let Some(body) = data.body
                && let Expr::Jump { cont: target, arguments } = &self.exprs[body]
                && *target != cont
                && arguments.len() == data.parameters.len()
                && arguments
                    .iter()
                    .zip(&data.parameters)
                    .all(|(argument, parameter)| *argument == Value::Var(*parameter))
            {
                forwards[cont] = Some(*target);
            }
        }
        forwards
    }
}

/// The expressions jumping to a continuation
#[derive(Clone, Copy, PartialEq)]
enum Sites {
    None,
    One(ExprId),
    Many,
}

impl Sites {
    fn add(&mut self, site: ExprId) {
        *self = match self {
            Sites::None => Sites::One(site),
            _ => Sites::Many,
        };
    }
}

impl Definition {
    /// An inlined case which exits stores its result in the frame of its handle and unwinds
    /// to it. If nothing in between has anything to drop, that is a jump straight to the landing
    /// of the handle, which would only read the result back and jump to its exit. Jump there
    /// directly instead.
    ///
    /// Returns true if any jump was changed.
    fn shortcut_local_exits(&mut self, reachable: &[ExprId]) -> bool {
        let handles: Vec<(Value, ContId, ContId, ExprId)> = reachable
            .iter()
            .filter_map(|expr| match &self.exprs[*expr] {
                Expr::Handle { frame, landing, body, exit, .. } => Some((*frame, *landing, *exit, *body)),
                _ => None,
            })
            .collect();

        let mut changed = false;
        for (frame, landing, exit, body) in handles {
            for expr in self.exprs_within(body) {
                if let Expr::Let { value: Prim::Store { pointer, value }, rest, .. } = &self.exprs[expr]
                    && *pointer == frame
                    && matches!(&self.exprs[*rest], Expr::Jump { cont, arguments } if *cont == landing && *arguments == [frame])
                {
                    self.exprs[expr] = Expr::Jump { cont: exit, arguments: vec![*value] };
                    changed = true;
                }
            }
        }
        changed
    }

    /// Replaces each use of a variable which is statically known to be another value with that
    /// value, and makes each evidence lookup read from the innermost evidence known to hold its
    /// slot. Evidence built to pass a capability along is often only used to read another
    /// capability back out of it, and is unused after this.
    fn fold_known_values(&mut self, reachable: &[ExprId]) {
        let lets = Lets::new(self);
        let resolver = Resolver { definition: self, lets: &lets };
        let mut known: VecMap<Var, Option<Value>> = VecMap::filled(self.vars.len(), None);
        let mut any_known = false;
        let mut lookups = Vec::new();
        for expr in reachable {
            let Expr::Let { var, value, .. } = &self.exprs[*expr] else { continue };
            let this = Value::Var(*var);
            let resolved = resolver.resolve(this);
            if resolved != this {
                known[*var] = Some(resolved);
                any_known = true;
            } else if let Prim::LookupEvidence { evidence, key, prefix } = value
                && let KnownSlot::In(source, ahead) =
                    resolver.known_slot(*evidence, key.effect, evidence::entries(prefix), 0)
                && source != *evidence
            {
                let prefix = Type::canonical_evidence(ahead);
                lookups.push((*expr, Prim::LookupEvidence { evidence: source, key: key.clone(), prefix }));
            }
        }

        for (expr, lookup) in lookups {
            if let Expr::Let { value, .. } = &mut self.exprs[expr] {
                *value = lookup;
            }
        }
        if !any_known {
            return;
        }
        // A binding whose value is known is only another name for that value. This matters for
        // reads of immutable slots, since a read left alone keeps the slot and all it holds alive.
        for expr in reachable {
            if let Expr::Let { var, value, .. } = &mut self.exprs[*expr]
                && let Some(resolved) = known[*var]
            {
                *value = Prim::Unary(UnaryOp::Transmute, resolved);
            }
        }
        self.substitute_vars(reachable, |var| known[var]);
    }

    /// Removes each binding without side effects whose variable is unused, and each handle
    /// whose capability is unused. Nothing can perform the operations of such a handle, so only
    /// its body is left. Returns true if a handle was removed.
    pub(crate) fn remove_unused_bindings(&mut self) -> bool {
        self.remove_unused_bindings_in(self.reachable_exprs())
    }

    /// Removes each binding of a value nothing uses, given every reachable expression
    fn remove_unused_bindings_in(&mut self, reachable: Vec<ExprId>) -> bool {
        let mut uses = self.use_counts(&reachable);

        // Every use of a variable comes after its binding, so going backward we know whether a
        // binding is unused by the time we reach it, including when its only uses were in
        // bindings we just removed
        let mut removed_handle = false;
        for expr in reachable.into_iter().rev() {
            let is_unused = |var: &Var| uses[*var] == 0;
            let replacement = match &self.exprs[expr] {
                Expr::Let { var, value, rest } if value.is_pure() && is_unused(var) => *rest,
                Expr::Handle { capability, body, .. } if is_unused(capability) => {
                    removed_handle = true;
                    *body
                },
                _ => continue,
            };
            self.exprs[expr].for_each_value(|value| {
                if let Value::Var(var) = value {
                    uses[*var] -= 1;
                }
            });
            self.splice(expr, replacement);
        }
        removed_handle
    }
}
