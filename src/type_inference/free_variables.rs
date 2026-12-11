use std::collections::BTreeSet;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    iterator_extensions::mapvec,
    name_resolution::Origin,
    parser::{
        cst,
        ids::{ExprId, NameId, PathId, PatternId},
    },
    shared_arc::Shared,
    type_inference::{
        HandlePart, TypeChecker,
        fresh_expr::ExtendedTopLevelContext,
        types::{PrimitiveType, Type},
    },
};

impl TypeChecker<'_, '_> {
    /// Finds the environment type for the given lambda. This involves finding the free variables
    /// within the lambda. This will unify the given `expected_environment_type` with the actual
    /// environment type found but will not actually perform closure conversion. Closure conversion
    /// is instead done while building the initial Mir.
    ///
    /// `pending` holds implicits that can only be found once this environment is decided, such as
    /// an impl for the lambda itself, along with the local implicits visible to each. Since an
    /// implicit requested within the lambda may resolve to any of those locals, the lambda captures
    /// them all.
    pub(super) fn check_for_closure(
        &mut self, id: ExprId, expected_environment_type: &Type, self_name: Option<NameId>, is_move: bool,
        pending: &[PendingImplicit],
    ) {
        let mut context = self.lambda_free_vars(id, self_name);

        for implicit in pending {
            if context.exprs.contains(&implicit.source) {
                for name in &implicit.implicits_in_scope {
                    context.check_name(*name);
                }
            }
        }

        let handle_part = self.item.handle_lambdas.get(&id).copied();
        let is_handle_lambda = handle_part.is_some();
        // Loop conditions and bodies run once per iteration so they can't own anything they move.
        // We leave their captures as references so that the borrow checker reports any such move as
        // a move in a loop.
        let never_owns = is_move || self.is_loop_part(id);
        let mut moved = if never_owns || context.free_vars.is_empty() || self.is_impl_method(id) {
            BTreeSet::new()
        } else {
            self.moved_captures(id, &context.free_vars)
        };
        // A branch of a handle may never run, in which case what it would move stays with the
        // enclosing scope. So it moves its captures in place and only copies in the references it
        // uses.
        if handle_part == Some(HandlePart::Branch) {
            moved.retain(|name| self.is_copied_reference(*name));
        }

        // The captures the lambda may drop. These are the ones it captures by value and, for a loop
        // condition or body, the ones a return within it may drop.
        let by_value = if is_move { &context.free_vars } else { &moved };
        let loop_return = self.item.loop_return_captures.get(&id).into_iter().flatten();
        let dropped = by_value.iter().chain(loop_return).copied().collect::<Vec<_>>();
        self.capture_drop_impls(&mut context, dropped);

        // The body or a branch of a `handle` may need to capture more once it is borrow checked, so
        // we leave its environment to [Self::bind_handle_environment]
        if !is_handle_lambda {
            let env_type = self.environment_type(id, &context.free_vars, is_move, &moved);
            self.unify_environment(&env_type, expected_environment_type, id);
        }

        // Only a closure which owns some of its captures can move them. Whether it does is left
        // for the borrow checker to decide.
        if !is_move
            && moved.is_empty()
            && let Some(function) = self.expr_function_type(id)
        {
            self.bind_if_unbound(&function.once, Type::MANY);
        }

        if !context.free_vars.is_empty() {
            if is_move {
                self.current_extended_context_mut().mark_move_closure(id);
            }
            if !moved.is_empty() {
                self.current_extended_context_mut().insert_moved_captures(id, moved);
            }
            self.current_extended_context_mut().insert_closure_environment(id, context.free_vars);
        }
    }

    /// True if `id` is the condition or body of a desugared loop
    pub(super) fn is_loop_part(&self, id: ExprId) -> bool {
        matches!(self.resolved_expr(id).as_ref(), cst::Expr::Lambda(lambda) if lambda.is_loop_part())
    }

