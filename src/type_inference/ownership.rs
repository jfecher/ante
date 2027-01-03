//! Decisions the ownership walk leaves until its item has been walked.
//!
//! Whether using a value moves it depends on whether its type is `Copy`, and so does everything
//! which follows from a move: the error for a later use, which drops are needed, and whether a
//! place is dropped whole or field by field. The walk does not wait for an answer. It records
//! each move along with a [Cond] for whether it took place, and carries on as if it may or may
//! not have. Errors and drops are recorded rather than acted on: each possible error as an
//! [Event], and each place to drop as a [DropRequest] holding what had been moved out of that
//! place by then.
//!
//! Once the item is walked, [BorrowChecker::settle] finds whether each condition holds, reports
//! the errors which remain, and builds the drops in the order they were requested.
//!
//! A function whose signature is inferred is given a `Copy` parameter for each move that would
//! be an error, by [BorrowChecker::assume_copies]. That happens for every item of the SCC before
//! any of them is settled, since a call to another item must pass it the same parameters and so
//! may need them itself.
//!
//! The walk also decides which captures each closure takes by value. A `move fn` takes them all.
//! Any other closure takes a capture only if its body moves it, or if it is a reference the body
//! uses. The second case follows Rust, where reading through a captured `ref T` copies the
//! reference into the closure rather than borrowing the variable which holds it. The closure then
//! depends on what the reference points to but not on that variable, so `fn i -> get m i` can be
//! returned from the function m was passed to.
//!
//! A mutable variable the body assigns is captured by reference even if the body also moves it,
//! since the assignment is meant to be seen outside of the closure. It must then be assigned again
//! before the closure can be left. A closure which moves a capture it owns is a `once fn`.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    diagnostics::{Diagnostic, Location},
    parser::ids::{ExprId, NameId},
    type_inference::{
        Locateable,
        affine::{MoveScope, MoveTracker},
        borrows::BorrowChecker,
        drops::DropCause,
        fresh_expr::DropSlot,
        implicits::ScopeId,
        places::Place,
        types::Type,
    },
};

/// Whether a recorded move took place, or a recorded error or drop applies
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub(super) struct Cond(u32);

impl Cond {
    pub(super) const FALSE: Cond = Cond(0);
    pub(super) const TRUE: Cond = Cond(1);

    pub(super) fn is_false(self) -> bool {
        self == Cond::FALSE
    }

    pub(super) fn is_true(self) -> bool {
        self == Cond::TRUE
    }

    fn known(self) -> Option<bool> {
        (self.0 < 2).then_some(self.0 == 1)
    }

    /// The index of the node of a condition which isn't known
    fn index(self) -> usize {
        self.0 as usize - 2
    }
}

impl From<bool> for Cond {
    fn from(value: bool) -> Self {
        if value { Cond::TRUE } else { Cond::FALSE }
    }
}

#[derive(Clone)]
enum Node {
    /// Values of this type created in this scope are not `Copy`
    NotCopy(Type, ScopeId, Location),
    Not(Cond),
    And(Cond, Cond),
    Or(Cond, Cond),
}

/// Something the walk found which may be an error
pub(super) enum Event {
    /// The first of these whose condition holds is an error, once per path until it is assigned
    Conflict(Option<Place>, Vec<(Cond, Diagnostic)>),
    Assigned(Place),
}

/// What a [DropRequest] drops
pub(super) enum DropKind {
    Place {
        place: Place,
        take_apart: bool,
        cause: DropCause,
    },
    /// The value of this expression, which was in flight when the function unwound
    InFlight(ExprId),
    /// The value this mutable reference points to, which is assigned over
    Referent(ExprId),
    /// The place, unless its flag says a lambda moved it. The flag is unset either way.
    Flagged {
        place: Place,
        flag: NameId,
    },
}

/// An update to the flag of a place which a lambda may move
#[derive(Copy, Clone)]
pub(super) enum FlagUpdate {
    /// Declare the flag, which starts out unset
    Declare,
    /// Set it where the lambdas which may move the place are about to run, or assign it
    Set,
    /// Clear it where the place is moved
    Clear,
}

/// What the walk leaves to be inserted at a slot
enum Inserted {
    /// The drops these requests build
    Drops(Vec<usize>),
    /// An update to a flag, made if the condition holds and a drop reads the flag
    Flag(NameId, FlagUpdate, Cond),
}

