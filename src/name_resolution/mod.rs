use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use inc_complete::DbGet;
use namespace::{Namespace, SourceFileId};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

pub mod builtin;
pub mod namespace;

use crate::{
    diagnostics::{Diagnostic, Location, NameKind},
    incremental::{
        self, DbHandle, ExportedDefinitions, ExportedTypes, GetCrateGraph, GetItem, ModuleFile, Resolve, Submodules,
        VisibleDefinitions, VisibleDefinitionsResult, VisibleVariants,
    },
    iterator_extensions::mapvec,
    lexer::token::Token,
    name_resolution::{builtin::Builtin, namespace::CrateId},
    parser::{
        cst::{
            Comptime, Constructor, Definition, Expr, Generics, Handle, ItemName, Name, Path, Pattern, TopLevelItemKind,
            Type, TypeDefinition, TypeDefinitionBody, TypeKind,
        },
        desugar_context::DesugarContext,
        get_item::TraitDefinition,
        ids::{ExprId, NameId, PathId, PatternId, TopLevelId, TopLevelName},
    },
    project::SRC_FOLDER,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolutionResult {
    /// This resolution is for a single top level id so all expressions within are in the
    /// context of that id.
    pub path_origins: BTreeMap<PathId, Origin>,
    pub name_origins: BTreeMap<NameId, Origin>,

    /// Each other top-level item this item referenced. Used to build a dependency graph for type
    /// inference.
    pub referenced_items: BTreeSet<TopLevelId>,

    /// Each name defined by this top-level item that may be visible externally. This includes
    /// names that are directly visible such as `a, b` in `a, b = 1, 2` but also names that are
    /// visible in any namespace exported by this item, such as `Foo` and `Bar` in
    /// `type Union = | Foo | Bar` which are normally accessed via `Union.Foo` and `Union.Bar`.
    pub top_level_names: Vec<NameId>,

    /// True if this item constructs a trait outside of an impl, which is an error
    pub constructs_trait_outside_impl: bool,

    /// Names of each callee with [Origin::ArgumentResolution]. Used to build a dependency graph for
    /// type inference since the definitions these refer to are only known after type inference.
    pub argument_resolved_names: BTreeSet<Name>,

    /// Each local variable whose place is named by a `'x` in a type. Excludes parameters named
    /// this way in the item's own signature, where `'x` is a generic of the signature instead.
    pub local_place_roots: BTreeSet<NameId>,

    /// Each module imported into this item's file which qualifies a path in this item
    pub used_imported_modules: BTreeSet<Name>,
}

/// Which unresolved names may be deferred to type inference instead of erroring
#[derive(Copy, Clone, PartialEq, Eq)]
enum Deferral {
    None,
    /// Capitalized names become [Origin::TypeResolution]
    Constructor,
    /// As [Deferral::Constructor], and other names become [Origin::ArgumentResolution].
    /// Only for the callee of a call with an explicit argument.
    ConstructorOrCallee,
}

impl Deferral {
    fn constructor_if(allow: bool) -> Deferral {
        if allow { Deferral::Constructor } else { Deferral::None }
    }
}

struct Resolver<'local, 'inner> {
    item: TopLevelId,
    path_links: BTreeMap<PathId, Origin>,
    name_links: BTreeMap<NameId, Origin>,
    names_in_global_scope: Arc<VisibleDefinitionsResult>,
    names_in_local_scope: Vec<BTreeMap<Name, NameId>>,
    context: &'local DesugarContext,
    compiler: &'local DbHandle<'inner>,
    referenced_items: BTreeSet<TopLevelId>,
    top_level_names: Vec<NameId>,

    /// Local names that were referenced. Used to warn about unused local bindings.
    used_locals: BTreeSet<NameId>,

    /// Local bindings whose use we check for the unused warning. Excludes type variables and implicits
    checked_locals: BTreeSet<NameId>,

    /// Locals that are type variables, generics, or places rather than values
    type_variables: BTreeSet<NameId>,

    /// If this item is an impl, the constructor creating its value.
    impl_constructor: Option<ExprId>,

    /// See [ResolutionResult::constructs_trait_outside_impl]
    constructs_trait_outside_impl: bool,

    /// See [ResolutionResult::argument_resolved_names]
    argument_resolved_names: BTreeSet<Name>,

    /// See [ResolutionResult::local_place_roots]
    local_place_roots: BTreeSet<NameId>,

    /// Parameters whose place is named by a `'x` in the item's signature
    signature_place_roots: BTreeSet<NameId>,

    /// Each module imported into this item's file which qualifies a path in this item
    used_imported_modules: BTreeSet<Name>,

    /// True while resolving the item's own signature, where a `'x` is a generic of the
    /// signature rather than the place of the local `x`
    in_signature: bool,
}

/// Where was this variable defined?
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash, PartialOrd, Ord)]
pub enum Origin {
    /// This name comes from another top level definition
    /// The `NameId` here is local to the given top-level definition, using it in another context
    /// is always a bug.
    TopLevelDefinition(TopLevelName),
    /// A member of a trait, which reads that field of the trait's dictionary
    TraitMember(TraitMember),
    /// An operation of an effect, at `index` in its capability tuple
    EffectOperation { name: TopLevelName, index: u32 },
    /// This name comes from a local binding (parameter, let-binding, match-binding, etc)
    Local(NameId),
    /// This name did not resolve, try to perform type based resolution on it during type inference.
    /// Holds the only visible variant of this name, if there is exactly one in scope.
    TypeResolution(Option<TopLevelName>),
    /// This callee did not resolve. During type inference it is looked up in the module declaring
    /// the type of the call's first explicit argument.
    ArgumentResolution,
    /// This name refers to a builtin item such as `Unit`, `Char`, etc.
    Builtin(Builtin),
}

/// A field in a trait dictionary
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Hash, PartialOrd, Ord)]
pub struct TraitMember {
    pub name: TopLevelName,
    pub trait_name: NameId,
    /// The field index in the trait's dictionary
    pub index: u32,
    pub generic_count: u32,
}

impl TraitMember {
    /// The name of the type of the trait this member belongs to
    pub fn trait_type_name(self) -> TopLevelName {
        TopLevelName::new(self.name.top_level_item, self.trait_name)
    }
}

impl Origin {
    /// True if this Origin _may_ be a type. This does not have the proper context to check whether
    /// any internal IDs actually refer to types.
    pub fn may_be_a_type(self) -> bool {
        match self {
            Origin::TopLevelDefinition(..) | Origin::Local(_) => true,
            Origin::TraitMember(_)
            | Origin::EffectOperation { .. }
            | Origin::TypeResolution(_)
            | Origin::ArgumentResolution => false,
            Origin::Builtin(builtin) => matches!(builtin, Builtin::Unit | Builtin::Char),
        }
    }

    /// Return the fields of this type
    fn get_fields_of_type(self, db: &DbHandle) -> FieldsResult {
        self.get_fields_of_type_rec(db, &mut Vec::new())
    }