    /// A return in the given loop condition or body may drop what the function it returns from
    /// still owns. A loop part only captures by reference, so we have it capture each local of that
    /// function in scope which may need to be dropped, along with whatever that function captures.
    /// We have to do this here since drops are only inserted once the loop part is borrow checked,
    /// after its environment is decided.
    pub(super) fn capture_for_loop_return(&mut self, loop_part: ExprId) {
        if self.item.loop_return_captures.contains_key(&loop_part) {
            return;
        }
        let Some(function) = &self.current_function else { return };
        let (function, self_name) = (function.lambda, function.self_name);

        let mut patterns = Vec::new();
        patterns_in_scope_at(self.current_extended_context(), function, loop_part, &mut patterns);
        let mut locals = FreeVars::default();
        for pattern in patterns {
            locals.declare_pattern(pattern, self);
        }

        let captures = self.lambda_free_vars(function, self_name);

        // The resume of a handle branch around the loop part may only be called there
        let needs_drop = |typ: &Type| !self.is_trivially_copy(typ) && !typ.is_resume(&self.bindings);
        let names = locals.defined_in_fn.into_iter().chain(captures.free_vars);
        let names = names.filter(|name| self.name_types.get(name).is_none_or(needs_drop));
        let names = names.collect();
        self.item.loop_return_captures.insert(loop_part, names);
    }

    /// Returns the environment type of the lambda `id` capturing `free_vars`. A `move` closure
    /// captures everything by value. Other closures capture what their body may move and each
    /// reference it uses by value, a var by mutable reference, and everything else by read-only
    /// reference.
    fn environment_type(
        &mut self, id: ExprId, free_vars: &BTreeSet<NameId>, is_move: bool, moved: &BTreeSet<NameId>,
    ) -> Type {
        let captures = mapvec(free_vars, |name| {
            // Capturing a name uses it, so a function it holds is instantiated like at any other use
            let typ = self.instantiate_unrecorded(self.name_types[name].clone()).0;
            if is_move || moved.contains(name) {
                return typ;
            }
            let kind = match self.current_extended_context().is_mutable_name(*name) {
                true => cst::ReferenceKind::Mut,
                false => cst::ReferenceKind::Ref,
            };
            let place = self.open_place(self.binding_place(*name));
            self.reference_type(kind, place, typ)
        });

        // The body and branches of a `handle` run in place so they are never copied or dropped
        if self.item.handle_lambdas.contains_key(&id) {
            return make_env_type(captures.into_iter());
        }
        self.closure_environment_type(captures)
    }

    /// Returns the environment type of a closure capturing values of the types `captures`. This is
    /// either the only capture or a pair of the first capture and the environment of the rest. This
    /// way a closure is `Copy` if its environment has a `Copy` impl, and is dropped by its
    /// environment's `Drop` impl.
    fn closure_environment_type(&self, captures: Vec<Type>) -> Type {
        let mut captures = captures.into_iter().rev();
        let Some(last) = captures.next() else { return Type::NO_CLOSURE_ENV };
        let pair = Shared::new(Type::UserDefined(Origin::TopLevelDefinition(self.pair_type())));
        captures.fold(last, |rest, capture| Type::Application(pair.clone(), Shared::new(vec![capture, rest])))
    }

    /// Capture each local `drop` refers to in the lambda `id`, which is the lambda, `handle` body,
    /// or `handle` branch that `drop` was inserted into
    pub(super) fn capture_for_drop(&mut self, id: ExprId, drop: ExprId) {
        let mut used = FreeVars::default();
        used.find_free_variables(drop, self);
        let context = self.current_extended_context();
        let mut free_vars = context.get_closure_environment(id).cloned().unwrap_or_default();
        // Temporaries read by a drop are bound where the drop runs, inside the lambda
        free_vars.extend(used.free_vars.into_iter().filter(|name| !context.drops().names_temporary(*name)));
        self.current_extended_context_mut().insert_closure_environment(id, free_vars);
    }

    /// Decide the environment of the lambda `id` (or `handle` body or branch) now that everything
    /// it captures is known
    pub(super) fn bind_handle_environment(&mut self, id: ExprId) {
        let context = self.current_extended_context();
        let free_vars = context.get_closure_environment(id).cloned().unwrap_or_default();
        let is_move = context.is_move_closure(id);
        let moved = context.moved_captures(id).cloned().unwrap_or_default();
        let Some(Type::Function(function)) = self.expr_types.get(&id).cloned() else { return };
        let env_type = self.environment_type(id, &free_vars, is_move, &moved);
        self.unify_environment(&env_type, &function.environment, id);
    }

