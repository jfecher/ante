//! The bodies of the named types of a program, and the
//! layout of types, which needs those bodies.
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use rustc_hash::{FxBuildHasher, FxHashSet};

use crate::{iterator_extensions::mapvec, lexer::token::IntegerKind, parser::cst::Name};

use super::types::{Generic, PrimitiveType, Type, TypeId, TypeKind, next_type_id};

/// One named type. Its body is a tuple written in terms of its own generics `'0..generic_count`.
pub(crate) struct NamedDefinition {
    pub(crate) name: Name,
    pub(crate) generic_count: u32,

    /// The source name of each field of a struct, for readable output. Known once the body is.
    field_names: OnceLock<Option<Arc<[Name]>>>,

    body: OnceLock<Type>,
}

impl NamedDefinition {
    pub(crate) fn field_names(&self) -> Option<Arc<[Name]>> {
        self.field_names.get().cloned().flatten()
    }
}

#[derive(Default)]
pub(crate) struct TypeTable {
    /// Shared so that the lock on the map is released before waiting on a body, which the
    /// builder defines only after declaring the type
    definitions: DashMap<TypeId, Arc<NamedDefinition>, FxBuildHasher>,

    /// The size and alignment of each named type laid out so far, by pointer size
    layouts: DashMap<(Type, u32), (u32, u32), FxBuildHasher>,

    /// The parameters of each named type its layout depends on
    layout_generics: DashMap<TypeId, Arc<[u32]>, FxBuildHasher>,

    /// Whether each named type looked at so far is zero-sized
    zero_sized: DashMap<Type, bool, FxBuildHasher>,

    /// Whether each named type looked at so far may hold a resume or a capability
    may_hold_resume: DashMap<Type, bool, FxBuildHasher>,
}

impl TypeTable {
    pub(crate) fn declare(&self, id: TypeId, name: Name, generic_count: u32) {
        let definition = NamedDefinition { name, generic_count, field_names: OnceLock::new(), body: OnceLock::new() };
        self.definitions.insert(id, Arc::new(definition));
    }

    /// Field names are known once the body is converted, after the type is declared
    pub(crate) fn set_field_names(&self, id: TypeId, field_names: Option<Arc<[Name]>>) {
        let set = self.definition(id).field_names.set(field_names);
        assert!(set.is_ok(), "the field names of {id:?} are set twice");
    }

    pub(crate) fn define(&self, id: TypeId, body: Type) {
        let defined = self.definition(id).body.set(body);
        assert!(defined.is_ok(), "the named type {id:?} is defined twice");
    }

    /// Declares a new named type with the field names of a type in another table, returning its id
    pub(crate) fn declare_copy(&self, from: &TypeTable, from_id: TypeId, name: Name, generic_count: u32) -> TypeId {
        let id = next_type_id();
        self.declare(id, name, generic_count);
        self.set_field_names(id, from.definition(from_id).field_names());
        id
    }

    pub(crate) fn definition(&self, id: TypeId) -> Arc<NamedDefinition> {
        let definition = self.definitions.get(&id).unwrap_or_else(|| panic!("no named type {id:?}"));
        definition.value().clone()
    }

    /// The body of the given type, waiting for another thread to define it if needed
    pub(crate) fn body(&self, id: TypeId) -> Type {
        // Most bodies are defined already, which needs neither the Arc nor the wait
        let defined = self.definitions.get(&id).and_then(|definition| definition.body.get().copied());
        defined.unwrap_or_else(|| *self.definition(id).body.wait())
    }

    /// The structure of typ, which is the body of a named type with its arguments substituted in,
    /// or typ itself for any other type
    pub(crate) fn unfold(&self, typ: &Type) -> Type {
        match typ.kind() {
            TypeKind::Named(named) => self.body(named.id).substitute(&named.args),
            _ => *typ,
        }
    }

    /// The fields of a tuple type, or of the body of a named type
    pub(crate) fn fields(&self, typ: &Type) -> Vec<Type> {
        match self.unfold(typ).kind() {
            TypeKind::Tuple(fields) => fields.clone(),
            other => panic!("`{typ}` is not a tuple but `{other}`"),
        }
    }

