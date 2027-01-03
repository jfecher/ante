use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use rustc_hash::FxHashSet;

use crate::{
    definition_collection::{
        kind_of_generic_param,
        visible_implicits::{TypeKey, coherent_impl},
    },
    diagnostics::{Diagnostic, ImportSuggestion, Location},
    incremental::{ExportedDefinitions, GetCrate, GetItem, VisibleImplicits},
    iterator_extensions::mapvec,
    lexer::token::{FloatKind, Integer, IntegerKind},
    name_resolution::{Origin, namespace::CrateId},
    parser::{
        cst::{self, Name, Pattern, TopLevelItemKind},
        get_item::TraitDefinition,
        ids::{ExprId, NameId, PatternId, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        Locateable, TypeChecker,
        errors::TypeErrorKind,
        free_variables::PendingImplicit,
        fresh_expr::BuiltinDictionary,
        inferred_implicits::Assumption,
        kinds::Kind,
        places::ScopeDepth,
        types::{FunctionType, ParameterType, PrimitiveType, Type, TypeBindings, TypeVariableId},
    },
};

/// Any more than this arbitrary value and we stop looking for impls to populate the error
/// message with and instead display `..`.
const MULTIPLE_MATCHING_IMPLS_CUTOFF: usize = 5;

impl PendingClosure {
    /// True if the borrow checker has yet to decide which captures the lambda takes by value
    pub(super) fn captures_undecided(&self) -> bool {
        self.owned.is_none() && !self.is_move
    }
}

/// A lambda whose environment is left to be decided once its item is inferred
#[derive(Clone)]
pub(super) struct PendingClosure {
    pub(super) lambda: ExprId,
    environment: Type,

    /// The unbound variable `environment` was when the lambda was checked, if it was one
    pub(super) environment_var: Option<TypeVariableId>,

    pub(super) self_name: Option<NameId>,
    pub(super) is_move: bool,

    /// The captures the lambda takes by value, once decided
    pub(super) owned: Option<Rc<BTreeSet<NameId>>>,

    /// The implicits in scope where the lambda is defined, which decide if a capture is `Copy`
    pub(super) implicits_in_scope: Vec<NameId>,

    /// Implicits to find once the check has decided the lambda's environment
    dependents: Vec<Dependent>,
    /// Each `Copy` of this environment known to exist, whose dictionary is yet to be found
    deferred: Vec<(DelayedImplicit, Vec<NameId>)>,

    /// Effect rows of the lambda's body to discharge once its implicits are resolved, along with
    /// the lambda's type
    delayed_effects: Option<(Vec<Type>, Shared<FunctionType>)>,
}

/// An implicit whose type mentions the environment of a closure which isn't decided yet.
/// It can't be resolved until that environment is.
#[derive(Clone)]
pub(super) struct Dependent {
    pub(super) implicit: DelayedImplicit,
    /// The implicits in scope where the implicit is requested
    pub(super) implicits_in_scope: Vec<NameId>,
    /// Why it wasn't found, to report if it still isn't
    error: Diagnostic,
}

impl Dependent {
    pub(super) fn new(implicit: DelayedImplicit, error: Diagnostic, implicits_in_scope: Vec<NameId>) -> Self {
        Dependent { implicit, implicits_in_scope, error }
    }
}

/// Bounds an implicit search whose candidates have requirements of their own.
///
/// A requirement smaller than the goal it was found for is free. A chain of these ends without
/// any help since each one is smaller than the last, as when dropping a closure drops every
/// closure it captured. Any other requirement uses up fuel so that an impl requiring itself
/// for a type which is no smaller cannot be searched for forever.
#[derive(Clone, Copy)]
struct SearchFuel {
    remaining: u32,
    /// The size of the goal whose requirements are being searched for
    goal_size: usize,
}

impl SearchFuel {
    /// The fuel left for the requirements of `goal`, or `None` if `goal` itself can't be afforded
    fn spend_on(self, goal: &Type) -> Option<SearchFuel> {
        let mut goal_size = 0;
        goal.for_each_subterm(&TypeBindings::default(), &mut |_, _| goal_size += 1);
        let remaining = if goal_size < self.goal_size { self.remaining } else { self.remaining - 1 };
        (remaining > 0).then_some(SearchFuel { remaining, goal_size })
    }
}

#[derive(Default, Clone)]
pub(super) struct ImplicitsContext {
    /// Any implicits introduced in the current scope. To find all implicits in scope, it is
    /// necessary to traverse all levels of `TypeChecker::implicits`, in addition to querying
    /// implicits in global scope separately.
    implicits_in_scope: Vec<NameId>,

    /// Contains implicits for which we need to delay checking for a value for until the end of the
    /// current item when more types are inferred. Without this, for example, we'd see `0i32 < 3`
    /// and would fail searching for an implicit for `Cmp _` since we'd check `<` before its
    /// arguments while its type is still unknown.
    delayed_implicits: Vec<DelayedImplicit>,

    /// Any type variables created for integer literals for polymorphic integer types.
    /// If not bound by the end of a scope they will be defaulted to I32.
    /// This is a tuple of (the integer's value, the integer type variable, location to use for errors)
    integer_type_variables: Vec<(Integer, TypeVariableId, Location)>,

    /// Similar to polymorphic integers, we track polymorphic floats as well. Their value is not stored
    /// since we do not check if the float value fits in the resulting type.
    float_type_variables: Vec<(TypeVariableId, Location)>,

    /// Target types of required implicits that were found as soon as they were requested.
    /// We still return these so the call requesting them can close any effect rows their impls
    /// left open, the same as for implicits found later. See [TypeChecker::resolve_new_delayed_implicits].
    found_immediately: Vec<Type>,

    /// Where to record the local implicits visible when this scope ends
    scope: Option<ScopeId>,
}

/// A scope of the item being checked. See [TypeChecker::scope_implicits].
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub(super) struct ScopeId(u32);

impl ScopeId {
    /// The scope of the item itself
    pub(super) const ROOT: ScopeId = ScopeId(0);
}

/// The implicits requested so far in a scope, see [TypeChecker::implicits_mark]
#[derive(Copy, Clone, Default)]
pub(super) struct ImplicitsMark {
    delayed: usize,
    found_immediately: usize,
}

#[derive(Clone, Copy)]
pub(super) struct DelayedImplicit {
    /// The [ExprId] which originally requested an implicit value.
    /// This is often an ability method like `cast` or `+`
    source: ExprId,

    /// The destination to emplace the implicit value into
    destination: ExprId,

    /// The parameter index the implicit should slot into on the `self.source` expr.
    /// Used in error messages.
    parameter_index: usize,

    /// Optional implicits do not error when not found
    optional: bool,

    /// True for the dictionary a trait method is called on. The method is called directly with evidence
    /// for its own effects so this dictionary is never coerced to wider effect args.
    method_dictionary: bool,
}

impl DelayedImplicit {
    /// A required implicit which is not the dictionary of a trait method
    pub(super) fn new(source: ExprId, destination: ExprId, parameter_index: usize) -> Self {
        Self { source, destination, parameter_index, optional: false, method_dictionary: false }
    }
}

impl ImplicitsContext {
    fn extend(&mut self, other: ImplicitsContext) {
        self.implicits_in_scope.extend(other.implicits_in_scope);
        self.delayed_implicits.extend(other.delayed_implicits);
        self.integer_type_variables.extend(other.integer_type_variables);
        self.float_type_variables.extend(other.float_type_variables);
    }
}

/// Result of a successful implicit-parameter coercion.
pub(super) enum CoercionKind {
    /// A wrapper lambda expression was produced and should be inserted at the function's ExprId.
    Wrapper(cst::Expr),
    /// The enclosing Call had its arguments rewritten in place; the function expression is
    /// unchanged and should not be re-checked against the reduced expected type.
    DirectCallInsertion,
}

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    /// Perform an implicit parameter coercion.
    ///
    /// Given a function `expr` which requires some implicit parameters present in the `actual`
    /// type but not the `expected` type, find values for those implicits (issuing errors for any
    /// that cannot be found).
    ///
    /// If the function is immediately used in a Call (`call` is `Some`), the resolved implicit
    /// arguments are spliced directly into that Call's argument list and this returns
    /// [CoercionKind::DirectCallInsertion]. Otherwise a new wrapper lambda is created, e.g.:
    ///
    /// ```ante
    /// fn a c -> <expr> a <new-implicit> c
    /// ```
    ///
    /// In the case a matching implicit value cannot be found, an error is issued and an error
    /// expression is slotted in as the argument instead.
    pub(super) fn implicit_parameter_coercion(
        &mut self, actual: Shared<FunctionType>, expected: Shared<FunctionType>, function: ExprId, call: Option<ExprId>,
    ) -> Option<CoercionKind> {
        let actual_flags = actual.parameters.iter().map(|parameter| parameter.is_implicit);
        let expected_flags = expected.parameters.iter().map(|parameter| parameter.is_implicit);
        let (missing, extra_expected) = missing_implicits(actual_flags, expected_flags)?;
        if !missing.contains(&true) {
            // A type-error is expected when type checking this call
            return None;
        }

        // Allow `foo ()` to call an implicit-only function by dropping the trailing `()`.
        if let Some(call_expr) = call
            && extra_expected
            && !self.drop_trailing_unit_arg(call_expr)
        {
            return None;
        }

        let mut expected_params = expected.parameters.iter().cloned();
        let mut new_expected = Vec::with_capacity(actual.parameters.len());

        // For each parameter, this is either `None` if no new implicit was inserted
        // at that position, or it is `Some(expr_id)` of the new expression.
        let mut implicits_added = Vec::with_capacity(actual.parameters.len());

        for (index, (parameter, missing)) in actual.parameters.iter().zip(missing).enumerate() {
            if missing {
                let value = self.delay_find_implicit_value(parameter, index, function, call);
                implicits_added.push(Some(value));
                new_expected.push(parameter.with_type(self.expr_types[&value].clone()));
            } else {
                implicits_added.push(None);
                new_expected.push(expected_params.next().expect("aligned by missing_implicits"));
            }
        }

        if call.is_some() {
            let new_fn = Type::Function(Shared::new(FunctionType {
                once: expected.once.clone(),
                parameters: new_expected,
                environment: expected.environment.clone(),
                return_type: expected.return_type.clone(),
                effects: expected.effects.clone(),
            }));
            self.unify(&Type::Function(actual), &new_fn, TypeErrorKind::General, function);
            Some(CoercionKind::DirectCallInsertion)
        } else {
            let wrapper = self.create_closure_wrapper_for_implicit(function, implicits_added, new_expected);
            Some(CoercionKind::Wrapper(wrapper))
        }
    }

    /// Rewrite trait method callee `function` to `<dictionary>.method`, returning its type and explicit dictionary index
    pub(super) fn rewrite_trait_method_callee(
        &mut self, function: ExprId, arguments: &[cst::Argument],
    ) -> Option<(Type, Option<usize>)> {
        let &cst::Expr::Variable(path) = &self.current_extended_context()[function] else { return None };
        let Some(Origin::TraitMember(member)) = self.path_origin(path) else { return None };
        if !self.trait_member_is_method(member) {
            return None;
        }

        let typ = self.infer_path(path, &Type::ERROR);
        let Type::Function(method) = self.follow_type(&typ).clone() else { return None };

        // The dictionary is the method's last parameter, find the argument it aligns with, if any
        let parameter_flags = method.parameters.iter().map(|parameter| parameter.is_implicit);
        let argument_flags = arguments.iter().map(|argument| argument.is_implicit);
        let explicit_dictionary = missing_implicits(parameter_flags, argument_flags).and_then(|(missing, _)| {
            (missing.last() == Some(&false)).then(|| missing.iter().filter(|missing| !**missing).count() - 1)
        });

        let mut method = method.as_ref().clone();
        let dictionary_type = method.parameters.pop().expect("trait method has a dictionary parameter").typ;
        let object = match explicit_dictionary {
            Some(index) => {
                let object = arguments[index].expr;
                self.check_expr(object, &dictionary_type, TypeErrorKind::General);
                object
            },
            None => self.delay_find_method_dictionary(&dictionary_type, function),
        };

        let method_type = Type::Function(Shared::new(method));
        self.trait_member_access(function, object, path, member.index, method_type.clone());
        Some((method_type, explicit_dictionary))
    }

    /// Remove the last argument of the call if it is a unit literal, returning true if one was removed.
    fn drop_trailing_unit_arg(&mut self, call_expr: ExprId) -> bool {
        if !self.call_ends_with_unit_arg(call_expr) {
            return false;
        }
        let cst::Expr::Call(mut call) = self.current_extended_context()[call_expr].clone() else { return false };
        call.arguments.pop();
        self.current_extended_context_mut().insert_expr(call_expr, cst::Expr::Call(call));
        true
    }

    pub(super) fn call_ends_with_unit_arg(&self, call_expr: ExprId) -> bool {
        let expr = self.resolved_expr(call_expr);
        let cst::Expr::Call(call) = expr.as_ref() else { return false };
        call.arguments.last().is_some_and(|arg| self.is_unit_literal(arg.expr))
    }

    fn is_unit_literal(&self, expr: ExprId) -> bool {
        matches!(self.resolved_expr(expr).as_ref(), cst::Expr::Literal(cst::Literal::Unit))
    }

    /// If the expression is a variable, return its name
    fn try_get_name(&self, expr: ExprId) -> Option<String> {
        match &self.current_extended_context()[expr] {
            cst::Expr::Variable(path) => Some(self.current_extended_context()[*path].last_ident().to_string()),
            cst::Expr::MemberAccess(access) => Some(self.member_name(access).to_string()),
            _ => None,
        }
    }

    pub(super) fn push_implicits_scope(&mut self) -> ScopeId {
        let scope = ScopeId(self.item.scopes.len() as u32);
        self.item.scopes.push(Rc::from([]));
        self.implicits.push(ImplicitsContext { scope: Some(scope), ..Default::default() });
        self.scope_depth += 1;
        scope
    }

    /// Push the scope the borrow walk is in while it walks the given expression
    pub(super) fn push_implicits_scope_for(&mut self, expr: ExprId) {
        let scope = self.push_implicits_scope();
        self.item.expr_scopes.insert(expr, scope);
    }

    /// The innermost scope pushed by [Self::push_implicits_scope]
    pub(super) fn current_scope(&self) -> Option<ScopeId> {
        self.implicits.iter().rev().find_map(|scope| scope.scope)
    }

    /// The local implicits visible at the end of the given scope
    pub(super) fn scope_implicits(&self, scope: ScopeId) -> Rc<[NameId]> {
        self.item.scopes[scope.0 as usize].clone()
    }

    /// Find or report each implicit parked since the items of the SCC were inferred
    pub(super) fn settle_parked_implicits(&mut self) {
        while self.assume_parked_implicits() {}
        self.report_parked_implicits();
    }

    /// Record the local implicits visible now for the innermost scope, which is about to end
    fn end_scope(&mut self) {
        let Some(scope) = self.implicits.last().and_then(|scope| scope.scope) else { return };
        let unchanged = |last: &Rc<[NameId]>| self.implicits_in_scope().eq(last.iter().copied());
        let in_scope = match self.item.last_scope.as_ref().filter(|last| unchanged(last)) {
            Some(last) => last.clone(),
            None => self.collect_implicits_in_scope().into(),
        };
        self.item.last_scope = Some(in_scope.clone());
        self.item.scopes[scope.0 as usize] = in_scope;
    }

    pub(super) fn current_scope_depth(&self) -> ScopeDepth {
        ScopeDepth(self.scope_depth)
    }

    /// Pop an implicit scope:
    /// - Removes implicits in the current scope from being used by outer scopes
    /// - Solves any implicits queued in the current scope
    /// - Defaults any integer type variables to I32 that are still unbound in the current scope
    /// Returns `true` if the scope was delayed (extended into the parent) rather than resolved now.
    pub(super) fn pop_implicits_scope(&mut self) -> bool {
        self.end_scope();
        self.scope_depth -= 1;
        let mut scope = self.implicits.pop().expect("More pops than pushes to `TypeChecker::implicits`");

        // If there are no implicits defined in the current scope, delay checking them until later
        // so we get as much type information as possible. This particularly helps for polymorphic
        // integer literals.
        if scope.implicits_in_scope.is_empty()
            && let Some(top) = self.implicits.last_mut()
        {
            let resolved_early = &self.item.resolved_early_implicits;
            let has_delayed_implicits = (scope.delayed_implicits.iter())
                .any(|implicit| !implicit.optional && !resolved_early.contains_key(&implicit.destination));
            top.extend(scope);
            return has_delayed_implicits;
        }

        let mut any_bubbled = false;

        // Partition delayed implicits so ones that can't possibly bind to a local name are deferred
        // to the parent. Then transitively pull along any bubbled candidate that shares a type
        // variable with a staying implicit's target type.
        if !self.implicits.is_empty() {
            let local_implicits = scope.implicits_in_scope.clone();
            let mut stays_here = Vec::new();
            let mut candidates_to_bubble = Vec::new();
            for implicit in std::mem::take(&mut scope.delayed_implicits) {
                if self.delayed_implicit_could_match_local(&implicit, &local_implicits) {
                    stays_here.push(implicit);
                } else {
                    candidates_to_bubble.push(implicit);
                }
            }

            let mut kept_vars = stays_here
                .iter()
                .flat_map(|implicit| self.expr_types[&implicit.destination].free_vars(&self.bindings))
                .filter_map(|generic| generic.as_inferred())
                .collect::<FxHashSet<_>>();

            let bubbles_up = self.pull_transitive_implicits(&mut stays_here, candidates_to_bubble, &mut kept_vars);

            if stays_here.is_empty() {
                let resolved_early = &self.item.resolved_early_implicits;
                let has_delayed_implicits = (bubbles_up.iter())
                    .any(|implicit| !implicit.optional && !resolved_early.contains_key(&implicit.destination));
                let parent = self.implicits.last_mut().unwrap();
                scope.delayed_implicits = bubbles_up;
                scope.implicits_in_scope.clear(); // local names die with this scope, must not leak up
                parent.extend(scope);
                return has_delayed_implicits;
            }

            // Keep here only int/float vars whose id appears in a kept implicit's target. The
            // rest bubble up so defaulting waits for more type info.
            let ints = std::mem::take(&mut scope.integer_type_variables);
            let (keep_ints, bubble_ints) = self.partition_by_target_tvar(ints, &kept_vars, |(_, tvar, _)| *tvar);

            let floats = std::mem::take(&mut scope.float_type_variables);
            let (keep_floats, bubble_floats) = self.partition_by_target_tvar(floats, &kept_vars, |(tvar, _)| *tvar);

            any_bubbled = !bubbles_up.is_empty() || !bubble_ints.is_empty() || !bubble_floats.is_empty();

            let parent = self.implicits.last_mut().unwrap();
            parent.delayed_implicits.extend(bubbles_up);
            parent.integer_type_variables.extend(bubble_ints);
            parent.float_type_variables.extend(bubble_floats);

            scope.delayed_implicits = stays_here;
            scope.integer_type_variables = keep_ints;
            scope.float_type_variables = keep_floats;
        }

        self.resolve_scope(scope);
        any_bubbled
    }

    /// Move bubble candidates sharing a type variable with a staying target into `stays_here` to a fixpoint,
    /// returning the candidates to be bubbled up.
    fn pull_transitive_implicits(
        &mut self, stays_here: &mut Vec<DelayedImplicit>, mut candidates_to_bubble: Vec<DelayedImplicit>,
        vars_to_keep: &mut FxHashSet<TypeVariableId>,
    ) -> Vec<DelayedImplicit> {
        loop {
            let before = candidates_to_bubble.len();
            let mut i = 0;
            while i < candidates_to_bubble.len() {
                let implicit = candidates_to_bubble[i];
                let free_vars = self.implicit_target_vars(&implicit);

                if free_vars.iter().any(|tv| vars_to_keep.contains(tv)) {
                    vars_to_keep.extend(free_vars);
                    stays_here.push(implicit);
                    candidates_to_bubble.swap_remove(i);
                } else {
                    i += 1;
                }
            }
            if candidates_to_bubble.len() == before {
                return candidates_to_bubble;
            }
        }
    }

    /// Partition into (keep here, bubble up) by whether each entry's tvar is in `keep_tvars`. An
    /// already-bound tvar is kept since its type is settled and delaying it gains nothing.
    fn partition_by_target_tvar<T>(
        &self, entries: Vec<T>, vars_to_keep: &FxHashSet<TypeVariableId>, get_var: impl Fn(&T) -> TypeVariableId,
    ) -> (Vec<T>, Vec<T>) {
        entries.into_iter().partition(|entry| match Type::Variable(get_var(entry)).follow(&self.bindings) {
            Type::Variable(id) => vars_to_keep.contains(id),
            _ => true,
        })
    }

    /// Resolve everything queued in `scope` while it is still visible in `self.implicits`, then pop.
    fn resolve_scope(&mut self, scope: ImplicitsContext) {
        // Queued requests query all of `self.implicits`, so keep the scope on the stack for now
        self.implicits.push(scope);

        // We must perform any queued requests before popping any implicits which should be visible
        let scope = self.implicits.last_mut().unwrap();

        let mut implicits = std::mem::take(&mut scope.delayed_implicits);
        let integers = std::mem::take(&mut scope.integer_type_variables);
        let floats = std::mem::take(&mut scope.float_type_variables);

        // Implicits resolved early have already been inserted
        implicits.retain(|implicit| self.item.resolved_early_implicits.remove(&implicit.destination).is_none());

        // Phase 1: resolve to a fixpoint, since binding one implicit can unblock another.
        // FIXME: Likely performance issue. Remove the fixpoint maybe with eagerly trying each implicit
        // and accepting any regressions.
        let implicits_in_scope = self.collect_implicits_in_scope();

        let mut pending = implicits;
        let failed_implicits = loop {
            let mut still_pending = Vec::new();
            let mut progressed = false;
            for implicit in pending {
                match self.find_implicit_value(implicit, &implicits_in_scope) {
                    Ok(()) => progressed = true,
                    Err(error) => still_pending.push((implicit, error)),
                }
            }
            if !progressed || still_pending.is_empty() {
                break mapvec(still_pending, |(implicit, error)| {
                    (implicit, self.implicit_error_diagnostic(error, &implicit))
                });
            }
            pending = still_pending.into_iter().map(|(implicit, _)| implicit).collect();
        };

        // Default any still-unbound integers to I32 and ensure their value fits
        // in whatever type they are now.
        for (value, type_variable, location) in integers {
            self.try_default_integer_to_i32(value, type_variable, location);
        }

        for (type_variable, location) in floats {
            self.try_default_float_to_f64(type_variable, location);
        }

        // Phase 2 retries the failures of phase 1 now that ints and floats are defaulted. This is a
        // fixpoint too since an implicit found now can decide the types another is waiting on.
        let mut failed_implicits = failed_implicits;
        loop {
            let before = failed_implicits.len();
            failed_implicits.retain(|(implicit, _)| self.find_implicit_value(*implicit, &implicits_in_scope).is_err());
            if failed_implicits.is_empty() || failed_implicits.len() == before {
                break;
            }
        }
        for (implicit, error) in failed_implicits {
            // An impl for a closure may depend on its environment, so wait until that is decided
            let dependent = Dependent::new(implicit, error, implicits_in_scope.clone());
            match self.wait_for_closure_environment(dependent) {
                Some(dependent) if self.inferred_function().is_some() => self.item.parked_implicits.push(dependent),
                Some(dependent) => self.report_missing_implicit(dependent),
                None => (),
            }
        }

        self.implicits.pop().expect("More pops than pushes to `TypeChecker::implicits`");
    }

    /// Returns each unbound type variable in the target type of `implicit`
    fn implicit_target_vars(&self, implicit: &DelayedImplicit) -> FxHashSet<TypeVariableId> {
        self.expr_types[&implicit.destination].free_unification_vars(&self.bindings)
    }

    /// Queue `dependent` behind the last undecided closure environment its target mentions, if any
    fn wait_for_closure_environment(&mut self, dependent: Dependent) -> Option<Dependent> {
        let decided = self.item.environments_decided;
        if decided == self.item.pending_closures.len() {
            return Some(dependent);
        }
        let unbound = self.implicit_target_vars(&dependent.implicit);
        let bindings = &self.bindings;
        let waits_for = |closure: &&mut PendingClosure| match closure.environment.follow(bindings) {
            Type::Variable(id) => unbound.contains(id),
            _ => false,
        };
        match self.item.pending_closures[decided..].iter_mut().rev().find(waits_for) {
            Some(closure) => {
                closure.dependents.push(dependent);
                None
            },
            None => Some(dependent),
        }
    }

    /// Leave the environment of the given lambda to be decided once the item is inferred
    pub(super) fn push_pending_closure(
        &mut self, lambda: ExprId, environment: Type, self_name: Option<NameId>, is_move: bool,
        delayed_effects: Option<(Vec<Type>, Shared<FunctionType>)>,
    ) {
        let environment_var = match self.follow_type(&environment) {
            Type::Variable(id) => Some(*id),
            _ => None,
        };
        // A closure which owns nothing moves nothing, so it can be called any number of times
        let owns_nothing = !is_move
            && (self.never_owns_captures(lambda) || self.lambda_free_vars(lambda, self_name).free_vars.is_empty());
        if owns_nothing && let Some(function) = self.expr_function_type(lambda) {
            self.bind_if_unbound(&function.once, Type::MANY);
        }

        let index = self.item.pending_closures.len();
        if let Some(id) = environment_var {
            self.item.pending_environments.insert(id, index);
            self.undecided_environments.insert(id);
        }
        self.item.pending_closure_indices.insert(lambda, index);
        let implicits_in_scope = self.collect_implicits_in_scope();
        let (dependents, deferred) = (Vec::new(), Vec::new());
        self.item.pending_closures.push(PendingClosure {
            lambda,
            environment,
            environment_var,
            self_name,
            is_move,
            owned: owns_nothing.then(Rc::default),
            implicits_in_scope,
            dependents,
            deferred,
            delayed_effects,
        });
    }

    /// Discharge the effects each lambda left for once the item's implicits were resolved
    pub(super) fn discharge_pending_effects(&mut self) {
        self.discharge_pending_effects_from(0);
    }

    /// The number of lambdas whose environments are yet to be decided or were already
    pub(super) fn pending_closure_count(&self) -> usize {
        self.item.pending_closures.len()
    }

    /// [Self::discharge_pending_effects] for each lambda from index `first` onward
    pub(super) fn discharge_pending_effects_from(&mut self, first: usize) {
        for index in first.max(self.item.environments_decided)..self.item.pending_closures.len() {
            let closure = &mut self.item.pending_closures[index];
            if let Some((effects, function)) = closure.delayed_effects.take() {
                let lambda = closure.lambda;
                self.discharge_delayed_effects(effects, &function, lambda);
            }
        }
    }

    /// Decide the environment of each lambda in the item, inner lambdas first
    pub(super) fn decide_environments(&mut self) {
        self.discharge_pending_effects();
        while self.item.environments_decided < self.item.pending_closures.len() {
            let index = self.item.environments_decided;
            // Implicits waiting on an earlier closure were resolved once it was decided
            let closures = self.item.pending_closures[index..].iter();
            let pending = closures.flat_map(|closure| {
                let dependents = closure.dependents.iter();
                let dependents = dependents.map(|dependent| (dependent.implicit, &dependent.implicits_in_scope));
                dependents.chain(closure.deferred.iter().map(|(implicit, in_scope)| (*implicit, in_scope)))
            });
            let pending = mapvec(pending, |(implicit, in_scope)| PendingImplicit {
                source: implicit.source,
                implicits_in_scope: in_scope.clone(),
            });
            let closure = self.item.pending_closures[index].clone();
            self.run_closure_check(closure, &pending);
            self.item.environments_decided += 1;
        }
    }

    /// Find each dictionary that was waiting on the environment of a lambda in another item
    pub(super) fn resolve_foreign_dependents(&mut self) {
        for (implicit, in_scope) in std::mem::take(&mut self.item.foreign_dependents) {
            self.resolve_deferred(implicit, in_scope);
        }
    }

    /// The lambda whose undecided environment is the given type, if any
    pub(super) fn pending_closure_of(&self, environment: &Type) -> Option<&PendingClosure> {
        let Type::Variable(id) = self.follow_type(environment) else { return None };
        let index = *self.item.pending_environments.get(id)?;
        (index >= self.item.environments_decided).then(|| &self.item.pending_closures[index])
    }

    /// Each lambda whose undecided environment is the given type, which branches may give several of
    pub(super) fn pending_closures_of(&self, environment: &Type) -> Vec<&PendingClosure> {
        let Type::Variable(id) = self.follow_type(environment) else { return Vec::new() };
        if !self.item.pending_environments.contains_key(id) {
            return Vec::new();
        }
        let undecided = &self.item.pending_closures[self.item.environments_decided..];
        let shares = |closure: &&PendingClosure| matches!(self.follow_type(&closure.environment), Type::Variable(other) if other == id);
        undecided.iter().filter(shares).collect()
    }

    /// The given lambda, whether or not its environment is decided yet
    pub(super) fn pending_closure_mut(&mut self, lambda: ExprId) -> Option<&mut PendingClosure> {
        let index = *self.item.pending_closure_indices.get(&lambda)?;
        Some(&mut self.item.pending_closures[index])
    }

    /// The given lambda if its environment isn't decided yet
    pub(super) fn pending_closure(&self, lambda: ExprId) -> Option<&PendingClosure> {
        let index = *self.item.pending_closure_indices.get(&lambda)?;
        (index >= self.item.environments_decided).then(|| &self.item.pending_closures[index])
    }

    /// Run `f` with the given local implicits in scope as well
    pub(super) fn with_implicits_in_scope<T>(&mut self, mut names: Vec<NameId>, f: impl FnOnce(&mut Self) -> T) -> T {
        let visible = self.collect_implicits_in_scope();
        names.retain(|name| !visible.contains(name));
        self.implicits.push(ImplicitsContext { implicits_in_scope: names, ..Default::default() });
        let result = f(self);
        self.implicits.pop();
        result
    }

    /// Report that no value was found for the implicit of `dependent`, unless it is optional
    pub(super) fn report_missing_implicit(&mut self, dependent: Dependent) {
        let Dependent { implicit, mut error, .. } = dependent;
        // An error was already issued for whatever gave the target its error type, or for the
        // arguments of the call which decided the target
        let erroneous = self.expr_types[&implicit.destination].contains_error(&self.bindings)
            || self.item.calls_with_type_errors.contains(&implicit.source);
        if !implicit.optional && !erroneous {
            self.try_attach_import_suggestions(&implicit, &mut error);
            self.compiler.accumulate(error);
        }
    }

    pub(super) fn push_inferred_int(&mut self, value: Integer, type_variable: TypeVariableId, location: Location) {
        self.integer_literal_vars.insert(type_variable);
        self.implicits.last_mut().unwrap().integer_type_variables.push((value, type_variable, location));
    }

    pub(super) fn try_default_effect_to_pure(&mut self, type_variable: TypeVariableId, location: Location) {
        let typ = Type::Variable(type_variable);
        if !matches!(typ.follow(&self.bindings), Type::Variable(_)) {
            return;
        }
        self.unify(&typ, &Type::pure(), TypeErrorKind::Effects, location);
    }

    /// Default each effect row left open to pure
    pub(super) fn default_deferred_effects_to_pure(&mut self) {
        for type_variable in std::mem::take(&mut self.deferred_effect_defaults) {
            self.bind_if_unbound(&Type::Variable(type_variable), Type::pure());
        }
    }

    pub(super) fn push_inferred_float(&mut self, type_variable: TypeVariableId, location: Location) {
        self.float_literal_vars.insert(type_variable);
        self.implicits.last_mut().unwrap().float_type_variables.push((type_variable, location));
    }

    /// Check if a type variable is a polymorphic integer literal.
    pub(super) fn is_integer_type_variable(&self, id: TypeVariableId) -> bool {
        self.integer_literal_vars.contains(&id)
    }

    /// Same as [Self::is_integer_type_variable] but for polymorphic float literals.
    pub(super) fn is_float_type_variable(&self, id: TypeVariableId) -> bool {
        self.float_literal_vars.contains(&id)
    }

    /// Delay finding an implicit value until later when more types are known.
    ///
    /// This returns a fresh [ExprId] where the implicit value will be emplaced into when found.
    ///
    /// If `call` is `Some`, an [`cst::Argument::implicit`] referencing the fresh [ExprId] is
    /// spliced into that Call's argument list at `parameter_index`. Because implicits are
    /// inserted in order of `parameter_index` (matching the ordering of `actual.parameters`
    /// traversal in [`Self::implicit_parameter_coercion`]), later insertions see earlier ones
    /// already in place and `parameter_index` is directly the correct insertion position.
    pub(super) fn delay_find_implicit_value(
        &mut self, parameter: &ParameterType, parameter_index: usize, function: ExprId, call: Option<ExprId>,
    ) -> ExprId {
        let location = function.locate(self);
        let typ = parameter.typ.clone();
        let fresh_id = self.push_expr(cst::Expr::Error, typ, location);
        let delayed = DelayedImplicit::new(function, fresh_id, parameter_index);

        if let Some(call_expr) = call
            && let cst::Expr::Call(mut existing) = self.current_extended_context()[call_expr].clone()
        {
            existing.arguments.insert(parameter_index, cst::Argument::implicit(fresh_id));
            self.current_extended_context_mut().insert_expr(call_expr, cst::Expr::Call(existing));
        }

        self.try_or_delay(delayed);
        fresh_id
    }

    /// Like [Self::delay_find_implicit_value] for the dictionary the trait method `method` is called
    /// on, see [DelayedImplicit::method_dictionary].
    fn delay_find_method_dictionary(&mut self, target_type: &Type, method: ExprId) -> ExprId {
        let location = method.locate(self);
        let destination = self.push_expr(cst::Expr::Error, target_type.clone(), location);
        self.try_or_delay(DelayedImplicit { method_dictionary: true, ..DelayedImplicit::new(method, destination, 0) });
        destination
    }

    /// Try to resolve `delayed` immediately, queueing it on the current scope if it can't be yet.
    /// Resolving immediately slows down type inference but can help it in some cases.
    fn try_or_delay(&mut self, delayed: DelayedImplicit) -> bool {
        let in_scope = self.collect_implicits_in_scope();
        // Grab the target first since finding the implicit replaces its destination's type
        let target = (!delayed.optional).then(|| self.expr_types[&delayed.destination].clone());
        let found = self.find_implicit_value(delayed, &in_scope).is_ok();
        let scope = self.implicits.last_mut().unwrap();
        if !found {
            scope.delayed_implicits.push(delayed);
        } else if let Some(target) = target {
            scope.found_immediately.push(target);
        }
        found
    }

    /// An optional implicit's destination doubles as its source since the source is only used
    /// for error messages, which are never issued for optional implicits.
    fn new_optional_implicit(&mut self, target_type: Type, location: Location) -> DelayedImplicit {
        let destination = self.push_expr(cst::Expr::Error, target_type, location);
        DelayedImplicit { optional: true, ..DelayedImplicit::new(destination, destination, 0) }
    }

    /// Search for an impl of type `target` using `in_scope`, without reporting an error
    pub(super) fn search_value_impl(
        &mut self, target: Type, location: Location, in_scope: &[NameId],
    ) -> Result<(), ImplicitError> {
        let destination = self.push_expr(cst::Expr::Error, target, location);
        let implicit = DelayedImplicit { method_dictionary: true, ..DelayedImplicit::new(destination, destination, 0) };
        self.find_implicit_value(implicit, in_scope)
    }

    /// True if an implicit of `target_type` can be found right now with `in_scope`.
    /// Unlike other searches, this is never delayed until later.
    pub(super) fn implicit_exists_now(&mut self, target_type: Type, location: Location, in_scope: &[NameId]) -> bool {
        let delayed = self.new_optional_implicit(target_type, location);
        self.search_implicit(delayed, in_scope, SearchMode::Probe).is_ok()
    }

    /// Whether any implicit in scope could match `target_type`. Does not recursively check
    /// each impl's requirements.
    pub(super) fn implicit_candidate_exists(&mut self, target_type: &Type) -> bool {
        !self.implicit_matches(target_type, &TypeBindings::default(), 1).is_empty()
    }

    /// The bindings of up to `limit` implicits in scope matching `target_type`, ignoring their requirements
    fn implicit_matches(&mut self, target_type: &Type, bindings: &TypeBindings, limit: usize) -> Vec<TypeBindings> {
        let mut found = Vec::new();
        for name in self.collect_implicits_in_scope() {
            let typ = self.name_types[&name].clone();
            found.extend(self.implicit_match_bindings(&typ, target_type, bindings));
            if found.len() >= limit {
                return found;
            }
        }

        let Some(item) = self.current_item else { return found };
        VisibleImplicits(item.source_file).get(self.compiler).iter_possibly_matching_impls(target_type, |_, name| {
            let (typ, _) = self.type_and_bindings_of_top_level_name(name);
            found.extend(self.implicit_match_bindings(&typ, target_type, bindings));
            found.len() >= limit
        });
        found
    }

    /// The bindings `implicit_type` matches `target_type` with, if it does
    fn implicit_match_bindings(
        &mut self, implicit_type: &Type, target_type: &Type, bindings: &TypeBindings,
    ) -> Option<TypeBindings> {
        match self.implicit_type_matches(implicit_type, target_type, bindings) {
            ImplicitMatch::NoMatch => None,
            ImplicitMatch::MatchedAsIs(bindings) | ImplicitMatch::Call(_, bindings) => Some(bindings),
        }
    }

    /// The target of a trait implicit requested since `previous` whose subject is the unbound `typ`
    pub(super) fn pending_implicit_of_subject(&self, typ: &Type, previous: ImplicitsMark) -> Option<Type> {
        let Type::Variable(id) = self.follow_type(typ) else { return None };
        let scope = self.implicits.last()?;
        let start = previous.delayed.min(scope.delayed_implicits.len());
        scope.delayed_implicits[start..].iter().filter(|implicit| !implicit.optional).find_map(|implicit| {
            let target = self.follow_type(&self.expr_types[&implicit.destination]);
            let (_, args) = target.trait_application(&self.bindings, self.compiler)?;
            let is_subject = matches!(self.follow_type(args?.first()?), Type::Variable(subject) if subject == id);
            is_subject.then(|| target.clone())
        })
    }

    /// The function type of the impl pending for `parameter`, if `actual` only fits it with its effects in other slots
    pub(super) fn function_subject_of_impl(
        &mut self, parameter: &Type, previous: ImplicitsMark, actual: &Type,
    ) -> Option<Type> {
        let Type::Function(function) = self.follow_type(actual).clone() else { return None };
        // `resume` can't be wrapped in an evidence adapter
        if self.is_resume_env(&function.environment) {
            return None;
        }
        let target = self.pending_implicit_of_subject(parameter, previous)?;
        let open = FunctionType {
            environment: self.next_type_variable(),
            effects: self.fresh_effect_row(),
            ..(*function).clone()
        };
        let search = target.with_arg(0, Type::Function(Shared::new(open.clone())))?;

        let mut bindings = TypeBindings::default();
        let mut matches = self.implicit_matches(&search, &bindings, 2);
        // An undecided function is made a `once fn` when several impls match, see [Self::decide_once]
        if matches.len() > 1
            && let Type::Variable(once) = self.follow_type(&function.once)
        {
            bindings.insert(*once, Type::ONCE);
            matches = self.implicit_matches(&search, &bindings, 2);
        }
        let [found] = matches.as_slice() else { return None };

        let effects = open.effects.follow_all_two(&self.bindings, found);
        let same_effects = self.same_effects_in_other_slots(&function.effects, &effects)?;
        self.bindings.extend(same_effects);
        Some(Type::Function(Shared::new(FunctionType { effects, ..open })))
    }

    /// The bindings for both rows to hold the same effects, unless they also fit slot for slot
    fn same_effects_in_other_slots(&self, a: &Type, b: &Type) -> Option<TypeBindings> {
        if self.row_unify(a, b, &mut TypeBindings::default()).is_ok() {
            return None;
        }
        let mut bindings = TypeBindings::default();
        let same = self.row_subtype(a, b, &mut bindings).is_ok() && self.row_subtype(b, a, &mut bindings).is_ok();
        same.then_some(bindings)
    }

    /// Try to default the given integer to an I32, issuing an error if it is bound
    /// to a non-integer type or the literal cannot fit into an I32.
    fn try_default_integer_to_i32(&mut self, value: Integer, type_variable: TypeVariableId, location: Location) {
        let kind = match Type::Variable(type_variable).follow(&self.bindings) {
            Type::Variable(id) => {
                self.bindings.insert(*id, Type::Primitive(PrimitiveType::Int(IntegerKind::I32)));
                IntegerKind::I32
            },
            Type::Primitive(PrimitiveType::Int(kind)) => *kind,
            Type::Primitive(PrimitiveType::Error) => return,
            _ => {
                // Unification rejects non-integer bindings for literal type variables,
                // so this arm is only reachable when the variable was bound to `Never`.
                let actual = self.type_to_string(&Type::Variable(type_variable));
                self.compiler.accumulate(Diagnostic::TypeError {
                    actual,
                    expected: "an integer type".to_string(),
                    kind: TypeErrorKind::General,
                    function_environments_differ: false,
                    location,
                });
                return;
            },
        };

        // Now ensure the literal fits in the chosen kind
        self.check_int_fits(value, kind, location);
    }

    /// Try to default the given float to a F64, issuing an error if it is bound
    /// to a non-float type.
    fn try_default_float_to_f64(&mut self, type_variable: TypeVariableId, location: Location) {
        match Type::Variable(type_variable).follow(&self.bindings) {
            Type::Variable(id) => {
                self.bindings.insert(*id, Type::Primitive(PrimitiveType::Float(FloatKind::F64)));
            },
            Type::Primitive(PrimitiveType::Float(_)) => (),
            Type::Primitive(PrimitiveType::Error) => (),
            _ => {
                // Unification rejects non-float bindings for literal type variables,
                // so this arm is only reachable when the variable was bound to `Never`.
                let actual = self.type_to_string(&Type::Variable(type_variable));
                self.compiler.accumulate(Diagnostic::TypeError {
                    actual,
                    expected: "a float type".to_string(),
                    kind: TypeErrorKind::General,
                    function_environments_differ: false,
                    location,
                });
            },
        }
    }

    /// Collect all implicits in scope into a single Vec
    pub(super) fn collect_implicits_in_scope(&self) -> Vec<NameId> {
        self.implicits_in_scope().collect()
    }

    /// Each local implicit in scope, outermost first
    pub(super) fn implicits_in_scope(&self) -> impl Iterator<Item = NameId> + '_ {
        self.implicits.iter().flat_map(|scope| &scope.implicits_in_scope).copied()
    }

    /// Returns how many implicits the innermost scope has requested so far. This is passed to
    /// [Self::resolve_new_delayed_implicits] later on to resolve only those requested since.
    pub(super) fn implicits_mark(&self) -> ImplicitsMark {
        let mark = |scope: &ImplicitsContext| ImplicitsMark {
            delayed: scope.delayed_implicits.len(),
            found_immediately: scope.found_immediately.len(),
        };
        self.implicits.last().map(mark).unwrap_or_default()
    }

    /// Eagerly resolve the delayed implicits registered in the innermost scope since `previous`
    /// was snapshotted. Implicits that do not resolve to a unique impl now are left to be solved
    /// again on scope's end. No diagnostics are emitted.
    ///
    /// Returns the target types of the implicits that were resolved. Optional implicits are left
    /// out since they only check whether a value exists and their target isn't an argument of the call.
    pub(super) fn resolve_new_delayed_implicits(&mut self, previous: ImplicitsMark) -> Vec<Type> {
        // TODO: See if we can remove this method when we add eager solving of implicits
        let Some(scope) = self.implicits.last_mut() else { return Vec::new() };
        let found_immediately = previous.found_immediately.min(scope.found_immediately.len());
        let mut resolved: Vec<Type> = scope.found_immediately.drain(found_immediately..).collect();

        let delayed = previous.delayed.min(scope.delayed_implicits.len());
        let to_resolve = scope.delayed_implicits.drain(delayed..).collect::<Vec<_>>();
        if to_resolve.is_empty() {
            return resolved;
        }
        let implicits_in_scope = self.collect_implicits_in_scope();
        let mut unresolved = Vec::new();
        for implicit in to_resolve {
            let early = self.item.resolved_early_implicits.remove(&implicit.destination);
            match early.or_else(|| self.try_resolve_implicit(implicit, &implicits_in_scope)) {
                Some(target) if !implicit.optional => resolved.push(target),
                Some(_) => (),
                None => unresolved.push(implicit),
            }
        }

        self.implicits.last_mut().unwrap().delayed_implicits.extend(unresolved);
        resolved
    }

    /// Decide the environment of a closure, then resolve each implicit that was waiting on it
    fn run_closure_check(&mut self, check: PendingClosure, pending: &[PendingImplicit]) {
        self.with_implicits_in_scope(check.implicits_in_scope, |this| {
            let bound_at = check.environment_var.and_then(|id| this.environment_binding_sites.remove(&id));
            let site = check.environment_var.zip(bound_at);
            let (lambda, environment) = (check.lambda, &check.environment);
            this.check_for_closure(lambda, environment, check.self_name, check.is_move, pending, site);
        });
        if let Some(id) = check.environment_var {
            self.undecided_environments.remove(&id);
        }

        for (implicit, in_scope) in check.deferred {
            self.resolve_deferred(implicit, in_scope);
        }
        for dependent in check.dependents {
            self.resolve_dependent(dependent);
        }
    }

    /// Find a dictionary which was deferred until the environment it copies was decided
    fn resolve_deferred(&mut self, implicit: DelayedImplicit, in_scope: Vec<NameId>) {
        // A search that was discarded leaves the subject unbound
        let target = self.expr_types[&implicit.destination].clone();
        if self.undecided_subject(&target).is_none()
            && let Err(error) = self.find_implicit_value(implicit, &in_scope)
        {
            let error = self.implicit_error_diagnostic(error, &implicit);
            self.report_missing_implicit(Dependent::new(implicit, error, in_scope));
        }
    }

    /// Resolve an implicit which was waiting on a closure's environment, now that it is decided
    fn resolve_dependent(&mut self, dependent: Dependent) {
        let implicit = dependent.implicit;
        // On success the destination's type is replaced by the candidate's
        let target = self.expr_types[&implicit.destination].clone();
        match self.find_implicit_value(implicit, &dependent.implicits_in_scope) {
            // As at a call, the impl found decides the rows it left open
            Ok(()) if !implicit.optional => {
                let location = self.current_extended_context().expr_location(implicit.source);
                self.close_implicit_rows(&target, &[], location);
            },
            Ok(()) => (),
            // The environment is known by now, so the error names it
            Err(error) => {
                let error = self.implicit_error_diagnostic(error, &implicit);
                self.report_missing_implicit(Dependent::new(implicit, error, dependent.implicits_in_scope));
            },
        }
    }

    /// Try to resolve `implicit`, returning its target type from before resolution on success.
    fn try_resolve_implicit(&mut self, implicit: DelayedImplicit, implicits_in_scope: &[NameId]) -> Option<Type> {
        // On success the destination's type is replaced by the candidate's
        let target = self.expr_types[&implicit.destination].clone();
        self.find_implicit_value(implicit, implicits_in_scope).ok().map(|()| target)
    }

    /// If `typ` is still an unbound type variable, try to resolve any delayed implicits now since
    /// they may bind it, e.g. the element type of `Stream s a e` is only known once the impl is
    /// found. This is meant to be called where inference cannot continue without knowing `typ`,
    /// so the retry only costs anything where inference would otherwise fail.
    pub(super) fn poke_type_with_implicits(&mut self, typ: &Type) {
        let element = typ.reference_element(&self.bindings).map(|(_, element)| element);
        if matches!(self.follow_type(element.as_ref().unwrap_or(typ)), Type::Variable(_)) {
            self.resolve_delayed_implicits_early();
        }
    }

    /// Try to resolve every delayed implicit in every scope, using only the implicits visible in that
    /// scope. Unlike [Self::resolve_new_delayed_implicits], resolved implicits are left in their scope
    /// (tracked by `resolved_early_implicits`) so callers holding a [Self::implicits_mark]
    /// still see the same implicits after it. No diagnostics are emitted.
    fn resolve_delayed_implicits_early(&mut self) {
        let mut implicits_in_scope = Vec::new();
        for scope_index in 0..self.implicits.len() {
            implicits_in_scope.extend_from_slice(&self.implicits[scope_index].implicits_in_scope);

            for index in 0..self.implicits[scope_index].delayed_implicits.len() {
                let implicit = self.implicits[scope_index].delayed_implicits[index];
                if self.item.resolved_early_implicits.contains_key(&implicit.destination) {
                    continue;
                }
                if let Some(target) = self.try_resolve_implicit(implicit, &implicits_in_scope) {
                    self.item.resolved_early_implicits.insert(implicit.destination, target);
                }
            }
        }
    }

    /// Try to resolve the delayed implicits the innermost scope requested since `previous`, leaving
    /// them in place like [Self::resolve_delayed_implicits_early]. We do this before checking a
    /// call's function argument since an implicit such as `{Stream s a e}` decided by an earlier
    /// argument can fix the type of the function's parameter. Otherwise checking the function
    /// would guess that type first (auto-ref of an unbound place pins it to a non-reference).
    pub(super) fn resolve_call_implicits_early(&mut self, previous: ImplicitsMark) {
        let Some(scope) = self.implicits.last() else { return };
        let start = previous.delayed.min(scope.delayed_implicits.len());
        if start == scope.delayed_implicits.len() {
            return;
        }
        let implicits_in_scope = self.collect_implicits_in_scope();
        for index in start..self.implicits.last().unwrap().delayed_implicits.len() {
            let implicit = self.implicits.last().unwrap().delayed_implicits[index];
            if implicit.optional || self.item.resolved_early_implicits.contains_key(&implicit.destination) {
                continue;
            }
            if let Some(target) = self.try_resolve_implicit(implicit, &implicits_in_scope) {
                self.item.resolved_early_implicits.insert(implicit.destination, target);
            }
        }
    }

    /// Find an implicit value & modify the current cst to insert the implicit if found,
    /// or report an error otherwise.
    ///
    /// Accepts `implicits_in_scope` as a parameter to avoid repeated work collecting it
    /// across nested & repeated calls.
    pub(super) fn find_implicit_value(
        &mut self, implicit: DelayedImplicit, implicits_in_local_scope: &[NameId],
    ) -> Result<(), ImplicitError> {
        let result = self.search_implicit(implicit, implicits_in_local_scope, SearchMode::Find);
        // Only a search which fails as it is may add parameters to the function
        if result.is_ok() || self.assumptions.is_none() {
            return result;
        }
        self.item.failed_implicit_searches.remove(&implicit.destination);
        self.fix_signature_variables(&self.expr_types[&implicit.destination].clone());
        self.search_implicit(implicit, implicits_in_local_scope, SearchMode::Assume)
    }

    /// Search for the value of `implicit` once, in the given mode
    fn search_implicit(
        &mut self, implicit: DelayedImplicit, in_scope: &[NameId], mode: SearchMode,
    ) -> Result<(), ImplicitError> {
        let fuel = SearchFuel { remaining: 8, goal_size: usize::MAX };
        let mut found = TypeBindings::default();

        // The parameters added to the function are in scope throughout it
        let with_inferred;
        let in_scope = if self.item.inferred_implicits.is_empty() {
            in_scope
        } else {
            // One added before the function was checked is a parameter in scope as well
            let inferred = self.item.inferred_implicits.iter().filter(|name| !in_scope.contains(name));
            with_inferred = in_scope.iter().chain(inferred).copied().collect::<Vec<_>>();
            &with_inferred
        };

        // Local implicits' types may still be refined, so only searches without them are cached
        let cacheable = in_scope.is_empty() && mode != SearchMode::Assume;
        if cacheable
            && let Some(error) = self.item.failed_implicit_searches.get(&implicit.destination)
            && error.target_type() == &self.expr_types[&implicit.destination].follow_all(&self.bindings)
        {
            return Err(error.clone());
        }

        let mut search = Search { in_scope, mode, cacheable };
        let needs = match self.find_implicit_value_inner(implicit, &mut search, &mut found, fuel) {
            Ok(needs) => needs,
            Err(error) => {
                if search.cacheable && !matches!(error, ImplicitError::Multiple(..)) {
                    self.item.failed_implicit_searches.insert(implicit.destination, error.clone());
                }
                return Err(error);
            },
        };
        self.bindings.extend(found);

        if let Some(assumptions) = &mut self.assumptions {
            assumptions.extend(needs);
        }
        Ok(())
    }

    fn find_implicit_value_inner(
        &mut self, implicit: DelayedImplicit, search: &mut Search, type_bindings: &mut TypeBindings,
        goal_fuel: SearchFuel,
    ) -> Result<Vec<Assumption>, ImplicitError> {
        let implicits_in_local_scope = search.in_scope;
        let target_type = self.expr_types[&implicit.destination].clone();
        let target_type = target_type.follow_all_two(&self.bindings, type_bindings);
        let Some(fuel) = goal_fuel.spend_on(&target_type) else { return Err(ImplicitError::NotFound(target_type)) };

        let parameter_index = implicit.parameter_index;
        let function = implicit.source;
        let destination = implicit.destination;

        // Searching with unbound type variables could bind them to whichever impl happens to
        // match, which can change the inferred type of types in optional implicits.
        if implicit.optional && self.has_unbound_type_variables_besides_impl(&target_type) {
            return Err(ImplicitError::NotFound(target_type));
        }

        // An unknown impl type argument of a dictionary which may be widened is left unlinked from that of the
        // implicit found until it is known whether any effects are widened. See [Self::coerce_dictionary].
        let may_widen = !implicit.method_dictionary && self.trait_has_effect_args(&target_type);
        let search_type = may_widen.then(|| self.unlinked_dictionary_type(&target_type, &target_type)).flatten();
        let search_type = search_type.as_ref().unwrap_or(&target_type);

        // If every argument of the target type is an unbound type variable, any implicit
        // of the same constructor will match. This happens often when types aren't known
        // so detect this and end early with a helpful error if there is >1 implicit.
        let unbound = self.type_args_all_unbound(&target_type);

        if let Some(lambda) = self.undecided_environment_subject(&target_type) {
            search.cacheable = false;
            return self.defer_environment_dictionary(lambda, target_type, implicit, search);
        }

        // The compiler provides every `Drop`, and the `Copy` of a function
        if let Some(builtin) = self.builtin_impl(&target_type, function, implicits_in_local_scope) {
            search.cacheable = false;
            return self.provide_builtin_dictionary(builtin, target_type, implicit, type_bindings);
        }

        // Each matching implicit candidate we find. We're hoping this will be exactly 1 item
        let mut candidates = Vec::new();

        for name in implicits_in_local_scope.iter().copied() {
            if candidates.len() > MULTIPLE_MATCHING_IMPLS_CUTOFF {
                // Multiple matching impls, don't waste time looking for more.
                // There are many Eq impls we could waste time on for example.
                break;
            }

            let name_type = self.name_types[&name].follow_two(type_bindings, &self.bindings);

            let origin = Origin::Local(name);
            let name = self.current_extended_context()[name].clone();
            self.check_implicit_candidate(
                name_type,
                None,
                search_type,
                name,
                origin,
                &mut candidates,
                parameter_index,
                function,
                search,
                type_bindings,
                fuel,
            );
        }

        // Need to check globally visible implicits separately
        if candidates.len() <= MULTIPLE_MATCHING_IMPLS_CUTOFF
            && let Some(item) = self.current_item
        {
            let visible_implicits = VisibleImplicits(item.source_file).get(self.compiler);

            if unbound && !visible_implicits.at_most_1_candidate(&target_type) {
                return Err(ImplicitError::Ambiguous(target_type));
            }

            let named_impl = self.impl_named_by(&target_type);
            let coherent = self.coherent_impl_for(&target_type);
            let rigid_subject = self.subject_is_rigid_type(&target_type);

            let mut try_candidate = |name: &Name, name_id: &TopLevelName| {
                if candidates.len() > MULTIPLE_MATCHING_IMPLS_CUTOFF {
                    // Multiple matching impls, don't waste time looking for more.
                    // There are many Eq impls we could waste time on for example.
                    return true;
                }

                // Types of items in this SCC aren't generalized yet and may still be refined
                if self.item_types.contains_key(name_id) {
                    search.cacheable = false;
                    self.item.scc_candidates_tried += 1;
                }
                let (name_type, impl_bindings) = self.type_and_bindings_of_top_level_name(name_id);

                let origin = Origin::TopLevelDefinition(*name_id);
                self.check_implicit_candidate(
                    name_type,
                    impl_bindings,
                    search_type,
                    name.clone(),
                    origin,
                    &mut candidates,
                    parameter_index,
                    function,
                    search,
                    type_bindings,
                    fuel,
                );
                false
            };
            match (&named_impl, &coherent) {
                (Some((name, impl_name)), _) | (None, Some(Some((name, impl_name)))) => {
                    _ = try_candidate(name, impl_name)
                },
                (None, Some(None)) => (),
                (None, None) if rigid_subject => {
                    visible_implicits.iter_impls_of_any_type(&target_type, &mut try_candidate)
                },
                (None, None) => visible_implicits.iter_possibly_matching_impls(&target_type, &mut try_candidate),
            }
        }

        // Impls for both `fn` and `once fn` match a closure that isn't decided to be either yet.
        // We can always make it a `once fn` since that only gives up calling it more than once.
        if candidates.len() > 1 && self.decide_once(&target_type) {
            return self.find_implicit_value_inner(implicit, search, type_bindings, goal_fuel);
        }

        // No impl was written for this type, but it may not need one
        if candidates.is_empty()
            && let Some(builtin) = self.fallback_impl(&target_type, function, implicits_in_local_scope)
        {
            search.cacheable = false;
            return self.provide_builtin_dictionary(builtin, target_type, implicit, type_bindings);
        }

        if candidates.is_empty() {
            if search.mode == SearchMode::Assume && self.can_assume(&target_type, implicit.optional) {
                let assumption = Assumption { target: target_type, destination };
                return Ok(vec![assumption]);
            }
            Err(ImplicitError::NotFound(target_type))
        } else if candidates.len() == 1 {
            let mut candidate = candidates.remove(0);
            let location = function.locate(self);
            let needs = std::mem::take(&mut candidate.needs);
            self.create_implicit_argument_expr(candidate, destination, may_widen, location, type_bindings);
            Ok(needs)
        } else {
            Err(ImplicitError::Multiple(candidates, target_type))
        }
    }

    /// Returns the first argument of `target` if it is an application of the trait `trait_`
    pub(super) fn trait_subject(&self, target: &Type, trait_: TopLevelName) -> Option<Type> {
        let (name, args) = target.definition_head(&self.bindings)?;
        if name != trait_ {
            return None;
        }
        args?.first().cloned()
    }

    /// Make each function type within `typ` a `once fn` if it isn't already decided to be one
    /// or not. Returns false if there were none.
    fn decide_once(&mut self, typ: &Type) -> bool {
        let mut undecided = Vec::new();
        typ.for_each_subterm(&self.bindings, &mut |typ, bindings| {
            if let Type::Function(function) = typ
                && let Type::Variable(id) = function.once.follow(bindings)
            {
                undecided.push(*id);
            }
        });
        for id in &undecided {
            self.bindings.insert(*id, Type::ONCE);
        }
        !undecided.is_empty()
    }

    /// The dictionary the compiler provides for `target`, if the head of its type decides it
    fn builtin_impl(&mut self, target: &Type, locator: ExprId, in_scope: &[NameId]) -> Option<BuiltinDictionary> {
        if let Some((marker, subject)) = self.marker_subject(target) {
            let location = locator.locate(self);
            let decided = self.structural_marker(marker, &subject, &location, in_scope);
            return decided.unwrap_or(false).then_some(BuiltinDictionary::Marker);
        }
        let (is_copy, subject) = self.copy_or_drop_subject(target)?;
        if !is_copy {
            return Some(BuiltinDictionary::Drop);
        }
        let is_function = matches!(self.follow_type(&subject), Type::Function(_));
        (is_function && self.type_is_copy_in(&subject, locator.locate(self), in_scope))
            .then_some(BuiltinDictionary::Copy)
    }

    /// The lambda whose undecided environment `target` copies, or `None` if in another item
    fn undecided_environment_subject(&mut self, target: &Type) -> Option<Option<ExprId>> {
        if self.undecided_environments.is_empty() {
            return None;
        }
        let copy = self.copy_trait().0;
        let subject = self.trait_subject(target, copy)?;
        let subject = self.copied_part(&subject);
        self.undecided_environment(&subject)?;
        let lambda = self.pending_closure_of(&subject).map(|closure| closure.lambda);
        // The body and branches of a `handle` run in place, so nothing copies them
        let is_handle = lambda.is_some_and(|lambda| self.item.handle_lambdas.contains(&lambda));
        (!is_handle).then_some(lambda)
    }

    /// If `target` is `Copy t` or `Drop t` where `t` is still unknown, returns `t`
    fn undecided_subject(&mut self, target: &Type) -> Option<TypeVariableId> {
        let (_, subject) = self.copy_or_drop_subject(target)?;
        match self.follow_type(&subject) {
            Type::Variable(id) => Some(*id),
            _ => None,
        }
    }

    /// Defer the dictionary for a `Copy` of a lambda whose environment isn't decided yet
    fn defer_environment_dictionary(
        &mut self, lambda: Option<ExprId>, target: Type, implicit: DelayedImplicit, search: &Search,
    ) -> Result<Vec<Assumption>, ImplicitError> {
        let closure = lambda.and_then(|lambda| self.pending_closure(lambda));
        // What a closure captures by value may only be known once it is borrow checked
        let unknown = closure.is_some_and(|closure| closure.captures_undecided()) && search.mode != SearchMode::Probe;
        if !unknown {
            let location = implicit.destination.locate(self);
            let environment = closure.map(|closure| closure.environment.clone());
            let copy = environment.and_then(|environment| self.pending_closure_is_copy(&environment, &location));
            if copy != Some(true) {
                return Err(ImplicitError::NotFound(target));
            }
        }
        let deferred = (implicit, search.in_scope.to_vec());
        match lambda {
            Some(lambda) => self.pending_closure_mut(lambda).expect("its closure is pending").deferred.push(deferred),
            None => self.item.foreign_dependents.push(deferred),
        }
        Ok(Vec::new())
    }

    /// Returns `Copy t` if `t` is copied bit for bit, or a marker each field of `t` has
    fn fallback_impl(&mut self, target: &Type, locator: ExprId, in_scope: &[NameId]) -> Option<BuiltinDictionary> {
        if let Some((marker, subject)) = self.marker_subject(target) {
            // An impl written for the type decides it, even where the impl does not hold
            if matches!(self.coherent_impl_for(target), Some(Some(_))) {
                return None;
            }
            let location = locator.locate(self);
            let derived = self.derived_marker(marker, &subject, &location, in_scope);
            return derived.unwrap_or(false).then_some(BuiltinDictionary::Marker);
        }
        let copy = self.copy_trait().0;
        let subject = self.trait_subject(target, copy)?;
        self.is_trivially_copy(&subject).then_some(BuiltinDictionary::Copy)
    }

    /// If `target` is `Copy t` or `Drop t`, returns whether it is `Copy` along with `t`
    pub(super) fn copy_or_drop_subject(&mut self, target: &Type) -> Option<(bool, Type)> {
        let copy = self.copy_trait().0;
        if let Some(subject) = self.trait_subject(target, copy) {
            return Some((true, subject));
        }
        let drop = self.drop_trait().0;
        self.trait_subject(target, drop).map(|subject| (false, subject))
    }

    /// If `target` already names an exact impl, return it.
    fn impl_named_by(&self, target: &Type) -> Option<(Name, TopLevelName)> {
        let impl_name = target.impl_arg(&self.bindings, self.compiler)?.impl_data_name(&self.bindings)?;
        Some(self.named_impl(impl_name))
    }

    /// An impl along with its name
    fn named_impl(&self, impl_name: TopLevelName) -> (Name, TopLevelName) {
        let (_, context) = GetItem(impl_name.top_level_item).get(self.compiler);
        (context[impl_name.local_name_id].clone(), impl_name)
    }

    /// What copying a value of `typ` copies, which is the environment of a function
    pub(super) fn copied_part(&self, typ: &Type) -> Type {
        match self.follow_type(typ) {
            Type::Function(function) => function.environment.clone(),
            _ => typ.clone(),
        }
    }

    /// The impl a target of a `#coherent` trait must have, or `Some(None)` if none is written
    fn coherent_impl_for(&self, target: &Type) -> Option<Option<(Name, TopLevelName)>> {
        let (trait_, args) = target.trait_application(&self.bindings, self.compiler)?;
        if !trait_.is_coherent() {
            return None;
        }
        let key = TypeKey::from_type(&args?.first()?.follow_all(&self.bindings))?;
        let impl_name = coherent_impl(trait_.id(), &key, self.compiler);
        Some(impl_name.map(|impl_name| self.named_impl(impl_name)))
    }

    /// True if the first argument of the trait `target` is a generic of kind type, in which case
    /// no impl for a type with a known head can match it. Generics of effect rows are excluded
    /// since they may still unify with an effect.
    pub(super) fn subject_is_rigid_type(&mut self, target: &Type) -> bool {
        let Some((trait_, Some(args))) = target.definition_head(&self.bindings) else { return false };
        let rigid = |subject: &Type| match self.follow_type(subject) {
            Type::Generic(_) => true,
            Type::Variable(id) => self.is_fixed(*id),
            _ => false,
        };
        if !args.first().is_some_and(rigid) {
            return false;
        }
        let compiler = self.compiler;
        *self.type_subject_traits.entry(trait_).or_insert_with(|| {
            TraitDefinition::get(trait_, compiler).is_some_and(|trait_| {
                trait_.definition().generics.first().is_some_and(|generic| kind_of_generic_param(generic) == Kind::Type)
            })
        })
    }

    /// Fill in `implicit`, of the trait type `target`, with the compiler-provided dictionary `builtin`
    fn provide_builtin_dictionary(
        &mut self, builtin: BuiltinDictionary, target: Type, implicit: DelayedImplicit,
        type_bindings: &mut TypeBindings,
    ) -> Result<Vec<Assumption>, ImplicitError> {
        let destination = implicit.destination;
        let Some(impl_index) = self.trait_definition(&target).map(|definition| definition.impl_generic_index()) else {
            return Err(ImplicitError::NotFound(target));
        };

        // A dictionary the compiler provides has no impl data
        if let Type::Application(_, args) = &target
            && let Some(arg) = args.get(impl_index)
            && let Type::Variable(id) = arg.follow_two(&self.bindings, type_bindings)
        {
            type_bindings.insert(id, Type::UNIT);
        }
        let context = self.current_extended_context_mut();
        context.insert_expr(destination, cst::Expr::Literal(cst::Literal::Unit));
        context.insert_builtin_dictionary(destination, builtin);
        self.expr_types.insert(destination, target);
        Ok(Vec::new())
    }

    /// True if `expr` is a dictionary the compiler provided
    pub(super) fn is_builtin_dictionary(&self, expr: ExprId) -> bool {
        self.current_extended_context().builtin_dictionary(expr).is_some()
    }

    /// True if `target` has an unbound type variable outside of the impl data argument of a trait type,
    /// which is expected to be unbound until an impl is found.
    pub(super) fn has_unbound_type_variables_besides_impl(&self, target: &Type) -> bool {
        // Neither an undecided environment nor a fixed type is decided by the impl found
        let is_pending = |id: TypeVariableId| self.is_undecided_environment(id) || self.is_fixed(id);
        match target.trait_application(&self.bindings, self.compiler) {
            Some((trait_, Some(args))) => {
                // The impl found decides the trait's effect args, the same as it does the impl arg
                let impl_index = trait_.impl_generic_index();
                let effects = trait_.effect_generics();
                let mut args = args.iter().enumerate();
                args.any(|(i, arg)| {
                    i != impl_index
                        && !effects.get(i).unwrap_or(false)
                        && arg.has_unbound_type_variables_besides(&self.bindings, &is_pending)
                })
            },
            _ => target.has_unbound_type_variables_besides(&self.bindings, &is_pending),
        }
    }

    /// True if a `Type::Application`'s arguments are all unbound (false for non-type applications).
    /// An effect-kind argument counts as unbound if its row is still fully open (no concrete effects).
    fn type_args_all_unbound(&self, target: &Type) -> bool {
        let Some((_ctor, args)) = target.as_application() else { return false };
        args.iter().all(|arg| match arg {
            Type::Variable(id) => !self.is_fixed(*id),
            Type::Effects(Some(entries)) => entries.iter().all(|effect| matches!(effect, Type::Variable(_))),
            _ => false,
        })
    }

    /// Check if the given `implicit_type` matches the `target_type` directly, or if it can be
    /// called as a function to produce the target type. If either are true, push the candidate to
    /// the candidates list.
    ///
    /// TODO: Way too many parameters.
    fn check_implicit_candidate(
        &mut self, implicit_type: Type, instantiation_bindings: Option<Vec<Type>>, target_type: &Type, name: Name,
        origin: Origin, candidates: &mut Vec<Candidate>, parameter_index: usize, function: ExprId, search: &mut Search,
        type_bindings: &TypeBindings, fuel: SearchFuel,
    ) {
        match self.implicit_type_matches(&implicit_type, target_type, type_bindings) {
            ImplicitMatch::NoMatch => (),
            ImplicitMatch::MatchedAsIs(type_bindings) => {
                candidates.push(Candidate {
                    name,
                    origin,
                    instantiation_bindings,
                    type_bindings,
                    typ: implicit_type,
                    arguments: Vec::new(),
                    needs: Vec::new(),
                });
            },
            ImplicitMatch::Call(function_type, mut type_bindings) => {
                // TODO: Make this algorithm iterative instead of recursive
                let mut arguments = Vec::new();
                let mut needs = Vec::new();
                for parameter in &function_type.parameters {
                    if parameter.is_implicit {
                        let arg_type = parameter.typ.clone();
                        let arg_location = function.locate(self);
                        let destination = self.push_expr(cst::Expr::Error, arg_type, arg_location);

                        let implicit = DelayedImplicit::new(function, destination, parameter_index);

                        if let Ok(found) = self.find_implicit_value_inner(implicit, search, &mut type_bindings, fuel) {
                            needs.extend(found);
                            arguments.push(cst::Argument::implicit(destination));
                        }
                    }
                }
                if arguments.len() == function_type.parameters.len() {
                    candidates.push(Candidate {
                        name,
                        origin,
                        instantiation_bindings,
                        type_bindings,
                        typ: implicit_type,
                        arguments,
                        needs,
                    });
                }
            },
        }
    }

    /// Given the type of an implicit value, and the target type to search for, return whether the
    /// given implicit is a match for the target type, whether it can produce such a type by
    /// calling it as a function, or whether there is no match.
    ///
    /// A dictionary with narrower effect args than the target type matches. Either it is coerced to
    /// the target type, or it is a method's dictionary, whose call is passed evidence for the
    /// dictionary's own effects.
    fn implicit_type_matches(
        &mut self, implicit_type: &Type, target_type: &Type, type_bindings: &TypeBindings,
    ) -> ImplicitMatch {
        // TODO: These shouldn't be large in practice (they should be empty unless this is a
        // recursive call) but we should try to reduce the number of clones since this happens for
        // every candidate. Reducing the number of candidates beforehand (e.g. keying them) would also help.
        let mut fresh_bindings = type_bindings.clone();

        if self.subtype_widening(implicit_type, target_type, &mut fresh_bindings).is_ok() {
            ImplicitMatch::MatchedAsIs(fresh_bindings)
        } else if let Type::Function(f) = implicit_type {
            let mut fresh_bindings = type_bindings.clone();

            if self.subtype_widening(&f.return_type, target_type, &mut fresh_bindings).is_ok() {
                ImplicitMatch::Call(f.clone(), fresh_bindings)
            } else {
                ImplicitMatch::NoMatch
            }
        } else {
            ImplicitMatch::NoMatch
        }
    }

    /// Create a [Diagnostic] from the given [ImplicitError]
    pub(super) fn implicit_error_diagnostic(&mut self, error: ImplicitError, implicit: &DelayedImplicit) -> Diagnostic {
        let (index, function) = (implicit.parameter_index, implicit.source);
        match error {
            ImplicitError::NotFound(typ) => self.no_implicit_found_error(&typ, index, function),
            ImplicitError::Ambiguous(typ) => self.ambiguous_implicits_error(&typ, index, function),
            ImplicitError::Multiple(candidates, typ) => {
                self.multiple_matching_implicits_error(candidates, &typ, index, function)
            },
        }
    }

    // error: No implicit found for parameter N of type T
    fn no_implicit_found_error(&self, implicit_type: &Type, parameter_index: usize, function: ExprId) -> Diagnostic {
        let function_name = self.try_get_name(function);
        let location = function.locate(self);
        // Only the compiler calls this function, to coerce a function to a `par` function
        if self.is_par_borrow(function)
            && let Type::Application(_, arguments) = self.follow_type(implicit_type)
        {
            let captures = self.type_to_string(&arguments[0]);
            return Diagnostic::ParFunctionNotSend { captures, location };
        }
        let type_string = self.type_to_string(implicit_type);
        Diagnostic::NoImplicitFound { type_string, function_name, parameter_index, location, suggestions: Vec::new() }
    }

    // error: Implicit type T is ambiguous, type annotations needed
    fn ambiguous_implicits_error(&self, implicit_type: &Type, parameter_index: usize, function: ExprId) -> Diagnostic {
        let type_string = self.type_to_string(implicit_type);
        let function_name = self.try_get_name(function);
        let location = function.locate(self);
        Diagnostic::AmbiguousImplicit { type_string, function_name, parameter_index, location }
    }

    // error: Multiple implicits found for parameter N of type T
    fn multiple_matching_implicits_error(
        &self, matching: Vec<Candidate>, implicit_type: &Type, parameter_index: usize, function: ExprId,
    ) -> Diagnostic {
        let type_string = self.type_to_string(implicit_type);
        let function_name = self.try_get_name(function);
        let location = function.locate(self);

        let mut matches = mapvec(matching, |candidate| candidate.name);
        if matches.len() > MULTIPLE_MATCHING_IMPLS_CUTOFF {
            matches.truncate(MULTIPLE_MATCHING_IMPLS_CUTOFF);
            matches.push(Arc::new("..".to_string()));
        }

        Diagnostic::MultipleImplicitsFound { matches, type_string, function_name, parameter_index, location }
    }

    /// If `error` is `NoImplicitFound`, populate its `suggestions` field with
    /// out-of-scope implicits that match the missing type. This is done separately
    /// to avoid unnecessary work if the initial error is later fixed by defaulting
    /// integer/float type variables.
    fn try_attach_import_suggestions(&mut self, implicit: &DelayedImplicit, error: &mut Diagnostic) {
        let Diagnostic::NoImplicitFound { suggestions, .. } = error else { return };
        let target = self.expr_types[&implicit.destination].clone();
        *suggestions = self.collect_import_suggestions(&target);
    }

    /// Search out-of-scope implicits for "did you mean to import X.Y?" hints.
    ///
    /// Excludes unrelated user crates to limit the search space.
    pub(super) fn collect_import_suggestions(&mut self, target_type: &Type) -> Vec<ImportSuggestion> {
        // TODO: Is the `or N more` at the end of the note message useful?
        const SUGGESTION_CAP: usize = 5;

        let Some(item) = self.current_item else { return Vec::new() };
        // Follow the bindings first since we collect crates from the type's structure, which
        // bound variables would hide
        let target_type = &target_type.follow_all(&self.bindings);

        // Any impl of the trait would match an unknown type, so a suggestion would be arbitrary
        if self.type_args_all_unbound(target_type) {
            return Vec::new();
        }
        // The impl of a coherent trait is found whether or not it is imported
        if self.coherent_impl_for(target_type).is_some() {
            return Vec::new();
        }

        // Skip names already visible in the current file so we don't suggest imports the user already has.
        let visible = VisibleImplicits(item.source_file).get(self.compiler);
        let mut skip = BTreeSet::new();
        visible.iter_possibly_matching_impls(target_type, |_, top_level_name| {
            skip.insert(*top_level_name);
            false
        });
        // Candidate crates: stdlib + crates that define types referenced by target_type.
        let mut candidate_crates = BTreeSet::new();
        candidate_crates.insert(CrateId::STDLIB);
        collect_user_defined_crates(target_type, &mut candidate_crates);

        let mut suggestions = Vec::new();
        for crate_id in &candidate_crates {
            let Some(crate_) = GetCrate(*crate_id).get(self.compiler) else { continue };
            for (module_path, source_file_id) in crate_.importable_modules() {
                let exports = ExportedDefinitions(source_file_id).get(self.compiler);

                for (name, top_level_name) in &exports.definitions {
                    // Skip re-exports so each implicit is only suggested from its defining module
                    if skip.contains(top_level_name) || top_level_name.top_level_item.source_file != source_file_id {
                        continue;
                    }

                    let (item, _ctx) = GetItem(top_level_name.top_level_item).get(self.compiler);
                    let TopLevelItemKind::Definition(definition) = &item.kind else { continue };
                    if !definition.implicit {
                        continue;
                    }

                    let (name_type, _) = self.type_and_bindings_of_top_level_name(top_level_name);

                    if matches!(
                        self.implicit_type_matches(&name_type, target_type, &TypeBindings::default()),
                        ImplicitMatch::NoMatch
                    ) {
                        continue;
                    }

                    suggestions.push(ImportSuggestion {
                        qualified_path: crate::paths::format_module_path(&crate_.name, module_path, name),
                        location: top_level_name.location(self.compiler),
                    });
                    if suggestions.len() >= SUGGESTION_CAP {
                        return suggestions;
                    }
                }
            }
        }

        suggestions
    }

    /// Probe whether a delayed implicit's target type could match at least one of the given
    /// local implicit names. Used by `pop_implicits_scope` to decide whether the implicit must
    /// be resolved at this scope (because a local name is a candidate) or can be bubbled up to
    /// the parent (because no local name could possibly satisfy it).
    fn delayed_implicit_could_match_local(&mut self, implicit: &DelayedImplicit, local_implicits: &[NameId]) -> bool {
        let target_type = self.expr_types[&implicit.destination].clone();
        let target_type = target_type.follow_all(&self.bindings);
        let target_ctor = target_type.as_application().map(|(c, _)| c.clone());
        let no_bindings = TypeBindings::default();

        for name in local_implicits {
            let name_type = self.name_types[name].follow_two(&no_bindings, &self.bindings);
            if !matches!(self.implicit_type_matches(&name_type, &target_type, &no_bindings), ImplicitMatch::NoMatch) {
                return true;
            }
            // Same ability constructor as the target: the local may chain through a global function
            // impl like `eq_ref: {Eq t} -> Eq (ref t)` to reach the target. Bubbling past this
            // scope would drop the local and break the chain.
            if let (Some(tc), Some((lc, _))) = (&target_ctor, name_type.as_application())
                && tc.as_ref() == lc.as_ref()
            {
                return true;
            }
        }
        false
    }

    /// Try to add the given implicit into scope
    pub(super) fn add_implicit(&mut self, id: PatternId) {
        let name = match &self.current_extended_context()[id] {
            Pattern::Error => return,
            Pattern::Variable(name) => *name,
            Pattern::TypeAnnotation(inner_id, _) => return self.add_implicit(*inner_id),
            _ => {
                let location = id.locate(self);
                self.compiler.accumulate(Diagnostic::ImplicitNotAVariable { location });
                return;
            },
        };
        self.add_implicit_name(name);
    }

    /// Add the given implicit into scope
    pub(super) fn add_implicit_name(&mut self, name: NameId) {
        self.implicits.last_mut().unwrap().implicits_in_scope.push(name);
    }

    /// Given:
    /// - A function `f`
    /// - `implicits_added = [None, Some(i), None]` (e.g.)
    /// - `argument_types = [t, u, v]`
    ///
    /// Create:
    /// `fn (a: t) (c: v) -> f a {i} c`
    pub(super) fn create_closure_wrapper_for_implicit(
        &mut self, function: ExprId, implicits_added: Vec<Option<ExprId>>, argument_types: Vec<ParameterType>,
    ) -> cst::Expr {
        let mut parameters = Vec::new();
        let mut arguments = Vec::new();

        for (implicit, arg_type) in implicits_added.into_iter().zip(argument_types) {
            match implicit {
                // We want new implicit arguments to be in the call but not the lambda parameters
                Some(arg) => {
                    arguments.push(cst::Argument::implicit(arg));
                },
                None => {
                    let location = function.locate(self);
                    let (var_path, var_name) = self.fresh_variable("p", arg_type.typ.clone(), location.clone());

                    let pattern = self.push_pattern(cst::Pattern::Variable(var_name), location.clone());
                    let expr = self.push_expr(cst::Expr::Variable(var_path), arg_type.typ, location);

                    arguments.push(cst::Argument { is_implicit: arg_type.is_implicit, expr });
                    parameters.push(cst::Parameter::with_implicit(pattern, arg_type.is_implicit));
                },
            }
        }

        self.create_call_wrapper_lambda(function, parameters, arguments)
    }

    /// Build `fn parameters.. -> function arguments..`, a lambda forwarding to `function`.
    ///
    /// `function` is the id being replaced by the wrapper, so its contents are copied to a fresh
    /// id first. The new expressions are typed [Type::ERROR] since cst_traversal overwrites them
    /// when it re-checks the wrapper.
    pub(super) fn create_call_wrapper_lambda(
        &mut self, function: ExprId, parameters: Vec<cst::Parameter>, arguments: Vec<cst::Argument>,
    ) -> cst::Expr {
        let location = function.locate(self);
        let expr = self.current_extended_context()[function].clone();
        let function = self.push_expr(expr, Type::ERROR, location.clone());

        let body = cst::Expr::Call(cst::Call { function, arguments });
        let body = self.push_expr(body, Type::ERROR, location);

        // The wrapper stands in for the function so it must own the function rather than a reference to it
        cst::Expr::Lambda(cst::Lambda { is_move: true, ..cst::Lambda::new(parameters, body) })
    }

    /// Creates a new expression referring to the given implicit value.
    /// - 0 arguments: The expression is a variable
    /// - 1+ arguments: The expression is a function call to the given name, using the given arguments.
    /// `may_widen` is true if the dictionary created may be coerced to the target type's wider effect args
    fn create_implicit_argument_expr(
        &mut self, candidate: Candidate, destination: ExprId, may_widen: bool, location: Location,
        type_bindings: &mut TypeBindings,
    ) {
        let path = self.push_path(
            cst::Path::ident(candidate.name.clone(), location.clone()),
            candidate.typ.clone(),
            location.clone(),
        );
        let variable = cst::Expr::Variable(path);

        // Row subtyping may have accepted a dictionary whose trait effect args are narrower than
        // the parameter's. The Mir builder should adapt the dictionary to the parameter's type.
        let target_type = &self.expr_types[&destination];
        let dictionary_target = may_widen.then(|| target_type.clone());

        // Commit type bindings from any prior try_unify calls made to find this implicit
        *type_bindings = candidate.type_bindings;

        let context = self.current_extended_context_mut();
        context.insert_path_origin(path, candidate.origin);

        // And remember the generic instantiation (if there was one) of any generic implicits
        // so the Mir builder can pick this up and mark it for monomorphization.
        if let Some(bindings) = candidate.instantiation_bindings {
            context.insert_instantiation(path, bindings);
        }

        let (expr, typ) = if candidate.arguments.is_empty() {
            (variable, candidate.typ)
        } else {
            let return_type = candidate.typ.return_type().unwrap().clone();
            let function = self.push_expr(variable, candidate.typ, location.clone());
            let call = cst::Expr::Call(cst::Call { function, arguments: candidate.arguments });
            (call, return_type)
        };

        self.current_extended_context_mut().insert_expr(destination, expr);
        if let Some(target_type) = dictionary_target {
            self.record_dictionary_coercion(destination, &typ, &target_type);
        }
        self.expr_types.insert(destination, typ);
    }
}

