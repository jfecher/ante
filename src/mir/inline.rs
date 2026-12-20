//! Copies the body of one definition into another in place of a call to it
use std::sync::{Arc, OnceLock};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{iterator_extensions::mapvec, vecmap::VecMap};

use super::{
    Callee, Cont, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, ExprId, GenericBindings, Prim,
    Program, Type, TypeKind, UnaryOp, Value, Var,
    edit::Binding,
    resolve::{ConstantEnvironment, ConstantField, Lets, Resolver},
};

/// Where each continuation given to an inlined definition leads
#[derive(Clone, Copy)]
pub(super) struct Targets {
    pub(super) return_to: ContId,
    /// Where the call being replaced unwinds to. This is None if the call cannot unwind, or if
    /// it is a tail call, which unwinds the way we do.
    pub(super) unwind: Option<ContId>,
    /// Only for a handler case
    pub(super) exit_to: Option<ContId>,
}

/// The body of each handle among the given expressions
pub(super) fn handle_bodies<'a>(exprs: impl IntoIterator<Item = &'a Expr>) -> FxHashSet<ExprId> {
    let body = |expr: &Expr| match expr {
        Expr::Handle { body, .. } => Some(*body),
        _ => None,
    };
    exprs.into_iter().filter_map(body).collect()
}

/// A function to inline in place of a call
pub(super) struct Inlinee<'a> {
    pub(super) callee: &'a Definition,
    pub(super) summary: &'a Summary,
    pub(super) generics: Option<Arc<GenericBindings>>,
    pub(super) environment: Option<Environment>,
}

pub(super) enum Environment {
    Value(Value),
    /// A constant transmuted to the environment's type
    Transmuted(Value, Type),
}

/// What inlining needs to know of a definition it may copy, found once however many calls of the
/// definition are looked at
pub(super) struct Summary {
    /// Each expression control can reach, with every one ahead of those using what it binds
    reachable: Vec<ExprId>,

    pub(super) lets: Lets,

    /// The number of bindings and calls, not counting what only runs while unwinding. Such code
    /// is rarely run and says little about the cost of inlining the definition.
    pub(super) size: usize,

    /// The size including what only runs while unwinding
    full_size: usize,

    /// True if this is a few instructions with no control flow
    is_small: bool,

    pub(super) has_handle: bool,

    /// True if this is a function whose body makes sense outside of it. Bare references to
    /// generic definitions are made explicit when inlining, which requires the definition to
    /// have generics of its own to substitute, and it cannot refer to itself.
    can_inline: bool,

    /// The size of the arena summarized, which a changed definition has outgrown
    #[cfg(debug_assertions)]
    expr_count: usize,
}

/// The [Summary] of each definition of a program, kept across rounds of inlining. A summary only
/// depends on its own definition, so only those which change need to be summarized again.
pub(super) struct SummaryCache {
    summaries: FxHashMap<DefinitionId, OnceLock<Summary>>,
}

impl SummaryCache {
    pub(super) fn new(program: &Program) -> Self {
        Self { summaries: program.definitions.keys().map(|id| (*id, OnceLock::new())).collect() }
    }

    /// Forgets the summaries of the changed definitions
    pub(super) fn invalidate(&mut self, changed: impl IntoIterator<Item = DefinitionId>) {
        for id in changed {
            self.summaries.insert(id, OnceLock::new());
        }
    }

    /// The summaries of a program which has not changed since the cache was last invalidated
    pub(super) fn of<'a>(&'a self, program: &'a Program) -> Summaries<'a> {
        Summaries { program, cache: self }
    }
}

/// The summaries of a program as it is
pub(super) struct Summaries<'a> {
    program: &'a Program,
    cache: &'a SummaryCache,
}

impl<'a> Summaries<'a> {
    pub(super) fn get(&self, id: DefinitionId) -> Option<&'a Summary> {
        let definition = self.program.definitions.get(&id)?;
        let summary = self.cache.summaries.get(&id)?.get_or_init(|| Summary::new(self.program, definition));
        #[cfg(debug_assertions)]
        assert_eq!(summary.expr_count, definition.exprs.len(), "the summary of `{}` is stale", definition.name);
        Some(summary)
    }
}

