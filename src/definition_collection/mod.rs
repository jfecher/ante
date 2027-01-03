use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    diagnostics::{Diagnostic, Location},
    incremental::{
        self, AllDefinitions, AllTypes, DbHandle, Definitions, ExportedDefinitions, ExportedTypes, GetImports,
        IsImplicitItem, LocalExportedDefinitions, LocalExportedTypes, ModuleFile, Parse, Submodules, TypeDefinitions,
        TypeMembers, ValidateExports, VisibleDefinitions, VisibleDefinitionsResult, VisibleTypes, VisibleVariants,
    },
    name_resolution::namespace::SourceFileId,
    parser::{
        ParseResult,
        context::TopLevelContext,
        cst::{Import, ItemName, Literal, Name, Pattern, TopLevelItemKind, TypeDefinition, TypeDefinitionBody},
        ids::{NameId, PatternId, TopLevelId, TopLevelName},
    },
    type_inference::kinds::Kind,
};

pub mod unused_imports;
pub mod visible_implicits;

/// Collect all definitions which should be visible to expressions within this file.
/// This includes all top-level definitions within this file, as well as any imported ones.
pub fn visible_definitions_impl(context: &VisibleDefinitions, db: &DbHandle) -> Arc<VisibleDefinitionsResult> {
    incremental::enter_query();
    incremental::println(format_args!("Collecting visible definitions in {:?}", context.0));

    let mut visible = AllDefinitions(context.0).get(db).as_ref().clone();

    // This should always be cached. Ignoring errors here since they should already be
    // included in ExportedDefinitions' errors
    let ast = Parse(context.0).get(db);

    // Each item imported from a module which re-exports it
    let mut reexported = std::collections::BTreeSet::new();
    for import in &ast.cst.imports {
        // Ignore errors from imported files. We want to only collect errors
        // from this file. Otherwise we'll duplicate errors.
        let import_file_id = match get_module(&import.crate_name, &import.module_path, db) {
            Some(ModuleFile::Unique(id)) => id,
            Some(ModuleFile::Ambiguous(files)) => {
                push_ambiguous_module_error(import, &import.module_path, files, import.location.clone(), db);
                continue;
            },
            None => {
                // The final segment may name a submodule rather than an item, e.g. `import Std.Collections.Vec`
                resolve_submodule_imports(import, &mut visible, db);
                continue;
            },
        };
        let exported = ExportedDefinitions(import_file_id).get(db);
        let exported_types = ExportedTypes(import_file_id).get(db);

        // `import Foo.Bar.module` imports the module `Foo.Bar` itself, as `import Foo.Bar` does
        if import.module_item().is_some()
            && let Some(module_name) = import.module_name()
        {
            visible.imported_modules.insert(Arc::new(module_name.to_owned()), import_file_id);
        }

        // `import Foo.Bar.type` imports the type `Bar`, but not the module `Foo.Bar`
        if let Some((type_name, location)) = import.imported_type() {
            let name = Arc::new(type_name.to_owned());

            if !exported_types.contains_key(&name) {
                let module = import.module_path.clone();
                let location = location.clone();
                db.accumulate(Diagnostic::NoTypeNamedAfterModule { name, module, location });
            }
        }

        for (exported_name, exported_id) in &exported.definitions {
            // Check if this matches the name of any imported item
            let by_name = import.names().find(|(name, _)| *name == exported_name);
            let by_keyword = keyword_item_for(import, exported_name, *exported_id, Namespace::Definitions, db);
            if by_name.is_none() && by_keyword.is_none() {
                continue;
            }
            // Naming an item that `type` or `impl` already imports is a duplicate import
            if let (Some((name, name_location)), Some(keyword_location)) = (by_name, by_keyword) {
                let name = name.clone();
                let first_location = keyword_location.clone();
                let second_location = name_location.clone();
                db.accumulate(Diagnostic::ImportedNameAlreadyInScope { name, first_location, second_location });
            }
            // An impl may be re-exported by other modules than its own
            let reexport = exported_id.top_level_item.source_file != import_file_id;
            if let Some(existing) = visible.definitions.get(exported_name) {
                if by_name.is_none() && existing == exported_id && (reexport || reexported.contains(existing)) {
                    continue;
                }
                // This reports the location the item was defined in, not the location it was imported at.
                // I could improve this but instead I'll leave it as an exercise for the reader!
                let first_location = existing.location(db);
                let second_location = import.location.clone();
                let name = exported_name.clone();
                db.accumulate(Diagnostic::ImportedNameAlreadyInScope { name, first_location, second_location });
            } else {
                if reexport {
                    reexported.insert(*exported_id);
                }
                visible.definitions.insert(exported_name.clone(), *exported_id);
            }
        }

        // Import variants as if they were defined in their parent module
        for members in exported.type_members.values() {
            for (exported_name, exported_id) in members {
                if !import.imports_name(exported_name) {
                    continue;
                }
                if !visible.definitions.contains_key(exported_name) {
                    visible.definitions.insert(exported_name.clone(), *exported_id);
                }
            }
        }

        // Report errors for any explicitly requested items not found in the module
        for (name, item_location) in import.names() {
            if let Some(module) = exported.imported_modules.get(name) {
                visible.imported_modules.insert(name.clone(), *module);
                continue;
            }

            let found = exported.definitions.contains_key(name)
                || exported_types.contains_key(name)
                || exported.type_members.values().any(|m| m.contains_key(name));

            if !found {
                // `import Std.IO.File` may name the `IO/File.an` submodule of the `IO.an` file module
                match Submodules(import_file_id).get(db).get(name.as_str()) {
                    Some(ModuleFile::Unique(submodule)) => {
                        visible.imported_modules.insert(name.clone(), *submodule);
                        continue;
                    },
                    Some(ModuleFile::Ambiguous(files)) => {
                        let module = import.module_path.join(name.as_str());
                        push_ambiguous_module_error(import, &module, files.clone(), item_location.clone(), db);
                        continue;
                    },
                    None => (),
                }

                // Check if the name exists but isn't exported
                let all_defs = AllDefinitions(import_file_id).get(db);
                let exists_in_all = all_defs.definitions.contains_key(name)
                    || AllTypes(import_file_id).get(db).contains_key(name)
                    || all_defs.type_members.values().any(|m| m.contains_key(name));

                let name = name.clone();
                let module = import.module_path.clone();
                let location = item_location.clone();

                if exists_in_all {
                    db.accumulate(Diagnostic::ItemNotExported { name, module, location });
                } else {
                    db.accumulate(Diagnostic::UnknownImportItem { name, module, location });
                }
            }
        }
    }

    // If this file is not the Prelude, implicitly import the Prelude.
    // Skip any names that are imported elsewhere instead of erroring.
    if context.0 != SourceFileId::prelude() {
        let prelude = ExportedDefinitions(SourceFileId::prelude()).get(db);
        for (exported_name, exported_id) in &prelude.definitions {
            visible.definitions.entry(exported_name.clone()).or_insert(*exported_id);
        }
        for (id, members) in &prelude.type_members {
            visible.type_members.entry(*id).or_default().extend(members.iter().map(|(k, v)| (k.clone(), *v)));
        }
        for (name, module) in &prelude.imported_modules {
            visible.imported_modules.entry(name.clone()).or_insert(*module);
        }
    }

    incremental::exit_query();
    Arc::new(visible)
}

