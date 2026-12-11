//! Makes the operations of a handle jumps where its body can be seen performing them.
//!
//! This applies to each [Expr::Handle] whose cases never use resume outside of tail position.
//! 1. The call of its body is inlined, so the body is part of the handle expression.
//! 2. Calls within it which are passed the capability are inlined as well, until the
//!    operations are performed where we can see them, as a closure call of a capability field.
//! 3. Each such call is replaced with a copy of the case for that operation. Resuming is then a
//!    jump to the code after the call, and exiting a jump to the end of the handle.
//!
//! Nothing here is specific to handlers beyond finding what to inline. A handler case is
//! inlined like any function, with its two continuations as the places to jump to.
//!
//! A handle whose capability ends up unused is removed, leaving only its body. Otherwise the
//! remaining uses are served by a capability built at runtime.
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{mir::types::evidence, vecmap::VecMap};

use super::{
    Callee, ContId, ContKind, Definition, DefinitionId, Expr, ExprId, Prim, Program, UnaryOp, Value, Var,
    handlers::Cases,
    inline::{Environment, Inlinee, Summaries, SummaryCache, Targets, handle_bodies},
    resolve::{Lets, Resolver},
};

/// Maximum number of calls inlined per handle to make its operations local
const MAX_INLINES_PER_HANDLE: usize = 64;

/// Callees with more instructions than this are not inlined to make operations local
const MAX_CALLEE_SIZE: usize = 400;

/// The most expressions inlining for one handle may add to its definition
const MAX_HANDLE_GROWTH: usize = 16000;

/// Stop inlining in a definition once it has grown past this many expressions
const MAX_DEFINITION_SIZE: usize = 128000;

/// Maximum number of times each handle of a definition is visited
const MAX_ROUNDS: usize = 4;

impl Program {
    /// Definitions which may call themselves are passed in since they are never inlined
    pub(crate) fn inline_local_handlers(&mut self, cases: &Cases, recursive: &FxHashSet<DefinitionId>) {
        if cases.is_empty() {
            return;
        }

        let candidates = self.definitions_with_handles();

        // Callees go first so that each definition inlines what is left of the others after
        // this pass. Definitions of the same depth cannot refer to each other since a definition
        // which may call itself is never inlined, so they are independent of one another.
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
        let mut depths = FxHashMap::default();
        let mut levels: std::collections::BTreeMap<u32, Vec<DefinitionId>> = Default::default();
        for id in candidates {
            levels.entry(self.depth(id, recursive, &mut depths)).or_default().push(id);
        }
        let mut cache = SummaryCache::new(self);
        for level in levels.into_values() {
            let summaries = cache.of(self);
            let inlined: Vec<Definition> = level
                .par_iter()
                .filter_map(|id| {
                    let mut definition = self.definitions[id].clone();
                    self.inline_handlers_in(&summaries, &mut definition, cases, recursive).then_some(definition)
                })
                .collect();
            cache.invalidate(inlined.iter().map(|definition| definition.id));
            for definition in inlined {
                self.definitions.insert(definition.id, definition);
            }
        }
    }

    /// The length of the longest chain of definitions which this one refers to and may inline
    fn depth(
        &self, id: DefinitionId, recursive: &FxHashSet<DefinitionId>, depths: &mut FxHashMap<DefinitionId, u32>,
    ) -> u32 {
        if let Some(depth) = depths.get(&id) {
            return *depth;
        }
        let mut referenced = Vec::new();
        if let Some(definition) = self.definitions.get(&id) {
            definition.for_each_referenced_definition(|other| {
                if other != id && !recursive.contains(&other) {
                    referenced.push(other);
                }
            });
        }
        let depth = referenced.into_iter().map(|other| self.depth(other, recursive, depths) + 1).max().unwrap_or(0);
        depths.insert(id, depth);
        depth
    }

    /// Returns true if anything was inlined
    fn inline_handlers_in(
        &self, summaries: &Summaries, definition: &mut Definition, cases: &Cases, recursive: &FxHashSet<DefinitionId>,
    ) -> bool {
        let mut lets = Lets::new(definition);
        let mut changed = false;

        // Inlining the body of a nested handle can reveal operations of an enclosing one. The
        // handles we start with are visited innermost first, which covers that. But inlining
        // also copies the handle expressions of what it inlines, and those are only visited
        // after the ones enclosing them, which then need another look.
        for _ in 0..MAX_ROUNDS {
            let mut visited = FxHashSet::default();
            let mut copies_changed = false;
            let mut is_first_sweep = true;

            while definition.exprs.len() < MAX_DEFINITION_SIZE {
                let is_new_handle =
                    |expr: &ExprId| matches!(definition.exprs[*expr], Expr::Handle { .. }) && !visited.contains(expr);
                let handles: Vec<ExprId> = definition.reachable_exprs().into_iter().filter(is_new_handle).collect();
                if handles.is_empty() {
                    break;
                }
                for handle in handles.into_iter().rev() {
                    visited.insert(handle);
                    if definition.exprs.len() < MAX_DEFINITION_SIZE
                        && self.inline_handler(summaries, definition, &mut lets, handle, cases, recursive)
                    {
                        changed = true;
                        copies_changed |= !is_first_sweep;
                    }
                }
                is_first_sweep = false;
            }
            if !copies_changed {
                break;
            }
        }

        if changed {
            definition.simplify();
        }
        changed
    }