    /// This helper threads a `visited` stack so that an alias chain like
    /// `type A = B; type B = A` cannot loop forever.
    fn get_fields_of_type_rec(self, db: &DbHandle, visited: &mut Vec<TopLevelName>) -> FieldsResult {
        match self {
            Origin::TopLevelDefinition(id) => {
                if visited.contains(&id) {
                    return FieldsResult::NotAStruct;
                }
                let (item, item_context) = GetItem(id.top_level_item).get(db);
                match &item.kind {
                    // A variant type
                    TopLevelItemKind::TypeDefinition(type_definition) if id.local_name_id != type_definition.name => {
                        match type_definition.body.find_variant(id.local_name_id) {
                            Some((_, (_, fields))) => {
                                let names = fields
                                    .iter()
                                    .enumerate()
                                    .map(|(i, (name, _))| item_context.field_name_or_index(*name, i));
                                FieldsResult::Fields(names.collect())
                            },
                            None => FieldsResult::NotAStruct,
                        }
                    },
                    TopLevelItemKind::TypeDefinition(type_definition) => match &type_definition.body {
                        TypeDefinitionBody::Error => FieldsResult::PriorError,
                        TypeDefinitionBody::Enum(_, _) => FieldsResult::NotAStruct,
                        TypeDefinitionBody::Alias(body) => {
                            visited.push(id);
                            alias_body_fields(id.top_level_item, body, db, visited)
                        },
                        TypeDefinitionBody::EffectAlias(_) => FieldsResult::NotAStruct,
                        TypeDefinitionBody::Struct(fields) => {
                            let names = fields.iter().map(|(name, _)| item_context[*name].clone());
                            FieldsResult::Fields(names.collect())
                        },
                    },
                    _ => FieldsResult::NotAStruct,
                }
            },
            _ => FieldsResult::NotAStruct,
        }
    }
}

/// Whether `name` is a trait member, effect operation, or plain definition
pub fn origin_of_top_level_definition(name: TopLevelName, item: &TopLevelItemKind) -> Origin {
    if let TopLevelItemKind::TypeDefinition(definition) = item
        && definition.kind.is_ability()
        && let TypeDefinitionBody::Struct(fields) = &definition.body
        && let Some(index) = fields.iter().position(|(field, _)| *field == name.local_name_id)
    {
        if definition.kind.is_effect() {
            return Origin::EffectOperation { name, index: index as u32 };
        }
        let generic_count = definition.generics.len() as u32;
        let trait_name = definition.name;
        return Origin::TraitMember(TraitMember { name, trait_name, index: index as u32, generic_count });
    }
    Origin::TopLevelDefinition(name)
}

/// Returns the fields of a struct type a type alias may refer to, if any
fn alias_body_fields(
    alias_item: TopLevelId, body: &Type, db: &DbHandle, visited: &mut Vec<TopLevelName>,
) -> FieldsResult {
    match alias_body_head_origin(alias_item, body, db) {
        Some(Some(origin)) => origin.get_fields_of_type_rec(db, visited),
        Some(None) => FieldsResult::PriorError,
        None => FieldsResult::NotAStruct,
    }
}

/// Resolves the name at the head of an alias body, skipping over any type arguments so that
/// a body like `Vec a` resolves `Vec`. The outer `None` is returned when the body is not a
/// name at all, such as a tuple or function type, while `Some(None)` is a name that failed to resolve.
fn alias_body_head_origin(alias_item: TopLevelId, body: &Type, db: &DbHandle) -> Option<Option<Origin>> {
    let path = body.head_path()?;
    Some(Resolve(alias_item).get(db).path_origins.get(&path).copied())
}

/// If `alias` is a type alias whose underlying type is a struct, return the struct's constructor [Origin].
/// Returns `None` if `alias` is not an alias, or its body is not a struct that can be used as a constructor.
pub fn follow_alias_to_constructor(
    alias: TopLevelName, db: &DbHandle, visited: &mut Vec<TopLevelName>,
) -> Option<Origin> {
    if visited.contains(&alias) {
        return None;
    }
    let (item, _) = GetItem(alias.top_level_item).get(db);
    let TopLevelItemKind::TypeDefinition(def) = &item.kind else {
        return None;
    };
    let TypeDefinitionBody::Alias(body) = &def.body else {
        return None;
    };
    visited.push(alias);
    follow_alias_body_to_constructor(alias.top_level_item, body, db, visited)
}

/// Follow the head of an alias body to the constructor of the struct it ultimately names.
fn follow_alias_body_to_constructor(
    alias_item: TopLevelId, body: &Type, db: &DbHandle, visited: &mut Vec<TopLevelName>,
) -> Option<Origin> {
    let Some(Some(Origin::TopLevelDefinition(target))) = alias_body_head_origin(alias_item, body, db) else {
        return None;
    };
    let (target_item, _) = GetItem(target.top_level_item).get(db);
    let TopLevelItemKind::TypeDefinition(target_def) = &target_item.kind else {
        return None;
    };
    match &target_def.body {
        TypeDefinitionBody::Struct(_) => Some(Origin::TopLevelDefinition(target)),
        TypeDefinitionBody::Alias(_) => follow_alias_to_constructor(target, db, visited),
        TypeDefinitionBody::Enum(_, _) | TypeDefinitionBody::EffectAlias(_) | TypeDefinitionBody::Error => None,
    }
}

/// If the head of `typ` names a trait, possibly through type aliases, return the trait.
/// `path_origins` are the origins of the paths within `typ`.
pub fn trait_of_type(typ: &Type, path_origins: &BTreeMap<PathId, Origin>, db: &DbHandle) -> Option<TraitDefinition> {
    let Origin::TopLevelDefinition(name) = *path_origins.get(&typ.head_path()?)? else { return None };
    let name = match follow_alias_to_constructor(name, db, &mut Vec::new()) {
        Some(Origin::TopLevelDefinition(target)) => target,
        _ => name,
    };
    TraitDefinition::get(name, db)
}

pub fn resolve_impl(context: &Resolve, compiler: &DbHandle) -> Arc<ResolutionResult> {
    incremental::enter_query();
    let (statement, statement_ctx) = GetItem(context.0).get(compiler);
    incremental::println(format_args!("Resolving {:?}", statement.kind.name()));

    // Note that we discord errors here because they're errors for the entire file and we are
    // resolving just one statement in it. This does mean that `CompileFile` will later need to
    // manually query `VisibleDefinition` to pick these errors back up.
    let visible = VisibleDefinitions(context.0.source_file).get(compiler);
    let mut resolver = Resolver::new(compiler, context, visible, statement_ctx.as_ref());

    match statement.kind.name() {
        ItemName::Single(name_id) => resolver.link_existing_global(name_id),
        ItemName::Pattern(pattern) => resolver.link_existing_pattern(pattern),
        ItemName::None => (),
    }

    match &statement.kind {
        TopLevelItemKind::Definition(definition) => {
            resolver.impl_constructor = definition.impl_info.as_ref().map(|impl_info| impl_info.constructor);
            resolver.in_signature = matches!(&statement_ctx[definition.rhs], Expr::Lambda(_));
            resolver.resolve_expr(definition.rhs);
        },
        TopLevelItemKind::TypeDefinition(type_definition) => resolver.resolve_type_definition(type_definition),
        TopLevelItemKind::Comptime(comptime_) => resolver.resolve_comptime(comptime_),
        TopLevelItemKind::TraitDefinition(_) | TopLevelItemKind::EffectDefinition(_) => {
            unreachable!("Desugared by GetItem")
        },
        TopLevelItemKind::TraitImpl(_) => unreachable!("Desugared by GetItem"),
    }

    incremental::exit_query();
    Arc::new(resolver.result())
}

impl<'local, 'inner> Resolver<'local, 'inner> {
    fn new(
        compiler: &'local DbHandle<'inner>, resolve: &Resolve, visible_definitions: Arc<VisibleDefinitionsResult>,
        context: &'local DesugarContext,
    ) -> Self {
        Self {
            compiler,
            item: resolve.0,
            names_in_global_scope: visible_definitions,
            path_links: Default::default(),
            name_links: Default::default(),
            names_in_local_scope: vec![Default::default()],
            referenced_items: Default::default(),
            top_level_names: Vec::new(),
            used_locals: Default::default(),
            checked_locals: Default::default(),
            type_variables: Default::default(),
            impl_constructor: None,
            constructs_trait_outside_impl: false,
            argument_resolved_names: Default::default(),
            local_place_roots: Default::default(),
            signature_place_roots: Default::default(),
            used_imported_modules: Default::default(),
            in_signature: false,
            context,
        }
    }