    /// True if `typ` is the type of a number literal that hasn't been resolved to a number type yet
    pub(super) fn is_unresolved_literal(&self, typ: &Type) -> bool {
        match self.follow_type(typ) {
            Type::Variable(id) => self.is_integer_type_variable(*id) || self.is_float_type_variable(*id),
            _ => false,
        }
    }

    /// True if `lambda` is a method of the impl being checked. These read the impl's parameters
    /// from its data rather than capturing them.
    pub(super) fn is_impl_method(&self, lambda: ExprId) -> bool {
        self.item.impl_.as_ref().is_some_and(|impl_| impl_.methods.contains(&lambda))
    }

    /// Find the free variables of the given lambda, which may refer to itself by self_name. An
    /// impl's method reads the impl's parameters from the impl's data instead of capturing them.
    pub(super) fn lambda_free_vars(&self, id: ExprId, self_name: Option<NameId>) -> FreeVars {
        let mut context = FreeVars::default();
        if self.is_impl_method(id) {
            for parameter in self.current_impl_parameters() {
                context.declare_pattern(parameter.pattern, self);
            }
        }
        context.defined_in_fn.extend(self_name);
        context.find_free_variables(id, self);
        context
    }

    /// How the given branch of a handle expression uses its resume variable
    pub(super) fn handler_branch_resume_use(&self, resume_name: NameId, branch: ExprId) -> BranchResume {
        let cst::Expr::Lambda(lambda) = &self.current_extended_context()[branch] else { unreachable!() };
        let mut context = FreeVars { resume: Some(resume_name), ..FreeVars::default() };
        context.find_free_variables(lambda.body, self);
        if context.resume_used_as_value {
            BranchResume::Value
        } else if context.resume_is_called {
            BranchResume::Called
        } else {
            BranchResume::Unused
        }
    }
}

/// What a handler branch does with its resume
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BranchResume {
    Unused,
    /// Only ever called, directly in the branch
    Called,
    /// Used any other way, such as being passed along, stored, captured by a closure, or called
    /// inside one or inside the body or a branch of a nested handle
    Value,
}

/// An implicit that can't be found until a lambda's environment is decided. See
/// [TypeChecker::check_for_closure]
pub(super) struct PendingImplicit {
    /// The expression requesting the implicit
    pub(super) source: ExprId,
    /// The local implicits in scope where it is requested
    pub(super) implicits_in_scope: Vec<NameId>,
}

#[derive(Default)]
pub(super) struct FreeVars {
    /// The free variables found
    pub(super) free_vars: BTreeSet<NameId>,

    /// The first expression each free variable is used in
    pub(super) use_sites: FxHashMap<NameId, ExprId>,

    // We don't care about different scopes within the function
    pub(super) defined_in_fn: FxHashSet<NameId>,

    /// Every expression searched
    pub(super) exprs: Vec<ExprId>,

    /// The resume of the handler branch being searched, if its uses are of interest
    resume: Option<NameId>,
    /// The number of lambdas between the branch and the expression being searched
    lambda_depth: usize,
    /// How many of those lambdas are closures rather than the body or a branch of a handle
    closure_depth: usize,
    resume_is_called: bool,
    /// True if resume is used other than by calling it directly in its branch. A call inside the
    /// body or a branch of a nested handle counts, since resume is captured there.
    resume_used_as_value: bool,
}