impl Summary {
    fn new(program: &Program, definition: &Definition) -> Self {
        let reachable = definition.reachable_exprs();
        let hot = definition.hot_exprs();
        let is_hot = {
            let mut is_hot = VecMap::filled(definition.exprs.len(), false);
            hot.iter().for_each(|expr| is_hot[*expr] = true);
            is_hot
        };
        let size = hot.iter().filter(|expr| definition.is_instruction(**expr)).count();
        let full_size = reachable.iter().filter(|expr| definition.is_instruction(**expr)).count();

        // Only the continuations calls unwind to may be defined
        let straight_line = |expr: &ExprId| match &definition.exprs[*expr] {
            Expr::If { .. } | Expr::Switch { .. } => false,
            Expr::LetCont { conts, .. } => {
                conts.iter().all(|cont| definition.conts[*cont].body.is_none_or(|body| !is_hot[body]))
            },
            _ => true,
        };
        let is_function = definition.kind == DefinitionKind::Function;
        let is_small = is_function && size <= SMALL_INSTRUCTIONS && hot.iter().all(straight_line);

        let mut references_generics = false;
        let mut has_handle = false;
        // Inlining it would skip the marker check after its call
        let mut sets_marker = false;
        for expr in definition.exprs.values() {
            has_handle |= matches!(expr, Expr::Handle { .. });
            sets_marker |= matches!(expr, Expr::Let { value: Prim::UnwindMarker, .. });
            expr.for_each_value(|value| {
                if let Value::Definition(id) = value {
                    references_generics |=
                        *id == definition.id || (definition.generic_count == 0 && program.is_generic(*id));
                }
            });
        }
        let lets = Lets::new(definition);
        Summary {
            reachable,
            lets,
            size,
            full_size,
            is_small,
            has_handle,
            can_inline: is_function && !references_generics && !sets_marker,
            #[cfg(debug_assertions)]
            expr_count: definition.exprs.len(),
        }
    }
}

