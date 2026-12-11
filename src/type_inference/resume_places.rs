//! Decide what the resumes of each `handle` refer to.
//!
//! A resume holds the suspended body of its handle along with the branches it runs again, so it
//! refers to what a closure made of them would. The body and branches refer to what they capture
//! the same way a closure does. The suspended body also holds every reference it is in the middle
//! of using wherever it may suspend. Those are the references in its locals and in the values it
//! has already evaluated for a call it hasn't made yet. A call which may perform the handled effect
//! might also hold a reference into anything passed to it, so its arguments are referred to
//! unstably. A drop is such a call if dropping the value may perform the handled effect. Places
//! declared within the body are owned by the suspended body itself and are left out.
use rustc_hash::FxHashSet;

use crate::{
    incremental::GetType,
    name_resolution::Origin,
    parser::{
        cst::{self, Expr, PlaceSegment},
        ids::{ExprId, NameId, PathId, PatternId},
    },
    type_inference::{
        TypeChecker,
        fresh_expr::DropSlot,
        generics::Generic,
        kinds::Kind,
        places::{EntryRoot, Place, PlaceEntry, PlaceRoot},
        types::{Type, TypeBindings, TypeVariableId},
    },
};

/// What a handle body holds wherever it may suspend
struct Suspensions {
    handled: Origin,
    /// The locals declared within the body which are in scope
    locals: Vec<NameId>,
    /// Values already evaluated which are only used once a later one is
    in_flight: Vec<ExprId>,
    /// Places the body holds while suspended
    held: Vec<PlaceEntry>,
    /// Places reachable from what the body passed to a call which suspended it
    passed: Vec<PlaceEntry>,
}

impl TypeChecker<'_, '_> {
    /// A reference left without a place in a parameter of an operation points into the code
    /// performing the operation, which lends it until it is resumed. So in the handler branch, the
    /// reference refers to the interior of resume, which is moved by calling it.
    pub(super) fn record_lent_places(&mut self, operation: PathId, resume: NameId) {
        let Some(Origin::EffectOperation { name, .. }) = self.path_origin(operation) else { return };
        let Type::Forall(generics, body) = GetType(name).get(self.compiler) else { return };
        let Type::Function(function) = body.as_ref() else { return };
        let Some(instantiation) = self.current_extended_context().get_instantiation(operation).cloned() else { return };
        let none = TypeBindings::default();
        let mentions = |typ: &Type, generic: Generic| {
            let mut found = false;
            typ.for_each_subterm_under_binders(&none, &mut |subterm, _| found |= *subterm == Type::Generic(generic));
            found
        };
        for ((generic, kind), place) in generics.iter().zip(generics.kinds()).zip(instantiation) {
            let is_lent = !matches!(generic, Generic::Named(_))
                && *kind == Kind::Place
                && function.parameters.iter().any(|parameter| mentions(&parameter.typ, *generic));
            if is_lent {
                self.item.lent_places.push((place, resume));
            }
        }
    }

    /// Bind each place lent to a handler branch to the interior of the branch's resume
    pub(super) fn bind_lent_places(&mut self) {
        for (place, resume) in std::mem::take(&mut self.item.lent_places) {
            let resume = self.local_place(resume);
            let interior = Type::project_place(&resume, &[PlaceSegment::Unstable], &self.bindings, &TypeBindings::default());
            self.bind_places(&place, &[interior]);
        }
    }

    /// Every handle within `expr`
    pub(super) fn handles_within(&self, expr: ExprId) -> Vec<cst::Handle> {
        let mut handles = Vec::new();
        if !self.item.resume_sites.is_empty() {
            self.collect_handles(expr, &mut handles);
        }
        handles
    }

    /// Bind the resume places of each of the given handles. One handle may hold the resume of
    /// another, whose places are then among its own, so this repeats until none of them grows.
    pub(super) fn bind_resume_places(&mut self, handles: &[cst::Handle]) {
        loop {
            let mut grew = false;
            for handle in handles {
                grew |= self.bind_handle_resume_places(handle);
            }
            if !grew {
                break;
            }
        }
    }

    fn collect_handles(&self, expr: ExprId, handles: &mut Vec<cst::Handle>) {
        let expr = &self.current_extended_context()[expr];
        for child in expr.children() {
            self.collect_handles(child, handles);
        }
        if let Expr::Handle(handle) = expr {
            handles.push(handle.clone());
        }
    }

