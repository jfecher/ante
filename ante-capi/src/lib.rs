//! A non-final C API made just to expose the minimal API for ADocGen to query the compiler for
//! parsed code, typed signatures, modules, and doc comments. This may expand or be changed completely
//! in the future.
//!
//! Items are currently addressed by (module index, item index). The central object is a [Session] which
//! is the state of a project and is immutable once created.
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString, c_char},
    panic::catch_unwind,
    path::Path,
    ptr,
};

use ante::{
    diagnostics::Location,
    find_files::{self, CrateGraph},
    incremental::{
        Db, ExportedDefinitions, ExportedTypes, GetCrateGraph, GetItem, Parse, TargetPointerSize, TypeCheck,
    },
    name_resolution::namespace::{CrateId, SourceFileId},
    parser::{
        context::TopLevelContext,
        cst::{Expr, ItemName, Pattern, TopLevelItem, TopLevelItemKind},
        ids::{IdStore, NameStore, PatternId, TopLevelId},
    },
    paths::{dotted_file_module, stdlib_path},
};

pub struct Session {
    crate_name: CString,
    modules: Vec<Module>,
}

struct Module {
    name: CString,
    path: CString,
    items: Vec<Item>,
}

struct Item {
    kind: ItemKind,
    line: u32,
    name: CString,
    signature: CString,
    /// Empty if the item has no doc comment
    doc: CString,
    /// The full name of the module defining this item. Empty if the item is not a re-export
    origin: CString,
    /// The item's type encoded for search. Empty if the item has no type of its own
    search_type: CString,
    /// The names an item defines besides itself, such as the variants of a type
    members: Vec<Member>,
}

struct Member {
    name: CString,
    search_type: CString,
}

#[repr(u32)]
#[derive(Clone, Copy)]
enum ItemKind {
    Definition = 0,
    Type = 1,
    Trait = 2,
    Effect = 3,
    Impl = 4,
    Comptime = 5,
    Implicit = 6,
}

fn c_string(s: String) -> CString {
    c_string_from_bytes(s.into_bytes())
}

fn c_string_from_bytes(mut bytes: Vec<u8>) -> CString {
    bytes.retain(|&byte| byte != 0);
    unsafe { CString::from_vec_unchecked(bytes) }
}

fn kind_of(kind: &TopLevelItemKind) -> ItemKind {
    match kind {
        TopLevelItemKind::Definition(definition) if definition.implicit => ItemKind::Implicit,
        TopLevelItemKind::Definition(_) => ItemKind::Definition,
        TopLevelItemKind::TypeDefinition(_) => ItemKind::Type,
        TopLevelItemKind::TraitDefinition(_) => ItemKind::Trait,
        TopLevelItemKind::EffectDefinition(_) => ItemKind::Effect,
        TopLevelItemKind::TraitImpl(_) => ItemKind::Impl,
        TopLevelItemKind::Comptime(_) => ItemKind::Comptime,
    }
}

fn exported_items(db: &Db, file: SourceFileId) -> Vec<TopLevelId> {
    let definitions = ExportedDefinitions(file).get(db);
    let members = definitions.type_members.values().flat_map(|members| members.values());
    let types = ExportedTypes(file).get(db);
    definitions.definitions.values().chain(members).chain(types.values()).map(|name| name.top_level_item).collect()
}

fn load_module(db: &Db, graph: &CrateGraph, crate_name: &str, path: &Path, file: SourceFileId) -> Module {
    let exported = exported_items(db, file);

    let mut items = load_items(db, file, &exported, "");
    for (module, origin) in reexport_origins(graph, file, &exported) {
        items.extend(load_items(db, origin, &exported, &module));
    }

    Module { name: c_string(dotted_file_module(crate_name, path)), path: path_c_string(path), items }
}

