use std::{collections::BTreeMap, sync::Arc};

use petgraph::graph::DiGraph;
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    incremental::{
        self, DbHandle, ExportedDefinitions, GetCrate, GetItem, GetTypeCheckSCC, Parse, Resolve, TypeCheck,
        TypeCheckDependencyGraph, TypeCheckSCC,
    },
    iterator_extensions::mapvec,
    name_resolution::namespace::{CrateId, SourceFileId},
    parser::{
        cst::{Name, TopLevelItemKind},
        ids::{NameId, TopLevelId},
    },
    shared_arc::Shared,
    type_inference::{
        IndividualTypeCheckResult, TypeMaps,
        fresh_expr::ExtendedTopLevelContext,
        get_type::try_get_generalized_type,
        types::{Type, TypeBindings},
    },
};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct TypeCheckDependencyGraphResult {
    /// Maps each top-level id to the index of its SCC in the outer `sccs` Vec.
    id_to_scc: BTreeMap<TopLevelId, u32>,

    /// TODO: Explore using small vecs for the inner Vec with a size of 1.
    /// The majority of all SCCs should be a single item
    sccs: Vec<SCC>,
}

pub type SCC = Arc<Vec<TopLevelId>>;

// DependencyGraph
//   |
//   V
// GetSCC
//   |
//   V
// TypeCheck <-> TypeCheckSCC

/// Build one crate's type inference dependency graph and find its SCCs. A cycle never spans crates.
pub fn get_type_check_graph_impl(
    context: &TypeCheckDependencyGraph, db: &DbHandle,
) -> Arc<TypeCheckDependencyGraphResult> {
    incremental::enter_query();
    incremental::println(format_args!("Building the type-check dependency graph of {:?}", context.0));
    let crate_id = context.0;
    let files = crate_source_files(crate_id, db);

    let mut graph = DiGraph::new();
    let mut item_to_index = FxHashMap::default();
    let mut index_to_item = FxHashMap::default();

    let mut add_node = |graph: &mut DiGraph<_, _>, item| {
        if let Some(index) = item_to_index.get(&item) {
            *index
        } else {
            let index = graph.add_node(());
            item_to_index.insert(item, index);
            index_to_item.insert(index, item);
            index
        }
    };

    let mut queue = get_all_top_level_ids(&files, db);
    let mut visited = FxHashSet::default();

    let lacks_known_type_map: FxHashMap<TopLevelId, bool> = queue
        .par_iter()
        .map(|item| {
            // Warm the cache for the loop below
            Resolve(*item).get(db);
            (*item, item_lacks_known_type(*item, db))
        })
        .collect();

    let lacks_known_type = |item: TopLevelId| lacks_known_type_map[&item];

    // Callees resolved by their first argument's type may refer to any exported definition
    // of the same name. Only those lacking a known type need an edge.
    let mut untyped_exports: FxHashMap<Name, Vec<TopLevelId>> = FxHashMap::default();
    for file in &files {
        let exported = ExportedDefinitions(*file).get(db);
        for (name, id) in &exported.definitions {
            if lacks_known_type_map.get(&id.top_level_item).copied().unwrap_or(false) {
                untyped_exports.entry(name.clone()).or_default().push(id.top_level_item);
            }
        }
    }

    while let Some(item) = queue.pop() {
        if !visited.insert(item) {
            continue;
        }

        let resolution = Resolve(item).get(db);
        let item_index = add_node(&mut graph, item);

        for &dependency_id in &resolution.referenced_items {
            if dependency_id.source_file.crate_id == crate_id && lacks_known_type(dependency_id) {
                let dependency_index = add_node(&mut graph, dependency_id);
                graph.update_edge(item_index, dependency_index, ());
            }
        }

        for name in &resolution.argument_resolved_names {
            for &dependency_id in untyped_exports.get(name).into_iter().flatten() {
                let dependency_index = add_node(&mut graph, dependency_id);
                graph.update_edge(item_index, dependency_index, ());
            }
        }
    }

    // tarjan_scc returns SCCs in post_order, which is the order we want to analyze in.
    let sccs = petgraph::algo::tarjan_scc(&graph);
    let mut id_to_scc = BTreeMap::new();
    let order = mapvec(sccs.into_iter().enumerate(), |(scc_index, scc)| {
        let mut scc = mapvec(scc, |index| {
            let item = index_to_item[&index];
            id_to_scc.insert(item, scc_index as u32);
            item
        });
        scc.sort_unstable();
        Arc::new(scc)
    });

    incremental::exit_query();
    Arc::new(TypeCheckDependencyGraphResult { sccs: order, id_to_scc })
}

