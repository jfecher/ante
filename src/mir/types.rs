//! The types of values in [Mir](super), along with the constants and ids shared by every
//! definition.
use std::{
    fmt::{Display, Formatter, Result},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU32, Ordering},
    },
};

use dashmap::DashMap;
use rustc_hash::FxBuildHasher;

use serde::{Deserialize, Serialize};

use crate::{
    iterator_extensions::mapvec,
    lexer::token::{F64, FloatKind, IntegerKind},
    parser::{cst::Name, ids::TopLevelName},
};

pub(crate) use super::evidence;

#[derive(Debug, Clone)]
pub struct Extern {
    pub(crate) name: Name,
    pub(crate) typ: Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DefinitionId(pub u32);

/// The alignment of every [super::Prim::StackAllocBytes], enough for any type
pub(crate) const MAX_ALIGNMENT: u32 = 16;

/// DefinitionIds are assigned in monotonically increasing order. These IDs are nondeterministic in
/// practice due to this counter being used concurrently. As a result, anything using these ids
/// should not be used as the input or result of an incremental computation.
static NEXT_DEFINITION_ID: AtomicU32 = AtomicU32::new(0);

pub(crate) fn next_definition_id() -> DefinitionId {
    // Relaxed ordering since we only care the resulting id is unique
    DefinitionId(NEXT_DEFINITION_ID.fetch_add(1, Ordering::Relaxed))
}

/// Identifies a named type. Like [DefinitionId]s these are unique across
/// the whole process but nondeterministic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeId(pub u32);

static NEXT_TYPE_ID: AtomicU32 = AtomicU32::new(0);

pub(crate) fn next_type_id() -> TypeId {
    TypeId(NEXT_TYPE_ID.fetch_add(1, Ordering::Relaxed))
}

/// Memory ordering for atomic operations
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtomicOrdering {
    Relaxed,
    Acquire,
    Release,
    AcqRel,
    SeqCst,
}

/// The read-modify-write operation performed by [super::Prim::AtomicRmw].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtomicRmwOp {
    Xchg,
    Add,
    Sub,
    And,
    Or,
    Xor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntConstant {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    Usz(usize),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    Isz(isize),
}

impl IntConstant {
    pub fn kind(self) -> IntegerKind {
        match self {
            IntConstant::U8(_) => IntegerKind::U8,
            IntConstant::U16(_) => IntegerKind::U16,
            IntConstant::U32(_) => IntegerKind::U32,
            IntConstant::U64(_) => IntegerKind::U64,
            IntConstant::Usz(_) => IntegerKind::Usz,
            IntConstant::I8(_) => IntegerKind::I8,
            IntConstant::I16(_) => IntegerKind::I16,
            IntConstant::I32(_) => IntegerKind::I32,
            IntConstant::I64(_) => IntegerKind::I64,
            IntConstant::Isz(_) => IntegerKind::Isz,
        }
    }

    /// Create a constant of the given kind from raw bits, truncating them to the kind's width
    pub(crate) fn from_bits(kind: IntegerKind, bits: u64) -> IntConstant {
        match kind {
            IntegerKind::U8 => IntConstant::U8(bits as u8),
            IntegerKind::U16 => IntConstant::U16(bits as u16),
            IntegerKind::U32 => IntConstant::U32(bits as u32),
            IntegerKind::U64 => IntConstant::U64(bits),
            IntegerKind::Usz => IntConstant::Usz(bits as usize),
            IntegerKind::I8 => IntConstant::I8(bits as i8),
            IntegerKind::I16 => IntConstant::I16(bits as i16),
            IntegerKind::I32 => IntConstant::I32(bits as i32),
            IntegerKind::I64 => IntConstant::I64(bits as i64),
            IntegerKind::Isz => IntConstant::Isz(bits as isize),
        }
    }