/// The drops requested so far to run at one slot
pub(super) struct Batch {
    slot: DropSlot,
    requests: Vec<usize>,
}

impl Batch {
    pub(super) fn at(slot: DropSlot) -> Batch {
        Batch { slot, requests: Vec::new() }
    }

    pub(super) fn slot(&self) -> DropSlot {
        self.slot
    }
}

/// A request to drop whatever a place still owns where the request was made
pub(super) struct DropRequest {
    kind: DropKind,
    /// Nothing is dropped unless this holds
    guard: Cond,
    /// What had been moved out of the place by then
    moves: MoveScope,
    /// The walk's state where the request was made
    scope: ScopeId,
    /// Whether the drop runs when a call or handle unwinds
    on_abort: bool,
}

/// What the ownership walk of an item leaves for [BorrowChecker::settle]
#[derive(Default)]
pub(super) struct Decisions {
    nodes: Vec<Node>,
    /// Whether each node holds, once that has been found
    values: Vec<Option<bool>>,
    not_copy: FxHashMap<(Type, ScopeId), Cond>,
    events: Vec<Event>,
    requests: Vec<DropRequest>,
    /// What is inserted at each slot, which is within the given lambda if any
    batches: Vec<(DropSlot, Option<ExprId>, Inserted)>,
    /// The effects of each call which only unwinds if its row is given an effect by then
    pub(super) unwind_rows: FxHashMap<DropSlot, Type>,
    /// Each expression to bind to a name for its drop if the condition holds
    temporaries: Vec<(ExprId, NameId, Cond)>,
    /// Each closure's `once` variable, which is `once` if the condition holds
    once: Vec<(Type, Cond)>,
    /// Each capture a closure takes by value if the condition holds. `None` once settled.
    captures: Vec<(ExprId, Option<Vec<(NameId, Cond)>>)>,
    /// The scope each local name was bound in
    pub(super) name_scopes: FxHashMap<NameId, ScopeId>,
    /// True while conditions are only tried out, so nothing found is final
    tentative: bool,
}

impl Decisions {
    fn node(&mut self, node: Node) -> Cond {
        self.nodes.push(node);
        self.values.push(None);
        Cond(self.nodes.len() as u32 + 1)
    }

    pub(super) fn not(&mut self, cond: Cond) -> Cond {
        match cond.known() {
            Some(known) => Cond::from(!known),
            None => self.node(Node::Not(cond)),
        }
    }

    pub(super) fn and(&mut self, a: Cond, b: Cond) -> Cond {
        match (a.known(), b.known()) {
            (Some(false), _) | (_, Some(false)) => Cond::FALSE,
            (Some(true), _) => b,
            (_, Some(true)) => a,
            _ if a == b => a,
            _ => self.node(Node::And(a, b)),
        }
    }

    pub(super) fn or(&mut self, a: Cond, b: Cond) -> Cond {
        match (a.known(), b.known()) {
            (Some(true), _) | (_, Some(true)) => Cond::TRUE,
            (Some(false), _) => b,
            (_, Some(false)) => a,
            _ if a == b => a,
            _ => self.node(Node::Or(a, b)),
        }
    }

    /// Whether any of the conditions holds
    pub(super) fn any(&mut self, conds: impl IntoIterator<Item = Cond>) -> Cond {
        conds.into_iter().fold(Cond::FALSE, |any, cond| self.or(any, cond))
    }
}