/// If there's a `type` or `impl` import item  in the import list which applies to the given
/// exported item `id`, return the location of that import item.
fn keyword_item_for<'a>(
    import: &'a Import, name: &Name, id: TopLevelName, namespace: Namespace, db: &DbHandle,
) -> Option<&'a Location> {
    let by_type = import.imported_type().filter(|(type_name, _)| *type_name == name.as_str());
    by_type.map(|(_, location)| location).or_else(|| {
        // Only definitions can be implicit
        import.impl_item().filter(|_| matches!(namespace, Namespace::Definitions) && is_implicit(id, db))
    })
}

fn is_implicit(name: TopLevelName, db: &DbHandle) -> bool {
    IsImplicitItem(name.top_level_item).get(db)
}

fn push_no_such_file_error(import: &Import, location: Location, db: &DbHandle) {
    let module_name = import.module_path.clone();
    let crate_name = import.crate_name.clone();
    db.accumulate(Diagnostic::UnknownImportFile { crate_name, module_name, location })
}

fn push_ambiguous_module_error(
    import: &Import, module_path: &Path, files: Vec<Arc<PathBuf>>, location: Location, db: &DbHandle,
) {
    let module = crate::paths::dotted_module_path(&import.crate_name, module_path);
    db.accumulate(Diagnostic::AmbiguousModule { module, files, location })
}

/// Find the file module at `module_path` in the given crate
fn get_module(target_crate_name: &str, module_path: &Path, db: &DbHandle) -> Option<ModuleFile> {
    let crate_ = incremental::crate_named(db, target_crate_name)?;
    crate_.module(&module_path.with_extension("an"))
}