    /// Bitcast this value to a u64
    pub(crate) fn as_u64(&self) -> u64 {
        match self {
            IntConstant::U8(x) => *x as u64,
            IntConstant::U16(x) => *x as u64,
            IntConstant::U32(x) => *x as u64,
            IntConstant::U64(x) => *x,
            IntConstant::Usz(x) => *x as u64,
            IntConstant::I8(x) => *x as u64,
            IntConstant::I16(x) => *x as u64,
            IntConstant::I32(x) => *x as u64,
            IntConstant::I64(x) => *x as u64,
            IntConstant::Isz(x) => *x as u64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatConstant {
    F32(F64),
    F64(F64),
}

impl FloatConstant {
    pub(crate) fn kind(self) -> FloatKind {
        match self {
            FloatConstant::F32(_) => FloatKind::F32,
            FloatConstant::F64(_) => FloatKind::F64,
        }
    }
}

/// A type of a Mir value. This is a handle to a [TypeKind] which is stored once for the whole
/// program. Building the same type twice gives the same handle, so copying, comparing and hashing
/// a type cost the same as for an integer, however large the type is.
///
/// TODO: This is very similar to [crate::type_inference::types::Type]. Do we really need both?
#[derive(Clone, Copy)]
pub struct Type(&'static TypeNode);

struct TypeNode {
    kind: TypeKind,

    /// A hash of the type's structure. Unlike its address this is the same on every run.
    hash: u64,
    flags: u8,
}

/// Set if the type mentions any generic, including the row generics of evidence
const HAS_GENERICS: u8 = 1 << 1;
/// Set if the type is or holds [TypeKind::Evidence]
const HAS_EVIDENCE: u8 = 1 << 2;
/// Set if the type is or holds a [TypeKind::Union]
const HAS_UNION: u8 = 1 << 3;
/// Set if the type is or holds a [TypeKind::Function] or [PrimitiveType::NoClosureEnv]
const HAS_FUNCTION: u8 = 1 << 4;
/// Set if the type is or holds a [TypeKind::Named], whose body is not reflected in these flags
const HAS_NAMED: u8 = 1 << 5;

#[derive(Debug, PartialEq, Eq, Hash)]
pub enum TypeKind {
    Primitive(PrimitiveType),
    Tuple(Vec<Type>),
    Function(FunctionType),

    /// A C-style union of the given types. Sum types are encoded as this + a tag.
    Union(Vec<Type>),

    Array {
        length: Type,
        element: Type,
    },

    /// A type-level U32
    U32(u32),

    Generic(Generic),

    /// The evidence for an effect row, which is one capability for each effect in order plus the
    /// evidence of each row generic. This is always kept canonical. It is lowered to a tuple of
    /// capabilities once every row generic is substituted.
    Evidence(Vec<EvidenceEntry>),

    /// The capabilities which evidence of the given type points to, held by value. It is lowered
    /// to a tuple of them along with the evidence.
    Capabilities(Type),

    /// A user-defined type, whose body is kept once in the program's [super::named::TypeTable].
    /// A type holding itself does so through its name.
    Named(NamedType),

    /// A generic standing for a type constructor, applied to arguments as in `f a`. Substituting
    /// the generic applies what it is bound to.
    Apply(Generic, Vec<Type>),
}

/// A named type applied to its arguments. A type constructor passed as a type argument, such as
/// `Maybe` or `Result e`, is one applied to fewer arguments than it takes.
#[derive(Debug, Clone)]
pub struct NamedType {
    pub id: TypeId,
    /// Only for display
    pub name: Name,
    pub args: Vec<Type>,
}

impl PartialEq for NamedType {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.args == other.args
    }
}

impl Eq for NamedType {}

impl std::hash::Hash for NamedType {
    /// The name rather than the id, which differs between runs
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.args.hash(state);
    }
}

/// Identifies an effect within evidence by its definition and type arguments. Evidence may hold
/// several slots for the same effect, in which case they are distinguished by their order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EffectKey {
    pub effect: EffectName,
    pub args: Vec<Type>,
}

/// The effect an [EffectKey] refers to
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectName {
    /// An effect declared in the program
    Declared(TopLevelName),
    /// The effect a return within a lambda performs to return from the function around it. Its
    /// capability is zero-sized.
    NonLocalReturn,
}

impl Display for EffectName {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            EffectName::Declared(name) => write!(f, "{name}"),
            EffectName::NonLocalReturn => write!(f, "NonLocalReturn"),
        }
    }
}

/// One slot of an effect row's evidence
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EvidenceEntry {
    /// The slot holds a pointer to a capability of type `capability`. Every copy of the evidence
    /// then refers to the same capability, which a resumed coroutine relies on to use the
    /// capabilities of whoever resumed it.
    Capability {
        key: EffectKey,
        capability: Type,
    },
    /// The evidence for a row generic. Once the generic is substituted, the evidence it is bound to
    /// is spliced in at this position.
    Rest {
        generic: Generic,
    },
}