    pub(crate) fn ids(&self) -> Vec<TypeId> {
        self.definitions.iter().map(|entry| *entry.key()).collect()
    }

    /// Replaces the body of each named type with f applied to it. Each new body is computed
    /// before any is replaced, so f sees the table as it was.
    pub(crate) fn map_bodies(&mut self, f: impl Fn(&TypeTable, &Type) -> Type + Sync) {
        self.map_bodies_of(self.ids(), f);
    }

    /// Replaces the body of each named type in ids with f applied to it
    pub(crate) fn map_bodies_of(&mut self, ids: Vec<TypeId>, f: impl Fn(&TypeTable, &Type) -> Type + Sync) {
        use rayon::iter::{IntoParallelIterator, ParallelIterator};
        let definitions = (ids.into_par_iter())
            .map(|id| {
                let definition = self.definition(id);
                let mapped = NamedDefinition {
                    name: definition.name.clone(),
                    generic_count: definition.generic_count,
                    field_names: definition.field_names.clone(),
                    body: OnceLock::from(f(self, &self.body(id))),
                };
                (id, mapped)
            })
            .collect();
        self.replace(definitions);
    }

    /// Replaces each field of each named type's body with what f maps it to, dropping the
    /// field and its name where f gives None. Each new body is computed with the table as it
    /// was.
    pub(crate) fn filter_map_fields(&mut self, f: impl Fn(&TypeTable, &Type) -> Option<Type> + Sync) {
        use rayon::iter::{IntoParallelIterator, ParallelIterator};
        let definitions: Vec<(TypeId, NamedDefinition)> = (self.ids().into_par_iter())
            .map(|id| {
                let definition = self.definition(id);
                let TypeKind::Tuple(fields) = self.body(id).kind() else {
                    panic!("the body of `{}` is not a tuple", definition.name)
                };
                let names = definition.field_names();
                let mut kept_fields = Vec::with_capacity(fields.len());
                let mut kept_names = Vec::new();
                for (index, field) in fields.iter().enumerate() {
                    let Some(field) = f(self, field) else { continue };
                    kept_fields.push(field);
                    kept_names.extend(names.as_ref().and_then(|names| names.get(index)).cloned());
                }
                let mapped = NamedDefinition {
                    name: definition.name.clone(),
                    generic_count: definition.generic_count,
                    field_names: OnceLock::from(names.map(|_| kept_names.into())),
                    body: OnceLock::from(Type::tuple(kept_fields)),
                };
                (id, mapped)
            })
            .collect();
        self.replace(definitions);
    }

    /// Replaces the definitions of these named types, forgetting what was derived from the old ones
    fn replace(&mut self, definitions: Vec<(TypeId, NamedDefinition)>) {
        for (id, definition) in definitions {
            self.definitions.insert(id, Arc::new(definition));
        }
        self.layouts.clear();
        self.layout_generics.clear();
        self.zero_sized.clear();
        self.may_hold_resume.clear();
    }

