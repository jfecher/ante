//! Inserts a call to `Drop.drop` for each value still owned when it goes out of scope.
//!
//! This is done as part of the borrow-checking pass since only that pass knows which places are
//! still owned at each exit of a scope. Each drop is an ordinary call using the `Drop` dictionary
//! the compiler provides for the type of the value. Drops are recorded in
//! [Drops](super::fresh_expr::Drops) for the Mir builder to emit.
//!
//! - A binding is dropped at the end of its scope, in reverse declaration order, and at each
//!   `return`, `break`, or `continue` that leaves its scope.
//! - When a function unwinds, each function it unwinds through runs its [DropSlot::OnAbort] drops
//!   for what it still owns. A return within a loop or handle unwinds to the [cst::ReturnPoint] of
//!   that loop or handle the same way, which then returns.
//! - A `drop` performs no effects, so a function never unwinds from one.
//! - A loop condition or body, or the body or a branch of a handle, runs in place and may move what
//!   the code around it owns. Whether it did by the time its call or handle unwinds is only known
//!   at runtime, so each such place is given a flag, see [BorrowChecker::flag_lambda_moves].
//!   Moving the place clears its flag and assigning it sets the flag again.
//! - What the body or a branch of a handle may have moved counts as moved once the handle is done,
//!   but stays with its owner, which drops it wherever it would otherwise if the flag is still set.
//! - A place moved in only some branches of an `if` or `match` is dropped at the end of the others.
//! - If a place is partially moved, each field it still owns is dropped instead.
//! - The parameter of a `Drop` impl's `drop` is always dropped field by field.
//! - Assigning to a place drops its old value.
//! - A value that is never bound, such as the result of a statement or the operand of a
//!   reference, is dropped at the end of the statement it is evaluated in.
//! - Functions are dropped by dropping their environment. A `move` closure that moves any of
//!   its captures is a `once fn` instead.
//!   Calling it moves the closure into its body, which then drops its remaining captures as it
//!   would its parameters.

use crate::{
    diagnostics::{Diagnostic, Location},
    iterator_extensions::mapvec,
    name_resolution::Origin,
    parser::{
        cst::{self, Expr, PlaceSegment},
        ids::{ExprId, NameId, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        Locateable, TRUSTED_DEREF, TypeChecker,
        affine::{MoveFlag, MoveScope, prelude_trait},
        borrows::BorrowChecker,
        errors::TypeErrorKind,
        fresh_expr::{BuiltinDictionary, DropSlot},
        implicits::ScopeId,
        ownership::{Batch, Cond, DropKind, FlagUpdate},
        places::{Place, PlaceRoot, ScopeDepth},
        type_body::TypeBody,
        types::Type,
    },
};
use rustc_hash::FxHashSet;

/// A union variant as a tuple of (its name within the union's item, its name, its fields)
type Variant = (NameId, cst::Name, Vec<(cst::Name, Type)>);

/// A value we're inserting a drop for
#[derive(Clone)]
pub(super) struct Dropped {
    typ: Type,
    location: Location,
    /// The scope whose implicits decide whether it is `Copy`
    scope: ScopeId,
}

/// Why a place is dropped
#[derive(Clone)]
pub(super) enum DropCause {
    ScopeEnd,
    /// The place's value was moved into an expression which unwinds before using it. The place
    /// counts as moved, but its value is still to be dropped.
    InFlight,
    /// The place is assigned to at this location
    AssignedOver(Location),
}

/// The kind of expression a [DropScope] is for. This determines which jumps leave the scope.
#[derive(Copy, Clone, PartialEq, Eq)]
pub(super) enum DropScopeKind {
    Function,
    Block,
    /// A single statement in a block. It owns the temporaries evaluated within it but never any bindings.
    Statement,
}

/// Each binding that owns its value within a lexical scope, in declaration order
pub(super) struct DropScope {
    kind: DropScopeKind,
    owned: Vec<NameId>,
}

/// State for a [cst::Chain] whose body we're currently walking
pub(super) struct ChainState {
    /// The number of drop scopes and move scopes enclosing the chain. Any scopes past these are
    /// left by an [Expr::Fallthrough].
    pub(super) drop_scopes: usize,
    pub(super) move_scopes: usize,

    /// Each [Expr::Fallthrough] reached so far, along with what the chain had moved at that point
    pub(super) fallthroughs: Vec<(MoveScope, ExprId)>,
}

/// State for a closure whose body we're currently walking. A closure which owns captures becomes
/// a `once fn` if its body moves any of them. Calling it then moves the closure into its body,
/// which drops any captures it didn't move.
pub(super) struct ClosureState {
    /// Each mutable variable declared outside of the closure which it assigns
    assigned: Vec<NameId>,

    /// Each variable whose value the closure uses, rather than only referring to the variable
    used: FxHashSet<NameId>,

    /// The number of move scopes enclosing the closure's body
    move_scopes: usize,

    body_depth: ScopeDepth,

    /// Each way out of the body reached so far other than its end, along with what the body had
    /// moved at that point out of what was declared outside of it. These are each return and each
    /// call or handle the body may unwind from. A return within a loop or handle leaves by
    /// unwinding from that loop or handle.
    exits: Vec<(MoveScope, DropSlot)>,
}

/// A loop condition or body, or the body or a branch of a handle, being walked. These run in place.
pub(super) struct InPlaceState {
    /// The index of the first move scope the lambda's unwind sites are relative to
    move_scopes: usize,

    /// Each place the lambda may unwind from reached so far
    sites: Vec<UnwindSite>,
}

/// An in-place lambda whose body was just walked
pub(super) struct InPlaceLambda {
    lambda: ExprId,
    body_depth: ScopeDepth,
    sites: Vec<UnwindSite>,
}

/// What the lambdas of a call or handle did while they ran in place
#[derive(Default)]
pub(super) struct LambdaMoves {
    /// Each place owned by the code around them which they may have moved
    moved: Vec<MovedPlace>,
    /// Each place they may unwind from, past the call or handle
    sites: Vec<UnwindSite>,
    /// True for a call, which may unwind without any of them doing so
    unwinds_itself: bool,
}

/// A place the lambdas of a call or handle may have moved
pub(super) struct MovedPlace {
    place: Place,
    /// Whether any of them moves it
    cond: Cond,
    /// True if it was moved before them and one assigns it again
    restored: bool,
    /// The runtime flag for whether one did. None while nothing is dropped.
    flag: Option<NameId>,
    /// Whether it may still be owned where the call or handle unwinds
    owned: Cond,
    /// Whether it may still be owned where the body of the handle stops for a branch
    stopped: Cond,
}

/// A move or assignment made while a lambda may be running in place
pub(super) struct LambdaMove {
    place: Place,
    /// Where it is made, within the given lambda if any
    slot: DropSlot,
    lambda: Option<ExprId>,
    cond: Cond,
    /// Clear for a move, Set for an assignment
    update: FlagUpdate,
}

/// A place an in-place lambda may unwind from
pub(super) struct UnwindSite {
    /// The drops run when unwinding from here
    slot: DropSlot,
    /// What was moved by then, since the in-place lambda holding the site started. This includes
    /// any scope the lambda's walk was started in, such as the moves a handle branch starts with.
    moves: MoveScope,
    /// Each place among these which a lambda of the call or handle at the site may have moved
    flagged: Vec<Place>,
    /// True if the site may unwind before any of its lambdas does
    unwinds_itself: bool,
    /// Each place a lambda of the call or handle at the site may unwind from, past the site
    inner: Vec<UnwindSite>,
    /// The head of each effect which may unwind from here, if known
    effects: Option<Vec<Origin>>,
    /// True for a break or continue, which only unwinds to its loop
    loop_jump: bool,
}

/// The site as seen from around a handle of the effect, if it may unwind past that handle
fn leaving_handle(mut site: UnwindSite, handled: Option<Origin>) -> Option<UnwindSite> {
    if !site_targets(&site, handled).1 {
        return None;
    }
    if let (Some(effects), Some(handled)) = (&mut site.effects, handled) {
        effects.retain(|effect| *effect != handled);
    }
    site.inner = site.inner.into_iter().filter_map(|site| leaving_handle(site, handled)).collect();
    Some(site)
}

/// Whether unwinding from the given site may reach a branch of a handle of the handled effect, and
/// whether it may unwind past the handle
fn site_targets(site: &UnwindSite, handled: Option<Origin>) -> (bool, bool) {
    match (&site.slot, &site.effects, handled) {
        (DropSlot::BeforeJump(_), ..) => (false, true),
        _ if site.loop_jump => (false, true),
        // A call to a function performing no effects may still unwind if it holds a resume or
        // a return point
        (_, Some(effects), Some(handled)) => {
            (effects.contains(&handled), effects.is_empty() || effects.iter().any(|effect| *effect != handled))
        },
        _ => (true, true),
    }
}

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    /// True if performing the effect row may unwind, given the effects it has so far
    pub(super) fn row_may_unwind(&self, row: &Type) -> bool {
        let is_pure = |id| self.deferred_effect_defaults.contains(&id);
        row.row_may_unwind(&self.bindings, self.compiler, &is_pure)
    }

    /// Returns the Prelude's `Drop` trait and its number of generics, caching them after the first call
    pub(super) fn drop_trait(&mut self) -> (TopLevelName, usize) {
        let compiler = self.compiler;
        *self.drop_trait.get_or_insert_with(|| prelude_trait(compiler, "Drop", 1))
    }

    /// True if `lambda` is the method of the `Drop` impl being checked
    pub(super) fn is_drop_impl_method(&mut self, lambda: ExprId) -> bool {
        let (drop_name, _) = self.drop_trait();
        self.is_impl_method(lambda)
            && self.current_impl.as_ref().is_some_and(|(_, trait_)| trait_.type_name() == drop_name)
    }

    /// The `Drop` dictionary the compiler provides for `typ`, which has no impl data
    fn drop_dictionary(&mut self, typ: Type, location: Location) -> ExprId {
        let drop = self.drop_trait();
        let target = self.trait_type(drop, typ).with_arg(drop.1 - 1, Type::UNIT).expect("`Drop` takes its impl last");
        let dictionary = self.push_expr(Expr::Literal(cst::Literal::Unit), target, location);
        self.current_extended_context_mut().insert_builtin_dictionary(dictionary, BuiltinDictionary::Drop);
        dictionary
    }

    /// Build a call to `Drop.drop` with `value` and its `Drop` dictionary, typed as it is built
    fn dictionary_drop_call(&mut self, value: ExprId, dictionary: ExprId, location: Location) -> ExprId {
        let function = self.prelude_variable("drop", Type::ERROR, location.clone());
        let Expr::Variable(path) = self.current_extended_context()[function] else { unreachable!() };
        let Some(Origin::TraitMember(member)) = self.path_origin(path) else {
            unreachable!("`drop` is a trait member")
        };
        let Type::Function(method) = self.infer_path(path, &Type::ERROR) else { unreachable!("`drop` is a method") };

        let mut method = method.as_ref().clone();
        let dictionary_type = method.parameters.pop().expect("a trait method takes its dictionary").typ;
        let (dictionary_actual, value_type) = (self.expr_types[&dictionary].clone(), self.expr_types[&value].clone());
        self.unify(&dictionary_type, &dictionary_actual, TypeErrorKind::General, location.clone());
        self.unify(&method.parameters[0].typ, &value_type, TypeErrorKind::General, location.clone());

        let return_type = method.return_type.clone();
        self.trait_member_access(function, dictionary, path, member.index, Type::Function(Shared::new(method)));
        let call = self.call_expr(function, value, location);
        self.expr_types.insert(call, return_type);
        call
    }

    /// The name given to the value of `expr` for its drop, if any
    pub(super) fn temporary(&self, expr: ExprId) -> Option<NameId> {
        let named = self.current_extended_context().drops().temporary(expr);
        named.or_else(|| self.item.possible_temporaries.get(&expr).copied())
    }

    /// True if `typ` holds the environment of a lambda which hasn't decided it yet
    pub(super) fn mentions_undecided_environment(&self, typ: &Type) -> bool {
        !self.undecided_environments.is_empty()
            && typ.has_unbound_type_variables_besides(&self.bindings, &|id| !self.is_undecided_environment(id))
    }

    /// Create a call to `function` with `argument`. The call still needs to be type checked.
    pub(super) fn call_expr(&mut self, function: ExprId, argument: ExprId, location: Location) -> ExprId {
        let call = cst::Call { function, arguments: vec![cst::Argument::explicit(argument)] };
        self.push_expr(Expr::Call(call), Type::ERROR, location)
    }

    /// The place as read from the name bound to it, if it is within a variant and so has no path of its own
    fn readable_place(&self, place: &Place) -> Place {
        if !place.is_within_variant() {
            return place.clone();
        }
        let first = |name: &NameId| self.first_binding(*name) == *name;
        let bound = self.item.binding_places.iter().filter(|(name, bound)| place.is_within(bound) && first(name));
        let innermost = bound.max_by_key(|(name, bound)| (bound.segments.len(), std::cmp::Reverse(**name)));
        let read = innermost.and_then(|(name, bound)| place.rebased(bound, &Place::variable(*name)));
        read.unwrap_or_else(|| place.clone())
    }

    /// The type of the value held at `place`
    fn place_type(&mut self, place: &Place) -> Option<Type> {
        let place = &self.readable_place(place);
        let PlaceRoot::Variable(root) = place.root else { return None };
        let mut typ = self.name_types.get(&root)?.clone();
        for segment in &place.segments {
            let PlaceSegment::Field(field) = segment else { return None };
            typ = self.get_field_types(&typ, None).remove(field)?.0;
        }
        Some(typ)
    }

    /// Create an expression reading `place`. Its member accesses still need to be type checked.
    fn place_expr(&mut self, place: &Place, location: &Location) -> Option<ExprId> {
        let place = &self.readable_place(place);
        let PlaceRoot::Variable(root) = place.root else { return None };
        let typ = self.name_types.get(&root)?.clone();
        let name = self.current_extended_context()[root].clone();
        let path = self.push_path(cst::Path::ident(name, location.clone()), typ.clone(), location.clone());
        self.current_extended_context_mut().insert_path_origin(path, Origin::Local(root));

        let mut expr = self.push_expr(Expr::Variable(path), typ, location.clone());
        for segment in &place.segments {
            let PlaceSegment::Field(field) = segment else { return None };
            let member = self.push_name(field.clone(), location.clone());
            let access = Expr::MemberAccess(cst::MemberAccess { object: expr, member });
            expr = self.push_expr(access, Type::ERROR, location.clone());
        }
        Some(expr)
    }

    /// Create the flag for a place which a lambda running in place may move
    pub(super) fn new_move_flag(&mut self, location: Location) -> NameId {
        let (_, flag) = self.fresh_variable("owned", Type::BOOL, location);
        self.name_types.insert(flag, Type::BOOL);
        self.current_extended_context_mut().mark_mutable_name(flag);
        flag
    }

    /// `var flag = false`
    pub(super) fn declare_flag(&mut self, flag: NameId) -> ExprId {
        let location = flag.locate(self);
        let pattern = self.push_pattern(cst::Pattern::Variable(flag), location.clone());
        self.pattern_types.insert(pattern, Type::BOOL);
        let rhs = self.push_expr(Expr::Literal(cst::Literal::Bool(false)), Type::BOOL, location.clone());
        let definition = cst::Definition::new(false, true, pattern, rhs);
        self.push_expr(Expr::Definition(definition), Type::UNIT, location)
    }

    fn flag_expr(&mut self, flag: NameId) -> ExprId {
        let location = flag.locate(self);
        self.place_expr(&Place::variable(flag), &location).expect("a flag is a variable")
    }

    /// `flag := value`
    pub(super) fn assign_flag(&mut self, flag: NameId, value: bool) -> ExprId {
        let location = flag.locate(self);
        let lhs = self.flag_expr(flag);
        let rhs = self.push_expr(Expr::Literal(cst::Literal::Bool(value)), Type::BOOL, location.clone());
        self.push_expr(Expr::Assignment(cst::Assignment { lhs, rhs, op: None }), Type::UNIT, location)
    }

    /// `if flag then (statements)`
    fn if_flag(&mut self, flag: NameId, statements: Vec<ExprId>) -> ExprId {
        let location = flag.locate(self);
        let condition = self.flag_expr(flag);
        let statements = mapvec(statements, |expr| cst::SequenceItem { comments: Vec::new(), expr });
        let then = self.push_expr(Expr::Sequence(statements), Type::UNIT, location.clone());
        self.push_expr(Expr::If(cst::If { condition, then, else_: None }), Type::UNIT, location)
    }

    /// Create a call reading the value of `reference` in place. The call still needs to be type checked.
    fn trusted_deref_call(&mut self, reference: ExprId, location: &Location) -> ExprId {
        let function = self.private_prelude_variable(TRUSTED_DEREF, Type::ERROR, location.clone());
        self.call_expr(function, reference, location.clone())
    }
}

