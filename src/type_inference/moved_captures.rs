//! Decide which captures a closure takes by value. Note that `move fn`s try to take
//! all variables by value while normal fns only take a capture by value if their body
//! moves it, or if it is a reference the body uses.
//!
//! The second case follows Rust, where reading through a captured `ref T` copies the reference into
//! the closure rather than borrowing the variable which holds it. The closure then depends on what
//! the reference points to but not on that variable, so `fn i -> get m i` can be returned from the
//! function m was passed to.
//!
//! A mutable variable the body assigns is captured by reference even if the body also moves it,
//! since the assignment is meant to be seen outside of the closure. The borrow checker then
//! requires that it is assigned again before the closure can be left.
use std::collections::BTreeSet;

use crate::{
    diagnostics::Location,
    parser::{
        cst::{self, Expr},
        ids::{ExprId, NameId, PatternId},
    },
    type_inference::{Locateable, TypeChecker, patterns::WILDCARD_PATTERN, types::Type},
};

/// How the body of a closure uses its captures
#[derive(Default)]
struct CaptureUses {
    moved: BTreeSet<NameId>,
    /// Each captured mutable variable the body assigns
    assigned: BTreeSet<NameId>,
}

impl TypeChecker<'_, '_> {
    /// Returns each capture that the given closure takes by value. These are the ones its body may
    /// move without assigning and the references it uses.
    pub(super) fn moved_captures(&mut self, lambda: ExprId, captures: &BTreeSet<NameId>) -> BTreeSet<NameId> {
        let mut uses = CaptureUses::default();
        self.find_in_lambda_body(lambda, captures, &mut uses);
        uses.moved.difference(&uses.assigned).copied().collect()
    }

    fn find_in_lambda_body(&mut self, lambda: ExprId, captures: &BTreeSet<NameId>, uses: &mut CaptureUses) {
        if let Expr::Lambda(lambda) = self.resolved_expr(lambda).into_owned() {
            self.find_moved_captures(lambda.body, true, captures, uses);
        }
    }

    /// Record each of the captures that evaluating the expression may move or assign. `moves` is
    /// false if its value is used in place.
    fn find_moved_captures(&mut self, expr: ExprId, moves: bool, captures: &BTreeSet<NameId>, uses: &mut CaptureUses) {
        let mut find =
            |this: &mut Self, expr: ExprId, moves: bool| this.find_moved_captures(expr, moves, captures, uses);

        match self.resolved_expr(expr).into_owned() {
            Expr::Sequence(items) => {
                for item in items {
                    find(self, item.expr, moves);
                }
            },
            Expr::Definition(definition) => find(self, definition.rhs, moves),
            Expr::If(if_) => {
                find(self, if_.condition, moves);
                find(self, if_.then, moves);
                if let Some(else_) = if_.else_ {
                    find(self, else_, moves);
                }
            },
            Expr::Chain(chain) => {
                find(self, chain.body, moves);
                find(self, chain.else_, moves);
            },
            Expr::Match(match_) => {
                // Only patterns which bind part of the value move it
                let binds = match_.cases.iter().any(|(pattern, _)| self.pattern_binds_name(*pattern));
                self.find_operand_moved_captures(match_.expression, moves && binds, captures, uses);
                for (_, branch) in match_.cases.iter() {
                    self.find_moved_captures(*branch, moves, captures, uses);
                }
            },
            // A loop condition or body runs in place. It never owns what it captures, so what it
            // moves is moved out of this closure.
            Expr::Lambda(_) if self.is_loop_part(expr) => self.find_in_lambda_body(expr, captures, uses),
            Expr::Lambda(_) => {
                // A nested closure moves what it captures by value
                let environment = self.current_extended_context().get_closure_environment(expr).cloned();
                for name in environment.unwrap_or_default().intersection(captures) {
                    let by_value = self.current_extended_context().captures_by_value(expr, *name);
                    if by_value && (!self.capture_is_copy(*name) || self.is_copied_reference(*name)) {
                        uses.moved.insert(*name);
                    }
                }
            },
            Expr::Handle(handle) => {
                // The body and branches of a `handle` run in place
                for lambda in std::iter::once(handle.expression).chain(handle.cases.iter().map(|(_, branch)| *branch)) {
                    self.find_in_lambda_body(lambda, captures, uses);
                }
            },
            Expr::Return(return_) => find(self, return_.expression, moves),
            Expr::ReturnPoint(point) => find(self, point.body, moves),
            Expr::Assignment(assignment) => {
                // `x += v` reads `x` but `x := v` only writes it
                find(self, assignment.lhs, moves && assignment.op.is_some());
                find(self, assignment.rhs, moves);
                if let Some((_, op_expr)) = assignment.op {
                    find(self, op_expr, moves);
                }
                let target = self.assignment_target(assignment.lhs);
                if let Some(name) = self.assigned_var(target).filter(|name| captures.contains(name)) {
                    uses.assigned.insert(name);
                }
            },
            Expr::Reference(reference) => {
                // `ref x` borrows the variable x itself rather than using its value
                if !matches!(self.resolved_expr(reference.rhs).as_ref(), Expr::Variable(_)) {
                    self.find_operand_moved_captures(reference.rhs, false, captures, uses);
                }
            },
            Expr::MemberAccess(access) => {
                self.find_operand_moved_captures(access.object, false, captures, uses);
                if moves {
                    self.record_moved_capture(expr, true, captures, uses);
                }
            },
            Expr::Call(call) => {
                // Calling a `once fn` moves it. Calling any other function borrows it.
                let once = self
                    .expr_function_type(call.function)
                    .is_some_and(|function| *self.follow_type(&function.once) == Type::ONCE);
                self.find_operand_moved_captures(call.function, moves && once, captures, uses);
                for argument in call.arguments.iter() {
                    self.find_moved_captures(argument.expr, true, captures, uses);
                }
            },
            Expr::TypeAnnotation(annotation) => find(self, annotation.lhs, moves),
            Expr::Constructor(constructor) => {
                for (_, field) in constructor.fields.iter() {
                    find(self, *field, true);
                }
            },
            Expr::ArrayLiteral(elements) => {
                for element in elements {
                    find(self, element, true);
                }
            },
            Expr::Variable(_) => self.record_moved_capture(expr, moves, captures, uses),
            Expr::Literal(_) | Expr::Error | Expr::Extern(_) | Expr::Quoted(_) | Expr::Fallthrough => (),
            Expr::Is(_)
            | Expr::Do(_)
            | Expr::Loop(_)
            | Expr::While(_)
            | Expr::For(_)
            | Expr::Break
            | Expr::Continue
            | Expr::InterpolatedString(_) => {
                unreachable!("desugared before type inference")
            },
        }
    }

