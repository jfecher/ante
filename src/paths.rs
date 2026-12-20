use std::{
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
};

/// Returns the default name of the outputted binary file
/// as a result of compiling the program with the given entry module.
pub fn binary_name(module_name: &str) -> PathBuf {
    let path = if cfg!(target_os = "windows") {
        PathBuf::from(module_name).with_extension("exe")
    } else {
        PathBuf::from(module_name).with_extension("")
    };

    std::fs::canonicalize(&path).unwrap_or(path)
}

/// The C compiler used to compile C output and link binaries. Uses `$CC` if set, otherwise
/// `clang` on Windows and `cc` elsewhere.
pub fn c_compiler() -> String {
    match std::env::var("CC") {
        Ok(cc) if !cc.is_empty() => cc,
        _ if cfg!(target_os = "windows") => "clang".to_string(),
        _ => "cc".to_string(),
    }
}

/// The path to the runtime every program is linked with
pub fn runtime_path() -> PathBuf {
    let object = stdlib_path().join("runtime.o");
    if object.is_file() {
        return object;
    }

    match std::env::var_os("ANTE_RUNTIME_PATH") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env!("ANTE_RUNTIME_PATH")),
    }
}

/// The path to the runtime compiled to LLVM bitcode. If `clang` wasn't found when the compiler
/// was built, this will not exist.
pub fn runtime_bitcode_path() -> Option<PathBuf> {
    Some(stdlib_path().join("runtime.bc")).filter(|path| path.is_file())
}

pub fn stdlib_path() -> PathBuf {
    let raw_path = std::env::var_os("ANTE_STDLIB_DIR").unwrap_or(env!("ANTE_STDLIB_DIR").into());
    std::fs::canonicalize(&raw_path).unwrap_or_else(|err| {
        let raw_path = raw_path.display();
        panic!("Couldn't canonicalize stdlib path {raw_path} : {err}");
    })
}

/// Returns "Prelude.an"
pub fn prelude_path_relative_to_stdlib_source_folder() -> &'static std::path::Path {
    std::path::Path::new("Prelude.an")
}

/// The module path of a source file or directory, given its path relative to `src`.
/// The first letter of each module is case-insensitive so `foo/bar.an` is `Foo.Bar`.
pub fn module_path(rel_path: &Path) -> PathBuf {
    rel_path
        .components()
        .map(|component| match component {
            Component::Normal(segment) => capitalize(segment),
            other => other.as_os_str().to_owned(),
        })
        .collect()
}

/// The name of the module for the given file stem or directory name
pub fn module_name(segment: &OsStr) -> String {
    capitalize(segment).to_string_lossy().into_owned()
}

fn capitalize(segment: &OsStr) -> OsString {
    let Some(segment) = segment.to_str() else { return segment.to_owned() };
    capitalize_string(segment).into()
}

// Small helper function to capitalize strings
pub fn capitalize_string(name: &str) -> String {
    let mut chars = name.chars();
    let first = chars.next();
    match first {
        Some(f) => f.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Format a module: `CrateName.Module.Path` given a capitalized module path such as `Module/Path.an`.
pub fn dotted_module_path(crate_name: &str, module_path: &Path) -> String {
    let mut dotted = crate_name.to_owned();
    for component in module_path.with_extension("").components() {
        dotted.push('.');
        dotted.push_str(&component.as_os_str().to_string_lossy());
    }
    dotted
}

/// The module a file defines: `Std` and `Foo/bar.an` give `Std.Foo.Bar`
pub fn dotted_file_module(crate_name: &str, rel_path: &Path) -> String {
    dotted_module_path(crate_name, &module_path(rel_path))
}

/// Format an import path: `CrateName.Module.Path.itemName` given a capitalized module path.
pub fn format_module_path(crate_name: &str, module_path: &Path, item_name: &str) -> String {
    format!("{}.{item_name}", dotted_module_path(crate_name, module_path))
}
