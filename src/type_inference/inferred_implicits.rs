//! Implicit parameters inferred for a function whose signature isn't written out in full.
//!
//! `double x = x + x` needs an `Add` and a `Copy` for the type of `x`, which nothing else decides.
//! Rather than report that neither can be found, we make both parameters of `double`, as if it
//! had been written `double (x: a) {Add a} {Copy a} = x + x`. The order they are added in is
//! unspecified. Each generic this gives the signature is named by a letter no written generic
//! of it uses, see [TypeChecker::name_inferred_generics].
//!
//! A search which is allowed to add parameters runs with the unknown types of the signature
//! fixed, each a generic of the function, so no impl is chosen by binding one of them. Impls are
//! still followed: `a == b` on two `Vec t` finds the impl for `Vec` and is left needing `Eq t`.
//! Only a requirement no impl can match whose subject is one of these generics becomes a
//! parameter, see [TypeChecker::can_assume]. Any other fails as it would have. Each type the
//! parameter leaves unknown is a generic from then on, like the `a` of `{Stream s a e}`.
//!
//! Parameters are only added where an error would otherwise be reported:
//! - for an implicit that is still not found once the item is inferred,
//! - for a `Copy` when a value is used after being moved.
//!
//! Functions of the SCC being checked call each other before these parameters are known. Each
//! such call is recorded as a [SiblingCall] and passes them once they are, which may in turn add
//! parameters to the function the call is in. So that this is always a call, a function of the
//! SCC used as a value `f` is first expanded to `fn x -> f x`.
use std::{rc::Rc, sync::Arc};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    diagnostics::Location,
    name_resolution::Origin,
    parser::{
        cst::{self, TopLevelItemKind},
        ids::{ExprId, NameId, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        Locateable, TypeChecker,
        generics::Generic,
        implicits::{DelayedImplicit, Dependent, ScopeId},
        kinds::Kind,
        types::{FunctionType, ParameterType, Type, TypeVariableId},
    },
};

/// An implicit a search needs which is to become a parameter if the search succeeds
#[derive(Clone)]
pub(super) struct Assumption {
    pub(super) target: Type,
    pub(super) destination: ExprId,
}

/// A call to a function of the SCC being checked whose signature is inferred
#[derive(Copy, Clone)]
pub(super) struct SiblingCall {
    call: ExprId,
    function: ExprId,
    target: TopLevelName,
    scope: ScopeId,
    /// How many of the target's inferred parameters the call passes so far
    passed: usize,
}

impl TypeChecker<'_, '_> {
    /// The function being checked, if its signature is inferred from its body
    pub(super) fn inferred_function(&self) -> Option<TopLevelName> {
        let function = self.own_name(self.current_item?)?;
        self.inferred_lambda(function).map(|_| function)
    }

    /// The lambda of the given function of the SCC, if its signature is inferred from its body
    fn inferred_lambda(&self, name: TopLevelName) -> Option<&cst::Lambda> {
        let (item, context, _) = self.item_contexts.get(&name.top_level_item)?;
        let TopLevelItemKind::Definition(definition) = &item.kind else { return None };
        let cst::Expr::Lambda(lambda) = &context[definition.rhs] else { return None };
        // An annotation with a hole may give it another type, which is an error reported elsewhere
        let is_function = |typ| matches!(self.follow_type(typ), Type::Function(_));
        let inferred = !definition.implicit
            && !self.declared_types.contains_key(&name)
            && definition.pattern.variable_name(&**context) == Some(name.local_name_id)
            && context[name.local_name_id].as_str() != "main"
            && self.item_types.get(&name).is_some_and(is_function);
        inferred.then_some(lambda)
    }

    /// The function of the SCC the given expression refers to, if its signature is inferred
    fn inferred_sibling(&self, expr: ExprId) -> Option<TopLevelName> {
        let &cst::Expr::Variable(path) = &self.current_extended_context()[expr] else { return None };
        let Some(Origin::TopLevelDefinition(name)) = self.path_origin(path) else { return None };
        (self.item_types.contains_key(&name) && self.inferred_lambda(name).is_some()).then_some(name)
    }

    /// Expand a function of the SCC with an inferred signature into a lambda calling it, if `expr` is one
    pub(super) fn expand_inferred_sibling(&mut self, expr: ExprId) -> bool {
        let Some(lambda) = self.inferred_sibling(expr).and_then(|name| self.inferred_lambda(name)) else {
            return false;
        };
        // The call passes each implicit parameter itself, like any other
        let explicit = lambda.parameters.iter().filter(|parameter| !parameter.is_implicit).count();
        if explicit == 0 {
            return false;
        }
        let parameters: Vec<_> = (0..explicit).map(|_| ParameterType::explicit(self.next_type_variable())).collect();
        let wrapper = self.create_closure_wrapper_for_implicit(expr, vec![None; explicit], parameters);
        self.current_extended_context_mut().insert_expr(expr, wrapper);
        true
    }

