//! Which definitions refer to each other, and which are never referred to at all
use petgraph::{algo::tarjan_scc, graph::DiGraph};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{Definition, DefinitionId, Expr, Prim, Program, Value, builder::ENTRY_POINT_NAME};

/// The cycles in the graph of definitions referring to each other
pub(crate) struct Cycles {
    /// The strongly connected component of each definition
    components: FxHashMap<DefinitionId, u32>,
    /// Whether each component is a cycle, which has multiple definitions or one referring to itself
    is_cycle: Vec<bool>,
}

impl Cycles {
    /// A caller already refers to each callee inlined into it, so inlining never creates a cycle.
    /// These remain valid as long as no new definitions are inlined.
    pub(crate) fn new(program: &Program) -> Self {
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
        let ids: Vec<DefinitionId> = program.definitions.keys().copied().collect();
        let indices: FxHashMap<DefinitionId, u32> =
            ids.iter().enumerate().map(|(index, id)| (*id, index as u32)).collect();
        let edges: Vec<Vec<u32>> = ids
            .par_iter()
            .map(|id| {
                let mut edges = Vec::new();
                program.definitions[id].for_each_referenced_definition(|other| edges.extend(indices.get(&other)));
                edges.sort_unstable();
                edges.dedup();
                edges
            })
            .collect();
        let mut graph = DiGraph::<(), ()>::new();
        ids.iter().for_each(|_| _ = graph.add_node(()));
        graph.extend_with_edges(
            edges.iter().enumerate().flat_map(|(from, edges)| edges.iter().map(move |to| (from as u32, *to))),
        );
        let mut components = FxHashMap::default();
        let mut is_cycle = Vec::new();
        for (component, members) in tarjan_scc(&graph).into_iter().enumerate() {
            let node = members[0];
            is_cycle.push(members.len() > 1 || graph.contains_edge(node, node));
            components.extend(members.into_iter().map(|member| (ids[member.index()], component as u32)));
        }
        Self { components, is_cycle }
    }

    /// True if a and b may refer to each other, directly or through other definitions
    pub(crate) fn same(&self, a: DefinitionId, b: DefinitionId) -> bool {
        matches!((self.components.get(&a), self.components.get(&b)), (Some(a), Some(b)) if a == b)
    }

    /// True if the definition may refer to itself, directly or through other definitions
    pub(crate) fn is_recursive(&self, id: DefinitionId) -> bool {
        self.components.get(&id).is_some_and(|component| self.is_cycle[*component as usize])
    }
}

impl Definition {
    /// Invokes f once for each use of another definition
    pub(crate) fn for_each_referenced_definition(&self, mut f: impl FnMut(DefinitionId)) {
        for expr in self.exprs.values() {
            expr.for_each_value(|value| {
                if let Value::Definition(id) = value {
                    f(*id);
                }
            });
            if let Expr::Let { value: Prim::Instantiate(id, _) | Prim::GlobalAddress(id), .. } = expr {
                f(*id);
            }
        }
    }
}

impl Program {
    /// Drops every definition which an entry point does not transitively refer to, if there is one
    pub(crate) fn remove_unreachable_definitions(&mut self) {
        let is_entry_point = |definition: &&Definition| definition.name.as_str() == ENTRY_POINT_NAME;
        let mut worklist: Vec<DefinitionId> =
            self.definitions.values().filter(is_entry_point).map(|definition| definition.id).collect();
        if worklist.is_empty() {
            return;
        }
        // Any type may come to be dropped once generics are lowered, so keep the drop of each until then
        worklist.extend(self.types.drop_definitions());
        let mut reachable = FxHashSet::default();
        while let Some(id) = worklist.pop() {
            if !reachable.insert(id) {
                continue;
            }
            let Some(definition) = self.definitions.get(&id) else { continue };
            definition.for_each_referenced_definition(|other| {
                if !reachable.contains(&other) {
                    worklist.push(other);
                }
            });
        }
        self.definitions.retain(|id, _| reachable.contains(id));
    }
}