/// The items of `file` in `exported`, in the order they are defined in.
/// `origin` is the name of the module `file` defines if these are re-exports, and empty otherwise.
fn load_items(db: &Db, file: SourceFileId, exported: &[TopLevelId], origin: &str) -> Vec<Item> {
    let parse = Parse(file).get(db);
    let items = parse.cst.top_level_items.iter().filter(|item| exported.contains(&item.id));
    items
        .filter_map(|item| {
            let context: &TopLevelContext = parse.top_level_data.get(&item.id)?;
            let (search_type, members) = search_types(db, item);
            Some(Item {
                kind: kind_of(&item.kind),
                line: name_location(item.kind.name(), context).span.start.line_number,
                name: c_string(item.kind.name().to_string(context)),
                signature: c_string(signature(db, item, context)),
                doc: c_string(item.comments.join("\n")),
                origin: c_string(origin.to_string()),
                search_type: c_string(search_type),
                members,
            })
        })
        .collect()
}

/// The other modules defining items in `exported`, which `file` re-exports. Ordered by module name.
fn reexport_origins(graph: &CrateGraph, file: SourceFileId, exported: &[TopLevelId]) -> BTreeMap<String, SourceFileId> {
    let origins = exported.iter().map(|id| id.source_file).filter(|origin| *origin != file);
    origins.filter_map(|origin| Some((origin_of(graph, origin)?, origin))).collect()
}

/// The name of the module the given file defines
fn origin_of(graph: &CrateGraph, file: SourceFileId) -> Option<String> {
    let crate_ = graph.get(&file.crate_id)?;
    let (path, _) = crate_.source_files().iter().find(|(_, id)| **id == file)?;
    Some(dotted_file_module(&crate_.name, path))
}

fn path_c_string(path: &Path) -> CString {
    c_string_from_bytes(path.as_os_str().as_encoded_bytes().to_vec())
}

/// Return a string representing the signature of the given item
fn signature(db: &Db, item: &TopLevelItem, context: &TopLevelContext) -> String {
    if is_annotated(&item.kind, context) {
        return item.display_signature(context).to_string();
    }
    let (desugared, _) = GetItem(item.id).get(db);
    let check = TypeCheck(item.id).get(db);
    desugared.display_typed_signature(&check.result.context, db).to_string()
}

/// The item's own type encoded for search, and each other name it defines
fn search_types(db: &Db, item: &TopLevelItem) -> (String, Vec<Member>) {
    let check = TypeCheck(item.id).get(db);
    let context = &check.result.context;
    let own_name = item.kind.name().single_name(context);
    let is_value = match &item.kind {
        TopLevelItemKind::TypeDefinition(definition) => definition.body.defines_constructor(),
        TopLevelItemKind::TraitDefinition(_) | TopLevelItemKind::EffectDefinition(_) => false,
        _ => true,
    };

    let mut own_type = String::new();
    let mut members = Vec::new();

    // Sorted so that members are listed in the order they are defined in
    let mut types: Vec<_> = check.result.generalized.iter().collect();
    types.sort_by_key(|(name, _)| **name);

    for (name, typ) in types {
        let encoded = typ.search_json(&check.bindings, context, db);
        if Some(*name) == own_name {
            own_type = if is_value { encoded } else { String::new() };
        } else if let Some(member) = context.try_get_name(*name) {
            members.push(Member { name: c_string(member.to_string()), search_type: c_string(encoded) });
        }
    }
    (own_type, members)
}

/// True if a definition's full type is written in source
fn is_annotated(kind: &TopLevelItemKind, context: &TopLevelContext) -> bool {
    let TopLevelItemKind::Definition(definition) = kind else { return true };
    match context.get_expr(definition.rhs) {
        Expr::Lambda(lambda) => lambda.return_type.is_some(),
        Expr::TypeAnnotation(_) => true,
        _ => matches!(context.get_pattern(definition.pattern), Pattern::TypeAnnotation(..)),
    }
}

fn name_location<'a>(name: ItemName, context: &'a TopLevelContext) -> &'a Location {
    match name {
        ItemName::Single(name) => &context.name_locations[name],
        ItemName::Pattern(pattern) => pattern_name_location(pattern, context),
        ItemName::None => &context.location,
    }
}

