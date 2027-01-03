//! This module classifies types as static or dynamic, and lowers static types.
//!
//! A type is dynamic when its layout depends on a generic, and a dynamic value is represented by a
//! pointer to its storage. A static type lowers to the same layout monomorphization gives it.

use dashmap::DashMap;
use rustc_hash::{FxBuildHasher, FxHashMap};

use crate::{
    iterator_extensions::mapvec,
    mir::{PrimitiveType, Type, TypeId, TypeKind, named::TypeTable},
};

pub(super) fn is_aggregate(typ: &Type) -> bool {
    matches!(
        typ.kind(),
        TypeKind::Tuple(_) | TypeKind::Union(_) | TypeKind::Array { .. } | TypeKind::Function(_) | TypeKind::Named(_)
    )
}

/// True if a value of this type needs to be behind a pointer. A zero-sized value never is, since
/// it is erased afterward.
pub(super) fn indirect(named: &TypeTable, typ: &Type, ssa_aggregates: bool) -> bool {
    is_dynamic(named, typ) || (!ssa_aggregates && is_aggregate(typ) && !named.is_zero_sized(typ))
}

/// True if `typ` is a dynamic type whose layout should be precomputed, see
/// [super::convention::TypeInfoTable]
pub(super) fn is_key(named: &TypeTable, typ: &Type) -> bool {
    is_aggregate(typ) && is_dynamic(named, typ)
}

/// True if the layout of `typ` depends on a generic
pub(super) fn is_dynamic(named: &TypeTable, typ: &Type) -> bool {
    let mut dynamic = false;
    for_each_generic(named, typ, true, &mut |_| dynamic = true);
    dynamic
}

/// Calls `f` on each generic within `typ` outside of evidence, or only those its layout depends on
pub(super) fn for_each_generic(named: &TypeTable, typ: &Type, layout_only: bool, f: &mut impl FnMut(u32)) {
    if !typ.contains_generics() {
        return;
    }
    let mut visit = |typ: &Type| for_each_generic(named, typ, layout_only, f);
    match typ.kind() {
        TypeKind::Generic(generic) => f(generic.0),
        TypeKind::Primitive(_) | TypeKind::U32(_) | TypeKind::Evidence(_) => (),
        TypeKind::Tuple(fields) | TypeKind::Union(fields) => fields.iter().for_each(visit),
        TypeKind::Array { length, element } => {
            visit(length);
            visit(element);
        },
        TypeKind::Function(function) if layout_only => function.environment().into_iter().for_each(visit),
        TypeKind::Function(function) => {
            function.parameters.iter().for_each(&mut visit);
            visit(&function.environment);
            visit(&function.return_type);
        },
        // Only the arguments given to parameters the body's layout depends on
        TypeKind::Named(named_type) if layout_only => {
            for parameter in named.layout_generics(named_type.id).iter() {
                named_type.args.get(*parameter as usize).into_iter().for_each(&mut visit);
            }
        },
        TypeKind::Named(named_type) => named_type.args.iter().for_each(visit),
        TypeKind::Apply(generic, args) => {
            f(generic.0);
            args.iter().for_each(|arg| for_each_generic(named, arg, layout_only, f));
        },
    }
}

pub(super) struct Types<'a> {
    pub(super) named: &'a TypeTable,
    pub(super) ptr_size: u32,

    /// How many type infos a function value of each arity has room for
    reserved: FxHashMap<usize, usize>,

    /// What each type lowers to, for the types lowering changes
    lowered: DashMap<Type, Type, FxBuildHasher>,

    /// The size and alignment of each type whose layout was asked for
    layouts: DashMap<Type, (u32, u32), FxBuildHasher>,

    /// The named types of the existentialized program, by the type they were lowered from and
    /// their lowered body. A named type lowers to the same one for any arguments its lowered
    /// body does not depend on, such as those only given to the parameters of a function.
    lowered_named: DashMap<(TypeId, Type), (TypeId, crate::parser::cst::Name), FxBuildHasher>,
    pub(super) output: TypeTable,
}