    /// How many parameters the given function has been given beyond those written
    fn inferred_parameter_count(&self, function: TopLevelName) -> usize {
        self.inferred_parameters.get(&function).copied().unwrap_or(0)
    }

    /// Record a call whose `function` may be a function of the SCC with an inferred signature
    pub(super) fn record_sibling_call(&mut self, call: ExprId, function: ExprId) {
        if let Some(target) = self.inferred_sibling(function)
            && let Some(scope) = self.current_scope()
        {
            // The call was checked with each parameter the target has so far
            let passed = self.inferred_parameter_count(target);
            self.item.sibling_calls.push(SiblingCall { call, function, target, scope, passed });
        }
    }

    /// Pass each parameter added to a function since the current item last did. True if any were.
    pub(super) fn pass_inferred_implicits(&mut self) -> bool {
        let mut changed = false;
        for index in 0..self.item.sibling_calls.len() {
            let SiblingCall { call, function, target, scope, passed } = self.item.sibling_calls[index];
            let added = self.inferred_parameter_count(target);
            if passed == added {
                continue;
            }
            let Type::Function(function_type) = self.follow_type(&self.item_types[&target]).clone() else { continue };
            let first = function_type.parameters.len() - added;
            let in_scope = self.scope_implicits(scope);
            let location = function.locate(self);
            for parameter_index in first + passed..function_type.parameters.len() {
                let target = function_type.parameters[parameter_index].typ.clone();
                let destination = self.push_expr(cst::Expr::Error, target, location.clone());
                if let cst::Expr::Call(mut call_expr) = self.current_extended_context()[call].clone() {
                    call_expr.arguments.push(cst::Argument::implicit(destination));
                    self.current_extended_context_mut().insert_expr(call, cst::Expr::Call(call_expr));
                }
                let implicit = DelayedImplicit::new(function, destination, parameter_index);
                if let Err(error) = self.assuming_ok(|this| this.find_implicit_value(implicit, &in_scope)) {
                    let error = self.implicit_error_diagnostic(error, &implicit);
                    self.report_missing_implicit(Dependent::new(implicit, error, in_scope.to_vec()));
                }
            }
            let function_type = Type::Function(function_type);
            if let &cst::Expr::Variable(path) = &self.current_extended_context()[function] {
                self.path_types.insert(path, function_type.clone());
            }
            self.expr_types.insert(function, function_type);
            self.item.sibling_calls[index].passed = added;
            changed = true;
        }
        changed
    }

    /// [Self::assuming] for a search, whose parameters are added if it succeeds
    fn assuming_ok<E>(&mut self, f: impl FnOnce(&mut Self) -> Result<(), E>) -> Result<(), E> {
        let mut error = None;
        self.assuming(|this| f(this).map_err(|e| error = Some(e)).ok());
        error.map_or(Ok(()), Err)
    }

    /// Run `f`, adding each parameter its implicit searches need if it returns a value
    pub(super) fn assuming<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        if self.inferred_function().is_none() || self.assumptions.is_some() {
            return f(self);
        }
        self.assumptions = Some(Vec::new());
        let result = f(self);
        let assumptions = self.assumptions.take().unwrap_or_default();
        let assumptions = if result.is_some() { assumptions } else { Vec::new() };

