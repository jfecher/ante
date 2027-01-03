//! This module contains existentialization, the alternative to monomorphization used for
//! unoptimized builds. Where monomorphization compiles a copy of each generic definition for every
//! set of type arguments it is used with, existentialization keeps a single copy of each and passes
//! the type information it needs at runtime. Every type is still laid out exactly as
//! monomorphization would lay it out.
//!
//! It works in three steps:
//! - `analysis` decides what each definition needs: the generics it takes a type info for, whether
//!   a global must be computed at runtime, and how many type infos each function value reserves.
//! - `rewrite` rewrites each definition in parallel, using a `FunctionBuilder` from `builder` to
//!   emit instructions and compute layouts at runtime.
//! - `thunks`, `atomics` and `drops` generate the definitions the rewritten code calls into.
//!
//! The rewritten program represents generics as follows:
//! - A definition takes a pointer to a type info table holding a type info
//!   `(size, align, id, drop)` for each generic whose layout or drop it needs, then the
//!   precomputed layouts of the dynamic types it uses. A caller with every type known passes a
//!   constant type info table.
//! - The drop in a type info points to a function value which drops a value of the type, see
//!   `drops`.
//! - A value whose layout depends on a generic is dynamic: a pointer to its storage, passed by
//!   reference and returned through a result pointer. Its storage lives in the prologue of the
//!   function creating it, so no heap allocation is introduced.
//! - Every function value is `(code, type infos.., environment)` with the uniform calling
//!   convention, whatever its type, so function values never need adapting. Each arity reserves
//!   room for the most type infos any function value of that arity needs.
//! - A definition used as a first-class function value gets a value thunk from the uniform calling
//!   convention to its direct calling convention, unless it is never used in a call position, in
//!   which case it takes the uniform calling convention itself.
//! - Evidence is already a tuple of capabilities by this point since every definition is
//!   specialized over its effect rows first.
//!
//! Both calling conventions are described in `convention`.

use crate::mir::TypeKind;
use std::sync::Arc;

use dashmap::DashMap;
use rayon::iter::{IntoParallelIterator, IntoParallelRefIterator, ParallelIterator};
use rustc_hash::FxHashMap;

use crate::{
    iterator_extensions::mapvec,
    mir::types::next_definition_id,
    mir::{
        Definition, DefinitionId, DefinitionKind, Extern, Prim, Program, Type, Value, drops::DropGlue, edit::bind,
        resolve::LetsCache,
    },
};

mod analysis;
mod atomics;
mod builder;
mod convention;
mod drops;
mod resolve;
mod rewrite;
#[cfg(test)]
mod tests;
mod thunks;
mod types;

use analysis::{Analysis, Kind};
use atomics::AtomicOperation;
use types::Types;

impl Program {
    /// Existentialize the whole program, given the size of a pointer in bytes and the glue dropping each type
    pub(crate) fn existentialize(&self, ptr_size: u32, glue: &DropGlue) -> Program {
        let lets = LetsCache::new(self);
        let Analysis { info, reserved } = analysis::analyze(&lets, glue);
        let shared = Shared::new(&lets, info, Types::new(&self.types, ptr_size, reserved), glue);

        let mut definitions: FxHashMap<DefinitionId, Definition> = self
            .definitions
            .par_iter()
            .map(|(id, definition)| (*id, rewrite::rewrite_definition(&shared, definition)))
            .collect();

        // A thunk may need the drop of a type, whose function value needs a thunk in turn
        type Build = fn(&Shared, DefinitionId, DefinitionId) -> Definition;
        let mut built = rustc_hash::FxHashSet::default();
        loop {
            let mut thunks: Vec<(Build, DefinitionId, DefinitionId)> = Vec::new();
            for (map, build) in
                [(&shared.thunks, thunks::value_thunk as Build), (&shared.native_thunks, thunks::native_thunk)]
            {
                thunks.extend(map.iter().map(|entry| (build, *entry.key(), *entry.value())));
            }
            thunks.retain(|(_, _, id)| built.insert(*id));
            let mut values = mapvec(&shared.drop_values, |entry| (*entry.key(), *entry.value()));
            values.retain(|(_, id)| built.insert(*id));
            if thunks.is_empty() && values.is_empty() {
                break;
            }
            let thunks = thunks.into_par_iter().map(|(build, target, id)| (id, build(&shared, target, id)));
            definitions.extend(thunks.collect::<Vec<_>>());
            let values = values.into_par_iter().map(|(typ, id)| (id, drops::drop_value(&shared, Some(typ), id)));
            definitions.extend(values.collect::<Vec<_>>());
        }
        definitions.insert(shared.no_drop, drops::drop_value(&shared, None, shared.no_drop));
        definitions.insert(shared.no_drop_code, drops::no_drop_code(&shared));

        for entry in shared.helpers.iter() {
            definitions.insert(*entry.value(), atomics::helper(*entry.key(), *entry.value(), shared.types.ptr_size));
        }

        for entry in shared.static_tables.iter() {
            let ((typ, fields), id) = (entry.key(), *entry.value());
            let name = Arc::new("type_info_table".to_string());
            let mut table = Definition::new(name, id, DefinitionKind::Global, 0, *typ);
            let mut bindings = Vec::new();
            let tuple = bind(&mut table, &mut bindings, *typ, Prim::MakeTuple(fields.clone()));
            table.body = table.returning(bindings, tuple);
            definitions.insert(id, table);
        }

        let externals = self
            .externals
            .iter()
            .map(|(id, external)| {
                (*id, Extern { name: external.name.clone(), typ: shared.types.lower_c(&external.typ) })
            })
            .collect();

        Program { definitions, externals, types: shared.types.output }
    }
}

