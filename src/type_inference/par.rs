//! Coerces functions to `[par 'p]` functions, which may run in parallel with the code around them
//! and borrow each place in `'p` until the effect they are given to is handled.

use crate::{
    diagnostics::Diagnostic,
    iterator_extensions::mapvec,
    name_resolution::{Origin, namespace::SourceFileId},
    parser::{
        cst::{self, ReferenceKind},
        ids::{ExprId, NameId},
    },
    shared_arc::Shared,
    type_inference::{
        FunctionPart, Locateable, TypeChecker,
        cst_traversal::ExprPosition,
        places::{EntryRoot, PlaceEntry, PlaceMode},
        row::is_open,
        types::{FunctionType, Type, TypeBindings},
    },
};

const PAR_SLOT: &str = "par_slot";
const PAR_BORROW: &str = "par_borrow";

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    /// If this is a `[par 'p]` function, returns `'p`
    pub(super) fn par_function_places(&self, typ: &Type) -> Option<Type> {
        let Type::Function(function) = self.follow_type(typ) else { return None };
        function.environment.par_env_places(self.compiler, &self.bindings)
    }

    /// `expected` with the `Mutate 'p` which `par_borrow` gives every function, whether or not it mutates
    fn par_hint(&self, expected: &Type) -> Type {
        let Type::Function(function) = self.follow_type(expected) else { return expected.clone() };
        let Some(places) = self.par_function_places(expected) else { return expected.clone() };
        let none = TypeBindings::default();
        let mut effects = self.collect_effects(&function.effects, &none);
        if effects.iter().any(|effect| self.is_mutate(effect)) {
            return expected.clone();
        }
        effects.push(self.mutate_of(places));
        let effects = Type::effects(&effects, &self.bindings, &none);
        Type::Function(Shared::new(FunctionType { effects, ..function.as_ref().clone() }))
    }

    /// True if a function is coerced to be used as the `[par 'p]` function `expected`
    pub(super) fn coerces_to_par(&mut self, expected: &Type) -> bool {
        if self.par_function_places(expected).is_none() {
            return false;
        }
        // The function which builds a `[par 'p]` function is not coerced to one itself
        let par_borrow = self.private_prelude_definition_origin(PAR_BORROW);
        !matches!(par_borrow, Origin::TopLevelDefinition(name) if self.current_item == Some(name.top_level_item))
    }

    /// True if `function` names the Prelude's `par_borrow`
    pub(super) fn is_par_borrow(&self, function: ExprId) -> bool {
        let par_borrow = self.std_origins.get(&(SourceFileId::prelude(), PAR_BORROW));
        let callee = match self.resolved_expr(function).as_ref() {
            cst::Expr::Variable(path) => self.path_origin(*path),
            _ => None,
        };
        callee.is_some() && callee.as_ref() == par_borrow
    }

    /// True if a value of type `actual` must be coerced to be used as the `[par 'p]` function `expected`
    pub(super) fn needs_par_coercion(&mut self, actual: &Type, expected: &Type) -> bool {
        if !self.coerces_to_par(expected) {
            return false;
        }
        let Type::Function(function) = self.follow_type(actual) else { return false };
        // An environment nothing decides may be that of a `[par 'p]` function itself
        let unknown = matches!(self.follow_type(&function.environment), Type::Variable(_))
            && self.pending_closure_of(&function.environment).is_none();
        !unknown && self.par_function_places(actual).is_none()
    }

    /// Each place the function at `original` captures, or may once its environment is decided
    fn captured_places(&mut self, expr: ExprId, original: ExprId, environment: &Type) -> Vec<PlaceEntry> {
        let mut captured = Vec::new();
        let lambdas = match self.follow_type(environment) {
            Type::Variable(_) => match self.resolved_expr(original).as_ref() {
                cst::Expr::Lambda(_) => vec![original],
                _ => mapvec(self.pending_closures_of(environment), |closure| closure.lambda),
            },
            _ => Vec::new(),
        };
        if lambdas.is_empty() {
            self.collect_borrowed_places(environment, &mut captured);
        }
        for lambda in lambdas {
            self.item.par_lambdas.push((expr, lambda));
            // A closure owns its `move` captures, dictionaries and each reference it uses
            let body = match self.resolved_expr(lambda).as_ref() {
                cst::Expr::Lambda(lambda) if !lambda.is_move => Some(lambda.body),
                _ => None,
            };
            for name in self.lambda_free_vars(lambda, None).free_vars {
                let owned =
                    |body| self.is_dictionary(name) || (self.holds_reference(name) && self.uses_value(body, name));
                if body.is_some_and(|body| !owned(body)) {
                    captured.push(self.binding_place(name).into());
                }
                if let Some(typ) = self.name_types.get(&name) {
                    self.collect_borrowed_places(typ, &mut captured);
                }
            }
        }
        captured
    }

    /// True if `name` is an immutable variable holding a reference
    pub(super) fn holds_reference(&self, name: NameId) -> bool {
        let reference = self.name_types.get(&name).is_some_and(|typ| typ.reference_element(&self.bindings).is_some());
        reference && !self.current_extended_context().is_mutable_name(name)
    }

    /// True if `expr` uses the value of the variable `name` rather than only making references to it
    fn uses_value(&self, expr: ExprId, name: NameId) -> bool {
        let is_name = |expr: ExprId| self.local_variable(expr) == Some(name);
        match self.resolved_expr(expr).as_ref() {
            cst::Expr::Reference(reference) if is_name(reference.rhs) => false,
            other => is_name(expr) || other.children().into_iter().any(|child| self.uses_value(child, name)),
        }
    }

    /// Error if the environment decided for a `[par 'p]` function refers to a place `'p` leaves out
    pub(super) fn check_par_captures(&mut self) {
        for (expr, original) in self.item.par_coercions.clone() {
            let Some(places) = self.expr_types.get(&expr).and_then(|typ| self.par_function_places(typ)) else {
                continue;
            };
            let Some(function) = self.expr_function_type(original) else { continue };
            let row = self.moded_entries(&places);
            let mut borrowed = Vec::new();
            self.collect_borrowed_places(&function.environment, &mut borrowed);
            for place in borrowed {
                let unbound = matches!(place.root, EntryRoot::Unbound(_));
                if !unbound && !row.iter().any(|(allowed, _)| place.is_within(allowed)) {
                    let place = self.type_to_string(&place.with_mode(None));
                    let location = expr.locate(self);
                    self.compiler.accumulate(Diagnostic::ParBorrowNotAllowed { place, location });
                }
            }
        }
    }

    /// Coerce the function at `expr` to the `[par 'p]` function `expected`, returning its new type
    pub(super) fn coerce_to_par(&mut self, expr: ExprId, expected: &Type, position: ExprPosition) -> Type {
        let original = self.wrap_in_par_borrow(expr);
        let typ = self.infer_expr_at(expr, &self.par_hint(expected), position);
        self.record_par_borrows(expr, original);
        typ
    }

    /// Replace the expression with `par_borrow (mut (par_slot expr))`, returning where it now is
    fn wrap_in_par_borrow(&mut self, expr: ExprId) -> ExprId {
        let location = expr.locate(self);
        let original = self.current_extended_context()[expr].clone();
        let original_type = self.expr_types.get(&expr).cloned().unwrap_or(Type::ERROR);
        let original = self.push_expr(original, original_type, location.clone());
        self.copy_expr_metadata(expr, original);

        let slot = self.private_prelude_variable(PAR_SLOT, Type::ERROR, location.clone());
        let slot = self.call_expr(slot, original, location.clone());
        let reference = cst::Reference { kind: ReferenceKind::Mut, rhs: slot, implicit: false };
        let reference = self.push_expr(cst::Expr::Reference(reference), Type::ERROR, location.clone());
        let borrow = self.private_prelude_variable(PAR_BORROW, Type::ERROR, location);
        let borrow = cst::Call { function: borrow, arguments: vec![cst::Argument::explicit(reference)] };
        self.current_extended_context_mut().insert_expr(expr, cst::Expr::Call(borrow));
        original
    }

    /// The `[par 'p]` function at `expr` borrows each place the function at `original` captures
    fn record_par_borrows(&mut self, expr: ExprId, original: ExprId) {
        let (Some(coerced), Some(function)) = (self.expr_function_type(original), self.expr_function_type(expr)) else {
            return;
        };
        let Some(places) = function.environment.par_env_places(self.compiler, &self.bindings) else { return };

        self.item.par_coercions.push((expr, original));
        let captured = self.captured_places(expr, original, &coerced.environment);
        let mut mutated = self.mutated_entries(&coerced.effects);
        mutated.retain(|entry| !is_row_end(entry));
        let borrows = mapvec(&captured, |entry| {
            let mutable = mutated.iter().any(|mutated| entry.overlaps(mutated));
            (entry.clone(), if mutable { PlaceMode::ParMut } else { PlaceMode::ParImm })
        });

        self.check_par_effects(&coerced.effects, &function.effects, &captured, expr);
        self.add_par_borrows(&places, borrows, expr);
    }

    /// Error if a function coerced to a `[par 'p]` function performs or mutates more than it allows
    fn check_par_effects(&self, actual: &Type, expected: &Type, captured: &[PlaceEntry], expr: ExprId) {
        let none = TypeBindings::default();
        let allowed = self.collect_effects(expected, &none);
        let heads = mapvec(&allowed, |effect| effect.effect_head(&self.bindings, &none));

        for effect in self.collect_effects(actual, &none) {
            let effect = effect.follow_all(&self.bindings);
            if let Some(places) = self.mutated_places(&effect) {
                for place in self.place_entries(&places) {
                    let known = |known: &PlaceEntry| place.overlaps(known);
                    if !is_row_end(&place) && !captured.iter().any(known) {
                        let place = self.type_to_string(&place.with_mode(None));
                        let location = expr.locate(self);
                        self.compiler.accumulate(Diagnostic::ParFunctionMutates { place, location });
                    }
                }
            } else if !is_open(&effect) && !heads.contains(&effect.effect_head(&self.bindings, &none)) {
                let kind = super::errors::TypeErrorKind::General;
                self.report_function_part(FunctionPart::Effects, actual, expected, kind, expr);
                return;
            }
        }
    }

    /// Add each place to the row of a `[par 'p]` function, or check that a decided row has it
    fn add_par_borrows(&mut self, places: &Type, borrows: Vec<(PlaceEntry, PlaceMode)>, expr: ExprId) {
        let none = TypeBindings::default();
        if let Type::Variable(id) = self.follow_type(places) {
            let borrows = mapvec(&borrows, |(entry, mode)| entry.with_mode(Some(*mode)));
            let row = Type::places(&borrows, &self.bindings, &none);
            self.bindings.insert(*id, row);
            return;
        }

        let row = self.moded_entries(places);
        let allows = |entry: &PlaceEntry, mode: PlaceMode| {
            row.iter().any(|(allowed, allowed_mode)| {
                entry.is_within(allowed)
                    && match allowed_mode {
                        Some(PlaceMode::ParMut) => true,
                        Some(PlaceMode::ParImm) => mode == PlaceMode::ParImm,
                        _ => false,
                    }
            })
        };
        let missing: Vec<_> = borrows.into_iter().filter(|(entry, mode)| !allows(entry, *mode)).collect();
        if missing.is_empty() {
            return;
        }

        // A row still being inferred grows to take the rest
        let open = row.iter().any(|(entry, mode)| mode.is_none() && is_row_end(entry));
        if open && matches!(places, Type::Variable(_)) {
            let missing = mapvec(&missing, |(entry, mode)| entry.with_mode(Some(*mode)));
            self.bind_places(places, &missing);
            return;
        }
        for (entry, mode) in missing {
            let place = self.type_to_string(&entry.with_mode(Some(mode)));
            let location = expr.locate(self);
            self.compiler.accumulate(Diagnostic::ParBorrowNotAllowed { place, location });
        }
    }

    /// Collect each place a value of the given type may refer to, apart from unbound row ends
    fn collect_borrowed_places(&self, typ: &Type, out: &mut Vec<PlaceEntry>) {
        let mut rows = Vec::new();
        self.collect_place_rows(typ, &mut rows);
        for row in rows {
            let entries = self.place_entries(&row);
            let known = entries.iter().any(|entry| !is_row_end(entry));
            for entry in entries {
                let open_end = known && is_row_end(&entry);
                if !open_end && !out.contains(&entry) {
                    out.push(entry);
                }
            }
        }
    }
}

/// True for the unbound end of a places row, which stands for no place unless something binds it
fn is_row_end(entry: &PlaceEntry) -> bool {
    matches!(entry.root, EntryRoot::Unbound(_)) && entry.segments.is_empty()
}
