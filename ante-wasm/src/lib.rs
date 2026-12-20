//! The compiler as used by the playground on antelang.org, where it runs in a browser.
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex},
};

use ante::{
    cli::GenericsStrategy,
    codegen::c::build_c_file,
    diagnostics::{Diagnostic, DiagnosticKind, Location},
    find_files::{main_function, populate_crates_from_memory},
    incremental::{CheckFile, Db, GetCrateGraph, OverflowChecks, SourceFile, TargetPointerSize},
    mir::pipeline::lower_generics,
    name_resolution::namespace::{CrateId, SourceFileId},
    paths::dotted_file_module,
    project::MAIN_FILE,
};
use ante_ls::{
    code_action::import_fixes,
    completion::completions_at,
    definition::definition_at,
    hover::hover_at,
    util::{identifier_prefix_before, position_to_byte_offset},
};
use lsp_types::{CompletionItem, CompletionItemKind, Documentation, TextEdit};
use ropey::Rope;
use serde::Serialize;

include!(concat!(env!("OUT_DIR"), "/stdlib.rs"));

/// The size of a pointer in the programs being compiled, which target wasm32
const POINTER_SIZE: u32 = 4;

struct Playground {
    db: Db,
    file: SourceFileId,
}

/// A diagnostic in a form the editor can show
#[derive(Serialize, Debug)]
struct Problem {
    /// `error`, `warning` or `note`
    severity: DiagnosticKind,
    message: String,
    /// False if the problem is in the standard library rather than the file being edited
    in_editor: bool,
    /// Byte offsets into the source of the file the problem is in
    start: usize,
    end: usize,
    /// A secondary message with the byte offsets it is about
    note: Option<(String, usize, usize)>,
    /// The diagnostic as the compiler prints it, with the lines of source it refers to
    rendered: String,
}

#[derive(Serialize, Debug)]
struct Compiled {
    problems: Vec<Problem>,
    /// The program as C source. None if it has errors.
    c: Option<String>,
}

#[derive(Serialize, Debug)]
struct Completions {
    /// The byte offset at which the name being completed starts
    from: usize,
    items: Vec<Completion>,
}

#[derive(Serialize, Debug)]
struct Completion {
    label: String,
    /// `variable`, `type`, `module` or `field`
    kind: &'static str,
    /// The item with its type, as in `len : fn (ref Vec a) -> Usz`
    detail: Option<String>,
    /// The item's doc comment
    documentation: Option<String>,
    /// Where an item which isn't in scope comes from, as in `fn Std.Collections.Vec`
    origin: Option<String>,
    /// Edits to make elsewhere in the file when the item is chosen, which import it
    edits: Vec<Edit>,
}

/// Replaces the bytes from `start` to `end` with `text`
#[derive(Serialize, Debug)]
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

/// A change which fixes a problem, such as importing the name it couldn't find
#[derive(Serialize, Debug)]
struct Fix {
    /// What the fix does, as in ``Import `join` from Std.String``
    title: String,
    /// The byte offsets of the problem it fixes, which are those of its [Problem]
    start: usize,
    end: usize,
    edit: Edit,
}

/// Where a name is defined
#[derive(Serialize, Debug)]
struct Definition {
    /// False if it is defined in the standard library rather than the file being edited
    in_editor: bool,
    /// The byte offsets of the name where it is defined, in the file which defines it
    start: usize,
    end: usize,
    /// The module defining it, as in `Std.Collections.Vec`
    module: String,
    /// That module's file within its crate's sources, as in `Collections/Vec.an`
    path: String,
    /// The line of that file the name is defined on, counting from 1
    line: u32,
    name: String,
}

impl Playground {
    fn new() -> Self {
        // Diagnostics are shown in a web page rather than a terminal
        colored::control::set_override(false);

        let mut db = Db::default();
        TargetPointerSize.set(&mut db, POINTER_SIZE);
        OverflowChecks.set(&mut db, true);

        populate_crates_from_memory(&mut db, STDLIB, &[(MAIN_FILE, "")]);

        Self { db, file: SourceFileId::new(CrateId::LOCAL, Path::new(MAIN_FILE)) }
    }

    /// Replace the contents of the file being edited
    fn set_source(&mut self, source: &str) {
        let existing = self.file.get(&self.db);
        if existing.contents == source {
            return;
        }
        let mut file = SourceFile::new(existing.path.clone(), source.to_string());
        file.submodules = existing.submodules.clone();
        self.file.set(&mut self.db, Arc::new(file));
    }

    /// Check the given program, returning each problem found in it
    fn check(&mut self, source: &str) -> Vec<Problem> {
        self.set_source(source);
        self.problems()
    }