fn pattern_name_location(pattern: PatternId, context: &TopLevelContext) -> &Location {
    match context.get_pattern(pattern) {
        Pattern::Variable(name) | Pattern::Alias(name, _) | Pattern::ConstructorRest(_, _, Some(name)) => {
            &context.name_locations[*name]
        },
        Pattern::TypeAnnotation(inner, _) => pattern_name_location(*inner, context),
        Pattern::Or(alts) if !alts.is_empty() => pattern_name_location(alts[0], context),
        _ => &context.pattern_locations[pattern],
    }
}

fn load_session(root: &Path) -> Option<Session> {
    let mut db = Db::default();
    TargetPointerSize.set(&mut db, 8);
    find_files::populate_crates_and_files(&mut db, root, &[]);

    let is_stdlib = same_directory(root, &stdlib_path());
    let crate_id = if is_stdlib { CrateId::STDLIB } else { CrateId::LOCAL };

    let graph = GetCrateGraph.get(&db);
    let crate_ = graph.get(&crate_id)?;
    let modules =
        crate_.source_files().iter().map(|(path, file)| load_module(&db, &graph, &crate_.name, path, *file)).collect();
    Some(Session { crate_name: c_string(crate_.name.clone()), modules })
}

fn same_directory(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(unix)]
fn path_from_c(path: &CStr) -> Option<&Path> {
    use std::os::unix::ffi::OsStrExt;
    Some(Path::new(std::ffi::OsStr::from_bytes(path.to_bytes())))
}

#[cfg(not(unix))]
fn path_from_c(path: &CStr) -> Option<&Path> {
    path.to_str().ok().map(Path::new)
}

unsafe fn module<'a>(s: *const Session, m: usize) -> Option<&'a Module> {
    unsafe { s.as_ref() }?.modules.get(m)
}

unsafe fn item<'a>(s: *const Session, m: usize, i: usize) -> Option<&'a Item> {
    unsafe { module(s, m) }?.items.get(i)
}

unsafe fn member<'a>(s: *const Session, m: usize, i: usize, j: usize) -> Option<&'a Member> {
    unsafe { item(s, m, i) }?.members.get(j)
}

fn as_ptr(string: Option<&CStr>) -> *const c_char {
    string.map_or(ptr::null(), CStr::as_ptr)
}

/// Create a session for the Ante project in `root`, which should contain the `src` directory.
/// Returns null if `root` is null or the project could not be loaded.
///
/// # Safety
/// `root` must be null or a valid nul-terminated C-string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_session_new(root: *const c_char) -> *mut Session {
    if root.is_null() {
        return ptr::null_mut();
    }
    let Some(root) = path_from_c(unsafe { CStr::from_ptr(root) }) else { return ptr::null_mut() };

    // Catch any possible panics
    match catch_unwind(|| load_session(root)) {
        Ok(Some(session)) => Box::into_raw(Box::new(session)),
        _ => ptr::null_mut(),
    }
}

/// Free a session and every string it returned. Freeing null does nothing.
///
/// # Safety
/// `s` must be null or an unfreed session from [ante_session_new] which no thread is still using
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_session_free(s: *mut Session) {
    if !s.is_null() {
        drop(unsafe { Box::from_raw(s) });
    }
}

/// The name of the crate being documented, from its `ante.toml` if it has one
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_crate_name(s: *const Session) -> *const c_char {
    as_ptr(unsafe { s.as_ref() }.map(|s| s.crate_name.as_c_str()))
}

/// The number of modules in the session's local project
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_module_count(s: *const Session) -> usize {
    unsafe { s.as_ref() }.map_or(0, |s| s.modules.len())
}

/// The module's full name, e.g. `Std.Collections.Vec`
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_module_name(s: *const Session, m: usize) -> *const c_char {
    as_ptr(unsafe { module(s, m) }.map(|module| module.name.as_c_str()))
}