/// A failed implicit search along with the followed target type
#[derive(Clone)]
pub(super) enum ImplicitError {
    NotFound(Type),
    Ambiguous(Type),
    Multiple(Vec<Candidate>, Type),
}

impl ImplicitError {
    fn target_type(&self) -> &Type {
        match self {
            ImplicitError::NotFound(typ) | ImplicitError::Ambiguous(typ) | ImplicitError::Multiple(_, typ) => typ,
        }
    }
}

/// Candidates when searching for an implicit value.
/// Contains the name, origin, instantiation type bindings, type for the implicit, along with any arguments to
/// call it with (if any) if we should call this implicit for its return value.
#[derive(Clone)]
pub(super) struct Candidate {
    name: Name,
    origin: Origin,
    instantiation_bindings: Option<Vec<Type>>,
    typ: Type,

    /// Bindings to commit to the current context on success.
    type_bindings: TypeBindings,

    /// Arguments to call this implicit with (if any) if it is an implicit function
    /// we want to call for its return value.
    arguments: Vec<cst::Argument>,

    /// The assumptions its arguments rely on, which only apply if it is chosen
    needs: Vec<Assumption>,
}

/// How a search treats what it can't find right now
#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    /// Defers what must wait for a type to be known
    Find,
    /// As [Self::Find], and what no impl matches may become a parameter of the function
    Assume,
    /// Only checks whether a value exists, deferring nothing
    Probe,
}