    /// Compile the given program to C, to be linked with `runtime/runtime.c`
    fn compile(&mut self, source: &str) -> Compiled {
        let mut problems = self.check(source);
        let mut c = None;
        if !problems.iter().any(|problem| problem.severity == DiagnosticKind::Error) {
            match main_function(&self.db, self.file) {
                None => problems.push(Problem::error("This program has no `main` function to run")),
                Some(main) => {
                    // Generics are monomorphized as that is how an optimized build compiles them
                    let program = lower_generics(&self.db, GenericsStrategy::Mono, false);
                    c = Some(build_c_file(&program, POINTER_SIZE, Some(main)));
                },
            }
        }
        Compiled { problems, c }
    }

    /// The names which could be written at `offset`, a byte offset into `source`
    fn complete(&mut self, source: &str, offset: usize) -> Completions {
        self.set_source(source);
        let offset = char_boundary(source, offset);
        let rope = Rope::from_str(source);
        let prefix = identifier_prefix_before(&rope, offset);

        let items = completions_at(&self.db, self.file, offset, &rope, &prefix);
        let items = items.into_iter().map(|item| completion(item, &rope)).collect();
        Completions { from: offset - prefix.len(), items }
    }

    /// The language server's fixes for the problems in `source`
    fn fixes(&mut self, source: &str) -> Vec<Fix> {
        self.set_source(source);
        let rope = Rope::from_str(source);
        let fixes = import_fixes(&self.db, &self.diagnostics(), self.file, 0, source.len(), &rope);
        let fixes = fixes.into_iter().filter_map(|fix| {
            let (start, end) = (fix.span.start.byte_index, fix.span.end.byte_index);
            Some(Fix { title: fix.title, start, end, edit: edit_in_bytes(fix.edit, &rope)? })
        });
        fixes.collect()
    }

    /// The name at `offset`, a byte offset into `source`, with its type, as in `total : I32`
    fn hover(&mut self, source: &str, offset: usize) -> Option<String> {
        self.set_source(source);
        hover_at(&self.db, self.file, char_boundary(source, offset))
    }

    /// Where the name at `offset`, a byte offset into `source`, is defined
    fn definition(&mut self, source: &str, offset: usize) -> Option<Definition> {
        self.set_source(source);
        let location = definition_at(&self.db, self.file, char_boundary(source, offset))?;
        let file = location.file_id.get(&self.db);
        let (start, end) = (location.span.start.byte_index, location.span.end.byte_index);

        let crates = GetCrateGraph.get(&self.db);
        let crate_name = crates.get(&location.file_id.crate_id).map_or("", |crate_| crate_.name.as_str());
        Some(Definition {
            in_editor: location.file_id == self.file,
            start,
            end,
            module: dotted_file_module(crate_name, &file.path),
            path: file.path.to_string_lossy().into_owned(),
            line: location.span.start.line_number,
            name: file.contents.get(start..end).unwrap_or_default().to_string(),
        })
    }

    /// Only the file being edited is checked. The standard library is checked as it is used.
    fn diagnostics(&self) -> BTreeSet<Diagnostic> {
        self.db.get_accumulated(CheckFile(self.file))
    }

    fn problems(&self) -> Vec<Problem> {
        // A warning in the standard library isn't something to fix in the program being edited
        let shown = |diagnostic: &&Diagnostic| {
            diagnostic.location().file_id == self.file || diagnostic.kind() == DiagnosticKind::Error
        };
        self.diagnostics().iter().filter(shown).map(|diagnostic| self.problem(diagnostic)).collect()
    }

    fn problem(&self, diagnostic: &Diagnostic) -> Problem {
        let location = diagnostic.location();
        let in_file = |location: &Location| location.file_id == self.file;

        // A note about another file can't be shown in the editor, though it is still rendered
        let note = diagnostic.note().filter(|(location, _)| in_file(location));
        let note =
            note.map(|(location, message)| (message, location.span.start.byte_index, location.span.end.byte_index));

        Problem {
            severity: diagnostic.kind(),
            message: diagnostic.message(),
            in_editor: in_file(location),
            start: location.span.start.byte_index,
            end: location.span.end.byte_index,
            note,
            rendered: diagnostic.display(false, &self.db).to_string(),
        }
    }
}

impl Problem {
    /// A problem with the program as a whole, rather than with any one place in it
    fn error(message: &str) -> Problem {
        Problem {
            severity: DiagnosticKind::Error,
            rendered: format!("error: {message}"),
            message: message.to_string(),
            in_editor: false,
            start: 0,
            end: 0,
            note: None,
        }
    }
}