impl Definition {
    /// Copies the body of the callee into this definition, returning the copy.
    /// - The given generics are substituted for the callee's generics, if it does not share ours.
    /// - Each of the callee's parameters is replaced by the matching argument.
    /// - Returning, unwinding and exiting a handler case jump to the given targets instead.
    ///
    /// A bare reference to a generic definition within a generic callee implicitly instantiates
    /// it with the callee's own generics, so the copy instantiates it with the given generics
    /// explicitly.
    fn inline(&mut self, program: &Program, inlinee: &Inlinee, arguments: &[Value], targets: Targets) -> ExprId {
        let Inlinee { callee, summary, generics, .. } = inlinee;
        let generics = generics.as_ref();
        let generic_type = |id: DefinitionId| program.is_generic(id).then(|| program.definitions[&id].typ);
        assert_eq!(callee.parameters.len(), arguments.len(), "inlining {} with the wrong argument count", callee.name);
        let substitute = |typ: &Type| typ.substitute_optional(generics.map(|generics| &**generics));

        // What each variable, continuation and expression of the callee is in the copy
        let mut vars: VecMap<Var, Option<Value>> = VecMap::filled(callee.vars.len(), None);
        for (parameter, argument) in callee.parameters.iter().zip(arguments) {
            vars[*parameter] = Some(*argument);
        }
        let mut conts: VecMap<ContId, ContId> = VecMap::filled(callee.conts.len(), ContId::RETURN);
        conts[ContId::RETURN] = targets.return_to;
        conts[ContId::UNWIND] = targets.unwind.unwrap_or(ContId::UNWIND);
        if callee.is_handler_case() {
            conts[ContId::EXIT] = targets.exit_to.expect("a handler case needs somewhere to exit to");
        }

        // Every copy is allocated up front since expressions refer to those nested within them
        let reachable = &summary.reachable;
        let mut exprs: VecMap<ExprId, Option<ExprId>> = VecMap::filled(callee.exprs.len(), None);
        for expr in reachable {
            exprs[*expr] = Some(self.push(Expr::Unreachable));
        }
        let copy_of = |exprs: &VecMap<ExprId, Option<ExprId>>, expr: ExprId| exprs[expr].expect("copied expression");

        let mut instantiations: Vec<(DefinitionId, Var)> = Vec::new();
        let instantiate = generics.filter(|_| callee.generic_count > 0);

        for old in reachable {
            let mut expr = callee.exprs[*old].clone();

            // Variables and continuations this expression binds
            let mut bind = |this: &mut Self, var: &mut Var| {
                let info = &callee.vars[*var];
                let new = this.new_var(substitute(&info.typ));
                this.vars[new].name = info.name.clone();
                vars[*var] = Some(Value::Var(new));
                *var = new;
            };
            if let Some(var) = expr.bound_var_mut() {
                bind(self, var);
            }
            if let Expr::LetCont { conts: defined, .. } = &mut expr {
                // A continuation nothing jumps to has no reachable body to copy
                defined.retain(|cont| callee.conts[*cont].body.is_some_and(|body| exprs[body].is_some()));
                for cont in defined {
                    let Cont { kind, parameters, body } = &callee.conts[*cont];
                    let mut parameters = parameters.clone();
                    parameters.iter_mut().for_each(|parameter| bind(self, parameter));
                    let new = self.new_cont(*kind, parameters);
                    self.conts[new].body = body.map(|body| copy_of(&exprs, body));
                    conts[*cont] = new;
                    *cont = new;
                }
            }
            self.exprs[copy_of(&exprs, *old)] = expr;
        }

        // Now that every binding has its copy, map each use
        for old in reachable {
            let new = copy_of(&exprs, *old);
            let mut expr = std::mem::replace(&mut self.exprs[new], Expr::Unreachable);
            expr.for_each_value_mut(|value| match value {
                Value::Var(var) => *value = vars[*var].expect("a variable is bound before it is used"),
                Value::Definition(id) => {
                    let Some(generics) = instantiate else { return };
                    let Some(typ) = generic_type(*id) else { return };
                    let existing = instantiations.iter().find(|(target, _)| target == id).map(|(_, var)| *var);
                    let var = existing.unwrap_or_else(|| {
                        let var = self.new_var(typ.substitute(generics));
                        instantiations.push((*id, var));
                        var
                    });
                    *value = Value::Var(var);
                },
                _ => (),
            });
            expr.sub_exprs_mut(|sub| *sub = copy_of(&exprs, *sub));
            expr.for_each_cont_mut(|cont| *cont = conts[*cont]);
            match &mut expr {
                Expr::Let { value, .. } if generics.is_some() => {
                    value.for_each_type_mut(&mut |typ| *typ = substitute(typ));
                },
                Expr::Call { unwind, .. } => {
                    // A tail call of the callee unwound by returning. Now that it returns into
                    // the middle of our code, it has to say where it unwinds to, even if that is
                    // straight out of this definition.
                    if unwind.is_none() && callee.is_tail_call(*old) {
                        *unwind = targets.unwind;
                    }
                },
                _ => (),
            }
            self.exprs[new] = expr;
        }

        let instantiations =
            mapvec(instantiations, |(id, var)| Binding::Let(var, Prim::Instantiate(id, instantiate.unwrap().clone())));
        let copy = copy_of(&exprs, callee.body);
        self.prepend(instantiations, copy)
    }
}

impl Program {
    /// Replaces the given expression with a copy of the inlinee's body
    pub(super) fn inline_at(
        &self, definition: &mut Definition, at: ExprId, inlinee: &Inlinee, mut arguments: Vec<Value>, targets: Targets,
    ) {
        let mut transmuted = None;
        if inlinee.callee.parameters.len() == arguments.len() + 1 {
            arguments.push(match &inlinee.environment {
                Some(Environment::Value(value)) => *value,
                Some(Environment::Transmuted(constant, typ)) => {
                    let var = definition.new_var(*typ);
                    transmuted = Some((var, *constant));
                    Value::Var(var)
                },
                None => unreachable!("inlining a closure without its environment"),
            });
        }
        let mut copy = definition.inline(self, inlinee, &arguments, targets);
        if let Some((var, constant)) = transmuted {
            let value = Prim::Unary(UnaryOp::Transmute, constant);
            copy = definition.push(Expr::Let { var, value, rest: copy });
        }
        definition.splice(at, copy);
    }

