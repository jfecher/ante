use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use crate::{
    definition_collection::visible_implicits::{TypeKey, coherent_impl, module_of_type_key},
    diagnostics::{Diagnostic, NameKind, UnimplementedItem},
    incremental::{ExportedDefinitions, GetItem, GetItemRaw, GetType, RawItem, Resolve},
    iterator_extensions::mapvec,
    lexer::token::Token,
    name_resolution::{
        Origin, TraitMember,
        builtin::Builtin,
        namespace::{CrateId, SourceFileId},
        origin_of_top_level_definition,
    },
    parser::{
        cst::{self, Definition, Expr, Literal, Pattern, ReferenceKind},
        get_item::TraitDefinition,
        ids::{ExprId, NameId, PathId, PatternId, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        ImplState, Locateable, TypeChecker, Variance,
        errors::TypeErrorKind,
        free_variables::BranchResume,
        get_type::{get_partial_type, implicit_result_omitted_type_args, try_get_generalized_type},
        kinds::Kind,
        places::{Mutability, Place},
        types::{self, FunctionType, GenericSubstitutions, ParameterType, PrimitiveType, Type, TypeBindings},
    },
};

/// Where an expression is used, for the few expressions whose meaning this changes
#[derive(Copy, Clone, PartialEq, Eq)]
pub(super) enum ExprPosition {
    Value,
    /// The function of a call
    Callee,
    /// The operand of an explicit `ref` or `mut`, or an assignment target
    Referenced,
}

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    pub(super) fn check_definition(&mut self, definition: &Definition, is_top_level: bool) {
        let expected_type = self.expected_type_for_definition(definition, is_top_level);

        self.check_irrefutable_pattern(definition.pattern, &expected_type);

        // Track mutable definitions so closure capture analysis can wrap them in reference types
        if definition.mutable {
            self.record_mutable_pattern(definition.pattern);
        }

        // Passing self_name here prevents self-recursive local fns (e.g. `recur`) from capturing themselves as free variables.
        let self_name = match &self.current_extended_context()[definition.pattern] {
            Pattern::Variable(name) => Some(*name),
            _ => None,
        };

        let rhs = definition.rhs;
        let rhs_expr = self.resolved_expr(rhs);

        match rhs_expr.as_ref() {
            Expr::Lambda(lambda) => {
                let lambda = lambda.clone();
                self.expr_types.insert(rhs, expected_type.clone());
                self.infer_lambda(&lambda, &expected_type, rhs, self_name);
            },
            _ => {
                let actual = self.infer_expr(rhs, &expected_type);
                let kind = TypeErrorKind::TypeAnnotationMismatch;
                // A function taking more implicits than its annotation is called by one which finds them
                let parameters = |typ: &Type| match self.follow_type(typ) {
                    Type::Function(function) => Some(function.parameters.len()),
                    _ => None,
                };
                if parameters(&actual) > parameters(&expected_type) && parameters(&expected_type).is_some() {
                    self.coerce(&actual, &expected_type, rhs, None, kind);
                } else {
                    self.check_inferred(&actual, &expected_type, rhs, kind);
                }
            },
        }

        if definition.implicit {
            // Local definitions without types are fine, they won't cause globally cascading
            // errors on every implicit search site if their type is too general.
            let has_type = !is_top_level
                || try_get_generalized_type(definition, self.current_context(), self.current_resolve(), self.compiler)
                    .is_some();

            if has_type {
                self.add_implicit(definition.pattern);
            } else if let Some(error) = implicit_result_omitted_type_args(
                definition,
                self.current_context(),
                self.current_resolve(),
                self.compiler,
            ) {
                self.compiler.accumulate(error);
            } else {
                let location = definition.pattern.locate(self);
                self.compiler.accumulate(Diagnostic::TopLevelImplicitTypeAnnotationRequired { location });
            }
        }

        self.check_for_main(definition.pattern, &expected_type, is_top_level);
    }

    fn expected_type_for_definition(&mut self, definition: &Definition, is_top_level: bool) -> Type {
        if is_top_level
            && let Some(item) = self.current_item
            && let Some(name) = self.definition_name(definition.pattern)
            && let Some(typ) = self.item_types.get(&TopLevelName::new(item, name))
        {
            return typ.clone();
        }

        // Definitions created by this pass aren't in the context read below and have no annotation
        if self.current_extended_context().extended_pattern(definition.pattern).is_some() {
            return self.next_type_variable();
        }

        let typ = self.with_next_id(|next_id| {
            get_partial_type(
                definition,
                self.current_context(),
                self.current_resolve(),
                self.compiler,
                next_id,
                is_top_level,
                Some(&|name| self.local_place(name)),
            )
        });
        self.record_kinds(&typ, &Kind::Type);

        // An unannotated function's type is taken from the shape of its lambda. That doesn't tell
        // us whether a closure is a `once fn`, which depends on what it captures by value
        let unannotated = matches!(&self.current_extended_context()[definition.pattern], Pattern::Variable(_));
        let is_lambda = matches!(&self.current_extended_context()[definition.rhs], Expr::Lambda(_));
        if !is_top_level
            && unannotated
            && is_lambda
            && let Type::Function(function) = &typ
        {
            let once = self.next_once_variable();
            return Type::Function(Shared::new(FunctionType { once, ..(**function).clone() }));
        }
        typ
    }

    /// If this definition has a single name, return it. Returns None for definitions with no name
    /// or multiple names like `a, b = 1, 2.
    pub(super) fn definition_name(&self, pattern: PatternId) -> Option<NameId> {
        pattern.variable_name(self.current_extended_context())
    }

    /// Infer an expression's type and return it.
    ///
    /// `expected` is only used for resolving names with [Origin::TypeResolution],
    /// it is not unified against.
    pub(super) fn infer_expr(&mut self, id: ExprId, expected: &Type) -> Type {
        self.infer_expr_at(id, expected, ExprPosition::Value)
    }

    pub(super) fn infer_expr_at(&mut self, id: ExprId, expected: &Type, position: ExprPosition) -> Type {
        // Pre-insert the hint so coercions copying this expression mid-inference
        // can read a type for it. This is overwritten with the inferred type below.
        let previous_type = self.expr_types.insert(id, expected.clone());

        let expr = self.resolved_expr(id);

        // A lambda is never a `[par 'p]` function itself, so it is coerced to one
        if self.yields_lambda(id) && self.coerces_to_par(expected) {
            return self.coerce_to_par(id, expected, position);
        }

        let typ = match expr.as_ref() {
            Expr::Literal(literal) if !self.is_builtin_dictionary(id) => self.infer_literal(literal, id),
            Expr::Variable(_) if position == ExprPosition::Value && self.expand_inferred_sibling(id) => {
                return self.infer_expr_at(id, expected, position);
            },
            Expr::Variable(path) => self.infer_variable(*path, expected, id),
            Expr::Call(call) => self.infer_call(call, expected, id, position),
            Expr::Lambda(lambda) => self.infer_lambda(lambda, expected, id, None),
            Expr::Sequence(items) => {
                self.push_implicits_scope_for(id);
                let mut result = Type::UNIT;
                for (i, item) in items.iter().enumerate() {
                    let last = i == items.len() - 1;
                    let expected_type = if last { expected } else { &self.next_type_variable() };
                    result = self.infer_expr(item.expr, expected_type);
                }
                self.pop_implicits_scope();
                result
            },
            Expr::Definition(definition) => {
                self.check_definition(definition, false);
                Type::UNIT
            },
            Expr::MemberAccess(member_access) => self.infer_member_access(member_access, expected, id, position),
            Expr::If(if_) => self.infer_if(if_, expected, id),
            Expr::Match(match_) => self.infer_match(match_, expected, id),
            Expr::Reference(reference) => self.infer_reference(reference, expected),
            Expr::Is(_) => unreachable!("Expr::Is should be desugared during GetItem"),
            Expr::Do(_) => unreachable!("Expr::Do should be desugared during GetItem"),
            Expr::TypeAnnotation(type_annotation) => {
                let annotation = self.from_cst_type(&type_annotation.rhs, true);
                let actual = self.infer_expr_at(type_annotation.lhs, &annotation, position);
                self.check_inferred(&actual, &annotation, type_annotation.lhs, TypeErrorKind::TypeAnnotationMismatch);
                annotation
            },
            Expr::Handle(handle) => self.infer_handle(handle, expected),
            Expr::Constructor(constructor) => self.infer_constructor(constructor, expected, id),
            Expr::Quoted(_) => {
                let location = id.locate(self);
                UnimplementedItem::Comptime.issue(self.compiler, location);
                Type::ERROR
            },
            Expr::Loop(_) | Expr::While(_) | Expr::For(_) | Expr::Break | Expr::Continue => {
                unreachable!("Loops should be desugared before type inference")
            },
            Expr::Fallthrough => Type::NEVER,
            Expr::Chain(chain) => self.infer_chain(chain, expected),
            Expr::Return(return_) => {
                self.check_return(return_.expression, id);
                if return_.non_local {
                    self.perform_non_local_return(id);
                }
                Type::NEVER
            },
            Expr::ReturnPoint(point) => self.infer_return_point(point, expected, id),
            Expr::Assignment(assignment) => self.infer_assignment(assignment),
            // A dictionary the compiler provides keeps the type it was given
            Expr::Literal(_) | Expr::Error => match previous_type {
                Some(typ) => {
                    self.unify(&typ, expected, TypeErrorKind::General, id);
                    typ
                },
                None => Type::ERROR,
            },
            Expr::Extern(_) => self.next_type_variable(),
            Expr::InterpolatedString(_) => {
                unreachable!("InterpolatedString should be desugared before type inference")
            },
            Expr::ArrayLiteral(elements) => self.infer_array_literal(elements, expected),
        };

        self.expr_types.insert(id, typ.clone());
        typ
    }

    /// Infer the expression's type, then unify it against `expected`, reporting an
    /// error with the given kind located at the expression on failure.
    /// Returns the inferred type.
    pub(super) fn check_expr(&mut self, id: ExprId, expected: &Type, kind: TypeErrorKind) -> Type {
        let actual = self.infer_expr(id, expected);
        self.check_inferred(&actual, expected, id, kind);
        actual
    }

    /// Check the type `actual` inferred for the expression `id` against `expected`
    fn check_inferred(&mut self, actual: &Type, expected: &Type, id: ExprId, kind: TypeErrorKind) {
        if self.needs_par_coercion(actual, expected) {
            let coerced = self.coerce_to_par(id, expected, ExprPosition::Value);
            self.unify(&coerced, expected, kind, id);
        } else if !self.try_function_row_coercion(actual, expected, id, kind.clone()) {
            self.unify(actual, expected, kind, id);
        }
    }

    /// Returns the type to check each branch against when the result of all the branches should be
    /// `expected`. If `expected` is still unknown we give each branch a fresh hint of its own and
    /// join the branches afterward. Otherwise, a diverging branch would bind `expected` to `Never`
    /// for every other branch.
    fn branch_hint(&self, expected: &Type) -> Type {
        match self.follow_type(expected) {
            Type::Variable(_) => self.next_type_variable(),
            _ => expected.clone(),
        }
    }

    /// True if the value of `expr` is a lambda written within it
    fn yields_lambda(&self, expr: ExprId) -> bool {
        match self.resolved_expr(expr).as_ref() {
            Expr::Lambda(_) => true,
            Expr::If(if_) => self.yields_lambda(if_.then) || if_.else_.is_some_and(|else_| self.yields_lambda(else_)),
            Expr::Match(match_) => match_.cases.iter().any(|(_, branch)| self.yields_lambda(*branch)),
            Expr::Chain(chain) => self.yields_lambda(chain.body) || self.yields_lambda(chain.else_),
            Expr::Sequence(items) => items.last().is_some_and(|item| self.yields_lambda(item.expr)),
            _ => false,
        }
    }

    fn infer_literal(&mut self, literal: &Literal, locator: impl Locateable + Copy) -> Type {
        match literal {
            Literal::Unit => Type::UNIT,
            Literal::Integer(value, Some(kind)) => {
                self.check_int_fits(*value, *kind, locator);
                Type::integer(*kind)
            },
            Literal::Float(_, Some(kind)) => Type::float(*kind),
            Literal::Bool(_) => Type::BOOL,
            Literal::Integer(value, None) => {
                let type_variable = self.next_type_variable_id();
                self.push_inferred_int(*value, type_variable, locator.locate(self));
                Type::Variable(type_variable)
            },
            Literal::Float(_, None) => {
                let type_variable = self.next_type_variable_id();
                self.push_inferred_float(type_variable, locator.locate(self));
                Type::Variable(type_variable)
            },
            Literal::String(_) => self.get_string_type(),
            Literal::Char(_) => Type::CHAR,
        }
    }

    pub(super) fn check_name(&mut self, name: NameId, actual: &Type) {
        if let Some(existing) = self.name_types.get(&name) {
            self.unify(actual, &existing.clone(), TypeErrorKind::NameAlreadyBound, name);
        } else {
            self.name_types.insert(name, actual.clone());
        }
    }

    /// Read the pattern for `id`, preferring one added by this type-checking pass and
    /// falling back to the original parsed pattern.
    pub(super) fn pattern_of(&self, id: PatternId) -> Cow<'local, Pattern> {
        match self.current_extended_context().extended_pattern(id) {
            Some(pattern) => Cow::Owned(pattern.clone()),
            None => Cow::Borrowed(&self.current_context()[id]),
        }
    }

    /// Errors if a constructor is used in this pattern from a type with multiple variants
    fn check_irrefutable_pattern(&mut self, id: PatternId, expected: &Type) {
        self.alias_unbound_patterns(id);
        self.check_pattern_rec(id, expected, expected, true);
    }

    /// Alias each constructor pattern binding nothing with a wildcard, which owns what it matches
    fn alias_unbound_patterns(&mut self, id: PatternId) {
        let pattern = self.pattern_of(id).into_owned();
        match &pattern {
            Pattern::Constructor(_, args) | Pattern::ConstructorRest(_, args, _) if self.pattern_binds_name(id) => {
                for arg in args {
                    self.alias_unbound_patterns(*arg);
                }
            },
            Pattern::Constructor(..) | Pattern::ConstructorRest(..) => {
                let location = id.locate(self);
                let wildcard =
                    self.push_name(Arc::new(super::patterns::WILDCARD_PATTERN.to_string()), location.clone());
                let context = self.current_extended_context_mut();
                context.insert_name_origin(wildcard, Origin::Local(wildcard));
                let inner = context.push_pattern(pattern, location);
                context.insert_pattern(id, Pattern::Alias(wildcard, inner));
            },
            Pattern::TypeAnnotation(inner, _) => self.alias_unbound_patterns(*inner),
            Pattern::Or(alts) => {
                for alt in alts {
                    self.alias_unbound_patterns(*alt);
                }
            },
            Pattern::Alias(..) | Pattern::Variable(_) | Pattern::Literal(_) | Pattern::Error => (),
        }
    }

    /// A name for the whole value has the type `whole`, which differs from `expected` for a borrowed shared value
    fn check_pattern_rec(&mut self, id: PatternId, expected: &Type, whole: &Type, irrefutable: bool) {
        self.pattern_types.insert(id, expected.clone());

        let pattern = self.pattern_of(id);

        match pattern.as_ref() {
            Pattern::Error => (),
            Pattern::Variable(name) => {
                self.pattern_types.insert(id, whole.clone());
                self.check_name(*name, whole);
            },
            Pattern::Literal(literal) => {
                let actual = self.infer_literal(literal, id);
                let matched = self.matched_type(expected);
                self.unify(&actual, &matched, TypeErrorKind::Pattern, id);
            },
            Pattern::Constructor(path, args) => {
                let matched = self.matched_type(expected);
                let parameters = mapvec(args, |_| types::ParameterType::explicit(self.next_type_variable()));

                let expected_function_type = if args.is_empty() {
                    matched.clone()
                } else {
                    Type::Function(Shared::new(FunctionType {
                        once: Type::MANY,
                        parameters: parameters.clone(),
                        // Any type constructor we can match on shouldn't be a closure
                        environment: Type::NO_CLOSURE_ENV,
                        return_type: matched.clone(),
                        effects: Type::pure(),
                    }))
                };

                let actual = self.infer_path(*path, &expected_function_type);
                self.unify(&actual, &expected_function_type, TypeErrorKind::Pattern, *path);
                let reference = self.matched_reference(expected);

                if irrefutable {
                    let location = self.current_context().path_location(*path).clone();
                    self.check_constructor_exhaustive(*path, &location);
                }

                let parameters = mapvec(parameters, |parameter| parameter.typ);
                let parameters = self.fields_through_reference(&matched, reference.as_ref(), parameters);
                for (expected_arg_type, arg) in parameters.into_iter().zip(args) {
                    self.check_pattern_rec(*arg, &expected_arg_type, &expected_arg_type, irrefutable);
                }
            },
            Pattern::ConstructorRest(path, args, name) => {
                let matched = self.matched_type(expected);
                let actual = self.infer_path(*path, &matched);
                let (parameters, return_type) = match actual.follow(&self.bindings) {
                    Type::Function(f) => {
                        (mapvec(&f.parameters, |parameter| parameter.typ.clone()), f.return_type.clone())
                    },
                    other => (Vec::new(), other.clone()),
                };
                self.unify(&return_type, &matched, TypeErrorKind::Pattern, *path);
                let reference = self.matched_reference(expected);

                if irrefutable {
                    let location = self.current_context().path_location(*path).clone();
                    self.check_constructor_exhaustive(*path, &location);
                }

                let parameters = self.fields_through_reference(&matched, reference.as_ref(), parameters);
                for (parameter, arg) in parameters.iter().zip(args) {
                    self.check_pattern_rec(*arg, parameter, parameter, irrefutable);
                }

                if let Some(name) = name {
                    let mut origin = self.path_origin(*path);
                    if let Some(Origin::TypeResolution(_)) = origin {
                        origin = self.current_extended_context().path_origin(*path);
                    }
                    if let Some(Origin::TopLevelDefinition(variant_name)) = origin {
                        // TODO: A bit of a hack, we should change `return_type` to be the variant type to begin with
                        let mut variant_type = return_type.follow(&self.bindings).retarget_user_defined(variant_name);
                        if let Some(reference) = &reference {
                            let common_fields = self.union_common_field_count(&matched);
                            // The variant's standalone layout puts its `with` fields last, so there is nothing to point to
                            if common_fields.is_some_and(|count| count > 0) {
                                let location = self.current_context().pattern_location(id).clone();
                                UnimplementedItem::RestPatternThroughReference.issue(self.compiler, location);
                            }
                            variant_type =
                                self.field_through_reference(reference, variant_type, common_fields.is_some());
                        }
                        self.check_name(*name, &variant_type);
                    }
                }
            },
            Pattern::TypeAnnotation(inner_pattern, typ) => {
                let annotated = self.from_cst_type(typ, true);
                self.unify(whole, &annotated, TypeErrorKind::TypeAnnotationMismatch, id);
                self.check_pattern_rec(*inner_pattern, expected, whole, irrefutable);
            },
            Pattern::Or(alts) => {
                for alt in alts {
                    self.check_pattern_rec(*alt, expected, whole, irrefutable);
                }
            },
            Pattern::Alias(name, inner_pattern) => {
                self.check_name(*name, whole);
                self.check_pattern_rec(*inner_pattern, expected, whole, irrefutable);
                // Runs after `check_pattern` so `pattern_types` is populated for the whole subtree.
                let root = Place::variable(*name);
                self.assign_binding_places(*inner_pattern, root);
            },
        };
    }

    /// Assigns each binding in `pattern` its Place rooted at `place`, so it matches the equivalent member access.
    ///
    /// If a binding moves its part of the alias, the alias is left to drop the rest part by part.
    /// The same goes for a closure that captures the alias and moves part of it.
    fn assign_binding_places(&mut self, id: PatternId, place: Place) {
        let pattern = self.pattern_of(id);
        match pattern.as_ref() {
            Pattern::Variable(name) => self.assign_binding_place(*name, place),
            Pattern::Alias(name, inner) => {
                self.assign_binding_place(*name, place.clone());
                self.assign_binding_places(*inner, place);
            },
            Pattern::TypeAnnotation(inner, _) => self.assign_binding_places(*inner, place),
            Pattern::Or(alts) => {
                for alt in alts {
                    self.assign_binding_places(*alt, place.clone());
                }
            },
            Pattern::Constructor(..) | Pattern::ConstructorRest(..) if self.pattern_matches_through_reference(id) => {},
            Pattern::Constructor(constructor, args) => {
                self.assign_binding_places_for_args(id, *constructor, &place, args);
            },
            Pattern::ConstructorRest(constructor, args, name) => {
                self.assign_binding_places_for_args(id, *constructor, &place, args);
                if let Some(name) = name {
                    self.item.binding_places.insert(*name, place);
                }
            },
            Pattern::Literal(_) | Pattern::Error => (),
        }
    }

    /// Bind `name` to `place`, which is another place of the name if an earlier alternative bound it
    fn assign_binding_place(&mut self, name: NameId, place: Place) {
        let first = self.first_binding(name);
        let first = self.item.binding_places.get(&first).filter(|_| first != name);
        if let Some(first) = first.filter(|first| **first != place) {
            self.item.binding_alternates.push((first.clone(), place.clone()));
        }
        self.item.binding_places.insert(name, place);
    }

    /// The name the first alternative of an or-pattern gave the binding, which is `name` itself otherwise
    pub(super) fn first_binding(&self, name: NameId) -> NameId {
        match self.current_resolve().name_origins.get(&name) {
            Some(Origin::Local(first)) => *first,
            _ => name,
        }
    }

    /// True if the pattern `id` was checked against a reference or a shared value
    fn pattern_matches_through_reference(&self, id: PatternId) -> bool {
        self.pattern_types
            .get(&id)
            .is_some_and(|typ| typ.reference_element(&self.bindings).is_some() || self.is_shared_user_defined(typ))
    }

    /// Assigns each argument in `args` its Place as a field of `place`
    fn assign_binding_places_for_args(
        &mut self, id: PatternId, constructor: PathId, place: &Place, args: &[PatternId],
    ) {
        // Prefer real struct field names. A variant's fields are named by the variant, a tuple's by index.
        let names_by_index = self.field_names_by_index(id);
        let variant = self.pattern_variant(id, constructor);
        for (i, arg) in args.iter().enumerate() {
            let field = names_by_index.get(&(i as u32)).cloned().unwrap_or_else(|| match &variant {
                Some(variant) => super::places::variant_field(variant, i),
                None => Arc::new(i.to_string()),
            });
            let child = place.clone().field(field);
            self.assign_binding_places(*arg, child);
        }
    }

    /// The name of the variant the constructor pattern `id` matches, if it matches a union
    fn pattern_variant(&mut self, id: PatternId, constructor: PathId) -> Option<cst::Name> {
        let typ = self.pattern_types.get(&id)?.clone();
        let (name, arguments) = typ.definition_head(&self.bindings)?;
        let super::TypeBody::Sum(variants) = name.type_body(arguments, self.compiler) else { return None };
        // A constructor resolved by the type it matches has its origin in the extended context
        let origin = self.current_extended_context().path_origin(constructor).or(self.path_origin(constructor));
        let Origin::TopLevelDefinition(constructor) = origin? else { return None };
        let mut variants = variants.into_iter();
        variants.find(|(variant, ..)| *variant == constructor.local_name_id).map(|(_, name, _)| name)
    }

    /// Map each field index of the constructor pattern `id` to its declared field name.
    /// Returns an empty map for non-struct types.
    fn field_names_by_index(&mut self, id: PatternId) -> BTreeMap<u32, cst::Name> {
        let Some(typ) = self.pattern_types.get(&id).cloned() else {
            return BTreeMap::default();
        };
        self.get_field_types(&typ, None).into_iter().map(|(name, (_, index))| (index, name)).collect()
    }

    /// Infer the type of a variable, and record whether it implements `Copy` or not for the borrow checker
    fn infer_variable(&mut self, path: PathId, expected: &Type, expr: ExprId) -> Type {
        if let Some(Origin::TraitMember(member)) = self.path_origin(path) {
            if !self.trait_member_is_method(member) {
                return self.infer_trait_constant(member, path, expr);
            }
            let typ = self.infer_path(path, expected);
            return self.wrap_trait_method(expr, typ, expected);
        }
        self.infer_path(path, expected)
    }

    /// A trait method used as a value becomes `fn p.. {d} -> Trait.method p.. {d}`, and a method
    /// accessed from a dictionary as a value becomes `fn p.. -> dictionary.method p..`
    fn wrap_trait_method(&mut self, expr: ExprId, typ: Type, expected: &Type) -> Type {
        let function_type = match self.follow_type(&typ) {
            Type::Function(function_type) => function_type.clone(),
            _ => return typ,
        };
        self.eta_expand(expr, function_type.parameters.clone());

        // Like any other lambda, the wrapper has the expected effects. It may capture the dictionary
        // it is given once its implicit is resolved, so its environment is inferred.
        let effects = match self.follow_type(expected) {
            Type::Function(expected) => expected.effects.clone(),
            _ => self.fresh_effect_row(),
        };
        let environment = self.next_type_variable();
        let wrapper_type =
            Type::Function(Shared::new(FunctionType { effects, environment, ..(*function_type).clone() }));
        self.infer_expr(expr, &wrapper_type)
    }

    /// The name a trait member is referred to by, which is also its dictionary field's name
    fn trait_member_name(&self, path: PathId) -> cst::Name {
        self.current_extended_context()[path].last_name().clone()
    }

    /// Trait constants like `Foo.field` are changed into a member access `foo_implicit.field`.
    /// Trait methods get the same rewrite when called directly, see `rewrite_trait_method_callee`.
    fn infer_trait_constant(&mut self, member: TraitMember, path: PathId, expr: ExprId) -> Type {
        let mut dictionary_type = Type::UserDefined(Origin::TopLevelDefinition(member.trait_type_name()));
        if member.generic_count != 0 {
            let arguments = self.fresh_arguments(&dictionary_type, 0..member.generic_count as usize);
            dictionary_type = Type::Application(Shared::new(dictionary_type), Shared::new(arguments));
        }
        let member_name = self.trait_member_name(path);
        let Some((field_type, _)) = self.get_field_types(&dictionary_type, None).get(&member_name).cloned() else {
            return Type::ERROR;
        };
        let dictionary =
            self.delay_find_implicit_value(&types::ParameterType::implicit(dictionary_type), 0, expr, None);
        self.trait_member_access(expr, dictionary, path, member.index, field_type.clone());
        field_type
    }

    /// Replace `expr` with `dictionary.member`, whose type is `member_type`. `path` is the path
    /// naming the trait member which `expr` previously referred to.
    pub(super) fn trait_member_access(
        &mut self, expr: ExprId, dictionary: ExprId, path: PathId, index: u32, member_type: Type,
    ) {
        // The original path keeps the member's origin, so this name needs none of its own
        let (member, location) = self.current_extended_context()[path].components.last().unwrap().clone();
        let member = self.push_name(member, location);
        let access = cst::MemberAccess { object: dictionary, member };
        let context = self.current_extended_context_mut();
        context.insert_expr(expr, Expr::MemberAccess(access));
        context.push_member_access_index(expr, index);
        context.insert_trait_member_path(expr, path);
        self.expr_types.insert(expr, member_type);
    }

    pub(super) fn infer_path(&mut self, path: PathId, expected: &Type) -> Type {
        let actual = match self.path_origin(path) {
            Some(
                Origin::TopLevelDefinition(id)
                | Origin::TraitMember(TraitMember { name: id, .. })
                | Origin::EffectOperation { name: id, .. },
            ) => self.type_of_top_level_name(&id, path),
            Some(Origin::Local(name)) => {
                let Some(typ) = self.name_types.get(&name).cloned() else {
                    // Name wasn't defined, name resolution should already have emitted an error
                    self.name_types.insert(name, expected.clone());
                    self.path_types.insert(path, expected.clone());
                    return expected.clone();
                };
                typ
            },
            Some(Origin::TypeResolution(fallback)) => self.resolve_type_resolution(path, expected, fallback),
            // Callees are resolved by `try_resolve_by_first_argument`, so this path is not a callee
            Some(Origin::ArgumentResolution) => self.issue_name_not_in_scope_error(path),
            Some(Origin::Builtin(builtin)) => self.check_builtin(builtin, path),
            // Name resolution has already issued an error for this path
            None => Type::ERROR,
        };
        self.path_types.insert(path, actual.clone());
        actual
    }

    /// Returns the instantiated type of the given TopLevelName.
    ///
    /// Stores the result of the instantiation (if any) to the given [PathId].
    pub(super) fn type_of_top_level_name(&mut self, name: &TopLevelName, path: PathId) -> Type {
        if let Some(typ) = self.item_types.get(name) {
            let typ = typ.clone();
            if let Some(item) = self.current_item.filter(|item| *item != name.top_level_item) {
                self.sibling_references.push((item, path, *name));
            }
            self.instantiate_places(name, typ, path)
        } else {
            let typ = GetType(*name).get(self.compiler);
            let (typ, bindings) = self.instantiate(typ);
            if let Some(bindings) = bindings {
                self.current_extended_context_mut().insert_instantiation(path, bindings);
            }
            typ
        }
    }

    /// Instantiate each place on this item. Places are currently the only thing we allow
    /// polymorphic recursion for, hence this function instantiating only them.
    fn instantiate_places(&mut self, name: &TopLevelName, typ: Type, path: PathId) -> Type {
        let Some(Type::Forall(generics, _)) = self.declared_types.get(name) else { return typ };
        let mut substitutions = GenericSubstitutions::default();
        let bindings = mapvec(generics.iter().zip(generics.kinds()), |(generic, kind)| {
            if *kind != Kind::Place || generic.as_inferred().is_some() {
                return generic.as_type();
            }
            let place = self.next_variable(Kind::Place);
            substitutions.insert(*generic, place.clone());
            place
        });
        if substitutions.is_empty() {
            return typ;
        }
        self.item.place_instantiations.insert(path, bindings);
        typ.substitute(&substitutions, &self.bindings)
    }

    /// Returns the type of a [TopLevelName], possibly instantiating it and returning the bindings,
    /// if any, along with the type.
    pub(super) fn type_and_bindings_of_top_level_name(&mut self, name: &TopLevelName) -> (Type, Option<Vec<Type>>) {
        if let Some(typ) = self.item_types.get(name) {
            (typ.clone(), None)
        } else {
            let typ = GetType(*name).get(self.compiler);
            self.instantiate(typ)
        }
    }

    /// Instantiate the given type, returning the instantiated type and the instantiation bindings.
    ///
    /// This function should not be used outside of [Self::type_and_bindings_of_top_level_name] or [Self::type_of_top_level_name]
    /// since the resulting bindings always need to be remembered.
    fn instantiate(&mut self, typ: Type) -> (Type, Option<Vec<Type>>) {
        let (body, bindings) = self.instantiate_unrecorded(typ);

        // Each fresh effect variable is closed if nothing binds it by the end of the scope
        for binding in bindings.iter().flatten() {
            if let Type::Variable(id) = binding
                && self.has_kind(*id, &Kind::Effect)
            {
                self.deferred_effect_defaults.insert(*id);
            }
        }
        (body, bindings)
    }

    /// Like [Self::instantiate] but does not record the instantiated type's fresh effect variables in
    /// the current implicit scope, which defaults any left unbound to pure. This is for instantiating
    /// a type outside of any implicit scope, such as once every item in the SCC has been checked.
    pub(super) fn instantiate_unrecorded(&mut self, typ: Type) -> (Type, Option<Vec<Type>>) {
        let Type::Forall(generics, _) = &typ else { return (typ, None) };
        if generics.is_empty() {
            return (typ, None);
        }
        // Each generic is replaced by a variable of its kind
        let bindings = mapvec(generics.kinds(), |kind| self.next_variable(kind.clone()));
        (typ.apply_type(&bindings, &self.bindings), Some(bindings))
    }

    fn resolve_type_resolution(&mut self, path: PathId, expected: &Type, fallback: Option<TopLevelName>) -> Type {
        let path_value = &self.current_context()[path];
        assert_eq!(path_value.components.len(), 1, "Only single-component paths should have Origin::TypeResolution");
        let name = path_value.last_ident();

        let Some(id) = self.try_find_type_namespace_for_type_resolution(expected, name).or(fallback) else {
            return self.issue_name_not_in_scope_error(path);
        };

        // Remember what this `Origin::TypeResolution` path actually refers to from now on
        let (item, _) = GetItem(id.top_level_item).get(self.compiler);
        self.current_extended_context_mut().insert_path_origin(path, origin_of_top_level_definition(id, &item.kind));
        self.type_of_top_level_name(&id, path)
    }

    /// Issue a NameNotInScope error and return Type::Error
    fn issue_name_not_in_scope_error(&self, path: PathId) -> Type {
        let name = self.current_context()[path].last_name().clone();
        // A keyword used as a name was already reported by the parser
        if !Token::is_keyword_name(&name) {
            let location = self.current_context().path_location(path).clone();
            self.compiler.accumulate(Diagnostic::NameNotInScope { name, location });
        }
        Type::ERROR
    }

    fn try_find_type_namespace_for_type_resolution(&self, typ: &Type, constructor_name: &str) -> Option<TopLevelName> {
        match self.follow_type(typ) {
            Type::UserDefined(Origin::TopLevelDefinition(id)) => {
                // We found which type this name belongs to, but if it is a variant we have to
                // check which constructor we want.
                let RawItem(_, item_context) = GetItemRaw(id.top_level_item).get(self.compiler);
                let resolve = Resolve(id.top_level_item).get(self.compiler);
                let name_id = resolve
                    .top_level_names
                    .iter()
                    .find(|&&name| item_context.names[name].as_str() == constructor_name)?;

                Some(TopLevelName { top_level_item: id.top_level_item, local_name_id: *name_id })
            },
            Type::Function(function_type) => {
                self.try_find_type_namespace_for_type_resolution(&function_type.return_type, constructor_name)
            },
            Type::Application(constructor, _) => {
                self.try_find_type_namespace_for_type_resolution(constructor, constructor_name)
            },
            _ => None,
        }
    }

    /// Returns the instantiated type of a builtin value
    ///
    /// Will error if passed a builtin type
    fn check_builtin(&mut self, builtin: Builtin, locator: impl Locateable) -> Type {
        match builtin {
            Builtin::Unit
            | Builtin::Char
            | Builtin::Bool
            | Builtin::Ptr
            | Builtin::Array
            | Builtin::Never
            | Builtin::NonLocalReturn => {
                let name = Arc::new(builtin.to_string());
                let location = locator.locate(self);
                let (actual, expected) = (NameKind::Type, NameKind::Value);
                self.compiler.accumulate(Diagnostic::UnexpectedNameKind { name, actual, expected, location });
                Type::ERROR
            },
            // This needs to match various different function types generally in the form
            // `fn String ... -> a`. For simplicity a type variable is issued here, those working
            // on the stdlib should take care to only use intrinsics with the proper types.
            Builtin::Intrinsic => self.next_type_variable(),
        }
    }

    fn infer_call(&mut self, call: &cst::Call, expected: &Type, call_expr: ExprId, position: ExprPosition) -> Type {
        let implicits_before_call = self.implicits_mark();
        let mut call = Cow::Borrowed(call);

        // E.g. `push v 3` where `push` is only defined in the module declaring `v`'s type
        let first_argument = self.try_resolve_by_first_argument(&call);

        let index_method = self.index_method(call.function);
        let method_type = self.rewrite_trait_method_callee(call.function, &call.arguments);

        let index_method = index_method.filter(|_| matches!(method_type, Some((_, None))));
        if let Some((_, Some(dictionary_index))) = method_type {
            call.to_mut().arguments.remove(dictionary_index);
            self.current_extended_context_mut().insert_expr(call_expr, Expr::Call((*call).clone()));
        }

        let expected_parameter_types =
            mapvec(&call.arguments, |arg| ParameterType::new(self.next_type_variable(), arg.is_implicit));

        let effects_var = self.fresh_effect_row();
        let mut expected_function_type = Shared::new(FunctionType {
            once: self.next_once_variable(),
            parameters: expected_parameter_types.clone(),
            environment: self.next_type_variable(),
            return_type: expected.clone(),
            effects: effects_var.clone(),
        });
        let actual_function_type = match method_type {
            Some((method_type, _)) => method_type,
            None => {
                let expected = Type::Function(expected_function_type.clone());
                let actual = self.infer_expr_at(call.function, &expected, ExprPosition::Callee);
                self.record_sibling_call(call_expr, call.function);
                actual
            },
        };

        // Calling an erroneous callee is itself an error so that no further errors are issued for its result
        let actual_return_type = match self.follow_type(&actual_function_type).is_error() {
            true => Type::ERROR,
            false => self.next_type_variable(),
        };
        Shared::make_mut(&mut expected_function_type).return_type = actual_return_type.clone();

        // Errors from inferring the arguments themselves are excluded since they don't decide the
        // types of this call's implicits
        let mut errors_before = self.type_errors_reported.get();
        let mut coercion_errors = 0;
        // This coerce covers inserting any necessary implicit arguments to this function call
        self.coerce(
            &actual_function_type,
            &Type::Function(expected_function_type),
            call.function,
            Some(call_expr),
            TypeErrorKind::Callee,
        );
        coercion_errors += self.type_errors_reported.get() - errors_before;

        // FIXME: This is a hack. Type inference benefits if we can push down more expected types by
        // binding the return, which can affect argument types, but it can also lead to coercion errors.
        // As a compromise, we only unify non-type variable returns currently just because it
        // happened to keep most examples working.
        // The `[par 'p]` function expected decides what the argument is coerced to
        let par = self.par_function_places(expected).is_some();
        if !matches!(self.follow_type(&actual_return_type), Type::Variable(_))
            && (par || !self.needs_function_row_coercion(&actual_return_type, expected))
            && let Ok(bindings) = self.try_unify(&actual_return_type, expected)
            && !self.binds_undecided_environment(&bindings)
        {
            self.bindings.extend(bindings);
        }

        // Infer the arguments. For `+ - * / %`, allow auto-deref of operands.
        let deref_operands = self.is_arithmetic_operator(call.function);
        let mut explicit_implicits = Vec::new();
        let mut index_collection = None;
        for (index, (arg, expected_arg_type)) in call.arguments.iter().zip(expected_parameter_types).enumerate() {
            let kind = TypeErrorKind::CallArgument { index };
            if index > 0 && matches!(self.follow_type(&expected_arg_type.typ), Type::Function(_)) {
                self.resolve_call_implicits_early(implicits_before_call);
            }
            let parameter = &expected_arg_type.typ;
            let is_subject =
                index_method.is_none() && self.pending_implicit_of_subject(parameter, implicits_before_call).is_some();
            let actual = match &first_argument {
                // Already inferred to resolve the callee, inferring it again would repeat its side effects
                Some((first, typ)) if *first == arg.expr => typ.clone(),
                // TODO: Remove hack for Extract/Insert
                _ if index_method.is_some() && index <= 1 => {
                    let hint = self.next_type_variable();
                    let collection = index == 0 && position == ExprPosition::Referenced;
                    let position = if collection { position } else { ExprPosition::Value };
                    self.infer_expr_at(arg.expr, &hint, position)
                },
                // The subject of an impl is left unbound since the impl may need a function wrapped
                _ if is_subject => {
                    let hint = self.next_type_variable();
                    self.infer_expr(arg.expr, &hint)
                },
                _ => self.infer_expr(arg.expr, parameter),
            };
            if is_subject
                && let Some(subject) = self.function_subject_of_impl(parameter, implicits_before_call, &actual)
            {
                self.unify(&subject, parameter, kind, arg.expr);
            }
            errors_before = self.type_errors_reported.get();
            let actual = match index_method {
                Some(method) if index == 0 => {
                    index_collection = Some(expected_arg_type.typ.clone());
                    self.check_index_collection(arg.expr, actual, method, &expected_arg_type.typ)
                },
                Some(method) if index == 1 && index_collection.is_some() => {
                    let collection = index_collection.take().unwrap();
                    self.check_index_argument(arg.expr, actual, method, &collection, &expected_arg_type.typ)
                },
                _ => self.coerce_argument(arg.expr, actual, &expected_arg_type.typ, kind, deref_operands),
            };
            coercion_errors += self.type_errors_reported.get() - errors_before;
            if arg.is_implicit {
                explicit_implicits.push((expected_arg_type.typ, actual));
            }
        }

        // FIXME: Another related hack. Try to bind the return type now, this time if it has no unbound
        // type variables. Doing so results in some better results when resolving implicits early below.
        if index_method.is_none()
            && expected.free_vars(&self.bindings).is_empty()
            && !self.needs_function_row_coercion(&actual_return_type, expected)
            && let Ok(bindings) = self.try_unify(&actual_return_type, expected)
            && !self.binds_undecided_environment(&bindings)
        {
            self.bindings.extend(bindings);
        }

        errors_before = self.type_errors_reported.get();
        self.propagate_call_effects(&effects_var, implicits_before_call, &explicit_implicits, call.function);

        // Ideally we only coerce on call arguments, but this is currently needed.
        // TODO: Take another stab at cleaning up these call rules, but this took much iteration.
        // A function returned to be called immediately, e.g. `(make_fn ()) x`, never needs a wider
        // effect row since it is given the evidence for its own effects by the outer call.
        let widen_row = position != ExprPosition::Callee;
        let result =
            self.coerce_with(&actual_return_type, expected, call_expr, None, TypeErrorKind::CallReturn, widen_row);

        coercion_errors += self.type_errors_reported.get() - errors_before;
        if coercion_errors != 0 {
            self.item.calls_with_type_errors.insert(call.function);
        }
        result
    }

    /// If `function` names the method of `Extract` or `Insert`, return it
    fn index_method(&self, function: ExprId) -> Option<TraitMember> {
        let &Expr::Variable(path) = &self.current_extended_context()[function] else { return None };
        let Some(Origin::TraitMember(member)) = self.path_origin(path) else { return None };
        let name = member.trait_type_name();
        (name == self.extract_name || name == self.insert_name).then_some(member)
    }

    /// Check the collection of an index call, already inferred to have type `actual`.
    /// An unknown collection type is assumed to be borrowed since most impls are.
    /// TODO: This hack is currently only needed because in other calls we only auto-ref
    /// on trait methods that always need refs, regardless of impls.
    fn check_index_collection(
        &mut self, collection: ExprId, actual: Type, method: TraitMember, expected: &Type,
    ) -> Type {
        let kind = TypeErrorKind::CallArgument { index: 0 };

        if let Some((_, element)) = actual.reference_element(&self.bindings) {
            if !self.index_impl_exists(method, &actual) && self.index_impl_exists(method, &element) {
                self.coerce(&actual, &element, collection, None, kind.clone());
                self.unify(&element, expected, kind, collection);
                return element;
            }
        } else {
            let reference_kind = match method.trait_type_name() == self.insert_name {
                true => ReferenceKind::Mut,
                false => ReferenceKind::Ref,
            };
            let reference = self.reference_type(reference_kind, self.next_variable(Kind::Place), actual.clone());
            let borrow = !self.is_concrete_type_or_numeric_typevar(&actual)
                || (!self.index_impl_exists(method, &actual) && self.index_impl_exists(method, &reference));

            if borrow {
                let actual = self.coerce(&actual, &reference, collection, None, kind.clone());
                self.unify(&reference, expected, kind, collection);
                return actual;
            }
        }
        self.coerce(&actual, expected, collection, None, kind)
    }

    /// Check the index of an index call, which was already inferred to have the actual type. Impls
    /// like the one for HashMap take their key by reference, so the index is borrowed when only
    /// such an impl exists for the collection.
    fn check_index_argument(
        &mut self, index: ExprId, actual: Type, method: TraitMember, collection: &Type, expected: &Type,
    ) -> Type {
        let kind = TypeErrorKind::CallArgument { index: 1 };

        if actual.reference_element(&self.bindings).is_none() && self.is_concrete_type_or_numeric_typevar(&actual) {
            let reference = self.reference_type(ReferenceKind::Ref, self.next_variable(Kind::Place), actual.clone());
            if !self.index_impl_exists_for(method, collection, &actual)
                && self.index_impl_exists_for(method, collection, &reference)
            {
                let actual = self.coerce(&actual, &reference, index, None, kind.clone());
                self.unify(&reference, expected, kind, index);
                return actual;
            }
        }
        self.coerce(&actual, expected, index, None, kind)
    }

    /// Whether an impl of the trait of index method `method` could exist for `collection`
    fn index_impl_exists(&mut self, method: TraitMember, collection: &Type) -> bool {
        let trait_type = self.trait_type((method.trait_type_name(), method.generic_count as usize), collection.clone());
        self.implicit_candidate_exists(&trait_type)
    }

    /// Whether an impl of the given index method's trait could exist for the collection with this
    /// index
    fn index_impl_exists_for(&mut self, method: TraitMember, collection: &Type, index: &Type) -> bool {
        let mut trait_type =
            self.trait_type((method.trait_type_name(), method.generic_count as usize), collection.clone());
        if let Type::Application(_, args) = &mut trait_type {
            Shared::make_mut(args)[1] = index.clone();
        }
        self.implicit_candidate_exists(&trait_type)
    }

    /// If a call's function was not found by name, look it up in the module declaring the type of the
    /// first explicit argument, then remember what was found as the callee's origin.
    ///
    /// Returns the first argument and its type if it was inferred.
    fn try_resolve_by_first_argument(&mut self, call: &cst::Call) -> Option<(ExprId, Type)> {
        let Expr::Variable(path) = self.resolved_expr(call.function).into_owned() else { return None };
        if self.path_origin(path) != Some(Origin::ArgumentResolution) {
            return None;
        }

        let first = call.arguments.iter().find(|arg| !arg.is_implicit)?.expr;
        let hint = self.next_type_variable();
        let first_type = self.infer_expr(first, &hint);
        self.poke_type_with_implicits(&first_type);

        let name = self.current_context()[path].last_name().clone();
        let location = self.current_context().path_location(path).clone();

        let Some(id) = self.find_in_declaring_module(&first_type, &name) else {
            let diagnostic = match self.follow_type(&first_type) {
                // Numeric literals and errors have no declaring module to mention
                Type::Variable(_) if self.is_concrete_type_or_numeric_typevar(&first_type) => {
                    Diagnostic::NameNotInScope { name, location }
                },
                _ if first_type.contains_error(&self.bindings) => Diagnostic::NameNotInScope { name, location },
                Type::Variable(_) => Diagnostic::ArgumentTypeMustBeKnown { name, location },
                _ => {
                    let typ = self.type_to_string(&first_type);
                    Diagnostic::NameNotInArgumentModule { name, typ, location }
                },
            };
            self.compiler.accumulate(diagnostic);
            self.current_extended_context_mut().insert_expr(call.function, Expr::Error);
            return Some((first, first_type));
        };

        let (item, _) = GetItem(id.top_level_item).get(self.compiler);
        let origin = origin_of_top_level_definition(id, &item.kind);

        self.current_extended_context_mut().insert_path_origin(path, origin);
        Some((first, first_type))
    }

    /// Look up `name` in the module declaring `typ`, looking through references. Names in the
    /// current module always resolve by name, so only other modules' exports need searching.
    fn find_in_declaring_module(&self, typ: &Type, name: &cst::Name) -> Option<TopLevelName> {
        let module = self.declaring_module(typ)?;
        ExportedDefinitions(module).get(self.compiler).definitions.get(name).copied()
    }

    /// The module declaring `typ`. Builtin types have no declaring module, so each is
    /// assigned the stdlib module holding functions on it.
    fn declaring_module(&self, typ: &Type) -> Option<SourceFileId> {
        let module = match self.follow_type(typ) {
            Type::UserDefined(Origin::TopLevelDefinition(id)) => return Some(id.top_level_item.source_file),
            Type::Application(constructor, _) => {
                return match typ.reference_element(&self.bindings) {
                    Some((_, element)) => self.declaring_module(&element),
                    None => self.declaring_module(constructor),
                };
            },
            Type::Primitive(PrimitiveType::Bool) => return Some(SourceFileId::prelude()),
            Type::Primitive(PrimitiveType::Char) => "Char.an",
            Type::Primitive(PrimitiveType::Int(_) | PrimitiveType::Float(_)) => "Math.an",
            Type::Primitive(PrimitiveType::Pointer) => "Mem.an",
            Type::Primitive(PrimitiveType::Array) => "Array.an",
            Type::Variable(_) if self.is_concrete_type_or_numeric_typevar(typ) => "Math.an",
            _ => return None,
        };
        Some(SourceFileId::new(CrateId::STDLIB, std::path::Path::new(module)))
    }

    /// Convert a lambda's effects clause to an effect row or a fresh open row if omitted.
    fn effects_from_lambda_clause(&mut self, lambda: &cst::Lambda) -> Type {
        let Some(effects) = &lambda.effects else { return self.fresh_effect_row() };
        let mut local_kinds = types::LocalKinds::default();
        let effects = self.with_next_id(|next_id| {
            Type::from_cst_effects_clause(
                Some(effects),
                self.current_resolve(),
                self.compiler,
                next_id,
                &mut local_kinds,
                true,
                true,
                Some(&|name| self.local_place(name)),
            )
        });
        self.record_kinds(&effects, &Kind::Effect);
        effects
    }

    fn infer_lambda(&mut self, lambda: &cst::Lambda, expected: &Type, expr: ExprId, self_name: Option<NameId>) -> Type {
        let (function_type, function_expected) = match self.follow_type(expected) {
            Type::Function(function_type) => (function_type.clone(), true),
            _ => {
                let parameters = mapvec(&lambda.parameters, |param| {
                    types::ParameterType::new(self.next_type_variable(), param.is_implicit)
                });
                let environment = self.next_type_variable();
                let return_type = self.next_type_variable();
                let effects = self.effects_from_lambda_clause(lambda);
                let once = self.next_once_variable();
                let new_type = Shared::new(FunctionType { once, parameters, environment, return_type, effects });
                let function_type = Type::Function(new_type.clone());
                let function_expected = self.unify(expected, &function_type, TypeErrorKind::Lambda, expr);
                (new_type, function_expected)
            },
        };

        // Remember the return type so that it can be checked by `return` statements
        let old_return_type = self.current_return_type.clone();
        if !lambda.returns_from_enclosing_function() {
            self.current_return_type = Some(function_type.return_type.clone());
        }
        let old_effect_row = std::mem::replace(&mut self.current_effect_row, function_type.effects.clone());
        let old_deferred_effects = std::mem::take(&mut self.deferred_effects);
        let first_inner_lambda = self.pending_closure_count();

        self.push_implicits_scope_for(expr);
        self.check_function_parameter_count(&function_type.parameters, lambda.parameters.len(), expr);
        let parameter_lengths_match = function_type.parameters.len() == lambda.parameters.len();

        for (parameter, expected_type) in lambda.parameters.iter().zip(function_type.parameters.iter()) {
            // Avoid extra errors if the parameter length isn't as expected
            let expected_type = if parameter_lengths_match { &expected_type.typ } else { &Type::ERROR };
            self.check_irrefutable_pattern(parameter.pattern, expected_type);

            if parameter.is_mutable {
                self.record_mutable_pattern(parameter.pattern);
            }

            if parameter.is_implicit {
                self.add_implicit(parameter.pattern);
            }
        }

        // Required in case `function_type` has fewer parameters, to ensure we check all of `lambda.parameters`
        for parameter in lambda.parameters.iter().skip(function_type.parameters.len()) {
            self.check_irrefutable_pattern(parameter.pattern, &Type::ERROR);
        }

        let return_type = if let Some(return_type) = lambda.return_type.as_ref() {
            let return_type = self.from_cst_type(return_type, true);
            self.unify(&return_type, &function_type.return_type, TypeErrorKind::TypeAnnotationMismatch, expr);
            Cow::Owned(return_type)
        } else {
            Cow::Borrowed(&function_type.return_type)
        };

        let kind = match lambda.kind {
            cst::LambdaKind::WhileCondition => TypeErrorKind::Condition,
            cst::LambdaKind::ForBody
            | cst::LambdaKind::WhileBody
            | cst::LambdaKind::Function
            | cst::LambdaKind::Handle => TypeErrorKind::FunctionBody,
        };
        if lambda.kind == cst::LambdaKind::Handle {
            // The body and each branch of a handle are branches of its result, so one that diverges
            // shouldn't decide the type of the others
            let hint = self.branch_hint(&return_type);
            let body_type = self.infer_expr(lambda.body, &hint);
            if !self.diverges(&body_type) {
                self.check_inferred(&body_type, &return_type, lambda.body, kind);
            }
        } else {
            self.check_expr(lambda.body, &return_type, kind);
        }

        self.current_return_type = old_return_type;
        self.current_effect_row = old_effect_row;
        let deferred_effects = std::mem::replace(&mut self.deferred_effects, old_deferred_effects);

        let delayed = self.pop_implicits_scope();
        // The lambdas within this one have their effects before it decides its own
        if !delayed {
            self.discharge_pending_effects_from(first_inner_lambda);
        }
        let delayed_effects = self.discharge_effects(deferred_effects, &function_type, expr, delayed);

        // What the lambda captures is only known once every implicit argument within it is found
        let environment = function_type.environment.clone();
        let effects = (!delayed_effects.is_empty()).then(|| (delayed_effects, function_type.clone()));
        self.push_pending_closure(expr, environment, self_name, lambda.is_move, effects);

        // A function where none is expected is itself an error so that no further errors are issued for it
        if function_expected { Type::Function(function_type) } else { Type::ERROR }
    }

    /// Check a function's parameter count using the given parameter types as the expected count.
    /// Issues an error if the expected count does not match the actual count.
    fn check_function_parameter_count(
        &mut self, parameters: &Vec<types::ParameterType>, actual_count: usize, expr: ExprId,
    ) {
        if actual_count != parameters.len() {
            self.compiler.accumulate(Diagnostic::FunctionParameterCountMismatch {
                actual: actual_count,
                expected: parameters.len(),
                location: self.current_context().expr_location(expr).clone(),
            });
        }
    }

    fn infer_member_access(
        &mut self, member_access: &cst::MemberAccess, expected: &Type, expr: ExprId, position: ExprPosition,
    ) -> Type {
        let hint = self.next_type_variable();
        let object_position = if position == ExprPosition::Referenced { position } else { ExprPosition::Value };
        let struct_type = self.infer_expr_at(member_access.object, &hint, object_position);
        let struct_type = self.borrow_shared_operand(member_access.object, &struct_type).unwrap_or(struct_type);
        self.poke_type_with_implicits(&struct_type);
        let member = member_access.member;
        let member_name = self.member_name(member_access).clone();

        // The parser already reported a member access whose name is missing
        if member_name.is_empty() {
            return Type::ERROR;
        }

        let mut method_generics = None;
        let fields = self.get_field_types_and_method_generics(&struct_type, None, &mut method_generics);
        if let Some((field, field_index)) = fields.get(&member_name) {
            let field = field.clone();
            let field_index = *field_index;
            self.current_extended_context_mut().push_member_access_index(expr, field_index);
            self.name_types.insert(member, field.clone());
            if let Some(owner) = self.field_owner(&struct_type) {
                self.record_field_origin(member, owner, field_index);
            }

            // A dictionary's method is passed a reference to the dictionary's impl data when it is
            // called, so a method can only be accessed as a callee: `dictionary.method args`. A method
            // used as a value is wrapped in a lambda calling it: `fn p.. -> dictionary.method p..`
            let dictionary = struct_type.reference_or_pointer_element(&self.bindings).unwrap_or(&struct_type);
            let trait_application = dictionary.trait_application(&self.bindings, self.compiler);
            if position != ExprPosition::Referenced
                && let Some((trait_, arguments)) = trait_application
                && trait_.is_method(field_index as usize, self.compiler)
            {
                let method = field.reference_element(&self.bindings).map_or(field, |(_, method)| method);
                if let Some(arguments) = method_generics.or_else(|| arguments.map(<[Type]>::to_vec)) {
                    let context = self.current_extended_context_mut();
                    context.insert_method_instantiation(expr, trait_.type_name(), arguments);
                }
                return match position {
                    ExprPosition::Callee => method,
                    _ => self.wrap_trait_method(expr, method, expected),
                };
            }

            // Copy the field if the expected is not a reference and the field is Copy
            if position != ExprPosition::Referenced
                && expected.reference_element(&self.bindings).is_none()
                && let Some((_, inner_field_type)) = field.reference_element(&self.bindings)
                && self.type_is_copy(&inner_field_type, expr.locate(self))
            {
                let new_expr = self.auto_deref_coercion(expr, inner_field_type, false);
                self.current_extended_context_mut().insert_expr(expr, new_expr);
                return self.infer_expr(expr, expected);
            }
            field
        } else if matches!(self.follow_type(&struct_type), Type::Variable(_)) {
            let location = expr.locate(self);
            self.compiler.accumulate(Diagnostic::TypeMustBeKnownMemberAccess { location });
            Type::ERROR
        } else if struct_type.contains_error(&self.bindings) || self.has_unparsed_body(&struct_type) {
            // The error that made these fields unknown was already reported
            Type::ERROR
        } else {
            let typ = self.type_to_string(&struct_type);
            let location = expr.locate(self);
            self.compiler.accumulate(Diagnostic::NoSuchFieldForType { typ, location, name: member_name });
            Type::ERROR
        }
    }

    /// True if the type is a user-defined type whose body failed to parse, so its fields are unknown
    fn has_unparsed_body(&self, typ: &Type) -> bool {
        let Some(owner) = self.field_owner(typ) else { return false };
        let (item, _) = GetItem(owner.top_level_item).get(self.compiler);
        matches!(&item.kind, cst::TopLevelItemKind::TypeDefinition(definition)
            if matches!(definition.body, cst::TypeDefinitionBody::Error))
    }

    /// The user-defined type whose fields a value of type `typ` has, looking through a reference or pointer
    fn field_owner(&self, typ: &Type) -> Option<TopLevelName> {
        let typ = typ.pointer_element(&self.bindings).unwrap_or_else(|| typ.clone());
        self.find_type_name(&typ)
    }

    /// Record that `name` refers to the declaration of the field at `index` of `owner`.
    /// Positional fields have no declaration to refer to.
    fn record_field_origin(&mut self, name: NameId, owner: TopLevelName, index: u32) {
        if let Some(origin) = owner.field_origin(index, self.compiler) {
            self.current_extended_context_mut().insert_name_origin(name, origin);
        }
    }

    /// Find the name of the user-defined type `typ` refers to, unwrapping references and type applications.
    fn find_type_name(&self, typ: &Type) -> Option<TopLevelName> {
        match self.follow_type(typ) {
            Type::UserDefined(Origin::TopLevelDefinition(id)) => Some(*id),
            Type::Application(constructor, _) => match typ.reference_element(&self.bindings) {
                Some((_, element)) => self.find_type_name(&element),
                _ => self.find_type_name(constructor),
            },
            _ => None,
        }
    }

    /// Ensure `expr` in `mut expr` is actually mutable
    pub(super) fn check_mutable_borrow_of_place(&mut self, object: ExprId) {
        let Some(root) = self.owned_place_root(object) else { return };
        if self.current_extended_context().is_mutable_name(root) {
            return;
        }
        if let Some(path) = self.try_build_move_path(object) {
            let name = path.display_name(self.current_extended_context());
            let location = object.locate(self);
            self.compiler.accumulate(Diagnostic::MutableReferenceToImmutable { name, location });
        }
    }

    fn infer_if(&mut self, if_: &cst::If, expected: &Type, expr: ExprId) -> Type {
        self.check_expr(if_.condition, &Type::BOOL, TypeErrorKind::Condition);

        // With else, both branches must match. Without else, result is Unit and `then` may be any type.
        let then_expected = if if_.else_.is_some() { self.branch_hint(expected) } else { self.next_type_variable() };

        self.push_implicits_scope_for(if_.then);
        let then_type = self.infer_expr(if_.then, &then_expected);
        self.pop_implicits_scope();

        if let Some(else_) = if_.else_ {
            self.push_implicits_scope_for(else_);
            let else_expected = self.branch_hint(expected);
            let else_type = self.infer_expr(else_, &else_expected);
            self.pop_implicits_scope();

            self.join_branches(then_type, else_type, else_)
        } else {
            let ok = self.unify(&Type::UNIT, expected, TypeErrorKind::IfStatement, expr);
            // Return error on failure to help prevent cascading errors
            if ok { Type::UNIT } else { Type::ERROR }
        }
    }

    /// `body` has the type of the chain's `then`. See [cst::Chain]
    fn infer_chain(&mut self, chain: &cst::Chain, expected: &Type) -> Type {
        let body_expected = self.branch_hint(expected);
        let body_type = self.infer_expr(chain.body, &body_expected);

        self.push_implicits_scope_for(chain.else_);
        let else_expected = self.branch_hint(expected);
        let else_type = self.infer_expr(chain.else_, &else_expected);
        self.pop_implicits_scope();

        self.join_branches(body_type, else_type, chain.else_)
    }

    /// Returns the type of a value that may come from either of two branches, which is the type of
    /// whichever branch doesn't diverge
    fn join_branches(&mut self, then_type: Type, else_type: Type, else_: ExprId) -> Type {
        if self.diverges(&then_type) {
            else_type
        } else if self.diverges(&else_type) {
            then_type
        } else {
            let joined = self.branch_join_type(then_type);
            self.check_inferred(&else_type, &joined, else_, TypeErrorKind::Else);
            joined
        }
    }

    fn infer_match(&mut self, match_: &cst::Match, expected: &Type, expr: ExprId) -> Type {
        let scrutinee_hint = self.next_type_variable();

        // Push an implicits scope here so we can default any integers used in the match
        // to an `I32` before the decision tree checks occur. This lets us compile `match 1 | ...`
        // without errors that the type of `1` is not yet known.
        self.push_implicits_scope_for(expr);
        let scrutinee_type = self.infer_expr(match_.expression, &scrutinee_hint);
        let borrowed = self.borrow_shared_operand(match_.expression, &scrutinee_type);
        let expr_type = borrowed.unwrap_or_else(|| scrutinee_type.clone());

        let mut result_type = Type::NEVER;

        // Only a match which binds part of what it matches moves it
        let binds = match_.cases.iter().any(|(pattern, _)| self.pattern_binds_name(*pattern));
        for (pattern, branch) in match_.cases.iter() {
            if binds {
                self.alias_unbound_patterns(*pattern);
            }
            self.check_pattern_rec(*pattern, &expr_type, &scrutinee_type, false);
            self.push_implicits_scope_for(*branch);
            let undecided = self.diverges(&result_type);
            let branch_expected = self.branch_hint(if undecided { expected } else { &result_type });
            let branch_type = self.infer_expr(*branch, &branch_expected);
            if undecided {
                result_type = self.branch_join_type(branch_type);
            } else if !self.diverges(&branch_type) {
                self.check_inferred(&branch_type, &result_type, *branch, TypeErrorKind::MatchBranch);
            }
            self.pop_implicits_scope();
        }
        self.pop_implicits_scope();

        // Now compile the match into a decision tree. The `match expr | ...` expression will be
        // replaced with `<fresh> = expr; <decision tree>`
        let location = match_.expression.locate(self);
        let (match_var, match_var_name) = self.fresh_variable("match_var", expr_type.clone(), location.clone());

        // `<match_var> = <expression being matched>`
        let preamble = self.let_binding(match_var_name, match_.expression);

        if let Some(tree) = self.compile_decision_tree(match_var, &match_.cases, expr_type, location) {
            let context = self.current_extended_context_mut();
            context.insert_decision_tree(expr, preamble, tree);
        }

        result_type
    }

    fn infer_reference(&mut self, reference: &cst::Reference, expected: &Type) -> Type {
        // Use the expected element type as a hint when it is available
        let element_hint = match self.follow_type(expected) {
            Type::Application(_, args) if args.len() == 2 => args[1].clone(),
            _ => self.next_type_variable(),
        };

        let position = if reference.implicit { ExprPosition::Value } else { ExprPosition::Referenced };
        let element = self.infer_expr_at(reference.rhs, &element_hint, position);
        if reference.implicit && element.reference_element(&self.bindings).is_some() {
            return element;
        }
        if reference.kind == ReferenceKind::Mut {
            self.check_mutable_borrow_of_place(reference.rhs);
        }

        let place = self.infer_place(reference.rhs);
        self.reference_type(reference.kind, place, element)
    }

    fn infer_constructor(&mut self, constructor: &cst::Constructor, expected: &Type, id: ExprId) -> Type {
        // Type args on constructors are optional; any empty slots are filled with fresh type variables.
        let typ = self.from_cst_constructor_type(&constructor.typ);

        // Eagerly unify with expected so fields below check against concrete types. The caller reports any errors later.
        if let Ok(bindings) = self.try_unify(&typ, expected)
            && !self.binds_undecided_environment(&bindings)
        {
            self.bindings.extend(bindings);
        }

        // Only an impl of a trait has impl data, an impl of any other type is an ordinary constant.
        // Name resolution already rejected constructing a trait anywhere else.
        let impl_ = self.trait_impl_constructed_by(id);
        if let Some((impl_info, trait_)) = &impl_ {
            self.start_impl(impl_info, trait_, &typ, id);
        }

        // Map each field name to its index in the type's declaration order.
        // This is used when lowering to Mir when structs are converted into tuples.
        let mut field_order = BTreeMap::new();
        let field_types = match impl_ {
            Some(_) => self.impl_member_types(&typ),
            None => self.get_field_types(&typ, None),
        };
        let owner = self.field_owner(&typ);
        let methods = impl_.map_or_else(Default::default, |(_, trait_)| trait_.method_flags(self.compiler));

        for (name, expr) in &constructor.fields {
            let name_string = &self.current_context()[*name];
            let field = field_types.get(name_string).cloned();
            if let (Some(owner), Some((_, index))) = (owner, &field) {
                self.record_field_origin(*name, owner, *index);
            }
            let (expected_field_type, field_index) = field.unwrap_or((Type::ERROR, 0));

            if methods.get(field_index as usize) == Some(true) {
                self.check_impl_method(*expr, &expected_field_type);
            } else {
                self.check_expr(*expr, &expected_field_type, TypeErrorKind::ConstructorField);
            }
            self.check_name(*name, &expected_field_type);

            field_order.insert(*name, field_index);
        }

        self.current_extended_context_mut().push_constructor_field_order(id, field_order);
        typ
    }

    /// If the constructor `id` creates the value of an impl of a trait, return the impl and the trait
    fn trait_impl_constructed_by(&self, id: ExprId) -> Option<(&'local cst::ImplInfo, TraitDefinition)> {
        self.current_impl.clone().filter(|_| self.current_impl_constructor() == Some(id))
    }

    /// Start checking the constructor `id` of an impl of a trait. Its trait type ends in the impl's
    /// data type, which is applied to the impl's generics, see [Type::impl_data].
    fn start_impl(&mut self, impl_info: &cst::ImplInfo, trait_: &TraitDefinition, typ: &Type, id: ExprId) {
        let patterns = mapvec(self.current_impl_parameters(), |parameter| parameter.pattern);
        let parameter_types =
            mapvec(&patterns, |pattern| self.pattern_types.get(pattern).cloned().unwrap_or(Type::ERROR));
        let copy_parameters = self.impl_parameters_to_copy(&patterns, &parameter_types);
        let impl_index = trait_.impl_generic_index();
        match self.declared_types.get(&impl_info.name) {
            // Compared where the declared type's generics are rigid, since checking replaces some
            Some(declared) => {
                let body = declared.ignore_forall();
                let no_bindings = TypeBindings::default();
                let dictionary = body.return_type().unwrap_or(body);
                let expected = Type::impl_data(impl_info.name, body, impl_index, &no_bindings);
                if let Some(actual) = dictionary.impl_arg(&no_bindings, self.compiler)
                    && *actual != expected
                {
                    self.report_type_error(&expected, actual, TypeErrorKind::General, id);
                }
            },
            None => {
                if let (Some(impl_arg), Some(impl_type)) = (self.impl_arg(typ), self.item_types.get(&impl_info.name)) {
                    let expected = Type::impl_data(impl_info.name, impl_type, impl_index, &self.bindings);
                    self.unify(&expected, &impl_arg, TypeErrorKind::General, id);
                }
            },
        }
        let copy_scope = self.current_scope();
        self.item.impl_ = Some(ImplState { methods: Default::default(), copy_parameters, copy_scope });
        if trait_.is_coherent() {
            self.check_coherent_impl(impl_info.name, trait_, typ, id);
        }
    }

    /// Check that the impl `name` of a `#coherent` trait is the only impl its type can have
    fn check_coherent_impl(&mut self, name: TopLevelName, trait_: &TraitDefinition, typ: &Type, id: ExprId) {
        let trait_name = trait_.name().to_string();
        let location = id.locate(self);
        let subject = typ.trait_application(&self.bindings, self.compiler).and_then(|(_, args)| args?.first().cloned());
        let Some(subject) = subject.map(|subject| subject.follow_all(&self.bindings)) else { return };
        if subject.contains_error(&self.bindings) {
            return;
        }
        let arguments = match &subject {
            Type::Application(constructor, arguments) => {
                // A mutable place parameter's argument is always `mut`, which is no less general
                let item = constructor.defining_item(&self.bindings, self.compiler);
                let definition = item.as_ref().and_then(|(item, _)| item.type_definition());
                let is_mutable = |index: usize| {
                    definition
                        .is_some_and(|definition| definition.generics.get(index).is_some_and(|param| param.mutable))
                };
                mapvec(arguments.iter().enumerate(), |(index, argument)| match argument {
                    Type::PlaceProjection(base, segments, _) if segments.is_empty() && is_mutable(index) => {
                        base.as_ref().clone()
                    },
                    other => other.clone(),
                })
            },
            Type::Tuple(elements) => elements.to_vec(),
            _ => Vec::new(),
        };
        let distinct_generics = arguments
            .iter()
            .enumerate()
            .all(|(index, argument)| matches!(argument, Type::Generic(_)) && !arguments[..index].contains(argument));
        let key = TypeKey::from_type(&subject).filter(|key| !matches!(key, TypeKey::Function | TypeKey::Effects));
        let Some(key) = key.filter(|_| distinct_generics) else {
            self.compiler.accumulate(Diagnostic::CoherentImplNotGeneral { trait_name, location });
            return;
        };
        let module = name.top_level_item.source_file;
        if module != trait_.id().source_file && Some(module) != module_of_type_key(&key) {
            self.compiler.accumulate(Diagnostic::CoherentImplMisplaced { trait_name, location });
            return;
        }
        if let Some(first) = coherent_impl(trait_.id(), &key, self.compiler)
            && first != name
        {
            let first_location = first.location(self.compiler);
            self.compiler.accumulate(Diagnostic::DuplicateCoherentImpl { trait_name, first_location, location });
            return;
        }
        // A value is dropped by its type alone, with nothing to pass its impl
        let is_function = |typ| matches!(self.follow_type(typ), Type::Function(_));
        if self.item_types.get(&name).is_some_and(is_function) && trait_.id() == self.drop_trait().0.top_level_item {
            self.compiler.accumulate(Diagnostic::DropImplWithParameters { location });
        }
    }

    /// The trait of a trait dictionary type, if it is one
    pub(super) fn trait_definition(&self, dictionary: &Type) -> Option<TraitDefinition> {
        dictionary.trait_application(&self.bindings, self.compiler).map(|(trait_, _)| trait_)
    }

    /// True if the trait member is a method rather than a constant
    pub(super) fn trait_member_is_method(&self, member: TraitMember) -> bool {
        TraitDefinition::get(member.trait_type_name(), self.compiler)
            .is_some_and(|definition| definition.is_method(member.index as usize, self.compiler))
    }

    /// Replace `expr` with a lambda taking the given parameters and calling `expr` with them
    fn eta_expand(&mut self, expr: ExprId, parameters: Vec<ParameterType>) {
        let wrapper = self.create_closure_wrapper_for_implicit(expr, vec![None; parameters.len()], parameters);
        self.current_extended_context_mut().insert_expr(expr, wrapper);
    }

    /// Check an impl's method. A method is a function which reads the impl's parameters from the
    /// impl's data rather than capturing them. So that every method is a lambda which can do so,
    /// a method given as any other expression, e.g. `show = make_show prefix`, is eta-expanded to
    /// `show p1 = make_show prefix p1`. Note that this evaluates the expression on each call.
    fn check_impl_method(&mut self, expr: ExprId, method_type: &Type) {
        if !matches!(self.current_extended_context()[expr], Expr::Lambda(_))
            && let Type::Function(function) = self.follow_type(method_type)
        {
            let parameters = function.parameters.clone();
            self.eta_expand(expr, parameters);
        }
        if let Some(impl_) = &mut self.item.impl_ {
            impl_.methods.insert(expr);
        }
        self.check_expr(expr, method_type, TypeErrorKind::ConstructorField);
    }

    fn infer_handle(&mut self, handle: &cst::Handle, expected: &Type) -> Type {
        // Threading `expected` lets branch type resolution see it and Never-typed branches unify against it.
        let result_type = expected.clone();

        // TODO: Let users use this handler name to manually pick a handler when several are in scope.
        let handler_name_type = self.next_variable(Kind::Effect);
        self.name_types.insert(handle.handler_name, handler_name_type.clone());

        // The parser wraps the handled expression in `fn () -> <body>` to serve as the
        // coroutine's init function.
        let body_row = self.fresh_effect_row();
        let body_type = Type::Function(Shared::new(FunctionType {
            once: Type::MANY,
            parameters: vec![ParameterType::explicit(Type::UNIT)],
            environment: self.next_type_variable(),
            return_type: result_type.clone(),
            effects: body_row.clone(),
        }));
        self.expr_types.insert(handle.expression, body_type.clone());

        let mut handled_effect: Option<Type> = None;

        // Decided by the borrow checker once the effects of this handle are known. Until then this
        // is a row with an open end, as for a reference, so the type is known apart from its
        // places.
        let resume_places_end = self.next_variable(Kind::Place);
        let resume_places = Type::places(&[resume_places_end.clone()], &self.bindings, &TypeBindings::default());
        let resume_handle = Self::resume_handle_place(self.resume_handles.len());
        let resume_handles =
            Type::places(&[resume_handle, self.next_variable(Kind::Place)], &self.bindings, &TypeBindings::default());
        let mut operation_types = Vec::new();

        // Everything the handle itself may perform, which is what the body leaves unhandled and
        // what each branch performs. Calling resume runs the rest of the body and whichever
        // branches it reaches, so resume performs these as well.
        let combined = self.fresh_effect_row();
        self.open_handle_rows.push(combined.clone());

        // The effects each branch performs
        let mut branch_rows = Vec::with_capacity(handle.cases.len());

        // Each branch lambda and its expected type. Branches are inferred after the handled body so
        // the handled effect's arguments, and thus the types of the branch's parameters, are known.
        let mut branches = Vec::with_capacity(handle.cases.len());

        // For each case:
        // - pattern.function: fn args.. {Effect..} -> r can e
        // - branch lambda:    fn args.. resume -> expected can expected_effect
        // - resume:           fn r -> expected
        for (pattern, branch) in &handle.cases {
            let parameter_types = mapvec(&pattern.args, |_| ParameterType::explicit(self.next_type_variable()));
            let r = self.next_type_variable();
            let e = self.next_variable(Kind::Effect);

            // The effect operation is now an ordinary top-level function (see `build_method_types`).
            let function_type = Type::Function(Shared::new(FunctionType {
                once: Type::MANY,
                parameters: parameter_types.clone(),
                environment: Type::NO_CLOSURE_ENV,
                return_type: r.clone(),
                effects: e.clone(),
            }));
            let actual = self.infer_operation_pattern(pattern.function, *branch, &function_type);
            self.unify(&actual, &function_type, TypeErrorKind::EffectPattern, pattern.function);
            operation_types.extend(parameter_types.iter().map(|parameter| parameter.typ.clone()));
            operation_types.push(r.clone());
            let e = self.operation_effect(&e);

            match &handled_effect {
                None => handled_effect = Some(e),
                Some(existing) => {
                    self.unify(&e, existing, TypeErrorKind::General, pattern.function);
                },
            }

            // resume owns the rest of the handled computation, so calling it uses it up
            let resume_type = Type::Function(Shared::new(FunctionType {
                once: Type::ONCE,
                parameters: vec![ParameterType::explicit(r)],
                environment: Type::resume_env(resume_places.clone(), resume_handles.clone(), combined.clone()),
                return_type: result_type.clone(),
                effects: combined.clone(),
            }));

            let mut handler_params = parameter_types;
            handler_params.push(ParameterType::explicit(resume_type));
            let branch_row = self.fresh_effect_row();
            let handler_type = Type::Function(Shared::new(FunctionType {
                once: Type::MANY,
                parameters: handler_params,
                environment: self.next_type_variable(),
                return_type: result_type.clone(),
                effects: branch_row.clone(),
            }));
            branch_rows.push(branch_row);
            branches.push((*branch, handler_type));
        }

        // There's always at least one case, so `handled_effect` is always set by now.
        let handled_effect = handled_effect.as_ref().unwrap();
        let item = self.current_item.expect("handle expressions are within an item");
        let lambdas = std::iter::once((handle.expression, Some(handle.handler_name)));
        let lambdas = lambdas.chain(handle.cases.iter().map(|(_, branch)| (*branch, None))).collect();
        self.resume_handles.push(super::ResumeHandle { item, lambdas, operation_types });
        self.handled_effects.push((body_row.clone(), handled_effect.clone(), item, handle.cases[0].0.function));
        self.unify(&handler_name_type, handled_effect, TypeErrorKind::General, handle.expression);

        self.item.handle_lambdas.insert(handle.expression);
        self.item.handle_lambdas.extend(handle.cases.iter().map(|(_, branch)| *branch));

        let body_lambda = self.unwrap_lambda(handle.expression);

        // `Some(handler_name)` exempts the variable from being captured as a closure.
        // This is instead handled as a special case in the Mir builder
        self.infer_lambda(body_lambda, &body_type, handle.expression, Some(handle.handler_name));

        // Any unhandled effects escape this handler. Matching the handled effect against the body's
        // effects here also binds the handled effect's arguments, e.g. the `t` in `Throw t`.
        //
        // If the body performs the effect at several different types, we let the branches decide
        // which one is handled
        let several = self.count_effect(&body_row, handled_effect).is_some_and(|count| count > 1);
        let subtract_first = !several || self.effect_has_place_arguments(handled_effect);
        let subtract = |this: &mut Self| {
            let mut new_bindings = TypeBindings::default();
            let leftover = this.subtract_effect(&body_row, handled_effect, &mut new_bindings);
            this.bindings.extend(new_bindings);
            leftover
        };
        let early = subtract_first.then(|| subtract(self));

        for (branch, handler_type) in branches {
            let branch_lambda = self.unwrap_lambda(branch);
            self.expr_types.insert(branch, handler_type.clone());
            self.infer_lambda(branch_lambda, &handler_type, branch, None);
        }
        let leftover = early.unwrap_or_else(|| subtract(self));

        // If the body and every branch diverge, so does the handle
        let lambdas = std::iter::once(handle.expression).chain(handle.cases.iter().map(|(_, branch)| *branch));
        let all_diverge = lambdas
            .map(|lambda| self.unwrap_lambda(lambda).body)
            .all(|body| self.expr_types.get(&body).is_some_and(|typ| self.diverges(typ)));
        if all_diverge && matches!(self.follow_type(&result_type), Type::Variable(_)) {
            self.unify(&result_type, &Type::NEVER, TypeErrorKind::General, handle.expression);
        }

        // An effect only a branch performs is reported at that branch
        let ambient_row = self.current_effect_row.clone();
        let allowed = |row: &Type| self.try_unify(&self.split_deferred_effects(row).0, &ambient_row).is_ok();
        let branch_bodies = handle.cases.iter().map(|(_, branch)| self.unwrap_lambda(*branch).body);
        let disallowed = branch_bodies.zip(&branch_rows).find(|(_, row)| !allowed(row)).map(|(body, _)| body);
        let disallowed = disallowed.filter(|_| allowed(&leftover));
        let disallowed = disallowed.map(|body| self.find_call_performing(body, &|row| !allowed(row)).unwrap_or(body));
        let effects_location = disallowed.unwrap_or(handle.expression);

        // Reunifying with each row here lets us give a single error message of each unhandled capability
        self.unify(&leftover, &combined, TypeErrorKind::Effects, handle.expression);

        for branch_row in &branch_rows {
            self.unify(branch_row, &combined, TypeErrorKind::Effects, handle.expression);
        }
        self.open_handle_rows.pop();
        self.propagate_effects(&combined, effects_location);

        self.item.resume_sites.insert(handle.expression, (resume_places_end, combined));
        // Only a resume used as a value could go anywhere
        let is_value = |(pattern, branch): &(cst::HandlePattern, ExprId)| {
            self.handler_branch_resume_use(pattern.resume_name, *branch).0 == BranchResume::Value
        };
        if handle.cases.iter().any(is_value) {
            let branches = mapvec(&handle.cases, |(_, branch)| *branch);
            self.item.resume_value_handles.insert(handle.expression, branches);
        }

        result_type
    }

    /// Instantiate the operation a branch handles, leaving each place its effect does not name open
    fn infer_operation_pattern(&mut self, path: PathId, branch: ExprId, expected: &Type) -> Type {
        let name = match self.path_origin(path) {
            Some(Origin::EffectOperation { name, .. }) if !self.item_types.contains_key(&name) => name,
            _ => return self.infer_path(path, expected),
        };
        let typ = GetType(name).get(self.compiler);
        let Type::Forall(generics, body) = &typ else { return self.infer_path(path, expected) };

        let none = TypeBindings::default();
        let (mut named, mut given) = (Vec::new(), Vec::new());
        if let Type::Function(function) = body.as_ref() {
            named = self.operation_effect(&function.effects).free_vars(&none);
            for parameter in &function.parameters {
                given.extend(parameter.typ.free_vars(&none));
            }
        }
        let bindings = mapvec(generics.iter().zip(generics.kinds()), |(generic, kind)| {
            if *kind != Kind::Place || named.contains(generic) || !given.contains(generic) {
                return self.next_variable(kind.clone());
            }
            let end = self.next_variable(Kind::Place);
            self.item.operation_places.entry(branch).or_default().push(end.clone());
            Type::places(&[end], &self.bindings, &none)
        });
        for binding in &bindings {
            if let Type::Variable(id) = binding
                && self.has_kind(*id, &Kind::Effect)
            {
                self.deferred_effect_defaults.insert(*id);
            }
        }
        let actual = typ.apply_type(&bindings, &self.bindings);
        self.current_extended_context_mut().insert_instantiation(path, bindings);
        self.path_types.insert(path, actual.clone());
        actual
    }

    /// The effect an operation with this row belongs to, apart from any `Mutate` it declares
    fn operation_effect(&self, row: &Type) -> Type {
        let effects = self.collect_effects(row, &TypeBindings::default());
        let effect = effects.into_iter().find(|effect| self.mutated_places(effect).is_none());
        effect.unwrap_or_else(|| row.clone())
    }

    /// True if every argument of the effect is a place, so it is only ever performed at one type
    fn effect_has_place_arguments(&self, effect: &Type) -> bool {
        let Type::Application(constructor, _) = self.follow_type(effect) else { return false };
        match self.follow_type(constructor).constructor_kind(self.compiler) {
            Some(Kind::TypeConstructorComplex { params, .. }) => params.iter().all(|kind| *kind == Kind::Place),
            _ => false,
        }
    }

    /// The first call within `expr`, other than a call of a resume, whose function's effects match
    fn find_call_performing(&self, expr: ExprId, matches: &dyn Fn(&Type) -> bool) -> Option<ExprId> {
        let resolved = self.resolved_expr(expr);
        match resolved.as_ref() {
            cst::Expr::Lambda(_) => return None,
            cst::Expr::Call(call) => {
                if let Some(function) = self.expr_function_type(call.function)
                    && !self.is_resume_env(&function.environment)
                    && matches(&function.effects)
                {
                    return Some(expr);
                }
            },
            _ => (),
        }
        resolved.children().into_iter().find_map(|child| self.find_call_performing(child, matches))
    }

    /// Warn about each `handle` whose body never performs the handled effect. Handlers are
    /// scoped, so an effect variable or generic in the body's row is never the handled effect even
    /// if it is later instantiated to it.
    pub(super) fn check_handled_effects_are_performed(&mut self) {
        for (body_row, handled, item, case) in std::mem::take(&mut self.handled_effects) {
            if self.count_effect(&body_row, &handled) == Some(0) {
                self.current_item = Some(item);
                let effect = self.type_to_string(&handled);
                let location = case.locate(self);
                self.compiler.accumulate(Diagnostic::HandledEffectNotPerformed { effect, location });
            }
        }
        self.current_item = None;
    }

    /// How many effects in `row` share a head with `handled`, if that head is known
    fn count_effect(&self, row: &Type, handled: &Type) -> Option<usize> {
        let handled = self.effect_heads(handled).into_iter().next()??;
        Some(self.effect_heads(row).into_iter().filter(|head| *head == Some(handled)).count())
    }

    /// Remove `handled`'s effect(s) out of `row`
    fn subtract_effect(&self, row: &Type, handled: &Type, new_bindings: &mut TypeBindings) -> Type {
        let mut list = self.collect_effects(row, new_bindings);
        let to_remove = self.collect_effects(handled, new_bindings);

        for entry in &to_remove {
            if let Some(pos) = self.subtype_matching_effect(&list, |_| false, entry, Variance::Covariant, new_bindings)
            {
                list.remove(pos);
            }
            // Each use of the effect may name different `par` places
            let none = TypeBindings::default();
            let par = |effect: &Type| {
                matches!(effect, Type::Application(_, arguments)
                if arguments.iter().all(|argument| self.par_borrows_within(argument, argument, &none)))
            };
            while let Some(pos) =
                self.subtype_matching_effect(&list, |i| !par(&list[i]), entry, Variance::Covariant, new_bindings)
            {
                list.remove(pos);
            }
        }
        Type::effects(&list, &self.bindings, new_bindings)
    }

    /// Retrieve the [`cst::Lambda`] at `expr_id` or panic otherwise.
    fn unwrap_lambda(&self, expr_id: ExprId) -> &'local cst::Lambda {
        match &self.current_context()[expr_id] {
            Expr::Lambda(lambda) => lambda,
            other => unreachable!("Expected a lambda, found {other:?}"),
        }
    }

    fn infer_assignment(&mut self, assignment: &cst::Assignment) -> Type {
        let lhs_hint = self.next_type_variable();
        let mut lhs_type = self.infer_expr_at(assignment.lhs, &lhs_hint, ExprPosition::Referenced);

        let lhs_is_var = self.assigned_var(assignment.lhs).is_some();
        if !lhs_is_var && let Err(diagnostic) = self.check_lhs_mutable(assignment.lhs, true) {
            self.compiler.accumulate(diagnostic);
        }

        // Wrap `var`s in `mut` so `x := 3` becomes `mut x := 3` so the LHS of an assignment is
        // always a reference.
        let lhs_has_reference = self.follow_type(&lhs_type).reference_element(&self.bindings).is_some();
        let lhs_is_call = matches!(self.current_extended_context()[assignment.lhs], Expr::Call(_));

        if lhs_is_var || (!lhs_has_reference && !lhs_is_call) {
            lhs_type = self.borrow_in_place(assignment.lhs, ReferenceKind::Mut, lhs_type);
        }

        // If the LHS is a reference type (e.g. `p.x` where `p: mut Point` yields `mut I32`),
        // the RHS should match the inner (pointee) type rather than the reference wrapper.
        let lhs_followed = self.follow_type(&lhs_type);
        let lhs_is_ref = matches!(&lhs_followed, Type::Application(c, _)
            if matches!(self.follow_type(c), Type::Primitive(types::PrimitiveType::Reference)));

        let value_type = if lhs_is_ref {
            match self.follow_type(&lhs_type) {
                // Reference applications carry a lifetime in slot 0 and the element in slot 1.
                Type::Application(_, args) => args[1].clone(),
                _ => unreachable!(),
            }
        } else {
            lhs_type.clone()
        };

        // For compound assignments (+=, -=, etc.), resolve the operator function through
        // implicits dispatch. The operator has type `fn value_type value_type -> value_type`.
        if let Some((_, op_expr)) = assignment.op {
            let implicits_before_op = self.implicits_mark();
            let effects_var = self.fresh_effect_row();
            let expected_fn_type = Type::Function(Shared::new(FunctionType {
                once: self.next_once_variable(),
                parameters: vec![
                    ParameterType::explicit(value_type.clone()),
                    ParameterType::explicit(value_type.clone()),
                ],
                environment: self.next_type_variable(),
                return_type: value_type.clone(),
                effects: effects_var.clone(),
            }));
            // The operator may still have implicit parameters, so coerce before unifying
            let actual = match self.rewrite_trait_method_callee(op_expr, &[]) {
                Some((method_type, _)) => method_type,
                None => self.infer_expr(op_expr, &expected_fn_type),
            };
            match self.try_coercion(&actual, &expected_fn_type, op_expr, None) {
                super::CoercionOutcome::ReplacedExpr | super::CoercionOutcome::AutoRef => {
                    self.check_expr(op_expr, &expected_fn_type, TypeErrorKind::CompoundOperator);
                },
                super::CoercionOutcome::InPlaceCall | super::CoercionOutcome::None => {
                    self.unify(&actual, &expected_fn_type, TypeErrorKind::CompoundOperator, op_expr);
                },
                super::CoercionOutcome::FunctionEffects => unreachable!("try_coercion never coerces effects"),
            }

            // Same as a normal call: link the operator's effects to the ambient row.
            self.propagate_call_effects(&effects_var, implicits_before_op, &[], op_expr);
        }

        self.check_expr(assignment.rhs, &value_type, TypeErrorKind::Assignment);

        if let Some(places) = self.assignment_mutated_places(assignment.lhs) {
            self.constrain_mutable(&places);
            self.propagate_effects(&self.mutate_effect(places), assignment.lhs);
        }

        Type::UNIT
    }

    /// The places an assignment to `lhs` mutates
    pub(super) fn assignment_mutated_places(&self, lhs: ExprId) -> Option<Type> {
        if let Some(typ) = self.expr_types.get(&lhs)
            && self.is_mutable_reference(typ)
        {
            return typ.reference_places(&self.bindings);
        }
        match &self.current_extended_context()[lhs] {
            Expr::Call(call) => self.assignment_mutated_places(call.arguments.first()?.expr),
            _ => None,
        }
    }

    /// Walk a pattern declared with `var` and add every variable name it
    /// introduces to the mutable names.
    fn record_mutable_pattern(&mut self, pattern: PatternId) {
        match &self.current_context()[pattern] {
            Pattern::Variable(name) => {
                self.current_extended_context_mut().mark_mutable_name(*name);
            },
            Pattern::TypeAnnotation(inner, _) => {
                let inner = *inner;
                self.record_mutable_pattern(inner);
            },
            Pattern::Error => (),
            Pattern::Literal(_) => (),
            Pattern::Constructor(_, patterns) => {
                patterns.iter().for_each(|pattern| self.record_mutable_pattern(*pattern))
            },
            Pattern::ConstructorRest(_, args, name) => {
                args.iter().for_each(|pattern| self.record_mutable_pattern(*pattern));
                if let Some(name) = name {
                    self.current_extended_context_mut().mark_mutable_name(*name);
                }
            },
            Pattern::Or(alts) => {
                alts.iter().for_each(|pattern| self.record_mutable_pattern(*pattern));
            },
            Pattern::Alias(name, inner) => {
                self.current_extended_context_mut().mark_mutable_name(*name);
                self.record_mutable_pattern(*inner);
            },
        }
    }

    /// The mutable variable owning the storage this assigns to, if any
    pub(super) fn assigned_var(&self, lhs: ExprId) -> Option<NameId> {
        self.owned_place_root(lhs).filter(|root| self.current_extended_context().is_mutable_name(*root))
    }

    /// The place the left side of an assignment writes to. Inference rewrites an assignment to
    /// a place to assign through a mutable reference to it, so this is what that reference is to.
    pub(super) fn assignment_target(&self, lhs: ExprId) -> ExprId {
        match self.resolved_expr(lhs).as_ref() {
            Expr::Reference(reference) => reference.rhs,
            _ => lhs,
        }
    }

    /// If `expr` is a local or a field chain from one that never crosses a reference, return that local
    pub(super) fn owned_place_root(&self, expr: ExprId) -> Option<NameId> {
        self.classify_place(expr).filter(|_| !self.place_is_indirect(expr))?.local()
    }

    /// An assignment target must be a `var`, a field of one, or reached through a `mut` reference
    fn check_lhs_mutable(&mut self, lhs: ExprId, top: bool) -> Result<(), Diagnostic> {
        let expr = self.resolved_expr(lhs);
        if !matches!(expr.as_ref(), Expr::Variable(_))
            && let Some(result) = self.check_assign_through(lhs)
        {
            return result;
        }
        match expr.as_ref() {
            Expr::Variable(path) => {
                let path_id = *path;
                match self.path_origin(path_id) {
                    Some(Origin::Local(name)) => {
                        if self.current_extended_context().is_mutable_name(name) {
                            return Ok(());
                        }
                        if let Some(result) = self.check_assign_through(lhs) {
                            return result;
                        }
                        let name = self.current_extended_context()[name].clone();
                        Err(Diagnostic::AssignToImmutable { name: Some(name), location: path_id.locate(self) })
                    },
                    // Top-level definitions, builtins, and type-resolution paths are not assignable.
                    Some(_) => {
                        let path = self.current_extended_context()[path_id].to_string();
                        Err(Diagnostic::AssignToImmutable {
                            name: Some(Arc::new(path)),
                            location: path_id.locate(self),
                        })
                    },
                    // Unresolved name, ignore further errors
                    None => Ok(()),
                }
            },
            Expr::TypeAnnotation(ta) => self.check_lhs_mutable(ta.lhs, top),
            Expr::MemberAccess(access) => {
                let object = access.object;
                if let Some(typ) = self.pointer_field_type(lhs, object) {
                    let location = self.current_extended_context().expr_location(lhs);
                    return Err(Diagnostic::AssignThroughPointer { typ, location });
                }
                if let Some(typ) = self.expr_types.get(&object)
                    && self.is_mutable_reference(typ)
                {
                    return Ok(());
                }
                self.check_lhs_mutable(object, false)
            },
            // `r.* := value` assigns through `r`
            Expr::Call(call) if top && self.is_dereference(lhs) => {
                let operand = self.dereferenced_operand(call.arguments[0].expr);
                match self.expr_types.get(&operand) {
                    Some(typ) if !self.is_mutable_reference(typ) => {
                        let typ = self.type_to_string(typ);
                        let location = self.current_extended_context().expr_location(operand);
                        Err(Diagnostic::AssignThroughImmutableReference { typ, location })
                    },
                    _ => Ok(()),
                }
            },
            _ => {
                let location = self.current_extended_context().expr_location(lhs);
                Err(Diagnostic::AssignToImmutable { name: None, location })
            },
        }
    }

    /// The operand of a dereference as written, without the `ref` inferred for it
    fn dereferenced_operand(&self, operand: ExprId) -> ExprId {
        match self.current_extended_context().extended_expr(operand) {
            Some(Expr::Reference(reference)) => reference.rhs,
            _ => operand,
        }
    }

    /// The type of `access` if it is a pointer to a field reached through `object`
    fn pointer_field_type(&self, access: ExprId, object: ExprId) -> Option<String> {
        self.expr_types.get(&object)?.reference_or_pointer_element(&self.bindings)?;
        let typ = self.expr_types.get(&access)?;
        typ.pointer_element(&self.bindings)?;
        Some(self.type_to_string(typ))
    }

    /// `None` if `lhs` is not a reference, otherwise whether it may be assigned through
    fn check_assign_through(&self, lhs: ExprId) -> Option<Result<(), Diagnostic>> {
        let typ = self.expr_types.get(&lhs)?;
        if self.is_mutable_reference(typ) {
            return Some(Ok(()));
        }
        typ.reference_element(&self.bindings)?;
        let typ = self.type_to_string(typ);
        let location = self.current_extended_context().expr_location(lhs);
        Some(Err(Diagnostic::AssignThroughImmutableReference { typ, location }))
    }

    fn is_mutable_reference(&self, typ: &Type) -> bool {
        match typ.reference_element(&self.bindings) {
            Some((places, _)) => self.places_mutability(&places, &TypeBindings::default()) == Mutability::Mutable,
            None => false,
        }
    }

    /// Return can unify with any type locally so we don't need the expected type here
    fn check_return(&mut self, returned_expr: ExprId, id: ExprId) {
        match self.current_return_type.clone() {
            Some(expected_return) => {
                self.check_expr(returned_expr, &expected_return, TypeErrorKind::Return);
            },
            None => {
                let location = id.locate(self);
                self.compiler.accumulate(Diagnostic::ReturnNotInFunction { location });
            },
        }
    }

    /// A return within the lambdas of the point's body returns a value to this point, which returns
    /// it from the enclosing function.
    ///
    /// Returning to the point is the [Builtin::NonLocalReturn] effect. The point handles it, so it
    /// is left out of the effects the point passes on from its body. Its capability is the point
    /// itself. If the point is itself within a loop or handle, it returns to the point around it by
    /// performing the effect in turn.
    fn infer_return_point(&mut self, point: &cst::ReturnPoint, expected: &Type, id: ExprId) -> Type {
        let return_type = self.current_return_type.clone().unwrap_or(Type::ERROR);
        self.name_types.insert(point.returned, return_type);

        let body_row = self.fresh_effect_row();
        let outer_row = std::mem::replace(&mut self.current_effect_row, body_row);
        let typ = self.infer_expr(point.body, expected);
        let body_row = std::mem::replace(&mut self.current_effect_row, outer_row);

        let mut new_bindings = TypeBindings::default();
        let leftover = self.subtract_effect(&body_row, &Type::NON_LOCAL_RETURN, &mut new_bindings);
        self.bindings.extend(new_bindings);
        self.propagate_effects(&leftover, id);
        if point.non_local {
            self.perform_non_local_return(id);
        }
        typ
    }

    /// Add [Builtin::NonLocalReturn] to the effects of the function being checked, for returning to
    /// the return point with the given id
    fn perform_non_local_return(&mut self, id: ExprId) {
        let effects = Type::effects(&[Type::NON_LOCAL_RETURN], &self.bindings, &TypeBindings::default());
        self.propagate_effects(&effects, id);
    }

    pub(super) fn check_comptime(&self, _comptime: &cst::Comptime) {
        let location = self.current_context().location().clone();
        UnimplementedItem::Comptime.issue(self.compiler, location);
    }

    fn infer_array_literal(&mut self, elements: &[ExprId], expected: &Type) -> Type {
        let element_type = expected.array_element(&self.bindings).unwrap_or_else(|| self.next_type_variable());
        for element in elements {
            self.check_expr(*element, &element_type, TypeErrorKind::ArrayElement);
        }
        let array_args = Shared::new(vec![Type::U32(elements.len() as u32), element_type]);
        Type::Application(Shared::new(Type::ARRAY), array_args)
    }
}