/// Find the file module at `module_path` in the given crate, if it is not ambiguous
fn get_file_id(target_crate_name: &str, module_path: &Path, db: &DbHandle) -> Option<SourceFileId> {
    get_module(target_crate_name, module_path, db)?.unique()
}

/// When an import's module path is not a file, try resolving each imported item as a submodule
/// of that path instead. E.g. `import Std.IO` resolves IO as the IO.an submodule in the Std crate.
fn resolve_submodule_imports(import: &Import, visible: &mut VisibleDefinitionsResult, db: &DbHandle) {
    let Some(crate_) = incremental::crate_named(db, &import.crate_name) else {
        push_no_such_file_error(import, import.location.clone(), db);
        return;
    };

    // `type` and `impl` both need a file module to import from
    if let Some(location) = import.type_item().or(import.impl_item()) {
        push_no_such_file_error(import, location.clone(), db);
    }

    // `module` may still name a directory
    if let Some(location) = import.module_item() {
        match (crate_.module(&import.module_path), import.module_name()) {
            (Some(ModuleFile::Unique(file_id)), Some(name)) => {
                visible.imported_modules.insert(Arc::new(name.to_owned()), file_id);
            },
            (Some(ModuleFile::Ambiguous(files)), _) => {
                push_ambiguous_module_error(import, &import.module_path, files, location.clone(), db)
            },
            _ => push_no_such_file_error(import, location.clone(), db),
        }
    }

    for (item_name, item_location) in import.names() {
        let child = import.module_path.join(item_name.as_str());
        match crate_.file_or_directory_module(&child) {
            Some(ModuleFile::Unique(file_id)) => {
                visible.imported_modules.insert(item_name.clone(), file_id);
            },
            Some(ModuleFile::Ambiguous(files)) => {
                push_ambiguous_module_error(import, &child, files, item_location.clone(), db)
            },
            None => push_no_such_file_error(import, item_location.clone(), db),
        }
    }
}

pub fn visible_variants_impl(context: &VisibleVariants, db: &DbHandle) -> Arc<BTreeMap<Name, Option<TopLevelName>>> {
    incremental::enter_query();
    let visible = VisibleDefinitions(context.0).get(db);
    let mut variants = BTreeMap::new();
    let mut add = |members: &Definitions| {
        for (name, variant) in members {
            let entry = variants.entry(name.clone()).or_insert(Some(*variant));
            if *entry != Some(*variant) {
                *entry = None;
            }
        }
    };
    visible.type_members.values().for_each(&mut add);

    for typ in VisibleTypes(context.0).get(db).values() {
        let id = typ.top_level_item;
        if !visible.type_members.contains_key(&id)
            && let Some(members) = ExportedDefinitions(id.source_file).get(db).type_members.get(&id)
        {
            add(members);
        }
    }
    incremental::exit_query();
    Arc::new(variants)
}

pub fn visible_types_impl(context: &VisibleTypes, db: &DbHandle) -> Arc<TypeDefinitions> {
    incremental::enter_query();
    incremental::println(format_args!("Collecting visible types in {:?}", context.0));

    let all = AllTypes(context.0).get(db);

    // This should always be cached. Ignoring errors here since they should already be
    // included in ExportedTypes' errors
    let ast = Parse(context.0).get(db);

    if ast.cst.imports.is_empty() {
        incremental::exit_query();
        return all;
    }

    let mut definitions = (*all).clone();
    for import in &ast.cst.imports {
        // Ignore errors from imported files. We want to only collect errors
        // from this file. Otherwise we'll duplicate errors.
        let Some(import_file_id) = get_file_id(&import.crate_name, &import.module_path, db) else {
            continue;
        };
        let exports = ExportedTypes(import_file_id).get(db);

        for (exported_name, exported_id) in exports.iter() {
            if !import.imports_name(exported_name)
                && keyword_item_for(import, exported_name, *exported_id, Namespace::Types, db).is_none()
            {
                continue;
            }
            if let Some(existing) = definitions.get(exported_name) {
                // This reports the location the item was defined in, not the location it was imported at.
                // I could improve this but instead I'll leave it as an exercise for the reader!
                let first_location = existing.location(db);
                let second_location = import.location.clone();
                let name = exported_name.clone();
                db.accumulate(Diagnostic::ImportedNameAlreadyInScope { name, first_location, second_location });
            } else {
                definitions.insert(exported_name.clone(), *exported_id);
            }
        }
    }

    incremental::exit_query();
    Arc::new(definitions)
}

