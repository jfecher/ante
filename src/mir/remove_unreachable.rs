//! A MIR pass that drops every definition not transitively reachable from an entry point.
use rustc_hash::FxHashSet;

use crate::mir::{Definition, DefinitionId, Mir, builder::ENTRY_POINT_NAME};

impl Mir {
    /// True if there is an entry point to find unreachable definitions from
    pub(crate) fn has_entry_point(&self) -> bool {
        self.definitions.values().any(is_entry_point)
    }

    pub(crate) fn remove_unreachable_functions(mut self) -> Self {
        let seeds: Vec<DefinitionId> =
            self.definitions.iter().filter(|(_, def)| is_entry_point(def)).map(|(id, _)| *id).collect();

        // No entry point found, leave the MIR alone
        if seeds.is_empty() {
            return self;
        }

        let reachable = reachable_from(&self, seeds);
        self.definitions.retain(|id, _| reachable.contains(id));
        self
    }
}

fn is_entry_point(definition: &Definition) -> bool {
    definition.name.as_str() == ENTRY_POINT_NAME
}

fn reachable_from(mir: &Mir, seeds: Vec<DefinitionId>) -> FxHashSet<DefinitionId> {
    let mut reachable = FxHashSet::default();
    let mut worklist = seeds;

    while let Some(id) = worklist.pop() {
        if !reachable.insert(id) {
            continue;
        }

        let Some(def) = mir.definitions.get(&id) else {
            continue;
        };

        def.for_each_referenced_definition(|called| {
            if mir.definitions.contains_key(&called) && !reachable.contains(&called) {
                worklist.push(called);
            }
        });
    }

    reachable
}