    fn result(self) -> ResolutionResult {
        ResolutionResult {
            path_origins: self.path_links,
            name_origins: self.name_links,
            referenced_items: self.referenced_items,
            top_level_names: self.top_level_names,
            constructs_trait_outside_impl: self.constructs_trait_outside_impl,
            argument_resolved_names: self.argument_resolved_names,
            local_place_roots: self.local_place_roots,
            used_imported_modules: self.used_imported_modules,
        }
    }

    #[allow(unused)]
    fn namespace(&self) -> Namespace {
        Namespace::Module(self.item.source_file)
    }

    fn push_local_scope(&mut self) {
        self.names_in_local_scope.push(Default::default());
    }

    /// Pop a local scope, warning about any value binding in it that was never used.
    fn pop_local_scope(&mut self) -> BTreeMap<Name, NameId> {
        let scope = self.names_in_local_scope.pop().unwrap();
        for (name, id) in &scope {
            self.warn_if_unused(name, *id);
        }
        scope
    }

    fn warn_if_unused(&mut self, name: &Name, id: NameId) {
        // Code lost to parser recovery may have used any local, so unused warnings would be noise
        if !self.context.has_parse_errors()
            && self.checked_locals.contains(&id)
            && !self.used_locals.contains(&id)
            && !name.starts_with('_')
            && !self.context.is_synthetic_name(id)
        {
            let location = self.context.name_location(id).clone();
            self.emit_diagnostic(Diagnostic::UnusedName { name: name.clone(), location });
        }
    }

    /// Pop a local scope without checking for unused names.
    fn pop_scratch_scope(&mut self) -> BTreeMap<Name, NameId> {
        self.names_in_local_scope.pop().unwrap()
    }

    /// Declares a name in local scope. `check_unused` marks the binding to be warned about if it
    /// is never used. It is false for type variables and implicits.
    fn declare_name(&mut self, id: NameId, check_unused: bool) {
        let scope = self.names_in_local_scope.last_mut().unwrap();
        let name = &self.context[id];
        // Nothing can refer to a binding once it is shadowed, so whether it was used is known now
        if let Some(shadowed) = scope.insert(name.clone(), id) {
            self.warn_if_unused(name, shadowed);
        }
        self.name_links.insert(id, Origin::Local(id));
        if check_unused {
            self.checked_locals.insert(id);
        }
    }

    /// Retrieve each visible namespace in the given namespace, restricting the namespace
    /// to only items visible from `self.namespace()`.
    /// Returns `Err(files)` if `name` is a submodule with multiple files.
    fn get_child_namespace(&self, name: &String, namespace: Namespace) -> Result<Option<Namespace>, Vec<Arc<PathBuf>>> {
        let current = match namespace {
            Namespace::Local => None,
            Namespace::Crate(id) => Some(Qualifier::Crate(id)),
            Namespace::Module(id) => Some(Qualifier::Module(id)),
            Namespace::Type(_) => return Ok(None),
        };
        let child = resolve_qualifier_child(self.compiler, self.item.source_file, name, current)?;
        Ok(child.map(|child| match child {
            Qualifier::Crate(id) => Namespace::Crate(id),
            Qualifier::Module(id) => Namespace::Module(id),
            Qualifier::Type(type_name) => Namespace::Type(type_name.top_level_item),
        }))
    }

    /// Retrieve each visible item in the given namespace, restricting the namespace
    /// to only items visible from `self.namespace()`
    fn get_item_in_namespace(&mut self, name: &String, namespace: Namespace) -> Option<Origin> {
        match namespace {
            this if this == self.namespace() => self.lookup_local_name(name),
            Namespace::Local => self.lookup_local_name(name),
            Namespace::Crate(_) => None,
            Namespace::Module(file_id) => {
                let visible = &VisibleDefinitions(file_id).get(self.compiler);
                let id = *visible.definitions.get(name)?;
                self.referenced_items.insert(id.top_level_item);
                Some(Origin::TopLevelDefinition(id))
            },
            Namespace::Type(top_level_id) => {
                let visible = &VisibleDefinitions(top_level_id.source_file).get(self.compiler);
                let members = visible.type_members.get(&top_level_id)?;
                let id = *members.get(name)?;
                self.referenced_items.insert(id.top_level_item);
                Some(Origin::TopLevelDefinition(id))
            },
        }
    }