impl<'a, 'local, 'inner> BorrowChecker<'a, 'local, 'inner> {
    pub(super) fn enter_drop_scope(&mut self, kind: DropScopeKind) {
        self.drop_scopes.push(DropScope { kind, owned: Vec::new() });
    }

    /// Leave the innermost scope, dropping anything it still owns after `body` is evaluated
    pub(super) fn exit_drop_scope(&mut self, body: ExprId) {
        let scope = self.drop_scopes.pop().expect("exit_drop_scope called without a scope");
        self.check_temporaries_outlived(&scope);
        // A diverging body never reaches its end, so there's nothing to drop here. Any jumps out
        // of it already drop what they leave.
        if self.diverged {
            return;
        }
        let mut drops = Batch::at(DropSlot::After(body));
        self.drop_owned(&scope, &mut drops);
        self.record_batch(drops);
    }

    /// Record `drops` to be run at `slot`, which is within the given lambda if any
    pub(super) fn record_drops(&mut self, slot: DropSlot, lambda: Option<ExprId>, drops: Vec<ExprId>) {
        if let Some(lambda) = lambda.filter(|_| !drops.is_empty()) {
            self.tc.item.lambda_drops.entry(lambda).or_default().extend(&drops);
        }
        self.tc.current_extended_context_mut().drops_mut().push(slot, drops);
    }

    /// The innermost lambda the expression of `slot` is within
    pub(super) fn slot_lambda(&self, slot: DropSlot) -> Option<ExprId> {
        self.enclosing_lambda.get(&slot.expr()).copied()
    }

    /// Record that `name` owns its value until the end of the innermost scope if `owns` holds
    pub(super) fn own_binding(&mut self, name: NameId, owns: Cond) {
        // Names bound within an alias pattern are part of the alias, which owns the whole value
        if owns.is_false() || self.tc.binding_place(name) != Place::variable(name) {
            return;
        }
        if let Some(typ) = self.tc.name_types.get(&name).cloned()
            && self.not_copy(&typ, self.name_scope(name), name).is_false()
        {
            return;
        }
        if !owns.is_true() {
            self.binding_guards.insert(name, owns);
        }
        if let Some(scope) = self.block_scope() {
            scope.owned.push(name);
        }
    }

    /// Returns the innermost block scope, skipping over statement scopes
    fn block_scope(&mut self) -> Option<&mut DropScope> {
        self.drop_scopes.iter_mut().rev().find(|scope| scope.kind != DropScopeKind::Statement)
    }

    /// The value of `expr` is used in place rather than moved, so give it a name so that it can
    /// be dropped at the end of its statement. Does nothing if its type is `Copy`.
    pub(super) fn own_temporary(&mut self, expr: ExprId) {
        self.own_temporary_if(expr, Cond::TRUE);
    }

    /// [Self::own_temporary] for a value which is only used in place if `in_place` holds
    pub(super) fn own_temporary_if(&mut self, expr: ExprId, in_place: Cond) {
        let Some(typ) = self.tc.expr_types.get(&expr).cloned() else { return };
        if in_place.is_false() || self.drop_scopes.is_empty() || self.tc.diverges(&typ) {
            return;
        }
        let moved = self.not_copy(&typ, self.scope, expr);
        let owned = self.decisions.and(in_place, moved);
        if owned.is_false() {
            return;
        }
        // Each temporary was already named along with its drops
        let name = match self.owns() {
            true => self.name_temporary_if(expr, "temporary", typ, owned),
            false => match self.tc.current_extended_context().drops().temporary(expr) {
                Some(name) => name,
                None => return,
            },
        };
        self.drop_scopes.last_mut().expect("checked to be within a scope above").owned.push(name);
    }

