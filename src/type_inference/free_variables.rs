use std::{collections::BTreeSet, rc::Rc};

use rustc_hash::FxHashSet;

use crate::{
    diagnostics::Location,
    iterator_extensions::mapvec,
    name_resolution::Origin,
    parser::{
        cst,
        ids::{ExprId, NameId, PathId, PatternId},
    },
    shared_arc::Shared,
    type_inference::{
        EnvironmentBindingSite, Locateable, TypeChecker,
        types::{PrimitiveType, Type, TypeVariableId},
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
        pending: &[PendingImplicit], site: Option<(TypeVariableId, EnvironmentBindingSite)>,
    ) {
        let mut context = self.lambda_free_vars(id, self_name);
        let moved = if is_move { BTreeSet::new() } else { self.owned_captures(id, &context.free_vars) };

        for implicit in pending {
            if context.exprs.contains(&implicit.source) {
                for name in &implicit.implicits_in_scope {
                    context.check_name(*name);
                }
            }
        }

        let env_type = self.environment_type(id, &context.free_vars, is_move, &moved);
        self.unify_environment(&env_type, expected_environment_type, id, site);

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

    /// What the given lambda captures so far, along with which of these it takes by value
    pub(super) fn closure_captures(&mut self, lambda: ExprId) -> (BTreeSet<NameId>, BTreeSet<NameId>) {
        let Some(closure) = self.pending_closure(lambda) else {
            let context = self.current_extended_context();
            let captures = context.get_closure_environment(lambda).cloned().unwrap_or_default();
            let by_value = captures.iter().filter(|name| context.captures_by_value(lambda, **name)).copied().collect();
            return (captures, by_value);
        };
        let (self_name, is_move) = (closure.self_name, closure.is_move);
        let captures = self.lambda_free_vars(lambda, self_name).free_vars;
        if is_move {
            return (captures.clone(), captures);
        }
        let owned = self.owned_captures(lambda, &captures);
        (captures, owned)
    }

    /// The captures a pending non-`move` lambda takes by value so far
    fn owned_captures(&self, lambda: ExprId, captures: &BTreeSet<NameId>) -> BTreeSet<NameId> {
        // A closure borrows its captures until the borrow checker decides otherwise
        let owned = self.pending_closure(lambda).and_then(|closure| closure.owned.as_deref());
        let mut owned = owned.cloned().unwrap_or_default();
        owned.extend(captures.iter().filter(|name| self.is_dictionary(**name)));
        owned
    }

    /// Decide that the given lambda takes these captures by value
    pub(super) fn decide_owned_captures(&mut self, lambda: ExprId, owned: BTreeSet<NameId>) {
        if let Some(closure) = self.pending_closure_mut(lambda) {
            closure.owned = Some(Rc::new(owned));
        }
    }

    /// Leave what the given lambda takes by value undecided again
    pub(super) fn forget_owned_captures(&mut self, lambda: ExprId) {
        if let Some(closure) = self.pending_closure_mut(lambda) {
            closure.owned = None;
        }
    }

    /// True if `typ` holds the environment of a closure which hasn't decided what it takes by value
    pub(super) fn holds_undecided_captures(&self, typ: &Type) -> bool {
        let undecided = |id: TypeVariableId| {
            let closure = self.item.pending_environments.get(&id).map(|index| &self.item.pending_closures[*index]);
            closure.is_some_and(|closure| closure.captures_undecided())
        };
        !self.item.pending_environments.is_empty()
            && typ.has_unbound_type_variables_besides(&self.bindings, &|id| !undecided(id))
    }

    /// True if `typ` holds the undecided environment of the given lambda
    pub(super) fn holds_closure(&self, typ: &Type, lambda: ExprId) -> bool {
        let Some(closure) = self.pending_closure(lambda) else { return false };
        let Some(environment) = closure.environment_var else { return false };
        typ.has_unbound_type_variables_besides(&self.bindings, &|id| id != environment)
    }

    /// True for a lambda which runs in place or reads its captures from an impl's data
    pub(super) fn never_owns_captures(&self, lambda: ExprId) -> bool {
        self.item.handle_lambdas.contains(&lambda) || self.is_loop_part(lambda) || self.is_impl_method(lambda)
    }

    /// True if `name` holds a `Copy` reference, which a closure copies in rather than borrows
    pub(super) fn is_copied_reference(&mut self, name: NameId) -> bool {
        let typ = self.name_types[&name].clone();
        typ.reference_element(&self.bindings).is_some()
            && !self.current_extended_context().is_mutable_name(name)
            && self.type_is_copy(&typ, name.locate(self))
    }

    /// True if `name` holds a dictionary, which a closure copies in rather than borrows
    pub(super) fn is_dictionary(&self, name: NameId) -> bool {
        let dictionary = self.name_types[&name].trait_application(&self.bindings, self.compiler).is_some();
        dictionary && !self.current_extended_context().is_mutable_name(name)
    }

    /// Whether each by-value capture of the lambda with this undecided environment is `Copy`
    pub(super) fn pending_closure_is_copy(&mut self, environment: &Type, location: &Location) -> Option<bool> {
        let closure = self.pending_closure_of(environment)?;
        let lambda = closure.lambda;
        // Not known to be until the borrow checker decides what it captures by value
        if closure.captures_undecided() || !self.item.copy_queries_in_progress.insert(lambda) {
            return Some(false);
        }
        let implicits =
            self.pending_closure(lambda).map_or_else(Vec::new, |closure| closure.implicits_in_scope.clone());
        let (_, by_value) = self.closure_captures(lambda);
        let copy = self.with_implicits_in_scope(implicits, |this| {
            by_value.iter().all(|name| {
                let typ = this.name_types[name].clone();
                this.type_is_copy(&typ, location.clone())
            })
        });
        self.item.copy_queries_in_progress.remove(&lambda);
        Some(copy)
    }

    /// True if `id` is the condition or body of a desugared loop
    pub(super) fn is_loop_part(&self, id: ExprId) -> bool {
        matches!(self.resolved_expr(id).as_ref(), cst::Expr::Lambda(lambda) if lambda.is_loop_part())
    }

    /// Returns the environment type of the lambda `id` capturing `free_vars`. A `move` closure
    /// captures everything by value. Other closures capture what their body may move and each
    /// reference it uses by value, a var by mutable reference, and everything else by read-only
    /// reference.
    fn environment_type(
        &mut self, id: ExprId, free_vars: &BTreeSet<NameId>, is_move: bool, moved: &BTreeSet<NameId>,
    ) -> Type {
        let captures = mapvec(free_vars, |name| {
            let typ = self.name_types[name].clone();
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
        if self.item.handle_lambdas.contains(&id) {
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

    /// How the given branch of a handle expression uses its resume variable, along with
    /// each expression using it as a value
    pub(super) fn handler_branch_resume_use(&self, resume_name: NameId, branch: ExprId) -> (BranchResume, Vec<ExprId>) {
        let cst::Expr::Lambda(lambda) = &self.current_extended_context()[branch] else { unreachable!() };
        let mut context = FreeVars { resume: Some(resume_name), ..FreeVars::default() };
        context.find_free_variables(lambda.body, self);
        let resume_use = if !context.resume_values.is_empty() || context.resume_called_in_handle {
            BranchResume::Value
        } else if context.resume_is_called {
            BranchResume::Called
        } else {
            BranchResume::Unused
        };
        (resume_use, context.resume_values)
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
    /// True if resume is called inside the body or a branch of a nested handle. These are
    /// closures we call in place, so this is allowed wherever calling resume directly is, but
    /// resume is still captured.
    resume_called_in_handle: bool,
    /// Each use of resume other than calling it directly in its branch or a nested handle
    resume_values: Vec<ExprId>,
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
                    self.resume_called_in_handle |= self.lambda_depth != 0;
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
                // A flag its drops declare is a local of the lambda wherever it is used
                for drop in checker.item.lambda_drops.get(&expr).into_iter().flatten() {
                    if let cst::Expr::Definition(definition) = &checker.current_extended_context()[*drop] {
                        self.declare_pattern(definition.pattern, checker);
                    }
                }
                let closure = usize::from(lambda.kind != cst::LambdaKind::Handle);
                self.lambda_depth += 1;
                self.closure_depth += closure;
                self.find_free_variables(lambda.body, checker);
                self.lambda_depth -= 1;
                self.closure_depth -= closure;
                // A lambda also captures what its drops refer to
                if let Some(drops) = checker.item.lambda_drops.get(&expr) {
                    let resume = self.resume.take();
                    for drop in drops {
                        self.find_free_variables(*drop, checker);
                    }
                    self.resume = resume;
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
                // Each alt binds the same names, but has wildcards of its own
                for alt in alts {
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
            self.resume_values.push(expr);
        }
        // A temporary a drop reads is bound where the drop runs
        if let Some(Origin::Local(name)) = checker.path_origin(path)
            && !checker.current_extended_context().drops().names_temporary(name)
        {
            self.check_name(name);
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
