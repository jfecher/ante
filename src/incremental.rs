use std::{
    cell::Cell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use inc_complete::{
    DebugWithDb, Storage,
    accumulate::{Accumulated, Accumulator},
    define_input, define_intermediate,
    storage::{HashMapStorage, SingletonStorage},
};
use serde::{Deserialize, Serialize};

use crate::{
    definition_collection::{
        self,
        visible_implicits::{
            CoherentImplMap, ImplicitKey, Implicits, TypeKey, coherent_impls_impl, drop_impl_impl, implicit_key_impl,
            visible_implicits_impl,
        },
    },
    diagnostics::{Diagnostic, Location, check_all, check_file},
    find_files::CrateGraph,
    lazy_storage::LazyStorage,
    name_resolution::{
        self, ResolutionResult,
        namespace::{CrateId, SourceFileId},
    },
    parser::{
        self, ParseResult,
        context::TopLevelContext,
        cst::{Name, TopLevelItem},
        desugar_context::DesugarContext,
        get_item,
        ids::{TopLevelId, TopLevelName},
    },
    paths::capitalize_string,
    shared_arc::Shared,
    type_inference::{
        self, TypeCheckSCCResult,
        dependency_graph::{SCC, TypeCheckDependencyGraphResult, TypeCheckResult},
    },
};

/// A wrapper over inc-complete's database with our specific storage type to hold
/// all the results of our incremental computations. See docs on `Storage` for a
/// list of all the computations we cache in this way.
pub type Db = inc_complete::Db<DbStorage>;

/// Although we have a `Db` object in `main`, each incremental computation
/// only has access to a `DbHandle` which still allows them to retrieve other
/// queries but prevents them from updating inputs since that would break
/// incremental computation. These two types are specific to inc-complete but
/// any reasonable library should either prevent updating inputs while incremental
/// computations are running or cancel the running computations.
pub type DbHandle<'db> = inc_complete::DbHandle<'db, DbStorage>;

/// Here we define which functions we want to cache (through wrapper structs defined below)
/// as well as what storage we want to use for each. `LazyStorage` is a good default since
/// it only decodes what is used of a metadata file. See where each type is defined
/// for more, including which function it actually maps to (e.g. `Parse` maps to `parser::parse_impl`).
/// Generally speaking, each type here maps to a function ending with `_impl`, so when you
/// see that suffix elsewhere you know that function is incremental and is meant to be called
/// through the `Compiler` object.
#[derive(Default, Serialize, Deserialize, Storage)]
pub struct DbStorage {
    files: HashMapStorage<SourceFileId>,
    submodules: LazyStorage<Submodules>,
    crate_graph: SingletonStorage<GetCrateGraph>,
    crates: LazyStorage<GetCrate>,
    crate_names: HashMapStorage<CrateNamed>,
    local_dependencies: SingletonStorage<LocalDependencies>,
    ptr_size: SingletonStorage<TargetPointerSize>,
    overflow_checks: SingletonStorage<OverflowChecks>,

    parse_results: LazyStorage<Parse>,
    visible_definitions: LazyStorage<VisibleDefinitions>,
    visible_types: LazyStorage<VisibleTypes>,
    visible_variants: LazyStorage<VisibleVariants>,
    visible_implicits: LazyStorage<VisibleImplicits>,
    implicit_keys: LazyStorage<GetImplicitKey>,
    coherent_impls: LazyStorage<CoherentImpls>,
    drop_impls: LazyStorage<DropImpl>,
    all_definitions: LazyStorage<AllDefinitions>,
    all_types: LazyStorage<AllTypes>,
    local_exported_definitions: LazyStorage<LocalExportedDefinitions>,
    local_exported_types: LazyStorage<LocalExportedTypes>,
    exported_definitions: LazyStorage<ExportedDefinitions>,
    exported_types: LazyStorage<ExportedTypes>,
    validate_exports: HashMapStorage<ValidateExports>,
    get_imports: LazyStorage<GetImports>,
    resolves: LazyStorage<Resolve>,
    top_level_items_desugared: LazyStorage<GetItem>,
    top_level_items: LazyStorage<GetItemRaw>,
    implicit_items: HashMapStorage<IsImplicitItem>,
    get_types: LazyStorage<GetType>,
    type_check_sccs: LazyStorage<TypeCheckSCC>,
    type_checks: LazyStorage<TypeCheck>,
    type_dependency_graph: LazyStorage<TypeCheckDependencyGraph>,
    get_type_check_sccs: LazyStorage<GetTypeCheckSCC>,
    check_imports: HashMapStorage<CheckImports>,
    check_files: HashMapStorage<CheckFile>,
    all_diagnostics: SingletonStorage<CheckAll>,

    // Skipped to save space in the .inc file
    #[serde(skip)]
    get_type_bodies: HashMapStorage<GetTypeBody>,

    #[inc_complete(accumulate)]
    diagnostics: Accumulator<Diagnostic>,
    diagnostics_storage: LazyStorage<Accumulated<Diagnostic>>,
}

std::thread_local! {
    // This is a helper to show us how many queries deep we are for our print outs
    static QUERY_NESTING: Cell<usize> = const { Cell::new(0) };
}

/// Set once [enter_query] has been called
static QUERY_RAN: AtomicBool = AtomicBool::new(false);

pub fn query_ran() -> bool {
    QUERY_RAN.load(Ordering::Relaxed)
}

pub fn enter_query() {
    QUERY_RAN.store(true, Ordering::Relaxed);
    QUERY_NESTING.with(|cell| {
        cell.set(cell.get() + 1);
    });
}

pub fn exit_query() {
    QUERY_NESTING.with(|cell| {
        cell.set(cell.get() - 1);
    });
}

/// Controlled by the `--show-queries` Cli argument.
///
/// Normally a global that is separate from the query system and may change values between
/// runs would break the query system, but in this case that is what we want since we don't
/// want this value to change what is cached, and this shouldn't affect the resulting compiled code.
static TRACE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable or disable the query execution trace printed by `println` below.
/// This should be called once at startup, before any incremental computations run.
pub fn set_trace_enabled(enabled: bool) {
    TRACE_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn println(msg: std::fmt::Arguments) {
    if !TRACE_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    let level = QUERY_NESTING.with(|cell| cell.get());
    let spaces = "  ".repeat(level);

    // Thread ids are usually in the form `ThreadId(X)` or `ThreadId(XX)`.
    // Add some padding to keep output aligned for both cases.
    println!("{:02?}: {spaces}- {msg}", std::thread::current().id());
}

#[derive(PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceFile {
    pub path: Arc<PathBuf>,
    pub contents: String,
    pub submodules: BTreeMap<String, ModuleFile>,
}

/// The module a module path refers to. Since the first letter of a file name is case-insensitive,
/// a crate with both `foo.an` and `Foo.an` has two files for the module `Foo`. This is only an
/// error if that module is used.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModuleFile {
    Unique(SourceFileId),
    /// Each file sharing this module path, relative to the crate's `src` directory
    Ambiguous(Vec<Arc<PathBuf>>),
}