    /// The function a value is statically known to be, if its body can be copied into the caller
    /// in place of a call with the given number of arguments. Whether it should be is up to the
    /// caller.
    pub(super) fn inlinee<'a>(
        &'a self, summaries: &'a Summaries, caller: &Definition, lets: &Lets, function: Value, argument_count: usize,
    ) -> Option<Inlinee<'a>> {
        let resolver = Resolver { definition: caller, lets };
        let (id, generics, environment) = if let Some(known) = resolver.known_function(function) {
            (known.id, known.generics, known.environment.map(Environment::Value))
        } else if let Some((_, Prim::IndexTuple { tuple, index })) = resolver.prim(resolver.resolve(function)) {
            self.dictionary_method(summaries, resolver, resolver.resolve(*tuple), *index)?
        } else {
            return None;
        };

        let callee = self.definitions.get(&id)?;
        let arguments_match = callee.accepts_arguments(argument_count, environment.is_some());
        let summary = summaries.get(id)?;
        (summary.can_inline && arguments_match).then_some(Inlinee { callee, summary, generics, environment })
    }

    /// The function stored in the given field of a constant global tuple, usually a method of
    /// a trait impl
    fn dictionary_method(
        &self, summaries: &Summaries, resolver: Resolver, tuple: Value, index: u32,
    ) -> Option<(DefinitionId, Option<Arc<GenericBindings>>, Option<Environment>)> {
        let (global, outer) = resolver.definition_of(tuple)?;
        let outer = outer.unwrap_or_default();
        let global = self.definitions.get(&global)?;
        if global.kind != DefinitionKind::Global || outer.len() != global.generic_count as usize {
            return None;
        }

        let within = Resolver { definition: global, lets: &summaries.get(global.id)?.lets };
        let ConstantField { function, environment } = within.constant_field(index)?;
        let environment = match environment {
            None => None,
            Some(ConstantEnvironment::Constant(constant)) => Some(Environment::Value(constant)),
            Some(ConstantEnvironment::Transmuted(constant, var)) => {
                Some(Environment::Transmuted(constant, global.vars[var].typ.substitute(&outer)))
            },
            Some(ConstantEnvironment::Runtime) => return None,
        };
        let (function, generics) = match within.definition_of(function)? {
            (id, None) if !self.is_generic(id) => (id, None),
            (id, Some(generics)) => (id, Some(Arc::new(generics.iter().map(|typ| typ.substitute(&outer)).collect()))),
            _ => return None,
        };
        Some((function, generics, environment))
    }
}

/// What a value passed to a function is known to be
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    Dictionary,
    Function,
}

/// Functions with at most this many instructions and no control flow are always worth inlining
/// where a function value is known
const SMALL_INSTRUCTIONS: usize = 8;

/// Rounds of inlining small functions, since inlining can expose more calls to inline
const SMALL_ROUNDS: usize = 2;

/// Callees passed a known function with at most this many instructions may be inlined
const HIGHER_ORDER_MAX_INSTRUCTIONS: usize = 64;

/// [HIGHER_ORDER_MAX_INSTRUCTIONS] for a callee only given a trait dictionary, counting the code
/// only run while unwinding. Copies of HashMap.rehash, at 64 instructions, cost more compile
/// time than direct calls of hash save.
const DICTIONARY_MAX_INSTRUCTIONS: usize = 48;

/// Rounds of inlining higher-order functions. Each round may expose more known function values.
const HIGHER_ORDER_ROUNDS: usize = 4;

/// Inlining higher-order functions into a definition stops once it grows past this many
/// instructions
const MAX_CALLER_INSTRUCTIONS: usize = 4000;