impl PartialEq for Type {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for Type {}

impl std::hash::Hash for Type {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.hash);
    }
}

impl std::fmt::Debug for Type {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        std::fmt::Debug::fmt(&self.0.kind, f)
    }
}

/// Every [TypeKind::Primitive]. These are found by index rather than looked up, which also lets
/// the common ones be constants.
static PRIMITIVES: [TypeNode; PRIMITIVE_COUNT] = {
    const fn node(index: usize) -> TypeNode {
        let primitive = PrimitiveType::ALL[index];
        let flags = match primitive {
            PrimitiveType::NoClosureEnv => HAS_FUNCTION,
            _ => 0,
        };
        // Any fixed numbers which differ from each other will do
        let hash = (index as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        TypeNode { kind: TypeKind::Primitive(primitive), hash, flags }
    }
    [
        node(0),
        node(1),
        node(2),
        node(3),
        node(4),
        node(5),
        node(6),
        node(7),
        node(8),
        node(9),
        node(10),
        node(11),
        node(12),
        node(13),
        node(14),
        node(15),
        node(16),
    ]
};

const PRIMITIVE_COUNT: usize = PrimitiveType::ALL.len();

/// Each type which is not a primitive, found by its structure
static INTERNED: LazyLock<DashMap<Interned, (), FxBuildHasher>> = LazyLock::new(DashMap::default);

struct Interned(&'static TypeNode);

impl PartialEq for TypeNode {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.kind == other.kind
    }
}

impl Eq for TypeNode {}

impl std::hash::Hash for TypeNode {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl PartialEq for Interned {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Interned {}

impl std::hash::Hash for Interned {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl std::borrow::Borrow<TypeNode> for Interned {
    fn borrow(&self) -> &TypeNode {
        self.0
    }
}

impl TypeKind {
    fn flags(&self) -> u8 {
        let all = |types: &[Type]| types.iter().fold(0, |flags, typ| flags | typ.0.flags);
        match self {
            TypeKind::Primitive(_) => unreachable!("primitives are not interned"),
            TypeKind::U32(_) => 0,
            TypeKind::Generic(_) => HAS_GENERICS,
            TypeKind::Tuple(fields) => all(fields),
            TypeKind::Union(variants) => all(variants) | HAS_UNION,
            TypeKind::Array { length, element } => length.0.flags | element.0.flags,
            TypeKind::Function(function) => {
                all(&function.parameters) | function.environment.0.flags | function.return_type.0.flags | HAS_FUNCTION
            },
            TypeKind::Evidence(entries) => {
                let within = entries.iter().fold(0, |flags, entry| match entry {
                    EvidenceEntry::Capability { key, capability } => flags | all(&key.args) | capability.0.flags,
                    EvidenceEntry::Rest { .. } => flags | HAS_GENERICS,
                });
                within | HAS_EVIDENCE
            },
            TypeKind::Named(named) => all(&named.args) | HAS_NAMED,
            TypeKind::Apply(_, args) => all(args) | HAS_GENERICS,
            TypeKind::Capabilities(evidence) => evidence.0.flags,
        }
    }
}

impl From<TypeKind> for Type {
    /// The one handle for types of this structure
    fn from(kind: TypeKind) -> Type {
        use std::hash::{Hash, Hasher};
        if let TypeKind::Primitive(primitive) = kind {
            return Type::primitive(primitive);
        }
        let mut hasher = rustc_hash::FxHasher::default();
        kind.hash(&mut hasher);
        let node = TypeNode { flags: kind.flags(), hash: hasher.finish(), kind };
        if let Some(existing) = INTERNED.get(&node) {
            return Type(existing.key().0);
        }
        // If another thread adds the same type first we use theirs, and ours is never freed
        let node: &'static TypeNode = Box::leak(Box::new(node));
        Type(INTERNED.entry(Interned(node)).or_insert(()).key().0)
    }
}

impl Type {
    pub const UNIT: Type = Type::primitive(PrimitiveType::Unit);
    pub const BOOL: Type = Type::primitive(PrimitiveType::Bool);
    pub const POINTER: Type = Type::primitive(PrimitiveType::Pointer);
    pub const CHAR: Type = Type::primitive(PrimitiveType::Char);
    pub const NO_CLOSURE_ENV: Type = Type::primitive(PrimitiveType::NoClosureEnv);
    pub const USZ: Type = Type::primitive(PrimitiveType::Int(IntegerKind::Usz));

    /// What this type is. Match on this to look inside a type.
    pub fn kind(self) -> &'static TypeKind {
        &self.0.kind
    }

    pub const fn primitive(primitive: PrimitiveType) -> Type {
        Type(&PRIMITIVES[primitive.index()])
    }

    pub fn int(kind: IntegerKind) -> Type {
        Type::primitive(PrimitiveType::Int(kind))
    }

    pub fn float(kind: FloatKind) -> Type {
        Type::primitive(PrimitiveType::Float(kind))
    }

    pub fn generic(index: u32) -> Type {
        TypeKind::Generic(Generic(index)).into()
    }

    pub fn named(id: TypeId, name: Name, args: Vec<Type>) -> Type {
        TypeKind::Named(NamedType { id, name, args }).into()
    }

    /// Applies a type constructor to arguments. A type constructor is a named type applied to
    /// fewer arguments than it takes, a generic standing for one, or the pointer which every
    /// reference constructor is.
    pub fn apply(constructor: Type, args: &[Type]) -> Type {
        match constructor.kind() {
            TypeKind::Generic(generic) => TypeKind::Apply(*generic, args.to_vec()).into(),
            TypeKind::Apply(generic, applied) => TypeKind::Apply(*generic, [&applied[..], args].concat()).into(),
            TypeKind::Named(named) => Type::named(named.id, named.name.clone(), [&named.args[..], args].concat()),
            TypeKind::Primitive(PrimitiveType::Pointer) => Type::POINTER,
            _ => unreachable!("`{constructor}` is not a type constructor"),
        }
    }

    /// A type-level U32
    pub fn u32(value: u32) -> Type {
        TypeKind::U32(value).into()
    }

    /// The type of a tagged-union's tag
    pub fn tag_type() -> Type {
        Type::int(IntegerKind::U8)
    }

    pub fn tuple(fields: Vec<Type>) -> Type {
        TypeKind::Tuple(fields).into()
    }

    /// A function type without a closure environment
    pub fn function(parameters: Vec<Type>, return_type: Type) -> Type {
        FunctionType { parameters, environment: Type::NO_CLOSURE_ENV, return_type }.into()
    }

    /// Creates a canonical evidence type from the given entries.
    pub fn evidence(entries: Vec<EvidenceEntry>) -> Type {
        Type::canonical_evidence(evidence::normalize(entries))
    }

    /// The evidence type of entries which are already in canonical order
    pub(crate) fn canonical_evidence(entries: Vec<EvidenceEntry>) -> Type {
        TypeKind::Evidence(entries).into()
    }

    pub(crate) fn capabilities(evidence: Type) -> Type {
        TypeKind::Capabilities(evidence).into()
    }

    /// Rebuilds evidence entries with substitute applied to each, splicing in the evidence each
    /// [EvidenceEntry::Rest] generic maps to. Returns None when substitute changed nothing.
    pub(crate) fn substitute_evidence(
        entries: &[EvidenceEntry], substitute: impl Fn(&Type) -> Option<Type>,
    ) -> Option<Type> {
        evidence::substitute(entries, substitute).map(Type::canonical_evidence)
    }

    /// True if this is the evidence of one row generic and nothing else
    pub(crate) fn is_single_rest(&self) -> bool {
        matches!(self.kind(), TypeKind::Evidence(entries) if entries.len() == 1 && entries[0].rest_generic().is_some())
    }

    /// True if this is evidence holding at least one entry
    pub(crate) fn holds_capabilities(&self) -> bool {
        matches!(self.kind(), TypeKind::Evidence(entries) if !entries.is_empty())
    }

    /// The capabilities of fully substituted evidence, in canonical order
    pub(crate) fn evidence_capabilities(entries: &[EvidenceEntry]) -> impl Iterator<Item = (&EffectKey, &Type)> {
        entries.iter().map(|entry| match entry {
            EvidenceEntry::Capability { key, capability } => (key, capability),
            EvidenceEntry::Rest { generic } => panic!("evidence still holds the row generic {generic:?}"),
        })
    }

    pub fn union(variants: Vec<Type>) -> Type {
        TypeKind::Union(variants).into()
    }

    pub fn array_with_length(length: Type, element: Type) -> Type {
        TypeKind::Array { length, element }.into()
    }

    pub(crate) fn function_return_type(&self) -> Option<&Type> {
        match self.kind() {
            TypeKind::Function(function) => Some(&function.return_type),
            _ => None,
        }
    }

    /// If this is a tagged-union type in the form `(tag, {union})`, return `{union}`
    /// otherwise return None.
    pub(crate) fn without_union_tag(&self) -> Option<Self> {
        match self.kind() {
            TypeKind::Tuple(fields) if fields.len() == 2 => fields.get(1).cloned(),
            _ => None,
        }
    }

    /// Returns the union of a tagged-union type after unwrapping the leading hoisted fields
    pub(crate) fn without_union_tag_hoisted(&self, common_field_count: usize) -> Option<Self> {
        if common_field_count == 0 {
            return self.without_union_tag();
        }
        match self.kind() {
            TypeKind::Tuple(fields) if fields.len() > common_field_count => fields.last()?.without_union_tag(),
            _ => None,
        }
    }

    /// Substitute in the given generic arguments. Replacing each `Generic(i)` with `generic_args[i]`.
    pub(crate) fn substitute(&self, generic_args: &[Type]) -> Type {
        let bind = |generic: Generic| generic_args.get(generic.0 as usize).cloned();
        self.try_substitute(&bind).unwrap_or_else(|| *self)
    }

    /// Replaces each generic which bind binds, or returns None if there are none so that this type
    /// can be reused as is
    pub(crate) fn try_substitute(&self, bind: &impl Fn(Generic) -> Option<Type>) -> Option<Type> {
        if !self.contains_generics() {
            return None;
        }
        match self.kind() {
            TypeKind::Generic(generic) => bind(*generic),
            TypeKind::Apply(generic, args) => {
                let constructor = bind(*generic);
                let new_args = try_map_each(args, &|typ| typ.try_substitute(bind));
                if constructor.is_none() && new_args.is_none() {
                    return None;
                }
                let constructor = constructor.unwrap_or_else(|| Type::generic(generic.0));
                Some(Type::apply(constructor, new_args.as_deref().unwrap_or(args)))
            },
            _ => self.try_map_children(&|typ| typ.try_substitute(bind)),
        }
    }

    /// Substitute in the given bindings, if any
    pub(crate) fn substitute_optional(&self, bindings: Option<&GenericBindings>) -> Type {
        match bindings {
            Some(bindings) => self.substitute(bindings),
            None => *self,
        }
    }

    /// Returns this type with f applied to each type directly within it, or None if f changes none
    /// of them. A row generic of evidence is passed to f as a [Type::Generic] and the result is
    /// spliced in.
    pub(crate) fn try_map_children(&self, f: &impl Fn(&Type) -> Option<Type>) -> Option<Type> {
        match self.kind() {
            TypeKind::Primitive(_) | TypeKind::U32(_) | TypeKind::Generic(_) => None,
            TypeKind::Tuple(fields) => try_map_each(fields, f).map(Type::tuple),
            TypeKind::Union(variants) => try_map_each(variants, f).map(Type::union),
            TypeKind::Evidence(entries) => Type::substitute_evidence(entries, f),
            TypeKind::Function(function) => {
                let parameters = try_map_each(&function.parameters, f);
                let environment = f(&function.environment);
                let return_type = f(&function.return_type);
                if parameters.is_none() && environment.is_none() && return_type.is_none() {
                    return None;
                }
                let function = FunctionType {
                    parameters: parameters.unwrap_or_else(|| function.parameters.to_vec()),
                    environment: environment.unwrap_or(function.environment),
                    return_type: return_type.unwrap_or(function.return_type),
                };
                Some(function.into())
            },
            TypeKind::Array { length, element } => {
                let new_length = f(length);
                let new_element = f(element);
                if new_length.is_none() && new_element.is_none() {
                    return None;
                }
                Some(Type::array_with_length(new_length.unwrap_or(*length), new_element.unwrap_or(*element)))
            },
            TypeKind::Named(named) => {
                try_map_each(&named.args, f).map(|args| Type::named(named.id, named.name.clone(), args))
            },
            TypeKind::Apply(generic, args) => try_map_each(args, f).map(|args| TypeKind::Apply(*generic, args).into()),
            TypeKind::Capabilities(evidence) => f(evidence).map(Type::capabilities),
        }
    }

    /// Returns this type with f applied to each type directly within it
    pub(crate) fn map_children(&self, f: impl Fn(&Type) -> Type) -> Type {
        let changed = |typ: &Type| Some(f(typ)).filter(|new| new != typ);
        self.try_map_children(&changed).unwrap_or(*self)
    }

    /// True if f holds for any type directly within this one, including the types of evidence
    pub(crate) fn any_child(&self, mut f: impl FnMut(&Type) -> bool) -> bool {
        match self.kind() {
            TypeKind::Primitive(_) | TypeKind::U32(_) | TypeKind::Generic(_) => false,
            TypeKind::Tuple(fields) | TypeKind::Union(fields) => fields.iter().any(f),
            TypeKind::Array { length, element } => f(length) || f(element),
            TypeKind::Function(function) => {
                function.parameters.iter().any(&mut f) || f(&function.environment) || f(&function.return_type)
            },
            TypeKind::Evidence(entries) => entries.iter().any(|entry| match entry {
                EvidenceEntry::Capability { key, capability } => key.args.iter().any(&mut f) || f(capability),
                EvidenceEntry::Rest { .. } => false,
            }),
            TypeKind::Named(NamedType { args, .. }) | TypeKind::Apply(_, args) => args.iter().any(f),
            TypeKind::Capabilities(evidence) => f(evidence),
        }
    }

    /// True if this type mentions any generic, including the row generics of evidence
    pub(crate) fn contains_generics(&self) -> bool {
        self.0.flags & HAS_GENERICS != 0
    }

    /// True if this is evidence or holds some
    pub(crate) fn contains_evidence(&self) -> bool {
        self.0.flags & HAS_EVIDENCE != 0
    }

    /// True if this is a union or holds one
    pub(crate) fn contains_union(&self) -> bool {
        self.0.flags & HAS_UNION != 0
    }

    /// True if this is a function, holds one, or holds [Type::NO_CLOSURE_ENV]
    pub(crate) fn contains_function(&self) -> bool {
        self.0.flags & HAS_FUNCTION != 0
    }

    /// True if this is a named type or holds one. What a named type's body holds does not count.
    pub(crate) fn contains_named(&self) -> bool {
        self.0.flags & HAS_NAMED != 0
    }

    pub(crate) fn is_signed_int(&self) -> bool {
        match self.kind() {
            TypeKind::Primitive(PrimitiveType::Int(kind)) => kind.is_signed(),
            _ => false,
        }
    }

    pub(crate) fn is_closure(&self) -> bool {
        match self.kind() {
            TypeKind::Function(function) => function.is_closure(),
            _ => false,
        }
    }
}

/// Generics are represented as their index into their function's generic_count
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct Generic(pub(crate) u32);

/// Each nth item in the bindings Vec corresponds to the nth generic of a definition.
pub(crate) type GenericBindings = Vec<Type>;

/// `[Generic(0), Generic(1), ..., Generic(N-1)]`. Used inside generated
/// definitions whose `generic_count == N` to forward identity bindings to
/// other generated defs that share the same generics.
pub(crate) fn identity_bindings(generic_count: u32) -> Option<Arc<GenericBindings>> {
    let bindings = mapvec(0..generic_count, Type::generic);
    (!bindings.is_empty()).then(|| Arc::new(bindings))
}

/// True if each generic is bound to itself
pub(crate) fn are_identity_bindings(bindings: &GenericBindings) -> bool {
    bindings.iter().enumerate().all(|(index, binding)| *binding == Type::generic(index as u32))
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum PrimitiveType {
    /// Once zero-sized values are erased, only the return type of a function which returns
    /// nothing and the type of a variable nothing uses
    Unit,
    Bool,
    /// An opaque pointer type
    Pointer,
    Char,
    Int(IntegerKind),
    Float(FloatKind),
    NoClosureEnv,
}

impl PrimitiveType {
    const ALL: [PrimitiveType; 17] = {
        use FloatKind::*;
        use IntegerKind::*;
        use PrimitiveType::*;
        [
            Unit,
            Bool,
            Pointer,
            Char,
            NoClosureEnv,
            Int(I8),
            Int(I16),
            Int(I32),
            Int(I64),
            Int(Isz),
            Int(U8),
            Int(U16),
            Int(U32),
            Int(U64),
            Int(Usz),
            Float(F32),
            Float(F64),
        ]
    };

    /// The index of this primitive in [PrimitiveType::ALL]
    const fn index(self) -> usize {
        match self {
            PrimitiveType::Unit => 0,
            PrimitiveType::Bool => 1,
            PrimitiveType::Pointer => 2,
            PrimitiveType::Char => 3,
            PrimitiveType::NoClosureEnv => 4,
            PrimitiveType::Int(kind) => match kind {
                IntegerKind::I8 => 5,
                IntegerKind::I16 => 6,
                IntegerKind::I32 => 7,
                IntegerKind::I64 => 8,
                IntegerKind::Isz => 9,
                IntegerKind::U8 => 10,
                IntegerKind::U16 => 11,
                IntegerKind::U32 => 12,
                IntegerKind::U64 => 13,
                IntegerKind::Usz => 14,
            },
            PrimitiveType::Float(kind) => match kind {
                FloatKind::F32 => 15,
                FloatKind::F64 => 16,
            },
        }
    }

    pub(crate) fn size_in_bytes(self, ptr_size: u32) -> u32 {
        match self {
            PrimitiveType::NoClosureEnv | PrimitiveType::Unit => 0,
            PrimitiveType::Bool => 1,
            PrimitiveType::Pointer => ptr_size,
            PrimitiveType::Char => 1,
            PrimitiveType::Int(kind) => kind.size_in_bytes(ptr_size),
            PrimitiveType::Float(kind) => kind.size_in_bytes(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FunctionType {
    pub parameters: Vec<Type>,

    /// If this is anything other than Type::NO_CLOSURE_ENV, then this function is a closure
    pub environment: Type,
    pub return_type: Type,
}

impl FunctionType {
    pub fn is_closure(&self) -> bool {
        self.environment != Type::NO_CLOSURE_ENV
    }

    /// Returns `Some(env)` if the environment is not `Type::NO_CLOSURE_ENV`,
    /// otherwise returns `None`
    pub fn environment(&self) -> Option<&Type> {
        self.is_closure().then_some(&self.environment)
    }
}

impl From<FunctionType> for Type {
    fn from(function: FunctionType) -> Type {
        TypeKind::Function(function).into()
    }
}

impl Display for IntConstant {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            IntConstant::U8(x) => write!(f, "{x}_u8"),
            IntConstant::U16(x) => write!(f, "{x}_u16"),
            IntConstant::U32(x) => write!(f, "{x}_u32"),
            IntConstant::U64(x) => write!(f, "{x}_u64"),
            IntConstant::Usz(x) => write!(f, "{x}_usz"),
            IntConstant::I8(x) => write!(f, "{x}_i8"),
            IntConstant::I16(x) => write!(f, "{x}_i16"),
            IntConstant::I32(x) => write!(f, "{x}_i32"),
            IntConstant::I64(x) => write!(f, "{x}_i64"),
            IntConstant::Isz(x) => write!(f, "{x}_isz"),
        }
    }
}

impl Display for FloatConstant {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            FloatConstant::F32(x) => write!(f, "{x}_f32"),
            FloatConstant::F64(x) => write!(f, "{x}_f64"),
        }
    }
}

impl Display for DefinitionId {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        write!(f, "d{}", self.0)
    }
}

/// True if the type is printed as a single word or within delimiters of its own, so it needs no
/// parentheses as an argument
fn is_atom(t: &Type) -> bool {
    match t.kind() {
        TypeKind::Primitive(_) | TypeKind::Generic(_) | TypeKind::Union(_) | TypeKind::Tuple(_) | TypeKind::U32(_) => {
            true
        },
        TypeKind::Named(named) => named.args.is_empty() || named.is_pair(),
        TypeKind::Evidence(entries) => entries.is_empty(),
        TypeKind::Function(_) | TypeKind::Array { .. } | TypeKind::Apply(..) | TypeKind::Capabilities(_) => false,
    }
}

/// Displays a type as the argument of a type application
struct Argument<'a>(&'a Type);

impl Display for Argument<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        if is_atom(self.0) { write!(f, "{}", self.0) } else { write!(f, "({})", self.0) }
    }
}