pub(crate) fn kind_of_type_definition(definition: &TypeDefinition) -> Kind {
    use std::num::NonZeroUsize;
    // The parser may have stopped partway through the generics, so any arguments are accepted
    if matches!(definition.body, crate::parser::cst::TypeDefinitionBody::Error) {
        return Kind::Error;
    }
    let result = if definition.kind.is_effect() { Kind::Effect } else { Kind::Type };
    let n = definition.generics.len();
    if n == 0 {
        result
    } else if definition.generics.iter().all(|p| p.kind.is_none()) {
        // Common case: all generics default to Kind::Type, no allocation needed.
        Kind::TypeConstructorSimple { arity: NonZeroUsize::new(n).unwrap(), result: Box::new(result) }
    } else {
        let kinds = definition.generics.iter().map(kind_of_generic_param).collect();
        Kind::TypeConstructorComplex { params: kinds, result: Box::new(result) }
    }
}

pub(crate) fn kind_of_generic_param(param: &crate::parser::cst::GenericParam) -> Kind {
    use crate::parser::cst::KindAnnotation;
    match param.kind {
        None | Some(KindAnnotation::Type) => Kind::Type,
        Some(KindAnnotation::U32) => Kind::U32,
        Some(KindAnnotation::Place) => Kind::Place,
        Some(KindAnnotation::Effect) => Kind::Effect,
    }
}

/// Insert `(name, TopLevelName)` into `map`, accumulating a `NameAlreadyInScope`
/// diagnostic if the name was already present.
fn insert_unique_name(
    db: &DbHandle, map: &mut Definitions, item_id: TopLevelId, name_id: NameId, context: &TopLevelContext,
) {
    let name = &context.names[name_id];
    if let Some(existing) = map.get(name) {
        let first_location = existing.location(db);
        let second_location = context.name_locations[name_id].clone();
        let name = name.clone();
        db.accumulate(Diagnostic::NameAlreadyInScope { name, first_location, second_location });
    } else {
        map.insert(name.clone(), TopLevelName::new(item_id, name_id));
    }
}

/// Collect all type definitions within a file (unfiltered by export list).
pub fn all_types_impl(context: &AllTypes, db: &DbHandle) -> Arc<TypeDefinitions> {
    incremental::enter_query();
    incremental::println(format_args!("Collecting all types in {:?}", context.0));

    let result = Parse(context.0).get(db);
    let mut definitions = TypeDefinitions::default();

    // Collect each definition, issuing an error if there is a duplicate name (imports are not counted)
    for item in result.cst.top_level_items.iter() {
        let item_context = &result.top_level_data[&item.id];

        // Trait/effect definitions are desugared into TypeDefinitions by `GetItem`, so treat them
        // as types here without needing the desugar step.
        let type_name = match &item.kind {
            TopLevelItemKind::TypeDefinition(definition) => definition.name,
            TopLevelItemKind::TraitDefinition(def) | TopLevelItemKind::EffectDefinition(def) => def.name,
            _ => continue,
        };

        insert_unique_name(db, &mut definitions, item.id, type_name, item_context);
    }

    incremental::exit_query();
    Arc::new(definitions)
}

/// What a file exports itself, through its `export` clause and `#pub`.
/// Any qualified names refer to union variants or trait members.
struct ExportSet<'a> {
    names: HashSet<&'a Name>,
    /// `(type name, member name)` pairs.
    qualified: HashSet<(&'a Name, &'a Name)>,
    pub_items: HashSet<TopLevelId>,
}

/// Build the set of items this file exports through its `export` clause and `#pub`
fn build_export_set(parse: &ParseResult) -> ExportSet {
    let mut set = ExportSet { names: HashSet::new(), qualified: HashSet::new(), pub_items: pub_items(parse) };
    for entry in parse.cst.exports.iter().flatten() {
        match &entry.qualifier {
            Some((qualifier, _)) => {
                set.qualified.insert((qualifier, &entry.name));
            },
            None => {
                set.names.insert(&entry.name);
            },
        }
    }
    set
}

fn pub_items(parse: &ParseResult) -> HashSet<TopLevelId> {
    let items = parse.cst.top_level_items.iter();
    items.filter(|item| item.is_pub()).map(|item| item.id).collect()
}

