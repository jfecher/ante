//! This file has any type-checker specific code for places.
//! Places are sets of variables or values a reference may refer to like `'a` or `'(x, y)`.

use inc_complete::DbGet;
use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::Diagnostic,
    incremental::{DbHandle, GetItem, GetItemRaw, GetType, RawItem},
    iterator_extensions::mapvec,
    name_resolution::Origin,
    parser::{
        cst::{self, Expr, PlaceSegment, ReferenceKind, Segments, TopLevelItemKind, TypeDefinitionBody},
        ids::{ExprId, NameId, NameStore, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        TypeChecker, Variance,
        kinds::Kind,
        row::{
            RowEnd, RowKind, RowMatch, RowMode, canonicalize_row, construct_row, effects_before_row_variables,
            flatten_row_into, is_open,
        },
    },
};

use super::{
    TypeErrorKind,
    generics::Generic,
    implicits::PendingClosure,
    types::{ElidedPlace, FunctionType, PrimitiveType, Type, TypeBindings, TypePrinter, TypeVariableId},
};

/// Anonymous references record the scope depth they're valid in for escape analysis
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ScopeDepth(pub(crate) u32);

impl ScopeDepth {
    pub fn deeper(self) -> Self {
        Self(self.0 + 1)
    }
}

/// The depth of each place which stands for a `handle` rather than for a value
pub(super) const RESUME_HANDLE_DEPTH: ScopeDepth = ScopeDepth(u32::MAX);

/// An explicit mutability modifier on a place, as in `mut 'p` or `imm 'p`
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PlaceMode {
    Mut,
    Imm,
    /// Borrowed by a function which may run in parallel and mutate it
    ParMut,
    /// Borrowed by a function which may run in parallel and only read it
    ParImm,
}

impl PlaceMode {
    /// The mode a reference keyword applies to its place, `None` for the polymorphic `ref`
    pub fn of_reference(kind: ReferenceKind) -> Option<PlaceMode> {
        match kind {
            ReferenceKind::Ref => None,
            ReferenceKind::Mut => Some(PlaceMode::Mut),
            ReferenceKind::Imm => Some(PlaceMode::Imm),
        }
    }

    fn mutability(self) -> Mutability {
        match self {
            PlaceMode::Mut | PlaceMode::ParMut => Mutability::Mutable,
            PlaceMode::Imm | PlaceMode::ParImm => Mutability::ReadOnly,
        }
    }

    /// True for `par mut` and `par imm`
    pub fn is_par(self) -> bool {
        matches!(self, PlaceMode::ParMut | PlaceMode::ParImm)
    }

    /// The mode a `par` applies over a place with the given mode
    pub fn par(mode: Option<PlaceMode>) -> PlaceMode {
        match mode {
            Some(PlaceMode::Mut | PlaceMode::ParMut) => PlaceMode::ParMut,
            _ => PlaceMode::ParImm,
        }
    }
}

impl std::fmt::Display for PlaceMode {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            PlaceMode::Mut => write!(f, "mut"),
            PlaceMode::Imm => write!(f, "imm"),
            PlaceMode::ParMut => write!(f, "par mut"),
            PlaceMode::ParImm => write!(f, "par imm"),
        }
    }
}

/// How a reference may access a concrete place
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PlaceAccess {
    Plain { mutable: bool },
    Mode(PlaceMode),
}

impl PlaceAccess {
    fn mutability(self) -> Mutability {
        match self {
            PlaceAccess::Plain { mutable: true } => Mutability::Mutable,
            PlaceAccess::Plain { mutable: false } => Mutability::ReadOnly,
            PlaceAccess::Mode(mode) => mode.mutability(),
        }
    }
}

/// What a reference may do through a places row entry
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Mutability {
    Mutable,
    ReadOnly,
    Polymorphic,
}

impl Mutability {
    /// The mutability of a reference through any of `entries`: mutable only if all are
    pub fn join(entries: impl IntoIterator<Item = Mutability>) -> Mutability {
        entries.into_iter().fold(Mutability::Mutable, |joined, entry| match (joined, entry) {
            (Mutability::ReadOnly, _) | (_, Mutability::ReadOnly) => Mutability::ReadOnly,
            (Mutability::Polymorphic, _) | (_, Mutability::Polymorphic) => Mutability::Polymorphic,
            _ => Mutability::Mutable,
        })
    }

    /// May an entry with mutability `self` be used where one with `expected` is?
    /// Both must refer to the same place.
    pub(super) fn subtype(self, expected: Mutability, row_mode: RowMode) -> bool {
        match row_mode {
            RowMode::Exact => self == expected,
            RowMode::Coercible => match expected {
                Mutability::ReadOnly => true,
                Mutability::Mutable => self == Mutability::Mutable,
                Mutability::Polymorphic => self != Mutability::ReadOnly,
            },
        }
    }
}

/// The mutability of a flattened, followed places row entry
pub(crate) fn entry_mutability(entry: &Type) -> Mutability {
    match entry {
        Type::Place(_, access) => access.mutability(),
        Type::PlaceProjection(_, _, Some(mode)) => mode.mutability(),
        // Errors are mutable to avoid cascading diagnostics
        Type::Primitive(PrimitiveType::Error) => Mutability::Mutable,
        _ => Mutability::Polymorphic,
    }
}

/// The modifier written on an entry, if any, for printing
pub(crate) fn entry_mode(entry: &Type) -> Option<PlaceMode> {
    match entry {
        Type::Place(_, PlaceAccess::Mode(mode)) | Type::PlaceProjection(_, _, Some(mode)) => Some(*mode),
        _ => None,
    }
}

/// The modifier every entry besides open tails shares, if there are any and they all have one
fn uniform_mode(entries: &[Type]) -> Option<PlaceMode> {
    let mut entries = entries.iter().filter(|entry| !is_unbound_place(entry));
    let mode = entry_mode(entries.next()?)?;
    entries.all(|entry| entry_mode(entry) == Some(mode)).then_some(mode)
}

/// `entry` without any modifier, for rows where mutability is irrelevant like `Mutate 'p`
fn without_mode(entry: Type) -> Type {
    match entry {
        Type::Place(place, PlaceAccess::Mode(_)) => Type::Place(place, PlaceAccess::Plain { mutable: true }),
        Type::PlaceProjection(base, segments, Some(_)) if segments.is_empty() => base.as_ref().clone(),
        Type::PlaceProjection(base, segments, Some(_)) => Type::PlaceProjection(base, segments, None),
        other => other,
    }
}

/// True if `a` and `b` are the same place, ignoring how each is accessed
pub(super) fn same_place(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (Type::Place(a, _), Type::Place(b, _)) => a == b,
        (Type::PlaceProjection(a_base, a_segments, _), Type::PlaceProjection(b_base, b_segments, _)) => {
            a_base == b_base && a_segments == b_segments
        },
        (Type::PlaceProjection(base, segments, _), other) | (other, Type::PlaceProjection(base, segments, _)) => {
            segments.is_empty() && base.as_ref() == other
        },
        _ => a == b,
    }
}

/// Join two entries for the same place into one usable however either is
pub(super) fn join_entries(a: Type, b: Type) -> Type {
    // A `par` place stays `par`, and `par mut` if either entry is
    let par = |entry: &Type| entry_mode(entry).filter(|mode| mode.is_par());
    match (par(&a), par(&b)) {
        (Some(_), None) | (Some(PlaceMode::ParMut), Some(_)) => return a,
        (None, Some(_)) | (Some(_), Some(_)) => return b,
        (None, None) => (),
    }
    let (a_mutability, b_mutability) = (entry_mutability(&a), entry_mutability(&b));
    if a_mutability == b_mutability {
        // Prefer the entry without a modifier for printing
        return if entry_mode(&b).is_none() { b } else { a };
    }
    match Mutability::join([a_mutability, b_mutability]) {
        Mutability::ReadOnly if a_mutability == Mutability::ReadOnly => a,
        Mutability::ReadOnly => b,
        // Mutable and polymorphic join to the polymorphic entry
        _ if a_mutability == Mutability::Polymorphic => a,
        _ => b,
    }
}

/// What a [Place] is rooted in
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PlaceRoot {
    Variable(NameId),
    Anonymous(ExprId, ScopeDepth),
}

/// What any places row entry is rooted in, including generic and unbound places
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum EntryRoot {
    Concrete(PlaceRoot),
    Generic(Generic),
    Unbound(TypeVariableId),
}

/// A place a reference may point to, like `x.a!.b`. Concrete unless `R` is [EntryRoot].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Place<R = PlaceRoot> {
    pub root: R,
    pub segments: Vec<PlaceSegment>,
}

/// Any places row entry, which may be rooted in a generic or unbound place
pub type PlaceEntry = Place<EntryRoot>;

/// The name of field `index` of a union's variant, which no declared field has
pub(super) fn variant_field(variant: &str, index: usize) -> cst::Name {
    std::sync::Arc::new(format!("{variant}.{index}"))
}

/// The variant whose field the segment names, if it names one
fn variant_of(segment: &PlaceSegment) -> Option<&str> {
    match segment {
        // TODO: Give a variant's fields their own `PlaceSegment` instead of naming them `Variant.index`
        PlaceSegment::Field(field) => field.rsplit_once('.').map(|(variant, _)| variant),
        PlaceSegment::Unstable => None,
    }
}

