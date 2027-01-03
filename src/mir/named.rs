//! The bodies of the named types of a program, and the
//! layout of types, which needs those bodies.
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use rustc_hash::{FxBuildHasher, FxHashSet};

use crate::{
    iterator_extensions::mapvec,
    lexer::token::IntegerKind,
    parser::{cst::Name, ids::TopLevelName},
};

use super::types::{DefinitionId, Generic, GenericBindings, PrimitiveType, Type, TypeId, TypeKind, next_type_id};

/// The method of a `Drop` impl, and its generics in terms of those of the type it is for
pub(crate) type DropMethod = (DefinitionId, Arc<GenericBindings>);

/// How a value of a named type is dropped
#[derive(Clone, Default)]
pub(crate) enum NamedDrop {
    /// It owns nothing, as with a dictionary
    #[default]
    Nothing,
    Fields,
    Method(DropMethod),
}

/// One named type. Its body is a tuple written in terms of its own generics `'0..generic_count`.
#[derive(Clone)]
pub(crate) struct NamedDefinition {
    pub(crate) name: Name,
    pub(crate) generic_count: u32,
    /// The impl whose data this is, so the methods beside it are that impl's, given the same generics
    pub(crate) producer: Option<TopLevelName>,

    /// Set once, since a copy of a type learns its own after it is declared
    drop: OnceLock<NamedDrop>,

    /// The source name of each field of a struct, for readable output. Known once the body is.
    field_names: OnceLock<Option<Arc<[Name]>>>,

    body: OnceLock<Type>,
}

impl NamedDefinition {
    /// This definition with another body and field names
    fn with_body(&self, body: Type, field_names: OnceLock<Option<Arc<[Name]>>>) -> Self {
        NamedDefinition { field_names, body: OnceLock::from(body), ..self.clone() }
    }

    pub(crate) fn drop_kind(&self) -> NamedDrop {
        self.drop.get().cloned().unwrap_or_default()
    }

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

    /// The method dropping an `Array n t`, with generics in terms of `n` and `t`
    array_drop: OnceLock<DropMethod>,

    /// The function dropping the environment of a resume
    resume_drop: OnceLock<DefinitionId>,
}

impl TypeTable {
    pub(crate) fn declare(&self, id: TypeId, name: Name, generic_count: u32) {
        self.declare_with_producer(id, name, generic_count, None);
    }

    pub(crate) fn declare_with_producer(
        &self, id: TypeId, name: Name, generic_count: u32, producer: Option<TopLevelName>,
    ) {
        let (drop, field_names, body) = (OnceLock::new(), OnceLock::new(), OnceLock::new());
        let definition = NamedDefinition { name, generic_count, producer, drop, field_names, body };
        self.definitions.insert(id, Arc::new(definition));
    }

    pub(crate) fn set_drop(&self, id: TypeId, drop: NamedDrop) {
        let set = self.definition(id).drop.set(drop);
        assert!(set.is_ok(), "how {id:?} is dropped is set twice");
    }

    /// Changes how a type is dropped, once a pass has changed what its drop refers to
    pub(crate) fn replace_drop(&mut self, id: TypeId, drop: NamedDrop) {
        let definition = NamedDefinition { drop: OnceLock::from(drop), ..NamedDefinition::clone(&self.definition(id)) };
        self.definitions.insert(id, Arc::new(definition));
    }

    pub(crate) fn replace_array_drop(&mut self, method: DropMethod) {
        self.array_drop = OnceLock::from(method);
    }

    pub(crate) fn array_drop(&self) -> Option<DropMethod> {
        self.array_drop.get().cloned()
    }

    pub(crate) fn set_array_drop(&self, method: DropMethod) {
        self.array_drop.get_or_init(|| method);
    }

    pub(crate) fn resume_drop(&self) -> Option<DefinitionId> {
        self.resume_drop.get().copied()
    }

    pub(crate) fn set_resume_drop(&self, id: DefinitionId) {
        self.resume_drop.get_or_init(|| id);
    }

    /// Each definition which only the drop of a type refers to
    pub(crate) fn drop_definitions(&self) -> Vec<DefinitionId> {
        let methods = self.definitions.iter().filter_map(|definition| match definition.drop_kind() {
            NamedDrop::Method((method, _)) => Some(method),
            NamedDrop::Nothing | NamedDrop::Fields => None,
        });
        let array = self.array_drop().map(|(method, _)| method);
        methods.chain(array).chain(self.resume_drop()).collect()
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
                let mapped = definition.with_body(f(self, &self.body(id)), definition.field_names.clone());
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
                let field_names = OnceLock::from(names.map(|_| kept_names.into()));
                let mapped = definition.with_body(Type::tuple(kept_fields), field_names);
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

    /// What a union is laid out as: a variant whose fields cover every other variant's data, else aligned words
    pub(crate) fn largest_variant(&self, variants: &[Type], ptr_size: u32) -> Type {
        match variants {
            [] => Type::UNIT,
            [variant] => *variant,
            _ => {
                let layouts = mapvec(variants, |variant| self.layout(variant, ptr_size));
                let size = layouts.iter().map(|(size, _)| *size).max().unwrap();
                let align = layouts.iter().map(|(_, align)| *align).max().unwrap();
                // Copying a value skips its padding, which would lose what another variant keeps there
                let data = mapvec(variants, |variant| self.data_bytes(variant, ptr_size));
                let keeps =
                    |kept: &[bool], other: &[bool]| other.iter().zip(kept).all(|(other, kept)| *kept || !*other);
                let largest = (0..variants.len()).find(|&index| {
                    layouts[index] == (size, align) && data.iter().all(|other| keeps(&data[index], other))
                });
                if let Some(largest) = largest {
                    return variants[largest];
                }
                let word = match align {
                    1 => IntegerKind::U8,
                    2 => IntegerKind::U16,
                    4 => IntegerKind::U32,
                    _ => IntegerKind::U64,
                };
                Type::tuple(vec![Type::int(word); size.div_ceil(align) as usize])
            },
        }
    }

    /// Whether each byte of a value of typ holds data rather than padding
    fn data_bytes(&self, typ: &Type, ptr_size: u32) -> Vec<bool> {
        let size = self.size_of(typ, ptr_size) as usize;
        let mut data = vec![false; size];
        let mut place = |offset: u32, field: Vec<bool>| {
            let offset = offset as usize;
            data[offset..offset + field.len()].copy_from_slice(&field);
        };
        match typ.kind() {
            TypeKind::Tuple(fields) => {
                let offsets = self.field_offsets(fields, ptr_size);
                for (field, offset) in fields.iter().zip(offsets) {
                    place(offset, self.data_bytes(field, ptr_size));
                }
            },
            TypeKind::Function(function) => {
                place(0, vec![true; ptr_size as usize]);
                if let Some(environment) = function.environment() {
                    let align = self.layout(environment, ptr_size).1;
                    place(ptr_size.next_multiple_of(align), self.data_bytes(environment, ptr_size));
                }
            },
            TypeKind::Union(variants) => {
                let laid_out = self.largest_variant(variants, ptr_size);
                place(0, self.data_bytes(&laid_out, ptr_size));
            },
            TypeKind::Array { length, element } => {
                let TypeKind::U32(length) = length.kind() else {
                    panic!("the array type `{typ}` has no constant length")
                };
                let stride = self.stride(element, ptr_size);
                for index in 0..*length {
                    place(index * stride, self.data_bytes(element, ptr_size));
                }
            },
            TypeKind::Named(_) => return self.data_bytes(&self.unfold(typ), ptr_size),
            _ => data.fill(true),
        }
        data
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
}
