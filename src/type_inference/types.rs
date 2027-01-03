use std::{borrow::Cow, sync::LazyLock};

use inc_complete::DbGet;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;

use crate::{
    diagnostics::{Diagnostic, Location},
    incremental::{DbHandle, GetItem, Resolve},
    iterator_extensions::mapvec,
    lexer::token::{FloatKind, IntegerKind},
    name_resolution::{Origin, ResolutionResult, builtin::Builtin},
    parser::{
        cst::{self, KindAnnotation, PlaceSegment},
        desugar_context::DesugarContext,
        get_item::{IMPL_GENERIC_DISPLAY_NAME, IMPLICIT_PLACE_DISPLAY_NAME, TraitDefinition},
        ids::{NameId, NameStore, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        TypeChecker,
        generics::Generic,
        get_type,
        kinds::Kind,
        places::{Place, PlaceAccess, PlaceMode, entry_mode},
        row::{
            Row, RowKind, canonicalize_row, construct_row, effects_before_row_variables, flatten_row_into, follow_row,
            is_open, sort_and_dedup_row,
        },
    },
};

/// Tracks the kind of each local type variable encountered while lowering a
/// `cst::Type` into a `Type`
pub(crate) type LocalKinds = BTreeMap<NameId, Kind>;

pub(crate) fn kind_from_annotation(kind: KindAnnotation) -> Kind {
    match kind {
        KindAnnotation::Type => Kind::Type,
        KindAnnotation::U32 => Kind::U32,
        KindAnnotation::Place => Kind::Place,
        KindAnnotation::Effect => Kind::Effect,
    }
}

pub(crate) const NO_CLOSURE_ENV_STRING: &str = "NoClosureEnv";
pub(crate) const PURE_ROW_STRING: &str = "pure";
pub(crate) const UNKNOWN_TYPE_STRING: &str = "_";
pub(crate) const ONCE_STRING: &str = "once";

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Type {
    /// Any primitive type which can be compared for unification via primitive equality
    Primitive(PrimitiveType),

    /// A user-supplied generic type. We don't want to bind over these like we do with type variables.
    Generic(Generic),

    /// We represent type variables with unique ids and an external bindings map instead of a
    /// `Arc<RwLock<..>>` or similar because these need to be compared for equality, serialized, and
    /// be performant. We want the faster insertion of a local BTreeMap compared to a thread-safe
    /// version so we use a BTreeMap internally then freeze it in an Arc when finished to be
    /// able to access it from other threads.
    Variable(TypeVariableId),
    Function(Shared<FunctionType>),
    Application(Shared<Type>, Shared<Vec<Type>>),
    UserDefined(Origin),

    /// A polytype such as `forall a. fn a -> a`.
    /// During unification the ordering of the type variables matters.
    /// `forall a b. (a, b)` will not unify with `forall b a. (a, b)`
    Forall(Shared<ForallGenerics>, Shared<Type>),

    /// This is an internal type only created when handling closure environments.
    /// Most tuple types in source code refer to the `,` type defined in the prelude. While they
    /// could use this type instead, using a UserDefinedType for them lets us reuse the existing
    /// mechanisms to automatically define their constructor and retrieve their fields.
    Tuple(Shared<Vec<Type>>),

    /// A type-level U32 constant, used as the length parameter of [PrimitiveType::Array].
    /// Has [Kind::U32].
    U32(u32),

    /// An effects row sorted by effect, where repeats of an effect are kept in order
    ///
    /// A value of None corresponds to an empty effect set to avoid allocation
    Effects(Row<Type>),

    /// A single concrete place a reference may point to. Only ever appears as an entry
    /// inside a [Type::Places] row
    Place(Place, PlaceAccess),

    /// The set of places a reference may borrow from, sorted & deduplicated.
    /// Each entry is a [Type::Place] or generic when concrete or a [Type::Variable] when not.
    ///
    /// A value of None corresponds to a reference pointing to nothing
    Places(Row<Type>),

    /// A generic or unbound place followed by fields and `!`s, like `'a!`
    PlaceProjection(Shared<Type>, Shared<Vec<PlaceSegment>>, Option<PlaceMode>),
}

/// The generics bound by a [Type::Forall], along with the kind of each.
/// Instantiating the type replaces each generic with a type variable of the same kind.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ForallGenerics {
    generics: Vec<Generic>,
    kinds: Vec<Kind>,
}

impl ForallGenerics {
    /// The kind of each generic, in the same order as the generics
    pub fn kinds(&self) -> &[Kind] {
        &self.kinds
    }
}

impl std::ops::Deref for ForallGenerics {
    type Target = [Generic];

