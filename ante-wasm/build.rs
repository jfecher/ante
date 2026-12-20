//! Embeds the standard library's source in the compiled module, since a browser has no
//! file system to read it from.
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest_dir.parent().unwrap().join("stdlib").join("src");
    println!("cargo:rerun-if-changed={}", src.display());

    let mut files = Vec::new();
    collect_source_files(&src, &mut files);
    files.sort();

    // Paths are relative to `src`, as the compiler names modules by them
    let mut generated = String::from("pub const STDLIB: &[(&str, &str)] = &[\n");
    for file in files {
        let relative = file.strip_prefix(&src).unwrap();
        let relative = relative.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
        generated.push_str(&format!("    ({relative:?}, include_str!({:?})),\n", file.display().to_string()));
    }
    generated.push_str("];\n");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("stdlib.rs");
    fs::write(out, generated).unwrap();
}

fn collect_source_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_source_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "an") {
            files.push(path);
        }
    }
}