impl<'a> Types<'a> {
    pub(super) fn new(named: &'a TypeTable, ptr_size: u32, reserved: FxHashMap<usize, usize>) -> Self {
        Self {
            named,
            ptr_size,
            reserved,
            lowered: DashMap::default(),
            layouts: DashMap::default(),
            lowered_named: DashMap::default(),
            output: TypeTable::default(),
        }
    }

    pub(super) fn reserved(&self, arity: usize) -> usize {
        self.reserved.get(&arity).copied().unwrap_or(0)
    }

    pub(super) fn is_dynamic(&self, typ: &Type) -> bool {
        is_dynamic(self.named, typ)
    }

    pub(super) fn indirect(&self, typ: &Type, ssa_aggregates: bool) -> bool {
        indirect(self.named, typ, ssa_aggregates)
    }

    pub(super) fn lower(&self, typ: &Type) -> Type {
        if !needs_lowering(typ) {
            return *typ;
        }
        if let Some(lowered) = self.lowered.get(typ) {
            return *lowered;
        }
        let lowered = match typ.kind() {
            TypeKind::Primitive(PrimitiveType::NoClosureEnv) => Type::UNIT,
            TypeKind::Primitive(PrimitiveType::ResumeEnv) => Type::POINTER,
            TypeKind::Primitive(_) | TypeKind::U32(_) => *typ,
            TypeKind::Tuple(fields) => Type::tuple(mapvec(fields.iter(), |field| self.lower(field))),
            TypeKind::Union(variants) => {
                let variants = mapvec(variants.iter(), |variant| self.lower(variant));
                self.output.largest_variant(&variants, self.ptr_size)
            },
            TypeKind::Array { length, element } => Type::array_with_length(self.lower(length), self.lower(element)),
            TypeKind::Function(function) => {
                let mut fields = self.function_value_prefix(function);
                fields.push(self.lower(&function.environment));
                Type::tuple(fields)
            },
            // A function value does not show the types of its parameters once lowered, so this
            // does not reach the same named type again through one
            TypeKind::Named(named) => {
                let body = self.lower(&self.named.unfold(typ));
                let key = (named.id, body);
                let (id, name) = self
                    .lowered_named
                    .entry(key)
                    .or_insert_with(|| {
                        let name = std::sync::Arc::new(typ.to_string());
                        let id = self.output.declare_copy(self.named, named.id, name.clone(), 0);
                        self.output.define(id, body);
                        (id, name)
                    })
                    .clone();
                Type::named(id, name, Vec::new())
            },
            TypeKind::Evidence(_) => panic!("existentialization: evidence is lowered to tuples beforehand"),
            TypeKind::Generic(_) | TypeKind::Apply(..) => {
                panic!("existentialization: cannot lower the dynamic type `{typ}`")
            },
        };
        self.lowered.insert(*typ, lowered);
        lowered
    }

    /// Lower a type as C sees it, where a function is a plain function pointer
    pub(super) fn lower_c(&self, typ: &Type) -> Type {
        match typ.kind() {
            TypeKind::Function(function) => Type::function(
                mapvec(&function.parameters, |parameter| self.lower_c(parameter)),
                self.lower_c(&function.return_type),
            ),
            _ => self.lower(typ),
        }
    }

    pub(super) fn static_layout(&self, typ: &Type) -> (u32, u32) {
        if let Some(layout) = self.layouts.get(typ) {
            return *layout;
        }
        let lowered = self.lower(typ);
        let layout = self.output.layout(&lowered, self.ptr_size);
        self.layouts.insert(*typ, layout);
        layout
    }

    /// True if the type is known to hold no data
    pub(super) fn is_zero_sized(&self, typ: &Type) -> bool {
        !self.is_dynamic(typ) && self.named.is_zero_sized(typ)
    }
}

/// False if lowering `typ` would leave it unchanged
fn needs_lowering(typ: &Type) -> bool {
    typ.contains_function()
        || typ.contains_union()
        || typ.contains_evidence()
        || typ.contains_generics()
        || typ.contains_named()
}