impl Definition {
    /// Each expression which runs unless something unwinds. Code which only runs while
    /// unwinding is rarely run and says little about the cost of inlining the definition.
    fn hot_exprs(&self) -> Vec<ExprId> {
        self.reachable_following(false).0
    }

    fn is_instruction(&self, expr: ExprId) -> bool {
        matches!(self.exprs[expr], Expr::Let { .. } | Expr::Call { .. } | Expr::Handle { .. })
    }

    pub(super) fn has_handle(&self) -> bool {
        self.exprs.values().any(|expr| matches!(expr, Expr::Handle { .. }))
    }

    /// Replaces the given call with the body of the inlinee, which continues with the rest of
    /// the call once it returns
    pub(super) fn inline_call(&mut self, program: &Program, at: ExprId, inlinee: &Inlinee) {
        let Expr::Call { result, arguments, unwind, rest, .. } = self.exprs[at].clone() else { unreachable!() };
        let returned = self.new_cont(ContKind::Join, vec![result]);
        self.conts[returned].body = Some(rest);
        program.inline_at(self, at, inlinee, arguments, Targets { return_to: returned, unwind, exit_to: None });
        self.wrap_in_conts(at, vec![returned]);
    }

    /// True if a call passing the given number of arguments, plus a closure environment if it
    /// has one, fits this definition's parameters
    pub(super) fn accepts_arguments(&self, count: usize, has_environment: bool) -> bool {
        let expected = self.parameters.len();
        expected == count || (has_environment && expected == count + 1)
    }
}

impl Program {
    /// Inlines calls to small, non-recursive functions which are passed a known function value.
    /// Notably this shows where the operations of a handle are performed, which is important
    /// for for loops.
    ///
    /// The same_cycle predicate is true if two definitions may transitively refer to each other.
    pub(crate) fn inline_higher_order_functions(
        &mut self, same_cycle: impl Fn(DefinitionId, DefinitionId) -> bool + Sync,
    ) {
        self.inline_in_rounds(HIGHER_ORDER_ROUNDS, |program, summaries, caller, lets| {
            if caller.kind == DefinitionKind::Global {
                return Vec::new();
            }
            let resolver = Resolver { definition: caller, lets };
            // Whether the body of a handle is inlined is decided when its handlers are
            let has_handle = summaries.get(caller.id).is_some_and(|summary| summary.has_handle);
            let handle_bodies = if has_handle { handle_bodies(caller.exprs.values()) } else { FxHashSet::default() };
            let mut size = summaries.get(caller.id).map_or(0, |summary| summary.size);
            program.calls_to_inline(summaries, caller, lets, |expr, arguments, inlinee| {
                let callee = inlinee.callee;
                if size > MAX_CALLER_INSTRUCTIONS || handle_bodies.contains(&expr) || same_cycle(caller.id, callee.id) {
                    return false;
                }
                let known = |value: Value| program.known_function_value(resolver, value);
                let environment = match inlinee.environment {
                    Some(Environment::Value(environment)) => Some(environment),
                    _ => None,
                };
                let passed = arguments.iter().copied().chain(environment).filter_map(known).max();
                // A function which returns a closure, such as a stream built by map, hides that
                // closure from its caller until it is inlined
                let returns_function =
                    callee.typ.function_return_type().is_some_and(|typ| matches!(typ.kind(), TypeKind::Function(_)));
                // A handle is as visible in the callee as it would be in the caller, so inlining
                // it would only duplicate it
                let small_without_handle = inlinee.summary.is_small && !inlinee.summary.has_handle;
                // Inlining a callee given a closure, such as a loop given its body, is what shows
                // the operations the closure performs to its handle, so the
                // code only run while unwinding is not counted. A callee given only a trait
                // dictionary gains a direct call at most, which costs every copy of that code.
                let (callee_size, limit) = if passed == Some(Known::Function) || returns_function {
                    (inlinee.summary.size, HIGHER_ORDER_MAX_INSTRUCTIONS)
                } else {
                    (inlinee.summary.full_size, DICTIONARY_MAX_INSTRUCTIONS)
                };
                let inline = (passed.is_some() || returns_function || small_without_handle) && callee_size <= limit;
                if inline {
                    size += callee_size;
                }
                inline
            })
        });
    }