    /// Add what the resumes of the given handle refer to into their places. Rows are deduplicated,
    /// so this may run again once the handle captures more. Returns true if the places grew.
    pub(super) fn bind_handle_resume_places(&mut self, handle: &cst::Handle) -> bool {
        let Some(places) = self.resume_site(handle.expression) else { return false };
        let context = self.current_extended_context();
        let (owned, borrowed): (Vec<_>, Vec<_>) =
            context.closure_captures(handle.expression).partition(|name| context.captures_by_value(handle.expression, *name));

        let mut entries = Vec::new();
        let mut held = Vec::new();
        for name in &borrowed {
            entries.push(self.local_place(*name));
        }
        for name in owned.iter().chain(&borrowed) {
            self.collect_place_entries(&self.name_types[name], &mut held);
        }
        // A branch reads its captures afresh each time it runs. What the body owns is no longer
        // where it was declared, so a branch using it is already a use of a moved value.
        for (_, branch) in &handle.cases {
            for name in context.closure_captures(*branch) {
                if owned.contains(&name) || borrowed.contains(&name) {
                    continue;
                }
                if !context.captures_by_value(*branch, name) {
                    entries.push(self.local_place(name));
                }
                self.collect_place_entries(&self.name_types[&name], &mut held);
            }
        }

        let mut passed = Vec::new();
        if let Some(handled) = self.handled_effect_head(handle) {
            let mut suspensions =
                Suspensions { handled, locals: Vec::new(), in_flight: Vec::new(), held: Vec::new(), passed: Vec::new() };
            self.find_suspensions_in_lambda(handle.expression, &[], &mut suspensions);
            held.append(&mut suspensions.held);
            passed = suspensions.passed;
        }

        let inside = self.lambda_free_vars(handle.expression, None);
        let exprs: FxHashSet<ExprId> = inside.exprs.iter().copied().collect();
        let is_outside = |entry: &PlaceEntry| match entry.root {
            EntryRoot::Concrete(PlaceRoot::Variable(name)) => {
                !inside.defined_in_fn.contains(&name) && !owned.contains(&name)
            },
            EntryRoot::Concrete(PlaceRoot::Anonymous(expr, _)) => !exprs.contains(&expr),
            // The places of a resume are only unbound while it refers to nothing. Whatever it
            // comes to refer to is added once this runs again.
            EntryRoot::Unbound(id) => !self.is_resume_places_end(id),
            EntryRoot::Generic(_) => true,
        };
        let held = held.into_iter().filter(is_outside).map(|entry| self.entry_type(entry, false));
        let passed = passed.into_iter().filter(is_outside).map(|entry| self.entry_type(entry, true));
        entries.extend(held.chain(passed));
        if entries.is_empty() {
            return false;
        }
        let bound = self.place_entries(&places).len();
        self.bind_places(&places, &entries);
        self.place_entries(&places).len() != bound
    }

    fn is_resume_places_end(&self, id: TypeVariableId) -> bool {
        self.item.resume_sites.values().any(|places| self.same_places_row(id, places))
    }

    /// The head of the effect the given handle handles
    pub(super) fn handled_effect_head(&self, handle: &cst::Handle) -> Option<Origin> {
        let effect = self.name_types.get(&handle.handler_name)?;
        self.effect_heads(effect).into_iter().next().flatten()
    }

    /// The row entry for `entry`, through its interior if `unstable`
    fn entry_type(&self, entry: PlaceEntry, unstable: bool) -> Type {
        let mut segments = entry.segments;
        if unstable && !segments.contains(&PlaceSegment::Unstable) {
            segments.push(PlaceSegment::Unstable);
        }
        let base = match entry.root {
            EntryRoot::Concrete(root) => return self.place_entry(Place { root, segments }),
            EntryRoot::Generic(generic) => Type::Generic(generic),
            EntryRoot::Unbound(id) => Type::Variable(id),
        };
        Type::project_place(&base, &segments, &self.bindings, &TypeBindings::default())
    }

    /// Walk the body of a handle or of one of its branches, which run in place
    fn find_suspensions_in_lambda(&self, lambda: ExprId, declared: &[NameId], suspensions: &mut Suspensions) {
        let Expr::Lambda(lambda) = &self.current_extended_context()[lambda] else { return };
        let start = suspensions.locals.len();
        suspensions.locals.extend_from_slice(declared);
        self.find_suspensions_in(lambda.body, suspensions);
        suspensions.locals.truncate(start);
    }