impl ExportSet<'_> {
    /// The items of `local` which are marked `#pub` or named in the `export` clause
    fn filter(&self, local: &BTreeMap<Name, TopLevelName>) -> BTreeMap<Name, TopLevelName> {
        let exported = |(name, item): &(&Name, &TopLevelName)| {
            self.names.contains(name) || self.pub_items.contains(&item.top_level_item)
        };
        local.iter().filter(exported).map(|(name, item)| (name.clone(), *item)).collect()
    }
}

/// Collect the type definitions this file defines and exports
pub fn local_exported_types_impl(context: &LocalExportedTypes, db: &DbHandle) -> Arc<TypeDefinitions> {
    incremental::enter_query();
    let types = AllTypes(context.0).get(db);
    let parse = Parse(context.0).get(db);

    // If we knew on the export itself whether each item was a type or not we could skip
    // the AllTypes query and only require the export itself. Union variants & type constructors
    // make this impossible with Ante' current syntax however.
    let result = build_export_set(&parse).filter(&types);

    incremental::exit_query();
    Arc::new(result)
}

/// Collect the type definitions this file exports, which are those marked `#pub` and those in its export list.
pub fn exported_types_impl(context: &ExportedTypes, db: &DbHandle) -> Arc<TypeDefinitions> {
    incremental::enter_query();
    let local = LocalExportedTypes(context.0).get(db);
    let parse = Parse(context.0).get(db);

    let result = if reexported_names(&parse).next().is_none() {
        local
    } else {
        let mut types = local.as_ref().clone();
        add_reexports(db, context.0, &parse, &mut types, Namespace::Types);
        Arc::new(types)
    };

    incremental::exit_query();
    result
}

/// Collect all definitions within a file (unfiltered by export list).
pub fn all_definitions_impl(context: &AllDefinitions, db: &DbHandle) -> Arc<VisibleDefinitionsResult> {
    incremental::enter_query();
    incremental::println(format_args!("Collecting all definitions in {:?}", context.0));

    let result = Parse(context.0).get(db);
    let mut declarer = Declarer::new(db);

    // Collect each definition, issuing an error if there is a duplicate name (imports are not counted)
    for item in result.cst.top_level_items.iter() {
        let data = &result.top_level_data[&item.id];
        match item.kind.name() {
            ItemName::Single(name) => declarer.declare_single(name, item.id, data),
            ItemName::Pattern(pattern) => declarer.declare_names_in_pattern(pattern, item.id, data),
            ItemName::None => (),
        }

        let mut declare_type_member = |type_name, item_name| {
            let context = &result.top_level_data[&item.id];
            declarer.declare_type_member(type_name, item_name, item.id, context);
        };

        // Declare internal items
        // TODO: all internal items use the same TopLevelId from their parent TopLevelItemKind.
        // E.g. enum variant's use the type's TopLevelId. We'll need a separate id for each to
        // differentiate them.
        match &item.kind {
            TopLevelItemKind::TypeDefinition(type_definition) => {
                if let TypeDefinitionBody::Enum(variants, _) = &type_definition.body {
                    for (name, _) in variants {
                        declare_type_member(type_definition.name, *name);
                    }
                }
            },
            TopLevelItemKind::TraitDefinition(ability) | TopLevelItemKind::EffectDefinition(ability) => {
                for declaration in &ability.body {
                    declare_type_member(ability.name, declaration.name);
                }
            },
            _ => (),
        }

        // Ability methods are callable as free identifiers without qualifying by the ability name,
        // so also expose them in the regular definitions namespace.
        if let TopLevelItemKind::TraitDefinition(ability) | TopLevelItemKind::EffectDefinition(ability) = &item.kind {
            let ctx = &result.top_level_data[&item.id];
            for declaration in &ability.body {
                declarer.declare_single(declaration.name, item.id, ctx);
            }
        }
    }

    incremental::exit_query();
    Arc::new(VisibleDefinitionsResult {
        definitions: declarer.definitions,
        type_members: declarer.type_members,
        imported_modules: BTreeMap::new(),
    })
}