fn crate_source_files(crate_id: CrateId, db: &DbHandle) -> Vec<SourceFileId> {
    GetCrate(crate_id).get(db).map(|crate_| crate_.source_files().values().copied().collect()).unwrap_or_default()
}

/// Retrieves all top-level ids in the given files
fn get_all_top_level_ids(files: &[SourceFileId], db: &DbHandle) -> Vec<TopLevelId> {
    let parses: Vec<_> = files.par_iter().map(|file| Parse(*file).get(db)).collect();
    parses.iter().flat_map(|parse| parse.top_level_data.keys().copied()).collect()
}

/// If the dependency in question lacks a known type it means we must infer its
/// type before we infer the type of the item that refers to it. These edges
/// are used to build a dependency tree for type inference where cycles represent
/// mutually recursive functions without type annotations.
fn item_lacks_known_type(dependency_id: TopLevelId, db: &DbHandle) -> bool {
    let (item, context) = GetItem(dependency_id).get(db);

    // Only Definitions matter here but the full match is written in case more
    // TopLevelItemKinds are added in the future which do matter for this analysis.
    match &item.kind {
        TopLevelItemKind::Definition(definition) => {
            let resolve = Resolve(dependency_id).get(db);
            try_get_generalized_type(definition, &context, &resolve, db).is_none()
        },
        TopLevelItemKind::TypeDefinition(_) => false,
        TopLevelItemKind::TraitDefinition(_) | TopLevelItemKind::EffectDefinition(_) => false,
        TopLevelItemKind::TraitImpl(_) => false,
        // Comptime items shouldn't be possible to be referred to in this way
        TopLevelItemKind::Comptime(_) => false,
    }
}

pub fn get_type_check_scc_impl(context: &GetTypeCheckSCC, db: &DbHandle) -> SCC {
    incremental::enter_query();
    incremental::println(format_args!("Getting the type-check SCC of {:?}", context.0));

    let graph = TypeCheckDependencyGraph(context.0.source_file.crate_id).get(db);

    let result = match graph.id_to_scc.get(&context.0) {
        Some(index) => graph.sccs[*index as usize].clone(),
        None => Arc::new(vec![context.0]),
    };

    incremental::exit_query();
    result
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeCheckResult {
    pub result: Shared<IndividualTypeCheckResult>,
    pub bindings: Shared<TypeBindings>,
}

pub fn type_check_impl(context: &TypeCheck, db: &DbHandle) -> Arc<TypeCheckResult> {
    incremental::enter_query();
    incremental::println(format_args!("Type checking {:?}", context.0));

    let scc = GetTypeCheckSCC(context.0).get(db);
    let result = TypeCheckSCC(scc).get(db);

    let item_result = result.items.get(&context.0).cloned().unwrap_or_else(|| {
        // This item has no top-level names (e.g. it failed to parse). Return an empty result
        // so that callers can continue without panicking.
        let (_, item_context) = GetItem(context.0).get(db);
        Shared::new(IndividualTypeCheckResult {
            maps: TypeMaps::default(),
            generalized: FxHashMap::default(),
            context: ExtendedTopLevelContext::new(item_context),
        })
    });

    incremental::exit_query();
    Arc::new(TypeCheckResult { result: item_result, bindings: result.bindings.clone() })
}

impl TypeCheckResult {
    /// Retrieves the given generalized type of the given name, fully resolved.
    pub fn get_generalized(&self, name: NameId) -> Type {
        self.result.generalized[&name].follow_all(&self.bindings)
    }
}