    /// If `expr` is a temporary owned by the innermost statement, give ownership of it to the
    /// enclosing block instead
    pub(super) fn extend_temporary(&mut self, expr: ExprId) {
        let Some(name) = self.tc.temporary(expr) else { return };
        let Some(statement) = self.drop_scopes.last_mut() else { return };
        let Some(index) = statement.owned.iter().position(|owned| *owned == name) else { return };
        statement.owned.remove(index);
        self.block_scope().expect("a statement is always within a block").owned.push(name);
    }

    /// Returns the name `expr`'s value is bound to so that drops can refer to it, creating one if needed
    fn name_temporary(&mut self, expr: ExprId, prefix: &str, typ: Type) -> NameId {
        self.name_temporary_if(expr, prefix, typ, Cond::TRUE)
    }

    /// [Self::name_temporary] for a value which is only dropped by that name if `owned` holds
    fn name_temporary_if(&mut self, expr: ExprId, prefix: &str, typ: Type, owned: Cond) -> NameId {
        if let Some(name) = self.tc.temporary(expr) {
            return name;
        }
        let (_, name) = self.tc.fresh_variable(prefix, typ.clone(), expr.locate(self.tc));
        self.tc.name_types.insert(name, typ);
        if owned.is_true() {
            self.tc.current_extended_context_mut().drops_mut().name_temporary(expr, name);
        } else {
            self.tc.item.possible_temporaries.insert(expr, name);
            self.tc.item.possible_temporary_names.insert(name);
            self.binding_guards.insert(name, owned);
            self.record_temporary(expr, name, owned);
        }
        name
    }

    /// Report any binding still holding a reference to a temporary of `scope` since those
    /// temporaries are about to be dropped
    fn check_temporaries_outlived(&mut self, scope: &DropScope) {
        if !self.checks_references() {
            return;
        }
        let drops = self.tc.current_extended_context().drops();
        let temporaries: Vec<ExprId> = scope.owned.iter().filter_map(|name| drops.temporary_expr(*name)).collect();
        if temporaries.is_empty() {
            return;
        }
        let temporary_of = |place: Place| match place.root {
            PlaceRoot::Anonymous(expr, _) if temporaries.contains(&expr) => Some((place, expr)),
            _ => None,
        };
        // References returned by the item itself are reported at the return instead
        let bindings = self.place_bindings.iter().filter(|name| !self.item_names.contains(name));
        let dangling: Vec<_> =
            bindings.flat_map(|name| self.places_of_binding(*name)).filter_map(temporary_of).collect();
        for (place, expr) in dangling {
            self.report_escape(place, expr, None);
        }
    }

    /// Mark the parameter of a `Drop` impl's `drop` to be taken apart rather than dropped.
    /// Otherwise dropping it would call `drop` again.
    pub(super) fn mark_dropped_parameter(&mut self, lambda: ExprId, parameters: &[cst::Parameter]) {
        if self.tc.is_drop_impl_method(lambda) {
            for parameter in parameters {
                if let Some(name) = self.tc.definition_name(parameter.pattern) {
                    self.taken_apart.insert(name);
                }
            }
        }
    }

    /// Returns the index of the innermost function scope being walked
    fn function_scope(&self) -> Option<usize> {
        self.drop_scopes.iter().rposition(|scope| scope.kind == DropScopeKind::Function)
    }

    /// Drop everything still owned by each scope of the function being returned from. These drops
    /// are run before the `return` at `jump`.
    pub(super) fn drop_before_return(&mut self, jump: ExprId) {
        let Some(outermost) = self.function_scope() else { return };
        // Whatever the `return` is an operand of never gets its other operands
        let mut drops = Batch::at(DropSlot::BeforeJump(jump));
        self.drop_all_in_flight(&mut drops);
        self.drop_scopes(outermost, &mut drops);
        self.record_batch(drops);
    }

    /// Request a drop of everything in flight, last evaluated first
    fn drop_all_in_flight(&mut self, drops: &mut Batch) {
        let in_flight = std::mem::take(&mut self.in_flight);
        for expr in in_flight.iter().rev() {
            self.drop_in_flight(*expr, drops);
        }
        self.in_flight = in_flight;
    }

    /// Drop what each scope from index `outermost` onward still owns at `slot`, which leaves all
    /// of these scopes
    fn drop_scopes_before(&mut self, slot: DropSlot, outermost: usize) {
        let mut drops = Batch::at(slot);
        self.drop_scopes(outermost, &mut drops);
        self.record_batch(drops);
    }

    /// Request a drop of what each scope from index `outermost` onward still owns, innermost first
    fn drop_scopes(&mut self, outermost: usize, drops: &mut Batch) {
        if !self.owns() {
            return;
        }
        let scopes = self.drop_scopes.split_off(outermost);
        for scope in scopes.iter().rev() {
            self.drop_owned(scope, drops);
        }
        self.drop_scopes.extend(scopes);
    }

    /// Called when a condition of the innermost chain fails. Drops what the chain owns before its
    /// `else` runs, and remembers what it had moved so the `else` can be walked with that state.
    pub(super) fn fall_through(&mut self, fallthrough: ExprId) {
        let Some(chain) = self.chains.last() else { return };
        let (drop_scopes, move_scopes) = (chain.drop_scopes, chain.move_scopes);
        self.drop_scopes_before(DropSlot::BeforeJump(fallthrough), drop_scopes);
        let moves = self.moves.state_since(move_scopes);
        self.chains.last_mut().expect("checked above").fallthroughs.push((moves, fallthrough));
    }

    /// A handler branch that calls `resume` in tail position has nothing left to do afterward but
    /// drop what it still owns. We run those drops before `call` instead so that the call is still
    /// the last thing the branch does. Otherwise each handled effect would keep a frame of the
    /// handler alive. What we drop here counts as moved from then on, so any other way out of the
    /// branch drops it the same as anything moved in only some branches.
    ///
    /// The resumed value is evaluated before the drops, so it may not refer to anything the branch owns.
    pub(super) fn drop_before_tail_resume(&mut self, call_expr: ExprId, call: &cst::Call) {
        let Some(boundary) = self.frame_depth else { return };
        for argument in &call.arguments {
            self.check_escapes(argument.expr, boundary);
        }

        let Some(outermost) = self.function_scope() else { return };
        self.drop_scopes_before(DropSlot::BeforeCall(call_expr), outermost);
        let location = call_expr.locate(self.tc);
        for name in self.drop_scopes[outermost..].iter().flat_map(|scope| &scope.owned) {
            self.moves.record_move(Place::variable(*name), location.clone(), Cond::TRUE);
        }
    }

    /// Calls [Self::drop_on_abort] for a call of the given callee if the call may unwind. The Mir
    /// builder checks for unwinding under the same condition.
    pub(super) fn drop_on_abort_if_may_unwind(&mut self, callee: ExprId, site: ExprId) {
        if self.call_may_unwind(callee) {
            self.await_unwinding(callee, site);
            self.drop_on_abort(site, None, false);
        }
    }

    /// Leave what a call of the callee drops when it unwinds until it is known to unwind
    pub(super) fn await_unwinding(&mut self, callee: ExprId, site: ExprId) {
        if let Some(function) = self.tc.expr_function_type(callee)
            && !self.tc.row_may_unwind(&function.effects)
        {
            self.decisions.unwind_rows.insert(DropSlot::OnAbort(site), function.effects.clone());
        }
    }

    /// Drop everything the function being walked still owns at the given call or handle expression,
    /// for when that expression unwinds. It unwinds when a handler case reached from it exits, so
    /// the function never continues past it. These drops only run in that case. The effects and
    /// loop_jump arguments are as in [UnwindSite].
    pub(super) fn drop_on_abort(&mut self, site: ExprId, effects: Option<Vec<Origin>>, loop_jump: bool) {
        self.drop_on_abort_after(site, LambdaMoves::default(), effects, loop_jump);
    }

    /// [Self::drop_on_abort] for a call or handle whose in-place lambdas may have moved the given places
    pub(super) fn drop_on_abort_excluding(
        &mut self, site: ExprId, lambdas: LambdaMoves, effects: Option<Vec<Origin>>, loop_jump: bool,
    ) {
        let location = site.locate(self.tc);
        self.moves.push_scope();
        self.count_as_moved(&lambdas, &location);
        self.drop_on_abort_after(site, lambdas, effects, loop_jump);
        self.moves.pop_scope();
    }

    /// [Self::drop_on_abort] once the lambdas of the call or handle did what `lambdas` says
    fn drop_on_abort_after(
        &mut self, site: ExprId, lambdas: LambdaMoves, effects: Option<Vec<Origin>>, loop_jump: bool,
    ) {
        let Some(outermost) = self.function_scope() else { return };
        let slot = DropSlot::OnAbort(site);
        let mut drops = Batch::at(slot);
        self.drop_all_in_flight(&mut drops);
        self.drop_scopes(outermost, &mut drops);
        self.record_batch(drops);
        self.record_unwind_site(slot, lambdas, effects, loop_jump);
        self.leave_closure(slot);
    }

    /// Remember that the place is moved where `expr` is evaluated, if `cond` holds
    pub(super) fn log_move(&mut self, place: &Place, expr: ExprId, cond: Cond) {
        if cond.is_false() || self.diverged {
            return;
        }
        let slot = DropSlot::Before(expr);
        let lambda = self.slot_lambda(slot);
        self.lambda_moves.push(LambdaMove { place: place.clone(), slot, lambda, cond, update: FlagUpdate::Clear });
    }

    /// Remember that the place holds a value again once the assignment `expr` is evaluated
    pub(super) fn log_assignment(&mut self, place: &Place, expr: ExprId) {
        if self.diverged {
            return;
        }
        let slot = DropSlot::After(expr);
        let lambda = self.slot_lambda(slot);
        let (place, cond) = (place.clone(), Cond::TRUE);
        self.lambda_moves.push(LambdaMove { place, slot, lambda, cond, update: FlagUpdate::Set });
    }