    fn find_suspensions_in(&self, expr: ExprId, suspensions: &mut Suspensions) {
        let context = self.current_extended_context();
        let start = suspensions.locals.len();
        match &context[expr] {
            Expr::Sequence(items) => {
                for item in items {
                    self.find_suspensions_in(item.expr, suspensions);
                    if let Expr::Definition(definition) = &context[item.expr] {
                        self.declare_locals(definition.pattern, suspensions);
                    }
                }
            },
            Expr::Match(match_) => {
                self.find_suspensions_in(match_.expression, suspensions);
                for (pattern, branch) in match_.cases.iter() {
                    let start = suspensions.locals.len();
                    self.declare_locals(*pattern, suspensions);
                    self.find_suspensions_in(*branch, suspensions);
                    suspensions.locals.truncate(start);
                }
            },
            Expr::Call(call) => {
                let operands = std::iter::once(call.function).chain(call.arguments.iter().map(|argument| argument.expr));
                self.find_suspensions_in_flight(operands.clone(), suspensions);
                if self.may_suspend(call.function, suspensions.handled) {
                    self.record_suspension(operands, suspensions);
                }
            },
            Expr::Handle(handle) => {
                self.find_suspensions_in_lambda(handle.expression, &[], suspensions);
                for (pattern, branch) in &handle.cases {
                    let mut declared = vec![pattern.resume_name];
                    for argument in &pattern.args {
                        argument.for_each_variable(context, &mut |name| declared.push(name));
                    }
                    self.find_suspensions_in_lambda(*branch, &declared, suspensions);
                }
            },
            // A closure runs where it is called, which is a suspension point if it may perform
            // the handled effect
            Expr::Lambda(_) => (),
            other => match other.held_operands() {
                Some(operands) => self.find_suspensions_in_flight(operands.into_iter(), suspensions),
                None => {
                    for child in other.children() {
                        self.find_suspensions_in(child, suspensions);
                    }
                },
            },
        }
        // What the expression declared is still in scope while it is dropped
        self.find_suspensions_in_drops(expr, suspensions);
        suspensions.locals.truncate(start);
    }

    /// Walk the drops the borrow checker has recorded for the given expression. Those run after it
    /// is evaluated hold its value, and the others hold what it has evaluated so far.
    fn find_suspensions_in_drops(&self, expr: ExprId, suspensions: &mut Suspensions) {
        let context = self.current_extended_context();
        let slots = [
            DropSlot::After,
            DropSlot::BeforeJump,
            DropSlot::BeforeStore,
            DropSlot::BeforeCall,
            DropSlot::Otherwise,
            DropSlot::OnAbort,
        ];
        let start = suspensions.in_flight.len();
        for slot in slots.map(|slot| slot(expr)) {
            let drops = context.drops().get(slot);
            if drops.is_empty() {
                continue;
            }
            match slot {
                DropSlot::After(_) => suspensions.in_flight.push(expr),
                _ => suspensions.in_flight.extend(context[expr].children()),
            }
            for drop in drops {
                self.find_suspensions_in(*drop, suspensions);
            }
            suspensions.in_flight.truncate(start);
        }
    }

    fn find_suspensions_in_flight(&self, exprs: impl Iterator<Item = ExprId>, suspensions: &mut Suspensions) {
        let start = suspensions.in_flight.len();
        for expr in exprs {
            self.find_suspensions_in(expr, suspensions);
            suspensions.in_flight.push(expr);
        }
        suspensions.in_flight.truncate(start);
    }

    fn declare_locals(&self, pattern: PatternId, suspensions: &mut Suspensions) {
        pattern.for_each_variable(self.current_extended_context(), &mut |name| suspensions.locals.push(name));
    }

    /// True if calling `callee` may perform the handled effect. An effect variable is never the
    /// handled effect, since handlers are scoped.
    fn may_suspend(&self, callee: ExprId, handled: Origin) -> bool {
        self.expr_function_type(callee)
            .is_some_and(|function| self.effect_heads(&function.effects).contains(&Some(handled)))
    }

    fn record_suspension(&self, operands: impl Iterator<Item = ExprId>, suspensions: &mut Suspensions) {
        for name in &suspensions.locals {
            if let Some(typ) = self.name_types.get(name) {
                self.collect_place_entries(typ, &mut suspensions.held);
            }
        }
        for expr in &suspensions.in_flight {
            if let Some(typ) = self.expr_types.get(expr) {
                self.collect_place_entries(typ, &mut suspensions.held);
            }
        }
        for operand in operands {
            if let Some(typ) = self.expr_types.get(&operand) {
                self.collect_place_entries(typ, &mut suspensions.passed);
            }
        }
    }
}