impl Place {
    pub fn variable(name: NameId) -> Place {
        Place { root: PlaceRoot::Variable(name), segments: Vec::new() }
    }

    /// This place with `to` in place of `from`, if it is within `from`
    pub fn rebased(&self, from: &Place, to: &Place) -> Option<Place> {
        self.is_within(from).then(|| to.clone().project(&self.segments[from.segments.len()..]))
    }

    /// True if this place and `other` are within different variants of a union, which holds only one
    pub fn excludes(&self, other: &Place) -> bool {
        let differing = self.segments.iter().zip(&other.segments).find(|(a, b)| a != b);
        self.root == other.root
            && differing.is_some_and(|(a, b)| matches!((variant_of(a), variant_of(b)), (Some(a), Some(b)) if a != b))
    }

    /// True if this place is within a field of a union's variant
    pub fn is_within_variant(&self) -> bool {
        self.segments.iter().any(|segment| variant_of(segment).is_some())
    }

    pub fn anonymous(expr: ExprId, depth: ScopeDepth) -> Place {
        Place { root: PlaceRoot::Anonymous(expr, depth), segments: Vec::new() }
    }

    /// Return `self.field`
    pub fn field(mut self, field: cst::Name) -> Place {
        self.segments.push(PlaceSegment::Field(field));
        self
    }

    /// Return `self` followed by each of `segments`
    pub fn project(mut self, segments: &[PlaceSegment]) -> Place {
        self.segments.extend_from_slice(segments);
        self
    }

    /// `self` up to its first `!`
    pub fn stable_prefix(mut self) -> Place {
        if let Some(index) = self.segments.iter().position(|segment| *segment == PlaceSegment::Unstable) {
            self.segments.truncate(index);
        }
        self
    }

    /// Build a display name for error messages
    pub fn display_name(&self, names: &impl NameStore) -> String {
        let root = match self.root {
            PlaceRoot::Variable(name) => match names.try_get_name(name) {
                Some(name) => name.to_string(),
                // TODO: Is this reachable?
                None => "#name-not-in-context".to_string(),
            },
            PlaceRoot::Anonymous(expr, _) => format!("_{}", expr.index()),
        };
        format!("{root}{}", Segments(&self.segments))
    }
}

impl PlaceEntry {
    /// Split a flattened places row entry into its root and segments
    pub fn new(entry: &Type) -> Option<PlaceEntry> {
        let (root, segments) = match entry {
            Type::Place(place, _) => (EntryRoot::Concrete(place.root), place.segments.clone()),
            Type::PlaceProjection(base, segments, _) => match base.as_ref() {
                Type::Generic(generic) => (EntryRoot::Generic(*generic), segments.to_vec()),
                Type::Variable(id) => (EntryRoot::Unbound(*id), segments.to_vec()),
                _ => return None,
            },
            Type::Generic(generic) => (EntryRoot::Generic(*generic), Vec::new()),
            Type::Variable(id) => (EntryRoot::Unbound(*id), Vec::new()),
            _ => return None,
        };
        Some(Place { root, segments })
    }

    /// This entry as a [Place], if it is concrete
    pub fn concrete(self) -> Option<Place> {
        match self.root {
            EntryRoot::Concrete(root) => Some(Place { root, segments: self.segments }),
            _ => None,
        }
    }

    /// This entry as it is written in a places row, with the given mode
    pub fn with_mode(&self, mode: Option<PlaceMode>) -> Type {
        let segments = self.segments.clone();
        let projection = |base: Type| match (segments.is_empty(), mode) {
            (true, None) => base,
            _ => Type::PlaceProjection(Shared::new(base), Shared::new(segments.clone()), mode),
        };
        match self.root {
            EntryRoot::Concrete(root) => {
                let access = mode.map_or(PlaceAccess::Plain { mutable: true }, PlaceAccess::Mode);
                Type::Place(Place { root, segments: segments.clone() }, access)
            },
            EntryRoot::Generic(generic) => projection(Type::Generic(generic)),
            EntryRoot::Unbound(id) => projection(Type::Variable(id)),
        }
    }
}

impl From<Place> for PlaceEntry {
    fn from(place: Place) -> Self {
        Place { root: EntryRoot::Concrete(place.root), segments: place.segments }
    }
}

impl<R: PartialEq> Place<R> {
    /// Check if `self` is a descendant of `ancestor` but is not itself the ancestor.
    /// E.g. `x.a.b` is a descendant of `x.a` and `x`, but not of `x.a.b`.
    pub fn is_descendant_of(&self, ancestor: &Self) -> bool {
        self.root == ancestor.root
            && self.segments.len() > ancestor.segments.len()
            && self.segments.starts_with(&ancestor.segments)
    }

    /// True if `self` is a descendant of `place` reached only through fields, like `x.a.b` from `x`
    pub fn is_field_of(&self, place: &Self) -> bool {
        self.is_descendant_of(place) && !self.segments[place.segments.len()..].contains(&PlaceSegment::Unstable)
    }

    /// True if `self` is `place` or one of its descendants
    pub fn is_within(&self, place: &Self) -> bool {
        self == place || self.is_descendant_of(place)
    }

    /// True if `self` and `place` may refer to the same memory
    pub fn overlaps(&self, place: &Self) -> bool {
        self.is_within(place) || place.is_within(self)
    }

    /// True if mutating `mutated` may invalidate a reference to `self`
    pub fn invalidated_by(&self, mutated: &Self) -> bool {
        if self.root != mutated.root {
            return false;
        }
        let mut owned = mutated.segments.clone();
        owned.push(PlaceSegment::Unstable);
        may_be_within(&self.segments, &owned)
    }

    /// True if `self` contains a `!`
    pub fn is_unstable(&self) -> bool {
        self.segments.contains(&PlaceSegment::Unstable)
    }
}

/// True if a place with `segments` may be `region` or below it.
/// Since a place like `'p.foo!` coerces to `'p!`, this needs to be a bit more involved
/// than just checking the ancestors of two places all match. For example, mutating
/// `'p.foo` needs to invalidate `'p!`.
fn may_be_within(segments: &[PlaceSegment], region: &[PlaceSegment]) -> bool {
    let after_unstable = |segments: &[PlaceSegment]| {
        segments.iter().position(|segment| *segment == PlaceSegment::Unstable).map(|index| index + 1)
    };
    match (segments.split_first(), region.split_first()) {
        (_, None) => true,
        // An ancestor holds `region` inline only if no `!` leads to it
        (None, Some(_)) => !region.contains(&PlaceSegment::Unstable),
        (Some((segment, rest)), Some((region_segment, region_rest))) if segment == region_segment => {
            may_be_within(rest, region_rest)
        },
        (Some((PlaceSegment::Unstable, rest)), Some(_)) => match after_unstable(region) {
            Some(index) => may_be_within(rest, &region[index..]),
            None => true,
        },
        (Some(_), Some((PlaceSegment::Unstable, region_rest))) => match after_unstable(segments) {
            Some(index) => may_be_within(&segments[index..], region_rest),
            None => false,
        },
        (Some(_), Some(_)) => false,
    }
}

impl Type {
    /// Flatten every place reachable from `places` into `found`
    pub(crate) fn flatten_places_into(
        places: &[Type], found: &mut Vec<Type>, bindings: &TypeBindings, more_bindings: &TypeBindings,
    ) {
        flatten_row_into(RowKind::Places, places, found, bindings, more_bindings);
    }

    /// Flatten, follow, sort, and deduplicate `places`.
    /// Deduplication is done via exact equality rather than unification.
    pub(crate) fn canonicalize_places(
        places: &[Type], bindings: &TypeBindings, more_bindings: &TypeBindings,
    ) -> Vec<Type> {
        canonicalize_row(RowKind::Places, places, bindings, more_bindings)
    }

    /// Construct a canonicalized places row by following & deduplicating entries.
    pub(crate) fn places(list: &[Type], bindings: &TypeBindings, more_bindings: &TypeBindings) -> Type {
        construct_row(RowKind::Places, list, bindings, more_bindings)
    }

    /// `base` followed by `segments`, applied to each place `base` is bound to
    pub(crate) fn project_place(
        base: &Type, segments: &[PlaceSegment], bindings: &TypeBindings, more_bindings: &TypeBindings,
    ) -> Type {
        Type::project_place_with_mode(base, segments, None, bindings, more_bindings)
    }

    /// Apply `mode` to every entry of the places row `places`
    pub(crate) fn apply_place_mode(
        places: &Type, mode: PlaceMode, bindings: &TypeBindings, more_bindings: &TypeBindings,
    ) -> Type {
        Type::project_place_with_mode(places, &[], Some(mode), bindings, more_bindings)
    }

    /// `base` followed by `segments` and accessed through `mode` if any (which overrides any
    /// mode the base has), applied to each place `base` is bound to
    pub(crate) fn project_place_with_mode(
        base: &Type, segments: &[PlaceSegment], mode: Option<PlaceMode>, bindings: &TypeBindings,
        more_bindings: &TypeBindings,
    ) -> Type {
        if segments.is_empty() && mode.is_none() {
            return base.clone();
        }
        match base.follow_two(bindings, more_bindings) {
            Type::Place(place, access) => {
                let access = mode.map_or(access, PlaceAccess::Mode);
                Type::Place(place.project(segments), access)
            },
            Type::Places(Some(entries)) => {
                let entries = mapvec(entries.iter(), |entry| {
                    Type::project_place_with_mode(entry, segments, mode, bindings, more_bindings)
                });
                Type::places(&entries, bindings, more_bindings)
            },
            Type::PlaceProjection(inner, inner_segments, inner_mode) => {
                let segments = [inner_segments.as_slice(), segments].concat();
                Type::project_place_with_mode(&inner, &segments, mode.or(inner_mode), bindings, more_bindings)
            },
            base @ (Type::Variable(_) | Type::Generic(_)) => {
                Type::PlaceProjection(Shared::new(base), Shared::new(segments.to_vec()), mode)
            },
            // Any other type is a kind error reported elsewhere
            other => other,
        }
    }