/// The files which may be a module, keyed by their paths relative to the crate's `src` directory
pub type ModuleCandidates = BTreeMap<Arc<PathBuf>, SourceFileId>;

impl ModuleFile {
    /// Resolve a module's candidate files. Multiple paths sharing one id are still the same
    /// module, e.g. a directory `foo/` extending the file `Foo.an`.
    pub fn from_candidates(candidates: &ModuleCandidates) -> ModuleFile {
        let mut ids = candidates.values();
        let first = *ids.next().expect("a module has at least one candidate file");
        if ids.all(|id| *id == first) {
            ModuleFile::Unique(first)
        } else {
            ModuleFile::Ambiguous(candidates.keys().cloned().collect())
        }
    }

    /// The module's file, or `None` if the module is ambiguous
    pub fn unique(&self) -> Option<SourceFileId> {
        match self {
            ModuleFile::Unique(id) => Some(*id),
            ModuleFile::Ambiguous(_) => None,
        }
    }
}

impl SourceFile {
    pub fn new(path: Arc<PathBuf>, contents: String) -> SourceFile {
        SourceFile { path, contents, submodules: BTreeMap::new() }
    }
}

// SourceFileIds along with CrateIds are the main inputs to the compiler.
// SourceFileIds map to a FileData which contains, among other things, the full
// source text of the file.
define_input!(100, SourceFileId -> Arc<SourceFile>, DbStorage);