    /// Like [Self::find_moved_captures], but an `expr` which isn't a place produces a new value
    /// and so always moves what it reads
    fn find_operand_moved_captures(
        &mut self, expr: ExprId, moves: bool, captures: &BTreeSet<NameId>, uses: &mut CaptureUses,
    ) {
        let in_place = self.classify_place(expr).is_some_and(|place| place.is_named());
        self.find_moved_captures(expr, moves || !in_place, captures, uses);
    }

    /// Using the given place takes the capture it is rooted at by value if the capture is a
    /// reference, or if moves is true and this use moves it. A use moves the capture when it isn't
    /// read through a reference and its value isn't Copy.
    fn record_moved_capture(&mut self, expr: ExprId, moves: bool, captures: &BTreeSet<NameId>, uses: &mut CaptureUses) {
        let Some(name) = self.classify_place(expr).and_then(|place| place.local()) else { return };
        if !captures.contains(&name) || uses.moved.contains(&name) {
            return;
        }
        if self.is_copied_reference(name) {
            uses.moved.insert(name);
            return;
        }
        if !moves || self.place_is_indirect(expr) {
            return;
        }
        let Some(typ) = self.expr_types.get(&expr).cloned() else { return };
        if !self.may_be_copy(&typ, expr.locate(self)) {
            uses.moved.insert(name);
        }
    }

    /// True if the given name holds a Copy reference a closure can copy in. A var is excluded since
    /// the closure must see later assignments to it.
    pub(super) fn is_copied_reference(&mut self, name: NameId) -> bool {
        let typ = self.name_types[&name].clone();
        typ.reference_element(&self.bindings).is_some()
            && !self.current_extended_context().is_mutable_name(name)
            && self.type_is_copy(&typ, name.locate(self))
    }

    fn capture_is_copy(&mut self, name: NameId) -> bool {
        let typ = self.name_types[&name].clone();
        self.may_be_copy(&typ, name.locate(self))
    }

    /// A value whose type isn't known yet, such as an integer literal's, is assumed to be `Copy`.
    /// If it turns out to be moved, the borrow walk reports it.
    fn may_be_copy(&mut self, typ: &Type, location: Location) -> bool {
        matches!(self.follow_type(typ), Type::Variable(_)) || self.type_is_copy(typ, location)
    }

    /// Whether `pattern` binds any part of the value it matches. Wildcards are excluded.
    pub(super) fn pattern_binds_name(&self, pattern: PatternId) -> bool {
        match self.pattern_of(pattern).as_ref() {
            cst::Pattern::Variable(name) => !self.is_wildcard(*name),
            cst::Pattern::Alias(..) => true,
            cst::Pattern::Constructor(_, args) => args.iter().any(|arg| self.pattern_binds_name(*arg)),
            cst::Pattern::ConstructorRest(_, args, name) => {
                name.is_some() || args.iter().any(|arg| self.pattern_binds_name(*arg))
            },
            cst::Pattern::TypeAnnotation(inner, _) => self.pattern_binds_name(*inner),
            cst::Pattern::Or(alts) => alts.iter().any(|alt| self.pattern_binds_name(*alt)),
            cst::Pattern::Error | cst::Pattern::Literal(_) => false,
        }
    }

    pub(super) fn is_wildcard(&self, name: NameId) -> bool {
        self.current_extended_context()[name].as_str() == WILDCARD_PATTERN
    }
}