    /// If this is a reference application, return its places argument
    pub fn reference_places(&self, bindings: &TypeBindings) -> Option<Type> {
        match self.follow(bindings) {
            Type::Application(constructor, args)
                if args.len() >= 2 && constructor.is_reference_constructor(bindings) =>
            {
                Some(args[0].clone())
            },
            _ => None,
        }
    }
}

impl<Db, Names> TypePrinter<'_, Db, Names>
where
    Db: DbGet<GetItem>,
    Names: NameStore,
{
    /// The places to print for `places`, or `None` if it is closed and empty
    pub(super) fn printed_places(&self, places: &Type) -> Option<Vec<Type>> {
        let mut entries = Type::canonicalize_places(std::slice::from_ref(places), self.bindings, &Default::default());
        if entries.is_empty() {
            return None;
        }
        entries.retain(is_printed_place);
        Some(entries)
    }

    /// The modifier every entry of `places` shares, if it has entries and they all have one
    pub(super) fn uniform_place_mode(&self, places: &Type) -> Option<PlaceMode> {
        let entries = Type::canonicalize_places(std::slice::from_ref(places), self.bindings, &Default::default());
        uniform_mode(&entries)
    }

    /// Print a place argument as ` 'p`, ` '()` if closed and empty, or ` _` if unbound and not `elidable`.
    /// If `strip_modes` is set, entries are printed without their modifiers.
    pub(super) fn fmt_place_arg(
        &mut self, places: &Type, elidable: bool, strip_modes: bool, f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        match self.printed_places(places) {
            None => write!(f, " '()"),
            Some(entries) if !entries.is_empty() => {
                write!(f, " '")?;
                self.fmt_place_entries(&entries, strip_modes, f)
            },
            Some(_) if elidable => Ok(()),
            Some(_) => write!(f, " _"),
        }
    }

    /// Print a reference's place argument, leaving it out where a signature would elide it
    pub(super) fn fmt_reference_places(
        &mut self, places: &Type, strip_modes: bool, f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        if !self.in_signature {
            return self.fmt_place_arg(places, true, strip_modes, f);
        }
        let elided = match &mut self.elided_place {
            ElidedPlace::Infer => None,
            ElidedPlace::Parameter(own) => own.take(),
            ElidedPlace::Return(place) => Some(place.clone()),
        };
        let Some(mut entries) = self.printed_places(places) else { return write!(f, " '()") };

        // A signature can't name a place of its body or one which was itself elided
        entries.retain(|entry| !matches!(entry, Type::Place(..) | Type::Generic(Generic::Elided(_))));
        let is_elided = elided.is_some_and(|place| {
            let elided = Type::canonicalize_places(&[place], self.bindings, &Default::default());
            elided.len() == entries.len() && elided.iter().zip(&entries).all(|(a, b)| same_place(a, b))
        });

        if entries.is_empty() || is_elided {
            return Ok(());
        }
        write!(f, " '")?;
        self.fmt_place_entries(&entries, strip_modes, f)
    }

    /// Print a place argument outside a reference, as ` (mut 'p)` if every entry is mutable
    pub(super) fn fmt_moded_place_arg(&mut self, places: &Type, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mode = self.uniform_place_mode(places);
        if self.in_effect && !mode.is_some_and(PlaceMode::is_par) {
            // Only `par` modes matter to an effect
            let entries = Type::canonicalize_places(std::slice::from_ref(places), self.bindings, &Default::default());
            let par = entries.iter().any(|entry| entry_mode(entry).is_some_and(PlaceMode::is_par));
            return self.fmt_place_arg(places, false, !par, f);
        }
        match mode {
            Some(mode) => {
                write!(f, " ({mode}")?;
                self.fmt_place_arg(places, false, true, f)?;
                write!(f, ")")
            },
            None => self.fmt_place_arg(places, false, false, f),
        }
    }

    /// Print the places of a `Mutate`, which are those not `par imm`
    pub(super) fn fmt_mutated_places(&mut self, places: &Type, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let none = TypeBindings::default();
        let mut entries = Type::canonicalize_places(std::slice::from_ref(places), self.bindings, &none);
        entries.retain(|entry| entry_mode(entry) != Some(PlaceMode::ParImm));
        self.fmt_place_arg(&Type::places(&entries, self.bindings, &none), false, true, f)
    }

    pub(super) fn fmt_place_entries(
        &mut self, entries: &[Type], strip_modes: bool, f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        if entries.len() == 1 {
            self.fmt_place_entry(&entries[0], strip_modes, f)
        } else {
            write!(f, "(")?;
            for (i, entry) in entries.iter().enumerate() {
                if i != 0 {
                    write!(f, ", ")?;
                }
                self.fmt_place_entry(entry, strip_modes, f)?;
            }
            write!(f, ")")
        }
    }

    /// Print a single places row entry like `x.a!` or `mut p`
    pub(super) fn fmt_place_entry(
        &mut self, entry: &Type, strip_mode: bool, f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        if let Some(mode) = entry_mode(entry).filter(|_| !strip_mode) {
            write!(f, "{mode} ")?;
        }
        match entry {
            Type::Place(atom, _) => write!(f, "{}", atom.display_name(self.names)),
            Type::PlaceProjection(base, segments, _) => {
                self.fmt_type(base, false, f)?;
                write!(f, "{}", Segments(segments))
            },
            other => self.fmt_type(other, false, f),
        }
    }
}

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    /// Flattens two places rows and matches `a`'s concrete places against `b`'s.
    /// Returns `Err` if a place both rows share is accessed incompatibly per `mutability`.
    fn match_places(
        &self, a: &Type, b: &Type, row_mode: RowMode, mutability: RowMode, new_bindings: &TypeBindings,
    ) -> Result<Option<RowMatch>, ()> {
        let mut a_list = self.collect_and_merge_places(a, new_bindings);
        let b_list = self.collect_and_merge_places(b, new_bindings);

        if a_list.iter().chain(b_list.iter()).any(|place| place.is_error()) {
            return Ok(None);
        }

        // A place is a subtype of any stable place containing it, like `'m.value <: 'm`
        if row_mode == RowMode::Coercible {
            let b_entries: Vec<_> = b_list.iter().filter_map(PlaceEntry::new).collect();
            a_list.retain(|a_place| {
                let a_place = PlaceEntry::new(a_place);
                !a_place.is_some_and(|a_place| b_entries.iter().any(|b_place| a_place.is_field_of(b_place)))
            });
        }

        let mut compatible = true;
        let m = Self::match_row_entries(a_list, b_list, |a_place, b_place| {
            let same = same_place(a_place, b_place);
            match (entry_mode(a_place), entry_mode(b_place)) {
                // A `par imm` place fits where it is `par mut`, but not the reverse
                (Some(a), Some(b)) if a.is_par() && b.is_par() && mutability == RowMode::Coercible => {
                    same && (a == b || b == PlaceMode::ParMut)
                },
                _ => {
                    if same {
                        compatible &= entry_mutability(a_place).subtype(entry_mutability(b_place), mutability);
                    }
                    same
                },
            }
        });
        if compatible { Ok(Some(m)) } else { Err(()) }
    }

    /// Row-subtype two places rows: is `a`'s actual set of places permitted by `b`'s expected set?
    fn place_subtype(
        &self, a: &Type, b: &Type, mutability: RowMode, new_bindings: &mut TypeBindings,
    ) -> Result<(), ()> {
        let Some(mut m) = self.match_places(a, b, RowMode::Coercible, mutability, new_bindings)? else { return Ok(()) };
        let sides = Self::end_sides(mutability);
        if m.b_open.is_empty() {
            self.absorb_into_projections(&mut m.b_leftover, &mut m.a_leftover, true, sides.1, new_bindings)?;
            self.bind_projections(&mut m.a_leftover, &m.b_leftover, sides.0, new_bindings)?;
        }
        self.row_subtype_generic(RowKind::Places, m, sides, new_bindings)
    }

    /// How the ends of an actual and expected places row are bound when comparing mutability per `mutability`
    fn end_sides(mutability: RowMode) -> (RowEnd, RowEnd) {
        match mutability {
            RowMode::Coercible => (RowEnd::Actual, RowEnd::Expected),
            RowMode::Exact => (RowEnd::Exact, RowEnd::Exact),
        }
    }

    /// Bind each open projection like `?t!` in `absorbers` to the `entries` ending in its segments.
    /// If `widen` is set, each absorber may still grow afterward.
    fn absorb_into_projections(
        &self, absorbers: &mut Vec<Type>, entries: &mut Vec<Type>, widen: bool, side: RowEnd,
        new_bindings: &mut TypeBindings,
    ) -> Result<(), ()> {
        for absorber in std::mem::take(absorbers) {
            let Some((end, segments)) = open_projection(&absorber) else {
                absorbers.push(absorber);
                continue;
            };

            let mut absorbed = Vec::new();
            entries.retain(|entry| match strip_segments(entry, segments) {
                Some(stripped) => {
                    absorbed.push(stripped);
                    false
                },
                None => true,
            });
            if absorbed.is_empty() {
                absorbers.push(absorber);
                continue;
            }

            if widen {
                absorbed.push(self.next_variable(Kind::Place));
            }
            self.bind_places_end(&end, &absorbed, side, new_bindings)?;
        }
        Ok(())
    }

    /// Bind and remove each open projection in `entries` using the `candidates` ending in its segments
    fn bind_projections(
        &self, entries: &mut Vec<Type>, candidates: &[Type], side: RowEnd, new_bindings: &mut TypeBindings,
    ) -> Result<(), ()> {
        for entry in std::mem::take(entries) {
            let Some((end, segments)) = open_projection(&entry) else {
                entries.push(entry);
                continue;
            };
            let stripped: Vec<_> =
                candidates.iter().filter_map(|candidate| strip_segments(candidate, segments)).collect();
            self.bind_places_end(&end, &stripped, side, new_bindings)?;
        }
        Ok(())
    }

    /// A places row with every place in `places` plus a fresh tail to widen into
    fn reopen_places(&self, places: &Type, new_bindings: &TypeBindings) -> Type {
        let mut entries = self.collect_and_merge_places(places, new_bindings);
        entries.push(self.next_variable(Kind::Place));
        Type::places(&entries, &self.bindings, new_bindings)
    }

    /// Reopen each places row in a covariant position of `typ` so a variable bound to it
    /// widens without widening `typ`. Returns `None` if there are no such rows.
    pub(super) fn reopen_covariant_places(&self, typ: &Type, new_bindings: &TypeBindings) -> Option<Type> {
        match typ {
            Type::Places(_) => Some(self.reopen_places(typ, new_bindings)),
            Type::Application(constructor, args) => {
                let constructor_type = constructor.follow_two(&self.bindings, new_bindings);
                if !constructor_type.is_reference_constructor(&self.bindings) {
                    return None;
                }
                let mut args = args.as_ref().clone();
                args[0] = self.reopen_places(&args[0], new_bindings);

                // A possibly mutable element must stay shared so stores through it widen the original
                if self.places_mutability(&args[0], new_bindings) == Mutability::ReadOnly {
                    let element = args[1].follow_two(&self.bindings, new_bindings);
                    if let Some(element) = self.reopen_covariant_places(&element, new_bindings) {
                        args[1] = element;
                    }
                }
                Some(Type::Application(constructor.clone(), Shared::new(args)))
            },
            _ => None,
        }
    }

    /// A supertype of a branch's type for later branches to widen without widening that branch
    pub(super) fn branch_join_type(&self, typ: Type) -> Type {
        let followed = typ.follow(&self.bindings);
        self.reopen_covariant_places(followed, &TypeBindings::default()).unwrap_or(typ)
    }

    /// Subtype or unify two places rows depending on `row_mode`. Mutability is compared
    /// by subtyping unless `variance` is invariant.
    pub(super) fn relate_places(
        &self, a: &Type, b: &Type, row_mode: RowMode, variance: Variance, new_bindings: &mut TypeBindings,
    ) -> Result<(), ()> {
        let mutability = if variance == Variance::Invariant { RowMode::Exact } else { RowMode::Coercible };
        match row_mode {
            RowMode::Coercible => self.place_subtype(a, b, mutability, new_bindings),
            RowMode::Exact => self.place_unify(a, b, mutability, new_bindings),
        }
    }

    /// Unify two places rows: both must end up with the same set of places.
    fn place_unify(&self, a: &Type, b: &Type, mutability: RowMode, new_bindings: &mut TypeBindings) -> Result<(), ()> {
        let Some(mut m) = self.match_places(a, b, RowMode::Exact, mutability, new_bindings)? else { return Ok(()) };
        let sides = Self::end_sides(mutability);
        if m.b_open.is_empty() {
            self.absorb_into_projections(&mut m.b_leftover, &mut m.a_leftover, false, sides.1, new_bindings)?;
        }
        if m.a_open.is_empty() {
            self.absorb_into_projections(&mut m.a_leftover, &mut m.b_leftover, false, sides.0, new_bindings)?;
        }
        if m.b_open.is_empty() {
            self.bind_projections(&mut m.a_leftover, &[], sides.0, new_bindings)?;
        }
        if m.a_open.is_empty() {
            self.bind_projections(&mut m.b_leftover, &[], sides.1, new_bindings)?;
        }
        self.row_unify_places(m, sides, new_bindings)
    }

    /// True if the unbound `variable` is itself an entry of `places`
    pub(super) fn places_entry_is(&self, places: &Type, variable: TypeVariableId, new_bindings: &TypeBindings) -> bool {
        let mut entries = Vec::new();
        Type::flatten_places_into(std::slice::from_ref(places), &mut entries, &self.bindings, new_bindings);
        entries.contains(&Type::Variable(variable))
    }

    /// Flatten, follow, sort, and deduplicate the places in `places`
    fn collect_and_merge_places(&self, places: &Type, new_bindings: &TypeBindings) -> Vec<Type> {
        match places.follow_two(&self.bindings, new_bindings) {
            typ @ (Type::Places(_)
            | Type::PlaceProjection(..)
            | Type::Place(..)
            | Type::Generic(_)
            | Type::Variable(_)) => Type::canonicalize_places(std::slice::from_ref(&typ), &self.bindings, new_bindings),
            // Any remaining variant should be a kind error emitted elsewhere
            _ => Vec::new(),
        }
    }

    /// `Mutate places`
    pub(super) fn mutate_effect(&self, places: Type) -> Type {
        // Whether a mutated place is mutable was checked already
        let none = TypeBindings::default();
        let entries = mapvec(Type::canonicalize_places(&[places], &self.bindings, &none), without_mode);
        self.mutate_of(Type::places(&entries, &self.bindings, &none))
    }

    /// `Mutate places`, keeping the modes of `places`
    pub(super) fn mutate_of(&self, places: Type) -> Type {
        let mutate = Type::UserDefined(Origin::TopLevelDefinition(self.mutate_name));
        Type::Application(Shared::new(mutate), Shared::new(vec![places]))
    }

    /// If `effect` is `Mutate 'p`, return `'p` as it is written
    fn mutate_argument<'t>(&'t self, effect: &'t Type) -> Option<&'t Type> {
        let Type::Application(constructor, args) = effect.follow(&self.bindings) else { return None };
        match constructor.follow(&self.bindings) {
            Type::UserDefined(Origin::TopLevelDefinition(name)) if *name == self.mutate_name => args.first(),
            _ => None,
        }
    }

    /// True if `effect` is a `Mutate` effect
    pub(super) fn is_mutate(&self, effect: &Type) -> bool {
        self.mutate_argument(effect).is_some()
    }

    /// If `effect` is `Mutate 'p`, return `'p`
    pub(super) fn mutated_places(&self, effect: &Type) -> Option<Type> {
        self.mutate_argument(effect).map(|places| self.without_par_imm(places))
    }

    /// The places row without its `par imm` entries, which can't be mutated through
    fn without_par_imm(&self, places: &Type) -> Type {
        let none = TypeBindings::default();
        if !self.mentions_mode(places, |mode| mode == PlaceMode::ParImm, &none) {
            return places.clone();
        }
        let mut entries = Type::canonicalize_places(std::slice::from_ref(places), &self.bindings, &none);
        entries.retain(|entry| entry_mode(entry) != Some(PlaceMode::ParImm));
        Type::places(&entries, &self.bindings, &none)
    }

    /// True if `is_mode` holds for the mode of an entry of the places row
    fn mentions_mode(
        &self, places: &Type, is_mode: impl Fn(PlaceMode) -> bool + Copy, new_bindings: &TypeBindings,
    ) -> bool {
        match places.follow_two(&self.bindings, new_bindings) {
            Type::Place(_, PlaceAccess::Mode(found)) | Type::PlaceProjection(_, _, Some(found)) => is_mode(found),
            Type::Places(Some(entries)) => entries.iter().any(|entry| self.mentions_mode(entry, is_mode, new_bindings)),
            _ => false,
        }
    }

    /// Each entry of a places row along with its mode
    pub(super) fn moded_entries(&self, places: &Type) -> Vec<(PlaceEntry, Option<PlaceMode>)> {
        let none = TypeBindings::default();
        let entries = Type::canonicalize_places(std::slice::from_ref(places), &self.bindings, &none);
        entries.iter().filter_map(|entry| Some((PlaceEntry::new(entry)?, entry_mode(entry)))).collect()
    }

    /// True if an effect's place argument `a` may be used as `b` by naming only some of `b`'s `par` places
    pub(super) fn par_borrows_within(&self, a: &Type, b: &Type, new_bindings: &TypeBindings) -> bool {
        let a = a.follow_two(&self.bindings, new_bindings);
        let b = b.follow_two(&self.bindings, new_bindings);
        if !a.is_place_row() && !b.is_place_row() {
            return false;
        }
        let empty = matches!(&a, Type::Places(entries) if entries.as_ref().is_none_or(|entries| entries.is_empty()));
        empty
            || self.mentions_mode(&a, PlaceMode::is_par, new_bindings)
            || self.mentions_mode(&b, PlaceMode::is_par, new_bindings)
    }

    /// True if `constructor` is an effect other than `Mutate`
    pub(super) fn is_handled_effect(&self, constructor: &Type) -> bool {
        let Some((name, _)) = constructor.definition_head(&self.bindings) else { return false };
        let (item, _) = GetItem(name.top_level_item).get(self.compiler);
        name != self.mutate_name && item.type_definition().is_some_and(|definition| definition.kind.is_effect())
    }

    /// The type of each operation of the effect, or `None` if the effect is not known yet
    fn effect_operations(&self, effect: &Type) -> Option<Vec<Type>> {
        let constructor = match effect.follow(&self.bindings) {
            Type::Application(constructor, _) => constructor.follow(&self.bindings),
            other => other,
        };
        let name = match constructor {
            Type::UserDefined(Origin::TopLevelDefinition(name)) => *name,
            Type::Variable(_) | Type::Generic(_) => return None,
            _ => return Some(Vec::new()),
        };
        let (item, _) = GetItem(name.top_level_item).get(self.compiler);
        let Some(cst::TypeDefinitionBody::Struct(operations)) =
            item.type_definition().map(|definition| &definition.body)
        else {
            return Some(Vec::new());
        };
        Some(mapvec(operations, |(operation, _)| {
            GetType(TopLevelName::new(name.top_level_item, *operation)).get(self.compiler)
        }))
    }

    /// True if a handler of the effect may resume the code performing it
    pub(super) fn effect_may_resume(&self, effect: &Type) -> bool {
        let returns = |operation: &Type| !matches!(operation.ignore_forall(), Type::Function(function) if matches!(function.return_type, Type::Primitive(PrimitiveType::Never)));
        self.effect_operations(effect).is_none_or(|operations| operations.iter().any(returns))
    }

    /// True if the effect is known to have no operations, so performing it uses no handler
    pub(super) fn effect_has_no_operations(&self, effect: &Type) -> bool {
        self.effect_operations(effect).is_some_and(|operations| operations.is_empty())
    }

    /// Every place mutated by a `Mutate` effect in the effect row `effects`
    pub(super) fn mutated_entries(&self, effects: &Type) -> Vec<PlaceEntry> {
        let effects = self.collect_effects(effects, &TypeBindings::default());
        let mutated = effects.iter().filter_map(|effect| self.mutated_places(effect));
        mutated.flat_map(|places| self.place_entries(&places)).collect()
    }

    /// Every `par mut` place mutated by a `Mutate` effect in the effect row `effects`
    pub(super) fn par_mutated_entries(&self, effects: &Type) -> Vec<PlaceEntry> {
        let effects = self.collect_effects(effects, &TypeBindings::default());
        let mutated = effects.iter().filter_map(|effect| self.mutated_places(effect));
        let entries = mutated.flat_map(|places| self.moded_entries(&places));
        entries.filter(|(_, mode)| *mode == Some(PlaceMode::ParMut)).map(|(entry, _)| entry).collect()
    }

    /// Split `effects` into the row that applies now and the entries only this function's boundary can decide
    pub(super) fn split_deferred_effects(&self, effects: &Type) -> (Type, Vec<Type>) {
        let none = TypeBindings::default();
        let mut now = Vec::new();
        let mut deferred = Vec::new();

        let open = || self.collect_effects(&self.current_effect_row, &none).iter().any(is_open);
        for entry in self.collect_effects(effects, &none) {
            match (self.mutated_places(&entry), entry) {
                (Some(places), _) => {
                    // A generic place is named by a signature, so it is never local
                    let places = self.collect_and_merge_places(&places, &none);
                    let (generic, local) = places.into_iter().partition(|place| {
                        PlaceEntry::new(place).is_some_and(|place| matches!(place.root, EntryRoot::Generic(_)))
                    });
                    self.push_mutate(&mut now, self.unmutated_places(generic, &self.current_effect_row));
                    self.push_mutate(&mut deferred, local);
                },
                (None, entry @ Type::Variable(_)) => deferred.push(entry),
                (None, entry @ Type::Generic(_)) if open() => deferred.push(entry),
                (None, entry) => now.push(entry),
            }
        }
        (Type::effects(&now, &self.bindings, &none), deferred)
    }

    /// Push `Mutate places` onto `effects` unless `places` is empty
    fn push_mutate(&self, effects: &mut Vec<Type>, places: Vec<Type>) {
        if !places.is_empty() {
            effects.push(self.mutate_effect(Type::places(&places, &self.bindings, &TypeBindings::default())));
        }
    }

    /// Each of `places` not within a place `effects` already mutates
    fn unmutated_places(&self, mut places: Vec<Type>, effects: &Type) -> Vec<Type> {
        if places.is_empty() {
            return places;
        }
        let mutated = self.mutated_entries(effects);
        places.retain(|place| !PlaceEntry::new(place).is_some_and(|place| mutated.iter().any(|m| place.is_within(m))));
        places
    }

    /// Apply a body's deferred effects to its function's row, handling each Mutate of a place it
    /// doesn't mention.
    ///
    /// If implicits_delayed is true, a row still open may be the effects of a dictionary yet to be
    /// found, which can turn out to mutate a local. Those rows are returned to be discharged with
    /// [Self::discharge_delayed_effects] once the implicits are resolved.
    pub(super) fn discharge_effects(
        &mut self, mut deferred: Vec<Type>, function: &FunctionType, lambda: ExprId, implicits_delayed: bool,
    ) -> Vec<Type> {
        let mut delayed = Vec::new();
        if implicits_delayed {
            // A deferred variable may since have been bound to a row with an open end of its own
            let none = TypeBindings::default();
            let entries = Type::canonicalize_effects(&deferred, &self.bindings, &none);
            (delayed, deferred) = entries.into_iter().partition(|entry| matches!(entry, Type::Variable(_)));
        }
        self.discharge_delayed_effects(deferred, function, lambda);
        delayed
    }

    /// Discharge the rows [Self::discharge_effects] left for after the function's implicits were resolved
    pub(super) fn discharge_delayed_effects(&mut self, deferred: Vec<Type>, function: &FunctionType, lambda: ExprId) {
        if deferred.is_empty() {
            return;
        }
        let none = TypeBindings::default();
        let row = self.collect_effects(&function.effects, &none);
        let closed = !row.iter().any(is_open);

        let mut mentioned = None;
        let mut kept = Vec::new();
        let mut mutated = Vec::new();
        for entry in Type::canonicalize_effects(&deferred, &self.bindings, &none) {
            match (self.mutated_places(&entry), entry) {
                (Some(places), _) => {
                    let mentioned = mentioned.get_or_insert_with(|| self.mentioned_places(function, lambda));
                    let mut places = self.collect_and_merge_places(&places, &none);

                    // A closed row can't name an inferred place, nor can an impl name its method's places
                    let is_impl_method = self.is_impl_method(lambda);
                    places.retain(|place| {
                        PlaceEntry::new(place).is_some_and(|place| {
                            let unnameable = match place.root {
                                EntryRoot::Unbound(_) => true,
                                EntryRoot::Generic(Generic::Elided(_)) => is_impl_method,
                                _ => false,
                            };
                            mentioned.iter().any(|m| place.overlaps(m)) && !(closed && unnameable)
                        })
                    });
                    mutated.extend(self.unmutated_places(places, &function.effects));
                },
                // An unbound open end in a closed row performs no effects
                (None, Type::Variable(id)) if closed => {
                    let location = self.current_extended_context().expr_location(lambda);
                    self.try_default_effect_to_pure(id, location);
                },
                (None, entry) => kept.push(entry),
            }
        }
        // A Mutate joins an open row as a new entry, since unifying it with another would bind its unbound places
        if !mutated.is_empty() {
            let mutate = self.mutate_effect(Type::places(&mutated, &self.bindings, &none));
            let mut new_bindings = TypeBindings::default();
            let joined = row.iter().find(|entry| is_open(entry)).is_some_and(|end| {
                let entries = [mutate.clone(), self.next_variable(Kind::Effect)];
                self.bind_row_end(RowKind::Effects, end, &entries, &mut new_bindings).is_ok()
            });
            if joined {
                self.bindings.extend(new_bindings);
            } else {
                kept.push(mutate);
            }
        }

        effects_before_row_variables(&mut kept);
        let kept = Type::effects(&kept, &self.bindings, &none);
        self.unify(&kept, &function.effects, TypeErrorKind::Effects, lambda);
    }

    /// Every place a function's type mentions, including those of each variable it captures
    fn mentioned_places(&self, function: &FunctionType, lambda: ExprId) -> Vec<PlaceEntry> {
        let captures = self.lambda_free_vars(lambda, None);

        let mut entries = Vec::new();
        for parameter in &function.parameters {
            self.collect_place_entries(&parameter.typ, &mut entries);
        }
        self.collect_place_entries(&function.return_type, &mut entries);
        for name in &captures.free_vars {
            entries.push(self.binding_place(*name).into());
            if let Some(typ) = self.name_types.get(name) {
                self.collect_place_entries(typ, &mut entries);
            }
        }
        entries
    }

    /// Collect the places the environment of a lambda which hasn't decided it yet will hold
    fn collect_pending_capture_places(&self, closure: &PendingClosure, out: &mut Vec<PlaceEntry>) {
        for name in self.lambda_free_vars(closure.lambda, closure.self_name).free_vars {
            let owned = closure.is_move || closure.owned.as_ref().is_some_and(|owned| owned.contains(&name));
            if !owned {
                out.push(self.binding_place(name).into());
            }
            if let Some(typ) = self.name_types.get(&name) {
                self.collect_place_entries(typ, out);
            }
        }
    }

    /// [Self::collect_pending_capture_places] for the rows of those places
    fn collect_pending_capture_rows(&self, closure: &PendingClosure, out: &mut Vec<Type>) {
        for name in self.lambda_free_vars(closure.lambda, closure.self_name).free_vars {
            let owned = closure.is_move || closure.owned.as_ref().is_some_and(|owned| owned.contains(&name));
            if !owned {
                out.push(PlaceEntry::from(self.binding_place(name)).with_mode(None));
            }
            if let Some(typ) = self.name_types.get(&name) {
                self.collect_place_rows(typ, out);
            }
        }
    }

    /// Recursively collect every places row entry reachable from `typ`
    pub(super) fn collect_place_entries(&self, typ: &Type, out: &mut Vec<PlaceEntry>) {
        match typ.follow(&self.bindings) {
            // A reference's place may also be a lone generic or variable
            Type::Application(constructor, args)
                if args.len() == 2 && constructor.is_reference_constructor(&self.bindings) =>
            {
                out.extend(self.place_entries(&args[0]));
                self.collect_place_entries(&args[1], out);
            },
            // A resume refers to what it captures through its places alone
            Type::Application(constructor, args) if constructor.is_resume_env(&self.bindings) => {
                args.first().into_iter().for_each(|places| self.collect_place_entries(places, out));
            },
            Type::Application(constructor, args) => {
                self.collect_place_entries(constructor, out);
                for arg in args.iter() {
                    self.collect_place_entries(arg, out);
                }
            },
            Type::Tuple(elements) => {
                for element in elements.iter() {
                    self.collect_place_entries(element, out);
                }
            },
            Type::Places(_) | Type::Place(..) | Type::PlaceProjection(..) => out.extend(self.place_entries(typ)),
            Type::Forall(_, typ) => self.collect_place_entries(typ, out),
            // Mutating a place doesn't need it to still be alive
            Type::Effects(effects) => {
                if let Some(effects) = effects.as_ref() {
                    for effect in effects.iter() {
                        if self.mutated_places(effect).is_none() {
                            self.collect_place_entries(effect, out);
                        }
                    }
                }
            },
            // A function holds its environment's places plus whatever its result may refer to
            Type::Function(function) => {
                self.collect_environment_entries(function, out);
                self.collect_place_entries(&function.effects, out);

                // TODO: This keeps tests working but seems like a hack, investigate further
                let mut supplied = Vec::new();
                for parameter in &function.parameters {
                    self.collect_place_entries(&parameter.typ, &mut supplied);
                }
                let mut returned = Vec::new();
                self.collect_place_entries(&function.return_type, &mut returned);
                out.extend(returned.into_iter().filter(|entry| !supplied.contains(entry)));
            },
            Type::Primitive(_) | Type::Generic(_) | Type::Variable(_) | Type::UserDefined(_) | Type::U32(_) => (),
        }
    }

    /// Collect each place the environment of `function` may refer to
    pub(super) fn collect_environment_entries(&self, function: &FunctionType, out: &mut Vec<PlaceEntry>) {
        let closures = self.pending_closures_of(&function.environment);
        if closures.is_empty() {
            self.collect_place_entries(&function.environment, out);
        }
        for closure in closures {
            self.collect_pending_capture_places(closure, out);
        }
    }

    /// Collect every places row reachable from `typ`, as [Self::collect_place_entries] does for their entries
    pub(super) fn collect_place_rows(&self, typ: &Type, out: &mut Vec<Type>) {
        match typ.follow(&self.bindings) {
            Type::Application(constructor, args) if constructor.is_resume_env(&self.bindings) => {
                args.first().into_iter().for_each(|places| self.collect_place_rows(places, out));
            },
            Type::Application(constructor, args) => {
                self.collect_place_rows(constructor, out);
                let lone = self.lone_place_arguments(constructor, args);
                for (index, arg) in args.iter().enumerate() {
                    if lone.contains(&index) {
                        out.push(arg.clone());
                    } else {
                        self.collect_place_rows(arg, out);
                    }
                }
            },
            Type::Tuple(elements) => {
                for element in elements.iter() {
                    self.collect_place_rows(element, out);
                }
            },
            Type::Places(_) | Type::Place(..) | Type::PlaceProjection(..) => out.push(typ.clone()),
            Type::Forall(_, typ) => self.collect_place_rows(typ, out),
            Type::Effects(effects) => {
                for effect in effects.iter().flat_map(|effects| effects.iter()) {
                    if self.mutated_places(effect).is_none() {
                        self.collect_place_rows(effect, out);
                    }
                }
            },
            Type::Function(function) => {
                let closures = self.pending_closures_of(&function.environment);
                if closures.is_empty() {
                    self.collect_place_rows(&function.environment, out);
                }
                for closure in closures {
                    self.collect_pending_capture_rows(closure, out);
                }
                self.collect_place_rows(&function.effects, out);
                self.collect_place_rows(&function.return_type, out);
            },
            Type::Primitive(_) | Type::Generic(_) | Type::Variable(_) | Type::UserDefined(_) | Type::U32(_) => (),
        }
    }

    /// The index of each argument of `constructor` which is a lone generic or variable standing for a place
    fn lone_place_arguments(&self, constructor: &Type, args: &[Type]) -> Vec<usize> {
        let is_lone = |arg: &Type| matches!(arg.follow(&self.bindings), Type::Generic(_) | Type::Variable(_));
        if !args.iter().any(is_lone) {
            return Vec::new();
        }
        let Some(Kind::TypeConstructorComplex { params, .. }) =
            constructor.follow(&self.bindings).constructor_kind(self.compiler)
        else {
            return Vec::new();
        };
        let is_place = |index: &usize| params.get(*index) == Some(&Kind::Place) && is_lone(&args[*index]);
        (0..args.len()).filter(is_place).collect()
    }

    /// Each place `typ` refers to only as a `par` place
    pub(super) fn par_only_entries(&self, typ: &Type) -> Vec<PlaceEntry> {
        let none = TypeBindings::default();
        let mut rows = Vec::new();
        self.collect_place_rows(typ, &mut rows);
        let entries = Type::canonicalize_places(&rows, &self.bindings, &none);
        let is_par = |entry: &&Type| entry_mode(entry).is_some_and(PlaceMode::is_par);
        let plain: Vec<_> = entries.iter().filter(|entry| !is_par(entry)).filter_map(PlaceEntry::new).collect();
        let par = entries.iter().filter(is_par).filter_map(PlaceEntry::new);
        par.filter(|entry| !plain.contains(entry)).collect()
    }

    /// Collect the places of each resume environment within typ
    pub(super) fn collect_resume_places(&self, typ: &Type, out: &mut Vec<Type>) {
        typ.for_each_subterm(&self.bindings, &mut |subterm, bindings| match subterm {
            Type::Application(constructor, args) if constructor.is_resume_env(bindings) => {
                out.extend(args.first().cloned());
            },
            Type::Forall(_, body) => self.collect_resume_places(body, out),
            _ => (),
        });
    }

    /// Every entry of the places row `places`
    pub(super) fn place_entries(&self, places: &Type) -> Vec<PlaceEntry> {
        let mut flattened = Vec::new();
        Type::flatten_places_into(
            std::slice::from_ref(places),
            &mut flattened,
            &self.bindings,
            &TypeBindings::default(),
        );
        flattened.iter().filter_map(PlaceEntry::new).collect()
    }

    /// Returns the set of places a reference to the given expression may refer to.
    /// This is generally either a single variable or an anonymous place.
    pub(super) fn infer_place(&self, expr: ExprId) -> Type {
        match &self.current_extended_context()[expr] {
            Expr::Variable(path) => match self.path_origin(*path) {
                Some(Origin::Local(name)) => self.open_place(self.binding_place(name)),
                // TODO: Track places for globals
                _ => self.next_variable(Kind::Place),
            },
            Expr::MemberAccess(access) if !self.is_reference_or_pointer(access.object) => {
                match self.try_build_move_path(expr) {
                    Some(path) => self.open_place(path),
                    None => self.infer_place(access.object),
                }
            },
            Expr::TypeAnnotation(annotation) => self.infer_place(annotation.lhs),
            // A diverging expr may be coerced to any place
            _ if self.expr_types.get(&expr).is_some_and(|t| self.diverges(t)) => self.next_variable(Kind::Place),
            // Otherwise we have a temporary like `ref my_call ()` or a field of a reference
            _ => self.open_place(Place::anonymous(expr, self.current_scope_depth())),
        }
    }

    /// True if `expr` has a reference or pointer type
    fn is_reference_or_pointer(&self, expr: ExprId) -> bool {
        self.expr_types.get(&expr).is_some_and(|typ| typ.reference_or_pointer_element(&self.bindings).is_some())
    }

    /// The type a pattern on a value of type `typ` matches, looking through a reference
    pub(super) fn matched_type(&self, typ: &Type) -> Type {
        typ.reference_element(&self.bindings).map_or_else(|| typ.clone(), |(_, element)| element)
    }

    /// The reference or shared value a pattern on a value of type `typ` matches through, if any
    pub(super) fn matched_reference(&self, typ: &Type) -> Option<MatchedReference> {
        let places = match typ.reference_element(&self.bindings) {
            Some((places, element)) => self.shared_contents_places(&element, Some(&places)).unwrap_or(places),
            None => self.shared_contents_places(typ, None)?,
        };
        Some(MatchedReference { places })
    }

    /// The places of the underlying value of a shared `typ`, given the place `outer` of the shared value if known
    pub(super) fn shared_contents_places(&self, typ: &Type, outer: Option<&Type>) -> Option<Type> {
        let mutable = self.shared_mutability(typ)?;
        let none = TypeBindings::default();
        let outer = outer.map(|outer| Type::project_place(outer, &[PlaceSegment::Unstable], &self.bindings, &none));
        if !mutable {
            let outer = outer.unwrap_or_else(|| self.next_variable(Kind::Place));
            return Some(Type::apply_place_mode(&outer, PlaceMode::Imm, &self.bindings, &none));
        }
        let implicit_place = typ.definition_head(&self.bindings).and_then(|(_, args)| args?.last().cloned());
        let entries: Vec<_> = outer.into_iter().chain(implicit_place).collect();
        Some(Type::places(&entries, &self.bindings, &none))
    }

    /// The type of `field` reached through `reference`, which is unstable inside a union's payload
    pub(super) fn field_through_reference(&self, reference: &MatchedReference, field: Type, unstable: bool) -> Type {
        let places = if unstable {
            Type::project_place(&reference.places, &[PlaceSegment::Unstable], &self.bindings, &TypeBindings::default())
        } else {
            reference.places.clone()
        };
        Type::reference(places, field)
    }

    /// The types `fields` of a `matched` constructor are bound at, reached through `reference` if any
    pub(super) fn fields_through_reference(
        &self, matched: &Type, reference: Option<&MatchedReference>, fields: Vec<Type>,
    ) -> Vec<Type> {
        let Some(reference) = reference else { return fields };
        let payload_count = match self.union_common_field_count(matched) {
            Some(common) => fields.len().saturating_sub(common),
            None => 0,
        };
        let fields = fields.into_iter().enumerate();
        mapvec(fields, |(i, field)| self.field_through_reference(reference, field, i < payload_count))
    }

    /// If `typ` is a union of more than one variant, return how many `with` fields it has
    pub(super) fn union_common_field_count(&self, typ: &Type) -> Option<usize> {
        let name = match typ.follow(&self.bindings) {
            Type::Application(constructor, _) => match constructor.follow(&self.bindings) {
                Type::UserDefined(Origin::TopLevelDefinition(name)) => *name,
                _ => return None,
            },
            Type::UserDefined(Origin::TopLevelDefinition(name)) => *name,
            _ => return None,
        };
        let RawItem(item, _) = GetItemRaw(name.top_level_item).get(self.compiler);
        match &item.kind {
            TopLevelItemKind::TypeDefinition(definition) if definition.name == name.local_name_id => {
                match &definition.body {
                    TypeDefinitionBody::Enum(variants, common) if variants.len() > 1 => Some(common.len()),
                    _ => None,
                }
            },
            _ => None,
        }
    }

    /// A places row containing just `atom` plus a fresh open tail
    pub(crate) fn open_place(&self, atom: Place) -> Type {
        let fresh = self.next_variable(Kind::Place);
        Type::places(&[self.place_entry(atom), fresh], &self.bindings, &TypeBindings::default())
    }

    /// The variable for the places the resumes of the handle with this body may not outlive, along
    /// with the effects the handle itself performs
    pub(super) fn resume_site(&self, handle_body: ExprId) -> Option<(Type, Type)> {
        self.item.resume_sites.get(&handle_body).cloned()
    }

    pub(super) fn is_resume_site(&self, handle_body: ExprId) -> bool {
        self.item.resume_sites.contains_key(&handle_body)
    }

    /// The place standing for the handle at this index of [Self::resume_handles] in the type of its resume
    pub(super) fn resume_handle_place(index: usize) -> Type {
        let handle = Place::anonymous(ExprId::new(index as u32), RESUME_HANDLE_DEPTH);
        Type::Place(handle, PlaceAccess::Plain { mutable: false })
    }

    /// The place standing for the handlers the resumes of the handle with this body rely on, which
    /// live as long as a variable declared at the given scope
    pub(super) fn resume_place(&self, handle_body: ExprId, scope: ScopeDepth) -> Type {
        self.place_entry(Place::anonymous(handle_body, scope))
    }

    /// True if nothing in the given effect row needs a handler. Mutating a place is not handled. An
    /// effect variable only stands for effects if an item is generic over it, which takes its type
    /// mentioning the variable more than once. Any other variable is made pure when the item is
    /// generalized.
    pub(super) fn performs_no_effects(&self, effects: &Type) -> bool {
        let effects = self.collect_effects(effects, &TypeBindings::default());
        effects.iter().all(|effect| match effect {
            Type::Variable(id) => self.effect_variable_is_pure(*id),
            effect => self.is_mutate(effect),
        })
    }

    /// True unless an item is generic over this effect variable
    pub(super) fn effect_variable_is_pure(&self, id: TypeVariableId) -> bool {
        !self.item_types.values().any(|typ| typ.count_unification_var_occurrences(id, &self.bindings) > 1)
    }

    /// Adds the entries to the places row which the given variable stands for. The variable may
    /// have been unified with that of another handle which is already decided.
    pub(super) fn bind_places(&mut self, places: &Type, entries: &[Type]) {
        let &Type::Variable(id) = places else { return };
        for owner in self.row_owners(id) {
            let mut row = entries.to_vec();
            row.extend(self.bindings.get(&owner).cloned());
            let row = Type::places(&row, &self.bindings, &TypeBindings::default());
            self.bindings.insert(owner, row);
        }
    }

    /// The variables whose bindings decide the row id stands for. Unified rows share their open
    /// ends, so an entry added to one of those is seen by every such row, while one added to the
    /// binding of id is seen only by id. A row with no open end is decided by id itself.
    fn row_owners(&self, id: TypeVariableId) -> Vec<TypeVariableId> {
        match self.bindings.get(&id) {
            Some(Type::Variable(next)) => self.row_owners(*next),
            Some(Type::Places(Some(row))) => {
                let ends = row.iter().filter_map(|entry| match entry {
                    Type::Variable(end) => Some(*end),
                    _ => None,
                });
                let owners = ends.flat_map(|end| self.row_owners(end)).collect::<Vec<_>>();
                if owners.is_empty() { vec![id] } else { owners }
            },
            _ => vec![id],
        }
    }

    /// The row entry for `atom`, mutable if it is rooted in a `var`
    fn place_entry(&self, atom: Place) -> Type {
        let access = PlaceAccess::Plain { mutable: self.place_root_is_mutable(&atom) };
        Type::Place(atom, access)
    }

    /// The place a `'x` in a type names when `x` is the local variable `name`
    pub(super) fn local_place(&self, name: NameId) -> Type {
        self.place_entry(self.binding_place(name))
    }

    /// True if `place` is rooted in a `var`
    fn place_root_is_mutable(&self, place: &Place) -> bool {
        match place.root {
            PlaceRoot::Variable(name) => self.current_extended_context().is_mutable_name(name),
            PlaceRoot::Anonymous(..) => false,
        }
    }

    /// `kind places element`, e.g. `ref (mut places) element` for `mut`
    pub(super) fn reference_type(&self, kind: ReferenceKind, places: Type, element: Type) -> Type {
        let places = match PlaceMode::of_reference(kind) {
            Some(mode) => Type::apply_place_mode(&places, mode, &self.bindings, &TypeBindings::default()),
            None => places,
        };
        Type::reference(places, element)
    }

    /// What a reference through `places` may do: mutate only if every entry is mutable.
    /// Unbound places are ignored since they may still be constrained, see [Self::constrain_mutable].
    pub(super) fn places_mutability(&self, places: &Type, new_bindings: &TypeBindings) -> Mutability {
        let entries = self.collect_and_merge_places(places, new_bindings);
        Mutability::join(entries.iter().filter(|entry| !is_unbound_place(entry)).map(entry_mutability))
    }

    /// The modifier every entry of `places` shares, if it has entries and they all have one
    pub(super) fn uniform_mode(&self, places: &Type) -> Option<PlaceMode> {
        uniform_mode(&self.collect_and_merge_places(places, &TypeBindings::default()))
    }

    /// Constrain each unbound place in `places` to be mutable since a reference through it was mutated
    pub(super) fn constrain_mutable(&mut self, places: &Type) {
        let mut new_bindings = TypeBindings::default();
        for entry in self.collect_and_merge_places(places, &new_bindings) {
            if is_unbound_place(&entry) {
                // Can only fail if the variable is already bound, which `entry` isn't
                let _ = self.constrain_place_variable(&entry, PlaceMode::Mut, &mut new_bindings);
            }
        }
        self.bindings.extend(new_bindings);
    }

    /// Bind the unbound variable at the root of `entry` so every place it later grows to has `mode`
    fn constrain_place_variable(
        &self, entry: &Type, mode: PlaceMode, new_bindings: &mut TypeBindings,
    ) -> Result<(), ()> {
        let base = match entry {
            Type::PlaceProjection(base, ..) => base.as_ref(),
            other => other,
        };
        let Type::Variable(id) = base.follow_two(&self.bindings, new_bindings) else { return Err(()) };
        let fresh = self.next_variable(Kind::Place);
        let constrained = Type::PlaceProjection(Shared::new(fresh), Shared::new(Vec::new()), Some(mode));
        new_bindings.insert(id, Type::Places(Some(Shared::new(vec![constrained]))));
        Ok(())
    }

    /// Bind the open end `end` of a places row to `entries`. If `end` has a mode, each entry must be
    /// usable with it: for an `Expected` end the entries are actual places, otherwise they're expected.
    pub(super) fn bind_places_end(
        &self, end: &Type, entries: &[Type], side: RowEnd, new_bindings: &mut TypeBindings,
    ) -> Result<(), ()> {
        let (base, mode) = match end {
            Type::PlaceProjection(base, segments, Some(mode)) if segments.is_empty() => (base.as_ref(), *mode),
            _ => return self.bind_row_end(RowKind::Places, end, entries, new_bindings),
        };

        let mut flattened = Vec::new();
        Type::flatten_places_into(entries, &mut flattened, &self.bindings, new_bindings);
        for entry in &flattened {
            if is_unbound_place(entry) {
                // Anything may be used as read-only, and a mutable place may be used as anything
                let unconstrained =
                    matches!((side, mode), (RowEnd::Expected, PlaceMode::Imm) | (RowEnd::Actual, PlaceMode::Mut));
                if !unconstrained {
                    self.constrain_place_variable(entry, mode, new_bindings)?;
                }
                continue;
            }
            let (actual, expected) = match side {
                RowEnd::Expected => (entry_mutability(entry), mode.mutability()),
                RowEnd::Actual => (mode.mutability(), entry_mutability(entry)),
                RowEnd::Exact => {
                    if entry_mutability(entry) != mode.mutability() {
                        return Err(());
                    }
                    continue;
                },
            };
            if !actual.subtype(expected, RowMode::Coercible) {
                return Err(());
            }
        }
        self.bind_row_end(RowKind::Places, base, &flattened, new_bindings)
    }

    /// Walk a field type and emit a `MissingExplicitPlace` diagnostic for
    /// every `ImplicitPlace` placeholder.
    pub(super) fn reject_implicit_places(typ: &cst::Type, db: &DbHandle) {
        match &typ.kind {
            cst::TypeKind::ImplicitPlace { .. } => {
                db.accumulate(Diagnostic::MissingExplicitPlace { location: typ.location.clone() });
            },
            cst::TypeKind::Application(f, args) => {
                Self::reject_implicit_places(f, db);
                for arg in args {
                    Self::reject_implicit_places(arg, db);
                }
            },
            cst::TypeKind::Function(function) => {
                for parameter in &function.parameters {
                    Self::reject_implicit_places(&parameter.typ, db);
                }
                match function.environment.as_deref() {
                    // The storage of a `[par 'p]` function is an elided place
                    Some(env) if matches!(env.kind, cst::TypeKind::Par(_)) => {
                        db.accumulate(Diagnostic::MissingExplicitPlace { location: env.location.clone() });
                    },
                    Some(env) => Self::reject_implicit_places(env, db),
                    None => (),
                }
                Self::reject_implicit_places(&function.return_type, db);
            },
            cst::TypeKind::Tuple(elements) | cst::TypeKind::EffectUnion(elements) => {
                for element in elements {
                    Self::reject_implicit_places(element, db);
                }
            },
            cst::TypeKind::Forall(_, body) => Self::reject_implicit_places(body, db),
            cst::TypeKind::Error
            | cst::TypeKind::Named(_)
            | cst::TypeKind::Variable(_)
            | cst::TypeKind::Integer(_)
            | cst::TypeKind::Float(_)
            | cst::TypeKind::Char
            | cst::TypeKind::Reference(_)
            | cst::TypeKind::NoClosureEnv
            | cst::TypeKind::Hole
            | cst::TypeKind::RigidHole
            | cst::TypeKind::Unit
            | cst::TypeKind::Place(_)
            | cst::TypeKind::PlaceMode(..)
            | cst::TypeKind::Par(_)
            | cst::TypeKind::Pure
            | cst::TypeKind::IntegerConstant(_) => (),
        }
    }
}

