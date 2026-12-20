//! The first letter of a module's file and directory names is case-insensitive: `util.an` is the module `Util`.
//! These tests check ante-ls on real projects on disk using either case. ante-ls should always
//! identify files by their real path, and always show and insert the capitalized module path.

use std::path::PathBuf;

use ante::{
    incremental::{Db, GetCrateGraph},
    name_resolution::namespace::{CrateId, SourceFileId},
};
use dashmap::DashMap;
use ropey::Rope;
use tempfile::TempDir;
use tower_lsp::lsp_types::{CompletionItem, Url};

use crate::{
    auto_import::{candidate_for_file, exports_index},
    completion::completions_at,
    definition::definition_at,
    diagnostics::{collect_lsp_diagnostics, file_id_for_path, init_db, set_file_content, CrateRoots},
    rename::{rename_symbol, symbol_at},
};

pub(super) struct Project {
    _directory: TempDir,
    root: PathBuf,
    pub(super) db: Db,
    roots: CrateRoots,
}

impl Project {
    /// Create a project on disk named `P` with the given `src`-relative files, then open each
    /// file in the editor. Files are opened in order, so pass the file under test last.
    pub(super) fn new(files: &[(&str, &str)]) -> Project {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("ante.toml"), "name = \"P\"\n").unwrap();
        for (path, contents) in files {
            let path = root.join("src").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        let mut db = Db::default();
        init_db(&mut db, &root);
        let roots = CrateRoots::new(&db, root.clone());
        let mut project = Project { _directory: directory, root, db, roots };
        for (path, contents) in files {
            project.open(path, contents);
        }
        project
    }

    /// Set a file's contents as the editor would on open or edit. The file need not exist on disk.
    fn open(&mut self, path: &str, contents: &str) {
        let path = self.path(path);
        set_file_content(&mut self.db, &self.roots, &path, &Rope::from_str(contents));
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.join("src").join(path)
    }

    pub(super) fn uri(&self, path: &str) -> Url {
        Url::from_file_path(self.path(path)).unwrap()
    }

    pub(super) fn file(&self, path: &str) -> SourceFileId {
        file_id_for_path(&self.roots, &self.path(path))
    }

    fn local_file_paths(&self) -> Vec<PathBuf> {
        let crates = GetCrateGraph.get(&self.db);
        crates[&CrateId::LOCAL].source_files().keys().map(|path| (**path).clone()).collect()
    }

    /// Every diagnostic message, keyed by the URI it is reported in
    fn diagnostics(&self) -> Vec<(Url, String)> {
        let diagnostics = collect_lsp_diagnostics(&self.db, &DashMap::new());
        let messages = diagnostics.into_iter().flat_map(|(uri, diagnostics)| {
            diagnostics.into_iter().map(move |diagnostic| (uri.clone(), diagnostic.message))
        });
        messages.collect()
    }

    pub(super) fn assert_no_diagnostics(&self) {
        let diagnostics = self.diagnostics();
        assert!(diagnostics.is_empty(), "expected no diagnostics, found: {diagnostics:#?}");
    }

    /// Completions at the end of `source`, which is the contents of `path`
    fn completions(&self, path: &str, source: &str, prefix: &str) -> Vec<CompletionItem> {
        completions_at(&self.db, self.file(path), source.len(), &Rope::from_str(source), prefix)
    }
}

/// The text of each import edit for a completion labeled `label`
fn import_edits(items: &[CompletionItem], label: &str) -> Vec<String> {
    let items = items.iter().filter(|item| item.label == label);
    let edits = items.flat_map(|item| item.additional_text_edits.iter().flatten());
    edits.map(|edit| edit.new_text.clone()).collect()
}

const UTIL: &str = "#pub\nhelper () = 1\n#pub\nother () = 2\n";
const THING: &str = "#pub\nthing_fn () = 3\n";