impl FreeVars {
    pub(super) fn find_free_variables(&mut self, expr: ExprId, checker: &TypeChecker) {
        self.exprs.push(expr);
        match &checker.current_extended_context()[expr] {
            cst::Expr::Error => (),
            cst::Expr::Literal(_) => (),
            cst::Expr::Extern(_) => (),
            cst::Expr::Variable(path) => self.find_free_variable(*path, expr, checker),
            cst::Expr::Sequence(items) => {
                for item in items {
                    self.find_free_variables(item.expr, checker);
                }
            },
            cst::Expr::Definition(definition) => {
                self.declare_pattern(definition.pattern, checker);
                self.find_free_variables(definition.rhs, checker);
            },
            cst::Expr::MemberAccess(access) => self.find_free_variables(access.object, checker),
            cst::Expr::Call(call) => {
                if self.closure_depth == 0 && self.is_resume(call.function, checker) {
                    self.resume_is_called |= self.lambda_depth == 0;
                    self.resume_used_as_value |= self.lambda_depth != 0;
                } else {
                    self.find_free_variables(call.function, checker);
                }
                for argument in call.arguments.iter() {
                    self.find_free_variables(argument.expr, checker);
                }
            },
            cst::Expr::Lambda(lambda) => {
                for parameter in lambda.parameters.iter() {
                    self.declare_pattern(parameter.pattern, checker);
                }
                let closure = usize::from(lambda.kind != cst::LambdaKind::Handle);
                self.lambda_depth += 1;
                self.closure_depth += closure;
                self.find_free_variables(lambda.body, checker);
                self.lambda_depth -= 1;
                self.closure_depth -= closure;
                // A loop condition or body may capture more than it mentions
                if let Some(captures) = checker.item.loop_return_captures.get(&expr) {
                    for name in captures {
                        self.check_name(*name);
                    }
                }
            },
            cst::Expr::If(if_) => {
                self.find_free_variables(if_.condition, checker);
                self.find_free_variables(if_.then, checker);
                if let Some(else_) = if_.else_ {
                    self.find_free_variables(else_, checker);
                }
            },
            cst::Expr::Match(match_) => {
                self.find_free_variables(match_.expression, checker);
                for (pattern, branch) in match_.cases.iter() {
                    self.declare_pattern(*pattern, checker);
                    self.find_free_variables(*branch, checker);
                }
            },
            cst::Expr::Chain(chain) => {
                self.find_free_variables(chain.body, checker);
                self.find_free_variables(chain.else_, checker);
            },
            cst::Expr::Fallthrough => (),
            cst::Expr::Is(_) => unreachable!("Expr::Is should be desugared during GetItem"),
            cst::Expr::Do(_) => unreachable!("Expr::Do should be desugared during GetItem"),
            cst::Expr::Handle(handle) => {
                // Declared by the `handle` itself so refs inside the body lambda aren't reported as captures.
                self.defined_in_fn.insert(handle.handler_name);
                self.find_free_variables(handle.expression, checker);
                for (pattern, branch) in handle.cases.iter() {
                    for argument in pattern.args.iter() {
                        self.declare_pattern(*argument, checker);
                    }
                    // Declare resume so it isn't counted as free.
                    self.defined_in_fn.insert(pattern.resume_name);
                    self.find_free_variables(*branch, checker);
                }
            },
            cst::Expr::Reference(reference) => self.find_free_variables(reference.rhs, checker),
            cst::Expr::TypeAnnotation(annotation) => self.find_free_variables(annotation.lhs, checker),
            cst::Expr::Constructor(constructor) => {
                for (_name, expr) in constructor.fields.iter() {
                    self.find_free_variables(*expr, checker);
                }
            },
            cst::Expr::Loop(_) | cst::Expr::While(_) | cst::Expr::For(_) | cst::Expr::Break | cst::Expr::Continue => {
                unreachable!("Loops should be desugared before finding free variables")
            },
            cst::Expr::Quoted(_) => (),
            cst::Expr::Return(return_) => self.find_free_variables(return_.expression, checker),
            cst::Expr::ReturnPoint(point) => self.find_free_variables(point.body, checker),
            cst::Expr::Assignment(assignment) => {
                self.find_free_variables(assignment.lhs, checker);
                self.find_free_variables(assignment.rhs, checker);
                if let Some((_, op_expr)) = assignment.op {
                    self.find_free_variables(op_expr, checker);
                }
            },
            cst::Expr::InterpolatedString(_) => {
                unreachable!("InterpolatedString should be desugared before finding free variables")
            },
            cst::Expr::ArrayLiteral(elements) => {
                for element in elements.clone() {
                    self.find_free_variables(element, checker);
                }
            },
        }
    }

