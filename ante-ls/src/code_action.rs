use std::collections::{BTreeSet, HashMap};

use ante::{
    diagnostics::{Diagnostic as AnteDiagnostic, Span},
    incremental::{CheckAll, Db, Parse},
    name_resolution::namespace::SourceFileId,
};
use lsp_types::{CodeAction, CodeActionKind, Diagnostic as LspDiagnostic, TextEdit, Url, WorkspaceEdit};

use crate::auto_import::{build_import_edit, candidate_for_file, exports_index};
use crate::util::byte_range_to_lsp_range;

/// An import which fixes the diagnostic at `span`
pub struct ImportFix {
    pub span: Span,
    pub title: String,
    pub edit: TextEdit,
    /// True if this is the only import which fixes its diagnostic
    pub only_one: bool,
}

/// Build the list of code actions available at `[start_byte, end_byte]` in `file_id`.
///
/// Two kinds of quick-fix are offered:
///
/// 1. For each `NameNotInScope`, `NameNotInArgumentModule` or `ArgumentTypeMustBeKnown`
///    diagnostic whose span overlaps the cursor or selection, suggest an import for
///    every module in any crate that exports that name.
/// 2. For each `NoImplicitFound` diagnostic whose span overlaps the cursor,
///    surface the compiler's pre-computed `suggestions` list as one action per
///    candidate import path.
///
/// In both cases, if an `import` line for the matching module already exists
/// the edit extends it in place; otherwise a new line is inserted at the top
/// of the file (after any pre-existing imports).
pub fn code_actions_at(
    compiler: &Db, file_id: SourceFileId, start_byte: usize, end_byte: usize, uri: &Url, rope: &ropey::Rope,
    client_diagnostics: &[LspDiagnostic],
) -> Vec<CodeAction> {
    let diagnostics = compiler.get_accumulated(CheckAll);
    let fixes = import_fixes(compiler, &diagnostics, file_id, start_byte, end_byte, rope);
    let actions = fixes.into_iter().map(|fix| {
        let link_diag = find_lsp_diagnostic_by_span(client_diagnostics, &fix.span, rope);
        import_quick_fix(uri, fix.title, fix.edit, link_diag, fix.only_one)
    });
    actions.chain(crate::exports::mark_pub_action(compiler, file_id, start_byte, uri, rope)).collect()
}

/// The imports which fix a diagnostic of `file_id` overlapping `[start_byte, end_byte]`
pub fn import_fixes(
    compiler: &Db, diagnostics: &BTreeSet<AnteDiagnostic>, file_id: SourceFileId, start_byte: usize, end_byte: usize,
    rope: &ropey::Rope,
) -> Vec<ImportFix> {
    let mut fixes = Vec::new();
    let parse = Parse(file_id).get(compiler);
    let existing_imports = &parse.cst.imports;

    // Missing name fixes need a crate-graph-wide `exports_index`, so we
    // collect those misses and emit their fixes in a second pass once we know
    // the index is worth computing. `NoImplicitFound` already carries its
    // suggestions, so we handle those inline as we iterate.
    let mut missing: Vec<(String, Span)> = Vec::new();

    for diag in diagnostics.iter() {
        let location = diag.location();
        if location.file_id != file_id {
            continue;
        }
        let span = location.span;
        if !range_overlaps(start_byte, end_byte, span.start.byte_index, span.end.byte_index) {
            continue;
        }
        match diag {
            AnteDiagnostic::NameNotInScope { name, .. }
            | AnteDiagnostic::NameNotInArgumentModule { name, .. }
            | AnteDiagnostic::ArgumentTypeMustBeKnown { name, .. } => missing.push((name.to_string(), span)),
            AnteDiagnostic::NoImplicitFound { suggestions, .. } => {
                let only_one = suggestions.len() == 1;
                for sugg in suggestions {
                    let item_name = sugg.qualified_path.rsplit('.').next().unwrap_or("");
                    if item_name.is_empty() {
                        continue;
                    }
                    let Some(cand) = candidate_for_file(compiler, sugg.location.file_id) else { continue };
                    let Some(edit) = build_import_edit(Some(item_name), &cand, existing_imports, rope) else {
                        continue;
                    };
                    let title = format!("Import `{}`", sugg.qualified_path);
                    fixes.push(ImportFix { span, title, edit, only_one });
                }
            },
            _ => {},
        }
    }

    if !missing.is_empty() {
        // One pass over the crate graph builds `name -> Vec<Candidate>`, then each
        // missing name is an O(log M) lookup. Previously each name triggered its
        // own full walk.
        let index = exports_index(compiler, file_id, |name| missing.iter().any(|(missing, _)| missing == name));
        for (name, span) in missing {
            let Some(candidates) = index.get(name.as_str()) else { continue };
            let only_one = candidates.len() == 1;
            for cand in candidates {
                let Some(edit) = build_import_edit(Some(&name), cand, existing_imports, rope) else {
                    continue;
                };
                let title = format!("Import `{name}` from {}", cand.dotted_display);
                fixes.push(ImportFix { span, title, edit, only_one });
            }
        }
    }

    fixes
}

fn import_quick_fix(
    uri: &Url, title: String, edit: TextEdit, link_diag: Option<LspDiagnostic>, only_one: bool,
) -> CodeAction {
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), vec![edit]);
    CodeAction {
        title,
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: link_diag.map(|d| vec![d]),
        edit: Some(WorkspaceEdit { changes: Some(changes), ..Default::default() }),
        is_preferred: Some(only_one),
        ..Default::default()
    }
}

fn range_overlaps(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    // Inclusive overlap so a cursor positioned at either end of an identifier
    // still counts as "on" it.
    a_start <= b_end && b_start <= a_end
}

/// Find the client-side LSP diagnostic whose range matches `span`.
fn find_lsp_diagnostic_by_span(
    diagnostics: &[LspDiagnostic], span: &Span, rope: &ropey::Rope,
) -> Option<LspDiagnostic> {
    let range = byte_range_to_lsp_range(span.start.byte_index, span.end.byte_index, rope).ok()?;
    diagnostics.iter().find(|d| d.source.as_deref() == Some("ante-ls") && d.range == range).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module_case_tests::Project;

    #[test]
    fn missing_argument_resolved_function_offers_imports() {
        let source = "main () =\n    v: Vec String = Vec.new ()\n    join v\n";
        let project = Project::new(&[("main.an", source)]);
        let uri = project.uri("main.an");
        let cursor = source.find("join").unwrap();

        let actions = code_actions_at(&project.db, project.file("main.an"), cursor, cursor, &uri, &source.into(), &[]);
        let titles: Vec<_> = actions.iter().map(|action| action.title.as_str()).collect();
        assert!(titles.contains(&"Import `join` from Std.String"), "{titles:?}");
    }
}
