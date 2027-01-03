//! This module contains the borrow-checking pass which occurs after type checking (but before
//! definitions are generalized). The purpose of this pass is to:
//! - Issue an error when a reference escapes the scope in which it is valid
//! - Issue an error when a non-`Copy` value is referenced after it has already been moved
//! - Issue an error when a reference is used after a place it may refer to has been moved
//!
//! Each reference in Ante has a 'place' which is analogous to a lifetime in Rust. Each place
//! is a set of places a lifetime may refer to. The result of `if rand () then ref foo else ref bar`
//! for example may refer to either `foo` or `bar` so its place is `'(foo, bar)`.
//!
//! Anonymous places are tagged with the stack depth in which they're valid for.
//!
//! This module walks the CST in [BorrowChecker::walk_expr], keeping track of the current scope nesting.
//! - The result type of each block is checked to ensure it contains no places that refer to names
//! declared within the block.
//! - Each move of a variable is recorded in the current block. We merge these moves when branches
//! are merged and check at the end of each loop to ensure each variable moved was declared within
//! the loop body.
//! - On each scope exit, we check each variable only mentions places from that scope or prior.
//! - Each mutation is recorded like a move. Using a value with an unstable reference like
//! `elem: ref 'v! t` is an error if `v` was mutated since the value's holder was assigned.
//! - We drop each value that is still owned when it goes out of scope, see [super::drops].

use super::free_variables::BranchResume;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    diagnostics::{CaptureExit, Diagnostic, Location, RepeatedContext, UnownedHolder},
    incremental::{GetItem, GetType},
    iterator_extensions::mapvec,
    name_resolution::{Origin, TraitMember},
    parser::{
        cst::{self, Expr, KindAnnotation, Pattern, PlaceSegment},
        get_item::TraitDefinition,
        ids::{ExprId, NameId, NameStore, PathId, PatternId, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        Locateable, TypeChecker,
        affine::{MoveScope, MoveTracker, PlaceExprRoot},
        drops::{
            ChainState, ClosureState, DropScope, DropScopeKind, InPlaceLambda, InPlaceState, LambdaMove, LambdaMoves,
        },
        fresh_expr::DropSlot,
        implicits::ScopeId,
        ownership::{Cond, Decisions},
    },
};

use super::{
    generics::Generic,
    places::{EntryRoot, Place, PlaceEntry, PlaceRoot, ScopeDepth},
    types::{ForallGenerics, FunctionType, GenericSubstitutions, PrimitiveType, Type, TypeBindings, TypeVariableId},
};

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    /// Walk the current item for moves and drops, leaving what it finds to be settled
    pub(super) fn check_ownership(&mut self, depth: ScopeDepth) {
        self.walk_item(depth, Phase::Ownership);
    }

    /// Add a `Copy` parameter for each move the current item can't make. True if any were added.
    pub(super) fn assume_copies(&mut self) -> bool {
        self.settling_ownership(|checker| checker.assume_copies()).unwrap_or(false)
    }

    /// Report each use of a moved value in the current item and build the drops it needs
    pub(super) fn settle_ownership(&mut self) {
        self.settling_ownership(|checker| checker.settle());
    }

    /// Run `f` on what the ownership walk left for the current item, if it was walked
    fn settling_ownership<T>(&mut self, f: impl FnOnce(&mut BorrowChecker) -> T) -> Option<T> {
        let decisions = self.item.decisions.take()?;
        let mut checker = BorrowChecker::new(self, Phase::Ownership);
        checker.decisions = decisions;
        checker.settling = true;
        let result = f(&mut checker);
        let decisions = std::mem::take(&mut checker.decisions);
        self.item.decisions = Some(decisions);
        Some(result)
    }

    /// Check that each reference in the current item is valid wherever it is used
    pub(super) fn check_references(&mut self, depth: ScopeDepth) {
        self.walk_item(depth, Phase::References);
    }

    fn walk_item(&mut self, depth: ScopeDepth, phase: Phase) {
        let Some(definition) = self.current_definition() else { return };

        let mut checker = BorrowChecker::new(self, phase);
        // Top-level definitions are never dropped so we bind their names before entering any drop scope
        checker.index_parents(definition.rhs);
        checker.record_name_depths_in_pattern(definition.pattern, depth, Cond::TRUE);
        checker.bind_resume_captures();
        checker.enter_drop_scope(DropScopeKind::Block);
        checker.walk_expr(definition.rhs, depth, Use::MOVE);
        checker.exit_drop_scope(definition.rhs);
        if phase == Phase::Ownership {
            let decisions = std::mem::take(&mut checker.decisions);
            self.item.decisions = Some(decisions);
        }
    }
}

/// Which half of the borrow check a walk performs. Both track moves the same way.
#[derive(Copy, Clone, PartialEq, Eq)]
pub(super) enum Phase {
    /// Reports uses of moved values and inserts drops
    Ownership,
    /// Checks that each reference is valid where it is used and where it escapes to
    References,
}

/// How the value of a place expression is used
#[derive(Copy, Clone, PartialEq, Eq)]
enum Use {
    /// The value is moved out of the place if the condition holds, unless its type is `Copy`
    Move(Cond),
    /// The value is read in place, so it must not have been moved
    Borrow,
    /// A reference to the place is made, so it must not have been moved
    Refer,
    /// Only part of the value is used, or it is written to. We check whether that part was
    /// moved where the part itself is used instead.
    Inspect,
}

impl Use {
    /// True if using a place that was moved out of is an error
    fn checks_moves(self) -> bool {
        self != Use::Inspect
    }

    /// A use which moves the value out of its place
    const MOVE: Use = Use::Move(Cond::TRUE);

    /// Returns this use but without moving the value out of its place
    fn without_move(self) -> Use {
        if matches!(self, Use::Move(_)) { Use::Borrow } else { self }
    }

    /// Returns this use but only moving the value out of its place if `cond` holds as well
    fn moving_if(self, cond: Cond, decisions: &mut Decisions) -> Use {
        match self {
            Use::Move(_) if cond.is_false() => Use::Borrow,
            Use::Move(moves) => Use::Move(decisions.and(moves, cond)),
            other => other,
        }
    }

    /// Returns the use of a place this use makes a reference to
    fn referring(self) -> Use {
        if self == Use::Inspect { Use::Inspect } else { Use::Refer }
    }
}

/// Which alternative of an or-pattern a pattern is within, if any
#[derive(Copy, Clone, PartialEq, Eq)]
enum OrAlternative {
    None,
    First,
    Other,
}

/// The kind of lambda being walked
#[derive(Copy, Clone, PartialEq, Eq)]
enum LambdaKind {
    /// A closure. Its body runs when it is called rather than where it is written.
    Closure,
    /// The body of a `handle`. This runs in place.
    HandleBody,
    /// A branch of a `handle`. This may run multiple times if it uses `resume`.
    HandlerBranch { resume: NameId, uses_resume: bool },
}

pub(super) struct BorrowChecker<'a, 'local, 'inner> {
    pub(super) tc: &'a mut TypeChecker<'local, 'inner>,

    pub(super) phase: Phase,

    /// The scope being walked, whose implicits copy what is created in it
    pub(super) scope: ScopeId,

    /// True if the function being walked gains a `Copy` parameter for a move it can't make
    pub(super) assumes: bool,

    /// What the ownership walk leaves to be settled once the item is walked
    pub(super) decisions: Decisions,

    /// True once the item is walked and its decisions are being settled
    pub(super) settling: bool,

    /// Each binding which owns its value only if the condition holds
    pub(super) binding_guards: FxHashMap<NameId, Cond>,

    /// Whether each closure with this `once` variable is a `once fn`, where not yet known
    pub(super) pending_once: FxHashMap<TypeVariableId, Cond>,

    /// Each capture the closures walked so far may take by value, and whether they do
    pub(super) owned_captures: FxHashMap<ExprId, Vec<(NameId, Cond)>>,

    /// Stack of each lambda being walked. Innermost lambda is last.
    pub(super) lambdas: Vec<ExprId>,

    /// The scope depth each local name was bound at
    name_depths: FxHashMap<NameId, ScopeDepth>,

    /// The scope depth of the current function's body, used to check `return` statements
    pub(super) function_depth: Option<ScopeDepth>,

    /// The scope depth of the body of the innermost lambda being walked other than a loop
    /// condition or body. Unlike function_depth, this includes the body or a branch of a handle.
    pub(super) frame_depth: Option<ScopeDepth>,

    /// Used so we only issue an error for each [Place] once
    reported_escapes: FxHashSet<Place>,

    /// Each handle whose resume was reported to escape, so that there is one error for each
    reported_resumes: FxHashSet<ExprId>,

    /// The first use of each holder of unstable references within each enclosing loop or lambda body
    uses: Vec<Uses>,

    /// Each binding in scope whose type mentions any places. What those are bound to may change
    /// as the item is walked, so they are read from its type when needed.
    pub(super) place_bindings: FxHashSet<NameId>,

    /// Every expression whose type mentions a place, in walk order. Used to work out the location
    /// of an escaping place after the fact.
    borrow_sites: Vec<ExprId>,

    /// Maps each expression of the item to the one it is nested within
    pub(super) parents: FxHashMap<ExprId, ExprId>,

    /// Maps each expression of the item to the innermost lambda it is within
    pub(super) enclosing_lambda: FxHashMap<ExprId, ExprId>,

    /// The places each closure walked so far mutates when called
    lambda_mutations: FxHashMap<ExprId, Vec<PlaceEntry>>,

    pub(super) moves: MoveTracker,

    /// Stack of the bindings owned by each enclosing scope. Innermost scope is last.
    pub(super) drop_scopes: Vec<DropScope>,

    /// Bindings whose fields are dropped in place of the binding itself
    pub(super) taken_apart: FxHashSet<NameId>,

    /// Bindings which own nothing whatever their type. These are the resume of each handle which
    /// does not run its body in a coroutine.
    pub(super) never_dropped: FxHashSet<NameId>,

    /// Whether the drop being built runs when a call or handle unwinds
    pub(super) on_abort: bool,

    /// Each expression of the function being walked whose value is evaluated but not yet used, such
    /// as an argument of a call whose later arguments are still being evaluated or a field of a
    /// constructor. Nothing owns these, so they are dropped if the function unwinds meanwhile.
    pub(super) in_flight: Vec<ExprId>,

    /// The expression dropping each whole place when the lambda being walked unwinds
    pub(super) abort_drops: FxHashMap<Place, ExprId>,

    /// Each variant field being dropped part by part, with the variable referring to it
    pub(super) variant_fields: Vec<(Place, NameId)>,

    /// Names defined by the item being checked. These outlive everything within the item.
    pub(super) item_names: FxHashSet<NameId>,

    /// Stack of each [cst::Chain] whose body is being walked. Innermost chain is last.
    pub(super) chains: Vec<ChainState>,

    /// Each call to `resume` in tail position of its handler branch.
    /// See [Self::drop_before_tail_resume].
    tail_resumes: FxHashSet<ExprId>,

    /// Stack of each loop condition or body being walked. Innermost is last.
    /// Closures written within a loop push `None` here since they may be called from anywhere. So a
    /// `break` or `continue` in one is treated like any other effect rather than a jump out of the
    /// surrounding code.
    pub(super) loop_parts: Vec<Option<LoopState>>,

    /// The stack of lambdas being walked, innermost last. An entry is Some for a lambda which runs
    /// in place, meaning a loop condition or body or the body or a branch of a handle, and None for
    /// any other closure.
    pub(super) in_place: Vec<Option<InPlaceState>>,

    /// Each in-place lambda walked whose call or handle is still being walked
    pub(super) finished_in_place: Vec<InPlaceLambda>,

    /// The move scope the unwind sites of the next in-place lambda walked are relative to, if not
    /// the one its body starts in
    in_place_base: Option<usize>,

    /// Each move or assignment made so far which a lambda being walked may make while running in place
    pub(super) lambda_moves: Vec<LambdaMove>,

    /// The flag of each place whose declaring call or handle hasn't been reached yet
    pub(super) move_flags: FxHashMap<Place, NameId>,

    /// Each flag a drop which was built reads
    pub(super) read_flags: FxHashSet<NameId>,

    /// Each flag the function owning its place declares
    pub(super) declared_flags: FxHashSet<NameId>,

    /// Stack of each lambda whose body is being walked. Innermost lambda is last.
    /// Each entry is `None` unless it is a closure which is called rather than run in place.
    pub(super) closures: Vec<Option<ClosureState>>,

    /// True if control never reaches the point being walked. This happens when an earlier
    /// expression in the same branch jumped away or never returns. We don't drop anything here
    /// since the Mir builder will have already ended the block. Each branch and body restores
    /// this flag when it ends since control may arrive there from elsewhere.
    pub(super) diverged: bool,
}