    /// The flag of `place`, which the function owning the place declares once it is reached
    fn move_flag(&mut self, place: &Place, location: &Location) -> NameId {
        if let Some(flag) = self.move_flags.get(place) {
            return *flag;
        }
        let flag = self.tc.new_move_flag(location.clone());
        self.move_flags.insert(place.clone(), flag);
        flag
    }

    /// True if `place` is within a variable bound outside of the scope at `depth`
    fn is_outer_variable(&self, place: &Place, depth: ScopeDepth) -> bool {
        matches!(place.root, PlaceRoot::Variable(_)) && self.atom_depth(place).is_some_and(|bound| bound < depth)
    }

    /// True if the function being walked drops the given place when it unwinds
    fn frame_owns(&self, place: &Place) -> bool {
        let PlaceRoot::Variable(root) = place.root else { return false };
        let scopes = self.function_scope().map_or(&[][..], |outermost| &self.drop_scopes[outermost..]);
        if scopes.iter().any(|scope| scope.owned.contains(&root)) {
            return true;
        }
        // A closure owns each capture its body moves
        let Some(Some(closure)) = self.closures.last() else { return false };
        self.atom_depth(place).is_some_and(|depth| depth < closure.body_depth)
    }

    /// Decide the flag of each place a lambda run in place at `site` may have moved
    pub(super) fn flag_lambda_moves(
        &mut self, lambdas: Vec<InPlaceLambda>, start: usize, site: ExprId, handle: Option<(ExprId, Option<Origin>)>,
    ) -> LambdaMoves {
        let unwinds_itself = handle.is_none();
        let Some(body_depth) = lambdas.iter().map(|lambda| lambda.body_depth).min() else {
            return LambdaMoves { unwinds_itself, ..LambdaMoves::default() };
        };
        let current = self.lambdas.last().copied();
        // A move the function itself made is known where it unwinds
        let in_lambda = |entry: &LambdaMove| entry.lambda != current;
        let moves = |entry: &LambdaMove| in_lambda(entry) && matches!(entry.update, FlagUpdate::Clear);

        let mut places: Vec<(Place, Cond)> = Vec::new();
        for index in start..self.lambda_moves.len() {
            let place = self.lambda_moves[index].place.clone();
            if !moves(&self.lambda_moves[index])
                || !self.is_outer_variable(&place, body_depth)
                || places.iter().any(|(other, _)| *other == place)
            {
                continue;
            }
            // Moving what holds a place moves the place
            let holders = self.lambda_moves[start..].iter();
            let holders = holders.filter(|entry| moves(entry) && place.is_within(&entry.place));
            let cond = self.decisions.any(holders.map(|entry| entry.cond));
            places.push((place, cond));
        }

        // Whether a handle reassigned a place moved before it is only known from its flag
        let assigns = |entry: &LambdaMove| in_lambda(entry) && matches!(entry.update, FlagUpdate::Set);
        let mut restored: Vec<Place> = Vec::new();
        for index in (start..self.lambda_moves.len()).filter(|_| handle.is_some()) {
            let assigned = self.lambda_moves[index].place.clone();
            if !assigns(&self.lambda_moves[index]) || !self.is_outer_variable(&assigned, body_depth) {
                continue;
            }
            for (moved, ..) in self.moves.possible_moves(&assigned) {
                let part = if assigned.is_within(&moved) { assigned.clone() } else { moved };
                if !restored.contains(&part) {
                    restored.push(part);
                }
            }
        }
        places.retain(|(place, _)| !restored.contains(place));
        places.extend(restored.iter().map(|place| (place.clone(), Cond::TRUE)));

        let handled = handle.and_then(|(_, handled)| handled);
        let is_body = |lambda: &InPlaceLambda| handle.is_some_and(|(body, _)| body == lambda.lambda);
        let location = site.locate(self.tc);
        let mut moved = Vec::new();
        for (place, cond) in places {
            let mut owned = Cond::from(unwinds_itself);
            for lambda in &lambdas {
                // A branch runs outside of the handle, so whatever it unwinds from leaves it
                let leaves = |site: &UnwindSite| !is_body(lambda) || site_targets(site, handled).1;
                let owned_here = self.owned_at_any(&lambda.sites, &place, &leaves);
                owned = self.decisions.or(owned, owned_here);
            }
            let mut stopped = Cond::FALSE;
            for lambda in lambdas.iter().filter(|lambda| is_body(lambda)) {
                let reaches = |site: &UnwindSite| site_targets(site, handled).0;
                let owned_here = self.owned_at_any(&lambda.sites, &place, &reaches);
                stopped = self.decisions.or(stopped, owned_here);
            }
            let flag = match current {
                _ if !self.owns() => None,
                Some(frame) if self.frame_owns(&place) => {
                    let pending = self.move_flags.remove(&place);
                    // A handle may leave the place owned, so its flag may be read from then on
                    let read = handle.is_some() || !self.decisions.and(cond, owned).is_false();
                    (pending.is_some() || read).then(|| {
                        let flag = pending.unwrap_or_else(|| self.tc.new_move_flag(location.clone()));
                        self.keep_flag(flag, &place, frame, site, start, &in_lambda);
                        flag
                    })
                },
                _ => Some(self.move_flag(&place, &location)),
            };
            let restored = restored.contains(&place);
            moved.push(MovedPlace { place, cond, restored, flag, owned, stopped });
        }

        // An assignment in a handle may follow a move in another of its lambdas, so it drops by the flag
        for place in moved.iter().filter(|_| handle.is_some()) {
            let Some(flag) = place.flag else { continue };
            let stores = self.lambda_moves[start..].iter().filter(|entry| assigns(entry));
            let stores = stores.filter(|entry| place.place.is_within(&entry.place)).map(|entry| entry.slot);
            for slot in stores.collect::<Vec<_>>() {
                if let DropSlot::After(store) = slot {
                    self.flag_store_drop(store, &place.place, flag, &location);
                }
            }
        }

        // Only what is owned further out is still to be flagged
        let mut index = 0;
        let mut entries = std::mem::take(&mut self.lambda_moves);
        entries.retain(|entry| {
            index += 1;
            index <= start || (self.is_outer_variable(&entry.place, body_depth) && !self.frame_owns(&entry.place))
        });
        self.lambda_moves = entries;
        let mut pending = std::mem::take(&mut self.move_flags);
        pending.retain(|place, _| !self.frame_owns(place));
        self.move_flags = pending;

        let mut sites = Vec::new();
        for lambda in lambdas {
            let in_body = is_body(&lambda);
            for site in lambda.sites {
                // A break or continue only unwinds to the loop it is in
                if handle.is_none() && site.loop_jump {
                    continue;
                }
                sites.extend(if in_body { leaving_handle(site, handled) } else { Some(site) });
            }
        }
        LambdaMoves { moved, sites, unwinds_itself }
    }

    /// Have `flag` say whether `place` is still owned from `site` on, within the function `frame`
    fn keep_flag(
        &mut self, flag: NameId, place: &Place, frame: ExprId, site: ExprId, start: usize,
        in_lambda: &impl Fn(&LambdaMove) -> bool,
    ) {
        // The flag is unset wherever the function doesn't reach `site`, or reaches it without the place
        let moves = self.moves.moves_overlapping(place);
        let moved =
            self.decisions.any(moves.moved_paths().filter(|(path, ..)| place.is_within(path)).map(|(.., cond)| cond));
        let owned = self.decisions.not(moved);
        self.update_flag(DropSlot::Before(self.lambda_body(frame)), flag, FlagUpdate::Declare, Cond::TRUE);
        self.update_flag(DropSlot::Before(site), flag, FlagUpdate::Set, owned);
        for index in start..self.lambda_moves.len() {
            let entry = &self.lambda_moves[index];
            if in_lambda(entry) && place.is_within(&entry.place) {
                self.update_flag(entry.slot, flag, entry.update, entry.cond);
            }
        }
    }

    /// Whether `place` may still be owned after `moves`, leaving out the moves of each place to skip
    fn owned_after(&mut self, moves: &MoveScope, place: &Place, skip: impl Fn(&Place) -> bool) -> Cond {
        let mut owned = Cond::TRUE;
        for (path, _, cond, flag) in moves.moves() {
            if !place.is_within(path) || skip(path) {
                continue;
            }
            // A move its flag decides was only made if the flag says so
            let moved = match flag {
                Some(flag) => {
                    let gone = self.decisions.not(flag.owned);
                    self.decisions.and(cond, gone)
                },
                None => cond,
            };
            let kept = self.decisions.not(moved);
            owned = self.decisions.and(owned, kept);
        }
        owned
    }

    /// Whether `place` may still be owned when unwinding from the site to where `leads` allows
    fn owned_at(&mut self, site: &UnwindSite, place: &Place, leads: &impl Fn(&UnwindSite) -> bool) -> Cond {
        if !leads(site) {
            return Cond::FALSE;
        }
        // Whether a lambda at the site moved a place is not known from the site alone
        let owned = self.owned_after(&site.moves, place, |path| site.flagged.contains(path));
        let by_lambda = site.flagged.iter().any(|flagged| place.is_within(flagged));
        if owned.is_false() || !by_lambda || site.unwinds_itself {
            return owned;
        }
        let owned_within = self.owned_at_any(&site.inner, place, leads);
        self.decisions.and(owned, owned_within)
    }