/// A reference a pattern matches through, which each field it binds is reached through
pub(super) struct MatchedReference {
    places: Type,
}

/// True if `entry` is shown when printing places
fn is_printed_place(entry: &Type) -> bool {
    match entry {
        Type::Place(..) | Type::Generic(_) => true,
        Type::PlaceProjection(base, ..) => matches!(base.as_ref(), Type::Generic(_)),
        _ => false,
    }
}

/// True if `entry` is an unbound variable, possibly followed by segments, without a mode
fn is_unbound_place(entry: &Type) -> bool {
    match entry {
        Type::Variable(_) => true,
        Type::PlaceProjection(base, _, None) => matches!(base.as_ref(), Type::Variable(_)),
        _ => false,
    }
}

/// If `entry` is an unbound variable followed by segments like `?t!`, return it as an end to bind:
/// the variable itself, or a projection of it with no segments if it has a mode.
fn open_projection(entry: &Type) -> Option<(Type, &[PlaceSegment])> {
    match entry {
        Type::PlaceProjection(base, segments, mode) if matches!(base.as_ref(), Type::Variable(_)) => {
            let end = match mode {
                Some(_) => Type::PlaceProjection(base.clone(), Shared::new(Vec::new()), *mode),
                None => base.as_ref().clone(),
            };
            Some((end, segments))
        },
        _ => None,
    }
}