/// Displays a type as an element of a tuple. Evidence is parenthesized since it is itself a list.
struct Element<'a>(&'a Type);

impl Display for Element<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self.0.kind() {
            TypeKind::Evidence(entries) if !entries.is_empty() => write!(f, "({})", self.0),
            _ => write!(f, "{}", self.0),
        }
    }
}

impl NamedType {
    /// True if this is Ante's pair type `,`, which is printed as the tuple it is in the source
    fn is_pair(&self) -> bool {
        self.name.as_str() == "," && self.args.len() == 2
    }

    /// The elements of a right-nested chain of pairs, as Ante writes `a, b, c` for `a, (b, c)`
    fn pair_elements(&self) -> Vec<Type> {
        let mut elements = vec![self.args[0]];
        match self.args[1].kind() {
            TypeKind::Named(rest) if rest.is_pair() => elements.extend(rest.pair_elements()),
            _ => elements.push(self.args[1]),
        }
        elements
    }
}

impl Display for Type {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        self.kind().fmt(f)
    }
}

impl Display for TypeKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            TypeKind::Primitive(primitive_type) => primitive_type.fmt(f),
            TypeKind::Tuple(items) if items.is_empty() => write!(f, "#empty_tuple"),
            TypeKind::Tuple(items) => {
                let fields = mapvec(items.iter(), |typ| Element(typ).to_string()).join(", ");
                // Make single-element tuples distinct from other types
                let comma = if items.len() == 1 { "," } else { "" };
                write!(f, "({fields}{comma})")
            },
            TypeKind::Function(function_type) => write!(f, "{function_type}"),
            TypeKind::Generic(id) => write!(f, "t{}", id.0),
            TypeKind::Evidence(entries) if entries.is_empty() => write!(f, "pure"),
            TypeKind::Evidence(entries) => {
                let entries = mapvec(entries, |entry| match entry {
                    EvidenceEntry::Capability { capability, .. } => capability.to_string(),
                    EvidenceEntry::Rest { generic } => format!("t{}", generic.0),
                });
                write!(f, "can {}", entries.join(", "))
            },
            TypeKind::Union(variants) => {
                let variants = mapvec(variants, |variant| Argument(variant).to_string());
                write!(f, "{{{}}}", variants.join(" | "))
            },
            TypeKind::Array { length, element } => write!(f, "Array {length} {}", Argument(element)),
            TypeKind::Capabilities(evidence) => write!(f, "Capabilities {}", Argument(evidence)),
            TypeKind::U32(n) => write!(f, "{n}"),
            TypeKind::Named(named) if named.is_pair() => {
                let elements = mapvec(named.pair_elements(), |element| Element(&element).to_string());
                write!(f, "({})", elements.join(", "))
            },
            TypeKind::Named(named) => {
                write!(f, "{}", named.name)?;
                named.args.iter().try_for_each(|arg| write!(f, " {}", Argument(arg)))
            },
            TypeKind::Apply(generic, args) => {
                write!(f, "t{}", generic.0)?;
                args.iter().try_for_each(|arg| write!(f, " {}", Argument(arg)))
            },
        }
    }
}

