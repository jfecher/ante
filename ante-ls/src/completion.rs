use std::collections::{BTreeMap, BTreeSet, HashSet};

use ante::incremental::{
    Db, GetCrateGraph, GetItem, GetItemRaw, Parse, RawItem, Resolve, Submodules, TypeCheck, VisibleDefinitions,
    VisibleTypes,
};
use ante::name_resolution::namespace::SourceFileId;
use ante::name_resolution::{resolve_qualifier, Origin, Qualifier};
use ante::parser::context::TopLevelContext;
use ante::parser::cst::{Expr, Name};
use ante::parser::ids::{NameId, TopLevelId, TopLevelName};
use ante::type_inference::dependency_graph::TypeCheckResult;
use ante::type_inference::types::Type;
use ropey::Rope;

use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, CompletionItemLabelDetails};

use crate::auto_import::{build_import_edit, for_each_export, for_each_other_module, Candidate, ItemKind};
use crate::util::{format_doc_comments, qualifier_before, typed_name};

/// Minimum number of characters the user must have typed before we start
/// suggesting out-of-scope items for auto-import candidates. A value of 0/1 would mean
/// we'd be flooding the completion list with hundreds of stdlib names.
const MIN_AUTO_IMPORT_PREFIX: usize = 3;

/// Collect completion candidates for `byte_offset` in `file_id`.
///
/// Returns the full candidate set: in-scope top-level definitions, types,
/// imported modules, and locals from the enclosing top-level item.
/// Closely matching items not in scope are also suggested.
///
/// After a dot only the members of what precedes it are returned.
pub fn completions_at(
    compiler: &Db, file_id: SourceFileId, byte_offset: usize, rope: &Rope, prefix: &str,
) -> Vec<CompletionItem> {
    if let Some(path) = qualifier_before(rope, byte_offset) {
        return match resolve_qualifier(compiler, file_id, &path) {
            Some(qualifier) => namespace_members(compiler, qualifier),
            None => fields_at(compiler, file_id, byte_offset.saturating_sub(prefix.len())),
        };
    }

    let mut items = Vec::new();

    let visible = VisibleDefinitions(file_id).get(compiler);
    for (name, top_level_name) in visible.definitions.iter() {
        items.push(enriched(compiler, name.as_str(), ItemKind::Function, top_level_name));
    }
    for name in visible.imported_modules.keys() {
        items.push(simple(name.as_str(), ItemKind::Module));
    }

    let types = VisibleTypes(file_id).get(compiler);
    for (name, top_level_name) in types.iter() {
        items.push(enriched(compiler, name.as_str(), ItemKind::Type, top_level_name));
    }

    push_local_names(compiler, file_id, byte_offset, &mut items);
    push_out_of_scope(compiler, file_id, rope, prefix, &mut items);

    items
}

fn namespace_members(compiler: &Db, qualifier: Qualifier) -> Vec<CompletionItem> {
    match qualifier {
        Qualifier::Crate(crate_id) => {
            let crates = GetCrateGraph.get(compiler);
            let modules = crates.get(&crate_id).into_iter().flat_map(|crate_| crate_.importable_modules());
            let top_level = modules.filter(|(path, _)| path.components().count() == 1);
            let names: BTreeSet<&str> = top_level.filter_map(|(path, _)| path.file_stem()?.to_str()).collect();
            names.into_iter().map(|name| simple(name, ItemKind::Module)).collect()
        },
        Qualifier::Module(module) => {
            let mut items = BTreeMap::new();
            for name in Submodules(module).get(compiler).keys() {
                items.insert(name.clone(), simple(name, ItemKind::Module));
            }
            // A type is also exported as a definition. Types come last so theirs is the entry kept.
            for_each_export(compiler, module, |name, top_level_name, kind| {
                items.insert(name.to_string(), enriched(compiler, name, kind, top_level_name));
            });
            items.into_values().collect()
        },
        Qualifier::Type(type_name) => {
            let item = type_name.top_level_item;
            let visible = VisibleDefinitions(item.source_file).get(compiler);
            let members = visible.type_members.get(&item).into_iter().flatten();
            members.map(|(name, member)| enriched(compiler, name, ItemKind::Function, member)).collect()
        },
    }
}