/// The nearest offset at or before `offset` which is not inside a character of `source`
fn char_boundary(source: &str, offset: usize) -> usize {
    let mut offset = offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// A completion with byte offsets rather than LSP lines and UTF-16 columns
fn completion(item: CompletionItem, rope: &Rope) -> Completion {
    let kind = match item.kind {
        Some(CompletionItemKind::CLASS) => "type",
        Some(CompletionItemKind::MODULE) => "module",
        Some(CompletionItemKind::FIELD) => "field",
        _ => "variable",
    };
    let documentation = item.documentation.map(|documentation| match documentation {
        Documentation::String(text) => text,
        Documentation::MarkupContent(markup) => markup.value,
    });
    Completion {
        label: item.label,
        kind,
        detail: item.detail,
        documentation,
        origin: item.label_details.and_then(|details| details.description),
        edits: item.additional_text_edits.into_iter().flatten().filter_map(|edit| edit_in_bytes(edit, rope)).collect(),
    }
}

/// An edit with byte offsets rather than LSP lines and UTF-16 columns
fn edit_in_bytes(edit: TextEdit, rope: &Rope) -> Option<Edit> {
    let start = position_to_byte_offset(edit.range.start, rope)?;
    let end = position_to_byte_offset(edit.range.end, rope)?;
    Some(Edit { start, end, text: edit.new_text })
}

static PLAYGROUND: Mutex<Option<Playground>> = Mutex::new(None);

/// Call `f` with the playground and the given source, returning its result as JSON
///
/// # Safety
/// `pointer` must point to `length` bytes of UTF-8
unsafe fn call<T: Serialize>(pointer: *const u8, length: usize, f: impl FnOnce(&mut Playground, &str) -> T) -> *mut u8 {
    let source = match pointer.is_null() {
        true => "",
        false => std::str::from_utf8(unsafe { std::slice::from_raw_parts(pointer, length) }).unwrap_or(""),
    };
    let mut playground = PLAYGROUND.lock().unwrap();
    let result = f(playground.get_or_insert_with(Playground::new), source);

    let mut bytes = vec![0u8; 4];
    serde_json::to_writer(&mut bytes, &result).unwrap();
    let json_length = (bytes.len() - 4) as u32;
    bytes[..4].copy_from_slice(&json_length.to_le_bytes());
    Box::into_raw(bytes.into_boxed_slice()) as *mut u8
}

/// Allocate `length` bytes for the caller to write a string to
#[unsafe(no_mangle)]
pub extern "C" fn ante_playground_alloc(length: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; length].into_boxed_slice()) as *mut u8
}

/// # Safety
/// `pointer` must be from [ante_playground_alloc] called with the same `length`
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_playground_free(pointer: *mut u8, length: usize) {
    if !pointer.is_null() {
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, length)) });
    }
}

/// # Safety
/// `pointer` must be a result returned by this module which has not been freed
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_playground_free_result(pointer: *mut u8) {
    if pointer.is_null() {
        return;
    }
    let length = u32::from_le_bytes(unsafe { *(pointer as *const [u8; 4]) }) as usize + 4;
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, length)) });
}

