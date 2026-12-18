use std::process::{Command, Output};

use tempfile::tempdir;

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed with status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn init_creates_a_runnable_program() {
    let directory = tempdir().unwrap();
    let project = directory.path().join("hello-world");
    let ante = env!("CARGO_BIN_EXE_ante");

    let init = Command::new(ante).arg("init").arg(&project).output().unwrap();
    assert_success(&init);

    let run = Command::new(ante).args(["run", "--backend", "c"]).current_dir(&project).output().unwrap();
    assert_success(&run);

    let i_love_my_windows_compatible_string = String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n");
    assert_eq!(i_love_my_windows_compatible_string, "Hello, World!\n");
}

/// Create a project in a temporary directory from `(path, contents)` pairs and type check it
fn check_project(files: &[(&str, &str)]) -> Output {
    let directory = tempdir().unwrap();
    let project = directory.path();
    std::fs::write(project.join("ante.toml"), "name = \"P\"\n").unwrap();
    for (path, contents) in files {
        let path = project.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    let ante = env!("CARGO_BIN_EXE_ante");
    Command::new(ante).args(["--check", "--no-color", "src/main.an"]).current_dir(project).output().unwrap()
}

#[test]
fn module_file_names_may_start_lowercase() {
    let main = "import P.Util.item\nimport P.Dir.Thing.thing\n\nmain () = ignore (item + thing)\n";
    let output = check_project(&[
        ("src/main.an", main),
        ("src/util.an", "#pub\nitem: I32 = 2\n"),
        ("src/dir/thing.an", "#pub\nthing: I32 = 3\n"),
        // Ambiguous modules are only an error when used
        ("src/unused.an", ""),
        ("src/Unused.an", ""),
    ]);
    assert_success(&output);
}

#[test]
fn crate_names_may_start_lowercase() {
    let main = "import Foo.Bar.x\nimport AParser.Parse.y\nimport MyApp.Util.z\n\nmain () = ignore (x + y + z)\n";
    let output = check_project(&[
        ("ante.toml", "name = \"myApp\"\n"),
        ("src/main.an", main),
        ("src/util.an", "#pub\nz: I32 = 1\n"),
        ("deps/foo/src/bar.an", "#pub\nx: I32 = 2\n"),
        ("deps/baz/ante.toml", "name = \"aParser\"\n"),
        ("deps/baz/src/parse.an", "#pub\ny: I32 = 3\n"),
    ]);
    assert_success(&output);
}