    /// Lookup the given path in the given namespace
    fn lookup_in<'a, Iter>(
        &mut self, mut path: Iter, mut namespace: Namespace, deferral: Deferral, is_type: bool,
    ) -> Result<Origin, Diagnostic>
    where
        Iter: ExactSizeIterator<Item = &'a (Name, Location)>,
    {
        let mut module_path = Vec::new();

        while path.len() > 1 {
            let (item_name, item_location) = path.next().unwrap();
            module_path.push(item_name.as_str());

            match self.get_child_namespace(item_name, namespace) {
                Ok(Some(next_namespace)) => {
                    if namespace == Namespace::Local
                        && let Namespace::Module(id) = next_namespace
                        && self.names_in_global_scope.imported_modules.get(item_name) == Some(&id)
                    {
                        self.used_imported_modules.insert(item_name.clone());
                    }
                    namespace = next_namespace;
                },
                Err(files) => {
                    let module = module_path.join(".");
                    let location = item_location.clone();
                    return Err(Diagnostic::AmbiguousModule { module, files, location });
                },
                Ok(None) => {
                    let name = item_name.to_string();
                    let location = item_location.clone();
                    return Err(Diagnostic::NamespaceNotFound { name, location });
                },
            }
        }

        let (name, location) = path.next().unwrap();
        assert_eq!(path.len(), 0);

        if matches!(namespace, Namespace::Local)
            && let Some(origin) = self.lookup_local_name(name)
        {
            return Ok(origin);
        }

        if let Some(origin) = self.get_item_in_namespace(name, namespace) {
            return Ok(origin);
        }

        if let Namespace::Type(type_id) = namespace
            && self.is_exported(type_id.source_file, name)
        {
            let location = location.clone();
            let name = name.clone();
            return Err(Diagnostic::FunctionQualifiedByType { name, location });
        }

        // No known origin.
        // If the name is capitalized we delay until type inference to auto-import variants
        let first_char = name.chars().next().unwrap();
        if deferral != Deferral::None && first_char.is_ascii_uppercase() && namespace == Namespace::Local {
            Ok(Origin::TypeResolution(self.find_variant(name).flatten()))
        } else if let Some(origin) = self.lookup_builtin_name(name) {
            Ok(origin)
        // Ad-hoc check to define `intrinsic` only within the stdlib for compiler intrinsics
        } else if namespace == Namespace::Local
            && self.item.source_file.crate_id == CrateId::STDLIB
            && name.as_str() == "intrinsic"
        {
            Ok(Origin::Builtin(Builtin::Intrinsic))
        } else if let Ok(Some(Namespace::Module(_) | Namespace::Crate(_))) = self.get_child_namespace(name, namespace) {
            let location = location.clone();
            let name = name.clone();
            let (actual, expected) = (NameKind::Module, NameKind::of_position(is_type));
            Err(Diagnostic::UnexpectedNameKind { name, actual, expected, location })
        } else if deferral == Deferral::ConstructorOrCallee && namespace == Namespace::Local {
            self.argument_resolved_names.insert(name.clone());
            Ok(Origin::ArgumentResolution)
        } else {
            let location = location.clone();
            let name = name.clone();
            Err(Diagnostic::NameNotInScope { name, location })
        }
    }

    fn is_exported(&self, file: SourceFileId, name: &String) -> bool {
        ExportedDefinitions(file).get(self.compiler).definitions.contains_key(name)
    }

    fn lookup_builtin_name(&self, name: &str) -> Option<Origin> {
        Builtin::from_name(name).map(Origin::Builtin)
    }

    /// Find a local `name` without marking it used
    fn find_local(&self, name: &String) -> Option<NameId> {
        self.names_in_local_scope.iter().rev().find_map(|scope| scope.get(name)).copied()
    }

    /// Lookup a single name (not a full path) in local scope
    fn lookup_local_name(&mut self, name: &String) -> Option<Origin> {
        if let Some(local) = self.find_local(name) {
            self.used_locals.insert(local);
            return Some(Origin::Local(local));
        }

        if let Some(id) = self.names_in_global_scope.definitions.get(name) {
            self.referenced_items.insert(id.top_level_item);
            return Some(Origin::TopLevelDefinition(*id));
        }
        None
    }

    fn lookup(&mut self, path: &Path, deferral: Deferral, is_type: bool) -> Result<Origin, Diagnostic> {
        let mut components = path.components.iter().peekable();

        if components.len() > 1 {
            let (first, _) = components.peek().unwrap();

            // Check if it is an absolute path
            let crates = GetCrateGraph.get(self.compiler);
            let local_crate = &crates[&CrateId::LOCAL];

            for dependency_id in &local_crate.dependencies {
                let dependency = &crates[dependency_id];

                if **first == dependency.name {
                    // Discard the crate name
                    components.next();
                    let namespace = Namespace::Crate(*dependency_id);
                    return self.lookup_in(components, namespace, deferral, is_type);
                }
            }
        }

        // Not an absolute path
        self.lookup_in(components, Namespace::Local, deferral, is_type)
    }

    /// Links a path to its definition or errors if it does not exist
    fn link(&mut self, path: PathId, deferral: Deferral, is_type: bool) {
        match self.lookup(&self.context[path], deferral, is_type) {
            Ok(mut origin) => {
                // Handle type aliases in an expression position
                if !is_type
                    && let Origin::TopLevelDefinition(name) = origin
                    && let Some(followed) = follow_alias_to_constructor(name, self.compiler, &mut Vec::new())
                {
                    origin = followed;
                }
                if let Origin::TopLevelDefinition(name) = origin {
                    let (item, _) = GetItem(name.top_level_item).get(self.compiler);
                    origin = origin_of_top_level_definition(name, &item.kind);
                }
                if !self.is_valid_for_position(origin, is_type) {
                    if let Some(variant) = self.variant_shadowed_by_type(path, deferral) {
                        origin = variant;
                    } else {
                        let name = self.context[path].components.last().unwrap().0.clone();
                        let location = self.context.path_location(path).clone();
                        // Only types and values can be linked, so `origin` must be the other one
                        let actual = NameKind::of_position(!is_type);
                        let expected = NameKind::of_position(is_type);
                        self.emit_diagnostic(Diagnostic::UnexpectedNameKind { name, actual, expected, location });
                    }
                }
                self.path_links.insert(path, origin);
            },
            Err(diagnostic) => self.emit_diagnostic(diagnostic),
        }
    }

    /// The variant named `name` visible in this file or `Some(None)` if there are several
    fn find_variant(&self, name: &Name) -> Option<Option<TopLevelName>> {
        VisibleVariants(self.item.source_file).get(self.compiler).get(name).copied()
    }

    /// A value sharing its name with a union type is deferred to any visible variant of that name
    fn variant_shadowed_by_type(&self, path: PathId, deferral: Deferral) -> Option<Origin> {
        let [(name, _)] = self.context[path].components.as_slice() else { return None };
        if deferral == Deferral::None {
            return None;
        }
        self.find_variant(name).map(Origin::TypeResolution)
    }

    /// Link a global whose name is expected to be in `self.names_in_global_scope`
    fn link_existing_global(&mut self, name_id: NameId) {
        let name = &self.context[name_id];
        // panic safety: `name` should already be declared in global scope
        let id = self.names_in_global_scope.definitions[name];
        let origin = Origin::TopLevelDefinition(id);
        self.top_level_names.push(name_id);
        self.name_links.insert(name_id, origin);
    }

    /// Link a variant whose name is expected to be in `self.names_in_global_scope`
    fn link_existing_union_variant(&mut self, type_name: NameId, item_name: NameId) {
        let type_name_string = &self.context[type_name];
        let item_name_string = &self.context[item_name];

        let Some(&type_id) = self.names_in_global_scope.definitions.get(type_name_string) else {
            // Definition collection / parse error
            return;
        };

        if let Some(members) = &self.names_in_global_scope.type_members.get(&type_id.top_level_item) {
            if let Some(member) = members.get(item_name_string) {
                self.top_level_names.push(item_name);
                self.name_links.insert(type_name, Origin::TopLevelDefinition(type_id));
                let (item, _) = GetItem(member.top_level_item).get(self.compiler);
                self.name_links.insert(item_name, origin_of_top_level_definition(*member, &item.kind));
            }
        } else {
            println!(
                "Warning: expected existing union variant {type_name_string}.{item_name_string} to be declared but it is not"
            );
        }
    }

    fn link_existing_pattern(&mut self, pattern: PatternId) {
        match &self.context[pattern] {
            Pattern::Error => (),
            // The only literal pattern allowed in a global's name is `()` which has nothing to link
            Pattern::Literal(_) => (),
            Pattern::Variable(name_id) => self.link_existing_global(*name_id),
            Pattern::Constructor(constructor, args) => {
                self.link(*constructor, Deferral::None, false);
                for arg in args {
                    self.link_existing_pattern(*arg);
                }
            },
            Pattern::ConstructorRest(constructor, args, name) => {
                self.link(*constructor, Deferral::None, false);
                for arg in args {
                    self.link_existing_pattern(*arg);
                }
                if let Some(name) = name {
                    self.link_existing_global(*name);
                }
            },
            Pattern::TypeAnnotation(pattern, typ) => {
                self.link_existing_pattern(*pattern);
                self.resolve_type(typ, true);
            },
            // This is only called on top-level patterns where Or would be invalid anyway but it
            // should be fine to link either way
            Pattern::Or(alts) => {
                for alt in alts {
                    self.link_existing_pattern(*alt);
                }
            },
            Pattern::Alias(name, pattern) => {
                self.link_existing_global(*name);
                self.link_existing_pattern(*pattern);
            },
        }
    }

    fn emit_diagnostic(&self, diagnostic: Diagnostic) {
        if let Diagnostic::NameNotInScope { name, .. } = &diagnostic
            && Token::is_keyword_name(name)
        {
            return;
        }
        self.compiler.accumulate(diagnostic);
    }

    fn trait_constructed_outside_impl(&mut self, trait_name: Name, location: Location) {
        self.constructs_trait_outside_impl = true;
        self.emit_diagnostic(Diagnostic::TraitConstructedOutsideImpl { trait_name, location });
    }

    fn is_valid_for_position(&self, origin: Origin, is_type: bool) -> bool {
        match origin {
            // TypeResolution is always a value (deferred enum/struct constructor), never a type
            Origin::TypeResolution(_) | Origin::ArgumentResolution => !is_type,
            // Local names (type vars or value bindings) are accepted in either position
            Origin::Local(_) => true,
            Origin::TraitMember(_) | Origin::EffectOperation { .. } => !is_type,
            Origin::TopLevelDefinition(name) => {
                let (item, _) = GetItem(name.top_level_item).get(self.compiler);
                match &item.kind {
                    TopLevelItemKind::TypeDefinition(def) if name.local_name_id == def.name => {
                        match &def.body {
                            // Struct type names may be used as a type OR value constructor
                            TypeDefinitionBody::Struct(_) | TypeDefinitionBody::Error => true,

                            // Each of these are only valid as types
                            TypeDefinitionBody::Enum(_, _)
                            | TypeDefinitionBody::Alias(_)
                            | TypeDefinitionBody::EffectAlias(_) => is_type,
                        }
                    },
                    // Variant types are structs and are thus valid as types or values
                    TopLevelItemKind::TypeDefinition(def) if matches!(&def.body, TypeDefinitionBody::Enum(_, _)) => {
                        true
                    },
                    // Ability methods are only values
                    TopLevelItemKind::TypeDefinition(_) => !is_type,
                    TopLevelItemKind::TraitDefinition(_) | TopLevelItemKind::EffectDefinition(_) => {
                        unreachable!("Desugared by GetItem")
                    },
                    TopLevelItemKind::TraitImpl(_) => unreachable!("Desugared by GetItem"),
                    // An impl's name can also be used as a type
                    TopLevelItemKind::Definition(definition) => !is_type || definition.impl_info.is_some(),
                    TopLevelItemKind::Comptime(_) => !is_type,
                }
            },
            Origin::Builtin(b) => is_type == b.as_type().is_some(),
        }
    }

    fn resolve_variable_expr(&mut self, path: PathId, deferral: Deferral) {
        self.link(path, deferral, false);
        if let Some(trait_name) = self.path_links.get(&path).and_then(|origin| self.trait_constructor_name(*origin)) {
            let location = self.context.path_location(path).clone();
            self.trait_constructed_outside_impl(trait_name, location);
        }
    }

    fn resolve_expr(&mut self, expr: ExprId) {
        match &self.context[expr] {
            Expr::Literal(_literal) => (),
            Expr::Variable(path) => self.resolve_variable_expr(*path, Deferral::Constructor),
            Expr::Call(call) => {
                match &self.context[call.function] {
                    Expr::Variable(path) if call.arguments.iter().any(|arg| !arg.is_implicit) => {
                        self.resolve_variable_expr(*path, Deferral::ConstructorOrCallee);
                    },
                    _ => self.resolve_expr(call.function),
                }
                for arg in &call.arguments {
                    self.resolve_expr(arg.expr);
                }
            },
            Expr::Lambda(lambda) => {
                // Resolve body with the parameter name in scope
                self.push_local_scope();
                for parameter in &lambda.parameters {
                    self.declare_names_in_pattern(parameter.pattern, true, false, !parameter.is_implicit, false);

                    // A signature names the elided place of a parameter after it
                    if self.in_signature
                        && let Pattern::TypeAnnotation(inner, typ) = &self.context[parameter.pattern]
                        && let Pattern::Variable(name) = &self.context[*inner]
                        && typ.has_elided_place()
                    {
                        self.signature_place_roots.insert(*name);
                    }
                }
                if let Some(return_type) = &lambda.return_type {
                    self.resolve_type(return_type, true);
                }
                self.resolve_effects(&lambda.effects, true);
                self.in_signature = false;
                self.resolve_expr(lambda.body);
                self.pop_local_scope();
            },
            Expr::Sequence(sequence) => {
                self.push_local_scope();
                for item in sequence {
                    self.resolve_expr(item.expr);
                }
                self.pop_local_scope();
            },
            Expr::Definition(definition) => self.resolve_definition(definition),
            Expr::MemberAccess(access) => {
                self.resolve_expr(access.object);
            },
            Expr::If(if_) => {
                self.resolve_expr(if_.condition);

                self.push_local_scope();
                self.resolve_expr(if_.then);
                self.pop_local_scope();

                if let Some(else_) = if_.else_ {
                    self.push_local_scope();
                    self.resolve_expr(else_);
                    self.pop_local_scope();
                }
            },
            Expr::Match(match_) => {
                self.resolve_expr(match_.expression);
                for (pattern, branch) in &match_.cases {
                    self.push_local_scope();
                    self.declare_names_in_pattern(*pattern, false, true, true, true);
                    self.resolve_expr(*branch);
                    self.pop_local_scope();
                }
            },
            Expr::Chain(chain) => {
                self.resolve_expr(chain.body);

                self.push_local_scope();
                self.resolve_expr(chain.else_);
                self.pop_local_scope();
            },
            Expr::Fallthrough => (),
            Expr::Is(_) => unreachable!("Expr::Is should be desugared during GetItem"),
            Expr::Do(_) => unreachable!("Expr::Do should be desugared during GetItem"),
            Expr::Handle(handle) => {
                // Handle's expression & branches will be lambdas which will push their
                // own scopes & introduce their patterns themselves.
                self.push_local_scope();
                self.declare_name(handle.handler_name, false);
                self.resolve_expr(handle.expression);
                self.pop_local_scope();
                self.check_handler_methods(handle, expr);
            },
            Expr::Reference(reference) => {
                self.resolve_expr(reference.rhs);
            },
            Expr::TypeAnnotation(type_annotation) => {
                self.resolve_expr(type_annotation.lhs);
                self.resolve_type(&type_annotation.rhs, false);
            },
            Expr::Constructor(constructor) => self.resolve_constructor(constructor, expr),
            Expr::Loop(_) | Expr::While(_) | Expr::For(_) | Expr::Break | Expr::Continue => {
                unreachable!("Loops should be desugared before name resolution")
            },
            Expr::Quoted(_) => (),
            Expr::Return(return_) => self.resolve_expr(return_.expression),
            Expr::ReturnPoint(point) => self.resolve_expr(point.body),
            Expr::Assignment(assignment) => {
                // Mutability of the lhs is left to the type checker to check
                self.resolve_expr(assignment.lhs);
                self.resolve_expr(assignment.rhs);
                if let Some((_, op_expr)) = assignment.op {
                    self.resolve_expr(op_expr);
                }
            },
            Expr::Error => (),
            Expr::Extern(_) => (),
            Expr::InterpolatedString(_) => {
                unreachable!("InterpolatedString should be desugared before name resolution")
            },
            Expr::ArrayLiteral(elements) => {
                let elements = elements.clone();
                for element in elements {
                    self.resolve_expr(element);
                }
            },
        }
    }

    fn resolve_definition(&mut self, definition: &Definition) {
        let is_lambda = matches!(&self.context[definition.rhs], Expr::Lambda(_));
        let check_unused = !definition.implicit;
        if is_lambda {
            // Lambda definitions can call themselves recursively, so the name must be in scope
            // before resolving the body.
            self.declare_names_in_pattern(definition.pattern, true, false, check_unused, false);
        }
        // TODO: Type variables declared in pattern type annotations should be in scope for the rhs,
        // but the value variable itself should not see itself in its own rhs.
        self.resolve_expr(definition.rhs);
        if !is_lambda {
            self.declare_names_in_pattern(definition.pattern, true, false, check_unused, false);
        }
    }

    fn resolve_constructor(&mut self, constructor: &Constructor, id: ExprId) {
        self.resolve_type(&constructor.typ, false);

        // Only an impl may construct a trait
        if self.impl_constructor != Some(id)
            && let Some(trait_) = trait_of_type(&constructor.typ, &self.path_links, self.compiler)
        {
            let location = self.context.expr_location(id).clone();
            self.trait_constructed_outside_impl(trait_.name().clone(), location);
        }

        // Ensure all fields of the type are used exactly once
        match self.get_fields_of_type(&constructor.typ) {
            FieldsResult::Fields(names) => {
                let mut given_fields = BTreeSet::default();
                let mut already_defined = FxHashMap::default();

                for (name_id, _) in &constructor.fields {
                    let name = self.context[*name_id].clone();
                    let location = self.context.name_location(*name_id).clone();

                    if let Some(first_location) = already_defined.get(&name).cloned() {
                        let second_location = location;
                        self.emit_diagnostic(Diagnostic::DuplicateField { name, first_location, second_location });
                        return;
                    }

                    already_defined.insert(name.clone(), location.clone());

                    if !names.contains(&name) {
                        let typ = constructor.typ.display(self.context.as_top_level_context()).to_string();
                        self.emit_diagnostic(Diagnostic::NoSuchFieldForType { name, typ, location });
                    } else {
                        given_fields.insert(name);
                    }
                }

                let missing_fields = names.difference(&given_fields).map(ToString::to_string).collect::<Vec<_>>();
                if !missing_fields.is_empty() {
                    let location = self.context.expr_location(id).clone();
                    self.emit_diagnostic(Diagnostic::ConstructorMissingFields { missing_fields, location });
                }
            },
            // We already issued an error when failing to resolve the path
            // of this type, avoid issuing another.
            FieldsResult::PriorError => (),
            FieldsResult::NotAStruct => {
                let typ = constructor.typ.display(self.context.as_top_level_context()).to_string();
                let location = self.context.expr_location(id).clone();
                self.emit_diagnostic(Diagnostic::ConstructorNotAStruct { typ, location });
            },
        }

        for (_, expr) in &constructor.fields {
            self.resolve_expr(*expr);
        }
    }

    /// If `origin` is the constructor of a trait, return the trait's name
    fn trait_constructor_name(&self, origin: Origin) -> Option<Name> {
        let Origin::TopLevelDefinition(name) = origin else { return None };
        TraitDefinition::get(name, self.compiler).map(|definition| definition.name().clone())
    }

    /// If the given type is a struct type, return its fields. Otherwise return None.
    fn get_fields_of_type(&self, typ: &Type) -> FieldsResult {
        // NOTE: Once type aliases are added, the fields of an alias may depend
        // on its generic arguments
        let Some(path) = typ.head_path() else { return FieldsResult::NotAStruct };
        match self.path_links.get(&path) {
            Some(origin) => origin.get_fields_of_type(self.compiler),
            None => FieldsResult::PriorError,
        }
    }

    /// Declare each name in a pattern position in the given pattern, pushing the old names
    /// if any existed in the declared list.
    ///
    /// If `declare_type_vars` is true, any type variables used that are not in scope will
    /// automatically be declared. Otherwise an error will be issued.
    ///
    /// `refutable` should be `true` only for `match` arm patterns; any other pattern (a
    /// `let`/`var` binding, function parameter, etc.) must always match, so an OR-pattern
    /// there is rejected with a diagnostic instead of having its names declared.
    fn declare_names_in_pattern(
        &mut self, pattern: PatternId, declare_type_vars: bool, allow_type_based_resolution: bool, check_unused: bool,
        refutable: bool,
    ) {
        match &self.context[pattern] {
            Pattern::Variable(name) => {
                self.declare_name(*name, check_unused);
            },
            Pattern::Literal(_) => (),
            // In a constructor pattern such as `Struct foo bar baz` or `(a, b)` the arguments
            // should be declared but the function itself should never be.
            Pattern::Constructor(function, args) => {
                self.link(*function, Deferral::constructor_if(allow_type_based_resolution), false);
                for arg in args {
                    self.declare_names_in_pattern(
                        *arg,
                        declare_type_vars,
                        allow_type_based_resolution,
                        check_unused,
                        refutable,
                    );
                }
            },
            Pattern::ConstructorRest(function, args, name) => {
                self.link(*function, Deferral::constructor_if(allow_type_based_resolution), false);
                for arg in args {
                    self.declare_names_in_pattern(
                        *arg,
                        declare_type_vars,
                        allow_type_based_resolution,
                        check_unused,
                        refutable,
                    );
                }
                if let Some(name) = name {
                    self.declare_name(*name, check_unused);
                }
            },
            Pattern::Error => (),
            Pattern::TypeAnnotation(pattern, typ) => {
                self.declare_names_in_pattern(
                    *pattern,
                    declare_type_vars,
                    allow_type_based_resolution,
                    check_unused,
                    refutable,
                );
                self.resolve_type(typ, declare_type_vars);
            },
            Pattern::Or(alts) => {
                if !refutable {
                    let location = self.context.pattern_location(pattern).clone();
                    self.emit_diagnostic(Diagnostic::OrInIrrefutablePattern { location });
                    return;
                }
                self.declare_names_in_or_pattern(alts, declare_type_vars, allow_type_based_resolution, check_unused);
            },
            Pattern::Alias(name, pattern) => {
                self.declare_name(*name, check_unused);
                self.declare_names_in_pattern(
                    *pattern,
                    declare_type_vars,
                    allow_type_based_resolution,
                    check_unused,
                    refutable,
                );
            },
        }
    }

    /// Resolve the alternatives of an OR-pattern. Each alternative is processed in its own
    /// scratch local scope so the names it declares don't leak to siblings. After processing
    /// every alternative we:
    ///   1. Validate that every alternative binds the exact same set of variable names and emit
    ///      a diagnostic for each variable that is bound by some but not all alternatives.
    ///   2. Publish alternative 0's bindings into the surrounding scope so the case body
    ///      resolves names through alt 0's NameIds (the canonical ones).
    ///   3. Re-link the NameIds declared by alternatives 1+ so their origin points back to
    ///      alt 0's canonical NameId. This is what makes pattern-derived let-bindings (which
    ///      the Mir builder resolves via `name_origin`) land in the same storage location regardless of
    ///      which alternative matched at runtime.
    fn declare_names_in_or_pattern(
        &mut self, alts: &[PatternId], declare_type_vars: bool, allow_type_based_resolution: bool, check_unused: bool,
    ) {
        if alts.is_empty() {
            return;
        }

        let names_in_each_alt = mapvec(alts, |alt| {
            self.push_local_scope();
            self.declare_names_in_pattern(*alt, declare_type_vars, allow_type_based_resolution, check_unused, true);
            self.pop_scratch_scope()
        });

        // For each name bound by any alternative, emit one diagnostic per alt that
        // doesn't bind it. Wildcards are skipped so `One a | Two a _` is allowed.
        let all_names: BTreeSet<&Name> = names_in_each_alt.iter().flat_map(BTreeMap::keys).collect();
        for name in &all_names {
            if name.as_str() == "_" {
                continue;
            }
            for (i, alt_names) in names_in_each_alt.iter().enumerate() {
                if !alt_names.contains_key(*name) {
                    self.emit_diagnostic(Diagnostic::OrPatternBindingMismatch {
                        name: (*name).clone(),
                        location: self.context.pattern_location(alts[i]).clone(),
                    });
                    // Emit at most one error per name to reduce error spam
                    break;
                }
            }
        }

        let (canonical, others) = names_in_each_alt.split_first().unwrap();

        // Publish canonical bindings into the surrounding scope.
        let scope = self.names_in_local_scope.last_mut().unwrap();
        for (name, name_id) in canonical {
            scope.insert(name.clone(), *name_id);
        }

        // Re-link non-canonical NameIds so the Mir builder sees a single canonical storage location.
        for alt_names in others {
            for (name, alt_id) in alt_names {
                if let Some(canon_id) = canonical.get(name) {
                    self.name_links.insert(*alt_id, Origin::Local(*canon_id));
                }
            }
        }
    }

    /// Resolves each effect in an optional effects clause.
    fn resolve_effects(&mut self, effects: &Option<Vec<Type>>, declare_type_vars: bool) {
        if let Some(effects) = effects {
            for effect in effects {
                self.resolve_type(effect, declare_type_vars);
            }
        }
    }

    /// Resolves a type ensuring all names used are in scope and issuing errors
    /// for any that are not. If `declare_type_vars` is set then any type variables
    /// not already in scope will be declared in the current local scope. Otherwise,
    /// an error will be issued.
    fn resolve_type(&mut self, typ: &Type, declare_type_vars: bool) {
        match &typ.kind {
            TypeKind::Error
            | TypeKind::Unit
            | TypeKind::Integer(_)
            | TypeKind::Float(_)
            | TypeKind::Char
            | TypeKind::NoClosureEnv
            | TypeKind::Hole
            | TypeKind::RigidHole
            | TypeKind::Reference(..)
            | TypeKind::ImplicitPlace { .. }
            | TypeKind::Pure
            | TypeKind::IntegerConstant(_) => (),
            TypeKind::Named(path) => self.link(*path, Deferral::None, true),
            TypeKind::Variable(name) => self.resolve_variable(*name, declare_type_vars),
            TypeKind::Place(paths) => {
                for path in paths {
                    self.resolve_place_root(path.root, declare_type_vars);
                }
            },
            TypeKind::PlaceMode(_, place) => self.resolve_type(place, declare_type_vars),
            TypeKind::Function(function) => {
                for parameter in &function.parameters {
                    self.resolve_type(&parameter.typ, declare_type_vars);
                }
                if let Some(environment) = function.environment.as_ref() {
                    self.resolve_type(environment, declare_type_vars);
                }
                self.resolve_type(&function.return_type, declare_type_vars);
                self.resolve_effects(&function.effects, declare_type_vars);
            },
            TypeKind::Application(f, args) => {
                self.resolve_type(f, declare_type_vars);
                for arg in args {
                    self.resolve_type(arg, declare_type_vars);
                }
            },
            TypeKind::Tuple(elements) | TypeKind::EffectUnion(elements) => {
                for element in elements {
                    self.resolve_type(element, declare_type_vars);
                }
            },
            TypeKind::Forall(generics, body) => {
                // Declare the listed generics so the body resolves them as local.
                // Like function parameters, they only need to be visible to the body.
                self.push_local_scope();
                self.declare_generics(generics);
                self.resolve_type(body, declare_type_vars);
                self.pop_local_scope();
            },
        }
    }

    /// If `auto_declare` is true, automatically declare the name if not found instead of issuing
    /// an error.
    fn resolve_variable(&mut self, name_id: NameId, auto_declare: bool) {
        let name = &self.context[name_id];

        if self.find_local(name).is_some_and(|local| !self.type_variables.contains(&local)) {
            let location = self.context.name_location(name_id).clone();
            self.emit_diagnostic(Diagnostic::ValueUsedAsType { name: name.clone(), location });
        } else if let Some(origin) = self.lookup_local_name(name) {
            self.name_links.insert(name_id, origin);
        } else if auto_declare {
            self.declare_name(name_id, false);
            self.type_variables.insert(name_id);
        } else {
            let location = self.context.name_location(name_id).clone();
            let name = self.context[name_id].clone();
            //panic!("`{name}` is unresolved");
            self.emit_diagnostic(Diagnostic::NameNotInScope { name, location });
        }
    }

    /// Like [Self::resolve_variable], but naming a variable's place doesn't count as using it
    fn resolve_place_root(&mut self, name_id: NameId, auto_declare: bool) {
        match self.find_local(&self.context[name_id]) {
            Some(local) => {
                self.name_links.insert(name_id, Origin::Local(local));
                if self.type_variables.contains(&local) {
                    return;
                }
                if self.in_signature {
                    self.signature_place_roots.insert(local);
                } else if !self.signature_place_roots.contains(&local) {
                    self.local_place_roots.insert(local);
                }
            },
            None => self.resolve_variable(name_id, auto_declare),
        }
    }

    fn resolve_type_definition(&mut self, type_definition: &TypeDefinition) {
        self.declare_generics(&type_definition.generics);

        match &type_definition.body {
            TypeDefinitionBody::Error => (),
            TypeDefinitionBody::Struct(fields) => {
                for (name, field_type) in fields {
                    if type_definition.kind.is_ability() {
                        self.link_existing_union_variant(type_definition.name, *name);
                    }
                    self.resolve_type(field_type, false);
                }
            },
            TypeDefinitionBody::Enum(variants, common_fields) => {
                self.check_common_field_duplicates(common_fields, variants);
                for (name, variant_args) in variants {
                    self.link_existing_union_variant(type_definition.name, *name);
                    for (_, arg) in variant_args {
                        self.resolve_type(arg, false);
                    }
                }
            },
            TypeDefinitionBody::Alias(typ) => {
                self.resolve_type(typ, false);
            },
            TypeDefinitionBody::EffectAlias(effects) => {
                for effect in effects {
                    self.resolve_type(effect, false);
                }
            },
        }
    }

    // Error if a union's with-clause fields conflict with any other fields in the type
    fn check_common_field_duplicates(
        &mut self, common_fields: &[(NameId, Type)], variants: &[(NameId, Vec<(Option<NameId>, Type)>)],
    ) {
        let common_ids: BTreeSet<NameId> = common_fields.iter().map(|(id, _)| *id).collect();

        for (i, (name_id, _)) in common_fields.iter().enumerate() {
            let name = self.context[*name_id].clone();
            let first_location = self.context.name_location(*name_id).clone();

            if let Some((other_id, _)) = common_fields[..i].iter().find(|(other, _)| self.context[*other] == name) {
                let second_location = self.context.name_location(*other_id).clone();
                self.emit_diagnostic(Diagnostic::DuplicateField {
                    name,
                    first_location: second_location,
                    second_location: first_location,
                });
                continue;
            }

            for (_, fields) in variants {
                let collision = fields.iter().find(|(field_name, _)| {
                    field_name.is_some_and(|id| !common_ids.contains(&id) && self.context[id] == name)
                });
                if let Some((field_name, _)) = collision {
                    let second_location = self.context.name_location(field_name.unwrap()).clone();
                    self.emit_diagnostic(Diagnostic::DuplicateField {
                        name: name.clone(),
                        first_location: first_location.clone(),
                        second_location,
                    });
                }
            }
        }
    }

    fn declare_generics(&mut self, generics: &Generics) {
        let mut seen_default = false;
        for generic in generics {
            if let Some(default) = &generic.default {
                self.resolve_type(default, false);
                seen_default = true;
            } else if seen_default {
                let location = self.context.name_location(generic.name).clone();
                self.emit_diagnostic(Diagnostic::RequiredTypeParameterAfterDefault { location });
            }
            self.declare_name(generic.name, false);
            self.type_variables.insert(generic.name);
        }
    }

    /// Does this require special handling? This should be resolved before runtime
    /// definitions are resolved.
    fn resolve_comptime(&mut self, comptime: &Comptime) {
        match comptime {
            Comptime::Expr(expr_id) => self.resolve_expr(*expr_id),
            Comptime::Derive(paths) => {
                for path in paths {
                    self.link(*path, Deferral::None, true);
                }
            },
            Comptime::Definition(definition) => self.resolve_definition(definition),
        }
    }

    /// Resolve each effect case and report any duplicates, missing cases, or cases from other effects.
    fn check_handler_methods(&mut self, handle: &Handle, expr: ExprId) {
        // The BTreeSet here determines ordering in the 'missing methods' error so we can't use a FxHashSet
        let mut effect_info: Option<(TopLevelId, Name, BTreeSet<Name>)> = None;
        let mut seen_methods: BTreeMap<Name, Location> = BTreeMap::new();

        for (pattern, branch) in &handle.cases {
            let path = pattern.function;
            self.link(path, Deferral::None, false);
            self.used_locals.insert(pattern.resume_name);
            self.resolve_expr(*branch);

            let Some(Origin::EffectOperation { name, .. }) = self.path_links.get(&path).copied() else {
                continue;
            };
            let (item, item_context) = GetItem(name.top_level_item).get(self.compiler);
            let TopLevelItemKind::TypeDefinition(type_definition) = &item.kind else { continue };
            let TypeDefinitionBody::Struct(fields) = &type_definition.body else { continue };

            let method_name = item_context[name.local_name_id].clone();
            let method_location = self.context.path_location(path).clone();

            let mut is_same_effect = true;
            if let Some((effect_id, first_name, _)) = &effect_info {
                if *effect_id != name.top_level_item {
                    is_same_effect = false;

                    let first_effect = first_name.clone();
                    let second_effect = item_context[type_definition.name].clone();
                    let location = self.context.expr_location(expr).clone();
                    self.emit_diagnostic(Diagnostic::HandlerCrossEffect { first_effect, second_effect, location });
                }
            } else {
                let effect_name = item_context[type_definition.name].clone();
                let all_methods = fields.iter().map(|(n, _)| item_context[*n].clone()).collect();
                effect_info = Some((name.top_level_item, effect_name, all_methods));
            }

            if is_same_effect {
                if let Some(prev_location) = seen_methods.get(&method_name).cloned() {
                    self.emit_diagnostic(Diagnostic::HandlerDuplicateMethod {
                        name: method_name,
                        first_location: prev_location,
                        second_location: method_location,
                    });
                } else {
                    seen_methods.insert(method_name, method_location);
                }
            }
        }

        if let Some((_, effect_name, all_methods)) = effect_info {
            let missing = mapvec(all_methods.iter().filter(|m| !seen_methods.contains_key(*m)), |n| n.to_string());

            if !missing.is_empty() {
                let location = self.context.expr_location(expr).clone();
                self.emit_diagnostic(Diagnostic::HandlerMissingMethods {
                    effect_name,
                    missing_methods: missing,
                    location,
                });
            }
        }
    }
}