/// The module's path relative to its crate's `src` directory, e.g. `Vec.an`
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_module_path(s: *const Session, m: usize) -> *const c_char {
    as_ptr(unsafe { module(s, m) }.map(|module| module.path.as_c_str()))
}

/// The number of items the given module exports
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_count(s: *const Session, m: usize) -> usize {
    unsafe { module(s, m) }.map_or(0, |module| module.items.len())
}

/// Returns:
/// - 0 for definitions
/// - 1 for types
/// - 2 for traits
/// - 3 for effects
/// - 4 for impls
/// - 5 for comptime
/// - 6 for implicit definitions
/// - UINT32_MAX for an invalid index
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_kind(s: *const Session, m: usize, i: usize) -> u32 {
    unsafe { item(s, m, i) }.map_or(u32::MAX, |item| item.kind as u32)
}

/// The name of the i'th item in the m'th module of the given session
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_name(s: *const Session, m: usize, i: usize) -> *const c_char {
    as_ptr(unsafe { item(s, m, i) }.map(|item| item.name.as_c_str()))
}

/// The item's `///` doc comment lines joined by newlines, or an empty string
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_doc(s: *const Session, m: usize, i: usize) -> *const c_char {
    as_ptr(unsafe { item(s, m, i) }.map(|item| item.doc.as_c_str()))
}

/// The item's signature mostly as written in source. If the item's type was inferred, the
/// signature is annotated with it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_signature(s: *const Session, m: usize, i: usize) -> *const c_char {
    as_ptr(unsafe { item(s, m, i) }.map(|item| item.signature.as_c_str()))
}

/// The source line an item's name is on
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_line(s: *const Session, m: usize, i: usize) -> u32 {
    unsafe { item(s, m, i) }.map_or(0, |item| item.line)
}

/// The full name of the module defining the item, e.g. `Std.String`, if the item is re-exported
/// by the m'th module instead of being defined in it. Otherwise this is an empty string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_origin_module(s: *const Session, m: usize, i: usize) -> *const c_char {
    as_ptr(unsafe { item(s, m, i) }.map(|item| item.origin.as_c_str()))
}

/// The item's type as search JSON, see `ante::type_inference::search`. Empty if it has none
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_search_type(s: *const Session, m: usize, i: usize) -> *const c_char {
    as_ptr(unsafe { item(s, m, i) }.map(|item| item.search_type.as_c_str()))
}

/// The number of other names the item defines, such as a type's variants
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_member_count(s: *const Session, m: usize, i: usize) -> usize {
    unsafe { item(s, m, i) }.map_or(0, |item| item.members.len())
}

/// The name of the j'th member of the given item
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_member_name(s: *const Session, m: usize, i: usize, j: usize) -> *const c_char {
    as_ptr(unsafe { member(s, m, i, j) }.map(|member| member.name.as_c_str()))
}