impl BorrowChecker<'_, '_, '_> {
    /// Whether using a value of `typ` created in `scope` moves it rather than copying it
    pub(super) fn not_copy(&mut self, typ: &Type, scope: ScopeId, locator: impl Locateable) -> Cond {
        if self.tc.is_trivially_copy(typ) {
            return Cond::FALSE;
        }
        // Types that failed to check have already reported an error
        if typ.contains_error(&self.tc.bindings) {
            return Cond::TRUE;
        }
        if !self.is_unsettled(typ) {
            return Cond::from(!self.is_copy(typ, scope, locator));
        }
        let key = (typ.follow_all(&self.tc.bindings), scope);
        if let Some(cond) = self.decisions.not_copy.get(&key) {
            return *cond;
        }
        let location = locator.locate(self.tc);
        let cond = self.decisions.node(Node::NotCopy(key.0.clone(), scope, location));
        self.decisions.not_copy.insert(key, cond);
        cond
    }

    /// True if whether `typ` is `Copy` is only known once the item has been walked
    fn is_unsettled(&self, typ: &Type) -> bool {
        let undecided = || self.tc.holds_undecided_captures(typ) || (self.assumes && self.tc.mentions_generic(typ));
        self.owns() && !self.settling && undecided()
    }

    /// Whether the given condition holds. Only known once the item has been walked.
    pub(super) fn holds(&mut self, cond: Cond) -> bool {
        if let Some(known) = cond.known() {
            return known;
        }
        let index = cond.index();
        if let Some(value) = self.decisions.values[index] {
            return value;
        }
        let value = match self.decisions.nodes[index].clone() {
            Node::NotCopy(typ, scope, location) => {
                self.settle_captures_in(&typ);
                !self.is_copy(&typ, scope, location)
            },
            Node::Not(cond) => !self.holds(cond),
            Node::And(a, b) => self.holds(a) && self.holds(b),
            Node::Or(a, b) => self.holds(a) || self.holds(b),
        };
        self.decisions.values[index] = Some(value);
        value
    }

    /// Record an error to report if `cond` holds
    pub(super) fn conflict(&mut self, cond: Cond, diagnostic: Diagnostic) {
        if !cond.is_false() {
            self.conflict_among(None, vec![(cond, diagnostic)]);
        }
    }

    /// Record errors of which the first whose condition holds is reported, see [Event::Conflict]
    pub(super) fn conflict_among(&mut self, path: Option<Place>, errors: Vec<(Cond, Diagnostic)>) {
        if errors.is_empty() {
            return;
        }
        if let Some(assigned) = &mut self.moves.assigned {
            self.decisions.events.extend(assigned.drain(..).map(Event::Assigned));
        } else if path.is_some() {
            self.moves.assigned = Some(Vec::new());
        }
        self.decisions.events.push(Event::Conflict(path, errors));
    }

    /// Request a drop where the walk is now, adding it to `batch`
    pub(super) fn request_drop(&mut self, kind: DropKind, guard: Cond, moves: MoveScope, batch: &mut Batch) {
        let (scope, on_abort) = (self.scope, matches!(batch.slot, DropSlot::OnAbort(_)));
        batch.requests.push(self.decisions.requests.len());
        self.decisions.requests.push(DropRequest { kind, guard, moves, scope, on_abort });
    }

    /// Record the drops requested to run at the slot of `batch`
    pub(super) fn record_batch(&mut self, batch: Batch) {
        if batch.requests.is_empty() {
            return;
        }
        let lambda = self.slot_lambda(batch.slot);
        self.record_batch_in(batch, lambda);
    }

    /// [Self::record_batch] for a slot within the given lambda, if any
    pub(super) fn record_batch_in(&mut self, batch: Batch, lambda: Option<ExprId>) {
        if !batch.requests.is_empty() {
            self.decisions.batches.push((batch.slot, lambda, Inserted::Drops(batch.requests)));
        }
    }

    /// Have the assignment `store` drop `place` only if `flag` is set
    pub(super) fn flag_store_drop(&mut self, store: ExprId, place: &Place, flag: NameId, location: &Location) {
        let slot = DropSlot::BeforeStore(store);
        for index in 0..self.decisions.batches.len() {
            let (at, _, Inserted::Drops(requests)) = &self.decisions.batches[index] else { continue };
            if *at != slot {
                continue;
            }
            let mut kept = Vec::new();
            for request in requests.clone() {
                let DropRequest { kind, guard, moves, scope, on_abort } = &mut self.decisions.requests[request];
                match kind {
                    DropKind::Flagged { place: other, .. } if other == place => continue,
                    DropKind::Place { place: whole, .. } if place.is_within(whole) => {
                        moves.forget_moves_of(place);
                        let flagged = DropRequest {
                            kind: DropKind::Flagged { place: place.clone(), flag },
                            guard: *guard,
                            moves: moves.clone(),
                            scope: *scope,
                            on_abort: *on_abort,
                        };
                        moves.record_move(place.clone(), location.clone(), Cond::TRUE);
                        kept.extend([request, self.decisions.requests.len()]);
                        self.decisions.requests.push(flagged);
                    },
                    _ => kept.push(request),
                }
            }
            self.decisions.batches[index].2 = Inserted::Drops(kept);
        }
    }

    /// Update `flag` before the expression of `slot` is evaluated, if `guard` holds
    pub(super) fn update_flag(&mut self, slot: DropSlot, flag: NameId, update: FlagUpdate, guard: Cond) {
        let lambda = self.slot_lambda(slot);
        self.decisions.batches.push((slot, lambda, Inserted::Flag(flag, update, guard)));
    }

    /// Record that `expr` is bound to `name` for its drop if `cond` holds
    pub(super) fn record_temporary(&mut self, expr: ExprId, name: NameId, cond: Cond) {
        self.decisions.temporaries.push((expr, name, cond));
    }

    /// Record which captures the given closure takes by value, each if its condition holds
    pub(super) fn record_captures(&mut self, lambda: ExprId, owned: Vec<(NameId, Cond)>) {
        if owned.iter().all(|(_, takes)| takes.is_true()) {
            let owned = owned.iter().map(|(name, _)| *name).collect();
            self.tc.decide_owned_captures(lambda, owned);
        } else {
            self.decisions.captures.push((lambda, Some(owned.clone())));
        }
        self.owned_captures.insert(lambda, owned);
    }

    /// Decide the captures of the closure at `index` of those left for later
    fn settle_captures(&mut self, index: usize) {
        let tentative = self.decisions.tentative;
        let (lambda, owned) = &mut self.decisions.captures[index];
        let owned = if tentative { owned.clone() } else { owned.take() };
        let (lambda, Some(owned)) = (*lambda, owned) else { return };
        let owned = owned.into_iter().filter(|(_, takes)| self.holds(*takes));
        let owned = owned.map(|(name, _)| name).collect();
        self.tc.decide_owned_captures(lambda, owned);
    }

    /// Decide the captures of each closure `typ` holds
    fn settle_captures_in(&mut self, typ: &Type) {
        for index in 0..self.decisions.captures.len() {
            let (lambda, owned) = &self.decisions.captures[index];
            if owned.is_some() && self.tc.holds_closure(typ, *lambda) {
                self.settle_captures(index);
            }
        }
    }

    /// Record that the closure with this `once` variable is a `once fn` if `cond` holds
    pub(super) fn record_once(&mut self, once: Type, cond: Cond) {
        self.decisions.once.push((once, cond));
    }

    /// Decide everything the walk of the item left open, report its errors and insert its drops
    pub(super) fn settle(&mut self) {
        for index in 0..self.decisions.captures.len() {
            self.settle_captures(index);
        }
        for (once, cond) in std::mem::take(&mut self.decisions.once) {
            let once_type = if self.holds(cond) { Type::ONCE } else { Type::MANY };
            self.tc.bind_if_unbound(&once, once_type);
        }
        for (expr, name, cond) in std::mem::take(&mut self.decisions.temporaries) {
            if self.holds(cond) {
                self.tc.current_extended_context_mut().drops_mut().name_temporary(expr, name);
            }
        }
        self.tc.item.possible_temporaries.clear();
        self.tc.item.possible_temporary_names.clear();
        self.tc.settle_once_fns();
        self.report_conflicts();
        self.build_drops();
    }

    /// Add a `Copy` parameter for each move which is otherwise an error. True if any were added.
    pub(super) fn assume_copies(&mut self) -> bool {
        if !self.assumes {
            return false;
        }
        self.decisions.tentative = true;
        let mut tried = FxHashSet::default();
        let mut assumed = false;
        while self.assume_copy_for_conflict(&mut tried) {
            assumed = true;
        }
        self.forget_tentative_answers();
        self.decisions.tentative = false;
        assumed
    }

    /// Forget what was found while conditions were only tried out
    fn forget_tentative_answers(&mut self) {
        self.decisions.values.fill(None);
        for (lambda, owned) in &self.decisions.captures {
            if owned.is_some() {
                self.tc.forget_owned_captures(*lambda);
            }
        }
    }

    /// Add a `Copy` parameter which undoes a move behind an error. False if none can be undone.
    fn assume_copy_for_conflict(&mut self, tried: &mut FxHashSet<Cond>) -> bool {
        self.forget_tentative_answers();
        for index in 0..self.decisions.events.len() {
            let Event::Conflict(_, errors) = &self.decisions.events[index] else { continue };
            let conds: Vec<_> = errors.iter().map(|(cond, _)| *cond).collect();
            let Some(cond) = conds.into_iter().find(|cond| self.holds(*cond)) else { continue };
            let mut moves = Vec::new();
            self.moves_behind(cond, true, &mut moves);
            for cond in moves {
                let Node::NotCopy(typ, scope, location) = self.decisions.nodes[cond.index()].clone() else {
                    continue;
                };
                let in_scope = self.tc.scope_implicits(scope);
                if tried.insert(cond) && self.tc.assume_copy(&typ, location, &in_scope) {
                    return true;
                }
            }
        }
        false
    }

    /// Collect each move which took place and makes `cond` hold if `holds`, or not hold otherwise
    fn moves_behind(&mut self, cond: Cond, holds: bool, moves: &mut Vec<Cond>) {
        if cond.known().is_some() {
            return;
        }
        match self.decisions.nodes[cond.index()] {
            Node::NotCopy(..) => {
                if holds && self.holds(cond) {
                    moves.push(cond);
                }
            },
            Node::Not(inner) => self.moves_behind(inner, !holds, moves),
            Node::And(a, b) | Node::Or(a, b) => {
                self.moves_behind(a, holds, moves);
                self.moves_behind(b, holds, moves);
            },
        }
    }

    fn report_conflicts(&mut self) {
        let mut reported = FxHashSet::default();
        for event in std::mem::take(&mut self.decisions.events) {
            match event {
                Event::Conflict(path, errors) => {
                    if path.as_ref().is_some_and(|path| reported.contains(path)) {
                        continue;
                    }
                    let Some((_, error)) = errors.into_iter().find(|(cond, _)| self.holds(*cond)) else { continue };
                    self.tc.compiler.accumulate(error);
                    reported.extend(path);
                },
                Event::Assigned(path) => {
                    reported.retain(|reported: &Place| !reported.is_within(&path));
                },
            }
        }
    }

    fn build_drops(&mut self) {
        let requests = std::mem::take(&mut self.decisions.requests);
        let batches = std::mem::take(&mut self.decisions.batches);
        let declared = batches.iter().filter_map(|(.., inserted)| match inserted {
            Inserted::Flag(flag, FlagUpdate::Declare, _) => Some(*flag),
            _ => None,
        });
        self.declared_flags = declared.collect();
        // A call which can't unwind after all drops nothing when it does
        let mut skipped = vec![false; requests.len()];
        for (slot, _, inserted) in &batches {
            if let Inserted::Drops(batch) = inserted
                && self.decisions.unwind_rows.get(slot).is_some_and(|row| !self.tc.row_may_unwind(row))
            {
                batch.iter().for_each(|request| skipped[*request] = true);
            }
        }
        let mut built = vec![Vec::new(); requests.len()];
        for (index, request) in requests.into_iter().enumerate() {
            if !skipped[index] {
                self.build_drop(request, &mut built[index]);
            }
        }
        for (slot, lambda, inserted) in batches {
            let statements = match inserted {
                Inserted::Drops(requests) => {
                    requests.into_iter().flat_map(|request| built[request].iter().copied()).collect()
                },
                // A flag is only kept if a drop which is built reads it
                Inserted::Flag(flag, update, guard) if self.read_flags.contains(&flag) && self.holds(guard) => {
                    vec![match update {
                        FlagUpdate::Declare => self.tc.declare_flag(flag),
                        FlagUpdate::Set => self.tc.assign_flag(flag, true),
                        FlagUpdate::Clear => self.tc.assign_flag(flag, false),
                    }]
                },
                Inserted::Flag(..) => continue,
            };
            self.record_drops(slot, lambda, statements);
        }
    }

    fn build_drop(&mut self, request: DropRequest, drops: &mut Vec<ExprId>) {
        if !self.holds(request.guard) {
            return;
        }
        let moves = request.moves.settled(|cond| self.holds(cond));
        self.moves = MoveTracker::of(moves);
        self.scope = request.scope;
        self.on_abort = request.on_abort;
        match request.kind {
            DropKind::Place { place, take_apart, cause } => self.build_place_drop(&place, take_apart, &cause, drops),
            DropKind::InFlight(expr) => self.build_in_flight_drop(expr, drops),
            DropKind::Referent(reference) => self.build_referent_drop(reference, drops),
            DropKind::Flagged { place, flag } => self.build_flagged_drop(&place, flag, drops),
        }
    }
}