enum FieldsResult {
    Fields(BTreeSet<Name>),
    /// A prior error occurred, avoid issuing another
    PriorError,
    NotAStruct,
}

/// Each component before the final in a path is a qualifier
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Qualifier {
    Crate(CrateId),
    Module(SourceFileId),
    Type(TopLevelName),
}

/// Resolve the qualifier at `components[index]` as seen from `file`, walking the same
/// namespaces `Resolver::lookup` does. `index` must not be the final component of a path.
#[allow(unused)] // used by ante-ls
pub fn resolve_path_qualifier<Db>(
    db: &Db, file: SourceFileId, components: &[(Name, Location)], index: usize,
) -> Option<Qualifier>
where
    Db: DbGet<GetCrateGraph> + DbGet<VisibleDefinitions> + DbGet<GetItem> + DbGet<ExportedTypes> + DbGet<Submodules>,
{
    if index + 1 >= components.len() {
        return None;
    }
    resolve_qualifier(db, file, components[..=index].iter().map(|(name, _)| &**name))
}

pub fn resolve_qualifier<'a, Db>(
    db: &Db, file: SourceFileId, names: impl IntoIterator<Item = &'a String>,
) -> Option<Qualifier>
where
    Db: DbGet<GetCrateGraph> + DbGet<VisibleDefinitions> + DbGet<GetItem> + DbGet<ExportedTypes> + DbGet<Submodules>,
{
    let mut names = names.into_iter().peekable();
    let mut current = None;

    // The first qualifier may name a dependency crate
    let crates = GetCrateGraph.get(db);
    if let Some(local_crate) = crates.get(&CrateId::LOCAL)
        && let Some(first) = names.peek()
        && let Some(crate_id) = local_crate.dependencies.iter().copied().find(|id| **first == crates[id].name)
    {
        current = Some(Qualifier::Crate(crate_id));
        names.next();
    }

    for name in names {
        current = Some(resolve_qualifier_child(db, file, name, current).ok()??);
    }
    current
}