/// A loop condition or body being walked
pub(super) struct LoopState {
    /// The number of move scopes enclosing it
    move_scopes: usize,

    /// What was moved and mutated within it before each `break` or `continue`
    jumps: Vec<MoveScope>,
}

impl<'a, 'local, 'inner> BorrowChecker<'a, 'local, 'inner> {
    fn new(tc: &'a mut TypeChecker<'local, 'inner>, phase: Phase) -> Self {
        let assumes = tc.inferred_function().is_some();
        BorrowChecker {
            tc,
            phase,
            scope: ScopeId::ROOT,
            assumes,
            decisions: Decisions::default(),
            settling: false,
            binding_guards: FxHashMap::default(),
            pending_once: FxHashMap::default(),
            owned_captures: FxHashMap::default(),
            lambdas: Vec::new(),
            name_depths: FxHashMap::default(),
            function_depth: None,
            frame_depth: None,
            reported_escapes: FxHashSet::default(),
            reported_resumes: FxHashSet::default(),
            uses: Vec::new(),
            place_bindings: FxHashSet::default(),
            borrow_sites: Vec::new(),
            parents: FxHashMap::default(),
            enclosing_lambda: FxHashMap::default(),
            lambda_mutations: FxHashMap::default(),
            moves: MoveTracker::default(),
            drop_scopes: Vec::new(),
            taken_apart: FxHashSet::default(),
            on_abort: false,
            in_flight: Vec::new(),
            abort_drops: FxHashMap::default(),
            variant_fields: Vec::new(),
            chains: Vec::new(),
            item_names: FxHashSet::default(),
            tail_resumes: FxHashSet::default(),
            loop_parts: Vec::new(),
            in_place: Vec::new(),
            finished_in_place: Vec::new(),
            in_place_base: None,
            lambda_moves: Vec::new(),
            move_flags: FxHashMap::default(),
            read_flags: FxHashSet::default(),
            declared_flags: FxHashSet::default(),
            closures: Vec::new(),
            diverged: false,
            never_dropped: FxHashSet::default(),
        }
    }

    /// True while moves are checked and drops inserted
    pub(super) fn owns(&self) -> bool {
        self.phase == Phase::Ownership
    }

    /// True while references are checked
    pub(super) fn checks_references(&self) -> bool {
        self.phase == Phase::References
    }

    /// Enter the scope pushed for `expr`, if any, returning the scope to restore afterward
    fn enter_scope_of(&mut self, expr: ExprId) -> ScopeId {
        let outer = self.scope;
        self.scope = self.tc.item.expr_scopes.get(&expr).copied().unwrap_or(outer);
        outer
    }

    /// True if `typ` is `Copy` given the local implicits of `scope`
    pub(super) fn is_copy(&mut self, typ: &Type, scope: ScopeId, locator: impl Locateable) -> bool {
        if self.tc.is_trivially_copy(typ) {
            return true;
        }
        // Types that failed to check have already reported an error
        if typ.contains_error(&self.tc.bindings) {
            return false;
        }
        let in_scope = self.tc.scope_implicits(scope);
        let location = locator.locate(self.tc);
        self.tc.type_is_copy_in(typ, location, &in_scope)
    }

    /// The scope whose implicits copy the value of the given local
    pub(super) fn name_scope(&self, name: NameId) -> ScopeId {
        self.decisions.name_scopes.get(&name).copied().unwrap_or(self.scope)
    }

    /// The scope whose implicits copy the value held at `place`
    pub(super) fn place_scope(&self, place: &Place) -> ScopeId {
        match place.root {
            PlaceRoot::Variable(name) => self.name_scope(name),
            PlaceRoot::Anonymous(..) => self.scope,
        }
    }

    /// Whether evaluating `expr` of type `typ` moves its value rather than copying it
    fn expr_not_copy(&mut self, expr: ExprId, typ: &Type) -> Cond {
        let scope = self.tc.try_build_move_path(expr).map_or(self.scope, |place| self.place_scope(&place));
        self.not_copy(typ, scope, expr)
    }