    /// Keeps only the named types for which keep is true
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(TypeId) -> bool) {
        self.definitions.retain(|id, _| keep(*id));
    }

    /// The size in bytes of a value of type typ as it sits in memory, including trailing
    /// padding. This matches LLVM's getTypeAllocSize. Panics if typ holds a generic.
    pub(crate) fn size_of(&self, typ: &Type, ptr_size: u32) -> u32 {
        self.layout(typ, ptr_size).0
    }

    /// The natural alignment in bytes of a value of type typ, matching LLVM's getABITypeAlignment
    pub(crate) fn align_of(&self, typ: &Type, ptr_size: u32) -> u32 {
        self.layout(typ, ptr_size).1
    }

    /// The distance between consecutive array elements of type typ
    pub(crate) fn stride(&self, typ: &Type, ptr_size: u32) -> u32 {
        let (size, align) = self.layout(typ, ptr_size);
        size.next_multiple_of(align.max(1))
    }

    /// The offset of each field within a tuple of the given fields
    pub(crate) fn field_offsets(&self, fields: &[Type], ptr_size: u32) -> Vec<u32> {
        let mut offset = 0u32;
        mapvec(fields, |field| {
            let (size, align) = self.layout(field, ptr_size);
            let field_offset = offset.next_multiple_of(align.max(1));
            offset = field_offset + size;
            field_offset
        })
    }

    /// The size and alignment of typ. A zero-sized type is aligned to 1 because it is erased from
    /// the structs holding it, so it must not change where their other fields go.
    pub(crate) fn layout(&self, typ: &Type, ptr_size: u32) -> (u32, u32) {
        let (size, align) = self.layout_unnormalized(typ, ptr_size);
        if size == 0 { (0, 1) } else { (size, align) }
    }

    fn layout_unnormalized(&self, typ: &Type, ptr_size: u32) -> (u32, u32) {
        match typ.kind() {
            TypeKind::Primitive(primitive) => {
                let size = primitive.size_in_bytes(ptr_size);
                (size, size.max(1))
            },
            TypeKind::Tuple(fields) => {
                let mut end = 0u32;
                let mut align = 1;
                for field in fields {
                    let (field_size, field_align) = self.layout(field, ptr_size);
                    end = end.next_multiple_of(field_align.max(1)) + field_size;
                    align = align.max(field_align);
                }
                (end.next_multiple_of(align), align)
            },
            // A closure is its function pointer followed by its environment
            TypeKind::Function(function) => match function.environment() {
                Some(environment) => {
                    let (environment_size, environment_align) = self.layout(environment, ptr_size);
                    let align = environment_align.max(ptr_size);
                    let end = ptr_size.next_multiple_of(environment_align.max(1)) + environment_size;
                    (end.next_multiple_of(align), align)
                },
                None => (ptr_size, ptr_size),
            },
            // A raw union, so no tag is counted here
            TypeKind::Union(variants) => {
                let layouts = mapvec(variants, |variant| self.layout(variant, ptr_size));
                let align = layouts.iter().map(|(_, align)| *align).max().unwrap_or(1);
                let size = layouts.iter().map(|(size, _)| *size).max().unwrap_or(0);
                (size.next_multiple_of(align), align)
            },
            TypeKind::Array { length, element } => {
                let TypeKind::U32(length) = length.kind() else {
                    panic!("the array type `{typ}` has no constant length")
                };
                let (size, align) = self.layout(element, ptr_size);
                (size.next_multiple_of(align.max(1)) * length, align)
            },
            TypeKind::U32(_) => (0, 1),
            TypeKind::Named(_) => {
                if let Some(layout) = self.layouts.get(&(*typ, ptr_size)) {
                    return *layout;
                }
                let layout = self.layout(&self.unfold(typ), ptr_size);
                self.layouts.insert((*typ, ptr_size), layout);
                layout
            },
            TypeKind::Generic(_) | TypeKind::Apply(..) => panic!("the layout of `{typ}` depends on a generic"),
            TypeKind::Evidence(_) => panic!("evidence has no layout until it is lowered: `{typ}`"),
        }
    }

    /// True if a value of typ takes no space, which is when its size is 0. Once generics are
    /// lowered such values are erased.
    pub(crate) fn is_zero_sized(&self, typ: &Type) -> bool {
        match typ.kind() {
            TypeKind::Primitive(primitive) => matches!(primitive, PrimitiveType::Unit | PrimitiveType::NoClosureEnv),
            TypeKind::U32(_) => true,
            TypeKind::Tuple(fields) | TypeKind::Union(fields) => fields.iter().all(|field| self.is_zero_sized(field)),
            TypeKind::Array { length, element } => {
                matches!(length.kind(), TypeKind::U32(0)) || self.is_zero_sized(element)
            },
            TypeKind::Function(_) => false,
            // A named type can only hold itself through a pointer or function, which are not
            // looked into, so this always finishes
            TypeKind::Named(_) => {
                if let Some(zero_sized) = self.zero_sized.get(typ) {
                    return *zero_sized;
                }
                let zero_sized = self.is_zero_sized(&self.unfold(typ));
                self.zero_sized.insert(*typ, zero_sized);
                zero_sized
            },
            TypeKind::Generic(_) | TypeKind::Apply(..) => panic!("the size of `{typ}` depends on a generic"),
            TypeKind::Evidence(_) => panic!("evidence has no size until it is lowered: `{typ}`"),
        }
    }

    /// What a union of variants is laid out as once there is no generic left in it. This is its
    /// largest variant, or aligned words when that variant is less aligned than another.
    pub(crate) fn largest_variant(&self, variants: &[Type], ptr_size: u32) -> Type {
        match variants {
            [] => Type::UNIT,
            [variant] => *variant,
            _ => {
                let layouts = mapvec(variants, |variant| self.layout(variant, ptr_size));
                let (largest, (size, largest_align)) =
                    variants.iter().zip(&layouts).max_by_key(|(_, (size, _))| *size).unwrap();
                let align = layouts.iter().map(|(_, align)| *align).max().unwrap();
                if *largest_align == align {
                    return *largest;
                }
                let word = match align {
                    2 => IntegerKind::U16,
                    4 => IntegerKind::U32,
                    _ => IntegerKind::U64,
                };
                Type::tuple(vec![Type::int(word); size.div_ceil(align) as usize])
            },
        }
    }

    /// True if a value of typ may be, hold or be given the resume of a handler or a capability,
    /// as far as its type tells. A pointer may lead to anything, and so may whatever is not
    /// known yet.
    pub(crate) fn may_hold_resume(&self, typ: &Type) -> bool {
        if let Some(holds) = self.may_hold_resume.get(typ) {
            return *holds;
        }
        let holds = self.may_hold_resume_within(typ, &mut FxHashSet::default());
        self.may_hold_resume.insert(*typ, holds);
        holds
    }

    /// The visited set holds the named types already being looked at, which are only reached
    /// again through themselves
    fn may_hold_resume_within(&self, typ: &Type, visited: &mut FxHashSet<Type>) -> bool {
        match typ.kind() {
            TypeKind::Primitive(primitive) => *primitive == PrimitiveType::Pointer,
            TypeKind::Generic(_) | TypeKind::Apply(..) => true,
            TypeKind::U32(_) => false,
            TypeKind::Evidence(entries) => !entries.is_empty(),
            TypeKind::Named(_) => visited.insert(*typ) && self.may_hold_resume_within(&self.unfold(typ), visited),
            _ => typ.any_child(|child| self.may_hold_resume_within(child, visited)),
        }
    }

    /// The parameters of a named type which its layout depends on. Those only given to the
    /// parameters of functions are left out.
    pub(crate) fn layout_generics(&self, id: TypeId) -> Arc<[u32]> {
        if let Some(generics) = self.layout_generics.get(&id) {
            return generics.clone();
        }
        let mut generics = Vec::new();
        collect_layout_generics(self, &self.body(id), &mut generics, &mut FxHashSet::default());
        let mut generics = mapvec(generics, |generic| generic.0);
        generics.sort_unstable();
        generics.dedup();
        let generics: Arc<[u32]> = generics.into();
        self.layout_generics.insert(id, generics.clone());
        generics
    }
}