    /// Returns true if anything was inlined
    fn inline_handler(
        &self, summaries: &Summaries, definition: &mut Definition, lets: &mut Lets, handle: ExprId, cases: &Cases,
        recursive: &FxHashSet<DefinitionId>,
    ) -> bool {
        let Expr::Handle { capability, frame, cases: handle_cases, body, exit, .. } = definition.exprs[handle].clone()
        else {
            unreachable!()
        };

        // Every case must be known and never use resume outside of tail position
        let resolver = Resolver { definition, lets };
        let mut inlinees = Vec::new();
        for case in &handle_cases {
            let Some(known) = resolver.known_function(case.handler) else { return false };
            let Some(callee) = self.definitions.get(&known.id) else { return false };
            let Some(summary) = summaries.get(known.id) else { return false };
            if !cases.get(known.id).is_some_and(|case| case.is_inlinable()) {
                return false;
            }
            let environment = known.environment.map(Environment::Value);
            inlinees.push(Inlinee { callee, summary, generics: known.generics, environment });
        }

        let start_size = definition.exprs.len();
        let mut changed = false;

        // 1. The body is still the call the handle was built with, which is
        //    `result = body(capability, ..); jump exit(result)`
        if let Expr::Call {
            result,
            callee: Callee::Function(function) | Callee::Closure(function),
            arguments,
            unwind,
            rest,
            ..
        } = definition.exprs[body].clone()
            && definition.passes_to(rest, result, exit)
            && let Some(inlinee) = self.inlinee(summaries, definition, lets, function, arguments.len())
            && !recursive.contains(&inlinee.callee.id)
        {
            self.inline_at(definition, body, &inlinee, arguments, Targets { return_to: exit, unwind, exit_to: None });
            lets.update(definition);
            changed = true;
        }

        // 2. and 3. Each pass inlines every call it finds, then looks again at what that revealed
        let mut inlines = 0;
        while definition.exprs.len() < start_size + MAX_HANDLE_GROWTH {
            let region = definition.exprs_within(body);
            let resolver = Resolver { definition, lets };
            let carriers = Carriers::new(resolver, capability, &region);

            // The body of a nested handle is only inlined when that handle is visited, since
            // it may need its body to stay a call
            let nested_bodies = handle_bodies(region.iter().map(|expr| &definition.exprs[*expr]));

            let mut sites = Vec::new();
            for expr in region {
                if nested_bodies.contains(&expr) {
                    continue;
                }
                let Expr::Call { callee: Callee::Function(function) | Callee::Closure(function), arguments, .. } =
                    &definition.exprs[expr]
                else {
                    continue;
                };
                let arguments_carry = arguments.iter().any(|argument| carriers.carries(resolver, *argument));

                // An operation is performed where we can see it, so inline its case
                if let Some(operation) = carriers.local_operation(resolver, *function) {
                    let Some(case) = inlinees.get(operation) else { continue };
                    if !arguments_carry && case.callee.accepts_arguments(arguments.len(), case.environment.is_some()) {
                        sites.push((expr, Site::Operation(operation)));
                    }
                    continue;
                }

                // Inline a call which is passed the capability to see what it does with it
                if (arguments_carry || carriers.carries(resolver, *function)) && inlines < MAX_INLINES_PER_HANDLE {
                    let Some(inlinee) = self.inlinee(summaries, definition, lets, *function, arguments.len()) else {
                        continue;
                    };
                    if recursive.contains(&inlinee.callee.id) || inlinee.summary.size > MAX_CALLEE_SIZE {
                        continue;
                    }
                    inlines += 1;
                    sites.push((expr, Site::Call(inlinee)));
                }
            }
            if sites.is_empty() {
                break;
            }

            for (expr, site) in sites {
                if definition.exprs.len() >= start_size + MAX_HANDLE_GROWTH {
                    break;
                }
                match site {
                    Site::Operation(operation) => {
                        self.inline_operation(definition, expr, &inlinees[operation], frame, exit)
                    },
                    Site::Call(inlinee) => definition.inline_call(self, expr, &inlinee),
                }
            }
            lets.update(definition);
            changed = true;
        }
        changed
    }