    fn deref(&self) -> &[Generic] {
        &self.generics
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FunctionType {
    /// [Type::ONCE] for a `once fn`: calling it moves it, so its body may move what it captures.
    /// [Type::MANY] for any other function, which is only borrowed by each call. For lambdas this
    /// is a type variable until the lambda is borrow checked, which decides it based on whether
    /// the body moves a capture.
    pub once: Type,

    pub parameters: Vec<ParameterType>,

    /// Closures and functions are unified by all having an environment type.
    /// Free functions will have an environment of [Type::NO_CLOSURE_ENV] while closures will
    /// have other environment types and will be subject to closure conversion.
    pub environment: Type,

    pub return_type: Type,

    pub effects: Type,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ParameterType {
    pub is_implicit: bool,
    pub typ: Type,
}

impl ParameterType {
    pub fn new(typ: Type, is_implicit: bool) -> ParameterType {
        ParameterType { typ, is_implicit }
    }

    pub fn explicit(typ: Type) -> ParameterType {
        ParameterType { typ, is_implicit: false }
    }

    pub fn implicit(typ: Type) -> ParameterType {
        ParameterType { typ, is_implicit: true }
    }

    /// This parameter with another type
    pub fn with_type(&self, typ: Type) -> ParameterType {
        ParameterType { typ, ..*self }
    }
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PrimitiveType {
    Error,
    Unit,
    Bool,
    /// * -> *
    Pointer,
    Char,
    Int(IntegerKind),
    Float(FloatKind),

    /// place -> * -> *
    Reference,

    /// Built-in fixed-size unboxed array constructor of kind `U32 -> * -> *`.
    /// Applied form: `Type::Application(Type::ARRAY, [TypeLevelU32(n), t])`.
    Array,

    /// The bottom type
    Never,

    /// A special tag a closure's environment can be unified to, at
    /// which point it becomes a free function
    NoClosureEnv,

    /// The environment of a handler's resume, which is the rest of the handled computation. It is
    /// not Copy and the compiler provides its Drop.
    ResumeEnv,

    /// The value of [FunctionType::once] for a `once fn`
    Once,

    /// The value of [FunctionType::once] for functions which may be called any number of times
    Many,

    /// The unique tag on each `impl`. It is a struct containing each of the impl's
    /// captures. Writing an impl's name in a type position refers to this type.
    ImplData(TopLevelName),
}

/// Maps type variables to their bindings
pub type TypeBindings = FxHashMap<TypeVariableId, Type>;

pub type GenericSubstitutions = FxHashMap<Generic, Type>;

impl Type {
    pub const ERROR: Type = Type::Primitive(PrimitiveType::Error);
    pub const UNIT: Type = Type::Primitive(PrimitiveType::Unit);
    pub const BOOL: Type = Type::Primitive(PrimitiveType::Bool);
    pub const POINTER: Type = Type::Primitive(PrimitiveType::Pointer);
    pub const CHAR: Type = Type::Primitive(PrimitiveType::Char);
    pub const NEVER: Type = Type::Primitive(PrimitiveType::Never);

    /// The effect of returning to a return point
    pub const NON_LOCAL_RETURN: Type = Type::UserDefined(Origin::Builtin(Builtin::NonLocalReturn));

    pub const I8: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::I8));
    pub const I16: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::I16));
    pub const I32: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::I32));
    pub const I64: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::I64));
    pub const ISZ: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::Isz));

    pub const U8: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::U8));
    pub const U16: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::U16));
    pub const U64: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::U64));
    pub const USZ: Type = Type::Primitive(PrimitiveType::Int(IntegerKind::Usz));

    pub const F32: Type = Type::Primitive(PrimitiveType::Float(FloatKind::F32));
    pub const F64: Type = Type::Primitive(PrimitiveType::Float(FloatKind::F64));

    pub const REF: Type = Type::Primitive(PrimitiveType::Reference);

    pub const ARRAY: Type = Type::Primitive(PrimitiveType::Array);

    pub const NO_CLOSURE_ENV: Type = Type::Primitive(PrimitiveType::NoClosureEnv);
    pub const ONCE: Type = Type::Primitive(PrimitiveType::Once);
    pub const MANY: Type = Type::Primitive(PrimitiveType::Many);

    /// If this is an `App (UserDefined id) args`, return `App (UserDefined new_name) args`,
    /// otherwise return `UserDefined new_name`
    /// TODO: Remove
    pub fn retarget_user_defined(&self, new_name: TopLevelName) -> Type {
        match self {
            Type::Application(_, args) => {
                Type::Application(Shared::new(Type::UserDefined(Origin::TopLevelDefinition(new_name))), args.clone())
            },
            _ => Type::UserDefined(Origin::TopLevelDefinition(new_name)),
        }
    }

    pub fn integer(kind: crate::lexer::token::IntegerKind) -> Type {
        match kind {
            crate::lexer::token::IntegerKind::I8 => Type::I8,
            crate::lexer::token::IntegerKind::I16 => Type::I16,
            crate::lexer::token::IntegerKind::I32 => Type::I32,
            crate::lexer::token::IntegerKind::I64 => Type::I64,
            crate::lexer::token::IntegerKind::Isz => Type::ISZ,
            crate::lexer::token::IntegerKind::U8 => Type::U8,
            crate::lexer::token::IntegerKind::U16 => Type::U16,
            crate::lexer::token::IntegerKind::U32 => Type::Primitive(PrimitiveType::Int(IntegerKind::U32)),
            crate::lexer::token::IntegerKind::U64 => Type::U64,
            crate::lexer::token::IntegerKind::Usz => Type::USZ,
        }
    }

    pub fn float(kind: crate::lexer::token::FloatKind) -> Type {
        match kind {
            crate::lexer::token::FloatKind::F32 => Type::F32,
            crate::lexer::token::FloatKind::F64 => Type::F64,
        }
    }

    pub fn reference(places: Type, element: Type) -> Type {
        Type::Application(Shared::new(Type::REF), Shared::new(vec![places, element]))
    }

    /// Convert this type to a string (without any coloring)
    pub fn to_string<Db>(&self, bindings: &TypeBindings, names: &impl NameStore, db: &Db) -> String
    where
        Db: DbGet<GetItem>,
    {
        self.display(bindings, names, db).to_string()
    }

    pub fn display<'local, Db, Names>(
        &'local self, bindings: &'local TypeBindings, names: &'local Names, db: &'local Db,
    ) -> TypePrinter<'local, Db, Names>
    where
        Db: DbGet<GetItem>,
    {
        static EMPTY_SET: LazyLock<FxHashSet<TypeVariableId>> = LazyLock::new(Default::default);
        self.display_with_literal_vars(bindings, &EMPTY_SET, &EMPTY_SET, names, db)
    }

    /// Like [Self::display], but unbound variables in the given sets render as their
    /// literal default (I32 or F64) instead of `_`.
    pub fn display_with_literal_vars<'local, Db, Names>(
        &'local self, bindings: &'local TypeBindings, integer_literal_vars: &'local FxHashSet<TypeVariableId>,
        float_literal_vars: &'local FxHashSet<TypeVariableId>, names: &'local Names, db: &'local Db,
    ) -> TypePrinter<'local, Db, Names>
    where
        Db: DbGet<GetItem>,
    {
        TypePrinter {
            typ: self,
            bindings,
            integer_literal_vars,
            float_literal_vars,
            hidden_environments: HiddenEnvironments::None,
            in_signature: false,
            elided_place: ElidedPlace::Infer,
            hide_unshared_environments: false,
            optional_args: OptionalArgs::Unbound,
            number_elided: false,
            hide_unknown_effects: false,
            in_effect: false,
            names,
            db,
        }
    }

    /// Returns true if this is any of the primitive integer types I8, I16, .., Usz, etc.
    pub(crate) fn is_integer(&self) -> bool {
        matches!(self, Type::Primitive(PrimitiveType::Int(_)))
    }

    /// True if this type is `Type::Primitive(PrimitiveType::Error)`
    pub(crate) fn is_error(&self) -> bool {
        matches!(self, Type::Primitive(PrimitiveType::Error))
    }

    /// True if this is a place, a places row, or a projection of one
    pub(crate) fn is_place_row(&self) -> bool {
        matches!(self, Type::Places(_) | Type::Place(..) | Type::PlaceProjection(..))
    }

    /// Follow all of this type's type variable bindings so that we only return
    /// `Type::Variable` if the type variable is unbound. Note that this may still return
    /// a composite type such as `Type::Application` with bound type variables within.
    pub fn follow<'a>(mut self: &'a Self, bindings: &'a TypeBindings) -> &'a Type {
        // Arbitrary upper limit
        for _ in 0..1000 {
            match self {
                typ @ Type::Variable(id) => match bindings.get(id) {
                    Some(binding) => self = binding,
                    None => return typ,
                },
                other => return other,
            }
        }
        panic!("Infinite loop in follow_type!")
    }

    /// Follow two sets of bindings
    pub fn follow_two<'a>(mut self: &'a Self, one: &'a TypeBindings, two: &'a TypeBindings) -> Type {
        // Arbitrary upper limit
        for _ in 0..1000 {
            match self {
                typ @ Type::Variable(id) => {
                    if let Some(binding) = one.get(id) {
                        self = binding;
                    } else if let Some(binding) = two.get(id) {
                        self = binding;
                    } else {
                        return typ.clone();
                    }
                },
                other => return other.clone(),
            }
        }
        panic!("Infinite loop in follow_two!")
    }

    /// True if a type variable is unbound, besides row tails and each one `ignored` returns true for
    pub fn has_unbound_type_variables_besides(
        &self, bindings: &TypeBindings, ignored: &dyn Fn(TypeVariableId) -> bool,
    ) -> bool {
        let unbound = |typ: &Type| typ.has_unbound_type_variables_besides(bindings, ignored);
        match self.follow(bindings) {
            Type::Variable(id) => !ignored(*id),
            Type::Primitive(_)
            | Type::Generic(_)
            | Type::UserDefined(_)
            | Type::U32(_)
            | Type::Place(..)
            | Type::Effects(_)
            | Type::Places(_)
            | Type::PlaceProjection(..) => false,
            Type::Function(function) => {
                unbound(&function.once)
                    || function.parameters.iter().any(|param| unbound(&param.typ))
                    || unbound(&function.environment)
                    || unbound(&function.return_type)
            },
            Type::Application(constructor, args) => unbound(constructor) || args.iter().any(unbound),
            Type::Forall(_, typ) => unbound(typ),
            Type::Tuple(elements) => elements.iter().any(unbound),
        }
    }

    /// Similar to [Self::follow] but will replace all bound type variables reachable within
    /// this type with their bindings if found. This is sometimes referred to as "zonking."
    pub fn follow_all(&self, bindings: &TypeBindings) -> Type {
        self.follow_all_two(bindings, &TypeBindings::default())
    }

    pub fn follow_all_two(&self, bindings: &TypeBindings, more_bindings: &TypeBindings) -> Type {
        self.follow_all_opt(bindings, more_bindings).unwrap_or_else(|| self.clone())
    }

    /// Returns `Some(new_type)` when a binding was substituted somewhere in this subtree, and `None`
    /// when the subtree is unchanged so the caller can reuse the original `Arc` instead of allocating.
    pub(super) fn follow_all_opt(&self, bindings: &TypeBindings, more_bindings: &TypeBindings) -> Option<Type> {
        match self {
            Type::Primitive(_) | Type::Generic(_) | Type::UserDefined(_) | Type::U32(_) | Type::Place(..) => None,
            Type::Variable(id) => {
                let binding = bindings.get(id).or_else(|| more_bindings.get(id))?;
                Some(binding.follow_all_two(bindings, more_bindings))
            },
            Type::Function(function) => {
                let parameters = Self::follow_all_each(&function.parameters, |param| {
                    param.typ.follow_all_opt(bindings, more_bindings).map(|typ| param.with_type(typ))
                });

                let once = function.once.follow_all_opt(bindings, more_bindings);
                let environment = function.environment.follow_all_opt(bindings, more_bindings);
                let return_type = function.return_type.follow_all_opt(bindings, more_bindings);
                let effects = function.effects.follow_all_opt(bindings, more_bindings);
                if once.is_none()
                    && parameters.is_none()
                    && environment.is_none()
                    && return_type.is_none()
                    && effects.is_none()
                {
                    return None;
                }

                Some(Type::Function(Shared::new(FunctionType {
                    once: once.unwrap_or_else(|| function.once.clone()),
                    parameters: parameters.unwrap_or_else(|| function.parameters.clone()),
                    environment: environment.unwrap_or_else(|| function.environment.clone()),
                    return_type: return_type.unwrap_or_else(|| function.return_type.clone()),
                    effects: effects.unwrap_or_else(|| function.effects.clone()),
                })))
            },
            Type::Application(constructor, args) => {
                let new_constructor = constructor.follow_all_opt(bindings, more_bindings);
                let new_args = Self::follow_all_each(&args[..], |arg| arg.follow_all_opt(bindings, more_bindings));
                if new_constructor.is_none() && new_args.is_none() {
                    return None;
                }
                let constructor = new_constructor.map(Shared::new).unwrap_or_else(|| constructor.clone());
                let args = new_args.map(Shared::new).unwrap_or_else(|| args.clone());
                Some(Type::Application(constructor, args))
            },
            Type::Forall(generics, typ) => {
                let typ = typ.follow_all_opt(bindings, more_bindings)?;
                Some(Type::Forall(generics.clone(), Shared::new(typ)))
            },
            Type::Tuple(elements) => {
                let new_elements = Self::follow_all_each(elements, |t| t.follow_all_opt(bindings, more_bindings))?;
                Some(Type::Tuple(Shared::new(new_elements)))
            },
            Type::Effects(effects) => {
                let effects = Self::follow_all_each(effects.as_ref()?, |e| e.follow_all_opt(bindings, more_bindings))?;
                Some(Type::effects(&effects, bindings, more_bindings))
            },
            Type::Places(places) => {
                let places = Self::follow_all_each(places.as_ref()?, |p| p.follow_all_opt(bindings, more_bindings))?;
                Some(Type::places(&places, bindings, more_bindings))
            },
            Type::PlaceProjection(base, segments, mode) => {
                let base = base.follow_all_opt(bindings, more_bindings)?;
                Some(Type::project_place_with_mode(&base, segments, *mode, bindings, more_bindings))
            },
        }
    }

    /// Map `f` over `items`, cloning any element for which `f` returns `None`. Returns
    /// `Some(new_vec)` if at least one element changed, or `None` if none did.
    fn follow_all_each<T: Clone>(items: &[T], mut f: impl FnMut(&T) -> Option<T>) -> Option<Vec<T>> {
        let mut result: Option<Vec<T>> = None;
        for (i, item) in items.iter().enumerate() {
            match f(item) {
                Some(new) => result.get_or_insert_with(|| items[..i].to_vec()).push(new),
                None => {
                    if let Some(new_items) = result.as_mut() {
                        new_items.push(item.clone());
                    }
                },
            }
        }
        result
    }

    /// Similar to substitute, but substitutes `Type::Generic` instead of `Type::TypeVariable`
    pub fn substitute(&self, bindings_to_substitute: &GenericSubstitutions, bindings_in_scope: &TypeBindings) -> Type {
        self.substitute_opt(bindings_to_substitute, bindings_in_scope).unwrap_or_else(|| self.clone())
    }

    /// Returns `Some(new_type)` when a substitution changed something in this subtree, and `None`
    /// when the subtree is unchanged
    fn substitute_opt(
        &self, bindings_to_substitute: &GenericSubstitutions, bindings_in_scope: &TypeBindings,
    ) -> Option<Type> {
        // A composite reached by following a bound type variable must resolve to that binding rather
        // than reuse `self` (the variable), so it can never report "unchanged".
        let self_is_var = matches!(self, Type::Variable(_));

        match self.follow(bindings_in_scope) {
            Type::Primitive(_) | Type::UserDefined(_) | Type::U32(_) | Type::Place(..) => None,
            Type::Generic(generic) => bindings_to_substitute.get(generic).cloned(),
            Type::Variable(id) => bindings_to_substitute.get(&Generic::Inferred(*id)).cloned(),
            Type::Function(function) => {
                let parameters = Self::follow_all_each(&function.parameters, |param| {
                    param.typ.substitute_opt(bindings_to_substitute, bindings_in_scope).map(|typ| param.with_type(typ))
                });
                let environment = function.environment.substitute_opt(bindings_to_substitute, bindings_in_scope);
                let return_type = function.return_type.substitute_opt(bindings_to_substitute, bindings_in_scope);
                let effects = function.effects.substitute_opt(bindings_to_substitute, bindings_in_scope);
                let once = function.once.substitute_opt(bindings_to_substitute, bindings_in_scope);
                if once.is_none()
                    && parameters.is_none()
                    && environment.is_none()
                    && return_type.is_none()
                    && effects.is_none()
                    && !self_is_var
                {
                    return None;
                }
                Some(Type::Function(Shared::new(FunctionType {
                    once: once.unwrap_or_else(|| function.once.clone()),
                    parameters: parameters.unwrap_or_else(|| function.parameters.clone()),
                    environment: environment.unwrap_or_else(|| function.environment.clone()),
                    return_type: return_type.unwrap_or_else(|| function.return_type.clone()),
                    effects: effects.unwrap_or_else(|| function.effects.clone()),
                })))
            },
            Type::Application(constructor, args) => {
                let new_constructor = constructor.substitute_opt(bindings_to_substitute, bindings_in_scope);
                let new_args = Self::follow_all_each(&args[..], |arg| {
                    arg.substitute_opt(bindings_to_substitute, bindings_in_scope)
                });
                if new_constructor.is_none() && new_args.is_none() && !self_is_var {
                    return None;
                }
                let constructor = new_constructor.map(Shared::new).unwrap_or_else(|| constructor.clone());
                let args = new_args.map(Shared::new).unwrap_or_else(|| args.clone());
                Some(Type::Application(constructor, args))
            },
            Type::Forall(generics, typ) => {
                // We need to remove any generics in `generics` that are in `bindings`,
                // but we wan't to avoid allocating a new map in the common case where there are
                // no conflicts.
                let mut bindings = Cow::Borrowed(bindings_to_substitute);

                for generic in generics.iter() {
                    if bindings.contains_key(generic) {
                        let mut new_bindings = bindings.into_owned();
                        new_bindings.remove(generic);
                        bindings = Cow::Owned(new_bindings);
                    }
                }
                Some(typ.substitute_opt(&bindings, bindings_in_scope).unwrap_or_else(|| (**typ).clone()))
            },
            Type::Tuple(elements) => {
                let new_elements =
                    Self::follow_all_each(elements, |t| t.substitute_opt(bindings_to_substitute, bindings_in_scope));
                if new_elements.is_none() && !self_is_var {
                    return None;
                }
                let elements = new_elements.unwrap_or_else(|| elements.to_vec());
                Some(Type::Tuple(Shared::new(elements)))
            },
            Type::Effects(effects) => {
                let new_effects = effects.as_ref().and_then(|effects| {
                    Self::follow_all_each(effects, |e| e.substitute_opt(bindings_to_substitute, bindings_in_scope))
                });
                if new_effects.is_none() && !self_is_var {
                    return None;
                }
                let entries = match &new_effects {
                    Some(new_effects) => new_effects.as_slice(),
                    None => effects.as_ref().map_or(&[][..], |effects| effects.as_slice()),
                };
                Some(Type::effects(entries, bindings_in_scope, &Default::default()))
            },
            Type::Places(places) => {
                let new_places = places.as_ref().and_then(|places| {
                    Self::follow_all_each(places, |p| p.substitute_opt(bindings_to_substitute, bindings_in_scope))
                });
                if new_places.is_none() && !self_is_var {
                    return None;
                }
                let entries = match &new_places {
                    Some(new_places) => new_places.as_slice(),
                    None => places.as_ref().map_or(&[][..], |places| places.as_slice()),
                };
                Some(Type::places(entries, bindings_in_scope, &Default::default()))
            },
            Type::PlaceProjection(base, segments, mode) => {
                let new_base = base.substitute_opt(bindings_to_substitute, bindings_in_scope);
                if new_base.is_none() && !self_is_var {
                    return None;
                }
                let base = new_base.as_ref().unwrap_or(base.as_ref());
                Some(Type::project_place_with_mode(base, segments, *mode, bindings_in_scope, &Default::default()))
            },
        }
    }

    /// Apply a [Type::Forall] to the given type arguments. The given arguments should
    /// be [Type]s in the current context, and the returned [Type] will be in the current
    /// context as well.
    ///
    /// If this type is not a [Type::Forall], nothing will be done aside from checking the
    /// argument count is zero.
    ///
    /// Panics if `arguments.len() != self.generics.len()`
    pub fn apply_type(&self, arguments: &[Type], bindings_in_scope: &TypeBindings) -> Type {
        // TODO: Re-add
        // assert_eq!(arguments.len(), self.generics.len());
        match self {
            Type::Forall(generics, typ) => {
                let substitutions =
                    generics.iter().zip(arguments).map(|(generic, argument)| (*generic, argument.clone())).collect();
                typ.substitute(&substitutions, bindings_in_scope)
            },
            other => other.clone(),
        }
    }

    /// If this type is `Type::Forall(_, typ)`, return `typ`.
    /// Otherwise, return the type as-is.
    pub fn ignore_forall(&self) -> &Self {
        match self {
            Type::Forall(_, typ) => typ,
            other => other,
        }
    }

    /// Convert an ast type to a Type as closely as possible.
    ///
    /// Issues error(s) if:
    /// - A type is not applied to the correct number of kinds of arguments
    /// - The final converted type is not of kind [Kind::Type]
    /// - A name [Origin] was used which does not point to a type
    pub(crate) fn from_cst_type(
        typ: &cst::Type, resolve: &ResolutionResult, db: &DbHandle, next_id: &mut u32, local_kinds: &mut LocalKinds,
        insert_implicit_type_vars: bool, open_effects_by_default: bool,
    ) -> Type {
        Self::from_cst_type_with_kind(
            typ,
            Kind::Type,
            resolve,
            db,
            next_id,
            local_kinds,
            insert_implicit_type_vars,
            open_effects_by_default,
            Omissions::Fresh,
            None,
        )
    }

    /// Converts an ast type to a generalized Type, with any free type variables
    /// replaced with a `Type::Generic(Generic::Inferred(id))` - although the type will
    /// will not be wrapped in a `forall`.
    pub(crate) fn from_cst_type_generalized(
        typ: &cst::Type, resolve: &crate::name_resolution::ResolutionResult, db: &DbHandle,
        insert_implicit_type_vars: bool, open_effects_by_default: bool,
    ) -> Type {
        Self::generalized(|next_id| {
            let mut local_kinds = LocalKinds::default();
            Self::from_cst_type_with_kind(
                typ,
                Kind::Type,
                resolve,
                db,
                next_id,
                &mut local_kinds,
                insert_implicit_type_vars,
                open_effects_by_default,
                Omissions::Rigid,
                None,
            )
        })
    }

    /// Run `convert` with fresh ids from 0, then generalize the type variables it created
    pub(crate) fn generalized(convert: impl FnOnce(&mut u32) -> Type) -> Type {
        let mut next_id = 0;
        let typ = convert(&mut next_id);

        if next_id == 0 {
            // fast track - if no type variables were created, we have nothing to replace
            typ
        } else {
            typ.generalize_body(&TypeBindings::default()).1
        }
    }

    /// Convert this [cst::Type] into a [Type] with the expected [Kind].
    /// Error if the converted [Kind] does not match the expected [Kind].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_cst_type_with_kind(
        typ: &cst::Type, expected: Kind, resolve: &ResolutionResult, db: &DbHandle, next_id: &mut u32,
        local_kinds: &mut LocalKinds, insert_implicit_type_vars: bool, open_effects_by_default: bool,
        omissions: Omissions, local_place: LocalPlace,
    ) -> Type {
        let mut visited = Vec::new();
        TypeConverter::new(
            resolve,
            db,
            next_id,
            local_kinds,
            insert_implicit_type_vars,
            open_effects_by_default,
            &mut visited,
        )
        .with_omissions(omissions)
        .with_local_place(local_place)
        .convert_with_kind(typ, expected)
    }

    /// Converts the type of a constructor expression. A constructor's type may omit any of its type
    /// arguments, in which case it is applied to a fresh type variable for each. Type aliases are expanded.
    pub(crate) fn from_cst_constructor_type(
        typ: &cst::Type, resolve: &ResolutionResult, db: &DbHandle, next_id: &mut u32, local_place: LocalPlace,
    ) -> Type {
        let mut visited = Vec::new();
        let mut local_kinds = LocalKinds::default();
        let mut converter = TypeConverter::new(resolve, db, next_id, &mut local_kinds, true, true, &mut visited)
            .with_local_place(local_place);
        let (converted, kind) = converter.convert(typ, None);
        let arity = kind.required_argument_count();
        if arity == 0 {
            return converted;
        }
        let args = mapvec(0..arity, |_| converter.next_type_variable());
        converter.apply_type_constructor(converted, &kind, args, &typ.location).0
    }

    /// Convert a definition's function type; a top-level `signature`'s elided parts convert as `omissions` says
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_cst_function(
        function: &cst::FunctionType, resolve: &ResolutionResult, db: &DbHandle, next_id: &mut u32,
        open_effects_by_default: bool, signature: bool, omissions: Omissions, local_place: LocalPlace,
    ) -> Type {
        let mut local_kinds = LocalKinds::default();
        let mut visited = Vec::new();
        let elision = if signature { Elision::Signature } else { Elision::Infer };
        TypeConverter::new(resolve, db, next_id, &mut local_kinds, true, open_effects_by_default, &mut visited)
            .with_omissions(omissions)
            .with_local_place(local_place)
            .convert_function(function, elision, None)
    }

    /// Convert a top-level definition's type annotation; its function type's elided parameter
    /// places convert as `omissions` says
    pub(crate) fn from_cst_annotation(
        typ: &cst::Type, resolve: &ResolutionResult, db: &DbHandle, next_id: &mut u32, open_effects_by_default: bool,
        omissions: Omissions,
    ) -> Type {
        let mut local_kinds = LocalKinds::default();
        let mut visited = Vec::new();
        TypeConverter::new(resolve, db, next_id, &mut local_kinds, true, open_effects_by_default, &mut visited)
            .with_omissions(omissions)
            .convert_annotation(typ)
    }

    /// Convert an effects clause into an effect row [Type].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_cst_effects_clause(
        effects: Option<&[cst::Type]>, resolve: &ResolutionResult, db: &DbHandle, next_id: &mut u32,
        local_kinds: &mut LocalKinds, insert_implicit_type_vars: bool, open_effects_by_default: bool,
        local_place: LocalPlace,
    ) -> Type {
        let mut visited = Vec::new();
        TypeConverter::new(
            resolve,
            db,
            next_id,
            local_kinds,
            insert_implicit_type_vars,
            open_effects_by_default,
            &mut visited,
        )
        .with_local_place(local_place)
        .convert_effects_clause(effects, None)
    }
}