fn fields_at(compiler: &Db, file_id: SourceFileId, name_start: usize) -> Vec<CompletionItem> {
    let parse = Parse(file_id).get(compiler);

    for item in &parse.cst.top_level_items {
        let (_, ctx) = GetItem(item.id).get(compiler);
        let objects = ctx.as_top_level_context().exprs.iter().filter_map(|(_, expr)| match expr {
            Expr::MemberAccess(access) if ctx.name_location(access.member).span.start.byte_index == name_start => {
                Some(access.object)
            },
            _ => None,
        });
        let mut objects = objects.peekable();

        if objects.peek().is_some() {
            let tc = TypeCheck(item.id).get(compiler);
            // A statement the parser gave up on leaves its expressions behind without a type
            let object_type = objects.find_map(|id| tc.result.maps.expr_types.get(&id));
            return object_type.map(|typ| fields_of_type(compiler, &tc, typ)).unwrap_or_default();
        }
    }
    Vec::new()
}

fn fields_of_type(compiler: &Db, tc: &TypeCheckResult, typ: &Type) -> Vec<CompletionItem> {
    let mut typ = typ.follow(&tc.bindings);
    while let Some(element) = typ.reference_or_pointer_element(&tc.bindings) {
        typ = element.follow(&tc.bindings);
    }

    let Some((type_name, arguments)) = typ.definition_head(&tc.bindings) else {
        return Vec::new();
    };

    let field_item = |(name, typ): (Name, Type)| {
        let detail = typed_name(tc, compiler, &name, &typ);
        CompletionItem { label: name.to_string(), kind: Some(CompletionItemKind::FIELD), detail, ..Default::default() }
    };
    type_name.fields(arguments, compiler).into_iter().map(field_item).collect()
}

fn simple(label: &str, kind: ItemKind) -> CompletionItem {
    CompletionItem { label: label.to_string(), kind: Some(kind.lsp_kind()), ..Default::default() }
}

// Adds an item's type & docs
fn enriched(compiler: &Db, label: &str, kind: ItemKind, top_level_name: &TopLevelName) -> CompletionItem {
    let detail = type_detail(compiler, label, top_level_name.top_level_item, top_level_name.local_name_id);
    let documentation = doc_comments_for(compiler, top_level_name.top_level_item);

    CompletionItem {
        label: label.to_string(),
        kind: Some(kind.lsp_kind()),
        detail,
        documentation,
        ..Default::default()
    }
}

fn type_detail(compiler: &Db, label: &str, item_id: TopLevelId, name_id: NameId) -> Option<String> {
    let tc = TypeCheck(item_id).get(compiler);
    format_type_detail(&tc, compiler, label, name_id)
}

fn format_type_detail(tc: &TypeCheckResult, compiler: &Db, label: &str, name_id: NameId) -> Option<String> {
    typed_name(tc, compiler, label, tc.result.maps.name_types.get(&name_id)?)
}

fn doc_comments_for(compiler: &Db, item_id: TopLevelId) -> Option<tower_lsp::lsp_types::Documentation> {
    let RawItem(item, _ctx) = GetItemRaw(item_id).get(compiler);
    format_doc_comments(&item.comments)
}