/// Resolve one qualifier component within `current`.
/// `current = None` will resolve `name` in `current_file`.
/// Returns `Err(files)` if `name` is a submodule with multiple files.
fn resolve_qualifier_child<Db>(
    db: &Db, current_file: SourceFileId, name: &String, current: Option<Qualifier>,
) -> Result<Option<Qualifier>, Vec<Arc<PathBuf>>>
where
    Db: DbGet<GetCrateGraph> + DbGet<VisibleDefinitions> + DbGet<GetItem> + DbGet<ExportedTypes> + DbGet<Submodules>,
{
    match find_submodule(db, current_file, name, current) {
        Some(ModuleFile::Unique(submodule)) => Ok(Some(Qualifier::Module(submodule))),
        Some(ModuleFile::Ambiguous(files)) => Err(files),
        None => Ok(resolve_qualifier_item(db, current_file, name, current)),
    }
}

/// Resolve a qualifier component which is not a submodule of `current`
fn resolve_qualifier_item<Db>(
    db: &Db, current_file: SourceFileId, name: &String, current: Option<Qualifier>,
) -> Option<Qualifier>
where
    Db: DbGet<VisibleDefinitions> + DbGet<GetItem> + DbGet<ExportedTypes>,
{
    match current {
        None => {
            let visible = VisibleDefinitions(current_file).get(db);
            if let Some(&module_id) = visible.imported_modules.get(name) {
                return Some(Qualifier::Module(module_id));
            }

            let type_id = visible.definitions.get(name)?;
            let (item, _) = GetItem(type_id.top_level_item).get(db);
            matches!(&item.kind, TopLevelItemKind::TypeDefinition(_)).then_some(Qualifier::Type(*type_id))
        },
        Some(Qualifier::Type(_) | Qualifier::Crate(_)) => None,
        Some(Qualifier::Module(id)) => {
            let exported = ExportedTypes(id).get(db);
            exported.get(name).copied().map(Qualifier::Type)
        },
    }
}