/// Defines an exported function calling a [Playground] method with a program's source, and with
/// a byte offset into it if `offset` is given
macro_rules! export {
    ($(#[$doc:meta])* $name:ident => $method:expr) => {
        $(#[$doc])*
        ///
        /// # Safety
        /// `pointer` must point to `length` bytes of UTF-8
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(pointer: *const u8, length: usize) -> *mut u8 {
            unsafe { call(pointer, length, $method) }
        }
    };
    ($(#[$doc:meta])* $name:ident, offset => $method:ident) => {
        $(#[$doc])*
        ///
        /// # Safety
        /// `pointer` must point to `length` bytes of UTF-8
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(pointer: *const u8, length: usize, offset: usize) -> *mut u8 {
            unsafe { call(pointer, length, |playground, source| playground.$method(source, offset)) }
        }
    };
}

export!(
    /// Check a program, returning a list of `Problem`
    ante_playground_check => Playground::check
);
export!(
    /// Compile a program to C, returning a `Compiled`
    ante_playground_compile => Playground::compile
);
export!(
    /// The fixes for a program's problems, returning a list of `Fix`
    ante_playground_fixes => Playground::fixes
);
export!(
    /// The names which could be written at a byte offset into a program, returning a `Completions`
    ante_playground_complete, offset => complete
);
export!(
    /// The name at a byte offset into a program with its type, or null
    ante_playground_hover, offset => hover
);
export!(
    /// Where the name at a byte offset into a program is defined, returning a `Definition` or null
    ante_playground_definition, offset => definition
);

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "main () =\n    println \"Hello, World!\"\n";

    fn errors(problems: &[Problem]) -> usize {
        problems.iter().filter(|problem| problem.severity == DiagnosticKind::Error).count()
    }

    #[test]
    fn checks_a_program() {
        let mut playground = Playground::new();
        assert_eq!(errors(&playground.check(HELLO)), 0);

        let problems = playground.check("main () =\n    println (1 + \"two\")\n");
        assert!(errors(&problems) > 0);
        assert!(problems.iter().all(|problem| problem.in_editor), "{problems:#?}");

        // Fixing the program clears its errors
        assert_eq!(errors(&playground.check(HELLO)), 0);
    }

    #[test]
    fn compiles_to_c() {
        let mut playground = Playground::new();
        let compiled = playground.compile(HELLO);
        assert_eq!(errors(&compiled.problems), 0, "{:#?}", compiled.problems);
        assert!(compiled.c.unwrap().contains("main"));

        // The same playground compiles more than one program
        let compiled = playground.compile("main () =\n    println (1 + 2)\n");
        assert_eq!(errors(&compiled.problems), 0, "{:#?}", compiled.problems);
        assert!(compiled.c.is_some());
    }

    /// The offset just after the first occurrence of `text`
    fn after(source: &str, text: &str) -> usize {
        source.find(text).unwrap() + text.len()
    }

    #[test]
    fn completes_names() {
        let mut playground = Playground::new();

        // A name in scope, with its type
        let source = "main () =\n    total = 1 + 2\n    printl";
        let completions = playground.complete(source, source.len());
        assert_eq!(&source[completions.from..], "printl");
        let println = completions.items.iter().find(|item| item.label == "println").expect("println");
        assert!(println.detail.as_deref().is_some_and(|detail| detail.contains("println")), "{println:?}");
        assert!(println.edits.is_empty());
        assert!(completions.items.iter().any(|item| item.label == "total"), "locals are offered");

        // A name which isn't in scope is imported when chosen
        let source = "main () =\n    v = remove_ind";
        let completions = playground.complete(source, source.len());
        let item = completions.items.iter().find(|item| item.label == "remove_index").expect("remove_index");
        assert_eq!(item.edits.len(), 1, "{item:?}");
        assert_eq!((item.edits[0].start, item.edits[0].end), (0, 0));
        assert!(item.edits[0].text.starts_with("import Std.Collections.Vec.remove_index"), "{item:?}");

        // The members of a module after a dot
        let source = "import Std.Collections.Vec\n\nmain () =\n    v = Vec.";
        let completions = playground.complete(source, source.len());
        assert_eq!(completions.from, source.len());
        assert!(completions.items.iter().any(|item| item.label == "push"), "{:?}", completions.items.len());
    }

    #[test]
    fn fixes_a_missing_import() {
        let mut playground = Playground::new();
        let source = "main () =\n    start = now ()\n    println (start.elapsed ())\n";
        let fixes = playground.fixes(source);

        let fix = fixes.iter().find(|fix| fix.title == "Import `now` from Std.Time.Instant").expect("an import");
        assert_eq!(&source[fix.start..fix.end], "now");
        assert_eq!((fix.edit.start, fix.edit.end), (0, 0));
        assert_eq!(fix.edit.text, "import Std.Time.Instant.now\n");

        assert!(playground.fixes("main () = println 1\n").is_empty());
    }

    #[test]
    fn hovers_and_finds_definitions() {
        let mut playground = Playground::new();
        let source = "double (x: I32): I32 = x * 2\n\nmain () =\n    total = double 4\n    println total\n";

        let hover = playground.hover(source, after(source, "    println tot"));
        assert_eq!(hover.as_deref(), Some("total : I32"));

        // Defined in the file being edited
        let definition = playground.definition(source, after(source, "total = dou")).expect("double");
        assert!(definition.in_editor);
        assert_eq!((definition.start, definition.end), (0, "double".len()));

        // Defined in the standard library
        let definition = playground.definition(source, after(source, "    printl")).expect("println");
        assert!(!definition.in_editor);
        assert_eq!(definition.name, "println");
        assert_eq!(definition.path, "Print.an");
        assert!(definition.line > 1, "{definition:?}");
        assert!(definition.module.starts_with("Std."), "{definition:?}");
    }

    #[test]
    fn requires_main() {
        let compiled = Playground::new().compile("add (a: I32) (b: I32): I32 = a + b\n");
        assert_eq!(errors(&compiled.problems), 1);
        assert!(compiled.c.is_none());
    }
}