/// Adds each generic which the layout of typ depends on to generics
fn collect_layout_generics(types: &TypeTable, typ: &Type, generics: &mut Vec<Generic>, visited: &mut FxHashSet<Type>) {
    match typ.kind() {
        TypeKind::Generic(generic) => generics.push(*generic),
        TypeKind::Function(function) => {
            if let Some(environment) = function.environment() {
                collect_layout_generics(types, environment, generics, visited);
            }
        },
        TypeKind::Evidence(_) => (),
        TypeKind::Named(_) if visited.insert(*typ) => {
            collect_layout_generics(types, &types.unfold(typ), generics, visited);
        },
        TypeKind::Named(_) => (),
        _ => {
            typ.any_child(|child| {
                collect_layout_generics(types, child, generics, visited);
                false
            });
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::TypeTable;
    use crate::{
        lexer::token::IntegerKind,
        mir::types::{FunctionType, Type, TypeKind, next_type_id},
    };

    fn i32_type() -> Type {
        Type::int(IntegerKind::I32)
    }

    /// `type S = f: fn S -> I32, n: I32`
    fn self_referencing(table: &TypeTable) -> Type {
        let id = next_type_id();
        let name = Arc::new("S".to_string());
        table.declare(id, name.clone(), 0);
        let s = Type::named(id, name, Vec::new());
        let function = Type::from(FunctionType {
            parameters: vec![s],
            environment: Type::NO_CLOSURE_ENV,
            return_type: i32_type(),
        });
        table.define(id, Type::tuple(vec![function, i32_type()]));
        s
    }

    #[test]
    fn applying_a_constructor_completes_its_arguments() {
        let table = TypeTable::default();
        let id = next_type_id();
        let name = Arc::new("Pair".to_string());
        table.declare(id, name.clone(), 2);
        table.define(id, Type::tuple(vec![Type::generic(0), Type::generic(1)]));

        // `f a` with `f` bound to `Pair I32`, partially applied
        let applied = Type::apply(Type::generic(0), &[Type::generic(1)]);
        assert!(matches!(applied.kind(), TypeKind::Apply(..)));
        let constructor = Type::named(id, name.clone(), vec![i32_type()]);
        let substituted = applied.substitute(&[constructor, Type::BOOL]);
        assert_eq!(substituted, Type::named(id, name, vec![i32_type(), Type::BOOL]));
        assert_eq!(table.fields(&substituted), vec![i32_type(), Type::BOOL]);

        // Every reference constructor is a pointer
        assert_eq!(Type::apply(Type::POINTER, &[i32_type()]), Type::POINTER);
    }

    #[test]
    fn a_type_holding_itself_through_a_function_has_a_finite_layout() {
        let table = TypeTable::default();
        let s = self_referencing(&table);
        assert_eq!(table.layout(&s, 8), (16, 8));
        assert_eq!(table.field_offsets(&table.fields(&s), 8), vec![0, 8]);
        assert!(!table.may_hold_resume(&s));
        assert_eq!(
            table
                .layout_generics(match s.kind() {
                    TypeKind::Named(named) => named.id,
                    _ => unreachable!(),
                })
                .len(),
            0
        );
    }

    #[test]
    fn zero_sized_types_take_no_space_or_alignment() {
        let table = TypeTable::default();
        let empty_array = Type::array_with_length(Type::u32(0), Type::int(IntegerKind::I64));
        for zero_sized in [Type::UNIT, Type::tuple(Vec::new()), empty_array, Type::tuple(vec![Type::UNIT, empty_array])]
        {
            assert_eq!(table.layout(&zero_sized, 8), (0, 1), "{zero_sized}");
            assert!(table.is_zero_sized(&zero_sized), "{zero_sized}");
        }
        let after_empty = Type::tuple(vec![empty_array, Type::int(IntegerKind::U8)]);
        assert_eq!(table.layout(&after_empty, 8), (1, 1));
        assert!(!table.is_zero_sized(&after_empty));
        assert_eq!(table.field_offsets(&[Type::UNIT, i32_type(), Type::UNIT], 8), vec![0, 0, 4]);

        let id = next_type_id();
        let name = Arc::new("Empty".to_string());
        table.declare(id, name.clone(), 0);
        table.define(id, Type::tuple(vec![Type::UNIT]));
        let empty = Type::named(id, name, Vec::new());
        assert!(table.is_zero_sized(&empty));
        assert_eq!(table.size_of(&Type::tuple(vec![empty, i32_type()]), 8), 4);
    }

    #[test]
    fn a_pointer_within_a_named_type_may_hold_resume() {
        let table = TypeTable::default();
        let id = next_type_id();
        table.declare(id, Arc::new("Boxed".to_string()), 0);
        table.define(id, Type::tuple(vec![i32_type(), Type::POINTER]));
        assert!(table.may_hold_resume(&Type::named(id, Arc::new("Boxed".to_string()), Vec::new())));
    }
}