impl Display for FunctionType {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        write!(f, "fn")?;
        for parameter in &self.parameters {
            write!(f, " {}", Argument(parameter))?;
        }
        if let Some(env) = self.environment() {
            write!(f, " [{env}]")?;
        }
        write!(f, " -> {}", self.return_type)
    }
}

impl Display for PrimitiveType {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            PrimitiveType::Unit => write!(f, "Unit"),
            PrimitiveType::Bool => write!(f, "Bool"),
            PrimitiveType::Pointer => write!(f, "Pointer"),
            PrimitiveType::Char => write!(f, "Char"),
            PrimitiveType::Int(kind) => kind.fmt(f),
            PrimitiveType::Float(kind) => kind.fmt(f),
            PrimitiveType::NoClosureEnv => write!(f, "NoClosureEnv"),
        }
    }
}

impl Display for EffectKey {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "effect{}", self.effect)?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        Ok(())
    }
}

/// Applies f to each of the types, or returns None if it changes none of them
fn try_map_each(types: &[Type], f: &impl Fn(&Type) -> Option<Type>) -> Option<Vec<Type>> {
    let mut result: Option<Vec<Type>> = None;
    for (i, typ) in types.iter().enumerate() {
        match (f(typ), &mut result) {
            (Some(new), _) => result.get_or_insert_with(|| types[..i].to_vec()).push(new),
            (None, Some(result)) => result.push(*typ),
            (None, None) => (),
        }
    }
    result
}