    /// Whether `place` may still be owned when unwinding from any of the sites
    fn owned_at_any<'s>(
        &mut self, sites: impl IntoIterator<Item = &'s UnwindSite>, place: &Place, leads: &impl Fn(&UnwindSite) -> bool,
    ) -> Cond {
        let mut owned = Cond::FALSE;
        for site in sites {
            let owned_here = self.owned_at(site, place, leads);
            owned = self.decisions.or(owned, owned_here);
        }
        owned
    }

    /// Each place within `place` whose move a flag decides, with that flag and whether it may still be owned
    fn flagged_within(&mut self, place: &Place, moves: &MoveScope) -> Vec<(Place, NameId, Cond)> {
        let mut flagged: Vec<(Place, NameId, Cond)> = Vec::new();
        for (part, cond, flag) in moves.flagged_moves() {
            if !part.is_within(place) {
                continue;
            }
            let owned = self.decisions.and(cond, flag.owned);
            match flagged.iter_mut().find(|(other, name, _)| other == part && *name == flag.name) {
                Some((.., other)) => *other = self.decisions.or(*other, owned),
                None => flagged.push((part.clone(), flag.name, owned)),
            }
        }
        flagged
    }

    /// Record a move of each place the lambdas may have moved, decided by its flag if it may still be owned
    fn count_as_moved(&mut self, lambdas: &LambdaMoves, location: &Location) {
        for moved in &lambdas.moved {
            let flag = moved.flag.filter(|_| !moved.owned.is_false());
            let flag = flag.map(|name| MoveFlag { name, owned: moved.owned });
            self.moves.record_move_by(moved.place.clone(), location.clone(), moved.cond, flag);
        }
    }

    /// What the handle body just walked moved, as a branch sees it while the body is suspended
    pub(super) fn suspended_body(&mut self, body: &MoveScope, handled: Option<Origin>) -> MoveScope {
        let mut suspended = body.clone();
        if !self.owns() {
            return suspended;
        }
        let lambda = self.finished_in_place.pop().expect("the body of a `handle` was just walked");
        let reaches = |site: &UnwindSite| site_targets(site, handled).0;
        let moved = body.moved_paths().filter(|(path, ..)| self.is_outer_variable(path, lambda.body_depth));
        let moved = mapvec(moved, |(path, location, _)| (path.clone(), location.clone()));
        for (place, location) in moved {
            let owned = self.owned_at_any(&lambda.sites, &place, &reaches);
            if !owned.is_false() {
                let flag = MoveFlag { name: self.move_flag(&place, &location), owned };
                suspended.set_flag(&place, Some(flag));
            }
        }
        // The body is suspended wherever it performs the effect, having moved what it had by then
        let sites: Vec<&UnwindSite> = lambda.sites.iter().filter(|site| reaches(site)).collect();
        let moved = sites.iter().flat_map(|site| site.moves.moved_paths());
        let moved = moved.filter(|(path, ..)| self.is_outer_variable(path, lambda.body_depth));
        let moved = mapvec(moved, |(path, location, cond)| (path.clone(), location.clone(), cond));
        for (place, location, cond) in moved {
            let owned = self.owned_at_any(&lambda.sites, &place, &reaches);
            let flag = (!owned.is_false()).then(|| MoveFlag { name: self.move_flag(&place, &location), owned });
            suspended.record_move_by(place, location, cond, flag);
        }
        // What was moved before the handle stays moved until the body has assigned it
        let assigned = body.reassigned_paths().filter(|path| self.is_outer_variable(path, lambda.body_depth));
        for place in assigned.cloned().collect::<Vec<_>>() {
            let assigns = |site: &&UnwindSite| site.moves.reassigned_paths().any(|path| place.is_within(path));
            if sites.iter().all(assigns) {
                continue;
            }
            for (moved, location, cond) in self.moves.possible_moves(&place) {
                let part = if place.is_within(&moved) { place.clone() } else { moved };
                suspended.record_move(part, location, cond);
            }
        }
        self.finished_in_place.push(lambda);
        suspended
    }

    /// Record each move of the body where a handle branch starts, decided by its flag if it may still be owned
    pub(super) fn count_body_moves(&mut self, moved: &[(Place, Cond, Cond)], location: &Location) {
        for (place, cond, owned) in moved {
            let flagged = self.owns() && !owned.is_false();
            let flag = flagged.then(|| MoveFlag { name: self.move_flag(place, location), owned: *owned });
            self.moves.record_move_by(place.clone(), location.clone(), *cond, flag);
        }
    }

    /// The flag deciding each move of the handle just walked, if the handle may leave the place owned
    pub(super) fn flags_after_handle<'s>(
        &mut self, lambdas: &LambdaMoves, ends: impl IntoIterator<Item = &'s MoveScope>, stops: bool,
    ) -> Vec<(Place, Cond, Option<MoveFlag>, bool)> {
        let ends: Vec<_> = ends.into_iter().collect();
        mapvec(&lambdas.moved, |moved| {
            let mut owned = if stops { moved.stopped } else { Cond::FALSE };
            for end in &ends {
                let kept = self.owned_after(end, &moved.place, |_| false);
                owned = self.decisions.or(owned, kept);
            }
            let flag = moved.flag.filter(|_| !owned.is_false()).map(|name| MoveFlag { name, owned });
            (moved.place.clone(), moved.cond, flag, moved.restored)
        })
    }

    /// The head of each effect a call of the callee may perform, if they are known. These are the
    /// effects whose handlers it may unwind to.
    pub(super) fn callee_effects(&self, callee: ExprId) -> Option<Vec<Origin>> {
        let function = self.tc.expr_function_type(callee)?;
        // The body resumed may go on to any branch of its handle
        if function.environment.is_resume_env(&self.tc.bindings) {
            return None;
        }
        self.tc.effect_heads(&function.effects).into_iter().collect()
    }

    /// True if a call of the callee may unwind. The Mir builder checks for unwinding under the same
    /// condition.
    pub(super) fn call_may_unwind(&self, callee: ExprId) -> bool {
        let (bindings, db) = (&self.tc.bindings, self.tc.compiler);
        self.tc.expr_types.get(&callee).is_none_or(|typ| typ.call_may_unwind(bindings, db))
    }

    /// Remember that the innermost in-place lambda being walked, if any, may unwind from the given
    /// slot
    pub(super) fn record_unwind_site(
        &mut self, slot: DropSlot, lambdas: LambdaMoves, effects: Option<Vec<Origin>>, loop_jump: bool,
    ) {
        let Some(Some(state)) = self.in_place.last() else { return };
        let moves = self.moves.moves_since(state.move_scopes);
        let LambdaMoves { moved, sites: inner, unwinds_itself } = lambdas;
        let flagged = mapvec(moved, |moved| moved.place);
        let site = UnwindSite { slot, moves, flagged, unwinds_itself, inner, effects, loop_jump };
        let Some(Some(state)) = self.in_place.last_mut() else { return };
        state.sites.push(site);
    }

    /// Start walking the body of the lambda, which runs in place if in_place is true. Its unwind
    /// sites are relative to the move scope at index move_scopes.
    pub(super) fn enter_in_place(&mut self, in_place: bool, move_scopes: usize) {
        self.in_place.push(in_place.then(|| InPlaceState { move_scopes, sites: Vec::new() }));
    }

    /// Finish walking a lambda's body after [Self::enter_in_place]. If it runs in place, it is left
    /// for the call or handle it belongs to.
    pub(super) fn exit_in_place(&mut self, lambda: ExprId, body_depth: ScopeDepth) {
        let Some(Some(state)) = self.in_place.pop() else { return };
        let finished = InPlaceLambda { lambda, body_depth, sites: state.sites };
        self.finished_in_place.push(finished);
    }

    /// The in-place lambdas of the call or handle being walked, whose walk started once
    /// finished_in_place had count entries
    pub(super) fn take_in_place(&mut self, count: usize) -> Vec<InPlaceLambda> {
        self.finished_in_place.split_off(count)
    }

    /// Each place outside of the lambda moved at one of its unwind sites, and whether it was
    fn moved_at<'b>(
        &mut self, sites: impl IntoIterator<Item = &'b UnwindSite>, body_depth: ScopeDepth,
    ) -> Vec<(Place, Cond)> {
        let mut moved = Vec::new();
        for (path, _, cond) in sites.into_iter().flat_map(|site| site.moves.moved_paths()) {
            if self.is_outer_variable(path, body_depth) {
                moved.push((path.clone(), cond));
            }
        }
        self.merge_moves_of_same(moved)
    }

    /// Merge the moves of the same place
    fn merge_moves_of_same(&mut self, moves: Vec<(Place, Cond)>) -> Vec<(Place, Cond)> {
        let mut merged: Vec<(Place, Cond)> = Vec::new();
        for (path, cond) in moves {
            match merged.iter_mut().find(|(other, _)| *other == path) {
                Some((_, other)) => *other = self.decisions.or(*other, cond),
                None => merged.push((path, cond)),
            }
        }
        merged
    }

    /// Merge the moves of the same place, leaving out each place within one moved for certain
    fn merge_moved(&mut self, moves: Vec<(Place, Cond)>) -> Vec<(Place, Cond)> {
        let merged = self.merge_moves_of_same(moves);
        let covered = |path: &Place| merged.iter().any(|(other, cond)| cond.is_true() && path.is_descendant_of(other));
        merged.iter().filter(|(path, _)| !covered(path)).cloned().collect()
    }

    /// Each place the body may have moved where a branch runs, with whether it was moved and may still be owned
    pub(super) fn moved_before_branch(&mut self, handled: Option<Origin>) -> Vec<(Place, Cond, Cond)> {
        let body = self.finished_in_place.pop().expect("the body of a `handle` was just walked");
        let reaches = |site: &UnwindSite| site_targets(site, handled).0;
        let moved = self.moved_at(body.sites.iter().filter(|site| reaches(site)), body.body_depth);
        let moved = mapvec(moved, |(place, cond)| {
            let owned = self.owned_at_any(&body.sites, &place, &reaches);
            (place, cond, owned)
        });
        self.finished_in_place.push(body);
        moved
    }

    /// Drop the value of the given expression, which is in flight
    fn drop_in_flight(&mut self, expr: ExprId, drops: &mut Batch) {
        if !self.owns() {
            return;
        }
        let Some(typ) = self.tc.expr_types.get(&expr) else { return };
        if self.tc.diverges(typ) {
            return;
        }
        let moves = match self.tc.try_build_move_path(expr) {
            Some(place) => self.moves.moves_overlapping(&place),
            None => MoveScope::default(),
        };
        self.request_drop(DropKind::InFlight(expr), Cond::TRUE, moves, drops);
    }

    /// Build the drop [Self::drop_in_flight] requested
    pub(super) fn build_in_flight_drop(&mut self, expr: ExprId, drops: &mut Vec<ExprId>) {
        let Some(typ) = self.tc.expr_types.get(&expr).cloned() else { return };
        // An earlier site the function may unwind from already named the value itself
        let named = self.tc.current_extended_context().drops().temporary(expr).is_some();
        match self.tc.try_build_move_path(expr) {
            // The value was moved out of this place, which is why the place no longer drops it
            Some(place) if !named => {
                if self.moves.moved(&place).is_some_and(|(moved, _)| place.is_within(moved)) {
                    self.build_place_drop(&place, false, &DropCause::InFlight, drops);
                }
            },
            _ => {
                if !self.is_copy(&typ, self.scope, expr) {
                    let name = self.name_temporary(expr, "argument", typ);
                    self.build_place_drop(&Place::variable(name), false, &DropCause::ScopeEnd, drops);
                }
            },
        }
    }

    /// A break or continue in a loop is a call to an effect which never resumes. Nothing after it
    /// in the surrounding loop condition or body will run. What is still owned there is dropped as
    /// the call unwinds.
    pub(super) fn leave_loop(&mut self, call: &cst::Call, expr: ExprId) {
        if matches!(self.loop_parts.last(), Some(Some(_))) && self.tc.is_loop_jump(call.function) {
            self.jump_to_loop(expr);
        }
    }

    /// Drop each place reassigned since move scope `base` which was moved by then, as a loop must leave it
    pub(super) fn drop_reassigned_since(&mut self, base: usize, slot: DropSlot) {
        let state = self.moves.moves_since(base);
        // A handle may have assigned a place as well, which its flag then decides
        let flagged = state.flagged_moves().into_iter().map(|(place, ..)| place);
        let reassigned: Vec<Place> = state.reassigned_paths().chain(flagged).cloned().collect();
        if reassigned.is_empty() || !self.owns() {
            return;
        }
        let earlier = self.moves.moves_before(base, |path| reassigned.iter().any(|place| path.overlaps(place)));
        let mut parts = Vec::new();
        for (path, _, cond, _) in earlier.moves() {
            for place in reassigned.iter().filter(|place| path.overlaps(place)) {
                let part = if place.is_within(path) { place } else { path };
                parts.push((part.clone(), cond));
            }
        }
        let (mut drops, lambda) = (Batch::at(slot), self.slot_lambda(slot));
        for (place, cond) in self.merge_moves_of_same(parts) {
            self.drop_place(&place, false, &DropCause::ScopeEnd, cond, &mut drops);
            self.lambda_moves.push(LambdaMove { place, slot, lambda, cond, update: FlagUpdate::Clear });
        }
        self.record_batch(drops);
    }

    /// Start walking the body of a lambda, which is tracked if it is a closure owning its captures
    pub(super) fn enter_closure(&mut self, tracked: bool, body_depth: ScopeDepth) {
        let state = tracked.then(|| {
            let move_scopes = self.moves.scope_count() - 1;
            ClosureState {
                assigned: Vec::new(),
                used: FxHashSet::default(),
                move_scopes,
                body_depth,
                exits: Vec::new(),
            }
        });
        self.closures.push(state);
    }

    /// Remember that the innermost closure being walked assigns the mutable variable `name`
    pub(super) fn assign_in_closure(&mut self, name: NameId) {
        if let Some(state) = self.closures.iter_mut().rev().flatten().next() {
            state.assigned.push(name);
        }
    }

    /// Remember that each closure being walked uses the value of the variable `name`
    pub(super) fn use_value_in_closures(&mut self, name: NameId) {
        for state in self.closures.iter_mut().flatten() {
            state.used.insert(name);
        }
    }

    /// Remember what the innermost closure had moved by the time it reached the given slot, which
    /// is a return or a call or handle it may unwind from. Only what was declared outside of the
    /// closure matters once it is left.
    pub(super) fn leave_closure(&mut self, slot: DropSlot) {
        if !self.owns() {
            return;
        }
        let Some(Some(state)) = self.closures.last() else { return };
        let body_depth = state.body_depth;
        let moves = self
            .moves
            .moves_since_where(state.move_scopes, |path| self.atom_depth(path).is_none_or(|depth| depth < body_depth));
        if let Some(Some(state)) = self.closures.last_mut() {
            state.exits.push((moves, slot));
        }
    }

    /// Decide what the closure just walked captures by value and if it is a once fn, returning its early exits
    pub(super) fn exit_closure(
        &mut self, lambda: ExprId, definition: &cst::Lambda, moves: &MoveScope, is_closure: bool, completes: bool,
    ) -> Vec<(MoveScope, DropSlot)> {
        let state = self.closures.pop().expect("exit_closure called without a closure");
        if is_closure && self.owns() {
            let owned = match &state {
                Some(state) => self.decide_captures(lambda, definition.is_move, moves, state),
                None => Vec::new(),
            };
            let exits = state.as_ref().map_or(&[][..], |state| &state.exits);
            self.decide_once(lambda, definition.body, moves, &owned, exits, completes);
        }
        state.map(|state| state.exits).unwrap_or_default()
    }

    /// Decide which captures the closure takes by value, returning each with whether it does
    fn decide_captures(
        &mut self, lambda: ExprId, is_move: bool, moves: &MoveScope, state: &ClosureState,
    ) -> Vec<(NameId, Cond)> {
        let (captures, _) = self.tc.closure_captures(lambda);
        let mut owned = Vec::new();
        for name in captures {
            // A dictionary is copied in, as is a reference whose value is used
            let copies =
                self.tc.is_dictionary(name) || (state.used.contains(&name) && self.tc.is_copied_reference(name));
            let takes = if is_move || copies {
                Cond::TRUE
            } else if state.assigned.contains(&name) {
                Cond::FALSE
            } else {
                // A capture bound within an alias pattern is moved as part of the alias
                let place = self.tc.binding_place(name);
                let exits = std::iter::once(moves).chain(state.exits.iter().map(|(moves, _)| moves));
                let moved = exits.flat_map(|exit| exit.moved_paths()).filter(|(path, ..)| path.overlaps(&place));
                self.decisions.any(moved.map(|(.., cond)| cond))
            };
            if !takes.is_false() {
                owned.push((name, takes));
            }
        }
        if !is_move {
            self.record_captures(lambda, owned.clone());
        }
        owned
    }

    /// Decide whether the closure is a once fn, which drops the captures it owns at each exit
    fn decide_once(
        &mut self, lambda: ExprId, body: ExprId, moves: &MoveScope, owned: &[(NameId, Cond)],
        exits: &[(MoveScope, DropSlot)], completes: bool,
    ) {
        let Some(function) = self.tc.expr_function_type(lambda) else { return };

        // A capture bound within an alias pattern is moved as part of the alias
        let mut captures = Vec::new();
        for (name, takes) in owned {
            let typ = self.tc.name_types[name].clone();
            let moved = self.not_copy(&typ, self.name_scope(*name), *name);
            let owns = self.decisions.and(*takes, moved);
            if !owns.is_false() {
                captures.push((*name, self.tc.binding_place(*name), owns));
            }
        }
        let mut moved = Vec::new();
        if !captures.is_empty() {
            // The other exits never reach the end of the body, so check what was moved before each as well
            let mut all_moves = MoveScope::default();
            for exit in std::iter::once(moves).chain(exits.iter().map(|(moves, _)| moves)) {
                all_moves.merge_moves(exit);
            }
            for (path, location, cond) in all_moves.moved_paths() {
                let owners = captures.iter().filter(|(_, place, _)| path.overlaps(place));
                let owns_any = self.decisions.any(owners.map(|(.., owns)| *owns));
                let cond = self.decisions.and(cond, owns_any);
                if !cond.is_false() {
                    moved.push((path.clone(), location.clone(), cond));
                }
            }
        }

        let moves_any = self.decisions.any(moved.iter().map(|(.., cond)| *cond));
        let once = match self.tc.follow_type(&function.once) {
            Type::Variable(id) if moves_any.is_true() || moves_any.is_false() => {
                let id = *id;
                self.tc.bindings.insert(id, if moves_any.is_true() { Type::ONCE } else { Type::MANY });
                moves_any
            },
            Type::Variable(id) => {
                self.pending_once.insert(*id, moves_any);
                self.record_once(function.once.clone(), moves_any);
                moves_any
            },
            once => Cond::from(*once == Type::ONCE),
        };
        if once.is_false() {
            for (path, location, cond) in moved {
                let name = path.display_name(self.tc.current_extended_context());
                self.conflict(cond, Diagnostic::MoveOutOfFn { name, location });
            }
            return;
        }
        if captures.is_empty() {
            return;
        }

        let names = mapvec(&captures, |(name, ..)| *name);
        let end = completes.then(|| (moves.clone(), DropSlot::After(body)));
        for (moves, slot) in exits.iter().cloned().chain(end) {
            let moved_captures = self.moves_of_captured_variables(&names, &moves);
            self.moves.reenter_scope(moves);
            for (path, location, cond, flag) in moved_captures {
                self.moves.record_move_by(path, location, cond, flag);
            }
            let mut drops = Batch::at(slot);
            for (name, _, owns) in captures.iter().rev() {
                let dropped = self.decisions.and(once, *owns);
                self.drop_place(&Place::variable(*name), false, &DropCause::ScopeEnd, dropped, &mut drops);
            }
            self.record_batch(drops);
            self.moves.pop_scope();
        }
    }

    /// A capture bound within an alias pattern is moved as part of the alias, yet within the
    /// closure it is its own variable, and that variable is what gets dropped. This translates each
    /// move in `moves` of such a capture (or part of one) into a move of that variable.
    fn moves_of_captured_variables(
        &self, captures: &[NameId], moves: &MoveScope,
    ) -> Vec<(Place, Location, Cond, Option<MoveFlag>)> {
        let mut renamed = Vec::new();
        for name in captures {
            let place = self.tc.binding_place(*name);
            let variable = Place::variable(*name);
            if place == variable {
                continue;
            }
            for (path, location, cond, flag) in moves.moves() {
                if place.is_within(path) {
                    renamed.push((variable.clone(), location.clone(), cond, flag));
                } else if path.is_descendant_of(&place) {
                    let part = variable.clone().project(&path.segments[place.segments.len()..]);
                    renamed.push((part, location.clone(), cond, flag));
                }
            }
        }
        renamed
    }

    /// True if calling `callee` moves it since it is a `once fn`. If the function's type doesn't
    /// say yet, we decide here that it may be called any number of times since the call is walked
    /// as a borrow and nothing later can make it a `once fn`.
    pub(super) fn decide_callee_once(&mut self, callee: ExprId) -> Cond {
        let Some(function) = self.tc.expr_function_type(callee) else { return Cond::FALSE };
        match self.tc.follow_type(&function.once) {
            Type::Variable(id) if self.pending_once.contains_key(id) => self.pending_once[id],
            _ => Cond::from(self.tc.callee_is_once(&function)),
        }
    }

    /// For each function parameter of `lambda` whose type doesn't say whether it is a `once fn`,
    /// decide that it is one if the body calls it at most once and does nothing else with it
    pub(super) fn infer_called_once(&mut self, lambda: &cst::Lambda) {
        for parameter in &lambda.parameters {
            let Some(name) = self.tc.definition_name(parameter.pattern) else { continue };
            let Some(Type::Function(function)) = self.tc.name_types.get(&name).map(|typ| self.tc.follow_type(typ))
            else {
                continue;
            };
            let once = function.once.clone();
            if matches!(self.tc.follow_type(&once), Type::Variable(_)) {
                let calls_once = self.most_calls(lambda.body, name) == 1;
                self.tc.bind_if_unbound(&once, if calls_once { Type::ONCE } else { Type::MANY });
            }
        }
    }

    /// Returns the most times evaluating `expr` may call the function `name`: 0, 1, or 2 for
    /// anything more. This is also 2 if `expr` uses `name` in any way other than calling it, or
    /// may call it repeatedly.
    fn most_calls(&self, expr: ExprId, name: NameId) -> usize {
        let is_name = |expr: ExprId| self.tc.local_variable(expr) == Some(name);
        let sum = |exprs: &[ExprId]| exprs.iter().map(|expr| self.most_calls(*expr, name)).sum::<usize>();
        let most = |exprs: &[ExprId]| exprs.iter().map(|expr| self.most_calls(*expr, name)).max().unwrap_or(0);

        let calls = match self.tc.resolved_expr(expr).as_ref() {
            Expr::Variable(_) if is_name(expr) => 2,
            Expr::Call(call) => {
                let arguments = mapvec(&call.arguments, |argument| argument.expr);
                let callee = if is_name(call.function) { 1 } else { self.most_calls(call.function, name) };
                callee + sum(&arguments)
            },
            Expr::If(if_) => {
                let branches: Vec<_> = std::iter::once(if_.then).chain(if_.else_).collect();
                self.most_calls(if_.condition, name) + most(&branches)
            },
            Expr::Match(match_) => {
                let branches = mapvec(&match_.cases, |(_, branch)| *branch);
                self.most_calls(match_.expression, name) + most(&branches)
            },
            // These may run their body any number of times
            Expr::Lambda(_) | Expr::Handle(_) => 2 * sum(&self.child_exprs(expr)),
            _ => sum(&self.child_exprs(expr)),
        };
        calls.min(2)
    }

    /// Drop each binding of `scope`, last declared first
    fn drop_owned(&mut self, scope: &DropScope, drops: &mut Batch) {
        for name in scope.owned.iter().rev() {
            let take_apart = self.taken_apart.contains(name);
            self.drop_place(&Place::variable(*name), take_apart, &DropCause::ScopeEnd, Cond::TRUE, drops);
        }
    }

    /// Drop each place moved in one of `branches` at the end of every other branch still owning
    /// it so that no branch leaves it owned. Diverging branches are `None`.
    pub(super) fn balance_branches(
        &mut self, mut branches: Vec<(Option<MoveScope>, DropSlot)>, branch_depth: ScopeDepth,
    ) -> Vec<MoveScope> {
        // A branch which leaves alone what was moved before it still ends with it moved
        let scopes = branches.iter().filter_map(|(scope, _)| scope.as_ref());
        let reassigned: Vec<Place> = scopes.flat_map(|scope| scope.reassigned_paths().cloned()).collect();
        if !reassigned.is_empty() {
            let earlier = self.moves.moves_since_where(0, |path| reassigned.iter().any(|place| path.overlaps(place)));
            for (scope, _) in &mut branches {
                *scope = scope.take().map(|scope| scope.after(&earlier));
            }
        }

        let mut moved = Vec::new();
        for (scope, _) in &branches {
            let Some(scope) = scope else { continue };
            for (path, _, cond) in scope.moved_paths() {
                if self.is_outer_variable(path, branch_depth) || self.is_open_temporary(path) {
                    moved.push((path.clone(), cond));
                }
            }
        }
        let moved = self.merge_moved(moved);

        if moved.is_empty() {
            return branches.into_iter().filter_map(|(scope, _)| scope).collect();
        }
        // A part is only dropped if the place holding it wasn't moved, as that is dropped instead
        let moved = mapvec(&moved, |(path, cond)| {
            let mut dropped = *cond;
            for (other, other_moved) in &moved {
                if path.is_descendant_of(other) {
                    let other_kept = self.decisions.not(*other_moved);
                    dropped = self.decisions.and(dropped, other_kept);
                }
            }
            (path.clone(), dropped)
        });

        let mut reaching = Vec::with_capacity(branches.len());
        for (scope, slot) in branches {
            let Some(scope) = scope else { continue };
            self.moves.reenter_scope(scope);
            let mut drops = Batch::at(slot);
            for (path, dropped) in &moved {
                self.drop_place(path, false, &DropCause::ScopeEnd, *dropped, &mut drops);
            }
            self.record_batch(drops);
            reaching.push(self.moves.pop_scope());
            // A lambda dropping what the code around it owns leaves it no longer owned
            let lambda = self.slot_lambda(slot);
            for (path, dropped) in &moved {
                let (place, update) = (path.clone(), FlagUpdate::Clear);
                self.lambda_moves.push(LambdaMove { place, slot, lambda, cond: *dropped, update });
            }
        }
        reaching
    }

    /// True if `path` is a temporary of a scope we're still walking. Temporaries have no depth of
    /// their own, but one evaluated before a branch still outlives that branch.
    fn is_open_temporary(&self, path: &Place) -> bool {
        let PlaceRoot::Variable(root) = path.root else { return false };
        let temporary = self.tc.item.possible_temporary_names.contains(&root)
            || self.tc.current_extended_context().drops().names_temporary(root);
        temporary && self.drop_scopes.iter().any(|scope| scope.owned.contains(&root))
    }

    /// Returns the body of `lambda`, which is the body or a branch of a `handle`
    fn lambda_body(&self, lambda: ExprId) -> ExprId {
        match self.tc.resolved_expr(lambda).as_ref() {
            Expr::Lambda(definition) => definition.body,
            _ => unreachable!("lambda_body called on a non-lambda expr"),
        }
    }

    /// Drop the value `assignment` overwrites once its new value is evaluated
    pub(super) fn drop_assigned(&mut self, assignment: &cst::Assignment, expr: ExprId) {
        // A compound assignment passes the old value to its operator, so there's nothing to drop
        if assignment.op.is_some() {
            return;
        }
        let mut drops = Batch::at(DropSlot::BeforeStore(expr));
        let owned_place = match self.tc.resolved_expr(assignment.lhs).as_ref() {
            Expr::Reference(reference) if self.tc.owned_place_root(reference.rhs).is_some() => {
                self.tc.try_build_move_path(reference.rhs)
            },
            _ => None,
        };
        match owned_place {
            Some(place) => {
                let cause = DropCause::AssignedOver(assignment.lhs.locate(self.tc));
                self.drop_place(&place, false, &cause, Cond::TRUE, &mut drops);
            },
            None => {
                if self.owns() {
                    let referent = DropKind::Referent(assignment.lhs);
                    self.request_drop(referent, Cond::TRUE, MoveScope::default(), &mut drops);
                }
            },
        }
        self.record_batch(drops);
    }

    /// Drop the value the mutable reference `reference` points to
    pub(super) fn build_referent_drop(&mut self, reference: ExprId, drops: &mut Vec<ExprId>) {
        let reference_type = self.tc.expr_types[&reference].clone();
        let Some((_, element)) = reference_type.reference_element(&self.tc.bindings) else { return };
        let location = reference.locate(self.tc);
        let dropped = Dropped { typ: element, location: location.clone(), scope: self.scope };
        if !self.needs_drop(&dropped) {
            return;
        }

        // The reference should only be evaluated once, so bind it to a name for the drop to read
        let name = self.name_temporary(reference, "assigned", reference_type.clone());
        let Some(pointer) = self.tc.place_expr(&Place::variable(name), &location) else { return };
        let value = self.tc.trusted_deref_call(pointer, &location);
        drops.push(self.drop_value(value, &dropped));
    }

    /// Build a call dropping `value`, described by `dropped`, by its type
    fn drop_value(&mut self, value: ExprId, dropped: &Dropped) -> ExprId {
        let dictionary = self.tc.drop_dictionary(dropped.typ.clone(), dropped.location.clone());
        self.tc.check_expr(value, &dropped.typ, TypeErrorKind::General);
        self.tc.dictionary_drop_call(value, dictionary, dropped.location.clone())
    }

    /// True if values of `dropped`'s type need to be dropped at all
    fn needs_drop(&mut self, dropped: &Dropped) -> bool {
        !self.is_copy(&dropped.typ, dropped.scope, dropped.location.clone())
    }

    /// Drop each wildcard which owns its value once the case binding it has bound everything else
    pub(super) fn drop_where_bound(&mut self, wildcards: Vec<(NameId, Cond)>) {
        let mut batches: Vec<Batch> = Vec::new();
        for (name, owns) in wildcards.into_iter().rev() {
            let bindings = self.tc.item.wildcard_bindings.get(&name).cloned().unwrap_or_default();
            for binding in bindings {
                let slot = DropSlot::After(binding);
                let index = batches.iter().position(|batch| batch.slot() == slot).unwrap_or_else(|| {
                    batches.push(Batch::at(slot));
                    batches.len() - 1
                });
                let take_apart = self.taken_apart.contains(&name);
                self.drop_place(&Place::variable(name), take_apart, &DropCause::ScopeEnd, owns, &mut batches[index]);
            }
        }
        // A case's bindings aren't part of the tree. They run in the lambda being walked.
        let lambda = self.lambdas.last().copied();
        for batch in batches {
            self.record_batch_in(batch, lambda);
        }
    }

    /// Drop whatever `place` still owns if `guard` holds, field by field if `take_apart` or partly moved
    fn drop_place(&mut self, place: &Place, take_apart: bool, cause: &DropCause, guard: Cond, drops: &mut Batch) {
        let PlaceRoot::Variable(root) = place.root else { return };
        if !self.owns() || guard.is_false() || self.never_dropped.contains(&root) {
            return;
        }
        if place.segments.contains(&PlaceSegment::Unstable) {
            return;
        }
        let Some(typ) = self.tc.place_type(place) else { return };
        if self.not_copy(&typ, self.place_scope(place), root).is_false() {
            return;
        }
        let guard = match self.binding_guards.get(&root) {
            Some(owned) => self.decisions.and(guard, *owned),
            None => guard,
        };
        let moves = self.moves.moves_overlapping(place);
        let flagged = self.flagged_within(place, &moves);
        let kind = DropKind::Place { place: place.clone(), take_apart, cause: cause.clone() };
        self.request_drop(kind, guard, moves.clone(), drops);
        for (part, flag, owned) in flagged {
            // A move decided by a flag doesn't count as a move out of the place
            let mut moves = moves.clone();
            moves.forget_flagged_moves_of(&part);
            let guard = self.decisions.and(guard, owned);
            self.request_drop(DropKind::Flagged { place: part, flag }, guard, moves, drops);
        }
    }

    /// Build the drop of a place which is only dropped if `flag` is still set, which unsets it
    pub(super) fn build_flagged_drop(&mut self, place: &Place, flag: NameId, drops: &mut Vec<ExprId>) {
        // No function owns the place, which is an error reported for the move
        if !self.declared_flags.contains(&flag) {
            return;
        }
        let mut then = Vec::new();
        self.build_place_drop(place, false, &DropCause::ScopeEnd, &mut then);
        if then.is_empty() {
            return;
        }
        self.read_flags.insert(flag);
        then.insert(0, self.tc.assign_flag(flag, false));
        drops.push(self.tc.if_flag(flag, then));
    }

    /// Build the drop [Self::drop_place] requested
    pub(super) fn build_place_drop(
        &mut self, place: &Place, take_apart: bool, cause: &DropCause, drops: &mut Vec<ExprId>,
    ) {
        if let Some(typ) = self.tc.place_type(place) {
            self.build_place_drop_of_type(place, typ, take_apart, cause, drops);
        }
    }

    /// [Self::build_place_drop] for a `place` already known to hold a `typ`
    fn build_place_drop_of_type(
        &mut self, place: &Place, typ: Type, take_apart: bool, cause: &DropCause, drops: &mut Vec<ExprId>,
    ) {
        let PlaceRoot::Variable(root) = place.root else { return };
        let scope = self.place_scope(place);
        let moved = if matches!(cause, DropCause::InFlight) { None } else { self.moves.moved(place) };
        let partially_moved = match moved {
            Some((moved, _)) if place.is_within(moved) => {
                // A part assigned since the move holds a value of its own
                for part in self.moves.reassigned_within(place) {
                    self.build_place_drop(&part, false, cause, drops);
                }
                return;
            },
            Some(_) => true,
            None => false,
        };

        // Types that failed to check have already reported an error
        if typ.contains_error(&self.tc.bindings) || self.is_copy(&typ, scope, root) {
            return;
        }

        // A function may unwind from many places while owning the same value. Each of them
        // uses the same expression to drop it so that the code for it can be shared.
        let whole = !partially_moved && !take_apart;
        // A place within a variant is only read by the match holding that variant
        let shared = self.on_abort && self.variant_fields.is_empty();
        if whole
            && shared
            && let Some(drop) = self.abort_drops.get(place)
        {
            drops.push(*drop);
            return;
        }

        let location = match cause {
            DropCause::AssignedOver(location) => location.clone(),
            DropCause::ScopeEnd | DropCause::InFlight => root.locate(self.tc),
        };
        let dropped = Dropped { typ, location, scope };
        if whole {
            if let Some(reference) = self.variant_field_reference(place, &dropped.location) {
                let value = self.tc.trusted_deref_call(reference, &dropped.location);
                drops.push(self.drop_value(value, &dropped));
            } else if let Some(value) = self.tc.place_expr(place, &dropped.location) {
                let drop = self.drop_value(value, &dropped);
                if shared {
                    self.abort_drops.insert(place.clone(), drop);
                }
                drops.push(drop);
            }
            return;
        }

        let body = (dropped.typ)
            .definition_head(&self.tc.bindings)
            .map(|(name, arguments)| (name, name.type_body(arguments, self.tc.compiler)));
        if let Some((type_name, TypeBody::Sum(variants))) = body {
            self.drop_variants(place, type_name, variants, &dropped, cause, drops);
        }
        self.drop_fields(place, &dropped.typ, cause, drops);
    }

    /// A reference to `place` if it is within a variant field being dropped part by part
    fn variant_field_reference(&mut self, place: &Place, location: &Location) -> Option<ExprId> {
        let fields = self.variant_fields.iter().rev();
        let (field, reference) = fields.filter(|(field, _)| place.is_within(field)).next()?.clone();
        let mut through = Place::variable(reference);
        through.segments.extend(place.segments[field.segments.len()..].iter().cloned());
        self.tc.place_expr(&through, location)
    }

    /// Drop the fields of whichever variant the union at `place` holds. We do this by matching on
    /// a reference to it, with each case dropping the fields of its variant. The union's `with`
    /// fields belong to the union itself, so they're dropped like any other place's fields.
    ///
    /// The match is type checked before the drops are added to its cases since we only know what
    /// its patterns bind after that.
    fn drop_variants(
        &mut self, place: &Place, type_name: TopLevelName, variants: Vec<Variant>, union: &Dropped, cause: &DropCause,
        drops: &mut Vec<ExprId>,
    ) {
        let location = &union.location;
        let common_fields = type_name.common_field_count(self.tc.compiler);

        let variants = mapvec(variants, |(variant, name, fields)| {
            let payload = fields.len().saturating_sub(common_fields);
            let fields = mapvec(fields.into_iter().enumerate(), |(index, (_, field_type))| {
                let dropped = Dropped { typ: field_type, location: location.clone(), scope: union.scope };
                // A binding within an alias of the union may have moved the field or part of it
                let field = place.clone().field(super::places::variant_field(&name, index));
                let whole = match self.moves.moved(&field) {
                    Some((moved, _)) if field.is_within(moved) => return None,
                    moved => moved.is_none(),
                };
                let needs_drop = index < payload && self.needs_drop(&dropped);
                needs_drop.then_some((field, dropped, whole))
            });
            (variant, name, fields)
        });
        if !variants.iter().any(|(_, _, fields)| fields.iter().any(Option::is_some)) {
            return;
        }
        let reference = self.variant_field_reference(place, location);
        let expression = match reference {
            Some(reference) => reference,
            None => {
                let Some(rhs) = self.tc.place_expr(place, location) else { return };
                let reference = cst::Reference { kind: cst::ReferenceKind::Ref, rhs, implicit: false };
                self.tc.push_expr(Expr::Reference(reference), Type::ERROR, location.clone())
            },
        };

        let mut bodies = Vec::new();
        let cases = mapvec(variants, |(variant, name, fields)| {
            let path = self.tc.push_path(cst::Path::ident(name, location.clone()), Type::ERROR, location.clone());
            let origin = Origin::TopLevelDefinition(TopLevelName::new(type_name.top_level_item, variant));
            self.tc.current_extended_context_mut().insert_path_origin(path, origin);

            let mut dropped_fields = Vec::new();
            let fields = mapvec(fields, |dropped| {
                let (_, field) = self.tc.fresh_variable("field", Type::ERROR, location.clone());
                dropped_fields.extend(dropped.map(|dropped| (field, dropped)));
                self.tc.push_pattern(cst::Pattern::Variable(field), location.clone())
            });
            let pattern = self.tc.push_pattern(cst::Pattern::Constructor(path, fields), location.clone());
            let body = self.tc.push_expr(Expr::Literal(cst::Literal::Unit), Type::UNIT, location.clone());
            bodies.push((body, dropped_fields));
            (pattern, body)
        });

        let match_ = self.tc.push_expr(Expr::Match(cst::Match { expression, cases }), Type::ERROR, location.clone());
        self.tc.check_expr(match_, &Type::UNIT, TypeErrorKind::General);

        for (body, fields) in bodies {
            let mut field_drops = Vec::new();
            for (reference, (field, dropped, whole)) in fields {
                // The case binds a reference to the field, which each part of it is read through
                self.variant_fields.push((field.clone(), reference));
                if whole {
                    let reference = self.tc.place_expr(&Place::variable(reference), location);
                    let reference = reference.expect("the case just bound the field");
                    let value = self.tc.trusted_deref_call(reference, location);
                    field_drops.push(self.drop_value(value, &dropped));
                } else {
                    self.build_place_drop_of_type(&field, dropped.typ, false, cause, &mut field_drops);
                }
                self.variant_fields.pop();
            }
            if !field_drops.is_empty() {
                let statements = mapvec(field_drops, |expr| cst::SequenceItem { comments: Vec::new(), expr });
                self.tc.current_extended_context_mut().insert_expr(body, Expr::Sequence(statements));
            }
        }
        drops.push(match_);
    }

    /// Drop each field of `place`, which is a product type or a union with `with` fields
    fn drop_fields(&mut self, place: &Place, typ: &Type, cause: &DropCause, drops: &mut Vec<ExprId>) {
        let mut fields: Vec<_> = self.tc.get_field_types(typ, None).into_iter().collect();
        fields.sort_by_key(|(_, (_, index))| *index);
        for (field, (field_type, _)) in fields {
            self.build_place_drop_of_type(&place.clone().field(field), field_type, false, cause, drops);
        }
    }
}
