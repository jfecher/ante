//! This module gathers the whole-program facts each definition's rewrite relies on.
//!
//! Each definition's own [facts::Facts] are collected in parallel, then propagated through the
//! references between definitions until nothing changes.

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::mir::{
    DefinitionId, Program, Type, TypeKind, Var,
    drops::{DropGlue, needs_drop},
    existentialization::{convention::arity, types::for_each_generic},
    resolve::LetsCache,
};

mod facts;

use facts::Facts;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Function,
    /// A global whose value codegen can fold to a constant
    Global,
    /// A global computed each time it is used, since it needs type infos or runtime work
    ComputedGlobal,
    /// A global holding a C function, or a symbol defined outside of the program
    Extern,
}

pub(super) struct Info {
    pub(super) kind: Kind,

    /// The generics this definition takes a type info for, in ascending order
    pub(super) needed: Vec<u32>,

    /// Those of `needed` whose type info must hold how to drop a value of the type
    pub(super) dropped: FxHashSet<u32>,

    /// The variables which must exist at runtime rather than only being called
    pub(super) materialized: FxHashSet<Var>,

    /// Whether this function is only ever used as a function value, so it can take the uniform
    /// calling convention itself rather than needing a value thunk
    pub(super) uniform: bool,

    /// The dynamic tuples, unions, arrays, and function values whose layouts direct callers pass
    /// precomputed in the type info table
    pub(super) keys: Vec<Type>,

    /// Whether the type ids in this definition's type info table are ever read, by it or anything it passes
    /// them to. If not, callers can pass zeroed values.
    pub(super) uses_ids: bool,
}

pub(super) struct Analysis {
    pub(super) info: FxHashMap<DefinitionId, Info>,

    /// How many type infos a function value of each arity has room for
    pub(super) reserved: FxHashMap<usize, usize>,
}

pub(super) fn analyze(lets: &LetsCache, glue: &DropGlue) -> Analysis {
    let program = lets.program;
    let mut kinds: FxHashMap<DefinitionId, Kind> =
        program.definitions.par_iter().map(|(id, definition)| (*id, facts::kind_of(definition))).collect();
    kinds.extend(program.externals.keys().map(|id| (*id, Kind::Extern)));

    let mut facts = facts::collect(lets, glue, &|id| kinds.get(&id).copied().unwrap_or(Kind::Extern));
    let Needed { mut needed, mut dropped } = propagate_needed(program, &facts, glue);
    let computed = computed_globals(&facts, &kinds, &needed);
    let uses_ids = propagate_uses_ids(&facts);

    let values: FxHashSet<DefinitionId> = facts.values().flat_map(|facts| &facts.function_values).copied().collect();
    let direct: FxHashSet<DefinitionId> = facts.values().flat_map(|facts| &facts.direct_uses).copied().collect();

    let info: FxHashMap<DefinitionId, Info> = kinds
        .iter()
        .map(|(id, kind)| {
            let mut needed: Vec<u32> = needed.remove(id).unwrap_or_default().into_iter().collect();
            needed.sort_unstable();
            let dropped = dropped.remove(id).unwrap_or_default();
            let kind = if computed.contains(id) { Kind::ComputedGlobal } else { *kind };
            let materialized =
                facts.get_mut(id).map(|facts| std::mem::take(&mut facts.materialized)).unwrap_or_default();

            let uniform = kind == Kind::Function && values.contains(id) && !direct.contains(id);

            // Function values carry only type infos, so a uniform function computes its layouts
            let keys = match facts.get_mut(id) {
                Some(facts) if !uniform && !needed.is_empty() => std::mem::take(&mut facts.keys),
                _ => Vec::new(),
            };
            let uses_ids = uses_ids.contains(id);
            (*id, Info { kind, needed, dropped, materialized, uniform, keys, uses_ids })
        })
        .collect();

    let mut reserved = FxHashMap::default();
    for function in facts.values().flat_map(|facts| &facts.function_values) {
        let count = reserved.entry(arity(&program.definitions[function].typ)).or_insert(0);
        *count = info[function].needed.len().max(*count);
    }

    Analysis { info, reserved }
}

type Generics = FxHashMap<DefinitionId, FxHashSet<u32>>;