/// Make each of `args` given for a mutable place parameter of `definition` mutable
pub(crate) fn apply_parameter_modes(definition: &cst::TypeDefinition, args: &mut [Type]) {
    let none = TypeBindings::default();
    for (param, arg) in definition.generics.iter().zip(args) {
        if param.mutable {
            *arg = Type::apply_place_mode(arg, PlaceMode::Mut, &none, &none);
        }
    }
}

/// The name error messages use for the generic `generic` of `definition`, which is spellable even if the generic isn't
pub(crate) fn generic_display_name(
    definition: &cst::TypeDefinition, generic: usize, context: &DesugarContext,
) -> String {
    if Some(generic) == definition.impl_generic_index() {
        IMPL_GENERIC_DISPLAY_NAME.to_string()
    } else if Some(generic) == definition.implicit_place_index() {
        IMPLICIT_PLACE_DISPLAY_NAME.to_string()
    } else {
        context[definition.generics[generic].name].to_string()
    }
}

/// What to do when a type hole is encountered
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum Omissions {
    /// Each is a fresh type variable
    Fresh,
    /// Each is a unique rigid [Generic::Elided]
    Rigid,
    /// Omitting a type argument is an error
    Error,
    /// Omitting a type argument is an error, except for an implicit place which is this place
    ImplicitPlace(NameId),
}

impl Omissions {
    /// How omitted type arguments convert within the body of `definition`
    pub(crate) fn within(definition: &cst::TypeDefinition) -> Self {
        definition.implicit_place().map_or(Omissions::Error, Omissions::ImplicitPlace)
    }
}

/// Gives the place of a local variable named by a `'x` in a type, see
/// [ResolutionResult::local_place_roots]. Only the type checker knows these, without it every
/// `'x` converts to a generic.
pub(crate) type LocalPlace<'a> = Option<&'a dyn Fn(NameId) -> Type>;

/// Converts a [cst::Type] to a type-checker [Type].
struct TypeConverter<'a, 'b> {
    resolve: &'a ResolutionResult,
    db: &'a DbHandle<'b>,
    next_id: &'a mut u32,
    local_kinds: &'a mut LocalKinds,
    insert_implicit_type_vars: bool,

    /// Whether an omitted `can` clause converts to an open effect row instead of a closed one.
    open_effects_by_default: bool,

    /// The stack of type aliases currently being expanded, used to detect recursive aliases
    visited: &'a mut Vec<TopLevelName>,

    /// What an elided place converts to here
    elided_place: ElidedPlace,

    /// What each part left out of a type converts to
    omissions: Omissions,

    /// True while converting a parameter of a top-level signature, where each [cst::TypeKind::RigidHole]
    /// converts as [Omissions] says
    in_signature_parameter: bool,

    local_place: LocalPlace<'a>,
}

/// Which elision rules a function type's parameters follow
#[derive(Clone, Copy, PartialEq, Eq)]
enum Elision {
    /// Elided places are fresh variables
    Infer,
    /// A top-level annotation's elided parameter places convert as [Omissions] says
    Annotation,
    /// A top-level lambda's signature also names places after parameters and shares bare parameters' effects
    Signature,
}

/// What an elided place converts to
#[derive(Clone)]
pub(super) enum ElidedPlace {
    /// A fresh place variable
    Infer,
    /// A place in a signature's parameter: the parameter's own place first, if any, then places
    /// converted as [Omissions] says
    Parameter(Option<Type>),
    /// A place in a return type, which refers to the function's only input place
    Return(Type),
}

impl<'a, 'b> TypeConverter<'a, 'b> {
    fn new(
        resolve: &'a ResolutionResult, db: &'a DbHandle<'b>, next_id: &'a mut u32, local_kinds: &'a mut LocalKinds,
        insert_implicit_type_vars: bool, open_effects_by_default: bool, visited: &'a mut Vec<TopLevelName>,
    ) -> Self {
        TypeConverter {
            resolve,
            db,
            next_id,
            local_kinds,
            insert_implicit_type_vars,
            open_effects_by_default,
            visited,
            elided_place: ElidedPlace::Infer,
            omissions: Omissions::Fresh,
            in_signature_parameter: false,
            local_place: None,
        }
    }

    fn with_omissions(mut self, omissions: Omissions) -> Self {
        self.omissions = omissions;
        self
    }

    fn with_local_place(mut self, local_place: LocalPlace<'a>) -> Self {
        self.local_place = local_place;
        self
    }

    /// The place of the local variable `root` names, if it names one
    fn local_place_root(&self, root: NameId) -> Option<Type> {
        let local_place = self.local_place?;
        match self.resolve.name_origins.get(&root) {
            Some(Origin::Local(local)) if self.resolve.local_place_roots.contains(local) => Some(local_place(*local)),
            _ => None,
        }
    }

    /// Convert `typ` and error if its [Kind] does not unify with `expected`.
    fn convert_with_kind(&mut self, typ: &cst::Type, expected: Kind) -> Type {
        let (converted, kind) = self.convert(typ, Some(&expected));
        self.check_kind(kind, expected, &typ.location);
        converted
    }

    /// Error if `actual` does not unify with `expected`
    fn check_kind(&self, actual: Kind, expected: Kind, location: &Location) {
        if !expected.unifies(&actual) {
            self.db.accumulate(Diagnostic::ExpectedKind { actual, expected, location: location.clone() });
        }
    }

    /// Convert a [cst::Type] into a [Type]. Returns the converted type and its kind.
    /// Does not error if the result is not of kind [Kind::Type].
    fn convert(&mut self, typ: &cst::Type, expected: Option<&Kind>) -> (Type, Kind) {
        match &typ.kind {
            crate::parser::cst::TypeKind::Integer(kind) => {
                let typ = match kind {
                    IntegerKind::I8 => Type::I8,
                    IntegerKind::I16 => Type::I16,
                    IntegerKind::I32 => Type::I32,
                    IntegerKind::I64 => Type::I64,
                    IntegerKind::Isz => Type::ISZ,
                    IntegerKind::U8 => Type::U8,
                    IntegerKind::U16 => Type::U16,
                    IntegerKind::U32 => Type::Primitive(PrimitiveType::Int(IntegerKind::U32)),
                    IntegerKind::U64 => Type::U64,
                    IntegerKind::Usz => Type::USZ,
                };
                (typ, Kind::Type)
            },
            crate::parser::cst::TypeKind::Float(kind) => match kind {
                FloatKind::F32 => (Type::F32, Kind::Type),
                FloatKind::F64 => (Type::F64, Kind::Type),
            },
            crate::parser::cst::TypeKind::Char => (Type::CHAR, Kind::Type),
            crate::parser::cst::TypeKind::Named(path) => {
                let origin = self.resolve.path_origins.get(path).copied();
                let location = &typ.location;
                let (typ, kind) =
                    Type::convert_origin_to_type(origin, self.db, location, self.local_kinds, Type::UserDefined);

                if let Type::UserDefined(Origin::TopLevelDefinition(name)) = typ
                    && let (item, ctx) = GetItem(name.top_level_item).get(self.db)
                    && let Some(definition) = item.type_definition()
                {
                    // A bare type with all-default parameters gets them, unless it is an application head or constructor
                    if expected.is_some()
                        && kind.required_argument_count() != 0
                        && definition.required_generic_count() == 0
                    {
                        return self.convert_application(typ, kind, &[], location);
                    }

                    if matches!(kind, Kind::Type | Kind::Effect)
                        && let Some(expanded) = self.expand_if_alias(name, &ctx, definition, &[])
                    {
                        return expanded;
                    }
                }
                (typ, kind)
            },
            crate::parser::cst::TypeKind::Variable(name) => self.convert_type_variable(*name, expected, &typ.location),
            crate::parser::cst::TypeKind::Place(paths) => {
                let none = TypeBindings::default();
                let entries = mapvec(paths, |path| {
                    let root = self.local_place_root(path.root).unwrap_or_else(|| {
                        let (root, kind) = self.convert_type_variable(path.root, Some(&Kind::Place), &typ.location);
                        self.check_kind(kind, Kind::Place, &typ.location);
                        root
                    });
                    Type::project_place(&root, &path.segments, &none, &none)
                });
                let place =
                    if let [entry] = entries.as_slice() { entry.clone() } else { Type::places(&entries, &none, &none) };
                (place, Kind::Place)
            },
            crate::parser::cst::TypeKind::Function(function) => {
                (self.convert_function(function, Elision::Infer, None), Kind::Type)
            },
            crate::parser::cst::TypeKind::Error => (Type::ERROR, Kind::Error),
            crate::parser::cst::TypeKind::Unit => (Type::UNIT, Kind::Type),
            crate::parser::cst::TypeKind::Application(f, args) => {
                let reference_mode = match &f.kind {
                    crate::parser::cst::TypeKind::Reference(kind) => PlaceMode::of_reference(*kind),
                    _ => None,
                };
                // A type variable applied to arguments, like the `f` in `f a`, must be a type constructor
                let constructor = Kind::from_args(vec![Kind::Type; args.len()]);
                let expected = matches!(f.kind, crate::parser::cst::TypeKind::Variable(_)).then_some(&constructor);
                let (f, f_kind) = self.convert(f, expected);
                let (typ, kind) = self.convert_application(f, f_kind, args, &typ.location);
                match (reference_mode, typ) {
                    // `mut 'p t` is `ref (mut 'p) t`
                    (Some(mode), Type::Application(_, args)) if args.len() == 2 => {
                        let none = TypeBindings::default();
                        let places = Type::apply_place_mode(&args[0], mode, &none, &none);
                        (Type::reference(places, args[1].clone()), kind)
                    },
                    (_, typ) => (typ, kind),
                }
            },
            crate::parser::cst::TypeKind::Reference(_) => (Type::REF, Kind::from_args(vec![Kind::Place, Kind::Type])),
            crate::parser::cst::TypeKind::PlaceMode(kind, place) => {
                let place = self.convert_with_kind(place, Kind::Place);
                match PlaceMode::of_reference(*kind) {
                    Some(mode) => {
                        let none = TypeBindings::default();
                        (Type::apply_place_mode(&place, mode, &none, &none), Kind::Place)
                    },
                    None => (place, Kind::Place),
                }
            },
            crate::parser::cst::TypeKind::Par(place) => {
                let (place, mode) = self.convert_par_place(place);
                let none = TypeBindings::default();
                let mode = mode.unwrap_or(PlaceMode::ParImm);
                (Type::apply_place_mode(&place, mode, &none, &none), Kind::Place)
            },
            crate::parser::cst::TypeKind::NoClosureEnv => (Type::NO_CLOSURE_ENV, Kind::Type),
            crate::parser::cst::TypeKind::Tuple(elements) => {
                let elements = mapvec(elements, |t| self.convert_with_kind(t, Kind::Type));
                (Type::Tuple(Shared::new(elements)), Kind::Type)
            },
            crate::parser::cst::TypeKind::RigidHole if self.in_signature_parameter => (self.next_omitted(), Kind::Type),
            crate::parser::cst::TypeKind::Hole | crate::parser::cst::TypeKind::RigidHole
                if self.insert_implicit_type_vars =>
            {
                (self.next_omitted(), expected.cloned().unwrap_or(Kind::Type))
            },
            crate::parser::cst::TypeKind::Hole | crate::parser::cst::TypeKind::RigidHole => {
                self.db.accumulate(Diagnostic::HoleCantBeUsed { location: typ.location.clone() });
                (Type::ERROR, Kind::Error)
            },
            // TODO: There is a separate check in type definition bodies to reject these.
            // Rework it to be more similar to the HoleCantBeUsed above.
            crate::parser::cst::TypeKind::ImplicitPlace { unstable } => {
                let mut place = match &mut self.elided_place {
                    ElidedPlace::Infer => self.next_type_variable(),
                    ElidedPlace::Parameter(own) => own.take().unwrap_or_else(|| self.next_omitted()),
                    ElidedPlace::Return(place) => place.clone(),
                };
                if *unstable {
                    let none = TypeBindings::default();
                    place = Type::project_place(&place, &[PlaceSegment::Unstable], &none, &none);
                }
                (place, Kind::Place)
            },
            crate::parser::cst::TypeKind::IntegerConstant(v) => (Type::U32(*v), Kind::U32),
            crate::parser::cst::TypeKind::Pure => (Type::pure(), Kind::Effect),
            crate::parser::cst::TypeKind::EffectUnion(operands) => {
                (self.convert_effect_row_entries(operands, None), Kind::Effect)
            },
            crate::parser::cst::TypeKind::Forall(generics, body) => {
                self.declare_forall_kinds(generics);
                self.convert(body, expected)
            },
        }
    }