        // A type one of the parameters mentions is a generic of the function from now on
        self.fixed_variables.clear();
        let mut generics = FxHashSet::default();
        for assumption in &assumptions {
            generics.extend(self.unknown_types_of_implicit(&assumption.target));
        }
        for id in generics {
            self.bindings.insert(id, Type::Generic(Generic::Inferred(id)));
        }
        let added = !assumptions.is_empty();
        self.add_assumptions(assumptions);
        if added {
            self.name_inferred_generics();
        }
        result
    }

    /// Name each generic the signatures of the SCC were given, in the order they appear
    pub(super) fn name_inferred_generics(&mut self) {
        let mut functions: Vec<_> = self.item_types.keys().copied().collect();
        functions.sort();
        let (mut named, mut unnamed) = (Vec::new(), Vec::new());
        let Some(item) = self.current_item.or_else(|| functions.first().map(|name| name.top_level_item)) else {
            return;
        };
        for function in &functions {
            let typ = &self.item_types[function];
            typ.for_each_kinded_variable(&Kind::Type, &self.bindings, self.compiler, &mut |typ, kind| match typ {
                Type::Generic(Generic::Inferred(id)) if unnamed.iter().all(|(other, _)| other != id) => {
                    unnamed.push((*id, *kind == Kind::Effect));
                },
                Type::Generic(Generic::Named(_)) => named.push(typ.clone()),
                _ => (),
            });
        }
        if unnamed.is_empty() {
            return;
        }
        let was_current = std::mem::replace(&mut self.current_item, Some(item));
        let mut taken: FxHashSet<_> = named.iter().map(|typ| self.type_to_string(typ)).collect();
        self.current_item = was_current;
        let names: FxHashMap<_, _> = unnamed
            .into_iter()
            .map(|(id, is_effect)| {
                let name = Self::generic_names(is_effect).find(|name| !taken.contains(name)).unwrap();
                taken.insert(name.clone());
                (id, Arc::new(name))
            })
            .collect();
        for context in self.id_contexts.values_mut() {
            context.set_generic_names(names.clone());
        }
    }

    /// `a`, `b`, .. `z`, `a1`, .. for a type and `e`, `e1`, .. for an effect
    fn generic_names(is_effect: bool) -> impl Iterator<Item = String> {
        let letters = if is_effect { 'e'..='e' } else { 'a'..='z' };
        let numbered = move |number: usize| {
            let letters = letters.clone().filter(move |letter| is_effect || *letter != 'e');
            letters.map(move |letter| if number == 0 { letter.to_string() } else { format!("{letter}{number}") })
        };
        (0..).flat_map(numbered)
    }

    /// Make `typ` `Copy` by adding parameters to the function being checked. False if it can't be.
    pub(super) fn assume_copy(&mut self, typ: &Type, location: Location, in_scope: &[NameId]) -> bool {
        let typ = self.copied_part(typ);
        if self.mentions_undecided_environment(&typ) {
            return false;
        }
        let target = self.copy_type(typ);
        self.assuming(|this| this.search_value_impl(target, location, in_scope).ok()).is_some()
    }

    /// True if `typ` holds a type that a function with an inferred signature is generic over
    pub(super) fn mentions_generic(&self, typ: &Type) -> bool {
        let mut found = false;
        typ.for_each_subterm(&self.bindings, &mut |typ, _| {
            found |= matches!(typ, Type::Generic(_) | Type::Variable(_));
        });
        found
    }

    /// Find each implicit that was still missing once the item was inferred. True if any were found.
    pub(super) fn assume_parked_implicits(&mut self) -> bool {
        let mut parked = std::mem::take(&mut self.item.parked_implicits);
        let before = parked.len();
        parked.retain(|dependent| {
            let in_scope = &dependent.implicits_in_scope;
            self.assuming(|this| this.find_implicit_value(dependent.implicit, in_scope).ok()).is_none()
        });
        let found = parked.len() != before;
        // A search may have parked more
        parked.append(&mut self.item.parked_implicits);
        self.item.parked_implicits = parked;
        found
    }

    /// Report each implicit which [Self::assume_parked_implicits] didn't find
    pub(super) fn report_parked_implicits(&mut self) {
        for dependent in std::mem::take(&mut self.item.parked_implicits) {
            self.report_missing_implicit(dependent);
        }
    }

    /// The type of the given function without the parameters it was given beyond those written
    fn written_signature(&self, function: TopLevelName) -> Type {
        let typ = &self.item_types[&function];
        let added = self.inferred_parameter_count(function);
        match self.follow_type(typ) {
            Type::Function(function) if added != 0 => {
                let mut function = (**function).clone();
                function.parameters.truncate(function.parameters.len() - added);
                Type::Function(Shared::new(function))
            },
            _ => typ.clone(),
        }
    }

    /// Each type the signature of the function being checked leaves unknown
    fn signature_variables(&self, signature: &Type) -> FxHashSet<TypeVariableId> {
        let mut once = FxHashSet::default();
        signature.for_each_subterm(&self.bindings, &mut |typ, bindings| {
            if let Type::Function(function) = typ
                && let Type::Variable(id) = function.once.follow(bindings)
            {
                once.insert(*id);
            }
        });
        let mut unknown = FxHashSet::default();
        signature.for_each_kinded_variable(&Kind::Type, &self.bindings, self.compiler, &mut |variable, kind| {
            if let Type::Variable(id) = variable
                && *kind == Kind::Type
                && !once.contains(id)
                && !self.is_undecided_environment(*id)
                && !self.is_unresolved_literal(variable)
            {
                unknown.insert(*id);
            }
        });
        unknown
    }

    /// Each unknown type the trait type `target` mentions outside of its impl data
    fn unknown_types_of_implicit(&self, target: &Type) -> FxHashSet<TypeVariableId> {
        let mut unknown = self.signature_variables(target);
        if let Some(impl_data) = target.impl_arg(&self.bindings, self.compiler) {
            for id in impl_data.free_unification_vars(&self.bindings) {
                unknown.remove(&id);
            }
        }
        unknown
    }

    /// Each unknown type in `target` that the signature of the function being checked is generic over
    pub(super) fn signature_variables_in(&self, target: &Type) -> Vec<TypeVariableId> {
        let Some(function) = self.inferred_function() else { return Vec::new() };
        let unknown = self.signature_variables(&self.written_signature(function));
        let mut found = Vec::new();
        target.for_each_subterm(&self.bindings, &mut |typ, _| {
            if let Type::Variable(id) = typ
                && unknown.contains(id)
                && !found.contains(id)
            {
                found.push(*id);
            }
        });
        found
    }

    /// Keep each of [Self::signature_variables_in] from being bound for as long as parameters may be added
    pub(super) fn fix_signature_variables(&mut self, target: &Type) {
        let fixed = self.signature_variables_in(target);
        for id in fixed {
            if !self.is_fixed(id) {
                self.fixed_variables.push(id);
            }
        }
    }

    /// True if the searches in progress may not bind the given unknown type
    pub(super) fn is_fixed(&self, id: TypeVariableId) -> bool {
        self.fixed_variables.contains(&id)
    }

    /// True if `target`, which no implicit matches, can be a parameter of the function being checked
    pub(super) fn can_assume(&mut self, target: &Type, optional: bool) -> bool {
        if optional || !self.subject_is_rigid_type(target) {
            return false;
        }
        let Some(function) = self.inferred_function() else { return false };
        let generics = self.item_types[&function].free_vars(&self.bindings);
        let mut nameable = true;
        target.for_each_subterm(&self.bindings, &mut |typ, _| {
            if let Type::Generic(generic) = typ {
                nameable &= generics.contains(generic);
            }
        });
        nameable
    }

    /// Make each of these implicits a parameter of the function being checked
    fn add_assumptions(&mut self, assumptions: Vec<Assumption>) {
        for Assumption { target, destination } in assumptions {
            let target = target.follow_all(&self.bindings);
            let name = self.inferred_implicit_of_type(&target).unwrap_or_else(|| self.add_inferred_implicit(target));
            let typ = self.name_types[&name].clone();
            let location = destination.locate(self);
            let path = cst::Path::ident(self.current_extended_context()[name].clone(), location.clone());
            let path = self.push_path(path, typ.clone(), location);
            self.current_extended_context_mut().insert_path_origin(path, Origin::Local(name));
            self.current_extended_context_mut().insert_expr(destination, cst::Expr::Variable(path));
            self.expr_types.insert(destination, typ);
        }
    }

    /// The parameter already added for an implicit of this type, if any
    fn inferred_implicit_of_type(&mut self, target: &Type) -> Option<NameId> {
        let names = self.item.inferred_implicits.clone();
        names.into_iter().find(|name| {
            let typ = self.name_types[name].clone();
            self.try_unify(&typ, target).map(|bindings| self.bindings.extend(bindings)).is_ok()
        })
    }

    /// Add an implicit parameter of the given type to the function being checked
    pub(super) fn add_inferred_implicit(&mut self, typ: Type) -> NameId {
        // TODO: Prevent users from specifying inferred implicits since they're unordered
        let function_name = self.inferred_function().expect("only an inferred signature gains parameters");
        let definition = self.current_definition().expect("an inferred function is a definition");
        let (pattern, rhs) = (definition.pattern, definition.rhs);
        let cst::Expr::Lambda(mut lambda) = self.resolved_expr(rhs).into_owned() else {
            unreachable!("an inferred function is a lambda")
        };

        // Whichever effects the implicit has are the caller's to choose
        for effect in self.unbound_effect_variables(&typ) {
            self.bindings.insert(effect, Type::Generic(Generic::Inferred(effect)));
        }

        let location = pattern.locate(self);
        let (_, name) = self.fresh_variable("implicit", typ.clone(), location.clone());
        self.name_types.insert(name, typ.clone());
        let parameter = self.push_pattern(cst::Pattern::Variable(name), location);
        self.pattern_types.insert(parameter, typ.clone());
        lambda.parameters.push(cst::Parameter::implicit(parameter));
        self.current_extended_context_mut().insert_expr(rhs, cst::Expr::Lambda(lambda));

        let Type::Function(function) = self.follow_type(&self.item_types[&function_name]).clone() else {
            unreachable!("an inferred function has a function type")
        };
        let mut parameters = function.parameters.clone();
        parameters.push(ParameterType::implicit(typ));
        let function = Type::Function(Shared::new(FunctionType { parameters, ..(*function).clone() }));
        Rc::make_mut(&mut self.item_types).insert(function_name, function.clone());
        *self.inferred_parameters.entry(function_name).or_default() += 1;
        self.name_types.insert(function_name.local_name_id, function.clone());
        self.pattern_types.insert(pattern, function.clone());
        self.expr_types.insert(rhs, function);

        // Every search in the item sees the parameter from now on, so none of their results stand
        self.item.inferred_implicits.push(name);
        self.item.trait_memo.clear();
        self.item.failed_implicit_searches.clear();
        name
    }
}