/// Collect the definitions this file defines and exports.
/// A `#pub` type exports each of its members as well.
pub fn local_exported_definitions_impl(
    context: &LocalExportedDefinitions, db: &DbHandle,
) -> Arc<VisibleDefinitionsResult> {
    incremental::enter_query();
    let all = AllDefinitions(context.0).get(db);
    let parse = Parse(context.0).get(db);
    let export_set = build_export_set(&parse);

    let definitions = export_set.filter(&all.definitions);

    let qualified: HashSet<(TopLevelId, &Name)> = export_set
        .qualified
        .iter()
        .filter_map(|(type_name, member)| {
            let type_id = all.definitions.get(*type_name)?;
            Some((type_id.top_level_item, *member))
        })
        .collect();

    let members = all.type_members.iter().map(|(type_id, members)| {
        let filtered = members
            .iter()
            .filter(|(name, _)| export_set.pub_items.contains(type_id) || qualified.contains(&(*type_id, *name)))
            .map(|(k, v)| (k.clone(), *v))
            .collect::<BTreeMap<_, _>>();
        (*type_id, filtered)
    });
    let type_members = members.filter(|(_, members)| !members.is_empty()).collect();

    incremental::exit_query();
    Arc::new(VisibleDefinitionsResult { definitions, type_members, imported_modules: BTreeMap::new() })
}

/// Collect the definitions this file exports, which are those it defines and exports
/// along with any imports named in its export list.
pub fn exported_definitions_impl(context: &ExportedDefinitions, db: &DbHandle) -> Arc<VisibleDefinitionsResult> {
    incremental::enter_query();
    let local = LocalExportedDefinitions(context.0).get(db);
    let parse = Parse(context.0).get(db);

    let result = if reexported_names(&parse).next().is_none() {
        local
    } else {
        let mut exported = local.as_ref().clone();
        add_reexports(db, context.0, &parse, &mut exported.definitions, Namespace::Definitions);
        exported.imported_modules = reexported_names(&parse)
            .filter_map(|name| {
                let module = find_module_in_imports(db, &parse, name, &mut vec![context.0])?;
                Some((name.clone(), module))
            })
            .collect();
        Arc::new(exported)
    };

    incremental::exit_query();
    result
}

/// The unqualified names in this file's `export` clause. These are the only ones able to re-export an import.
fn reexported_names(parse: &ParseResult) -> impl Iterator<Item = &Name> {
    let exports = parse.cst.exports.iter().flatten();
    exports.filter(|entry| entry.qualifier.is_none()).map(|entry| &entry.name)
}

/// Add the imported item each name in this file's `export` clause refers to, unless the file defines it itself
fn add_reexports(
    db: &DbHandle, file: SourceFileId, parse: &ParseResult, exports: &mut BTreeMap<Name, TopLevelName>,
    namespace: Namespace,
) {
    for name in reexported_names(parse) {
        if !exports.contains_key(name)
            && let Some(found) = find_in_imports(db, parse, name, namespace, &mut vec![file])
        {
            exports.insert(name.clone(), found);
        }
    }
}

#[derive(Copy, Clone)]
enum Namespace {
    Definitions,
    Types,
}

/// Find the item `name` refers to when imported from `file`, following any chain of re-exports.
fn find_exported(
    db: &DbHandle, file: SourceFileId, name: &Name, namespace: Namespace, visited: &mut Vec<SourceFileId>,
) -> Option<TopLevelName> {
    if visited.contains(&file) {
        return None;
    }
    visited.push(file);

    let local = match namespace {
        Namespace::Types => LocalExportedTypes(file).get(db).get(name).copied(),
        Namespace::Definitions => {
            let local = LocalExportedDefinitions(file).get(db);
            // Variants are importable by name if they're exported
            let mut members = local.type_members.values();
            local.definitions.get(name).copied().or_else(|| members.find_map(|members| members.get(name).copied()))
        },
    };
    if local.is_some() {
        return local;
    }

    let parse = Parse(file).get(db);
    if reexported_names(&parse).any(|listed| listed == name) {
        find_in_imports(db, &parse, name, namespace, visited)
    } else {
        None
    }
}

/// Search each of this file's imports which import `name` for the item it refers to.
fn find_in_imports(
    db: &DbHandle, parse: &ParseResult, name: &Name, namespace: Namespace, visited: &mut Vec<SourceFileId>,
) -> Option<TopLevelName> {
    for import in &parse.cst.imports {
        let by_name = import.imports_name(name);
        if !by_name && import.type_item().is_none() && import.impl_item().is_none() {
            continue;
        }
        let Some(import_file) = get_file_id(&import.crate_name, &import.module_path, db) else { continue };
        if let Some(found) = find_exported(db, import_file, name, namespace, visited)
            && (by_name || keyword_item_for(import, name, found, namespace, db).is_some())
        {
            return Some(found);
        }
    }
    None
}