/// The type of the j'th member of the given item, encoded as in [ante_item_search_type]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ante_item_member_search_type(
    s: *const Session, m: usize, i: usize, j: usize,
) -> *const c_char {
    as_ptr(unsafe { member(s, m, i, j) }.map(|member| member.search_type.as_c_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdlib() -> Session {
        load_session(&stdlib_path()).expect("the stdlib should load")
    }

    fn item<'a>(session: &'a Session, module: &str, name: &str) -> &'a Item {
        let module = session.modules.iter().find(|m| m.name.to_str() == Ok(module)).expect("module should exist");
        module.items.iter().find(|item| item.name.to_str() == Ok(name)).expect("item should exist")
    }

    fn search_type(session: &Session, module: &str, name: &str) -> String {
        item(session, module, name).search_type.to_str().unwrap().to_string()
    }

    fn member_type(session: &Session, module: &str, name: &str, member: &str) -> String {
        let item = item(session, module, name);
        let member = item.members.iter().find(|m| m.name.to_str() == Ok(member)).expect("member should exist");
        member.search_type.to_str().unwrap().to_string()
    }

    fn signature(session: &Session, module: &str, name: &str) -> String {
        item(session, module, name).signature.to_str().unwrap().to_string()
    }

    #[test]
    fn signatures() {
        let session = stdlib();
        let stream = "Std.Stream";
        let hashmap = "Std.Collections.HashMap";

        // Annotated signatures are shown as written, without a name for unnamed implicits
        assert_eq!(
            signature(&session, stream, "iter"),
            "iter (stream: s) {Stream s a e} (f: fn a [env] -> Unit can e2) {Drop env e2}: Unit can e, e2"
        );

        // Inferred signatures are laid out the same way, eliding each place an annotation could
        assert_eq!(signature(&session, "Std.Print", "println"), "println (x: ref t) {Display t e}: Unit can Print, e");

        // An inferred closure environment is hidden but places which can't be elided are kept
        assert_eq!(
            signature(&session, hashmap, "keys"),
            "keys (m: ref HashMap k v): (fn Unit => Unit can Emit (ref 'm! k))"
        );

        // Long signatures have a parameter per line
        assert_eq!(
            signature(&session, stream, "map"),
            "map\n    (stream: s)\n    {Stream s a e}\n    (f: fn a [env] -> b can e2)\n    {Drop env e2}\n\
             : (once fn Unit => Unit can Emit b, e, e2)"
        );

        // Operators are parenthesized, pure functions have no effects clause and named implicits keep their name
        assert_eq!(signature(&session, "Std.Num", ">"), "(>) (a: ref t) (b: ref t) {cmp: Cmp t}: Bool");

        // Tuple patterns are written infix
        assert_eq!(signature(&session, "Std.Prelude", "first"), "first ((a: _), (_: b)) {Drop b e}: _ can e");
    }

    #[test]
    fn search_types() {
        let session = stdlib();
        let vec = "Std.Collections.Vec";
        let prelude = "Std.Prelude";

        // References keep their kind but not their place
        assert_eq!(search_type(&session, vec, "len"), r#"{"p":[["ref",["Vec",0]]],"i":[],"r":"Usz","e":[]}"#);
        assert_eq!(
            search_type(&session, vec, "push"),
            r#"{"p":[["mut",["Vec",0]],0],"i":[],"r":"Unit","e":["Mutate","Panic"]}"#
        );

        // Implicit parameters are separate, without their effect or impl arguments
        assert_eq!(search_type(&session, vec, "of"), r#"{"p":[0],"i":[["Stream",0,1]],"r":["Vec",1],"e":["Panic"]}"#);

        // Inferred types are numbered the same way as annotated ones
        assert_eq!(
            search_type(&session, prelude, "|>"),
            r#"{"p":[0,{"p":[0],"i":[],"r":1,"e":[]}],"i":[],"r":1,"e":[]}"#
        );

        // Impls are the trait they implement
        assert_eq!(search_type(&session, vec, "stream_vec"), r#"["Stream",["Vec",0],0]"#);

        // Only a struct shares its name with a constructor
        assert_eq!(search_type(&session, prelude, "Maybe"), "");
        assert_eq!(search_type(&session, prelude, "Panic"), "");
        assert_eq!(search_type(&session, prelude, "Cast"), "");
        assert_eq!(search_type(&session, "Std.Range", "Range"), r#"{"p":[0,0],"i":[],"r":["Range",0],"e":[]}"#);

        // Variants, methods and operations are members
        assert_eq!(member_type(&session, prelude, "Maybe", "Some"), r#"{"p":[0],"i":[],"r":["Maybe",0],"e":[]}"#);
        assert_eq!(member_type(&session, prelude, "Maybe", "None"), r#"["Maybe",0]"#);
        assert_eq!(
            member_type(&session, prelude, "Panic", "panic"),
            r#"{"p":["String"],"i":[],"r":"Never","e":["Panic"]}"#
        );
        assert_eq!(member_type(&session, prelude, "Cast", "cast"), r#"{"p":[0],"i":[["Cast",0,1]],"r":1,"e":[]}"#);
    }
}