/// The whole-program state shared by every definition's rewrite
pub(super) struct Shared<'a> {
    program: &'a Program,
    lets: &'a LetsCache<'a>,
    info: rustc_hash::FxHashMap<DefinitionId, analysis::Info>,
    types: Types<'a>,

    /// The thunk created for each definition used as a function value
    thunks: DashMap<DefinitionId, DefinitionId>,

    /// The native thunk created for each function handed to C whose direct calling convention C
    /// cannot call
    native_thunks: DashMap<DefinitionId, DefinitionId>,

    helpers: DashMap<AtomicOperation, DefinitionId>,

    /// The global holding each constant type info table, deduplicated across the whole program
    static_tables: DashMap<(Type, Vec<Value>), DefinitionId>,

    glue: &'a DropGlue,

    /// The global pointing to the function value dropping each type without generics
    drop_values: DashMap<Type, DefinitionId>,

    /// The global pointing to the function value dropping nothing, and the code of that
    no_drop: DefinitionId,
    no_drop_code: DefinitionId,
}

impl<'a> Shared<'a> {
    fn new(
        lets: &'a LetsCache<'a>, info: rustc_hash::FxHashMap<DefinitionId, analysis::Info>, types: Types<'a>,
        glue: &'a DropGlue,
    ) -> Self {
        Shared {
            program: lets.program,
            lets,
            info,
            types,
            thunks: Default::default(),
            native_thunks: Default::default(),
            helpers: Default::default(),
            static_tables: Default::default(),
            glue,
            drop_values: Default::default(),
            no_drop: next_definition_id(),
            no_drop_code: next_definition_id(),
        }
    }

    fn kind(&self, id: DefinitionId) -> Kind {
        self.info.get(&id).map_or(Kind::Extern, |info| info.kind)
    }

    /// The generics `id` needs a type info for
    fn needed(&self, id: DefinitionId) -> &[u32] {
        self.info.get(&id).map_or(&[], |info| &info.needed)
    }

    /// Whether the type info `id` takes of the generic must hold how to drop it
    fn needs_drop(&self, id: DefinitionId, generic: u32) -> bool {
        self.info.get(&id).is_some_and(|info| info.dropped.contains(&generic))
    }

    /// Whether the type ids in the type info table of the definition are ever read
    fn uses_ids(&self, id: DefinitionId) -> bool {
        self.info.get(&id).is_some_and(|info| info.uses_ids)
    }

    /// The types whose layouts direct callers of the definition precompute
    fn keys(&self, id: DefinitionId) -> &[Type] {
        self.info.get(&id).map_or(&[], |info| &info.keys)
    }

    /// The result type of a function, or the type of a global
    fn return_type(&self, id: DefinitionId) -> Type {
        let definition = &self.program.definitions[&id];
        match (definition.typ.kind(), self.kind(id)) {
            (TypeKind::Function(function), Kind::Function) => function.return_type,
            _ => definition.typ,
        }
    }

    /// Whether `id` takes the uniform calling convention itself
    fn uniform(&self, id: DefinitionId) -> bool {
        self.info.get(&id).is_some_and(|info| info.uniform)
    }

    fn helper(&self, helper: AtomicOperation) -> DefinitionId {
        *self.helpers.entry(helper).or_insert_with(next_definition_id)
    }

    fn static_table(&self, typ: Type, fields: Vec<Value>) -> DefinitionId {
        *self.static_tables.entry((typ, fields)).or_insert_with(next_definition_id)
    }
}