    /// Record the kind of each generic in an explicit `forall`
    fn declare_forall_kinds(&mut self, generics: &cst::Generics) {
        for param in generics {
            let kind = param.kind.map(kind_from_annotation).unwrap_or(Kind::Type);
            self.local_kinds.insert(param.name, kind);
        }
    }

    /// Convert a top-level definition's type annotation; its function type's elided parameter places are rigid
    fn convert_annotation(&mut self, typ: &cst::Type) -> Type {
        match &typ.kind {
            cst::TypeKind::Function(function) => self.convert_function(function, Elision::Annotation, None),
            cst::TypeKind::Forall(generics, body) => {
                self.declare_forall_kinds(generics);
                self.convert_annotation(body)
            },
            _ => self.convert_with_kind(typ, Kind::Type),
        }
    }

    /// Convert a type variable or place name, recording its kind as `expected` if it has none yet
    fn convert_type_variable(&mut self, name: NameId, expected: Option<&Kind>, location: &Location) -> (Type, Kind) {
        let origin = self.resolve.name_origins.get(&name).copied();
        if let (Some(expected), Some(Origin::Local(name_id))) = (expected, origin) {
            self.local_kinds.entry(name_id).or_insert_with(|| expected.clone());
        }
        Type::convert_origin_to_type(origin, self.db, location, self.local_kinds, |origin| {
            Type::Generic(Generic::Named(origin))
        })
    }

    /// Apply the type constructor `f` to `args`, filling in the defaults of any omitted trailing arguments
    fn convert_application(&mut self, f: Type, f_kind: Kind, args: &[cst::Type], location: &Location) -> (Type, Kind) {
        let arity = f_kind.required_argument_count();
        let name = match &f {
            Type::UserDefined(Origin::TopLevelDefinition(name)) => Some(*name),
            _ => None,
        };

        if !f_kind.accepts_n_arguments(args.len()) {
            let required = name.and_then(|name| self.required_parameter_count(name)).unwrap_or(arity);
            if !(required..arity).contains(&args.len()) {
                let expected = if args.len() < required { required } else { arity };
                let location = location.clone();
                self.db.accumulate(Diagnostic::FunctionArgCountMismatch { actual: args.len(), expected, location });
                return (Type::ERROR, Kind::Type);
            }
        }

        let mut converted_args = mapvec(args.iter().enumerate(), |(i, arg)| {
            let expected_kind = f_kind.get_nth_parameter_kind(i);
            self.convert_with_kind(arg, expected_kind)
        });

        if let Some(name) = name
            && converted_args.len() < arity
        {
            self.push_default_arguments(name, &f_kind, &mut converted_args, location);
        }

        assert!(!converted_args.is_empty());
        self.apply_type_constructor(f, &f_kind, converted_args, location)
    }

    /// Apply `constructor` to `args`, expanding any type or effect alias.
    fn apply_type_constructor(
        &mut self, constructor: Type, kind: &Kind, mut args: Vec<Type>, location: &Location,
    ) -> (Type, Kind) {
        if let Type::UserDefined(Origin::TopLevelDefinition(name)) = &constructor
            && let (item, ctx) = GetItem(name.top_level_item).get(self.db)
            && let Some(definition) = item.type_definition()
        {
            self.check_parameter_modes(definition, &ctx, &args, location);
            apply_parameter_modes(definition, &mut args);
            if let Some(expanded) = self.expand_if_alias(*name, &ctx, definition, &args) {
                return expanded;
            }
        }

        let typ = Type::Application(Shared::new(constructor), Shared::new(args));
        (typ, kind.result_kind())
    }

    /// Report each of `args` given as `imm` for a mutable place parameter of `definition`
    fn check_parameter_modes(
        &self, definition: &cst::TypeDefinition, ctx: &DesugarContext, args: &[Type], location: &Location,
    ) {
        let none = TypeBindings::default();
        for (i, (param, arg)) in definition.generics.iter().zip(args).enumerate() {
            if !param.mutable {
                continue;
            }
            let entries = Type::canonicalize_places(std::slice::from_ref(arg), &none, &none);
            if entries.iter().any(|entry| entry_mode(entry) == Some(PlaceMode::Imm)) {
                let typ = ctx[definition.name].to_string();
                let param = generic_display_name(definition, i, ctx);
                self.db.accumulate(Diagnostic::ImmPlaceForMutParameter { typ, param, location: location.clone() });
            }
        }
    }

    /// The minimum number of arguments `name` accepts. Returns `None` if it is not a type definition
    fn required_parameter_count(&self, name: TopLevelName) -> Option<usize> {
        let (item, _) = GetItem(name.top_level_item).get(self.db);
        let cst::TopLevelItemKind::TypeDefinition(definition) = &item.kind else {
            return None;
        };
        Some(definition.required_generic_count())
    }

    /// Push the defaults of `name`'s parameters after `args`
    fn push_default_arguments(&mut self, name: TopLevelName, kind: &Kind, args: &mut Vec<Type>, location: &Location) {
        let (item, ctx) = GetItem(name.top_level_item).get(self.db);
        let cst::TopLevelItemKind::TypeDefinition(definition) = &item.kind else {
            return;
        };

        for (i, param) in definition.generics.iter().enumerate().skip(args.len()) {
            let default = param.default.as_ref().expect("omitted parameters should all have defaults");

            let cant_infer = !self.insert_implicit_type_vars
                || matches!(self.omissions, Omissions::Error | Omissions::ImplicitPlace(_));
            let typ = match self.omissions {
                Omissions::ImplicitPlace(place) if definition.implicit_place_index() == Some(i) => {
                    Type::Generic(Generic::Named(Origin::Local(place)))
                },
                _ if cant_infer && default.contains_hole() => {
                    let typ = ctx[definition.name].to_string();
                    let param = generic_display_name(definition, i, &ctx);
                    self.db.accumulate(Diagnostic::DefaultHoleCantBeUsed { typ, param, location: location.clone() });
                    Type::ERROR
                },
                _ => {
                    let implicit = self.insert_implicit_type_vars;
                    let kind = kind.get_nth_parameter_kind(i);
                    self.expand_alias(name, &ctx, definition, args, implicit, |converter| {
                        converter.convert_with_kind(default, kind)
                    })
                },
            };
            args.push(typ);
        }
    }

    /// Convert a function type, following `elision`'s rules for its parameters
    fn convert_function(
        &mut self, function: &cst::FunctionType, elision: Elision, implicit_effects: Option<Type>,
    ) -> Type {
        // TODO: Places a callee provides (callback parameters, `can` clauses) need a `forall` on their function type
        let signature = elision == Elision::Signature;

        // Parameters without a `can` clause share the signature's row variable, or a fresh one
        let row_variable = function.effects.iter().flatten().find(|e| matches!(e.kind, cst::TypeKind::Variable(_)));
        let has_bare_parameter = function.parameters.iter().any(|param| param.typ.is_function_without_effects());
        let parameter_row = (signature && has_bare_parameter).then(|| match row_variable {
            Some(variable) => self.convert_with_kind(variable, Kind::Effect),
            None => self.next_omitted(),
        });

        let outer_in_signature_parameter = self.in_signature_parameter;
        self.in_signature_parameter |= elision != Elision::Infer;
        let parameters = mapvec(&function.parameters, |param| {
            let typ = match &param.typ.kind {
                cst::TypeKind::Function(bare) if signature && bare.effects.is_none() => {
                    self.convert_function(bare, Elision::Infer, parameter_row.clone())
                },
                _ if elision != Elision::Infer => {
                    let place = ElidedPlace::Parameter(self.parameter_place(param));
                    self.convert_with_place(&param.typ, place)
                },
                _ => self.convert_with_place(&param.typ, ElidedPlace::Infer),
            };
            ParameterType::new(typ, param.is_implicit)
        });
        self.in_signature_parameter = outer_in_signature_parameter;
        let par = function.environment.as_deref().and_then(|environment| match &environment.kind {
            cst::TypeKind::Par(places) => Some((places, &environment.location)),
            _ => None,
        });
        let mut environment = match function.environment.as_ref() {
            Some(_) if par.is_some() => Type::NO_CLOSURE_ENV,
            Some(environment) => self.convert_with_place(environment, ElidedPlace::Infer),
            None => Type::NO_CLOSURE_ENV,
        };

        let return_place = self.elided_return_place(function, &parameters, &environment);
        let return_type = self.convert_with_place(&function.return_type, return_place);

        // A bare parameter's effects are its signature's row variable, added to the signature's clause if fresh
        let implicit_effects = match function.effects {
            Some(_) => parameter_row.filter(|_| row_variable.is_none()),
            None => implicit_effects,
        };
        let effects = self.with_elided_place(ElidedPlace::Infer, |this| {
            this.convert_effects_clause(function.effects.as_deref(), implicit_effects)
        });
        if let Some((places, location)) = par {
            environment = self.convert_par_environment(places, &parameters, &return_type, &effects, location);
        }
        let once = if function.once { Type::ONCE } else { Type::MANY };
        Type::Function(Shared::new(FunctionType { once, parameters, environment, return_type, effects }))
    }

    /// The environment `[par places]` of a function with the given parameters, return type and effects
    fn convert_par_environment(
        &mut self, places: &cst::Type, parameters: &[ParameterType], return_type: &Type, effects: &Type,
        location: &Location,
    ) -> Type {
        let [parameter] = parameters else {
            self.db.accumulate(Diagnostic::ParFunctionParameters { location: location.clone() });
            return Type::ERROR;
        };
        let none = TypeBindings::default();
        let places = match self.convert_par_place(places) {
            (places, Some(mode)) => Type::apply_place_mode(&places, mode, &none, &none),
            (places, None) => places,
        };
        let storage = if self.in_signature_parameter { self.next_omitted() } else { self.next_type_variable() };
        let effects = self.without_mutations(effects);
        Type::par_env(self.db, storage, places, parameter.typ.clone(), return_type.clone(), effects)
    }

    /// The effects a `[par 'p]` function's environment is typed with, which leave out its `Mutate 'p`
    fn without_mutations(&self, effects: &Type) -> Type {
        let none = TypeBindings::default();
        let mutate = super::prelude_type_name(self.db, "Mutate");
        let mut entries = Type::canonicalize_effects(std::slice::from_ref(effects), &none, &none);
        entries.retain(|entry| {
            !matches!(entry, Type::Application(..))
                || entry.effect_head(&none, &none) != Some(Origin::TopLevelDefinition(mutate))
        });
        Type::effects(&entries, &none, &none)
    }

    /// The place after a `par` and its mode, if one was written
    fn convert_par_place(&mut self, place: &cst::Type) -> (Type, Option<PlaceMode>) {
        match &place.kind {
            cst::TypeKind::PlaceMode(kind, place) => {
                let mode = PlaceMode::par(PlaceMode::of_reference(*kind));
                (self.convert_with_kind(place, Kind::Place), Some(mode))
            },
            _ => (self.convert_with_kind(place, Kind::Place), None),
        }
    }

    /// Convert `typ` with `place` for its elided places
    fn convert_with_place(&mut self, typ: &cst::Type, place: ElidedPlace) -> Type {
        self.with_elided_place(place, |this| this.convert_with_kind(typ, Kind::Type))
    }

    /// Run `convert` with `place` for elided places
    fn with_elided_place<T>(&mut self, place: ElidedPlace, convert: impl FnOnce(&mut Self) -> T) -> T {
        let outer_place = std::mem::replace(&mut self.elided_place, place);
        let result = convert(self);
        self.elided_place = outer_place;
        result
    }

    /// What elided places in `function`'s return type refer to: its only input place, if it has one
    fn elided_return_place(
        &mut self, function: &cst::FunctionType, parameters: &[ParameterType], environment: &Type,
    ) -> ElidedPlace {
        if !function.return_type.has_elided_place() {
            return ElidedPlace::Infer;
        }

        let mut places = Vec::new();
        for typ in parameters.iter().map(|parameter| &parameter.typ).chain(std::iter::once(environment)) {
            collect_input_places(typ, &mut places);
        }

        match places.as_slice() {
            [] => ElidedPlace::Infer,
            [place] => ElidedPlace::Return(place.clone()),
            _ => {
                let location = function.return_type.location.clone();
                self.db.accumulate(Diagnostic::AmbiguousElidedPlace { location });
                ElidedPlace::Infer
            },
        }
    }

    /// The place of a signature's `parameter`, named after it
    fn parameter_place(&mut self, parameter: &cst::ParameterType) -> Option<Type> {
        let name = parameter.name.filter(|_| parameter.typ.has_elided_place())?;
        Some(self.convert_type_variable(name, Some(&Kind::Place), &parameter.typ.location).0)
    }

    /// Convert an effects clause into an effect row with `implicit` added.
    /// An omitted clause without `implicit` is open or closed per `self.open_effects_by_default`.
    fn convert_effects_clause(&mut self, effects: Option<&[cst::Type]>, implicit: Option<Type>) -> Type {
        match (effects, implicit) {
            (None, None) if self.open_effects_by_default => {
                Type::Effects(Some(Shared::new(vec![self.next_type_variable()])))
            },
            (None, None) => Type::pure(),
            (list, implicit) => self.convert_effect_row_entries(list.unwrap_or_default(), implicit),
        }
    }