/// The submodules of a given file module
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submodules(pub SourceFileId);
define_intermediate!(150, Submodules -> Arc<BTreeMap<String, ModuleFile>>, DbStorage, |context, db| {
    enter_query();
    println(format_args!("Getting submodules of {:?}", context.0));
    let submodules = Arc::new(context.0.get(db).submodules.clone());
    exit_query();
    submodules
});

/// The size of a pointer for the target machine in bytes.
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub struct TargetPointerSize;
define_input!(101, TargetPointerSize -> u32, DbStorage);

/// Whether integer arithmetic traps on overflow. When false it wraps.
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub struct OverflowChecks;
define_input!(102, OverflowChecks -> bool, DbStorage);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crate {
    pub name: String,

    /// Path to the folder containing this crates's files
    pub path: PathBuf,

    /// Direct dependencies of this crate
    pub dependencies: Vec<CrateId>,

    /// All source files within this crate. This excludes any files
    /// owned by dependencies.
    ///
    /// The path buf these are keyed on does not include the `src` directory.
    /// For example, a module `MyCrate.Foo.Bar` could correspond to the path `foo/bar.an`.
    source_files: BTreeMap<Arc<PathBuf>, SourceFileId>,

    /// The entries of `source_files` grouped by their capitalized module path.
    /// E.g. `foo/bar.an` and `Foo/bar.an` are both under `Foo/Bar.an`.
    modules: BTreeMap<PathBuf, ModuleCandidates>,

    /// Native libraries to link against, from this crate's `ante.toml` `link-lib` field.
    pub link_libs: Vec<String>,

    /// Native library search paths, from this crate's `ante.toml` `link-search` field.
    pub link_search_paths: Vec<String>,
}

impl Crate {
    pub fn new(name: String, path: PathBuf) -> Crate {
        Crate {
            name: capitalize_string(&name),
            path,
            dependencies: Vec::new(),
            source_files: BTreeMap::new(),
            modules: BTreeMap::new(),
            link_libs: Vec::new(),
            link_search_paths: Vec::new(),
        }
    }

    /// Add a source file to this crate given its path relative to the crate's `src` directory
    pub fn insert_source_file(&mut self, path: Arc<PathBuf>, id: SourceFileId) {
        let module_path = crate::paths::module_path(&path);
        self.modules.entry(module_path).or_default().insert(path.clone(), id);
        self.source_files.insert(path, id);
    }

    /// Find the module with the given module path, e.g. `Foo/Bar.an` for the file module `Foo.Bar`
    /// or `Foo/Bar` for a directory module.
    pub fn module(&self, module_path: &Path) -> Option<ModuleFile> {
        Some(ModuleFile::from_candidates(self.modules.get(module_path)?))
    }

    /// Find the file module `Foo/Bar.an` given `Foo/Bar`, falling back to the directory module `Foo/Bar`
    pub fn file_or_directory_module(&self, module_path: &Path) -> Option<ModuleFile> {
        self.module(&module_path.with_extension("an")).or_else(|| self.module(module_path))
    }

    /// All source files within this crate, keyed by their path relative to the crate's `src` directory
    pub fn source_files(&self) -> &BTreeMap<Arc<PathBuf>, SourceFileId> {
        &self.source_files
    }

    /// Each module that can be imported without ambiguity, along with its module path
    pub fn importable_modules(&self) -> impl Iterator<Item = (&Path, SourceFileId)> {
        self.modules.iter().filter_map(|(module_path, files)| {
            Some((module_path.as_path(), ModuleFile::from_candidates(files).unique()?))
        })
    }