#[test]
fn lowercase_files_keep_their_real_paths_and_ids() {
    let main = "main () = ()\n";
    let project = Project::new(&[
        ("util.an", UTIL),
        ("Upper.an", "#pub\nupper () = 1\n"),
        ("collections/thing.an", THING),
        ("main.an", main),
    ]);

    // Opening files in the editor must reuse the ids `find_files` gave them, not register new ones
    let mut paths = project.local_file_paths();
    paths.sort();
    let expected = ["Collections", "Upper.an", "collections/thing.an", "main.an", "util.an"];
    assert_eq!(paths, expected.map(PathBuf::from), "only the synthetic directory module uses its module path");

    let crates = GetCrateGraph.get(&project.db);
    let discovered = crates[&CrateId::LOCAL].source_files()[&PathBuf::from("util.an")];
    assert_eq!(project.file("util.an"), discovered);
    assert_eq!(*project.file("util.an").get(&project.db).path, project.path("util.an"));
    assert_eq!(*project.file("collections/thing.an").get(&project.db).path, project.path("collections/thing.an"));
}

#[test]
fn editing_a_lowercase_file_beside_a_directory_keeps_its_submodules() {
    let main = "import P.Dir\n\nmain () = ignore (Dir.Sub.sub_fn ())\n";
    let mut project =
        Project::new(&[("dir.an", "#pub\nd () = 0\n"), ("dir/sub.an", "#pub\nsub_fn () = 1\n"), ("main.an", main)]);
    project.assert_no_diagnostics();

    project.open("dir.an", "#pub\nd () = 5\n");
    project.assert_no_diagnostics();
}

#[test]
fn new_lowercase_files_are_importable() {
    let main = "import P.Fresh.fresh_fn\n\nmain () = ignore (fresh_fn ())\n";
    let mut project = Project::new(&[("main.an", "main () = ()\n")]);

    // Created in the editor after the project was scanned, and never saved
    project.open("fresh.an", "#pub\nfresh_fn () = 1\n");
    project.open("main.an", main);
    project.assert_no_diagnostics();

    let source = "main () = fre";
    project.open("main.an", source);
    let items = project.completions("main.an", source, "fre");
    assert_eq!(import_edits(&items, "fresh_fn"), ["import P.Fresh.fresh_fn\n"]);
}

/// True if the filesystem holding temporary directories treats `a` and `A` as the same name,
/// as macOS does by default
fn filesystem_ignores_case() -> bool {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a"), "").unwrap();
    directory.path().join("A").exists()
}

#[test]
fn ambiguous_modules_are_never_suggested() {
    // `amb.an` and `Amb.an` cannot both exist here, so neither can the ambiguity
    if filesystem_ignores_case() {
        return;
    }

    let source = "main () = amb";
    let files = [("amb.an", "#pub\namb_fn () = 1\n"), ("Amb.an", "#pub\namb_fn () = 2\n"), ("main.an", source)];
    let project = Project::new(&files);

    let items = project.completions("main.an", source, "amb");
    assert!(import_edits(&items, "amb_fn").is_empty(), "importing `P.Amb` would be an error");
    assert!(items.iter().all(|item| item.label != "Amb"));
    assert!(!exports_index(&project.db, project.file("main.an"), |_| true).contains_key("amb_fn"));
    assert!(candidate_for_file(&project.db, project.file("amb.an")).is_none());
}

#[test]
fn definitions_and_renames_target_the_real_file() {
    let main =
        "import P.Util.helper\nimport P.Collections\n\nmain () = ignore (helper () + Collections.Thing.thing_fn ())\n";
    let project = Project::new(&[("util.an", UTIL), ("collections/thing.an", THING), ("main.an", main)]);
    let main_file = project.file("main.an");

    let helper_use = main.rfind("helper").unwrap();
    let definition = definition_at(&project.db, main_file, helper_use).unwrap();
    assert_eq!(definition.file_id, project.file("util.an"));

    // The `Thing` qualifier is found through the submodules of the `collections/` directory
    let thing_qualifier = main.find("Thing.thing_fn").unwrap();
    let definition = definition_at(&project.db, main_file, thing_qualifier).unwrap();
    assert_eq!(*definition.file_id.get(&project.db).path, project.path("collections/thing.an"));

    let symbol = symbol_at(&project.db, main_file, helper_use).unwrap();
    let edit = rename_symbol(&project.db, &symbol, "assist", &DashMap::new()).unwrap().unwrap();
    let mut uris: Vec<_> = edit.changes.unwrap().into_keys().collect();
    uris.sort();
    assert_eq!(uris, [project.uri("main.an"), project.uri("util.an")]);
}