    /// Convert a list of effect type entries, plus `implicit` if given, into an effect row
    fn convert_effect_row_entries(&mut self, list: &[cst::Type], implicit: Option<Type>) -> Type {
        let mut effects = mapvec(list, |e| self.convert_with_kind(e, Kind::Effect));
        effects.extend(implicit);
        let none = TypeBindings::default();
        let mut flat = Vec::with_capacity(effects.len());
        flatten_row_into(RowKind::Effects, &effects, &mut flat, &none, &none);
        effects_before_row_variables(&mut flat);
        Type::effects(&flat, &none, &none)
    }

    fn next_type_variable_id(&mut self) -> TypeVariableId {
        let id = TypeVariableId(*self.next_id);
        *self.next_id += 1;
        id
    }

    fn next_type_variable(&mut self) -> Type {
        Type::Variable(self.next_type_variable_id())
    }

    /// A hole or a part left out of a top-level signature's parameter, see [Omissions]
    fn next_omitted(&mut self) -> Type {
        match self.omissions {
            Omissions::Rigid => self.next_elided_generic(),
            Omissions::Fresh | Omissions::Error | Omissions::ImplicitPlace(_) => self.next_type_variable(),
        }
    }

    fn next_elided_generic(&mut self) -> Type {
        Type::Generic(Generic::Elided(self.next_type_variable_id()))
    }

    /// If `definition` is a type or effect alias, return its expansion with `args` as its generic parameters.
    ///
    /// Emits [Diagnostic::RecursiveTypeAlias] if the alias is infinitely recursive.
    fn expand_if_alias(
        &mut self, name: TopLevelName, ctx: &DesugarContext, definition: &cst::TypeDefinition, args: &[Type],
    ) -> Option<(Type, Kind)> {
        match &definition.body {
            cst::TypeDefinitionBody::Alias(body) => {
                let convert = |converter: &mut TypeConverter| converter.convert(body, Some(&Kind::Type)).0;
                Some((self.expand_alias(name, ctx, definition, args, false, convert), Kind::Type))
            },
            cst::TypeDefinitionBody::EffectAlias(effects) => {
                let convert = |converter: &mut TypeConverter| converter.convert_effects_clause(Some(effects), None);
                Some((self.expand_alias(name, ctx, definition, args, false, convert), Kind::Effect))
            },
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_alias(
        &mut self, name: TopLevelName, ctx: &DesugarContext, definition: &cst::TypeDefinition, args: &[Type],
        insert_implicit_type_vars: bool, convert_body: impl FnOnce(&mut TypeConverter) -> Type,
    ) -> Type {
        if self.visited.contains(&name) {
            let typ = ctx[definition.name].to_string();
            let location = ctx.name_location(definition.name).clone();
            self.db.accumulate(Diagnostic::RecursiveTypeAlias { typ, location });
            return Type::ERROR;
        }
        self.visited.push(name);

        let resolve = Resolve(name.top_level_item).get(self.db);
        let mut local_kinds = TypeChecker::local_kinds_from_generics(&definition.generics);
        let mut converter = TypeConverter::new(
            &resolve,
            self.db,
            self.next_id,
            &mut local_kinds,
            insert_implicit_type_vars,
            false,
            self.visited,
        )
        .with_omissions(self.omissions);

        let body_type = convert_body(&mut converter);

        let result = if definition.generics.is_empty() {
            body_type
        } else {
            let generics_and_args = definition.generics.iter().zip(args);
            let make_generic = |name| Generic::Named(Origin::Local(name));
            let substitutions = generics_and_args.map(|(param, arg)| (make_generic(param.name), arg.clone()));
            body_type.substitute(&substitutions.collect(), &TypeBindings::default())
        };

        self.visited.pop();
        result
    }
}

/// Hack: true if `item` defines a type of this name, for the Prelude types which are printed specially
fn is_item_named(item: &cst::TopLevelItem, context: &DesugarContext, name: &str) -> bool {
    matches!(item.kind.name(), cst::ItemName::Single(item_name) if context[item_name].as_str() == name)
}

/// Collect the distinct place of each reference in `typ`, except within function types
fn collect_input_places(typ: &Type, places: &mut Vec<Type>) {
    if let Some(place) = typ.reference_places(&TypeBindings::default())
        && !places.contains(&place)
    {
        places.push(place);
    }
    match typ {
        Type::Application(_, args) => args.iter().for_each(|arg| collect_input_places(arg, places)),
        Type::Tuple(elements) => elements.iter().for_each(|element| collect_input_places(element, places)),
        _ => (),
    }
}

/// Expand an effect alias to `IO` into a row like `Fs, Net`.
/// Returns `None` if `name` is not an effect alias.
pub(crate) fn expand_effect_alias(db: &DbHandle, name: TopLevelName, next_id: &mut u32) -> Option<Type> {
    // TODO: This is a lot of setup just to call one function
    let mut visited = Vec::new();
    let resolve = Resolve(name.top_level_item).get(db);
    let mut local_kinds = LocalKinds::default();
    let mut converter = TypeConverter::new(&resolve, db, next_id, &mut local_kinds, false, false, &mut visited);
    let (item, ctx) = GetItem(name.top_level_item).get(db);
    Some(converter.expand_if_alias(name, &ctx, item.type_definition()?, &[])?.0)
}

impl Type {
    fn convert_origin_to_type(
        origin: Option<Origin>, db: &DbHandle, location: &Location, local_kinds: &LocalKinds,
        make_type: impl FnOnce(Origin) -> Type,
    ) -> (Type, Kind) {
        match origin {
            Some(Origin::Builtin(builtin)) => match builtin {
                Builtin::Unit => (Type::UNIT, Kind::Type),
                Builtin::Char => (Type::CHAR, Kind::Type),
                Builtin::Bool => (Type::BOOL, Kind::Type),
                Builtin::Ptr => (Type::POINTER, Kind::from_args(vec![Kind::Type])),
                Builtin::Array => (Type::ARRAY, Kind::from_args(vec![Kind::U32, Kind::Type])),
                Builtin::Never => (Type::NEVER, Kind::Type),
                Builtin::Intrinsic => (Type::ERROR, Kind::Error),
                Builtin::NonLocalReturn => (Type::NON_LOCAL_RETURN, Kind::Effect),
            },
            Some(origin @ Origin::TopLevelDefinition(type_name)) => {
                let (item, ctx) = GetItem(type_name.top_level_item).get(db);
                if let cst::TopLevelItemKind::TypeDefinition(definition) = &item.kind {
                    return (make_type(origin), crate::definition_collection::kind_of_type_definition(definition));
                }

                // An impl's name in a type position refers to its data type, a type
                // constructor over each of the impl's generics.
                if let cst::TopLevelItemKind::Definition(definition) = &item.kind
                    && definition.impl_info.is_some()
                    && let resolve = Resolve(type_name.top_level_item).get(db)
                    && get_type::trait_impl_of(definition, &ctx, &resolve, db).is_some()
                {
                    let kind = match crate::incremental::GetType(type_name).get(db) {
                        Type::Forall(generics, _) => Kind::from_args(generics.kinds().to_vec()),
                        _ => Kind::Type,
                    };
                    (Type::Primitive(PrimitiveType::ImplData(type_name)), kind)
                } else {
                    let name = item.kind.name().to_string(ctx.as_ref());
                    db.accumulate(Diagnostic::NotAType { name, location: location.clone() });
                    (Type::ERROR, Kind::Type)
                }
            },
            Some(origin @ Origin::Local(name)) => {
                let kind = local_kinds.get(&name).cloned().unwrap_or(Kind::Type);
                (make_type(origin), kind)
            },
            // Assume name resolution has already issued an error for these cases
            Some(Origin::TraitMember(_) | Origin::EffectOperation { .. }) | None => (Type::ERROR, Kind::Error),
            Some(origin) => (make_type(origin), Kind::Type),
        }
    }

    /// Returns `forall generics. body`. Each generic's kind is taken from where it is used within
    /// `body`, see [Self::for_each_kinded_variable].
    pub(crate) fn forall(generics: Vec<Generic>, body: Type, db: &DbHandle) -> Type {
        let mut kinds = vec![Kind::Type; generics.len()];
        body.for_each_kinded_variable(&Kind::Type, &TypeBindings::default(), db, &mut |generic, kind| {
            if let Type::Generic(generic) = generic
                && *kind != Kind::Type
                && let Some(index) = generics.iter().position(|other| other == generic)
            {
                kinds[index] = kind.clone();
            }
        });
        Type::Forall(Shared::new(ForallGenerics { generics, kinds }), Shared::new(body))
    }

    /// Generalize a type, making it generic. Any holes in the type become generic types.
    pub fn generalize(&self, bindings: &TypeBindings, db: &DbHandle) -> Type {
        let (free_vars, typ) = self.generalize_body(bindings);
        if free_vars.is_empty() { typ } else { Type::forall(free_vars, typ, db) }
    }

    /// Returns this type with each of its holes replaced by a new generic, along with those generics
    fn generalize_body(&self, bindings: &TypeBindings) -> (Vec<Generic>, Type) {
        let free_vars = self.free_vars(bindings);
        if free_vars.is_empty() {
            return (free_vars, self.clone());
        }
        let substitutions = free_vars.iter().map(|var| (*var, Type::Generic(*var))).collect();
        let typ = self.substitute(&substitutions, bindings);
        (free_vars, typ)
    }

    /// Instantiates only `Generic::Inferred` generics with fresh type variables.
    /// Also returns a forall-wrapped type with each new type variable.
    pub(crate) fn open_inferred_generics(&self, next_id: &mut u32) -> (Type, Type) {
        let (generics, body) = match self {
            Type::Forall(generics, body) => (generics.as_ref(), body.as_ref()),
            other => return (other.clone(), other.clone()),
        };
        let mut new_generics = Vec::with_capacity(generics.len());
        let mut seed_substitutions = GenericSubstitutions::default();
        let mut declared_substitutions = GenericSubstitutions::default();
        for (generic, kind) in generics.iter().zip(generics.kinds()) {
            match generic {
                Generic::Named(_) => new_generics.push(*generic),
                // Elided generics stay rigid but are renumbered since each signature numbers them
                // locally from zero and they would otherwise collide with those of other signatures.
                Generic::Elided(_) => {
                    let new_generic = Generic::Elided(TypeVariableId(*next_id));
                    *next_id += 1;
                    new_generics.push(new_generic);
                    seed_substitutions.insert(*generic, Type::Generic(new_generic));
                    declared_substitutions.insert(*generic, Type::Generic(new_generic));
                },
                Generic::Inferred(_) => {
                    let id = TypeVariableId(*next_id);
                    *next_id += 1;
                    let new_generic = Generic::Inferred(id);
                    new_generics.push(new_generic);
                    let seed = if *kind == Kind::Place {
                        Type::places(&[Type::Variable(id)], &TypeBindings::default(), &TypeBindings::default())
                    } else {
                        Type::Variable(id)
                    };
                    seed_substitutions.insert(*generic, seed);
                    declared_substitutions.insert(*generic, Type::Generic(new_generic));
                },
            }
        }

        let seeded = if seed_substitutions.is_empty() {
            body.clone()
        } else {
            body.substitute(&seed_substitutions, &TypeBindings::default())
        };
        let declared_body = if declared_substitutions.is_empty() {
            body.clone()
        } else {
            body.substitute(&declared_substitutions, &TypeBindings::default())
        };
        // Each new generic replaces an old one so it keeps the same kind
        let new_generics = ForallGenerics { generics: new_generics, kinds: generics.kinds().to_vec() };
        (seeded, Type::Forall(Shared::new(new_generics), Shared::new(declared_body)))
    }

    /// Collect each generic used as the place of a reference in a method of the trait constructor
    /// type `self`, whose generics may still be type variables. Constants and the function types
    /// within a method's own signature are only entered if `within_functions` is set.
    pub(crate) fn collect_method_places(&self, within_functions: bool, out: &mut FxHashSet<Generic>) {
        // The constructor takes each member as a parameter
        let Type::Function(constructor) = self else { return };
        for member in &constructor.parameters {
            match &member.typ {
                Type::Function(method) => {
                    method.parameters.iter().for_each(|parameter| {
                        Self::collect_method_places_helper(&parameter.typ, within_functions, out)
                    });
                    Self::collect_method_places_helper(&method.return_type, within_functions, out);
                },
                other if within_functions => Self::collect_method_places_helper(other, within_functions, out),
                _ => (),
            }
        }
    }

    fn collect_method_places_helper(typ: &Type, within_functions: bool, out: &mut FxHashSet<Generic>) {
        match typ {
            Type::Application(constructor, args) => {
                if constructor.is_reference_constructor(&TypeBindings::default()) {
                    Self::collect_place_roots(&args[0], out);
                }
                args.iter().for_each(|arg| Self::collect_method_places_helper(arg, within_functions, out));
            },
            Type::Tuple(elements) => {
                elements.iter().for_each(|element| Self::collect_method_places_helper(element, within_functions, out))
            },
            Type::Function(function) if within_functions => {
                function
                    .parameters
                    .iter()
                    .for_each(|parameter| Self::collect_method_places_helper(&parameter.typ, within_functions, out));
                Self::collect_method_places_helper(&function.return_type, within_functions, out);
            },
            _ => (),
        }
    }

    fn collect_place_roots(place: &Type, out: &mut FxHashSet<Generic>) {
        match place {
            Type::Variable(id) => {
                out.insert(Generic::Inferred(*id));
            },
            Type::Generic(generic) => {
                out.insert(*generic);
            },
            Type::PlaceProjection(base, ..) => Self::collect_place_roots(base, out),
            Type::Places(Some(entries)) => entries.iter().for_each(|entry| Self::collect_place_roots(entry, out)),
            _ => (),
        }
    }

    /// Call `f` on each generic and unbound type variable within this type, along with its kind.
    /// The kind depends on where the variable is used: a function's effects are effects, the first
    /// argument of a reference is a place, arguments of a user-defined type are whatever that type
    /// declares, etc. `expected` is the kind of this type itself.
    ///
    /// A generic or variable applied to arguments, such as the `f` in `f a`, is a type
    /// constructor over them.
    pub(crate) fn for_each_kinded_variable(
        &self, expected: &Kind, bindings: &TypeBindings, db: &DbHandle, f: &mut impl FnMut(&Type, &Kind),
    ) {
        let typ = self.follow(bindings);
        match typ {
            Type::Generic(_) | Type::Variable(_) => f(typ, expected),
            Type::Primitive(_) | Type::UserDefined(_) | Type::U32(_) | Type::Place(..) => (),
            Type::Function(function) => {
                function.once.for_each_kinded_variable(&Kind::Type, bindings, db, f);
                for parameter in &function.parameters {
                    parameter.typ.for_each_kinded_variable(&Kind::Type, bindings, db, f);
                }
                function.environment.for_each_kinded_variable(&Kind::Type, bindings, db, f);
                function.return_type.for_each_kinded_variable(&Kind::Type, bindings, db, f);
                function.effects.for_each_kinded_variable(&Kind::Effect, bindings, db, f);
            },
            Type::Application(constructor, args) => {
                let constructor = constructor.follow(bindings);
                let is_variable = |typ: &Type| matches!(typ.follow(bindings), Type::Generic(_) | Type::Variable(_));

                // The kind of an argument only matters if the argument is itself a variable
                let parameters = match constructor {
                    Type::Generic(_) | Type::Variable(_) => {
                        f(constructor, &Kind::from_args_with_result(vec![Kind::Type; args.len()], expected.clone()));
                        None
                    },
                    _ if args.iter().any(is_variable) => constructor.constructor_kind(db),
                    _ => None,
                };
                for (index, arg) in args.iter().enumerate() {
                    let kind = match &parameters {
                        Some(Kind::TypeConstructorComplex { params, .. }) => params.get(index).cloned(),
                        _ => None,
                    };
                    arg.for_each_kinded_variable(&kind.unwrap_or(Kind::Type), bindings, db, f);
                }
            },
            Type::Forall(_, body) => body.for_each_kinded_variable(expected, bindings, db, f),
            Type::Tuple(elements) => {
                for element in elements.iter() {
                    element.for_each_kinded_variable(&Kind::Type, bindings, db, f);
                }
            },
            Type::Effects(_) => {
                for effect in typ.effect_entries() {
                    effect.for_each_kinded_variable(&Kind::Effect, bindings, db, f);
                }
            },
            Type::Places(places) => {
                for place in places.iter().flat_map(|places| places.iter()) {
                    place.for_each_kinded_variable(&Kind::Place, bindings, db, f);
                }
            },
            Type::PlaceProjection(base, ..) => base.for_each_kinded_variable(&Kind::Place, bindings, db, f),
        }
    }

    /// Returns the kind of this type constructor, or None if all of its parameters are [Kind::Type]
    pub(crate) fn constructor_kind(&self, db: &DbHandle) -> Option<Kind> {
        match self {
            Type::Primitive(PrimitiveType::Reference) => Some(Kind::from_args(vec![Kind::Place, Kind::Type])),
            Type::Primitive(PrimitiveType::Array) => Some(Kind::from_args(vec![Kind::U32, Kind::Type])),
            Type::UserDefined(Origin::TopLevelDefinition(name)) => {
                let (item, _) = GetItem(name.top_level_item).get(db);
                let kinded = |generics: &[cst::GenericParam]| generics.iter().any(|generic| generic.kind.is_some());
                match &item.kind {
                    cst::TopLevelItemKind::TypeDefinition(definition) if kinded(&definition.generics) => {
                        Some(crate::definition_collection::kind_of_type_definition(definition))
                    },
                    cst::TopLevelItemKind::TraitDefinition(definition)
                    | cst::TopLevelItemKind::EffectDefinition(definition)
                        if kinded(&definition.generics) =>
                    {
                        let kinds = definition.generics.iter().map(crate::definition_collection::kind_of_generic_param);
                        Some(Kind::from_args(kinds.collect()))
                    },
                    _ => None,
                }
            },
            _ => None,
        }
    }

    /// True if any part of this type is the error type
    pub(crate) fn contains_error(&self, bindings: &TypeBindings) -> bool {
        let mut found = false;
        self.for_each_subterm(bindings, &mut |typ, _| found |= typ.is_error());
        found
    }

    /// Collect each generic and unbound type variable within this type that a value held inside a
    /// value of this type may have as its type. Values in a function's environment are left out,
    /// as are type arguments left to be inferred (such as the impl of a trait dictionary) since
    /// those aren't the types of any values.
    pub(crate) fn owned_type_atoms(&self, bindings: &TypeBindings, db: &DbHandle, atoms: &mut Vec<Type>) {
        match self.follow(bindings) {
            atom @ (Type::Generic(_) | Type::Variable(_)) => atoms.push(atom.clone()),
            Type::Application(constructor, args) => {
                // An impl's data holds its parameters
                if let Type::Primitive(PrimitiveType::ImplData(name)) = constructor.follow(bindings) {
                    for parameter in Type::impl_parameter_types(*name, args, db) {
                        parameter.owned_type_atoms(bindings, db, atoms);
                    }
                    return;
                }
                constructor.owned_type_atoms(bindings, db, atoms);
                let is_variable = |typ: &Type| matches!(typ.follow(bindings), Type::Variable(_));
                let item = args.iter().any(is_variable).then(|| constructor.defining_item(bindings, db)).flatten();
                let definition = item.as_ref().and_then(|(item, _)| item.type_definition());
                let generics = definition.map(|definition| &definition.generics);
                for (index, arg) in args.iter().enumerate() {
                    let inferred = generics
                        .and_then(|generics| generics.get(index))
                        .is_some_and(|generic| generic.defaults_to_hole());
                    if !inferred {
                        arg.owned_type_atoms(bindings, db, atoms);
                    }
                }
            },
            Type::Tuple(elements) => {
                for element in elements.iter() {
                    element.owned_type_atoms(bindings, db, atoms);
                }
            },
            _ => (),
        }
    }

    /// Walk every subterm of this type, although does not recur into [Type::Forall].
    pub(crate) fn for_each_subterm(&self, bindings: &TypeBindings, f: &mut impl FnMut(&Type, &TypeBindings)) {
        let typ = self.follow(bindings);
        f(typ, bindings);
        match typ {
            Type::Primitive(_)
            | Type::UserDefined(_)
            | Type::Variable(_)
            | Type::Generic(_)
            | Type::U32(_)
            | Type::Place(..) => (),
            Type::Function(function) => {
                function.once.for_each_subterm(bindings, f);
                for parameter in &function.parameters {
                    parameter.typ.for_each_subterm(bindings, f);
                }
                function.environment.for_each_subterm(bindings, f);
                function.return_type.for_each_subterm(bindings, f);
                function.effects.for_each_subterm(bindings, f);
            },
            Type::Application(constructor, args) => {
                constructor.for_each_subterm(bindings, f);
                for arg in args.iter() {
                    arg.for_each_subterm(bindings, f);
                }
            },
            // Bound generics need different treatment per-caller (e.g. `free_vars` filters
            // them back out after recursing), so `f` is responsible for recursing into `typ`.
            Type::Forall(..) => (),
            Type::Tuple(elements) => {
                for element in elements.iter() {
                    element.for_each_subterm(bindings, f);
                }
            },
            Type::Effects(effects) => {
                if let Some(effects) = effects.as_ref() {
                    for effect in effects.iter() {
                        effect.for_each_subterm(bindings, f);
                    }
                }
            },
            Type::Places(places) => {
                if let Some(places) = places.as_ref() {
                    for place in places.iter() {
                        place.for_each_subterm(bindings, f);
                    }
                }
            },
            Type::PlaceProjection(base, ..) => base.for_each_subterm(bindings, f),
        }
    }

    /// Return the list of unbound type variables or generics within this type
    pub fn free_vars(&self, bindings: &TypeBindings) -> Vec<Generic> {
        let mut free_vars = Vec::new();

        // `for_each_subterm` doesn't recur into Type::Forall, so do it manually here
        fn go(typ: &Type, bindings: &TypeBindings, free_vars: &mut Vec<Generic>) {
            typ.for_each_subterm(bindings, &mut |typ, bindings| match typ {
                Type::Variable(id) => {
                    // The number of free vars is expected to remain too small so we're
                    // not too worried about asymptotic behavior. It is more important we
                    // maintain the ordering of insertion.
                    let generic = Generic::Inferred(*id);
                    if !free_vars.contains(&generic) {
                        free_vars.push(generic);
                    }
                },
                Type::Generic(generic) => {
                    if !free_vars.contains(generic) {
                        free_vars.push(*generic);
                    }
                },
                Type::Forall(generics, inner) => {
                    go(inner, bindings, free_vars);
                    free_vars.retain(|generic| !generics.contains(generic));
                },
                _ => (),
            });
        }

        go(self, bindings, &mut free_vars);
        free_vars
    }

    /// True if an unbound type variable occurs anywhere within this type, effect rows included
    pub fn contains_unbound_variable(&self, bindings: &TypeBindings) -> bool {
        fn go(typ: &Type, bindings: &TypeBindings, found: &mut bool) {
            typ.for_each_subterm(bindings, &mut |typ, bindings| match typ {
                Type::Variable(_) => *found = true,
                Type::Forall(_, inner) => go(inner, bindings, found),
                _ => (),
            });
        }
        let mut found = false;
        go(self, bindings, &mut found);
        found
    }

    /// Return the list of unbound type variables within this type.
    /// Unlike [Self::free_vars], this excludes [Type::Generic]s within the type and it returns a set.
    pub fn free_unification_vars(&self, bindings: &TypeBindings) -> FxHashSet<TypeVariableId> {
        self.free_vars(bindings).into_iter().filter_map(Generic::as_inferred).collect::<FxHashSet<_>>()
    }

    /// Counts every occurrence of `target` within this type, unlike [Self::free_unification_vars] which dedups into a set.
    pub fn count_unification_var_occurrences(&self, target: TypeVariableId, bindings: &TypeBindings) -> usize {
        fn go(typ: &Type, target: TypeVariableId, bindings: &TypeBindings, count: &mut usize) {
            typ.for_each_subterm(bindings, &mut |typ, bindings| match typ {
                Type::Variable(id) => {
                    if *id == target {
                        *count += 1;
                    }
                },
                Type::Forall(_, inner) => go(inner, target, bindings, count),
                _ => (),
            });
        }
        let mut count = 0;
        go(self, target, bindings, &mut count);
        count
    }

    /// If this is a function, return its return type. Otherwise return None.
    pub(crate) fn return_type(&self) -> Option<&Type> {
        match self {
            Type::Function(function) => Some(&function.return_type),
            _ => None,
        }
    }

    /// If this is a type application, return the constructor and arguments
    pub fn as_application(&self) -> Option<(&Shared<Type>, &Shared<Vec<Type>>)> {
        match self {
            Type::Application(constructor, args) => Some((constructor, args)),
            _ => None,
        }
    }

    /// The type constructor at the head of this type, along with its arguments if it is applied
    fn head_and_args<'a>(&'a self, bindings: &'a TypeBindings) -> (&'a Type, Option<&'a [Type]>) {
        match self.follow(bindings) {
            Type::Application(constructor, args) => (constructor.follow(bindings), Some(args.as_slice())),
            other => (other, None),
        }
    }

    /// The item defining this type constructor, if it is user-defined
    pub(super) fn defining_item(
        &self, bindings: &TypeBindings, db: &impl DbGet<GetItem>,
    ) -> Option<(Shared<cst::TopLevelItem>, Shared<DesugarContext>)> {
        match self.follow(bindings) {
            Type::UserDefined(Origin::TopLevelDefinition(name)) => Some(GetItem(name.top_level_item).get(db)),
            _ => None,
        }
    }

    /// The top-level definition this type names, along with its arguments if it is applied
    pub fn definition_head<'a>(&'a self, bindings: &'a TypeBindings) -> Option<(TopLevelName, Option<&'a [Type]>)> {
        match self.head_and_args(bindings) {
            (Type::UserDefined(Origin::TopLevelDefinition(name)), args) => Some((*name, args)),
            _ => None,
        }
    }