struct Needed {
    /// The generics each definition needs a type info for
    needed: Generics,
    /// Those whose type info must hold how to drop a value of the type
    dropped: Generics,
}

/// The generics each definition needs a type info for, and those it needs the drop of
fn propagate_needed(program: &Program, facts: &FxHashMap<DefinitionId, Facts>, glue: &DropGlue) -> Needed {
    let needed = facts.iter().map(|(id, facts)| (*id, facts.layout_generics.clone())).collect();
    let dropped = facts.keys().map(|id| (*id, FxHashSet::default())).collect();
    let mut all = Needed { needed, dropped };
    while {
        let mut changed = false;
        for (id, definition) in &program.definitions {
            let mut new = Requirements::default();
            for typ in &facts[id].drops {
                all.require_drop(program, glue, typ, &mut new);
            }
            for (callee, bindings) in &facts[id].references {
                for generic in all.needed.get(callee).into_iter().flatten() {
                    new.require_info(program, &bindings.get(*generic));
                }
                for generic in all.dropped.get(callee).into_iter().flatten() {
                    all.require_drop(program, glue, &bindings.get(*generic), &mut new);
                }
            }
            let in_scope = |generic: &u32| *generic < definition.generic_count;
            let own = all.needed.get_mut(id).unwrap();
            for generic in new.infos.into_iter().filter(in_scope) {
                changed |= own.insert(generic);
            }
            let own = all.dropped.get_mut(id).unwrap();
            for generic in new.drops.into_iter().filter(in_scope) {
                changed |= own.insert(generic);
            }
        }
        changed
    } {}
    all
}

/// The generics a definition was found to need
#[derive(Default)]
struct Requirements {
    infos: Vec<u32>,
    drops: Vec<u32>,
}

impl Requirements {
    /// The type info of a type is built from that of each generic in it
    fn require_info(&mut self, program: &Program, typ: &Type) {
        for_each_generic(&program.types, typ, false, &mut |generic| self.infos.push(generic));
    }
}

impl Needed {
    /// Adds what dropping a value of the type needs to `new`
    fn require_drop(&self, program: &Program, glue: &DropGlue, typ: &Type, new: &mut Requirements) {
        if let TypeKind::Generic(generic) = typ.kind() {
            new.infos.push(generic.0);
            new.drops.push(generic.0);
            return;
        }
        if !typ.contains_generics() || !needs_drop(&program.types, typ) {
            return;
        }
        let Some((target, generics)) = glue.resolve(&program.types, typ) else { return };
        for generic in self.needed.get(&target).into_iter().flatten() {
            new.require_info(program, &generics[*generic as usize]);
        }
        for generic in self.dropped.get(&target).into_iter().flatten() {
            self.require_drop(program, glue, &generics[*generic as usize], new);
        }
    }
}

/// A global is computed if it is generic, does more than build a constant, or reads a computed global
fn computed_globals(
    facts: &FxHashMap<DefinitionId, Facts>, kinds: &FxHashMap<DefinitionId, Kind>,
    needed: &FxHashMap<DefinitionId, FxHashSet<u32>>,
) -> FxHashSet<DefinitionId> {
    propagate(facts, |id, facts, computed| {
        kinds[id] == Kind::Global
            && (facts.runtime_work || !needed[id].is_empty() || facts.globals.iter().any(|g| computed.contains(g)))
    })
}

/// A definition uses ids if it reads them itself or references anything which does, since ids are
/// passed along in function values and to callees
fn propagate_uses_ids(facts: &FxHashMap<DefinitionId, Facts>) -> FxHashSet<DefinitionId> {
    propagate(facts, |_, facts, uses_ids| {
        !facts.function_values.is_empty() || facts.references.iter().any(|(callee, _)| uses_ids.contains(callee))
    })
}

/// The smallest set holding each definition `holds` accepts given the set so far
fn propagate(
    facts: &FxHashMap<DefinitionId, Facts>, holds: impl Fn(&DefinitionId, &Facts, &FxHashSet<DefinitionId>) -> bool,
) -> FxHashSet<DefinitionId> {
    let mut set = FxHashSet::default();
    while {
        let mut changed = false;
        for (id, facts) in facts {
            if !set.contains(id) && holds(id, facts, &set) {
                changed |= set.insert(*id);
            }
        }
        changed
    } {}
    set
}