/// Locals are scoped per top-level item: find which item the cursor is in,
/// then enumerate every NameId whose Origin is Local. Origin::Local(decl_id)
/// values point at the declaration site, so deduping on that gives one entry
/// per binding rather than one per use site.
///
/// Lexical scope inside the item is not respected: a let-binding from one
/// arm of an if/match will appear from anywhere in the enclosing item.
fn push_local_names(compiler: &Db, file_id: SourceFileId, byte_offset: usize, items: &mut Vec<CompletionItem>) {
    let parse = Parse(file_id).get(compiler);

    // TopLevelContext.location is a placeholder; derive the item's bounding
    // span from the union of its name / path / pattern locations and pick the
    // tightest containing item.
    let mut best: Option<(TopLevelId, usize)> = None;
    for item in &parse.cst.top_level_items {
        let Some(ctx) = parse.top_level_data.get(&item.id) else { continue };
        let Some((start, end)) = item_bounding_span(ctx) else { continue };
        if start <= byte_offset && byte_offset <= end {
            let len = end - start;
            if best.map_or(true, |(_, best_len)| len < best_len) {
                best = Some((item.id, len));
            }
        }
    }
    let Some((item_id, _)) = best else { return };
    let Some(ctx) = parse.top_level_data.get(&item_id) else { return };
    let resolve = Resolve(item_id).get(compiler);
    let tc = TypeCheck(item_id).get(compiler);

    let mut seen = BTreeSet::new();
    for origin in resolve.name_origins.values() {
        if let Origin::Local(decl_id) = *origin {
            if seen.insert(decl_id) {
                if let Some(name) = ctx.names.get(decl_id) {
                    let label = name.as_str();
                    let detail = format_type_detail(&tc, compiler, label, decl_id);
                    items.push(CompletionItem {
                        label: label.to_string(),
                        kind: Some(ItemKind::Function.lsp_kind()),
                        detail,
                        ..Default::default()
                    });
                }
            }
        }
    }
}

fn item_bounding_span(ctx: &TopLevelContext) -> Option<(usize, usize)> {
    ctx.name_locations
        .values()
        .chain(ctx.path_locations.values())
        .chain(ctx.pattern_locations.values())
        .map(|loc| (loc.span.start.byte_index, loc.span.end.byte_index))
        .reduce(|(amin, amax), (bmin, bmax)| (amin.min(bmin), amax.max(bmax)))
}

/// Walk every module in the crate graph and surface names that start with
/// `prefix` and aren't already in scope. Names that aren't in scope have
/// `additional_text_edits` that, when accepted, inserts the right `import`
/// line alongside the name.
fn push_out_of_scope(compiler: &Db, file_id: SourceFileId, rope: &Rope, prefix: &str, items: &mut Vec<CompletionItem>) {
    if prefix.len() < MIN_AUTO_IMPORT_PREFIX {
        return;
    }

    let visible = VisibleDefinitions(file_id).get(compiler);
    let types = VisibleTypes(file_id).get(compiler);
    let visible = visible.definitions.keys().chain(types.keys()).chain(visible.imported_modules.keys());
    let in_scope: HashSet<&str> = visible.map(|name| name.as_str()).collect();

    let parse = Parse(file_id).get(compiler);
    let existing_imports = &parse.cst.imports;

    for_each_other_module(compiler, file_id, |crate_name, module_path, source_file_id| {
        // Defer Candidate allocation until we know we'll emit at least one
        // suggestion from this module; for most modules the prefix doesn't
        // match anything so the candidate is never built.
        let mut candidate: Option<Candidate> = None;
        let mut add_completion = |name: &str, top_level_name: Option<&TopLevelName>, kind| {
            let cand_ref = candidate.get_or_insert_with(|| Candidate::new(crate_name, module_path));
            if let Some(item) =
                build_item_completion(compiler, rope, cand_ref, existing_imports, name, top_level_name, kind)
            {
                items.push(item);
            }
        };

        for_each_export(compiler, source_file_id, |name, top_level_name, kind| {
            if !name.starts_with(prefix) || in_scope.contains(name) {
                return;
            }
            add_completion(name, Some(top_level_name), kind);
        });

        // The module itself, if its bare name matches the prefix. The `imported_modules` check
        // in `in_scope` already excludes modules the user has imported by namespace, but a user can
        // also have `import Std.Collections.Vec.push` which doesn't bring `Vec` as a namespace a namespace into
        // scope. `build_import_edit` handles that case by short-circuiting when an exact module
        // import already exists.
        let bare = module_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if !bare.is_empty() && bare.starts_with(prefix) && !in_scope.contains(bare) {
            add_completion(bare, None, ItemKind::Module);
        }
    });
}

