use std::collections::{BTreeMap, BTreeSet};

use crate::{
    diagnostics::Diagnostic,
    incremental::{
        self, CheckImports, DbHandle, ExportedDefinitions, ExportedTypes, ModuleFile, Parse, Resolve, TypeCheck,
        VisibleDefinitions,
    },
    name_resolution::{Origin, TraitMember, namespace::SourceFileId},
    parser::{
        cst::{Import, ImportItem, Name},
        ids::{TopLevelId, TopLevelName},
    },
};

use super::{get_module, is_implicit};

/// An import is used when the file refers to any part of an item it brings into scope, so
/// importing a type is used by naming one of its variants, and importing an effect by performing
/// one of its operations. A re-exported import is used by its export.
pub fn check_imports_impl(context: &CheckImports, db: &DbHandle) {
    incremental::enter_query();
    incremental::println(format_args!("Checking imports of {:?}", context.0));
    let parse = Parse(context.0).get(db);

    if !parse.cst.imports.is_empty() {
        let mut used_items = BTreeSet::new();
        let mut used_modules = BTreeSet::new();
        for item in &parse.cst.top_level_items {
            used_modules.extend(Resolve(item.id).get(db).used_imported_modules.iter().cloned());

            // This includes each origin name resolution found as well
            let checked = TypeCheck(item.id).get(db);
            let context = &checked.result.context;
            let paths = context.path_origins().map(|(_, origin)| origin);
            let names = context.name_origins().map(|(_, origin)| origin);
            used_items.extend(paths.chain(names).filter_map(origin_item));
        }

        if parse.cst.exports.is_some() {
            let exported = ExportedDefinitions(context.0).get(db);
            let members = exported.type_members.values().flat_map(|members| members.values());
            let types = ExportedTypes(context.0).get(db);
            let names = exported.definitions.values().chain(members).chain(types.values());
            used_items.extend(names.map(|name| name.top_level_item));
        }

        let visible_modules = &VisibleDefinitions(context.0).get(db).imported_modules;
        if context.0 == SourceFileId::prelude() {
            // Prelude module imports are implicitly visible to other files.
            used_modules.extend(visible_modules.keys().cloned());
        }
        for import in &parse.cst.imports {
            check_import(import, &used_items, &used_modules, visible_modules, db);
        }
    }

    incremental::exit_query();
}

fn origin_item(origin: Origin) -> Option<TopLevelId> {
    match origin {
        Origin::TopLevelDefinition(name)
        | Origin::EffectOperation { name, .. }
        | Origin::TraitMember(TraitMember { name, .. }) => Some(name.top_level_item),
        Origin::Local(_) | Origin::TypeResolution | Origin::ArgumentResolution | Origin::Builtin(_) => None,
    }
}

fn check_import(
    import: &Import, used_items: &BTreeSet<TopLevelId>, used_modules: &BTreeSet<Name>,
    visible_modules: &BTreeMap<Name, SourceFileId>, db: &DbHandle,
) {
    // Imports from an ambiguous module already have an error
    let file = match get_module(&import.crate_name, &import.module_path, db) {
        Some(ModuleFile::Unique(file)) => Some(file),
        Some(ModuleFile::Ambiguous(_)) => return,
        None => None,
    };
    let exported = file.map(|file| (ExportedDefinitions(file).get(db), ExportedTypes(file).get(db)));

    let module_name = import.module_name().map(|name| Name::new(name.to_owned()));
    let is_used = |name: &TopLevelName| used_items.contains(&name.top_level_item);
    // A module that could not be imported already has an error
    let module_unused = |name: &Name| visible_modules.contains_key(name) && !used_modules.contains(name);

    for (item, location) in &import.items {
        let unused = match (item, &exported) {
            (ImportItem::Name(name), Some((definitions, types))) => {
                let members = definitions.type_members.values().filter_map(|members| members.get(name));
                let items = definitions.definitions.get(name).into_iter().chain(types.get(name)).chain(members);
                let mut items = items.peekable();
                // A name the file does not export is a submodule of it
                if items.peek().is_some() { !items.any(is_used) } else { module_unused(name) }
            },
            // The path is not a file, so each name is a submodule of it
            (ImportItem::Name(name), None) => module_unused(name),
            (ImportItem::Type, Some((definitions, types))) => {
                let Some(name) = &module_name else { continue };
                let mut items = definitions.definitions.get(name).into_iter().chain(types.get(name)).peekable();
                // A missing type already has an error
                items.peek().is_some() && !items.any(is_used)
            },
            (ImportItem::Impl, Some((definitions, _))) => {
                !definitions.definitions.values().any(|name| is_used(name) && is_implicit(*name, db))
            },
            (ImportItem::Module, _) => module_name.as_ref().is_none_or(module_unused),
            // `type` and `impl` need a file to import from, so these already have an error
            (ImportItem::Type | ImportItem::Impl, None) => false,
        };

        if unused {
            let name = crate::paths::format_module_path(&import.crate_name, &import.module_path, &item.to_string());
            db.accumulate(Diagnostic::UnusedImport { name, location: location.clone() });
        }
    }
}