/// Find the module `name` refers to when imported from `file`, following any chain of re-exports.
/// Modules are only re-exported by an explicit `export` clause naming them.
fn find_exported_module(
    db: &DbHandle, file: SourceFileId, name: &Name, visited: &mut Vec<SourceFileId>,
) -> Option<SourceFileId> {
    if visited.contains(&file) {
        return None;
    }
    visited.push(file);

    let parse = Parse(file).get(db);
    if !reexported_names(&parse).any(|listed| listed == name) {
        return None;
    }
    find_module_in_imports(db, &parse, name, visited)
}

/// Search each of this file's imports for the module named `name` that it brings into scope.
fn find_module_in_imports(
    db: &DbHandle, parse: &ParseResult, name: &Name, visited: &mut Vec<SourceFileId>,
) -> Option<SourceFileId> {
    parse.cst.imports.iter().find_map(|import| imported_module(db, import, name, visited))
}

/// The module named `name` which `import` brings into scope, if any.
/// This only looks at the import itself and the crate graph so that modules importing each other
/// can still ask which modules the other exports.
fn imported_module(
    db: &DbHandle, import: &Import, name: &Name, visited: &mut Vec<SourceFileId>,
) -> Option<SourceFileId> {
    let crate_ = incremental::crate_named(db, &import.crate_name)?;

    if import.module_item().is_some() && import.module_name() == Some(name.as_str()) {
        return crate_.file_or_directory_module(&import.module_path)?.unique();
    }
    if !import.imports_name(name) {
        return None;
    }
    match crate_.module(&import.module_path.with_extension("an")) {
        Some(ModuleFile::Unique(file)) => find_exported_module(db, file, name, visited)
            .or_else(|| Submodules(file).get(db).get(name.as_str())?.unique()),
        Some(ModuleFile::Ambiguous(_)) => None,
        None => crate_.file_or_directory_module(&import.module_path.join(name.as_str()))?.unique(),
    }
}

/// Verify every name listed in this file's `export` statement is actually defined or imported
/// here, issuing `ExportedItemNotFound` diagnostics if not.
pub fn validate_exports_impl(context: &ValidateExports, db: &DbHandle) {
    incremental::enter_query();
    incremental::println(format_args!("Validating exports of {:?}", context.0));
    let parse = Parse(context.0).get(db);

    if let Some(exports) = &parse.cst.exports {
        let defs = AllDefinitions(context.0).get(db);
        let types = AllTypes(context.0).get(db);
        let import_names: HashSet<&Name> = parse.cst.imports.iter().flat_map(|i| i.names().map(|(n, _)| n)).collect();

        let exported_modules = &ExportedDefinitions(context.0).get(db).imported_modules;
        let is_imported = |name: &Name| {
            import_names.contains(name)
                || exported_modules.contains_key(name)
                || [Namespace::Definitions, Namespace::Types]
                    .into_iter()
                    .any(|namespace| find_in_imports(db, &parse, name, namespace, &mut vec![context.0]).is_some())
        };

        let pub_items = pub_items(&parse);

        for entry in exports {
            match &entry.qualifier {
                Some((qualifier, qualifier_location)) => match defs.definitions.get(qualifier) {
                    Some(type_id) => {
                        let has_member =
                            defs.type_members.get(&type_id.top_level_item).is_some_and(|m| m.contains_key(&entry.name));
                        if !has_member {
                            let name = entry.name.clone();
                            let location = entry.location.clone();
                            db.accumulate(Diagnostic::ExportedItemNotFound { name, location });
                        } else if pub_items.contains(&type_id.top_level_item) {
                            let name = entry.name.clone();
                            let location = entry.location.clone();
                            db.accumulate(Diagnostic::RedundantExport { name, location });
                        }
                    },
                    None => {
                        let name = qualifier.clone();
                        let location = qualifier_location.clone();
                        db.accumulate(Diagnostic::ExportedItemNotFound { name, location });
                    },
                },
                None => match defs.definitions.get(&entry.name).or_else(|| types.get(&entry.name)) {
                    Some(local) if pub_items.contains(&local.top_level_item) => {
                        let name = entry.name.clone();
                        let location = entry.location.clone();
                        db.accumulate(Diagnostic::RedundantExport { name, location });
                    },
                    Some(_) => (),
                    None if is_imported(&entry.name) => (),
                    None => {
                        let name = entry.name.clone();
                        let location = entry.location.clone();
                        let owner = defs.type_members.iter().find(|(_, m)| m.contains_key(&name));
                        match owner.and_then(|(type_id, _)| type_name_of(&parse, *type_id)) {
                            Some(type_name) => {
                                db.accumulate(Diagnostic::VariantExportRequiresType { name, type_name, location });
                            },
                            None => db.accumulate(Diagnostic::ExportedItemNotFound { name, location }),
                        }
                    },
                },
            }
        }
    }

    incremental::exit_query();
}