    /// If this is a trait dictionary type, return the trait along with its arguments if it is applied
    pub(crate) fn trait_application<'a>(
        &'a self, bindings: &'a TypeBindings, db: &impl DbGet<GetItem>,
    ) -> Option<(TraitDefinition, Option<&'a [Type]>)> {
        let (name, args) = self.definition_head(bindings)?;
        Some((TraitDefinition::get(name, db)?, args))
    }

    /// The impl type argument of a trait dictionary type, see [cst::TypeDefinitionKind::Trait]
    pub(crate) fn impl_arg<'a>(&'a self, bindings: &'a TypeBindings, db: &impl DbGet<GetItem>) -> Option<&'a Type> {
        let (trait_, args) = self.trait_application(bindings, db)?;
        args?.get(trait_.impl_generic_index())
    }

    /// If this is user-defined, return the origin
    pub fn as_user_defined(&self) -> Option<&Origin> {
        match self {
            Type::UserDefined(origin) => Some(origin),
            _ => None,
        }
    }

    /// True if this is the reference type constructor itself, not an application of it
    pub(super) fn is_reference_constructor(&self, bindings: &TypeBindings) -> bool {
        matches!(self.follow(bindings), Type::Primitive(PrimitiveType::Reference))
    }

    /// If this is a reference type, return its places and its element type
    pub fn reference_element(&self, bindings: &TypeBindings) -> Option<(Type, Type)> {
        match self.follow(bindings) {
            Type::Application(constructor, args)
                if args.len() >= 2 && constructor.is_reference_constructor(bindings) =>
            {
                Some((args[0].clone(), args[1].clone()))
            },
            _ => None,
        }
    }

    /// `true` if this type is the `Pointer` primitive constructor.
    fn pointer_constructor(&self, bindings: &TypeBindings) -> bool {
        matches!(self.follow(bindings), Type::Primitive(PrimitiveType::Pointer))
    }

    /// If this is `Ptr t`, return its element type `t`.
    pub fn pointer_element(&self, bindings: &TypeBindings) -> Option<Type> {
        match self.follow(bindings) {
            Type::Application(constructor, args) if !args.is_empty() && constructor.pointer_constructor(bindings) => {
                Some(args[0].clone())
            },
            _ => None,
        }
    }

    pub fn reference_or_pointer_element<'a>(&'a self, bindings: &'a TypeBindings) -> Option<&'a Type> {
        match self.follow(bindings) {
            Type::Application(constructor, args) => {
                if constructor.is_reference_constructor(bindings) {
                    args.get(1)
                } else if constructor.pointer_constructor(bindings) {
                    args.first()
                } else {
                    None
                }
            },
            _ => None,
        }
    }

    /// Flatten every effect reachable from `effects` into `found`
    pub(crate) fn flatten_effects_into(
        effects: &[Type], found: &mut Vec<Type>, bindings: &TypeBindings, more_bindings: &TypeBindings,
    ) {
        flatten_row_into(RowKind::Effects, effects, found, bindings, more_bindings);
    }

    /// Flatten, follow and sort `effects`
    pub(crate) fn canonicalize_effects(
        effects: &[Type], bindings: &TypeBindings, more_bindings: &TypeBindings,
    ) -> Vec<Type> {
        canonicalize_row(RowKind::Effects, effects, bindings, more_bindings)
    }

    /// Zonk each entry in place
    pub(crate) fn follow_effects(effects: &mut [Type], bindings: &TypeBindings, more_bindings: &TypeBindings) {
        follow_row(effects, bindings, more_bindings);
    }

    /// Sort the given effects. Entries must already be zonked.
    pub(crate) fn sort_effects(effects: &mut Vec<Type>) {
        sort_and_dedup_row(RowKind::Effects, effects);
    }

    /// Construct a canonicalized effect row by following & sorting entries.
    pub(crate) fn effects(list: &[Type], bindings: &TypeBindings, more_bindings: &TypeBindings) -> Type {
        construct_row(RowKind::Effects, list, bindings, more_bindings)
    }

    /// The data type of the impl `name`, applied to its generics in their order outside its impl argument
    pub(crate) fn impl_data(name: TopLevelName, impl_type: &Type, impl_index: usize, bindings: &TypeBindings) -> Type {
        let mut generics = Vec::new();
        impl_type.without_impl_arg(impl_index, bindings).for_each_subterm(bindings, &mut |typ, _| {
            if matches!(typ, Type::Generic(_) | Type::Variable(_)) && !generics.contains(typ) {
                generics.push(typ.clone());
            }
        });
        let impl_data = Type::Primitive(PrimitiveType::ImplData(name));
        if generics.is_empty() { impl_data } else { Type::Application(Shared::new(impl_data), Shared::new(generics)) }
    }

    /// The types of the parameters of the impl `name` applied to `args`, which its data holds
    pub(crate) fn impl_parameter_types(name: TopLevelName, args: &[Type], db: &DbHandle) -> Vec<Type> {
        let Type::Forall(generics, body) = crate::incremental::GetType(name).get(db) else { return Vec::new() };
        let Type::Function(function) = body.as_ref() else { return Vec::new() };
        let substitutions = generics.iter().copied().zip(args.iter().cloned()).collect();
        mapvec(&function.parameters, |parameter| parameter.typ.substitute(&substitutions, &TypeBindings::default()))
    }

    /// An impl's type with its trait's impl argument at `impl_index` replaced with `Unit`
    fn without_impl_arg(&self, impl_index: usize, bindings: &TypeBindings) -> Type {
        match self.follow(bindings) {
            Type::Function(function) => {
                let return_type = function.return_type.without_impl_arg(impl_index, bindings);
                Type::Function(Shared::new(FunctionType { return_type, ..(**function).clone() }))
            },
            other => other.with_arg(impl_index, Type::UNIT).unwrap_or_else(|| other.clone()),
        }
    }

    /// If this is a type application, return it with its argument at `index` replaced with `arg`
    pub(crate) fn with_arg(&self, index: usize, arg: Type) -> Option<Type> {
        let Type::Application(constructor, args) = self else { return None };
        let mut args = args.as_ref().clone();
        *args.get_mut(index)? = arg;
        Some(Type::Application(constructor.clone(), Shared::new(args)))
    }

    /// If this is the data type of an impl, return that impl's name, see [Type::impl_data]
    pub(crate) fn impl_data_name(&self, bindings: &TypeBindings) -> Option<TopLevelName> {
        match self.head_and_args(bindings) {
            (Type::Primitive(PrimitiveType::ImplData(name)), _) => Some(*name),
            _ => None,
        }
    }

    /// The effect constructor an effect-row entry refers to, ignoring its type arguments.
    pub(crate) fn effect_head(&self, bindings: &TypeBindings, more_bindings: &TypeBindings) -> Option<Origin> {
        match self.follow_two(bindings, more_bindings) {
            Type::UserDefined(origin) => Some(origin),
            Type::Application(constructor, _) => match constructor.follow_two(bindings, more_bindings) {
                Type::UserDefined(origin) => Some(origin),
                _ => None,
            },
            _ => None,
        }
    }

    /// If this is [Type::Effects], return the inner effects. Otherwise return an empty slice.
    pub(crate) fn effect_entries(&self) -> &[Type] {
        match self {
            Type::Effects(Some(effects)) => effects,
            _ => &[],
        }
    }

    /// The environment of a resume: the places it may not outlive, its handles and the effects it performs
    pub(crate) fn resume_env(places: Type, handles: Type, effects: Type) -> Type {
        let arguments = vec![places, handles, effects];
        Type::Application(Shared::new(Type::Primitive(PrimitiveType::ResumeEnv)), Shared::new(arguments))
    }

    /// The environment of a `[par places]` function kept in `storage`
    pub(crate) fn par_env(
        db: &DbHandle, storage: Type, places: Type, parameter: Type, return_type: Type, effects: Type,
    ) -> Type {
        let name = super::prelude_type_name(db, "ParEnv");
        let constructor = Type::UserDefined(Origin::TopLevelDefinition(name));
        Type::Application(Shared::new(constructor), Shared::new(vec![storage, places, parameter, return_type, effects]))
    }

    /// If this is the environment of a `[par 'p]` function, returns `'p`
    pub(crate) fn par_env_places(&self, db: &DbHandle, bindings: &TypeBindings) -> Option<Type> {
        let (name, args) = self.definition_head(bindings)?;
        let args = args.filter(|args| args.len() == 5)?;
        (name == super::prelude_type_name(db, "ParEnv")).then(|| args[1].clone())
    }

    /// True if this is the environment of a handler's resume
    pub(crate) fn is_resume_env(&self, bindings: &TypeBindings) -> bool {
        match self.follow(bindings) {
            Type::Primitive(primitive) => *primitive == PrimitiveType::ResumeEnv,
            Type::Application(constructor, _) => {
                matches!(constructor.follow(bindings), Type::Primitive(PrimitiveType::ResumeEnv))
            },
            _ => false,
        }
    }

    /// True if this is an effect with no operations, which no handler case can be reached through
    pub(crate) fn is_empty_effect(&self, bindings: &TypeBindings, db: &impl DbGet<GetItem>) -> bool {
        let Some((name, _)) = self.definition_head(bindings) else { return false };
        let (item, _) = GetItem(name.top_level_item).get(db);
        item.type_definition().is_some_and(|definition| definition.is_empty_effect())
    }

    /// True if calling a function of this type may unwind, which is when a handler case exits the
    /// handle it belongs to instead of returning to the call. The callee can only reach such a case
    /// by performing an operation of an effect, and calling a resume performs the effects of its
    /// handle.
    ///
    /// The borrow checker records what a call drops when it unwinds where this holds, and the
    /// Mir builder only checks for unwinding after such calls.
    pub(crate) fn call_may_unwind(&self, bindings: &TypeBindings, db: &impl DbGet<GetItem>) -> bool {
        match self.follow(bindings) {
            Type::Function(function) => function.effects.row_may_unwind(bindings, db, &|_| false),
            _ => true,
        }
    }

    /// True if performing this effect row may unwind, where each `is_pure` variable is empty
    pub(crate) fn row_may_unwind(
        &self, bindings: &TypeBindings, db: &impl DbGet<GetItem>, is_pure: &impl Fn(TypeVariableId) -> bool,
    ) -> bool {
        let row = self.follow(bindings);
        match row {
            Type::Effects(_) => row.effect_entries().iter().any(|entry| entry.row_may_unwind(bindings, db, is_pure)),
            Type::Variable(id) => !is_pure(*id),
            effect => !effect.is_empty_effect(bindings, db),
        }
    }

    /// An empty, closed effect row
    pub fn pure() -> Type {
        Type::Effects(None)
    }

    /// If this is a `Array n t`, return its element type `t`.
    pub fn array_element(&self, bindings: &TypeBindings) -> Option<Type> {
        match self.follow(bindings) {
            Type::Application(constructor, args) if args.len() == 2 => match constructor.follow(bindings) {
                Type::Primitive(PrimitiveType::Array) => Some(args[1].clone()),
                _ => None,
            },
            _ => None,
        }
    }
}