/// `entry` without `suffix` at the end of its path, if it ends in `suffix`
fn strip_segments(entry: &Type, suffix: &[PlaceSegment]) -> Option<Type> {
    match entry {
        Type::Place(place, access) => {
            let segments = place.segments.strip_suffix(suffix)?.to_vec();
            Some(Type::Place(Place { root: place.root, segments }, *access))
        },
        Type::PlaceProjection(base, segments, mode) => {
            let none = TypeBindings::default();
            Some(Type::project_place_with_mode(base, segments.strip_suffix(suffix)?, *mode, &none, &none))
        },
        _ if suffix.is_empty() => Some(entry.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Place, PlaceSegment, ScopeDepth, mapvec};
    use crate::parser::ids::{ExprId, NameId};

    /// Parse `path` like `x.a!.b`, where `x` and `y` are variables and `_` is a temporary
    fn place(path: &str) -> Place {
        let (root, rest) = path.split_at(1);
        let mut place = match root {
            "x" => Place::variable(NameId::new(0)),
            "y" => Place::variable(NameId::new(1)),
            "_" => Place::anonymous(ExprId::new(0), ScopeDepth(0)),
            _ => unreachable!("unknown root in {path}"),
        };
        place.segments = mapvec(rest.replace('!', ".!").split('.').skip(1), |segment| match segment {
            "!" => PlaceSegment::Unstable,
            field => PlaceSegment::Field(Arc::new(field.to_string())),
        });
        place
    }

    fn invalidates(mutated: &str, reference: &str) -> bool {
        place(reference).invalidated_by(&place(mutated))
    }

    #[test]
    fn mutating_a_parent_invalidates_unstable_children() {
        assert!(invalidates("x", "x!"));
        assert!(invalidates("x!", "x!!"));
        assert!(invalidates("x", "x.bar!.baz"));
        assert!(invalidates("x.bar", "x.bar!.baz"));
        assert!(invalidates("_", "_!"));
    }

    #[test]
    fn stable_references_survive_mutation() {
        assert!(!invalidates("x", "x"));
        assert!(!invalidates("x!", "x!"));
        assert!(!invalidates("x", "x.a"));
        assert!(!invalidates("x.bar!", "x.bar!.baz"));
        assert!(!invalidates("x.a", "x"));
        assert!(!invalidates("x!", "x"));
    }

    #[test]
    fn sibling_paths() {
        assert!(invalidates("x.data", "x!"));
        assert!(!invalidates("x!", "x.data"));
        assert!(!invalidates("x.a", "x.b"));
        assert!(!invalidates("x.b", "x.a!"));
        assert!(invalidates("x.a.b", "x.a!"));
    }

    #[test]
    fn summary_places() {
        // `x!` may be an element of `x.a`, so replacing it drops what that element owns
        assert!(invalidates("x!", "x.a!!"));
        assert!(invalidates("x!.b", "x.a!.b!"));
        assert!(!invalidates("x!.b", "x.a!.c!"));
        assert!(!invalidates("x!", "x.a!"));
    }

    #[test]
    fn mutating_an_element() {
        // Replacing an element drops only what it owns
        assert!(invalidates("x.a!", "x.a!!"));
        assert!(invalidates("x.a!", "x!!"));
        assert!(!invalidates("x.a!", "x.a!"));
        assert!(!invalidates("x.a!", "x!"));
        assert!(!invalidates("x.a!", "x.b!!"));
        assert!(!invalidates("x.a!", "x.a"));
    }

    #[test]
    fn fields_of_a_place() {
        assert!(place("x.a").is_field_of(&place("x")));
        assert!(place("x!.a.b").is_field_of(&place("x!")));
        assert!(!place("x!").is_field_of(&place("x")));
        assert!(!place("x.a!").is_field_of(&place("x")));
        assert!(!place("x").is_field_of(&place("x")));
        assert!(!place("y.a").is_field_of(&place("x")));
    }

    #[test]
    fn different_roots() {
        assert!(!invalidates("x", "y!"));
        assert!(!invalidates("_", "x!"));
    }
}