    /// Walk `expr` at `depth`, checking that each reference is still valid when used and each
    /// variable is not moved more than once.
    ///
    /// `usage` is how the value of `expr` is used if it is a place such as `x.a.b`.
    /// Arguments and fields are always moved.
    fn walk_expr(&mut self, expr: ExprId, depth: ScopeDepth, usage: Use) {
        let outer_scope = self.enter_scope_of(expr);

        match self.tc.resolved_expr(expr).into_owned() {
            Expr::Sequence(items) => {
                let new_depth = depth.deeper();
                self.enter_drop_scope(DropScopeKind::Block);
                for (index, item) in items.iter().enumerate() {
                    self.enter_drop_scope(DropScopeKind::Statement);
                    let last = index + 1 == items.len();
                    self.walk_expr(item.expr, new_depth, usage);
                    // Only the last statement's value is used
                    if !last {
                        self.warn_if_result_unused(item.expr);
                        self.own_temporary(item.expr);
                    }
                    self.exit_drop_scope(item.expr);
                }
                if let Some(tail) = items.last() {
                    self.check_escapes(tail.expr, new_depth);
                }
                self.check_outer_bindings(new_depth);
                self.exit_drop_scope(expr);
            },
            Expr::Definition(definition) => {
                self.walk_expr(definition.rhs, depth, usage);
                // A temporary the definition borrows lives as long as its bindings
                if let Some(borrowed) = self.reference_operand(definition.rhs) {
                    self.extend_temporary(borrowed);
                }
                self.record_name_depths_in_pattern(definition.pattern, depth, Cond::TRUE);
            },
            Expr::If(if_) => self.walk_if(&if_, expr, depth, usage),
            Expr::Match(match_) => self.walk_match(&match_, depth, usage),
            Expr::Lambda(lambda) => {
                self.borrow_sites.push(expr);
                // A closure's body runs when it is called rather than where it is written
                let mutations = self.moves.mutation_count();
                let (body, _) = self.walk_lambda(expr, depth, LambdaKind::Closure);
                self.lambda_mutations.insert(expr, self.moves.mutations_since(mutations));
                // Loop conditions and bodies are only ever called by the loop they are written in
                if lambda.is_loop_part() {
                    self.moves.absorb_mutations(body);
                }
            },
            Expr::Return(ret) => {
                self.walk_expr(ret.expression, depth, usage);

                if let Some(boundary) = self.function_depth {
                    self.check_escapes(ret.expression, boundary);
                } else {
                    // return outside of a function, name resolution should already error here
                }
                if !self.diverged {
                    self.drop_before_return(expr);
                    if ret.non_local {
                        // This unwinds to the return point through the in-place lambdas it is in
                        self.record_unwind_site(DropSlot::BeforeJump(expr), LambdaMoves::default(), None, false);
                    } else {
                        self.leave_closure(DropSlot::BeforeJump(expr));
                    }
                }
            },
            Expr::ReturnPoint(point) => self.walk_expr(point.body, depth, usage),
            Expr::Assignment(assignment) => self.walk_assignment(&assignment, expr, depth, usage),
            Expr::Reference(reference) => {
                self.borrow_sites.push(expr);
                if self.walk_operand(reference.rhs, depth, usage.referring()) {
                    self.own_temporary(reference.rhs);
                }
            },
            Expr::MemberAccess(access) => {
                // A field of a temporary is read in place, as one of a variable is
                if self.accesses_member(access.object) {
                    self.walk_expr(access.object, depth, Use::Inspect);
                } else if self.walk_operand(access.object, depth, Use::Inspect) {
                    self.own_temporary(access.object);
                }
                self.check_member_access_move(&access, expr, usage);
                self.check_method_instantiation(expr);
            },
            Expr::Call(call) => {
                // We have to walk a callee that isn't a place first since if it is a lambda,
                // walking its body is what decides whether it is a `once fn`
                let in_place = self.reads_in_place(call.function);
                if !in_place {
                    self.walk_expr(call.function, depth, usage);
                }
                // Calling a `once fn` moves it. Calling any other function borrows it.
                let once = self.decide_callee_once(call.function);
                if in_place {
                    self.check_once_callee_is_owned(call.function, once);
                    let callee_use = usage.moving_if(once, &mut self.decisions);
                    self.walk_expr(call.function, depth, callee_use);
                } else if !self.tc.is_deref_call(call.function) {
                    // Functions called through a reference are still owned by whatever holds them
                    let called_in_place = self.decisions.not(once);
                    self.own_temporary_if(call.function, called_in_place);
                }
                let (in_place_count, first_move) = (self.finished_in_place.len(), self.lambda_moves.len());
                self.walk_in_flight(call.arguments.iter().map(|argument| argument.expr), depth);
                let in_place = self.take_in_place(in_place_count);
                let moved = self.flag_lambda_moves(in_place, first_move, expr, None);
                if let Some((path, name)) = self.instantiated_callee(call.function) {
                    self.check_mutations_spare_type_arguments(path, name, &call);
                }
                let mutated = self.call_mutated_places(call.function);
                self.record_mutation(mutated, expr);
                if self.tail_resumes.contains(&expr) && !self.diverged {
                    self.drop_before_tail_resume(expr, &call);
                }
                if !self.diverged {
                    self.leave_loop(&call, expr);
                    if self.call_may_unwind(call.function) {
                        self.await_unwinding(call.function, expr);
                        let effects = self.callee_effects(call.function);
                        let loop_jump = self.tc.is_loop_jump(call.function);
                        self.drop_on_abort_excluding(expr, moved, effects, loop_jump);
                    }
                }
            },
            Expr::TypeAnnotation(annotation) => self.walk_expr(annotation.lhs, depth, usage),
            Expr::Constructor(constructor) => {
                self.walk_in_flight(constructor.fields.iter().map(|(_, field)| *field), depth);
            },
            Expr::Handle(handle) => self.walk_handle(&handle, expr, depth),
            Expr::ArrayLiteral(elements) => self.walk_in_flight(elements.iter().copied(), depth),
            Expr::Variable(path) => self.walk_variable(path, expr, usage),
            Expr::Chain(chain) => self.walk_chain(&chain, depth, usage),
            Expr::Fallthrough if !self.diverged => self.fall_through(expr),
            Expr::Fallthrough => {},
            Expr::Literal(_) | Expr::Error | Expr::Extern(_) | Expr::Quoted(_) => {},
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

        self.scope = outer_scope;
        if self.never_returns(expr) {
            self.diverged = true;
        }
    }

    /// Warn if the unused value of `expr` is anything but Unit
    fn warn_if_result_unused(&mut self, expr: ExprId) {
        if !self.owns() {
            return;
        }
        let Some(typ) = self.tc.expr_types.get(&expr) else { return };
        let typ = typ.follow(&self.tc.bindings);
        if matches!(typ, &Type::UNIT | &Type::NEVER | &Type::ERROR) {
            return;
        }
        let typ = self.tc.type_to_string(typ);
        let location = self.narrow_value_expr(expr).locate(self.tc);
        self.tc.compiler.accumulate(Diagnostic::UnusedResult { typ, location });
    }

    /// Walks expressions which are evaluated in order and only used once the last one is. Each is
    /// in flight while those after it are evaluated.
    fn walk_in_flight(&mut self, exprs: impl IntoIterator<Item = ExprId>, depth: ScopeDepth) {
        let start = self.in_flight.len();
        for expr in exprs {
            self.walk_expr(expr, depth, Use::MOVE);
            // A literal owns nothing, and the name of an intrinsic is not a value at all
            if !matches!(self.tc.resolved_expr(expr).as_ref(), Expr::Literal(_)) {
                self.in_flight.push(expr);
            }
        }
        self.in_flight.truncate(start);
    }

    /// True if control never continues after evaluating `expr`. This should match each case
    /// where the Mir builder ends the block after `expr`, which are jumps and calls to functions
    /// returning `Never`.
    fn never_returns(&self, expr: ExprId) -> bool {
        let diverges = |typ: Option<&Type>| typ.is_some_and(|typ| self.tc.diverges(typ));
        if diverges(self.tc.expr_types.get(&expr)) {
            return true;
        }
        let callee = match self.tc.resolved_expr(expr).as_ref() {
            Expr::Call(call) => call.function,
            _ => return false,
        };
        self.tc.expr_function_type(callee).is_some_and(|function| diverges(Some(&function.return_type)))
    }

    /// Record what the innermost loop part moved and mutated before reaching a `break` or
    /// `continue`. We need to do this here since the branch being jumped out of never reaches
    /// its end, so its state wouldn't otherwise make it to the end of the loop part.
    pub(super) fn jump_to_loop(&mut self, jump: ExprId) {
        let Some(Some(state)) = self.loop_parts.last() else { return };
        self.drop_reassigned_since(state.move_scopes, DropSlot::Before(jump));
        let Some(Some(state)) = self.loop_parts.last_mut() else { return };
        // The loop part's own scope reaches its end either way, unless it reassigns what it moved
        if self.moves.scope_count() > state.move_scopes + 1 {
            state.jumps.push(self.moves.jump_state(state.move_scopes));
        }
    }

    /// Record the scope depth name was bound at, and whether its type may refer to any places.
    /// owns is false if name is bound by a pattern that borrows what it matches.
    fn bind_name(&mut self, name: NameId, depth: ScopeDepth, owns: Cond) {
        self.name_depths.insert(name, depth);
        self.decisions.name_scopes.insert(name, self.scope);
        if self.drop_scopes.is_empty() {
            self.item_names.insert(name);
        } else {
            self.own_binding(name, owns);
        }

        let Some(typ) = self.tc.name_types.get(&name) else { return };
        let mut entries = Vec::new();
        self.tc.collect_place_entries(typ, &mut entries);

        // Mutations before now can't invalidate this binding's references
        if !entries.is_empty() {
            self.moves.clear_moves(&self.tc.binding_place(name));
            self.place_bindings.insert(name);
        }
    }

    /// Every concrete place reachable from the type of name
    pub(super) fn places_of_binding(&self, name: NameId) -> Vec<Place> {
        let Some(typ) = self.tc.name_types.get(&name) else { return Vec::new() };
        let mut places = Vec::new();
        self.collect_place_atoms(typ, &mut places);
        places
    }

    /// Record the scope depth of every name a pattern binds.
    fn record_name_depths_in_pattern(&mut self, pattern: PatternId, depth: ScopeDepth, owns: Cond) {
        let mut wildcards = Vec::new();
        self.record_names_in_pattern(pattern, depth, owns, OrAlternative::None, &mut wildcards);
        self.drop_where_bound(wildcards);
    }

    /// Records each name in a pattern, collecting each wildcard only one alternative of an or-pattern binds
    fn record_names_in_pattern(
        &mut self, pattern: PatternId, depth: ScopeDepth, owns: Cond, within: OrAlternative,
        wildcards: &mut Vec<(NameId, Cond)>,
    ) {
        // Name resolution links the names in each other alternative to those in the first
        let shared = within != OrAlternative::Other;
        let mut record_name = |this: &mut Self, name: NameId| {
            // A wildcard is only bound by its own alternative, which drops it
            let unshared = within != OrAlternative::None && this.tc.is_wildcard(name);
            if unshared {
                this.bind_name(name, depth, Cond::FALSE);
                // A wildcard within an alias is dropped as part of it
                if this.tc.binding_place(name) == Place::variable(name) {
                    wildcards.push((name, owns));
                }
            } else if shared {
                this.bind_name(name, depth, owns);
            }
        };
        match self.tc.pattern_of(pattern).as_ref() {
            Pattern::Variable(name) => record_name(self, *name),
            Pattern::Alias(name, inner) => {
                record_name(self, *name);
                self.record_names_in_pattern(*inner, depth, owns, within, wildcards);
            },
            Pattern::Constructor(_, args) => {
                let owns = self.pattern_moves_parts(pattern, owns);
                for arg in args {
                    self.record_names_in_pattern(*arg, depth, owns, within, wildcards);
                }
            },
            Pattern::ConstructorRest(_, args, name) => {
                let owns = self.pattern_moves_parts(pattern, owns);
                for arg in args {
                    self.record_names_in_pattern(*arg, depth, owns, within, wildcards);
                }
                if let Some(name) = name.filter(|_| shared) {
                    self.bind_name(name, depth, owns);
                }
            },
            Pattern::TypeAnnotation(inner, _) => self.record_names_in_pattern(*inner, depth, owns, within, wildcards),
            Pattern::Or(alts) => {
                for (index, alt) in alts.iter().enumerate() {
                    let first = index == 0 && shared;
                    let within = if first { OrAlternative::First } else { OrAlternative::Other };
                    self.record_names_in_pattern(*alt, depth, owns, within, wildcards);
                }
            },
            Pattern::Error | Pattern::Literal(_) => {},
        }
    }

    /// Whether `pattern` owns what it binds given that it owns what it matches if `owns` holds
    fn pattern_moves_parts(&mut self, pattern: PatternId, owns: Cond) -> Cond {
        let Some(typ) = self.tc.pattern_types.get(&pattern).cloned() else { return owns };
        if owns.is_false() {
            return owns;
        }
        let moved = self.not_copy(&typ, self.scope, pattern);
        self.decisions.and(owns, moved)
    }

    /// Calling a `once fn` moves it, so unless it is `Copy` we need to be able to move it out
    /// of whatever holds it. This means it can't be a global or reached through a reference or
    /// pointer.
    fn check_once_callee_is_owned(&mut self, callee: ExprId, once: Cond) {
        if !self.owns() || once.is_false() {
            return;
        }
        let Some(holder) = self.unowned_holder(callee) else { return };
        let typ = self.tc.expr_types[&callee].clone();
        let moved = self.expr_not_copy(callee, &typ);
        let moved = self.decisions.and(once, moved);
        if !moved.is_false() {
            let error = Diagnostic::CallOfUnownedOnceFn { holder, location: callee.locate(self.tc) };
            self.conflict(moved, error);
        }
    }

    /// Returns what holds the place `expr` reads if `expr` cannot be moved out of it
    fn unowned_holder(&self, expr: ExprId) -> Option<UnownedHolder> {
        let place = self.tc.classify_place(expr)?;
        if self.tc.place_is_indirect(expr) {
            Some(UnownedHolder::Reference)
        } else {
            (place.root == PlaceExprRoot::Global).then_some(UnownedHolder::Global)
        }
    }

    /// If `rhs`, the value of a definition, is a reference expression, return what it borrows
    fn reference_operand(&self, rhs: ExprId) -> Option<ExprId> {
        match self.tc.resolved_expr(rhs).as_ref() {
            Expr::Reference(reference) => Some(reference.rhs),
            Expr::TypeAnnotation(annotation) => self.reference_operand(annotation.lhs),
            _ => None,
        }
    }

    /// True if `expr` reads a value held elsewhere rather than producing a new value that
    /// something then needs to own. This is the case for local places and globals, the latter
    /// of which are never moved or dropped.
    fn reads_in_place(&self, expr: ExprId) -> bool {
        self.tc.classify_place(expr).is_some_and(|place| place.is_named())
    }

    /// True if `expr` reads a field of some value
    fn accesses_member(&self, expr: ExprId) -> bool {
        match self.tc.resolved_expr(expr).as_ref() {
            Expr::TypeAnnotation(annotation) => self.accesses_member(annotation.lhs),
            Expr::MemberAccess(_) => true,
            _ => false,
        }
    }

    fn walk_and_check_escapes(&mut self, expr: ExprId, depth: ScopeDepth, usage: Use) {
        self.walk_expr(expr, depth, usage);
        self.check_escapes(expr, depth);
        self.check_outer_bindings(depth);
    }

    /// The scope depth `e` in `x := e` must be valid for
    fn assignment_target_depth(&self, lhs: ExprId) -> Option<ScopeDepth> {
        if let Some(depth) = self.reference_target_depth(lhs) {
            return Some(depth);
        }
        if let Expr::Call(call) = self.tc.resolved_expr(lhs).as_ref() {
            if let Some(arg) = call.arguments.first() {
                return self.assignment_target_depth(arg.expr);
            }
        }
        None
    }

    /// If `lhs`'s type is a reference, return the shallowest depth among the places it may reference
    fn reference_target_depth(&self, lhs: ExprId) -> Option<ScopeDepth> {
        let typ = self.tc.expr_types.get(&lhs)?;
        let places = typ.reference_places(&self.tc.bindings)?;
        let mut atoms = Vec::new();
        self.collect_place_atoms(&places, &mut atoms);
        atoms.iter().filter_map(|atom| self.atom_depth(atom)).min()
    }

    /// The scope depth `atom` is valid for, if known.
    pub(super) fn atom_depth(&self, atom: &Place) -> Option<ScopeDepth> {
        match atom.root {
            PlaceRoot::Variable(name) => self.name_depths.get(&name).copied(),
            PlaceRoot::Anonymous(_, depth) => Some(depth),
        }
    }

    /// Check that `value`'s type carries only places that outlive `boundary`.
    pub(super) fn check_escapes(&mut self, value: ExprId, boundary: ScopeDepth) {
        if !self.checks_references() {
            return;
        }
        let Some(typ) = self.tc.expr_types.get(&value).cloned() else { return };
        let mut atoms = Vec::new();
        self.collect_place_atoms(&typ, &mut atoms);
        atoms.retain(|atom| self.atom_depth(atom).is_some_and(|depth| depth >= boundary));
        self.sort_by_strictness(&mut atoms, |atom| atom);

        let location = self.narrow_value_expr(value);
        for atom in atoms {
            self.report_escape(atom, location, Some(&typ));
        }
    }

    /// A binding declared outside the scope being left may have been widened, by a store through a
    /// `mut` reference or an assignment, to refer to a place declared inside it. The block tail and
    /// branch checks only look at one value's type, so nothing else catches this.
    fn check_outer_bindings(&mut self, boundary: ScopeDepth) {
        if !self.checks_references() {
            return;
        }
        let mut escapes = Vec::new();
        for name in &self.place_bindings {
            if self.name_depths.get(name).is_none_or(|depth| *depth >= boundary) {
                continue;
            }
            let inner = |atom: &Place| self.atom_depth(atom).is_some_and(|depth| depth >= boundary);
            escapes.extend(self.unreported_places(*name, inner));
        }

        self.report_binding_escapes(escapes);

        // Drop the bindings this scope owned so they aren't rechecked later
        let Self { place_bindings, name_depths, .. } = self;
        place_bindings.retain(|name| name_depths.get(name).is_some_and(|depth| *depth < boundary));
    }

    /// Each place of name which escapes and has no error yet, paired with name. A place with an
    /// error is skipped here so that no location is searched for an error we would throw away.
    fn unreported_places(
        &self, name: NameId, escapes: impl Fn(&Place) -> bool,
    ) -> impl Iterator<Item = (Place, NameId)> {
        let places = self.places_of_binding(name).into_iter();
        places.filter(move |atom| !self.reported_escapes.contains(atom) && escapes(atom)).map(move |atom| (atom, name))
    }

    /// Report each place which escapes by being stored in the binding beside it
    fn report_binding_escapes(&mut self, mut escapes: Vec<(Place, NameId)>) {
        self.sort_by_strictness(&mut escapes, |(atom, _)| atom);
        for (atom, name) in escapes {
            let carrier = self.tc.name_types.get(&name).cloned();
            match carrier.as_ref().and_then(|carrier| self.escape_location(&atom, name, carrier)) {
                Some(location) => self.report_escape(atom, location, carrier.as_ref()),
                None => self.report_escape(atom, name, carrier.as_ref()),
            }
        }
    }

    /// Error if a store through a parameter made it refer to another parameter or to a resume
    /// made within the lambda. What a parameter refers to belongs to the caller, so it outlives both.
    fn check_parameter_places(&mut self, parameters: &[cst::Parameter], body_depth: ScopeDepth) {
        if !self.checks_references() {
            return;
        }
        let mut names = Vec::new();
        let context = self.tc.current_extended_context();
        for parameter in parameters {
            parameter.pattern.for_each_variable(context, &mut |name| names.push(name));
        }
        let is_local = |atom: &Place| match atom.root {
            PlaceRoot::Variable(name) => names.contains(&name),
            PlaceRoot::Anonymous(origin, depth) => depth >= body_depth && self.tc.is_resume_site(origin),
        };
        let mut escapes = Vec::new();
        for name in &names {
            escapes.extend(self.unreported_places(*name, is_local));
        }
        self.report_binding_escapes(escapes);
    }

    /// Order escaping places so that the one going out of scope first comes first, and an
    /// anonymous place before a variable going out of scope with it. A resume escaping for
    /// several reasons is reported once, for the first of them.
    fn sort_by_strictness<T>(&self, escapes: &mut [T], place: impl Fn(&T) -> &Place) {
        escapes.sort_by_key(|escape| {
            let atom = place(escape);
            (std::cmp::Reverse(self.atom_depth(atom)), matches!(atom.root, PlaceRoot::Variable(_)))
        });
    }

    /// The expression to blame for `atom` escaping out of `binding`, if one is known.
    fn escape_location(&self, atom: &Place, binding: NameId, carrier: &Type) -> Option<ExprId> {
        if let PlaceRoot::Anonymous(origin, _) = atom.root {
            return Some(origin);
        }

        let target = self.row_carrying(carrier, atom)?;

        if let Some(location) = self.widening_argument(atom, binding, &target) {
            return Some(location);
        }

        let mut last_origin = None;
        for origin in self.borrow_sites.iter().rev().copied() {
            if !self.places_originated_by(origin).contains(atom) {
                continue;
            }
            last_origin.get_or_insert(origin);

            let mut current = Some(origin);
            while let Some(expr) = current {
                let row = self.tc.expr_types.get(&expr).and_then(|typ| self.row_carrying(typ, atom));
                if row.is_some_and(|row| is_subrow(&row, &target)) {
                    return Some(expr);
                }
                current = self.parents.get(&expr).copied();
            }
        }

        last_origin
    }

    /// Find a call which is passed a borrow of `binding`, and return the argument beside it which
    /// carries `atom` in `target`.
    fn widening_argument(&self, atom: &Place, binding: NameId, target: &[Type]) -> Option<ExprId> {
        let binding_place = self.tc.binding_place(binding);

        for borrow in self.borrow_sites.iter().rev().copied() {
            if !self.places_originated_by(borrow).contains(&binding_place) {
                continue;
            }

            let Some(parent) = self.parents.get(&borrow).copied() else { continue };
            let Expr::Call(call) = self.tc.resolved_expr(parent).into_owned() else { continue };

            let stored = call.arguments.iter().map(|arg| arg.expr).find(|arg| {
                *arg != borrow
                    && self
                        .tc
                        .expr_types
                        .get(arg)
                        .and_then(|typ| self.row_carrying(typ, atom))
                        .is_some_and(|row| is_subrow(&row, target))
            });

            if stored.is_some() {
                return stored;
            }
        }

        None
    }

    /// The places `expr` creates, as opposed to just carries.
    fn places_originated_by(&self, expr: ExprId) -> Vec<Place> {
        let mut places = Vec::new();
        match self.tc.resolved_expr(expr).as_ref() {
            Expr::Reference(reference) => {
                let row = self.tc.infer_place(reference.rhs);
                self.collect_place_atoms(&row, &mut places);
            },
            Expr::Lambda(_) => {
                if let Some(typ) = self.tc.expr_types.get(&expr)
                    && let Type::Function(function) = typ.follow(&self.tc.bindings)
                {
                    self.collect_place_atoms(&function.environment, &mut places);
                }
            },
            _ => (),
        }
        places
    }

    /// The canonicalized places row within `typ` which carries `atom`, if any.
    fn row_carrying(&self, typ: &Type, atom: &Place) -> Option<Vec<Type>> {
        match typ.follow(&self.tc.bindings) {
            Type::Application(constructor, args) => self
                .row_carrying(constructor, atom)
                .or_else(|| args.iter().find_map(|arg| self.row_carrying(arg, atom))),
            Type::Tuple(elements) => elements.iter().find_map(|element| self.row_carrying(element, atom)),
            Type::Places(_) | Type::Place(..) | Type::PlaceProjection(..) => {
                let row =
                    Type::canonicalize_places(std::slice::from_ref(typ), &self.tc.bindings, &TypeBindings::default());
                row.iter().any(|entry| matches!(entry, Type::Place(place, _) if place == atom)).then_some(row)
            },
            Type::Forall(_, typ) => self.row_carrying(typ, atom),
            Type::Effects(effects) => {
                effects.as_ref().and_then(|effects| effects.iter().find_map(|effect| self.row_carrying(effect, atom)))
            },
            Type::Function(function) => self
                .row_carrying(&function.environment, atom)
                .or_else(|| self.row_carrying(&function.effects, atom))
                .or_else(|| self.row_carrying(&function.return_type, atom))
                .or_else(|| function.parameters.iter().find_map(|p| self.row_carrying(&p.typ, atom))),
            Type::Primitive(_) | Type::Generic(_) | Type::Variable(_) | Type::UserDefined(_) | Type::U32(_) => None,
        }
    }

    /// Remember which expression each expression within `root` is nested in
    fn index_parents(&mut self, root: ExprId) {
        let mut pending = vec![(root, None)];
        while let Some((expr, lambda)) = pending.pop() {
            let resolved = self.tc.resolved_expr(expr);
            let lambda = if matches!(resolved.as_ref(), Expr::Lambda(_)) { Some(expr) } else { lambda };
            for child in resolved.children() {
                self.parents.insert(child, expr);
                if let Some(lambda) = lambda {
                    self.enclosing_lambda.insert(child, lambda);
                }
                pending.push((child, lambda));
            }
        }
    }

    /// Every expression directly nested within `expr`
    pub(super) fn child_exprs(&self, expr: ExprId) -> Vec<ExprId> {
        self.tc.resolved_expr(expr).children()
    }

    /// Issue an escaping reference error for atom, avoiding multiple errors for the same place.
    /// The carrier is the type of the value which holds atom, if it is known.
    pub(super) fn report_escape(&mut self, atom: Place, location: impl Locateable, carrier: Option<&Type>) {
        if !self.reported_escapes.insert(atom.clone()) {
            return;
        }
        let location = location.locate(self.tc);
        let resume = match atom.root {
            PlaceRoot::Variable(_) => carrier.and_then(|carrier| self.resume_holding(carrier, &atom)),
            PlaceRoot::Anonymous(origin, _) => self.tc.is_resume_site(origin).then_some(origin),
        };
        if let Some(handle) = resume {
            if self.reported_resumes.insert(handle) {
                let diagnostic = match atom.root {
                    PlaceRoot::Variable(root) => {
                        let name = self.tc.current_extended_context()[root].to_string();
                        Diagnostic::ResumeOutlivesCapture { name, location, declared_at: root.locate(self.tc) }
                    },
                    PlaceRoot::Anonymous(..) => {
                        Diagnostic::ResumeOutlivesHandlers { location, handle: handle.locate(self.tc) }
                    },
                };
                self.tc.compiler.accumulate(diagnostic);
            }
            return;
        }
        let (name, declared_at) = match atom.root {
            PlaceRoot::Variable(root) => {
                let name = atom.display_name(self.tc.current_extended_context());
                (Some(name), root.locate(self.tc))
            },
            PlaceRoot::Anonymous(origin, _) => (None, origin.locate(self.tc)),
        };
        self.tc.compiler.accumulate(Diagnostic::EscapingReference { name, location, declared_at });
    }

    /// If a value of the carrier type holds a resume which refers to atom, the body of that
    /// resume's handle
    fn resume_holding(&self, carrier: &Type, atom: &Place) -> Option<ExprId> {
        let mut environments = Vec::new();
        self.tc.collect_resume_places(carrier, &mut environments);
        let atom = PlaceEntry::from(atom.clone());
        environments.into_iter().find_map(|places| {
            let entries = self.tc.place_entries(&places);
            if !entries.contains(&atom) {
                return None;
            }
            let mut handles = self.tc.item.resume_value_handles.keys().copied();
            handles.find(|body| {
                self.tc.resume_site(*body).is_some_and(|(site, _)| self.tc.place_entries(&site) == entries)
            })
        })
    }

    /// Make an expr's location a bit more precise by returning the last expr of a block
    /// or the lhs of a type annotation.
    fn narrow_value_expr(&self, value: ExprId) -> ExprId {
        match self.tc.resolved_expr(value).as_ref() {
            Expr::Sequence(items) => match items.last() {
                Some(item) => self.narrow_value_expr(item.expr),
                None => value,
            },
            Expr::TypeAnnotation(annotation) => self.narrow_value_expr(annotation.lhs),
            _ => value,
        }
    }

    /// Recursively collect every concrete [Place] reachable from `typ`
    fn collect_place_atoms(&self, typ: &Type, out: &mut Vec<Place>) {
        let mut entries = Vec::new();
        self.tc.collect_place_entries(typ, &mut entries);
        out.extend(entries.into_iter().filter_map(PlaceEntry::concrete));
    }

    /// Record that `mutated` was mutated at `locator`
    fn record_mutation(&mut self, mutated: Vec<PlaceEntry>, locator: impl Locateable) {
        if !mutated.is_empty() {
            let location = locator.locate(self.tc);
            self.moves.record_mutation(mutated, location);
        }
    }

    /// The places in each `Mutate` effect calling `function` performs
    fn call_mutated_places(&self, function: ExprId) -> Vec<PlaceEntry> {
        self.tc
            .expr_function_type(function)
            .map_or_else(Vec::new, |function| self.tc.mutated_entries(&function.effects))
    }

    /// The path naming the callee and the definition it names, if the callee is instantiated from one
    fn instantiated_callee(&self, function: ExprId) -> Option<(PathId, TopLevelName)> {
        match self.tc.resolved_expr(function).as_ref() {
            Expr::Variable(path) => match self.tc.path_origin(*path)? {
                Origin::TopLevelDefinition(name) | Origin::EffectOperation { name, .. } => Some((*path, name)),
                _ => None,
            },
            Expr::MemberAccess(_) => self.instantiated_trait_member(function),
            _ => None,
        }
    }

    /// The generics and type of the given generic definition, and what each generic is instantiated
    /// to at the given path
    fn instantiation(
        &self, path: PathId, name: TopLevelName,
    ) -> Option<(Shared<ForallGenerics>, Shared<Type>, GenericSubstitutions)> {
        let instantiation = self.tc.current_extended_context().get_instantiation(path);
        let arguments = instantiation.or_else(|| self.tc.item.place_instantiations.get(&path))?;
        self.instantiate(name, arguments)
    }

    /// The generics and type of the given generic definition, and what each generic is
    /// instantiated to by the given arguments
    fn instantiate(
        &self, name: TopLevelName, arguments: &[Type],
    ) -> Option<(Shared<ForallGenerics>, Shared<Type>, GenericSubstitutions)> {
        let Type::Forall(generics, body) = GetType(name).get(self.tc.compiler) else { return None };
        let substitutions = generics.iter().copied().zip(arguments.iter().cloned()).collect();
        Some((generics, body, substitutions))
    }

    fn check_instantiation(&mut self, path: PathId, name: TopLevelName) {
        if !self.checks_references() {
            return;
        }
        let Some((_, body, substitutions)) = self.instantiation(path, name) else { return };

        // An impl provides each method of the dictionary it is or returns
        let dictionary = match body.as_ref() {
            Type::Function(function) => {
                self.check_mutated_places_distinct(function, &substitutions, name, path);
                &function.return_type
            },
            other => other,
        };
        if self.tc.trait_definition(dictionary).is_some() {
            for (method, _) in self.tc.impl_member_types(dictionary).into_values() {
                if let Type::Function(method) = &method {
                    self.check_mutated_places_distinct(method, &substitutions, name, path);
                }
            }
        }
    }

    /// A trait method is instantiated where it is read from its dictionary
    fn check_method_instantiation(&mut self, expr: ExprId) {
        if !self.checks_references() {
            return;
        }
        if let Some((path, name)) = self.instantiated_trait_member(expr) {
            return self.check_instantiation(path, name);
        }

        // Otherwise the dictionary was written out, and its trait's constructor takes each method
        let context = self.tc.current_extended_context();
        let Some((trait_, arguments)) = context.method_instantiation(expr) else { return };
        let Some(index) = context.member_access_index(expr) else { return };
        let Some((_, constructor, substitutions)) = self.instantiate(*trait_, arguments) else { return };
        let Type::Function(constructor) = constructor.as_ref() else { return };
        let Some(Type::Function(method)) = constructor.parameters.get(index as usize).map(|member| &member.typ) else {
            return;
        };
        let Some(definition) = TraitDefinition::get(*trait_, self.tc.compiler) else { return };
        let name = TopLevelName::new(definition.id(), definition.members()[index as usize].0);
        self.check_mutated_places_distinct(method, &substitutions, name, expr);
    }

    /// The path and name of the trait method this access was rewritten from, if it was
    fn instantiated_trait_member(&self, expr: ExprId) -> Option<(PathId, TopLevelName)> {
        let path = self.tc.current_extended_context().trait_member_path(expr)?;
        match self.tc.path_origin(path)? {
            Origin::TraitMember(member) => Some((path, member.name)),
            _ => None,
        }
    }

    /// Error if a place the function mutates is instantiated by substitutions to one overlapping
    /// another of its place generics. The function is part of the generalized type of name, which
    /// is instantiated at locator.
    fn check_mutated_places_distinct(
        &mut self, function: &FunctionType, substitutions: &GenericSubstitutions, name: TopLevelName,
        locator: impl Locateable + Copy,
    ) {
        let effects = self.tc.collect_effects(&function.effects, &TypeBindings::default());
        let mut mutated = Vec::new();
        for places in effects.iter().filter_map(|effect| self.tc.mutated_places(effect)) {
            self.collect_place_generics_in_row(&places, &mut mutated);
        }
        let effect_mutations = self.effect_mutations(&effects, substitutions);
        if mutated.is_empty() && effect_mutations.is_empty() {
            return;
        }

        let mut place_generics = Vec::new();
        for parameter in &function.parameters {
            self.collect_place_generics(&parameter.typ, &mut place_generics);
        }
        self.collect_place_generics(&function.return_type, &mut place_generics);
        // A place generic of a method itself is instantiated where the method is used rather than here
        let place_generics = place_generics.into_iter().filter_map(|generic| {
            let places = substitutions.get(&generic)?;
            Some((generic, self.tc.place_entries(places)))
        });
        let place_generics = place_generics.collect::<Vec<_>>();

        let (_, names) = GetItem(name.top_level_item).get(self.tc.compiler);
        let named = |generic| match generic {
            Generic::Named(Origin::Local(name)) => Some(name),
            _ => None,
        };
        let place_name =
            |generic| named(generic).map_or("an inferred place".to_string(), |name| format!("'{}", names[name]));
        let effect_name = |generic| named(generic).map_or("its arguments".to_string(), |name| names[name].to_string());
        let function_name = &names[name.local_name_id];

        for (i, (first, first_places)) in place_generics.iter().enumerate() {
            for (second, second_places) in &place_generics[i + 1..] {
                if (mutated.contains(first) || mutated.contains(second))
                    && let Some(place) = overlapping(first_places, second_places)
                {
                    self.report_alias(function_name, place_name(*first), place_name(*second), place, locator);
                }
            }

            for (effect, mutated) in &effect_mutations {
                if let Some(place) = overlapping(mutated, first_places) {
                    let effect = format!("a place mutated by {}", effect_name(*effect));
                    self.report_alias(function_name, place_name(*first), effect, place, locator);
                }
            }
        }
    }

    /// Each effect generic among effects which substitutions instantiates to mutate places, and those places
    fn effect_mutations(
        &self, effects: &[Type], substitutions: &GenericSubstitutions,
    ) -> Vec<(Generic, Vec<PlaceEntry>)> {
        let mutations = effects.iter().filter_map(|effect| match effect {
            Type::Generic(generic) => Some((*generic, self.tc.mutated_entries(substitutions.get(generic)?))),
            _ => None,
        });
        mutations.filter(|(_, mutated)| !mutated.is_empty()).collect()
    }

    /// Error if a closure passed to this call mutates a place that invalidates a reference another
    /// type argument holds, such as a loop body mutating the container its stream iterates. The
    /// callee cannot look inside a type argument to derive new references from it, so only the
    /// unstable references it already holds are at risk.
    fn check_mutations_spare_type_arguments(&mut self, path: PathId, name: TopLevelName, call: &cst::Call) {
        if !self.checks_references() {
            return;
        }
        let Some((generics, body, substitutions)) = self.instantiation(path, name) else { return };
        let Type::Function(function) = body.as_ref() else { return };

        let effects = self.tc.collect_effects(&function.effects, &TypeBindings::default());
        let effect_mutations = self.effect_mutations(&effects, &substitutions);
        if effect_mutations.is_empty() {
            return;
        }

        // A closure's captures are checked against its own mutations where its body is walked
        let closures = call.arguments.iter().filter_map(|argument| {
            let own_mutations = self.lambda_mutations.get(&argument.expr)?;
            let closure = self.tc.expr_function_type(argument.expr)?;
            Some((closure.environment.follow_all(&self.tc.bindings), own_mutations))
        });
        let closures = closures.collect::<Vec<_>>();

        let (_, names) = GetItem(name.top_level_item).get(self.tc.compiler);
        let named = |generic, default: &str| match generic {
            Generic::Named(Origin::Local(name)) => names[name].to_string(),
            _ => default.to_string(),
        };

        for (effect, mutated) in &effect_mutations {
            for generic in generics.iter().copied() {
                let argument = substitutions[&generic].follow_all(&self.tc.bindings);
                let mut held = Vec::new();
                self.tc.collect_place_entries(&argument, &mut held);

                let invalidated = mutated.iter().find(|mutated| {
                    let mutates_itself = closures.iter().any(|(environment, own_mutations)| {
                        *environment == argument && own_mutations.contains(mutated)
                    });
                    !mutates_itself && held.iter().any(|held| held.invalidated_by(mutated))
                });
                if let Some(place) = invalidated {
                    let holder = format!("a reference held by {}", named(generic, "a type argument"));
                    let effect = format!("a place mutated by {}", named(*effect, "its arguments"));
                    self.report_alias(&names[name.local_name_id], holder, effect, place, path);
                    break;
                }
            }
        }
    }

    fn report_alias(
        &self, function: &str, first: String, second: String, place: &PlaceEntry, locator: impl Locateable,
    ) {
        let function = function.to_string();
        let place = self.entry_display_name(place);
        let location = locator.locate(self.tc);
        self.tc.compiler.accumulate(Diagnostic::PlacesMayAlias { function, first, second, place, location });
    }

    /// The name of a place in the current item for error messages, if it has one
    fn entry_display_name(&self, place: &PlaceEntry) -> Option<String> {
        let names = self.tc.current_extended_context();
        let root = match place.root {
            EntryRoot::Concrete(root) => Place { root, segments: Vec::new() }.display_name(names),
            EntryRoot::Generic(Generic::Named(Origin::Local(name))) => names.try_get_name(name)?.to_string(),
            EntryRoot::Generic(_) | EntryRoot::Unbound(_) => return None,
        };
        Some(format!("'{root}{}", cst::Segments(&place.segments)))
    }

    /// Collect each generic used as a place within the generalized type `typ`, except in function parameters
    fn collect_place_generics(&self, typ: &Type, out: &mut Vec<Generic>) {
        match typ {
            Type::Application(constructor, args) => {
                let place_parameters = match constructor.as_ref() {
                    Type::Primitive(PrimitiveType::Reference) => vec![true, false],
                    Type::UserDefined(Origin::TopLevelDefinition(name)) => {
                        let (item, _) = GetItem(name.top_level_item).get(self.tc.compiler);
                        match &item.kind {
                            cst::TopLevelItemKind::TypeDefinition(definition) => {
                                mapvec(&definition.generics, |param| param.kind == Some(KindAnnotation::Place))
                            },
                            _ => Vec::new(),
                        }
                    },
                    _ => Vec::new(),
                };
                for (i, arg) in args.iter().enumerate() {
                    if place_parameters.get(i).copied().unwrap_or(false) {
                        self.collect_place_generics_in_row(arg, out);
                    } else {
                        self.collect_place_generics(arg, out);
                    }
                }
            },
            Type::Places(_) | Type::Place(..) | Type::PlaceProjection(..) => {
                self.collect_place_generics_in_row(typ, out)
            },
            // A function parameter's places are given by the callee rather than to it
            Type::Function(function) => {
                self.collect_place_generics(&function.environment, out);
                self.collect_place_generics(&function.return_type, out);
                self.collect_place_generics(&function.effects, out);
            },
            Type::Tuple(elements) => {
                for element in elements.iter() {
                    self.collect_place_generics(element, out);
                }
            },
            Type::Effects(Some(effects)) => {
                for effect in effects.iter() {
                    self.collect_place_generics(effect, out);
                }
            },
            Type::Forall(_, typ) => self.collect_place_generics(typ, out),
            Type::Effects(None)
            | Type::Primitive(_)
            | Type::Generic(_)
            | Type::Variable(_)
            | Type::UserDefined(_)
            | Type::U32(_) => (),
        }
    }

    /// Collect each generic in the generalized places row `places`
    fn collect_place_generics_in_row(&self, places: &Type, out: &mut Vec<Generic>) {
        for entry in self.tc.place_entries(places) {
            if let EntryRoot::Generic(generic) = entry.root
                && !out.contains(&generic)
            {
                out.push(generic);
            }
        }
    }

    /// Check that no place `typ` may refer to was moved, or mutated since `holder` was assigned
    fn check_referents(&mut self, typ: &Type, locator: impl Locateable, holder: Option<&Place>) {
        if !self.checks_references() {
            return;
        }
        let mut entries = Vec::new();
        self.tc.collect_place_entries(typ, &mut entries);

        for entry in &entries {
            let EntryRoot::Concrete(root @ PlaceRoot::Variable(_)) = entry.root else { continue };
            let path = Place { root, segments: entry.segments.clone() }.stable_prefix();

            if let Some((moved_path, moved_in)) = self.moves.moved(&path)
                && !self.moves.errored.contains(moved_path)
            {
                let (moved_path, moved_in) = (moved_path.clone(), moved_in.clone());
                let name = moved_path.display_name(self.tc.current_extended_context());
                let location = locator.locate(self.tc);
                self.tc.compiler.accumulate(Diagnostic::ReferenceToMovedValue { name, location, moved_in });
                self.moves.errored.insert(moved_path);
            }
        }

        let unstable: Vec<_> = entries.into_iter().filter(PlaceEntry::is_unstable).collect();
        let Some(holder) = holder.filter(|_| !unstable.is_empty()) else { return };
        let location = locator.locate(self.tc);

        if let Some((name, invalidated_at)) = self.invalidation(holder, &unstable) {
            let location = location.clone();
            self.tc.compiler.accumulate(Diagnostic::UseOfInvalidatedReference { name, location, invalidated_at });
        }

        if let Some(uses) = self.uses.last_mut() {
            uses.entry(holder.clone()).or_insert((location, unstable));
        }
    }

    /// The name of `holder` and where it was invalidated, if a mutation since it was assigned invalidates `entries`
    fn invalidation(&mut self, holder: &Place, entries: &[PlaceEntry]) -> Option<(String, Location)> {
        let invalidated_at = self.moves.invalidated(holder, entries)?.clone();
        let names = self.tc.current_extended_context();
        self.moves.errored.insert(holder.clone()).then(|| (holder.display_name(names), invalidated_at))
    }

    /// Check if using `path` is valid (not already moved or partially moved).
    /// Emits a diagnostic if the path was already moved.
    /// Only emits the first error per path to avoid noisy duplicate diagnostics.
    fn check_use_of_move_path(&mut self, path: &Place, locator: impl Locateable) {
        if !self.owns() {
            // Already reported, so we only keep track of the paths for [Self::check_referents]
            if self.moves.moved(path).is_some() {
                self.moves.errored.insert(path.clone());
            }
            return;
        }
        let moves = self.moves.possible_moves(path);
        if moves.is_empty() {
            return;
        }
        let name = path.display_name(self.tc.current_extended_context());
        let location = locator.locate(self.tc);
        let errors = mapvec(moves, |(_, moved_in, cond)| {
            (cond, Diagnostic::UseOfMovedValue { name: name.clone(), location: location.clone(), moved_in })
        });
        self.conflict_among(Some(path.clone()), errors);
    }

    /// Emit errors for any variable declared outside `body_scope` that was moved within it
    fn check_moves_in_repeated_context(
        &mut self, body_scope: &MoveScope, body_depth: ScopeDepth, context: RepeatedContext,
    ) {
        if !self.owns() {
            return;
        }
        for (path, location, cond) in self.outer_moves(body_scope, body_depth, &[]) {
            // A loop drops what it assigned to a place moved before it, so moving that value is allowed
            let restores = matches!(context, RepeatedContext::ForLoop | RepeatedContext::WhileLoop);
            let earlier = self.moves.possible_moves(&path);
            let earlier =
                earlier.iter().filter(|(moved, at, _)| path.is_within(moved) && (restores || *at == location));
            let kept = self.decisions.any(earlier.map(|(.., cond)| *cond));
            let kept = self.decisions.not(kept);
            let cond = self.decisions.and(cond, kept);
            let name = path.display_name(self.tc.current_extended_context());
            self.conflict(cond, Diagnostic::MoveInRepeatedContext { name, context, location });
        }
    }

    /// Each place declared outside the given body that was moved within it, other than those the
    /// body owns
    fn outer_moves(
        &self, body_scope: &MoveScope, body_depth: ScopeDepth, owned: &[Place],
    ) -> Vec<(Place, Location, Cond)> {
        let moved = body_scope.moved_paths().filter(|(path, ..)| {
            self.atom_depth(path).is_some_and(|depth| depth < body_depth)
                && !owned.iter().any(|place| path.is_within(place))
        });
        mapvec(moved, |(path, location, cond)| (path.clone(), location.clone(), cond))
    }

    /// What a closure captures by reference still belongs to the code around it, so it must hold
    /// a value wherever the closure can be left. Emit an error for each one which is moved at the
    /// end of the body or at one of the given exits.
    fn check_moves_out_of_reference_captures(
        &mut self, lambda: ExprId, body_scope: &MoveScope, body_depth: ScopeDepth, exits: &[(MoveScope, DropSlot)],
    ) {
        if !self.owns() {
            return;
        }
        let owned = mapvec(self.captures_taken(lambda), |(name, takes)| (self.tc.binding_place(name), takes));
        // Only the first of these is reported for each path
        let mut errors: Vec<(Place, Vec<(Cond, Diagnostic)>)> = Vec::new();
        let exits = exits.iter().map(|(moves, slot)| (moves, Some(*slot)));
        for (moves, slot) in std::iter::once((body_scope, None)).chain(exits) {
            for (path, location, cond) in self.outer_moves(moves, body_depth, &[]) {
                // What the closure takes by value is its own to move
                let mut cond = cond;
                for (place, takes) in &owned {
                    if path.is_within(place) {
                        let left = self.decisions.not(*takes);
                        cond = self.decisions.and(cond, left);
                    }
                }
                if cond.is_false() {
                    continue;
                }
                let name = path.display_name(self.tc.current_extended_context());
                let exit = slot.map(|slot| match slot {
                    DropSlot::BeforeJump(jump) => CaptureExit::Return(jump.locate(self.tc)),
                    DropSlot::OnAbort(site) => CaptureExit::Unwind(site.locate(self.tc)),
                    _ => unreachable!("a closure is only left early by returning or unwinding"),
                });
                let error = (cond, Diagnostic::MoveOutOfReferenceCapture { name, location, exit });
                match errors.iter_mut().find(|(reported, _)| *reported == path) {
                    Some((_, of_path)) => of_path.push(error),
                    None => errors.push((path, vec![error])),
                }
            }
        }
        for (_, of_path) in errors {
            self.conflict_among(None, of_path);
        }
    }

    /// Emit errors for any outer holder the current body uses then may invalidate before running again
    fn check_invalidations_in_repeated_context(
        &mut self, uses: &Uses, body_depth: ScopeDepth, context: RepeatedContext,
    ) {
        if !self.checks_references() {
            return;
        }
        for (holder, (location, entries)) in uses {
            if self.atom_depth(holder).is_none_or(|depth| depth >= body_depth) {
                continue;
            }
            if let Some((name, invalidated_at)) = self.invalidation(holder, entries) {
                let location = location.clone();
                let diagnostic = Diagnostic::InvalidatedInRepeatedContext { name, context, location, invalidated_at };
                self.tc.compiler.accumulate(diagnostic);
            }
        }
    }

    /// Record a move of each non-Copy variable the closure `id` captures by value, made at `expr`
    fn record_move_captures(&mut self, id: ExprId, expr: ExprId) {
        let location = id.locate(self.tc);
        for (name, takes) in self.captures_taken(id) {
            self.use_value_in_closures(name);
            let typ = self.tc.name_types[&name].clone();
            let not_copy = self.not_copy(&typ, self.name_scope(name), id);
            let place = self.tc.binding_place(name);
            self.record_move_if(place, expr, location.clone(), takes, not_copy);
        }
    }

    /// Record a move of `place` made at `expr` if `moves` and `not_copy` both hold
    fn record_move_if(&mut self, place: Place, expr: ExprId, location: Location, moves: Cond, not_copy: Cond) {
        let moved = self.decisions.and(moves, not_copy);
        // A name each alternative binds elsewhere is moved from wherever it was bound
        let alternates = self.tc.item.binding_alternates.iter();
        let alternates =
            alternates.filter_map(|(first, other)| Some((place.rebased(first, other)?, first.excludes(other))));
        for (alternate, exclusive) in alternates.collect::<Vec<_>>() {
            if !exclusive {
                let name = place.display_name(self.tc.current_extended_context());
                // TODO: Allow this move by tracking which alternative matched
                self.conflict(moved, Diagnostic::MoveOfAmbiguousBinding { name, location: location.clone() });
            }
            self.log_move(&alternate, expr, moved);
            self.moves.record_move(alternate, location.clone(), moved);
        }
        self.log_move(&place, expr, moved);
        self.moves.record_move(place, location, moved);
    }

    fn move_path_of_assignment_lhs(&self, lhs: ExprId) -> Option<Place> {
        self.tc.try_build_move_path(self.tc.assignment_target(lhs))
    }

    fn walk_variable(&mut self, path: PathId, expr: ExprId, usage: Use) {
        let name = match self.tc.path_origin(path) {
            Some(Origin::Local(name)) => name,
            Some(
                Origin::TopLevelDefinition(name)
                | Origin::TraitMember(TraitMember { name, .. })
                | Origin::EffectOperation { name, .. },
            ) => return self.check_instantiation(path, name),
            _ => return,
        };

        if usage != Use::Refer {
            self.use_value_in_closures(name);
        }
        let move_path = self.tc.binding_place(name);
        let typ = self.tc.path_types[&path].clone();
        if usage.checks_moves() {
            self.check_use_of_move_path(&move_path, path);
            self.check_referents(&typ, path, Some(&move_path));
        }

        if let Use::Move(moves) = usage {
            let not_copy = self.expr_not_copy(expr, &typ);
            self.record_move_if(move_path, expr, path.locate(self.tc), moves, not_copy);
        }
    }

    /// The field path move check for a member access. `access.object` is walked separately, with moves
    /// fully suppressed.
    fn check_member_access_move(&mut self, access: &cst::MemberAccess, expr: ExprId, usage: Use) {
        let struct_type = self.tc.expr_types[&access.object].clone();
        let indirect = struct_type.reference_element(&self.tc.bindings).is_some()
            || struct_type.pointer_element(&self.tc.bindings).is_some();

        // A field reached through a reference is held by the object rather than the field
        let parent_path = self.tc.try_build_move_path(access.object);
        let holder =
            parent_path.map(|parent| if indirect { parent } else { parent.field(self.tc.member_name(access).clone()) });

        if usage.checks_moves() {
            let typ = self.tc.expr_types[&expr].clone();
            self.check_referents(&typ, expr, holder.as_ref());
        }

        let Some(move_path) = holder.filter(|_| !indirect) else { return };
        if usage.checks_moves() {
            self.check_use_of_move_path(&move_path, expr);
        }

        if let Use::Move(moves) = usage {
            let field_type = self.tc.expr_types[&expr].clone();
            let not_copy = self.expr_not_copy(expr, &field_type);
            self.record_move_if(move_path, expr, expr.locate(self.tc), moves, not_copy);
        }
    }

    fn walk_if(&mut self, if_: &cst::If, expr: ExprId, depth: ScopeDepth, usage: Use) {
        self.walk_expr(if_.condition, depth, usage);
        let new_depth = depth.deeper();

        // Without an `else` the value of the `then` branch is unused
        let then_scope = self.walk_branch(if_.then, new_depth, usage, if_.else_.is_none());
        let else_ = match if_.else_ {
            Some(else_) => {
                let scope = self.walk_branch(else_, new_depth, usage, false);
                (scope, DropSlot::After(else_))
            },
            None => (Some(MoveScope::default()), DropSlot::Otherwise(expr)),
        };

        let branches = vec![(then_scope, DropSlot::After(if_.then)), else_];
        let branches = self.balance_branches(branches, new_depth);
        self.moves.merge_branches_into_parent(branches);
    }

    /// Walk the conditions and `then` of a chain, followed by its `else` once. The `else` is
    /// walked as if reached from every condition that may fail. See [cst::Chain].
    fn walk_chain(&mut self, chain: &cst::Chain, depth: ScopeDepth, usage: Use) {
        let new_depth = depth.deeper();

        self.moves.push_scope();
        let state = ChainState {
            drop_scopes: self.drop_scopes.len(),
            move_scopes: self.moves.scope_count() - 1,
            fallthroughs: Vec::new(),
        };
        self.chains.push(state);
        self.enter_drop_scope(DropScopeKind::Block);
        let body = self.finish_branch(chain.body, new_depth, usage, false);
        let state = self.chains.pop().expect("the chain pushed above");

        // Balance the failures so that each one owns the same values before the `else` runs
        let failures = mapvec(state.fallthroughs, |(moves, expr)| (Some(moves), DropSlot::BeforeJump(expr)));
        let failures = self.balance_branches(failures, new_depth);
        self.moves.push_scope();
        self.moves.merge_branches_into_parent(failures);
        self.enter_drop_scope(DropScopeKind::Block);
        let else_ = self.finish_branch(chain.else_, new_depth, usage, false);

        let branches = vec![(body, DropSlot::After(chain.body)), (else_, DropSlot::After(chain.else_))];
        let branches = self.balance_branches(branches, new_depth);
        self.moves.merge_branches_into_parent(branches);
    }

    /// Walk `expr`, using it in place if it is a place. Otherwise `expr` produces a new value,
    /// so it always moves out of whatever it reads and we return true so the caller can own it.
    fn walk_operand(&mut self, expr: ExprId, depth: ScopeDepth, usage: Use) -> bool {
        let place = self.reads_in_place(expr);
        self.walk_expr(expr, depth, if place { usage } else { Use::MOVE });
        !place
    }

    /// Walk one branch of an `if` in its own scope, returning what it moved unless it diverges
    fn walk_branch(&mut self, branch: ExprId, depth: ScopeDepth, usage: Use, value_unused: bool) -> Option<MoveScope> {
        self.moves.push_scope();
        self.enter_drop_scope(DropScopeKind::Block);
        self.finish_branch(branch, depth, usage, value_unused)
    }

    /// Walk `branch` then exit the scopes entered for it, returning what it moved unless it diverges
    fn finish_branch(
        &mut self, branch: ExprId, depth: ScopeDepth, usage: Use, value_unused: bool,
    ) -> Option<MoveScope> {
        let diverged = self.diverged;
        self.walk_and_check_escapes(branch, depth, usage);
        if value_unused {
            self.warn_if_result_unused(branch);
            self.own_temporary(branch);
        }
        self.exit_drop_scope(branch);
        let scope = self.moves.pop_scope();
        let reaches_end = !std::mem::replace(&mut self.diverged, diverged);
        reaches_end.then_some(scope)
    }

    fn walk_match(&mut self, match_: &cst::Match, depth: ScopeDepth, usage: Use) {
        // `infer_match` pushes an implicits scope before checking the expression, so its
        // real scope depth is one deeper than the match's own
        let new_depth = depth.deeper();

        // Only patterns which bind part of the pattern move it, e.g. `x is None` does not move `x`
        let binds = match_.cases.iter().any(|(pattern, _)| self.tc.pattern_binds_name(*pattern));
        let scrutinee_usage = if binds { usage } else { usage.without_move() };
        if self.walk_operand(match_.expression, new_depth, scrutinee_usage) && !binds {
            self.own_temporary(match_.expression);
        }

        // Patterns that bind nothing leave what they match with its owner. The same goes for
        // patterns matching a `Copy` value such as a `shared` type since they only copy its parts.
        let scrutinee_type = self.tc.expr_types[&match_.expression].clone();
        let patterns_own = match binds {
            true => self.expr_not_copy(match_.expression, &scrutinee_type),
            false => Cond::FALSE,
        };

        // A case matching all of what a `Drop` impl is dropping takes it apart as well
        let scrutinee = self.tc.local_variable(match_.expression);
        if scrutinee.is_some_and(|name| self.taken_apart.contains(&name)) {
            for (pattern, _) in &match_.cases {
                self.take_apart_names(*pattern);
            }
        }

        let branch_depth = new_depth.deeper();
        let mut branches = Vec::with_capacity(match_.cases.len());
        for (pattern, branch) in &match_.cases {
            self.moves.push_scope();
            self.enter_drop_scope(DropScopeKind::Block);

            let outer_scope = self.enter_scope_of(*branch);
            self.record_name_depths_in_pattern(*pattern, branch_depth, patterns_own);

            let scope = self.finish_branch(*branch, branch_depth, usage, false);
            self.scope = outer_scope;
            branches.push((scope, DropSlot::After(*branch)));
        }
        let branches = self.balance_branches(branches, branch_depth);
        self.moves.merge_branches_into_parent(branches);
    }

    /// Mark each name `pattern` binds to all of what it matches to be taken apart rather than dropped
    fn take_apart_names(&mut self, pattern: PatternId) {
        match self.tc.pattern_of(pattern).as_ref() {
            Pattern::Variable(name) => drop(self.taken_apart.insert(*name)),
            Pattern::Alias(name, inner) => {
                self.taken_apart.insert(*name);
                self.take_apart_names(*inner);
            },
            Pattern::TypeAnnotation(inner, _) => self.take_apart_names(*inner),
            Pattern::Or(alts) => alts.iter().for_each(|alt| self.take_apart_names(*alt)),
            Pattern::Constructor(..) | Pattern::ConstructorRest(..) | Pattern::Literal(_) | Pattern::Error => (),
        }
    }

    /// Track a body's moves, mutations, and uses of unstable references
    fn enter_body(&mut self) {
        self.moves.push_scope();
        self.uses.push(FxHashMap::default());
    }

    /// Check what a body moves or invalidates outside of itself, erroring if `context` says it
    /// may run more than once. Returns what the body moved and mutated.
    fn finish_body(&mut self, body_depth: ScopeDepth, context: Option<RepeatedContext>) -> MoveScope {
        let uses = self.uses.pop().unwrap();
        if let Some(context) = context {
            self.check_invalidations_in_repeated_context(&uses, body_depth, context);
        }

        let body_scope = self.moves.pop_scope();
        // Closures are handled elsewhere. A `move` closure moving what it owns just makes it a
        // `once fn` (see [Self::exit_closure]), and other closures are checked by
        // [Self::check_moves_out_of_reference_captures].
        if let Some(context) = context.filter(|context| *context != RepeatedContext::Closure) {
            self.check_moves_in_repeated_context(&body_scope, body_depth, context);
        }

        if let Some(parent) = self.uses.last_mut() {
            for (holder, used) in uses {
                parent.entry(holder).or_insert(used);
            }
        }
        body_scope
    }

    fn walk_assignment(&mut self, assignment: &cst::Assignment, expr: ExprId, depth: ScopeDepth, usage: Use) {
        // Allow `x := v` to use `x` even if moved, but `x += v` cannot since it reads `x`.
        // Writing through an existing reference also uses that reference.
        if assignment.op.is_some() {
            self.walk_expr(assignment.lhs, depth, usage);
        } else {
            let writes_through = !matches!(self.tc.resolved_expr(assignment.lhs).as_ref(), Expr::Reference(_));
            let usage = if writes_through { usage.without_move() } else { Use::Inspect };
            self.walk_expr(assignment.lhs, depth, usage);
        }
        self.walk_expr(assignment.rhs, depth, usage);
        if let Some((_, op_expr)) = assignment.op {
            self.walk_expr(op_expr, depth, usage);
            // The Mir builder calls the operator
            if !self.diverged {
                self.drop_on_abort_if_may_unwind(op_expr, expr);
            }
        }

        let target_depth = self.assignment_target_depth(assignment.lhs).unwrap_or(ScopeDepth(0));
        self.check_escapes(assignment.rhs, target_depth.deeper());

        if let Some(mutated) = self.tc.assignment_mutated_places(assignment.lhs) {
            let mutated = self.tc.place_entries(&mutated);
            self.record_mutation(mutated, expr);
        }

        if !self.diverged {
            self.drop_assigned(assignment, expr);
        }
        if let Some(name) = self.tc.assigned_var(self.tc.assignment_target(assignment.lhs)) {
            self.assign_in_closure(name);
        }

        // The LHS always holds a value after an assignment.
        if let Some(path) = self.move_path_of_assignment_lhs(assignment.lhs) {
            self.moves.clear_moves(&path);
            self.log_assignment(&path, expr);
        }
    }

    /// Decides what the resumes of the given handle may not outlive.
    ///
    /// Resuming continues the handled code, and runs the branches of this handle again. Both hold
    /// on to the handlers they had when the operation was performed, and may only be run while
    /// those are still in place. So if the handle performs any effect itself, its resumes are given
    /// a place which lives as long as the code providing those handlers. That code is the innermost
    /// function, closure, or body or branch of another handle around it. The escape check then
    /// keeps them, and anything holding them, from leaving it.
    ///
    /// A handle which performs no effects relies on no handler, so its resume may go anywhere.
    fn bind_resume_places(&mut self, handle: &cst::Handle, depth: ScopeDepth) {
        if !self.checks_references() {
            return;
        }
        let Some((places, effects)) = self.tc.resume_site(handle.expression) else { return };
        let is_value = self.tc.item.resume_value_handles.contains_key(&handle.expression);
        let scope = (is_value && !self.tc.performs_no_effects(&effects)).then(|| self.frame_depth.unwrap_or(depth));
        let entry = scope.map(|scope| self.tc.resume_place(handle.expression, scope));
        self.tc.bind_places(&places, entry.as_slice());
    }

    /// Resuming runs the body and branches of a handle again, so a resume which is a value refers
    /// to everything they capture. This is done before the item is walked so that whatever holds
    /// a resume refers to these places from the start.
    fn bind_resume_captures(&mut self) {
        let handles = mapvec(&self.tc.item.resume_value_handles, |(body, branches)| (*body, branches.clone()));
        for (body, branches) in handles {
            self.bind_new_resume_captures(body, &branches);
        }
    }

    /// Bind the resume of the handle with this body to each of its captures. Walking the handle
    /// may add captures for what it drops, so this runs again afterward. Rows are deduplicated, so
    /// binding a capture twice changes nothing.
    fn bind_new_resume_captures(&mut self, body: ExprId, branches: &[ExprId]) {
        if !self.checks_references() {
            return;
        }
        let Some((places, _)) = self.tc.resume_site(body) else { return };
        // What the body owns is no longer where it was declared, so a branch using it is already
        // a use of a moved value
        let (captures, owned) = self.tc.closure_captures(body);
        let body_captures: Vec<_> = captures.into_iter().filter(|name| !owned.contains(name)).collect();
        let branch_captures = mapvec(branches, |branch| self.tc.closure_captures(*branch).0);
        let branch_captures = branch_captures.into_iter().flatten();
        let branch_captures = branch_captures.filter(|name| !body_captures.contains(name) && !owned.contains(name));
        let branch_captures = branch_captures.map(|name| self.tc.local_place(name));

        // A suspended body may hold references into its captures, so it refers to them unstably.
        // A branch reads its captures afresh each time it runs.
        let body_captures = body_captures.iter().map(|name| {
            let entry = self.tc.local_place(*name);
            Type::project_place(&entry, &[PlaceSegment::Unstable], &self.tc.bindings, &TypeBindings::default())
        });
        let entries = body_captures.chain(branch_captures).collect::<Vec<_>>();
        if !entries.is_empty() {
            self.tc.bind_places(&places, &entries);
        }
    }

    /// Both the handled body and each branch are lambdas, so both go through walk_lambda, which
    /// records each branch's resume parameter in name_depths.
    fn walk_handle(&mut self, handle: &cst::Handle, expr: ExprId, depth: ScopeDepth) {
        self.bind_resume_places(handle, depth);
        // The body and branches run in place
        let (in_place_count, first_move) = (self.finished_in_place.len(), self.lambda_moves.len());
        let (mut body, body_completes) = self.walk_lambda(handle.expression, depth, LambdaKind::HandleBody);
        // A `move handle` body takes what it captures when it starts, before any branch runs
        self.record_move_captures(handle.expression, expr);
        // A branch which never resumes runs once the body unwinds to it, having moved whatever the
        // body may have moved by then
        let handled = self.handled_effect(handle);
        // A `move handle` body owns what it moves, so it drops that as any closure does
        let is_move = matches!(self.tc.resolved_expr(handle.expression).as_ref(), Expr::Lambda(body) if body.is_move);
        let body_moved = if is_move { Vec::new() } else { self.moved_before_branch(handled) };

        // A branch using resume as a value puts the body in a coroutine which resume owns, so
        // every resume of this handle which is not called has to be dropped. Otherwise each
        // resume is only a return address, which owns nothing.
        let uses = mapvec(&handle.cases, |(pattern, branch)| {
            let (resume_use, values) = self.tc.handler_branch_resume_use(pattern.resume_name, *branch);
            // Only an operation declared `once` gives its handlers resume as a value
            if self.owns() && self.tc.resume_kind(pattern.function) == cst::ResumeKind::Scoped {
                for value in values {
                    let operation = self.tc.current_extended_context()[pattern.function].last_name().to_string();
                    let location = value.locate(self.tc);
                    self.tc.compiler.accumulate(Diagnostic::ResumeUsedAsValue { operation, location });
                }
            }
            resume_use
        });
        let in_coroutine = uses.contains(&BranchResume::Value);
        for ((pattern, _), resume_use) in handle.cases.iter().zip(&uses) {
            if *resume_use == BranchResume::Value {
                self.tc.current_extended_context_mut().mark_resume_value(pattern.resume_name);
            }
            if !in_coroutine {
                self.never_dropped.insert(pattern.resume_name);
            }
        }

        let mut resuming_branch_completes = false;
        let mut ends = Vec::new();
        for ((pattern, branch), resume_use) in handle.cases.iter().zip(uses) {
            // Only allow moving variables into this branch if `resume` is never mentioned.
            // This notably keeps handlers like `try_or` working.
            let uses_resume = resume_use != BranchResume::Unused;
            let kind = LambdaKind::HandlerBranch { resume: pattern.resume_name, uses_resume };
            self.in_place_base = Some(self.moves.scope_count());
            if uses_resume {
                // The branch runs while the body is suspended, so anything the body moved is moved
                // here as well. The body completes within resume, which is where it drops
                // whatever another branch moved.
                let suspended = if is_move { body.clone() } else { self.suspended_body(&body, handled) };
                self.moves.reenter_scope(suspended);
                let (scope, completes) = self.walk_lambda(*branch, depth, kind);
                self.moves.pop_scope();
                self.moves.reenter_scope(body);
                self.moves.absorb_mutations(scope);
                body = self.moves.pop_scope();
                resuming_branch_completes |= completes;
            } else {
                let location = branch.locate(self.tc);
                self.moves.push_scope();
                self.count_body_moves(&body_moved, &location);
                let (scope, completes) = self.walk_lambda(*branch, depth, kind);
                self.moves.merge_branches_into_parent(vec![scope]);
                let state = self.moves.pop_scope();
                ends.extend(completes.then_some(state));
            }
        }
        let in_place = self.take_in_place(in_place_count);
        let moved = self.flag_lambda_moves(in_place, first_move, expr, Some((handle.expression, handled)));

        // A resume which is a value may run the body and branches later, or never
        let stops = resuming_branch_completes || in_coroutine;
        // Each place they may have moved is dropped by its flag wherever the handle may leave it owned
        let reached = ends.iter().chain(body_completes.then_some(&body));
        let flags = self.flags_after_handle(&moved, reached, stops);
        if !self.diverged {
            self.drop_on_abort_excluding(expr, moved, None, false);
        }
        if body_completes || resuming_branch_completes {
            ends.push(body);
        } else {
            self.moves.absorb_mutations(body);
        }
        for (place, _, flag, _) in &flags {
            ends.iter_mut().for_each(|end| end.set_flag(place, *flag));
        }
        self.moves.merge_branches_into_parent(ends);

        let location = expr.locate(self.tc);
        let flag_of = |place: &Place| flags.iter().find(|(other, ..)| other == place).and_then(|(_, _, flag, _)| *flag);
        if resuming_branch_completes {
            for (place, cond, _) in &body_moved {
                self.moves.record_move_by(place.clone(), location.clone(), *cond, flag_of(place));
            }
        }
        for (place, cond, flag, restored) in &flags {
            if in_coroutine || *restored {
                self.moves.record_move_by(place.clone(), location.clone(), *cond, *flag);
            }
        }

        if let Some(branches) = self.tc.item.resume_value_handles.get(&handle.expression).cloned() {
            self.bind_new_resume_captures(handle.expression, &branches);
        }
    }

    /// Each variable the given lambda captures by value
    fn captures_by_value(&mut self, lambda: ExprId) -> Vec<NameId> {
        self.tc.closure_captures(lambda).1.into_iter().collect()
    }

    /// Each variable the given lambda may capture by value, and whether it does
    fn captures_taken(&mut self, lambda: ExprId) -> Vec<(NameId, Cond)> {
        match self.owned_captures.get(&lambda) {
            Some(owned) => owned.clone(),
            None => mapvec(self.captures_by_value(lambda), |name| (name, Cond::TRUE)),
        }
    }

    /// The head of the effect the given handle handles
    fn handled_effect(&self, handle: &cst::Handle) -> Option<Origin> {
        let effect = self.tc.name_types.get(&handle.handler_name)?;
        self.tc.effect_heads(effect).into_iter().next().flatten()
    }

    /// Walk a lambda's body. Returns what it moved and mutated outside of itself along with
    /// whether control reaches the end of the body.
    fn walk_lambda(&mut self, lambda_expr: ExprId, depth: ScopeDepth, kind: LambdaKind) -> (MoveScope, bool) {
        // What the enclosing function has in flight is not this lambda's to drop
        let in_flight = std::mem::take(&mut self.in_flight);
        // The enclosing function's drops were only checked against its own effects
        let abort_drops = std::mem::take(&mut self.abort_drops);
        let outer_scope = self.enter_scope_of(lambda_expr);
        self.lambdas.push(lambda_expr);
        let (context, resume) = match kind {
            LambdaKind::Closure => (Some(RepeatedContext::Closure), None),
            LambdaKind::HandleBody => (None, None),
            LambdaKind::HandlerBranch { resume, uses_resume } => {
                (uses_resume.then_some(RepeatedContext::HandlerBranch), Some(resume))
            },
        };
        let Expr::Lambda(lambda) = self.tc.resolved_expr(lambda_expr).into_owned() else {
            unreachable!("walk_lambda called on a non-lambda expr")
        };
        let is_loop_part = lambda.is_loop_part();
        let first_move = self.lambda_moves.len();
        let context = match lambda.kind {
            cst::LambdaKind::ForBody => Some(RepeatedContext::ForLoop),
            cst::LambdaKind::WhileCondition | cst::LambdaKind::WhileBody => Some(RepeatedContext::WhileLoop),
            cst::LambdaKind::Function | cst::LambdaKind::Handle => context,
        };

        let body_depth = depth.deeper();
        let runs_in_place = kind != LambdaKind::Closure;
        self.enter_drop_scope(DropScopeKind::Function);
        self.mark_dropped_parameter(lambda_expr, &lambda.parameters);
        for parameter in &lambda.parameters {
            self.record_name_depths_in_pattern(parameter.pattern, body_depth, Cond::TRUE);
        }
        // A `move handle` body runs once and owns what it captures, so it drops each capture
        // wherever it leaves, including when it unwinds.
        if kind == LambdaKind::HandleBody {
            for name in self.captures_by_value(lambda_expr) {
                self.own_binding(name, Cond::TRUE);
            }
        }

        // A return in a loop or handle still leaves the enclosing function
        let old_function_depth = self.function_depth;
        if !lambda.returns_from_enclosing_function() {
            self.function_depth = Some(body_depth);
        }
        let old_frame_depth = self.frame_depth;
        if !is_loop_part {
            self.frame_depth = Some(body_depth);
        }
        let in_place_base = self.in_place_base.take().unwrap_or(self.moves.scope_count());
        self.enter_body();
        self.enter_in_place(runs_in_place || is_loop_part, in_place_base);
        if !runs_in_place {
            let move_scopes = self.moves.scope_count() - 1;
            self.loop_parts.push(is_loop_part.then(|| LoopState { move_scopes, jumps: Vec::new() }));
        }
        let is_closure = kind == LambdaKind::Closure && !self.tc.is_impl_method(lambda_expr);
        let tracked = is_closure && !is_loop_part;
        self.enter_closure(tracked, body_depth);
        if is_closure && self.owns() {
            self.infer_called_once(&lambda);
        }
        if let Some(resume) = resume {
            let mut tail_resumes = Vec::new();
            self.collect_tail_resumes(lambda.body, resume, &mut tail_resumes);
            self.tail_resumes.extend(tail_resumes);
        }
        let diverged = self.diverged;
        self.walk_and_check_escapes(lambda.body, body_depth, Use::MOVE);
        self.check_parameter_places(&lambda.parameters, body_depth);
        if is_loop_part && !self.diverged {
            self.drop_reassigned_since(self.moves.scope_count() - 1, DropSlot::After(lambda.body));
        }
        self.exit_drop_scope(lambda.body);
        if !runs_in_place && let Some(Some(part)) = self.loop_parts.pop() {
            // The branch a jump leaves never reaches its end, so merge its state in here
            for jump in part.jumps {
                self.moves.merge_jump(jump);
            }
        }
        let completes = !std::mem::replace(&mut self.diverged, diverged);
        self.function_depth = old_function_depth;
        self.frame_depth = old_frame_depth;
        let body = self.finish_body(body_depth, context);
        self.exit_in_place(lambda_expr, body_depth);
        let exits = self.exit_closure(lambda_expr, &lambda, &body, is_closure, completes);
        self.lambdas.pop();
        self.scope = outer_scope;
        self.in_flight = in_flight;
        self.abort_drops = abort_drops;

        // A closure and a `move handle` body move their own captures rather than what the function owns
        if !(runs_in_place || is_loop_part) || (lambda.is_move && kind == LambdaKind::HandleBody) {
            self.lambda_moves.truncate(first_move);
        }
        if is_closure {
            self.record_move_captures(lambda_expr, lambda_expr);
            // Moves in a loop were already reported by `finish_body`
            if tracked && !lambda.is_move {
                self.check_moves_out_of_reference_captures(lambda_expr, &body, body_depth, &exits);
            }
        }
        (body, completes)
    }

    /// Collect each call of `resume` in tail position of `expr`
    fn collect_tail_resumes(&self, expr: ExprId, resume: NameId, calls: &mut Vec<ExprId>) {
        match self.tc.resolved_expr(expr).as_ref() {
            Expr::Sequence(items) => {
                if let Some(last) = items.last() {
                    self.collect_tail_resumes(last.expr, resume, calls);
                }
            },
            Expr::If(if_) => {
                self.collect_tail_resumes(if_.then, resume, calls);
                if let Some(else_) = if_.else_ {
                    self.collect_tail_resumes(else_, resume, calls);
                }
            },
            Expr::Match(match_) => {
                for (_, branch) in &match_.cases {
                    self.collect_tail_resumes(*branch, resume, calls);
                }
            },
            Expr::Chain(chain) => {
                self.collect_tail_resumes(chain.body, resume, calls);
                self.collect_tail_resumes(chain.else_, resume, calls);
            },
            Expr::Call(call) => {
                if self.tc.local_variable(call.function) == Some(resume) {
                    calls.push(expr);
                }
            },
            _ => (),
        }
    }
}

/// True if every entry of the canonical row `row` is in `target`, as when `row` flowed into it
fn is_subrow(row: &[Type], target: &[Type]) -> bool {
    row.iter().all(|entry| target.contains(entry))
}

/// The first use of each holder of unstable references in a body, and those references
type Uses = FxHashMap<Place, (Location, Vec<PlaceEntry>)>;

/// An entry of `a` overlapping one of `b`
fn overlapping<'a>(a: &'a [PlaceEntry], b: &[PlaceEntry]) -> Option<&'a PlaceEntry> {
    a.iter().find(|a| b.iter().any(|b| a.overlaps(b)))
}