    /// Inlines calls to functions of a few instructions with no control flow. This is a quick
    /// pass meant for unoptimized builds, where the backend does no inlining of its own.
    pub(crate) fn inline_small_functions(&mut self) {
        self.inline_in_rounds(SMALL_ROUNDS, |program, summaries, caller, lets| {
            program.calls_to_inline(summaries, caller, lets, |_, _, inlinee| {
                inlinee.callee.id != caller.id && inlinee.summary.is_small
            })
        });
        self.remove_unreachable_definitions();
    }

    /// Each call in the caller of a function which can be inlined and which the selector
    /// accepts, given the call, its arguments and the function
    fn calls_to_inline<'a>(
        &'a self, summaries: &'a Summaries, caller: &Definition, lets: &Lets,
        mut select: impl FnMut(ExprId, &[Value], &Inlinee) -> bool,
    ) -> Vec<(ExprId, Inlinee<'a>)> {
        let mut calls = Vec::new();
        let Some(summary) = summaries.get(caller.id) else { return calls };
        for expr in &summary.reachable {
            if let Expr::Call { callee: Callee::Function(function) | Callee::Closure(function), arguments, .. } =
                &caller.exprs[*expr]
                && let Some(inlinee) = self.inlinee(summaries, caller, lets, *function, arguments.len())
                && select(*expr, arguments, &inlinee)
            {
                calls.push((*expr, inlinee));
            }
        }
        calls
    }

    /// Inlines the calls the finder returns for each definition, then again for each definition
    /// that changed, since inlining may expose more calls to inline. Each round inlines the
    /// callees as they were before it.
    fn inline_in_rounds<F>(&mut self, rounds: usize, find: F)
    where
        F: for<'p> Fn(&'p Program, &'p Summaries<'p>, &Definition, &Lets) -> Vec<(ExprId, Inlinee<'p>)> + Sync,
    {
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};

        let mut ids: Vec<DefinitionId> = self.definitions.keys().copied().collect();
        let mut cache = SummaryCache::new(self);
        for _ in 0..rounds {
            let program = &*self;
            let summaries = cache.of(program);
            let inline_in = |id: &DefinitionId| {
                let caller = &program.definitions[id];
                let lets = &summaries.get(*id).expect("every definition has a summary").lets;
                let calls = find(program, &summaries, caller, lets);
                (!calls.is_empty()).then(|| {
                    let mut inlined = caller.clone();
                    for (expr, inlinee) in calls {
                        inlined.inline_call(program, expr, &inlinee);
                    }
                    inlined.simplify();
                    inlined
                })
            };
            let changed: Vec<Definition> = ids.par_iter().filter_map(inline_in).collect();
            if changed.is_empty() {
                break;
            }
            ids = changed.iter().map(|definition| definition.id).collect();
            cache.invalidate(ids.iter().copied());
            for definition in changed {
                self.definitions.insert(definition.id, definition);
            }
        }
    }

    /// Whether a value is statically known to be a function, a closure, or a constant global
    /// containing functions such as a trait dictionary
    fn known_function_value(&self, resolver: Resolver, value: Value) -> Option<Known> {
        let known = |id: &DefinitionId| {
            let definition = self.definitions.get(id)?;
            match &self.types.unfold(&definition.typ).kind() {
                TypeKind::Function(_) => Some(Known::Function),
                TypeKind::Tuple(fields) if fields.iter().any(|field| matches!(field.kind(), TypeKind::Function(_))) => {
                    Some(Known::Dictionary)
                },
                _ => None,
            }
        };
        let value = resolver.resolve(value);
        match (value, resolver.prim(value)) {
            (Value::Definition(id), _) => known(&id),
            (_, Some((_, Prim::Instantiate(id, _)))) => known(id),
            (_, Some((_, Prim::PackClosure { function, .. }))) => self.known_function_value(resolver, *function),
            _ => None,
        }
    }
}