    /// The module path to import the given source file with, e.g. `Foo/Bar.an` for `foo/bar.an`.
    /// Returns `None` if that module path is ambiguous since importing it would be an error.
    pub fn importable_module_path(&self, file_path: &Path) -> Option<PathBuf> {
        let module_path = crate::paths::module_path(file_path);
        self.module(&module_path)?.unique().map(|_| module_path)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetCrateGraph;

// SourceFileIds along with CrateIds are the main inputs to the compiler.
// A CrateId maps to a Crate which is used for organizing dependencies.
define_input!(200, GetCrateGraph -> Arc<CrateGraph>, DbStorage);

/// A single crate, so that queries on it are not re-run when another crate changes
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetCrate(pub CrateId);
define_intermediate!(210, GetCrate -> Option<Arc<Crate>>, DbStorage, |context, db| {
    GetCrateGraph.get(db).get(&context.0).cloned().map(Arc::new)
});

/// The crate with the given name, if any
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateNamed(pub String);
define_intermediate!(220, CrateNamed -> Option<CrateId>, DbStorage, |context, db| {
    let crates = GetCrateGraph.get(db);
    crates.iter().find(|(_, crate_)| crate_.name == context.0).map(|(id, _)| *id)
});

/// The name and id of each direct dependency of the local crate
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub struct LocalDependencies;
define_intermediate!(230, LocalDependencies -> Arc<Vec<(String, CrateId)>>, DbStorage, |_, db| {
    let crates = GetCrateGraph.get(db);
    let dependencies = crates.get(&CrateId::LOCAL).map(|local| local.dependencies.as_slice()).unwrap_or_default();
    Arc::new(dependencies.iter().filter_map(|id| Some((crates.get(id)?.name.clone(), *id))).collect())
});

/// The crate with the given name, if any
pub fn crate_named<Db>(db: &Db, name: &str) -> Option<Arc<Crate>>
where
    Db: inc_complete::DbGet<CrateNamed> + inc_complete::DbGet<GetCrate>,
{
    GetCrate(CrateNamed(name.to_owned()).get(db)?).get(db)
}

///////////////////////////////////////////////////////////////////////////////////////////////////
/// For each file name, we cache the parse result of that file. This includes not only
/// the `Ast`, but also parse errors and some metadata tracked by the parser. Note that the
/// `ParserResult` is rather large. Checking if this has changed on each parse can be expensive.
/// If we were more concerned about this, we may want to tell inc-complete to not check it changed
/// at all, and simply assume it has since it is likely to if the input SourceFile was modified to
/// begin with (since Parse is incremental we only re-run if the input source file changed). Note
/// that because we have a `GetItem` step later to check if individual items have
/// changed, we won't re-check everything in a file even if we assume the Ast as a whole always
/// changes.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parse(pub SourceFileId);
define_intermediate!(400, assume_changed Parse -> Arc<ParseResult>, DbStorage, parser::parse_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Collect all the visible definitions within a file. These are the definitions that can be
/// referred to in any expression in the file.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleDefinitions(pub SourceFileId);
define_intermediate!(500, VisibleDefinitions -> Arc<VisibleDefinitionsResult>, DbStorage, definition_collection::visible_definitions_impl);

#[derive(Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleDefinitionsResult {
    pub definitions: Definitions,
    pub type_members: BTreeMap<TopLevelId, Definitions>,
    pub imported_modules: BTreeMap<Name, SourceFileId>,
}

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Returns any global types visible to the given item in the context.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleTypes(pub SourceFileId);
define_intermediate!(600, VisibleTypes -> Arc<TypeDefinitions>, DbStorage, definition_collection::visible_types_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Maps each variant name visible in a file to its variant, or `None` if several share the name.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleVariants(pub SourceFileId);
define_intermediate!(650, VisibleVariants -> Arc<BTreeMap<Name, Option<TopLevelName>>>, DbStorage, definition_collection::visible_variants_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Returns any global implicits visible to the given item in the context.
/// This will always be a subset of all VisibleDefinitions to the same item.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleImplicits(pub SourceFileId);
define_intermediate!(700, VisibleImplicits -> Arc<Implicits>, DbStorage, visible_implicits_impl);

/// The [ImplicitKey] a top-level implicit is registered under. This is the same in every file
/// the implicit is visible in, so it only needs to be computed once.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetImplicitKey(pub TopLevelName);
define_intermediate!(710, GetImplicitKey -> ImplicitKey, DbStorage, implicit_key_impl);

/// Each impl of a `#coherent` trait defined in a file, whether or not it is exported
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoherentImpls(pub SourceFileId);
define_intermediate!(720, CoherentImpls -> Arc<CoherentImplMap>, DbStorage, coherent_impls_impl);

/// The impl of the Prelude's `Drop` written for the type with this head, if there is one
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropImpl(pub TypeKey);
define_intermediate!(730, DropImpl -> Option<TopLevelName>, DbStorage, drop_impl_impl);

/// We iterate over collected definitions within `visible_definitions_impl`. Since
/// collecting these can error, we need a stable iteration order, otherwise the order
/// we issue errors would be nondeterministic. This is why we use a BTreeMap over a
/// HashMap, since hashmap iteration in rust has a nondeterministic ordering.
///
/// Each definition maps a string name to the top-level item that name originates from,
/// as well as the local id of that name within the top-level item. This NameId is important
/// to distinguish multiple names defined by the same top-level item. For example, `a, b = 1, 2`
/// defines both `a` and `b`. Similarly, an ability may define multiple methods, etc.
pub type Definitions = BTreeMap<Name, TopLevelName>;

/// Maps type names to their TopLevelName.
pub type TypeDefinitions = BTreeMap<Name, TopLevelName>;

/// A map from each top-level type or trait in a file to its variants or members.
/// A type without any may not be in the map.
pub type TypeMembers = BTreeMap<TopLevelId, Definitions>;

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Collect all definitions in a file (unfiltered by export list). This is used so a file can
/// see all of its own definitions internally regardless of what it exports.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllDefinitions(pub SourceFileId);
define_intermediate!(790, AllDefinitions -> Arc<VisibleDefinitionsResult>, DbStorage, definition_collection::all_definitions_impl);

/// Collect all type definitions in a file (unfiltered by export list).
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllTypes(pub SourceFileId);
define_intermediate!(890, AllTypes -> Arc<TypeDefinitions>, DbStorage, definition_collection::all_types_impl);

/// Collect the definitions a file both defines and exports. This never looks at the file's
/// imports, so modules importing each other can each ask what the other exports.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalExportedDefinitions(pub SourceFileId);
define_intermediate!(795, LocalExportedDefinitions -> Arc<VisibleDefinitionsResult>, DbStorage, definition_collection::local_exported_definitions_impl);

/// Collect the type definitions a file both defines and exports.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalExportedTypes(pub SourceFileId);
define_intermediate!(895, LocalExportedTypes -> Arc<TypeDefinitions>, DbStorage, definition_collection::local_exported_types_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Collect the definitions a file exports, which are those marked `#pub` and those in its export
/// list. Other modules depend on this when importing.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedDefinitions(pub SourceFileId);
define_intermediate!(800, ExportedDefinitions -> Arc<VisibleDefinitionsResult>, DbStorage, definition_collection::exported_definitions_impl);

/// Collect the type definitions a file exports, which are those marked `#pub` and those in its export list.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedTypes(pub SourceFileId);
define_intermediate!(900, ExportedTypes -> Arc<TypeDefinitions>, DbStorage, definition_collection::exported_types_impl);

/// Validate that every item listed in this file's `export` statement is actually defined
/// (or imported) in this file. Emits `ExportedItemNotFound` diagnostics; returns nothing.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateExports(pub SourceFileId);
define_intermediate!(950, ValidateExports -> (), DbStorage, definition_collection::validate_exports_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Retrieves the imports used by a file. This step is the first done by the compiler to collect
/// all the files used by the program. It is important this step is separate because the compiler
/// needs this to check if any inputs (source files) have changed. If they have, it needs to
/// perform some IO and call `set_soure_file` which need to be done outside of any incremental
/// compilations. So we provide this top-level utility to collect these then return without doing
/// anything else.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetImports(pub SourceFileId);
define_intermediate!(1000, GetImports -> Vec<(Arc<PathBuf>, Location)>, DbStorage, definition_collection::get_imports_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Resolves a single top-level item. Note that since the granularity of this is per-item
/// this means we cache the results of this for every top-level item separately. This kind of
/// granularity helps us repeat as little work as possible but does come with the tradeoff of
/// requiring we query the `Compiler` cache more often. In a real compiler we may want to do
/// performance testing to determine if this tradeoff is worth it. An alternative to hit the cache
/// less often would resolving entire files at a time instead. In general, less granularity is
/// better for faster operations like resolution or type checking, and more granularity may be
/// better for slower operations like backend codegen. Nevertheless, this relatively fast pass is
/// defined in this granular way to provide an example of how you would do so. Plus, it is cool
/// to look at the output after changing something and see only exactly that one definition is
/// re-resolved!
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolve(pub TopLevelId);
define_intermediate!(1100, Resolve -> Arc<ResolutionResult>, DbStorage, name_resolution::resolve_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// To go from queries which resolve entire files like `Parse` to queries that resolve only a
/// single top-level item like `Resolve` we need a way to split a large `Ast` result into smaller items,
/// in this case individual top-level items. This being cached means we check if the resulting
/// `TopLevelItem` has changed, and if not, we don't need to re-run any computations that
/// depend on that item.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetItemRaw(pub TopLevelId);

/// A top-level item and its context, sharing both with the [Parse] result when serialized
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawItem(pub Shared<TopLevelItem>, pub Shared<TopLevelContext>);

// This one is quick and simple, let's just define it here.
define_intermediate!(1200, GetItemRaw -> RawItem, DbStorage, |context, db| {
    enter_query();
    println(format_args!("Getting raw item {:?} out of its parse tree", context.0));

    let target_id = &context.0;
    let ast = Parse(context.0.source_file).get(db);

    for item in ast.cst.top_level_items.iter() {
        if item.id == *target_id {
            let ctx = ast.top_level_data[target_id].clone();
            exit_query();
            return RawItem(item.clone(), ctx);
        }
    }

    // Note that panics are not cached (so avoid `catch_unwind` within incremental computations!)
    unreachable!("No TopLevelItem for id {target_id:?}")
});

/// True if the given item is an `impl` or `implicit`.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsImplicitItem(pub TopLevelId);
define_intermediate!(1250, IsImplicitItem -> bool, DbStorage, |context, db| {
    let RawItem(item, _) = GetItemRaw(context.0).get(db);
    item.kind.is_implicit()
});

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Retrieves a top-level item from `GetItem` and perform desugaring on it with only information
/// from parsing.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetItem(pub TopLevelId);
define_intermediate!(1300, GetItem -> (Shared<TopLevelItem>, Shared<DesugarContext>), DbStorage, get_item::get_item_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Retrieves the type of a top-level item. Like `Resolve`, this is done per-item.
/// `GetType` interacts with type-inference: if a variable's type is specified then we know the
/// type from only parsing the file (and `GetItem` to find the item in question). If
/// the variable's type is inferred however, we need to  call `TypeCheck` to get the type which
/// will in turn depend on not just the types of any names used in any expressions but also the
/// name resolution results of those names.
#[derive(Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetType(pub TopLevelName);
define_intermediate!(1400, GetType -> type_inference::types::Type, DbStorage, type_inference::get_type_impl);

impl DebugWithDb<DbStorage> for GetType {
    fn fmt_with_db(&self, db: &inc_complete::Db<DbStorage>, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let RawItem(_, ctx) = GetItemRaw(self.0.top_level_item).get(db);
        write!(f, "GetType(`{}`)", ctx.names[self.0.local_name_id])
    }
}

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Type check the contents of one or more top-level items. This isn't always necessary just to get
/// the type of a top-level item but for compiling we also want to ensure the contents of all
/// expresions are free from type errors. The "SCC" in the name refers to a strongly-connected
/// component specifically in regard to the type inference dependency graph which only includes
/// edges leading to definitions without type annotations. A cycle in the graph represents mutually
/// recursive definitions without type annotations, which must be inferred and generalized in one
/// group. Hence the rare case where `TypeCheckSCC` may be given more than one `TopLevelId`.
#[derive(Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeCheckSCC(pub SCC);
define_intermediate!(1500, assume_changed TypeCheckSCC -> Arc<TypeCheckSCCResult>, DbStorage, type_inference::type_check_impl);

impl DebugWithDb<DbStorage> for TypeCheckSCC {
    fn fmt_with_db(&self, db: &inc_complete::Db<DbStorage>, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "TypeCheckSCC(")?;

        for (i, item) in self.0.iter().enumerate() {
            if i != 0 {
                write!(f, ", ")?;
            }
            let RawItem(item, ctx) = GetItemRaw(*item).get(db);
            write!(f, "`{}`", item.kind.name().to_string(ctx.as_ref()))?;
        }
        write!(f, ")")
    }
}

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Type checks a given TopLevelId. Internally defers to GetTypeCheckSCC and TypeCheckSCC to
/// correctly handle the order of type inference.
#[derive(Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeCheck(pub TopLevelId);
define_intermediate!(1600, assume_changed TypeCheck -> Arc<TypeCheckResult>, DbStorage, type_inference::dependency_graph::type_check_impl);

impl DebugWithDb<DbStorage> for TypeCheck {
    fn fmt_with_db(&self, db: &inc_complete::Db<DbStorage>, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let RawItem(item, ctx) = GetItemRaw(self.0).get(db);
        write!(f, "TypeCheck(`{}`)", item.kind.name().to_string(ctx.as_ref()))
    }
}

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Type checks a given TopLevelId by constructing a dependency graph used to determine the order
/// of type inference and deferring to TypeCheckSCC. This is somewhat different from a general
/// dependency graph in that the only dependencies we consider are those which require type
/// inference beforehand. Dependent definitions which are already annotated can be checked in any order.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeCheckDependencyGraph(pub CrateId);
define_intermediate!(1700, assume_changed TypeCheckDependencyGraph -> Arc<TypeCheckDependencyGraphResult>, DbStorage, type_inference::dependency_graph::get_type_check_graph_impl);

/// Retrieve the SCC this item is a part of.
/// This is used to cut the TypeCheckDependencyGraph into smaller chunks so that type checking
/// items doesn't depend on the entire graph directly. This avoids re-running the type checking of
/// each item when an unrelated part of the graph is changed.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetTypeCheckSCC(pub TopLevelId);
define_intermediate!(1800, GetTypeCheckSCC -> SCC, DbStorage, type_inference::dependency_graph::get_type_check_scc_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Warns about each import in a file that nothing in the file uses. Runs after type checking the
/// file's items since that decides which impls they use.
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckImports(pub SourceFileId);
define_intermediate!(1850, CheckImports -> (), DbStorage, definition_collection::unused_imports::check_imports_impl);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Runs every check which reports diagnostics for one file
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFile(pub SourceFileId);
define_intermediate!(1875, CheckFile -> (), DbStorage, check_file);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// Checks the entire program and returns any diagnostics found from all crates
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckAll;
define_intermediate!(1900, CheckAll -> (), DbStorage, check_all);

///////////////////////////////////////////////////////////////////////////////////////////////////
/// The body of a type once its generics are substituted with the given types
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct GetTypeBody(pub TopLevelName, pub Option<Vec<type_inference::types::Type>>);
define_intermediate!(2000, GetTypeBody -> Arc<type_inference::TypeBody>, DbStorage, |context, db| {
    Arc::new(context.0.type_body(context.1.as_deref(), db))
});