    /// Inserts any [NameId]s of values within this [PatternId] into `self.defined_in_fn`
    fn declare_pattern(&mut self, pattern: PatternId, checker: &TypeChecker) {
        match &checker.current_extended_context()[pattern] {
            cst::Pattern::Error => (),
            cst::Pattern::Variable(name) => {
                self.defined_in_fn.insert(*name);
            },
            cst::Pattern::Literal(_) => (),
            cst::Pattern::Constructor(_, fields) => {
                for field in fields {
                    self.declare_pattern(*field, checker);
                }
            },
            cst::Pattern::ConstructorRest(_, args, name) => {
                for arg in args {
                    self.declare_pattern(*arg, checker);
                }
                if let Some(name) = name {
                    self.defined_in_fn.insert(*name);
                }
            },
            cst::Pattern::TypeAnnotation(pattern, _) => self.declare_pattern(*pattern, checker),
            cst::Pattern::Or(alts) => {
                // Each alt binds the same names, so we only need to walk the first.
                if let Some(alt) = alts.first() {
                    self.declare_pattern(*alt, checker);
                }
            },
            cst::Pattern::Alias(name, inner) => {
                self.defined_in_fn.insert(*name);
                self.declare_pattern(*inner, checker);
            },
        }
    }

    fn find_free_variable(&mut self, path: PathId, expr: ExprId, checker: &TypeChecker) {
        if self.is_resume(expr, checker) {
            self.resume_used_as_value = true;
        }
        if let Some(Origin::Local(name)) = checker.path_origin(path)
            && self.check_name(name)
        {
            self.use_sites.entry(name).or_insert(expr);
        }
    }

    /// True if the given expression is the resume variable being looked for
    fn is_resume(&self, expr: ExprId, checker: &TypeChecker) -> bool {
        let cst::Expr::Variable(path) = &checker.current_extended_context()[expr] else { return false };
        self.resume.is_some()
            && matches!(checker.path_origin(*path), Some(Origin::Local(name)) if Some(name) == self.resume)
    }

    /// Returns true if `name` is free
    pub(super) fn check_name(&mut self, name: NameId) -> bool {
        let free = !self.defined_in_fn.contains(&name);
        if free {
            self.free_vars.insert(name);
        }
        free
    }
}

fn make_env_type(free_vars: impl ExactSizeIterator<Item = Type>) -> Type {
    if free_vars.len() == 0 {
        return Type::Primitive(PrimitiveType::NoClosureEnv);
    }
    Type::Tuple(Shared::new(free_vars.collect()))
}

/// Push each pattern within the expression whose names are in scope at the target. Returns false
/// without pushing anything if the target isn't within the expression.
fn patterns_in_scope_at(
    context: &ExtendedTopLevelContext, expr: ExprId, target: ExprId, patterns: &mut Vec<PatternId>,
) -> bool {
    if expr == target {
        return true;
    }
    let start = patterns.len();
    let found = match &context[expr] {
        cst::Expr::Sequence(items) => items.iter().any(|item| {
            let found = patterns_in_scope_at(context, item.expr, target, patterns);
            if !found && let cst::Expr::Definition(definition) = &context[item.expr] {
                patterns.push(definition.pattern);
            }
            found
        }),
        cst::Expr::Lambda(lambda) => {
            patterns.extend(lambda.parameters.iter().map(|parameter| parameter.pattern));
            patterns_in_scope_at(context, lambda.body, target, patterns)
        },
        cst::Expr::Match(match_) => {
            patterns_in_scope_at(context, match_.expression, target, patterns)
                || match_.cases.iter().any(|(pattern, branch)| {
                    patterns.push(*pattern);
                    let found = patterns_in_scope_at(context, *branch, target, patterns);
                    if !found {
                        patterns.pop();
                    }
                    found
                })
        },
        other => other.children().into_iter().any(|child| patterns_in_scope_at(context, child, target, patterns)),
    };
    if !found {
        patterns.truncate(start);
    }
    found
}