/// True if this entry of a zonked effect row is an effect which isn't known and has no name to show
fn is_unknown_effect(effect: &Type) -> bool {
    is_open(effect) || matches!(effect, Type::Generic(Generic::Elided(_)))
}

pub struct TypePrinter<'a, Db, Names> {
    typ: &'a Type,
    pub(super) bindings: &'a TypeBindings,
    /// Unbound variables in these sets render as their literal default (I32/F64) instead of `_`.
    integer_literal_vars: &'a FxHashSet<TypeVariableId>,
    float_literal_vars: &'a FxHashSet<TypeVariableId>,
    /// Which closure environments are written as `=>` instead of an `[env]` block
    hidden_environments: HiddenEnvironments,
    /// Write references as a signature would, leaving out the places it would elide
    pub(super) in_signature: bool,
    /// What an elided place means where a signature's type is being written
    pub(super) elided_place: ElidedPlace,
    /// Write `=>` for an environment that is a type variable the type mentions nowhere else
    hide_unshared_environments: bool,
    /// Which trailing arguments of a type constructor are omitted
    optional_args: OptionalArgs,
    /// Print each [Generic::Elided] with its id rather than as `_`, to tell them apart
    number_elided: bool,
    /// In error messages an effect row's unknown entries are left out if it has others to show
    hide_unknown_effects: bool,
    /// Set while printing an effect, whose places like the `'p` in `Mutate 'p` have no mutability
    pub(super) in_effect: bool,
    pub(super) names: &'a Names,
    pub(super) db: &'a Db,
}

/// Which closure environments a [TypePrinter] writes as `=>`
#[derive(Copy, Clone)]
enum HiddenEnvironments {
    /// The typed AST dump keeps each environment
    None,
    /// Signatures keep an environment which is one of their generics
    Inferred,
    /// Error messages hide every environment
    All,
}

/// Which trailing arguments of a type constructor a [TypePrinter] omits. Only arguments whose
/// parameter defaults to `_`, such as a trait's impl argument, are ever omitted.
#[derive(Copy, Clone, PartialEq, Eq)]
enum OptionalArgs {
    /// Omit unbound type variables, which would also be omitted when writing the type
    Unbound,
    /// Also omit rigid [Generic::Elided] arguments, which can't be written. Used in error messages.
    Unknown,
    /// Also omit each trait's impl argument. Used in error messages comparing two types whose
    /// impl arguments aren't what distinguishes them.
    UnknownAndImpls,
}

impl<'a, Db, Names> TypePrinter<'a, Db, Names> {
    pub fn hiding_environments(mut self) -> Self {
        self.hidden_environments = HiddenEnvironments::All;
        self
    }

    /// Write this type as a signature would, where no place can be elided
    pub fn in_signature(mut self) -> Self {
        self.in_signature = true;
        self
    }

    /// Write this type as the signature of the parameter `name` would
    pub fn as_parameter(mut self, name: NameId) -> Self {
        let own = Type::Generic(Generic::Named(Origin::Local(name)));
        self.elided_place = ElidedPlace::Parameter(Some(own));
        self.in_signature()
    }

    pub fn hiding_unshared_environments(mut self) -> Self {
        self.hide_unshared_environments = true;
        self
    }

    pub fn omitting_unknown_args(mut self) -> Self {
        self.optional_args = OptionalArgs::Unknown;
        self
    }

    pub fn omitting_unknown_and_impl_args(mut self) -> Self {
        self.optional_args = OptionalArgs::UnknownAndImpls;
        self
    }

    pub fn numbering_elided_generics(mut self) -> Self {
        self.number_elided = true;
        self
    }

    pub fn hiding_unknown_effects(mut self) -> Self {
        self.hide_unknown_effects = true;
        self
    }
}

impl<Db, Names> std::fmt::Display for TypePrinter<'_, Db, Names>
where
    Db: DbGet<GetItem>,
    Names: NameStore,
{
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mut printer = TypePrinter { elided_place: self.elided_place.clone(), ..*self };
        printer.fmt_type(self.typ, false, f)
    }
}