/// The declared name of a type, trait, or effect item.
fn type_name_of(parse: &ParseResult, type_id: TopLevelId) -> Option<Name> {
    let item = parse.cst.top_level_items.iter().find(|item| item.id == type_id)?;
    let name_id = match &item.kind {
        TopLevelItemKind::TypeDefinition(definition) => definition.name,
        TopLevelItemKind::TraitDefinition(def) | TopLevelItemKind::EffectDefinition(def) => def.name,
        _ => return None,
    };
    Some(parse.top_level_data[&type_id].names[name_id].clone())
}

struct Declarer<'local, 'db> {
    definitions: Definitions,
    type_members: TypeMembers,
    db: &'local DbHandle<'db>,
}

impl<'local, 'db> Declarer<'local, 'db> {
    fn new(db: &'local DbHandle<'db>) -> Self {
        Self { definitions: Default::default(), type_members: Default::default(), db }
    }

    /// This is only called in top-level patterns since that is all definition
    /// collection is concerned with.
    fn declare_names_in_pattern(&mut self, pattern: PatternId, id: TopLevelId, context: &TopLevelContext) {
        match &context.patterns[pattern] {
            Pattern::Error => (),
            // No variables in a unit literal to declare
            Pattern::Literal(Literal::Unit) => (),
            Pattern::Literal(_) => {
                let location = context.pattern_locations[pattern].clone();
                self.db.accumulate(Diagnostic::LiteralUsedAsName { location });
            },
            Pattern::Variable(name) => self.declare_single(*name, id, context),
            Pattern::Constructor(_, args) => {
                for arg in args {
                    self.declare_names_in_pattern(*arg, id, context);
                }
            },
            Pattern::ConstructorRest(_, args, name) => {
                for arg in args {
                    self.declare_names_in_pattern(*arg, id, context);
                }
                if let Some(name) = name {
                    self.declare_single(*name, id, context);
                }
            },
            Pattern::TypeAnnotation(pattern, _) => {
                self.declare_names_in_pattern(*pattern, id, context);
            },
            // `declare_names_in_pattern` is only for top-level patterns, which must be irrefutable
            Pattern::Or(_) => {
                let location = context.pattern_locations[pattern].clone();
                self.db.accumulate(Diagnostic::OrInIrrefutablePattern { location });
            },
            Pattern::Alias(name, pattern) => {
                self.declare_single(*name, id, context);
                self.declare_names_in_pattern(*pattern, id, context);
            },
        }
    }

    fn declare_single(&mut self, name_id: NameId, id: TopLevelId, context: &TopLevelContext) {
        self.declare_single_helper(name_id, id, context, |this| &mut this.definitions);
    }

    fn declare_single_helper(
        &mut self, name_id: NameId, id: TopLevelId, context: &TopLevelContext,
        definitions: impl Fn(&mut Self) -> &mut Definitions,
    ) {
        insert_unique_name(self.db, definitions(self), id, name_id, context);
    }

    /// Declare a variant or trait member in the namespace of the type declaring it
    fn declare_type_member(
        &mut self, type_name_id: NameId, item_name_id: NameId, id: TopLevelId, context: &TopLevelContext,
    ) {
        let type_name = &context.names[type_name_id];
        if let Some(owner) = self.definitions.get(type_name) {
            let owner = owner.top_level_item;
            self.declare_single_helper(item_name_id, id, context, |this| this.type_members.entry(owner).or_default());
        }
    }
}

/// Collects the file names of all imports within this file.
pub fn get_imports_impl(context: &GetImports, db: &DbHandle) -> Vec<(Arc<PathBuf>, Location)> {
    incremental::enter_query();
    incremental::println(format_args!("Collecting imports of {:?}", context.0));

    // Ignore parse errors for now, we can report them later
    let result = Parse(context.0).get(db);
    let mut imports = Vec::new();

    // Collect each definition, issuing an error if there is a duplicate name (imports are not counted)
    for import in result.cst.imports.iter() {
        // We don't care about duplicate imports.
        // This method is only used for finding input files and the top-level
        // will filter out any repeats.
        imports.push((import.module_path.clone(), import.location.clone()));
    }

    incremental::exit_query();
    imports
}
