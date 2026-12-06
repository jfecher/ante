//! Replaces each union type with its largest variant for the target machine. This follows
//! monomorphization since the size of a generic is unknown.
use dashmap::DashMap;
use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};
use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{Definition, Expr, Prim, Program, Type, TypeKind, edit::usz, named::TypeTable};
use crate::iterator_extensions::mapvec;

impl Program {
    /// Takes the size of a pointer in bytes
    pub(crate) fn select_largest_variants(mut self, ptr_size: u32) -> Program {
        let selector = Selector { selected: DashMap::default(), ptr_size };
        // Sizes stay the same, so each body can be rewritten with the table as it was, and what
        // was selected then holds after
        self.types.map_bodies(|types, body| selector.select(types, *body));
        let types = &self.types;
        self.definitions.par_iter_mut().for_each(|(_, definition)| {
            definition.for_each_type_mut(|typ| *typ = selector.select(types, *typ));
            definition.fold_sizes(types, ptr_size);
        });
        self.externals.values_mut().for_each(|extern_| extern_.typ = selector.select(types, extern_.typ));
        self
    }
}

impl Definition {
    /// Every type is concrete now, so its size and length are constants
    fn fold_sizes(&mut self, types: &TypeTable, ptr_size: u32) {
        let reachable = self.reachable_exprs();
        let mut constants = FxHashMap::default();
        let mut folded = Vec::new();
        for &expr in &reachable {
            let Expr::Let { var, value, .. } = &self.exprs[expr] else { continue };
            let constant = match value {
                Prim::SizeOf(typ) => types.size_of(typ, ptr_size) as usize,
                Prim::ArrayLen(typ) => match typ.kind() {
                    TypeKind::Array { length, .. } => match length.kind() {
                        TypeKind::U32(length) => *length as usize,
                        _ => unreachable!("ArrayLen with non-constant length after monomorphization: {length}"),
                    },
                    _ => unreachable!("ArrayLen on non-Array type after monomorphization: {typ}"),
                },
                _ => continue,
            };
            constants.insert(*var, usz(constant));
            folded.push(expr);
        }
        self.inline_lets(&reachable, &folded, |var| constants.get(&var).copied());
    }
}

struct Selector {
    selected: DashMap<Type, Type, FxBuildHasher>,
    ptr_size: u32,
}

impl Selector {
    /// Returns the type with each union replaced by its largest variant, which it is laid out as.
    /// A named type's body is rewritten separately.
    fn select(&self, types: &TypeTable, typ: Type) -> Type {
        if !typ.contains_union() {
            return typ;
        }
        if let Some(selected) = self.selected.get(&typ) {
            return *selected;
        }
        let selected = match typ.kind() {
            TypeKind::Union(variants) => {
                let variants = mapvec(variants, |variant| self.select(types, *variant));
                types.largest_variant(&variants, self.ptr_size)
            },
            _ => typ.map_children(|child| self.select(types, *child)),
        };
        self.selected.insert(typ, selected);
        selected
    }
}