impl<Db, Names> TypePrinter<'_, Db, Names>
where
    Db: DbGet<GetItem>,
    Names: NameStore,
{
    /// True if `typ` is a type variable occurring exactly once in the type being printed
    fn is_unshared_variable(&self, typ: &Type) -> bool {
        fn count(typ: &Type, target: &Type, bindings: &TypeBindings, mentions: &mut usize) {
            typ.for_each_subterm(bindings, &mut |typ, bindings| match typ {
                Type::Forall(generics, body) => {
                    *mentions += generics.iter().filter(|generic| generic.as_type() == *target).count();
                    count(body, target, bindings, mentions);
                },
                _ if typ == target => *mentions += 1,
                _ => (),
            });
        }

        let mut mentions = 0;
        if matches!(typ, Type::Variable(_) | Type::Generic(_)) {
            count(self.typ, typ, self.bindings, &mut mentions);
        }
        mentions == 1
    }

    pub(super) fn fmt_type(&mut self, typ: &Type, parenthesize: bool, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match typ {
            Type::Primitive(PrimitiveType::ImplData(name)) => {
                let (_, context) = GetItem(name.top_level_item).get(self.db);
                write!(f, "{}", context[name.local_name_id])
            },
            Type::Primitive(primitive_type) => write!(f, "{primitive_type}"),
            Type::UserDefined(origin) => self.fmt_type_origin(*origin, f),
            Type::Generic(Generic::Named(origin)) => self.fmt_type_origin(*origin, f),
            Type::Generic(Generic::Inferred(id)) => match self.names.generic_name(*id) {
                Some(name) => write!(f, "{name}"),
                None => write!(f, "g{id}"),
            },
            Type::Generic(generic @ Generic::Elided(_)) if self.number_elided => write!(f, "{generic}"),
            Type::Generic(Generic::Elided(_)) => write!(f, "{UNKNOWN_TYPE_STRING}"),
            Type::Variable(id) => {
                if let Some(binding) = self.bindings.get(id) {
                    self.fmt_type(binding, parenthesize, f)
                } else if self.integer_literal_vars.contains(id) {
                    self.fmt_type(&Type::I32, parenthesize, f)
                } else if self.float_literal_vars.contains(id) {
                    self.fmt_type(&Type::F64, parenthesize, f)
                } else {
                    write!(f, "{UNKNOWN_TYPE_STRING}")
                }
            },
            Type::Function(function) => try_parenthesize(parenthesize, f, |f| {
                if *function.once.follow(self.bindings) == Type::ONCE {
                    write!(f, "once ")?;
                }
                write!(f, "fn")?;

                // An elided place within a function type is not its signature's
                let outer_place = std::mem::replace(&mut self.elided_place, ElidedPlace::Infer);

                for parameter in &function.parameters {
                    write!(f, " ")?;
                    if parameter.is_implicit {
                        write!(f, "{{")?;
                        self.fmt_type(&parameter.typ, false, f)?;
                        write!(f, "}}")?;
                    } else {
                        self.fmt_type(&parameter.typ, true, f)?;
                    }
                }

                let environment = function.environment.follow(self.bindings);
                let has_env = *environment != Type::NO_CLOSURE_ENV;
                let hidden = match self.hidden_environments {
                    HiddenEnvironments::None => false,
                    HiddenEnvironments::Inferred => !matches!(environment, Type::Generic(Generic::Named(_))),
                    HiddenEnvironments::All => true,
                } || (self.hide_unshared_environments && self.is_unshared_variable(environment));

                if let Some(places) = self.par_env_places(environment) {
                    write!(f, " [par")?;
                    self.fmt_place_arg(&places, false, false, f)?;
                    write!(f, "] -> ")?;
                } else if !has_env {
                    write!(f, " -> ")?;
                } else if hidden {
                    write!(f, " => ")?;
                } else {
                    write!(f, " [")?;
                    self.fmt_type(environment, false, f)?;
                    write!(f, "] -> ")?;
                }
                let returns_fn = matches!(function.return_type.follow(self.bindings), Type::Function(_));
                self.fmt_type(&function.return_type, returns_fn, f)?;
                self.fmt_effects_suffix(&function.effects, " is pure", f)?;
                self.elided_place = outer_place;
                Ok(())
            }),
            // Only the places a resume may not outlive are written, if there are any
            Type::Application(constructor, args)
                if matches!(constructor.follow(self.bindings), Type::Primitive(PrimitiveType::ResumeEnv)) =>
            {
                write!(f, "ResumeEnv")?;
                let unknown = |arg: &Type| match arg.follow_all(self.bindings) {
                    Type::Places(places) => {
                        places.iter().flat_map(|places| places.iter()).all(|place| matches!(place, Type::Variable(_)))
                    },
                    Type::Variable(_) => true,
                    _ => false,
                };
                match args.first().filter(|places| !unknown(places)) {
                    Some(places) => {
                        write!(f, " ")?;
                        self.fmt_type(places, true, f)
                    },
                    None => Ok(()),
                }
            },
            Type::Application(constructor, args) => {
                let constructor = constructor.follow(self.bindings);
                let item = constructor.defining_item(self.bindings, self.db);
                let definition = item.as_ref().and_then(|(item, _)| item.type_definition());
                let shown = args.len() - self.omittable_trailing_args(definition, args);

                // A type whose arguments are all omitted is written like a type without any
                try_parenthesize(parenthesize && shown != 0, f, |f| {
                    let is_pair = item.as_ref().is_some_and(|(item, context)| is_item_named(item, context, ","));

                    if is_pair && args.len() == 2 {
                        self.fmt_type(&args[0], true, f)?;
                        write!(f, ", ")?;
                        self.fmt_type(&args[1], true, f)
                    } else {
                        let is_reference = args.len() == 2
                            && matches!(constructor.follow(self.bindings), Type::Primitive(PrimitiveType::Reference));
                        let generics = definition.map_or(&[][..], |definition| definition.generics.as_slice());

                        if is_reference {
                            // `ref (mut 'p) t` is written `mut 'p t`
                            match self.uniform_place_mode(&args[0]) {
                                Some(mode) => write!(f, "{mode}")?,
                                None => write!(f, "ref")?,
                            }
                        } else {
                            self.fmt_type(constructor, true, f)?;
                        }
                        for (i, arg) in args[..shown].iter().enumerate() {
                            let place_param =
                                generics.get(i).is_some_and(|param| param.kind == Some(KindAnnotation::Place));
                            if is_reference && i == 0 {
                                let strip_modes = self.uniform_place_mode(arg).is_some();
                                self.fmt_reference_places(arg, strip_modes, f)?;
                            } else if is_reference && self.in_signature {
                                write!(f, " ")?;
                                self.fmt_type(arg, !self.is_type_application(arg), f)?;
                            } else if item
                                .as_ref()
                                .is_some_and(|(item, context)| is_item_named(item, context, "Mutate"))
                            {
                                self.fmt_mutated_places(arg, f)?;
                            } else if place_param || arg.follow(self.bindings).is_place_row() {
                                self.fmt_moded_place_arg(arg, f)?;
                            } else {
                                write!(f, " ")?;
                                self.fmt_type(arg, true, f)?;
                            }
                        }
                        Ok(())
                    }
                })
            },
            Type::Forall(generics, typ) => try_parenthesize(parenthesize, f, |f| {
                write!(f, "forall")?;
                for generic in generics.iter() {
                    write!(f, " {generic}")?;
                }
                write!(f, ". ")?;
                self.fmt_type(typ, parenthesize, f)
            }),
            Type::Tuple(elements) => try_parenthesize(parenthesize, f, |f| {
                for (i, element) in elements.iter().enumerate() {
                    if i != 0 {
                        write!(f, ", ")?;
                    }
                    // TODO: Improve parenthesization here
                    self.fmt_type(element, true, f)?;
                }
                Ok(())
            }),
            Type::U32(n) => write!(f, "{n}"),
            Type::Effects(effects) => self.fmt_effects(effects, parenthesize, f),
            Type::Place(..) | Type::PlaceProjection(..) => self.fmt_place_entry(typ, false, f),
            Type::Places(_) => {
                let entries = self.printed_places(typ).unwrap_or_default();
                if entries.is_empty() { write!(f, "()") } else { self.fmt_place_entries(&entries, false, f) }
            },
        }
    }

    /// If `environment` is that of a `[par 'p]` function, returns `'p`
    fn par_env_places(&self, environment: &Type) -> Option<Type> {
        let Type::Application(constructor, args) = environment else { return None };
        let (item, context) = constructor.defining_item(self.bindings, self.db)?;
        (args.len() == 5 && is_item_named(&item, &context, "ParEnv")).then(|| args[1].clone())
    }

    /// The number of trailing arguments of a type defined by `definition` to omit when printing,
    /// see [OptionalArgs]. Only an argument whose parameter defaults to `_` may be omitted.
    pub(super) fn omittable_trailing_args(&self, definition: Option<&cst::TypeDefinition>, args: &[Type]) -> usize {
        let Some(definition) = definition else { return 0 };
        let omit_impls = self.optional_args == OptionalArgs::UnknownAndImpls;
        let impl_index =
            definition.impl_generic_index().filter(|_| omit_impls && args.len() == definition.generics.len());

        let omittable = |i: usize| {
            definition.generics.get(i).is_some_and(|param| param.defaults_to_hole())
                && (Some(i) == impl_index || self.is_unknown_arg(&args[i]))
        };
        (0..args.len()).rev().take_while(|i| omittable(*i)).count()
    }

    /// True if `arg` is an omittable argument which is not known, see [OptionalArgs]
    fn is_unknown_arg(&self, arg: &Type) -> bool {
        match arg.follow(self.bindings) {
            Type::Variable(_) => true,
            Type::Generic(Generic::Elided(_)) => self.optional_args != OptionalArgs::Unbound,
            _ => false,
        }
    }

    fn fmt_effects(
        &mut self, effects: &Option<Shared<Vec<Type>>>, parenthesize: bool, f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        let effects = self.printed_effects(effects);
        let outer = std::mem::replace(&mut self.in_effect, true);
        let result = match effects.as_slice() {
            [] => write!(f, "{PURE_ROW_STRING}"),
            [effect] => self.fmt_type(effect, parenthesize, f),
            _ => try_parenthesize(parenthesize, f, |f| self.fmt_non_empty_effects(&effects, f)),
        };
        self.in_effect = outer;
        result
    }

    /// Canonicalize a row for printing, showing any number of open ends as one `_`
    pub(super) fn canonicalize(&self, effects: &Option<Shared<Vec<Type>>>) -> Vec<Type> {
        let effects = effects.as_deref().map_or(&[][..], Vec::as_slice);
        let mut effects = Type::canonicalize_effects(effects, self.bindings, &Default::default());
        if let Some(first_open) = effects.iter().position(is_open) {
            let open = effects[first_open].clone();
            effects.retain(|effect| !is_open(effect));
            effects.push(open);
        }
        effects
    }

    /// Canonicalize a row for printing. If unknown entries are hidden they are only kept as a
    /// single entry of a row with nothing else to show.
    fn printed_effects(&self, effects: &Option<Shared<Vec<Type>>>) -> Vec<Type> {
        let mut effects = self.canonicalize(effects);
        if self.hide_unknown_effects {
            if effects.iter().all(is_unknown_effect) {
                effects.truncate(1);
            } else {
                effects.retain(|effect| !is_unknown_effect(effect));
            }
        }
        effects
    }

    /// Print each entry of an already-canonicalized, non-empty row
    fn fmt_non_empty_effects(&mut self, effects: &[Type], f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let outer = std::mem::replace(&mut self.in_effect, true);
        for (i, effect) in effects.iter().enumerate() {
            if i != 0 {
                write!(f, ", ")?;
            }
            self.fmt_type(effect, false, f)?;
        }
        self.in_effect = outer;
        Ok(())
    }

    /// Write a function type's effects, or `pure` if it has none
    fn fmt_effects_suffix(&mut self, effects: &Type, pure: &str, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match effects.follow(self.bindings) {
            Type::Variable(_) => Ok(()),
            Type::Effects(effects) => {
                let effects = self.printed_effects(effects);
                match effects.as_slice() {
                    [] => write!(f, "{pure}"),
                    [effect] if self.hide_unknown_effects && is_unknown_effect(effect) => Ok(()),
                    _ => {
                        write!(f, " can ")?;
                        self.fmt_non_empty_effects(&effects, f)
                    },
                }
            },
            other if self.hide_unknown_effects && is_unknown_effect(other) => Ok(()),
            other => {
                write!(f, " can ")?;
                self.fmt_type(other, true, f)
            },
        }
    }

    /// True if `typ` can be a reference's element without parentheses
    fn is_type_application(&self, typ: &Type) -> bool {
        match typ.follow(self.bindings) {
            Type::Application(constructor, _) => {
                let item = constructor.defining_item(self.bindings, self.db);
                let is_pair = item.is_some_and(|(item, context)| is_item_named(&item, &context, ","));
                !is_pair && !constructor.is_reference_constructor(self.bindings)
            },
            _ => false,
        }
    }

    /// Write a function type's `: return_type can effects` as its definition would declare them
    pub fn fmt_signature_tail(mut self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Type::Function(function) = self.typ.follow(self.bindings) else { return Ok(()) };
        self.hidden_environments = HiddenEnvironments::Inferred;
        self.in_signature = true;

        // An elided place in the return type is the only input place, as when converting a signature
        let mut places = Vec::new();
        for parameter in &function.parameters {
            collect_input_places(&parameter.typ.follow_all(self.bindings), &mut places);
        }
        let return_place = match places.as_slice() {
            [place] => ElidedPlace::Return(place.clone()),
            _ => ElidedPlace::Infer,
        };
        self.elided_place = return_place;

        write!(f, ": ")?;
        let returns_fn = matches!(function.return_type.follow(self.bindings), Type::Function(_));
        self.fmt_type(&function.return_type, returns_fn, f)?;

        // A definition with a return type and no `can` clause is pure, and its clause elides no place
        self.elided_place = ElidedPlace::Infer;
        self.fmt_effects_suffix(&function.effects, "", f)
    }

    fn fmt_type_origin(&self, origin: Origin, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match origin {
            Origin::TopLevelDefinition(id)
            | Origin::TraitMember(crate::name_resolution::TraitMember { name: id, .. })
            | Origin::EffectOperation { name: id, .. } => {
                let (item, context) = GetItem(id.top_level_item).get(self.db);
                match &item.kind {
                    // A variant type
                    cst::TopLevelItemKind::TypeDefinition(def) if id.local_name_id != def.name => {
                        write!(f, "{}.{}", context[def.name], context[id.local_name_id])
                    },
                    _ => {
                        if let cst::ItemName::Single(name) = item.kind.name() {
                            write!(f, "{}", context[name])
                        } else {
                            unreachable!()
                        }
                    },
                }
            },
            Origin::Local(name) => {
                if let Some(name) = self.names.try_get_name(name) {
                    write!(f, "{name}")
                } else {
                    write!(f, "#name-not-in-context")
                }
            },
            Origin::TypeResolution(_) => write!(f, "TypeResolution"),
            Origin::ArgumentResolution => write!(f, "ArgumentResolution"),
            Origin::Builtin(builtin) => write!(f, "{builtin}"),
        }
    }
}

fn try_parenthesize(
    parenthesize: bool, f: &mut std::fmt::Formatter, func: impl FnOnce(&mut std::fmt::Formatter) -> std::fmt::Result,
) -> std::fmt::Result {
    if parenthesize {
        write!(f, "(")?;
    }
    func(f)?;
    if parenthesize {
        write!(f, ")")?;
    }
    Ok(())
}

impl std::fmt::Display for PrimitiveType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrimitiveType::Error => write!(f, "(error)"),
            PrimitiveType::Unit => write!(f, "Unit"),
            PrimitiveType::Bool => write!(f, "Bool"),
            PrimitiveType::Pointer => write!(f, "Ptr"),
            PrimitiveType::Int(kind) => write!(f, "{kind}"),
            PrimitiveType::Float(kind) => write!(f, "{kind}"),
            PrimitiveType::Char => write!(f, "Char"),
            PrimitiveType::Never => write!(f, "Never"),
            PrimitiveType::Reference => write!(f, "ref"),
            PrimitiveType::Array => write!(f, "Array"),
            PrimitiveType::NoClosureEnv => write!(f, "{NO_CLOSURE_ENV_STRING}"),
            PrimitiveType::ResumeEnv => write!(f, "ResumeEnv"),
            PrimitiveType::Once => write!(f, "{ONCE_STRING}"),
            PrimitiveType::Many => write!(f, "many"),
            PrimitiveType::ImplData(_) => write!(f, "(impl)"),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TypeVariableId(pub u32);

impl std::fmt::Display for TypeVariableId {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