fn build_item_completion(
    compiler: &Db, rope: &Rope, cand: &Candidate, existing_imports: &[ante::parser::cst::Import], name: &str,
    top_level_name: Option<&TopLevelName>, kind: ItemKind,
) -> Option<CompletionItem> {
    // This is the name after the `Module.` prefix
    let edit_name = match kind {
        ItemKind::Module => None,
        ItemKind::Function | ItemKind::Type => Some(name),
    };
    let edit = build_import_edit(edit_name, cand, existing_imports, rope)?;
    let description = format!("{} {}", kind.tag(), cand.dotted_display);
    let type_line = top_level_name.and_then(|tln| type_detail(compiler, name, tln.top_level_item, tln.local_name_id));
    let detail = match type_line {
        Some(line) => Some(format!("{description}\n{line}")),
        None => Some(description.clone()),
    };
    let documentation = top_level_name.and_then(|tln| doc_comments_for(compiler, tln.top_level_item));
    Some(CompletionItem {
        label: name.to_string(),
        kind: Some(kind.lsp_kind()),
        label_details: Some(CompletionItemLabelDetails { description: Some(description), detail: None }),
        detail,
        documentation,
        // `~` pushes items that need to be imported to the bottom of the completions list
        sort_text: Some(format!("~{name}")),
        additional_text_edits: Some(vec![edit]),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ropey::Rope;
    use std::path::PathBuf;

    fn db_with_source(source: &str, file_name: &str) -> (Db, SourceFileId) {
        let ante_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("ante-ls must live inside the ante workspace")
            .to_path_buf();
        let file = ante_root.join(file_name);
        let mut db = Db::default();
        crate::diagnostics::init_db(&mut db, &ante_root);
        let roots = crate::diagnostics::CrateRoots::new(&db, ante_root);
        crate::diagnostics::set_file_content(&mut db, &roots, &file, &Rope::from_str(source));
        let file_id = crate::diagnostics::file_id_for_path(&roots, &file);
        (db, file_id)
    }

    #[test]
    fn local_param_completes_at_end_of_item() {
        let source = "f x =\n    x\n";
        let (db, file_id) = db_with_source(source, "completion_local.an");
        let rope = Rope::from_str(source);
        let offset = source.rfind('x').unwrap() + 1;

        let items = completions_at(&db, file_id, offset, &rope, "x");
        assert!(
            items.iter().any(|item| item.label == "x"),
            "the local parameter `x` must be suggested when completing the item's last token"
        );
    }

    fn complete(source: &str) -> Vec<(String, Option<String>)> {
        let offset = source.find('@').expect("the source needs a cursor marker");
        let source = source.replacen('@', "", 1);
        let (db, file_id) = db_with_source(&source, "completion_members.an");
        let rope = Rope::from_str(&source);
        let prefix = crate::util::identifier_prefix_before(&rope, offset);
        let items = completions_at(&db, file_id, offset, &rope, &prefix);
        items.into_iter().map(|item| (item.label, item.detail)).collect()
    }

    fn labels(source: &str) -> Vec<String> {
        complete(source).into_iter().map(|(label, _)| label).collect()
    }

    fn field(name: &str, typ: &str) -> (String, Option<String>) {
        (name.to_string(), Some(format!("{name} : {typ}")))
    }

    const POINT: &str = "type Point =\n    x: I32\n    y: I32\n\n";

    /// Regression test for #320
    #[test]
    fn module_path_completes_its_members() {
        for source in ["main () =\n    input = Std.IO.@\n", "main () =\n    input = Std.IO.re@\n"] {
            let labels = labels(source);
            assert!(labels.iter().any(|label| label == "read_file"), "exports must be listed, got {labels:?}");
            assert!(labels.iter().any(|label| label == "File"), "submodules must be listed, got {labels:?}");
            assert!(!labels.iter().any(|label| label == "println"), "globals must not be listed");
            assert!(!labels.iter().any(|label| label == "malloc"), "names the module only imports must not be listed");
        }
    }

    #[test]
    fn crate_and_directory_paths_complete_their_modules() {
        let top_level = labels("main () =\n    Std.@\n");
        assert!(top_level.iter().any(|label| label == "IO"), "got {top_level:?}");
        assert!(top_level.iter().any(|label| label == "Collections"), "got {top_level:?}");
        assert_eq!(top_level.iter().filter(|label| *label == "IO").count(), 1, "IO.an and IO/ are one module");

        let nested = labels("main () =\n    Std.Collections.@\n");
        assert!(nested.iter().any(|label| label == "Vec"), "got {nested:?}");
    }

    #[test]
    fn imported_module_completes_its_exports() {
        let labels = labels("import Std.Collections.Vec\n\nmain () =\n    v = Vec.@\n");
        assert!(labels.iter().any(|label| label == "push"), "got {labels:?}");
        assert_eq!(labels.iter().filter(|label| *label == "Vec").count(), 1, "the type and constructor are one entry");
    }

    #[test]
    fn import_path_completes_its_members() {
        let labels = labels("import Std.IO.@\n\nmain () = ()\n");
        assert!(labels.iter().any(|label| label == "read_file"), "got {labels:?}");
    }

    #[test]
    fn type_path_completes_its_variants() {
        let labels = labels("type Shape =\n   | Circle\n   | Square\n\nmain () =\n    s = Shape.@\n");
        assert_eq!(labels, ["Circle", "Square"]);
    }

    #[test]
    fn struct_value_completes_its_fields() {
        let expected = [field("x", "I32"), field("y", "I32")];

        let nothing_typed = format!("{POINT}f (p: Point) =\n    a = p.@\n    a\n");
        assert_eq!(complete(&nothing_typed), expected);

        let partly_typed = format!("{POINT}f (p: Point) =\n    a = p.x@\n    a\n");
        assert_eq!(complete(&partly_typed), expected);

        let last_statement = format!("{POINT}f (p: Point) =\n    p.@\n");
        assert_eq!(complete(&last_statement), expected);
    }

    #[test]
    fn fields_complete_through_references_and_other_receivers() {
        let expected = [field("x", "I32"), field("y", "I32")];

        let reference = format!("{POINT}f (p: ref Point) =\n    a = p.@\n    a\n");
        assert_eq!(complete(&reference), expected);

        let chained = format!("{POINT}type Line = start: Point\n\nf (l: Line) =\n    a = l.start.@\n    a\n");
        assert_eq!(complete(&chained), expected);

        let call = format!("{POINT}make (): Point = Point 1 2\n\nf () =\n    a = (make ()).@\n    a\n");
        assert_eq!(complete(&call), expected);
    }

    #[test]
    fn generic_fields_show_the_receivers_type_arguments() {
        let source = "type Pair a =\n    first: a\n    second: a\n\nf (p: Pair I32) =\n    a = p.@\n    a\n";
        assert_eq!(complete(source), [field("first", "I32"), field("second", "I32")]);
    }

    #[test]
    fn nothing_but_members_completes_after_a_dot() {
        assert_eq!(labels("f (x: I32) =\n    a = x.@\n    a\n"), Vec::<String>::new());
        assert_eq!(labels("f (x: I32) =\n    a = missing.@\n    a\n"), Vec::<String>::new());
    }

    #[test]
    fn range_is_not_a_member_access() {
        let labels = labels("f (n: I32) =\n    a = 1..pri@\n    a\n");
        assert!(labels.iter().any(|label| label == "println"), "got {labels:?}");
    }
}
