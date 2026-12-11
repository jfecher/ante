use std::collections::HashMap;

use ante::{
    incremental::{Db, LocalExportedDefinitions, LocalExportedTypes, Parse},
    name_resolution::namespace::SourceFileId,
    parser::context::TopLevelContext,
    parser::cst::{Cst, ItemName, Name, Pattern},
    parser::ids::{IdStore, NameStore, PatternId, TopLevelId},
};
use tower_lsp::lsp_types::{CodeAction, CodeActionKind, TextEdit, Url, WorkspaceEdit};

use crate::util::{byte_range_to_lsp_range, SpanSearcher};

/// If the cursor sits on the declaration for a top-level name which is not yet exported,
/// offer a code action that marks its item `#pub`.
pub fn mark_pub_action(
    compiler: &Db, file_id: SourceFileId, start_byte: usize, uri: &Url, rope: &ropey::Rope,
) -> Option<CodeAction> {
    let (name, edit) = pub_edit_at(compiler, file_id, start_byte, rope)?;

    let mut changes = HashMap::new();
    changes.insert(uri.clone(), vec![edit]);
    Some(CodeAction {
        title: format!("Mark `{name}` as `#pub`"),
        kind: Some(CodeActionKind::REFACTOR),
        edit: Some(WorkspaceEdit { changes: Some(changes), ..Default::default() }),
        is_preferred: Some(true),
        ..Default::default()
    })
}

struct ItemAtCursor {
    name: String,
    id: TopLevelId,
    /// Where the item's name starts. Attributes go on the line before this one.
    name_start_byte: usize,
}

/// The name of the item at `byte_offset` and the edit marking it `#pub`, unless it is already exported.
fn pub_edit_at(
    compiler: &Db, file_id: SourceFileId, byte_offset: usize, rope: &ropey::Rope,
) -> Option<(String, TextEdit)> {
    let parse = Parse(file_id).get(compiler);
    let item = find_top_level_item_at(&parse.cst, &parse.top_level_data, byte_offset)?;
    if is_exported(compiler, file_id, item.id) {
        return None;
    }
    let edit = build_pub_edit(item.name_start_byte, rope)?;
    Some((item.name, edit))
}

fn is_exported(compiler: &Db, file_id: SourceFileId, item: TopLevelId) -> bool {
    let definitions = LocalExportedDefinitions(file_id).get(compiler);
    let types = LocalExportedTypes(file_id).get(compiler);
    definitions.definitions.values().chain(types.values()).any(|name| name.top_level_item == item)
}

/// Find the top-level item whose own declaration contains `byte_offset`.
fn find_top_level_item_at(
    cst: &Cst, top_level_data: &std::collections::BTreeMap<TopLevelId, ante::shared_arc::Shared<TopLevelContext>>,
    byte_offset: usize,
) -> Option<ItemAtCursor> {
    let mut searcher = SpanSearcher::new(byte_offset);
    let mut hit = None;

    for item in &cst.top_level_items {
        let Some(ctx) = top_level_data.get(&item.id) else { continue };

        let (location, name) = match item.kind.name() {
            ItemName::Single(name) => (&ctx.name_locations[name], Some(ctx.get_name(name))),
            ItemName::Pattern(pattern) => (&ctx.pattern_locations[pattern], pattern_name(pattern, ctx)),
            ItemName::None => continue,
        };

        let start = location.span.start.byte_index;
        if searcher.try_offer(start, location.span.end.byte_index) {
            hit = name.map(|name| ItemAtCursor { name: name.to_string(), id: item.id, name_start_byte: start });
        }
    }

    hit
}

/// The single name a top-level pattern defines, if it has one.
fn pattern_name(pattern_id: PatternId, ctx: &TopLevelContext) -> Option<&Name> {
    match ctx.get_pattern(pattern_id) {
        Pattern::Variable(name) | Pattern::Alias(name, _) => Some(ctx.get_name(*name)),
        Pattern::TypeAnnotation(inner, _) => pattern_name(*inner, ctx),
        Pattern::Or(_)
        | Pattern::Literal(_)
        | Pattern::Constructor(..)
        | Pattern::ConstructorRest(..)
        | Pattern::Error => None,
    }
}

fn build_pub_edit(name_start_byte: usize, rope: &ropey::Rope) -> Option<TextEdit> {
    let line = rope.try_byte_to_line(name_start_byte).ok()?;
    let insert_byte = rope.try_line_to_byte(line).ok()?;
    let range = byte_range_to_lsp_range(insert_byte, insert_byte, rope).ok()?;
    Some(TextEdit { range, new_text: "#pub\n".to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ante::incremental::Db;
    use ropey::Rope;
    use std::path::PathBuf;

    fn setup(source: &str) -> (Db, SourceFileId) {
        let ante_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("ante-ls must live inside the ante workspace")
            .to_path_buf();

        let foo = ante_root.join("foo.an");
        let mut db = Db::default();
        crate::diagnostics::init_db(&mut db, &ante_root);
        let roots = crate::diagnostics::CrateRoots::new(&db, ante_root);
        crate::diagnostics::set_file_content(&mut db, &roots, &foo, &Rope::from_str(source));
        let file_id = crate::diagnostics::file_id_for_path(&roots, &foo);
        (db, file_id)
    }

    fn edit_at(source: &str, byte_offset: usize) -> Option<TextEdit> {
        let (db, file_id) = setup(source);
        let (_, edit) = pub_edit_at(&db, file_id, byte_offset, &Rope::from_str(source))?;
        Some(edit)
    }

    #[test]
    fn inserts_pub_on_the_line_before_the_item() {
        let source = "import Std.IO.println\n\n/// Docs\nfoo () = ()\n";
        let byte_offset = source.find("foo").unwrap();
        let edit = edit_at(source, byte_offset).expect("expected an edit");
        assert_eq!(edit.new_text, "#pub\n");
        assert_eq!(edit.range.start.line, 3);
        assert_eq!(edit.range.start.character, 0);
        assert_eq!(edit.range.end, edit.range.start);
    }

    #[test]
    fn inserts_pub_before_a_type() {
        let source = "type Foo = x: I32\n";
        let byte_offset = source.find("Foo").unwrap();
        let edit = edit_at(source, byte_offset).expect("expected an edit");
        assert_eq!(edit.new_text, "#pub\n");
        assert_eq!(edit.range.start.line, 0);
        assert_eq!(edit.range.start.character, 0);
    }

    #[test]
    fn already_pub_yields_no_action() {
        let source = "#pub\nfoo () = ()\n";
        let byte_offset = source.find("foo").unwrap();
        assert!(edit_at(source, byte_offset).is_none());
    }

    #[test]
    fn already_listed_yields_no_action() {
        let source = "export Foo\n\nFoo = 1\n";
        let byte_offset = source.rfind("Foo").unwrap();
        assert!(edit_at(source, byte_offset).is_none());
    }

    #[test]
    fn inserts_pub_before_an_impl() {
        let source = "trait Foo a =\n    foo: fn a -> I32\n\nimpl foo_i32: Foo I32 with\n    foo _ = 1\n";
        let byte_offset = source.find("foo_i32").unwrap();
        let edit = edit_at(source, byte_offset).expect("expected an edit");
        assert_eq!(edit.new_text, "#pub\n");
        assert_eq!(edit.range.start.line, 3);
    }

    #[test]
    fn non_top_level_name_yields_no_action() {
        let source = "foo x = x\n";
        let byte_offset = source.rfind('x').unwrap();
        assert!(edit_at(source, byte_offset).is_none());
    }
}