/// What every goal of one search shares
struct Search<'a> {
    in_scope: &'a [NameId],
    mode: SearchMode,
    /// False once the result depends on something which may still change
    cacheable: bool,
}

enum ImplicitMatch {
    NoMatch,
    MatchedAsIs(TypeBindings),
    Call(Shared<FunctionType>, TypeBindings),
}

/// Which `actual` implicits `expected` omits and whether `expected` has leftovers, or `None` if it has too few
fn missing_implicits(
    actual: impl Iterator<Item = bool>, expected: impl Iterator<Item = bool>,
) -> Option<(Vec<bool>, bool)> {
    let mut expected = expected.peekable();
    let missing = actual.map(|is_implicit| {
        if is_implicit && expected.peek().is_none_or(|expected| !expected) {
            Some(true)
        } else {
            expected.next().map(|_| false)
        }
    });
    let missing = missing.collect::<Option<Vec<_>>>()?;
    Some((missing, expected.next().is_some()))
}

/// Walk a type and collect the crate ids of any type it references.
/// references, used to scope an out-of-scope implicit search to relevant crates.
fn collect_user_defined_crates(typ: &Type, out: &mut BTreeSet<CrateId>) {
    // TODO: Should we switch to only collecting source files? This greatly limits
    // the search space, thus improving performance for these errors but also means
    // fewer possibly matching implicits will be found
    match typ {
        Type::UserDefined(Origin::TopLevelDefinition(name)) => {
            out.insert(name.top_level_item.source_file.crate_id);
        },
        Type::Application(ctor, args) => {
            collect_user_defined_crates(ctor, out);
            for arg in args.iter() {
                collect_user_defined_crates(arg, out);
            }
        },
        Type::Function(f) => {
            for p in &f.parameters {
                collect_user_defined_crates(&p.typ, out);
            }
            collect_user_defined_crates(&f.return_type, out);
            collect_user_defined_crates(&f.environment, out);
            collect_user_defined_crates(&f.effects, out);
        },
        Type::Forall(_, t) => collect_user_defined_crates(t, out),
        Type::Tuple(ts) => {
            for t in ts.iter() {
                collect_user_defined_crates(t, out);
            }
        },
        Type::Effects(_) => {
            for effect in typ.effect_entries() {
                collect_user_defined_crates(effect, out);
            }
        },
        Type::UserDefined(_)
        | Type::Variable(_)
        | Type::Generic(_)
        | Type::Primitive(_)
        | Type::U32(_)
        | Type::Place(..)
        | Type::Places(_)
        | Type::PlaceProjection(..) => {},
    }
}