/// Find the submodule `name` within `current`, which may be ambiguous.
/// `current = None` will find `name` in `current_file`
fn find_submodule<Db>(db: &Db, current_file: SourceFileId, name: &str, current: Option<Qualifier>) -> Option<ModuleFile>
where
    Db: DbGet<GetCrateGraph> + DbGet<Submodules>,
{
    match current {
        None => Submodules(current_file).get(db).get(name).cloned(),
        Some(Qualifier::Module(id)) => Submodules(id).get(db).get(name).cloned(),
        Some(Qualifier::Crate(crate_id)) => get_crate_module(db, crate_id, name),
        Some(Qualifier::Type(_)) => None,
    }
}

/// Retrieve the top-level module `name` of the given crate
fn get_crate_module(db: &impl DbGet<GetCrateGraph>, crate_id: CrateId, name: &str) -> Option<ModuleFile> {
    let crates = GetCrateGraph.get(db);
    let crate_ = crates.get(&crate_id)?;

    // TODO: This should be a relative lookup, not an absolute one in the current crate
    if let Some(module) = crate_.file_or_directory_module(std::path::Path::new(name)) {
        return Some(module);
    }

    // Fall back to absolute path
    let absolute = crate_.path.join(SRC_FOLDER).join(name).with_extension("an");
    crate_.source_files().get(&absolute).copied().map(ModuleFile::Unique)
}