    /// Replaces a call of an operation with the body of its case. Resuming continues after the
    /// call and exiting jumps to the end of the handle, which finds the result in its frame.
    fn inline_operation(&self, definition: &mut Definition, at: ExprId, case: &Inlinee, frame: Value, exit: ContId) {
        let Expr::Call { result, arguments, unwind, rest, .. } = definition.exprs[at].clone() else { unreachable!() };
        let resumed = definition.new_cont(ContKind::Join, vec![result]);
        definition.conts[resumed].body = Some(rest);

        // Exiting unwinds from here to the handle, which finds the result in its frame.
        // Without anywhere to unwind to there is nothing in between to unwind.
        let exited = unwind.map(|unwind| {
            let result_type = definition.parameter_type(exit);
            let exit_value = definition.new_var(result_type);
            let exited = definition.new_cont(ContKind::Join, vec![exit_value]);
            definition.conts[exited].body = Some(definition.exit_through(frame, Value::Var(exit_value), unwind));
            exited
        });
        let targets = Targets { return_to: resumed, unwind, exit_to: Some(exited.unwrap_or(exit)) };
        self.inline_at(definition, at, case, arguments, targets);
        definition.wrap_in_conts(at, std::iter::once(resumed).chain(exited).collect());
    }
}

/// A call to inline while making the operations of a handle local
enum Site<'a> {
    /// A call of the operation with this index
    Operation(usize),
    Call(Inlinee<'a>),
}

/// The variables holding the capability of a handle, or holding evidence, a tuple or a closure
/// which holds it in turn
struct Carriers {
    capability: Var,
    /// Indexed by variable
    carriers: VecMap<Var, bool>,
}

impl Carriers {
    fn new(resolver: Resolver, capability: Var, region: &[ExprId]) -> Self {
        let mut this = Carriers { capability, carriers: VecMap::filled(resolver.definition.vars.len(), false) };
        this.carriers[capability] = true;
        // Each binding in the region comes after those it uses, so one pass finds them all
        for expr in region {
            if let Expr::Let { var, value, .. } = &resolver.definition.exprs[*expr]
                && !this.carriers[*var]
                && this.binding_carries(resolver, *var, value)
            {
                this.carriers[*var] = true;
            }
        }
        debug_assert!(
            !region.iter().any(|expr| matches!(&resolver.definition.exprs[*expr], Expr::Let { var, value, .. }
                if !this.carriers[*var] && this.binding_carries(resolver, *var, value))),
            "a binding in `{}` comes before one it uses",
            resolver.definition.name
        );
        this
    }

    fn binding_carries(&self, resolver: Resolver, var: Var, value: &Prim) -> bool {
        match value {
            Prim::Unary(UnaryOp::Transmute, value) | Prim::StackAlloc { value, .. } => self.carries(resolver, *value),
            // A projection carries the capability only if what it projects out does
            Prim::IndexTuple { tuple: operand, .. }
            | Prim::LookupEvidence { evidence: operand, .. }
            | Prim::Unary(UnaryOp::Deref, operand) => {
                let resolved = resolver.resolve(Value::Var(var));
                self.carries(resolver, if resolved != Value::Var(var) { resolved } else { *operand })
            },
            // The evidence for a row generic never includes any capabilities passed alongside it
            Prim::RestEvidence { evidence, prefix } if resolver.definition.vars[var].typ.is_single_rest() => {
                self.carries(resolver, resolver.rest_source(*evidence, evidence::entries(prefix)))
            },
            Prim::RestEvidence { evidence, .. } => self.carries(resolver, *evidence),
            Prim::MakeTuple(_) | Prim::MakeEvidence(_) | Prim::PackClosure { .. } => {
                let mut found = false;
                value.for_each_value(|value| found |= self.carries(resolver, *value));
                found
            },
            _ => false,
        }
    }

    fn carries(&self, resolver: Resolver, value: Value) -> bool {
        matches!(resolver.resolve(value), Value::Var(var) if self.carriers[var])
    }

    /// If the function is an operation of the capability, returns the operation's index
    fn local_operation(&self, resolver: Resolver, function: Value) -> Option<usize> {
        let (_, Prim::IndexTuple { tuple, index }) = resolver.prim(resolver.resolve(function))? else { return None };
        (resolver.resolve(*tuple) == Value::Var(self.capability)).then_some(*index as usize)
    }
}
