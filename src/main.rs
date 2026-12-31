//! Welcome to this repository! You're in the entry point to the program where we handle
//! command-line arguments and invoke the rest of the compiler.
//!
//! Compared to a traditional pipeline-style compiler, the main difference in architecture
//! of this compiler comes from it being pull-based rather than push-based. So instead of
//! starting by lexing everything, then parsing, name resolution, type inference, etc.,
//! we start by saying "I want a compiled program!" Then the function to get us a compiled
//! program says "well, I need a type-checked Ast for that." Then our type inference pass
//! says "I need a name-resolved ast," and so on. So this compiler still has the same
//! passes you know and love (and listed further down), they're just composed together a
//! bit differently. The main advantage of this architecture is that each step and its
//! dependencies can be cached, preventing repeated work. This is important when the
//! compiler is invoked from Ante's language server, ante-ls.
//!
//! List of compiler passes and the source file to find more about them in:
//! - Lexing `src/lexer/mod.rs`
//! - Parsing `src/parser/mod.rs`
//! - Definition Collection `src/definition_collection/mod.rs`
//! - Name Resolution `src/name_resolution/mod.rs`
//! - Type Inference `src/type_inference/cst_traversal.rs`
//! - Mir Translation `src/mir/builder/mod.rs`
//!   There are a number of passes on Mir, some necessary, some merely optimizations. They are
//!   listed in order in `src/mir/pipeline.rs`:
//!   - Inlining `src/mir/inline.rs` and `src/mir/local_handlers.rs`
//!   - Handler Lowering `src/mir/handlers.rs`, `src/mir/frames.rs` and `src/mir/coroutine.rs`
//!   - Unwind Lowering `src/mir/unwind.rs`
//!   - Monomorphization `src/mir/monomorphize.rs`
//!   - Existentialization `src/mir/existentialization/mod.rs`, used instead of monomorphization in
//!     unoptimized builds
//!   - Evidence Lowering `src/mir/lower_evidence.rs`
//!   - Select Largest Variant `src/mir/variants.rs`
//!   - Closure Lowering `src/mir/closures.rs`
//! - Backend Codegen - choose your backend:
//!   - LLVM `src/codegen/llvm/mod.rs`
//!   - C `src/codegen/c/mod.rs`
//!
//! Non-passes:
//! - `src/errors.rs`: Defines each error used in the program as well as the `Location` struct
//! - `src/incremental.rs`: Some plumbing for the inc-complete library which also defines
//!   which functions we're caching the result of.
#![allow(mismatched_lifetime_syntaxes)]

use ante::{
    cli::{
        self, Cli, CommandError, Commands, CompileArgs, Completions, EmitTarget, FileArgs, GenericsStrategy, OptLevel,
        TargetCpu,
    },
    codegen, dependencies,
    diagnostics::{Diagnostic, DiagnosticKind, collect_all_diagnostics},
    files::{make_compiler, write_metadata},
    find_files,
    incremental::{
        self, Db, GetCrateGraph, OverflowChecks, Parse, Resolve, TargetPointerSize, TypeCheck, ValidateExports,
    },
    lexer, mir,
    mir::pipeline::collect_all_items,
    name_resolution::namespace::{CrateId, LocalModuleId, SourceFileId},
    parser::{self, ids::TopLevelName},
    paths::binary_name,
    project,
    timings::{print_total_time_of_phases, time_phase},
};
use clap::{CommandFactory, Parser};
use colored::Colorize;
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(feature = "llvm")]
use ante::codegen::llvm::codegen_llvm;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct CompileRequest {
    options: CompileArgs,
    files: Vec<PathBuf>,
    is_project: bool,
    run: bool,
    delete_binary: bool,
    check: bool,
    emit: Option<EmitTarget>,
    emit_all: bool,
    program_args: Vec<OsString>,
}

impl CompileRequest {
    fn files(args: FileArgs) -> Self {
        CompileRequest {
            options: args.compile,
            files: args.files,
            is_project: false,
            run: !args.build,
            delete_binary: args.delete_binary,
            check: args.check,
            emit: args.emit,
            emit_all: args.emit_all,
            program_args: Vec::new(),
        }
    }

    fn project(options: CompileArgs, run: bool, delete_binary: bool, program_args: Vec<OsString>) -> Self {
        CompileRequest {
            options,
            files: find_files::find_project_main_file().map(|path| vec![path]).unwrap_or_default(),
            is_project: true,
            run,
            delete_binary,
            check: false,
            emit: None,
            emit_all: false,
            program_args,
        }
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{}: {error}", "error".red());
        std::process::exit(1)
    }
}

fn run() -> Result<(), CommandError> {
    if let Ok(Completions { shell_completion }) = Completions::try_parse() {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        clap_complete::generate(shell_completion, &mut cmd, name, &mut std::io::stdout());
    } else {
        let Cli { command, file } = Cli::parse().validate().unwrap_or_else(|error| error.exit());
        match command {
            Some(Commands::Build(args)) => compile(CompileRequest::project(args.compile, false, false, Vec::new())),
            Some(Commands::Run(args)) => {
                compile(CompileRequest::project(args.compile, true, args.delete_binary, args.program_args))
            },
            Some(Commands::Add(args)) => dependencies::add_dependency(&args.dep_url)?,
            Some(Commands::Init(args)) => project::init_project(&args.path)?,
            None => compile(CompileRequest::files(file)),
        }
    }

    Ok(())
}

fn compile(request: CompileRequest) {
    let options = &request.options;
    incremental::set_trace_enabled(options.show_queries);

    if let Some(threads) = options.threads {
        rayon::ThreadPoolBuilder::new().num_threads(threads).build_global().expect("Failed to create thread pool");
    }

    let checks_whole_program = request.check
        || matches!(request.emit, None | Some(EmitTarget::Ir | EmitTarget::MirMono | EmitTarget::MirExist));

    // Checking part of the program can reuse the stdlib cache but would leave one it writes incomplete
    let reads_stdlib_cache =
        checks_whole_program || matches!(request.emit, Some(EmitTarget::AstT | EmitTarget::Mir | EmitTarget::MirOpt));
    let stdlib_cache = options.stdlib_cache.as_deref().filter(|_| reads_stdlib_cache);
    let (mut compiler, mut metadata_file) = make_compiler(&request.files, options.incremental, stdlib_cache);
    if stdlib_cache.is_some() && !checks_whole_program {
        metadata_file = None;
    }

    let program_name = get_program_name(&mut compiler, &request);

    // TODO: Pointer size should be configurable depending on the target machine
    TargetPointerSize.set(&mut compiler, std::mem::size_of::<usize>() as u32);

    if options.show_time {
        eprintln!("Phase timings:");
        print_phase_timings(&mut compiler);
    }

    let opt_level = optimization_level(options);
    let generics = generics_strategy(options, opt_level);
    OverflowChecks.set(&mut compiler, opt_level == OptLevel::O0);

    let mut program_status = 0;
    let diagnostics = match request.emit {
        _ if request.check => time_phase("Diagnostics", options.show_time, || collect_all_diagnostics(&mut compiler)),
        Some(EmitTarget::Tokens) => {
            display_tokens(&compiler);
            BTreeSet::new()
        },
        Some(EmitTarget::Ast) => display_parse_tree(&mut compiler, request.emit_all),
        Some(EmitTarget::AstR) => display_name_resolution(&mut compiler, request.emit_all),
        Some(EmitTarget::AstT) => display_type_checking(&mut compiler, true, request.emit_all),
        Some(EmitTarget::Mir) => display_mir(&mut compiler, request.emit_all),
        Some(EmitTarget::MirOpt) => display_optimized_mir(&mut compiler),
        Some(EmitTarget::MirMono) => display_lowered_mir(&mut compiler, GenericsStrategy::Mono),
        Some(EmitTarget::MirExist) => display_lowered_mir(&mut compiler, GenericsStrategy::Existential),
        Some(EmitTarget::Ir) => {
            let backend = resolve_backend(options.backend);
            display_ir(&mut compiler, backend, options.show_time, opt_level, options.target_cpu, generics)
        },
        None => {
            let link_options = build_link_options(&mut compiler, options);
            let diagnostics;
            (diagnostics, program_status) = codegen_all(
                &mut compiler,
                resolve_backend(options.backend),
                &program_name,
                request.run,
                request.delete_binary,
                options.show_time,
                opt_level,
                options.target_cpu,
                generics,
                options.bin.as_deref(),
                &link_options,
                &request.program_args,
            );
            diagnostics
        },
    };

    let error_count = display_diagnostics(&diagnostics, &compiler, options.no_color);

    if let Some(metadata_file) = metadata_file {
        let result = time_phase("Write metadata", options.show_time, || write_metadata(&compiler, &metadata_file));
        if let Err(error) = result {
            eprintln!("\n{error}");
        }
    }

    if options.show_time {
        print_total_time_of_phases();
    }

    // Cheat a bit to exit faster. It's the OS's problem now
    std::mem::forget(compiler);

    if error_count != 0 {
        std::process::exit(1);
    }
    if program_status != 0 {
        std::process::exit(program_status);
    }
}

/// Return the name of the program which will be used for the name of the output executable
fn get_program_name(compiler: &mut Db, request: &CompileRequest) -> String {
    let name = if request.is_project { project_program_name(compiler) } else { files_to_program_name(&request.files) };

    // If --delete-binary is set the name doesn't matter anyway so append a per-process id
    // to prevent races when running tests on the same files over multiple backends.
    if request.delete_binary { format!("{name}_{}", std::process::id()) } else { name }
}

/// Resolve the effective backend from the user's `--backend` choice, exiting with an error
/// for any backend this compiler cannot run. When `--backend` is omitted the priority is:
/// - debug: cranelift > llvm > c
/// - release: llvm > c
fn resolve_backend(requested: Option<cli::Backend>) -> cli::Backend {
    use cli::Backend;
    match requested {
        Some(Backend::Cranelift) => {
            eprintln!("The cranelift backend is not yet implemented");
            std::process::exit(1);
        },
        Some(Backend::Llvm) if !cfg!(feature = "llvm") => {
            eprintln!(
                "This compiler was built without the 'llvm' feature, so the llvm backend is \
                 unavailable. Rebuild with `cargo build --features llvm` to enable it."
            );
            std::process::exit(1);
        },
        Some(backend) => backend,
        None if cfg!(feature = "llvm") => Backend::Llvm,
        None => Backend::C,
    }
}

/// Force the front-end passes (parse, name resolution, type inference) in dependency
/// order so each has its own `--show-time` line. inc-complete caches the results, so
/// the downstream compile mode reuses them.
fn print_phase_timings(compiler: &mut Db) {
    let item_ids = time_phase("Parsing", true, || collect_all_items(compiler));

    // Per-item: rolls up dependent definition-collection queries into this bucket.
    time_phase("Name resolution", true, || {
        let compiler = &*compiler;
        item_ids.par_iter().for_each(|id| {
            Resolve(*id).get(compiler);
        });
    });

    // Per-item: rolls up the type-check dependency graph and SCC partitioning.
    time_phase("Type inference", true, || {
        let compiler = &*compiler;
        for crate_id in GetCrateGraph.get(compiler).keys() {
            incremental::TypeCheckDependencyGraph(*crate_id).get(compiler);
        }
        item_ids.par_iter().for_each(|id| {
            incremental::TypeCheck(*id).get(compiler);
        });
    });
}

/// Translate the CLI optimization flags into a single [`OptLevel`]. Explicit `-O` wins when
/// the user provided a non-default value; otherwise `--release` implies O2.
fn optimization_level(args: &CompileArgs) -> OptLevel {
    match args.opt_level {
        '1' => OptLevel::O1,
        '2' => OptLevel::O2,
        '3' => OptLevel::O3,
        's' => OptLevel::Os,
        'z' => OptLevel::Oz,
        _ if args.release => OptLevel::O2,
        _ => OptLevel::O0,
    }
}

/// Existentialization is the default for unoptimized builds and monomorphization otherwise
fn generics_strategy(args: &CompileArgs, opt_level: OptLevel) -> GenericsStrategy {
    match args.generics {
        Some(strategy) => strategy,
        None if opt_level == OptLevel::O0 => GenericsStrategy::Existential,
        None => GenericsStrategy::Mono,
    }
}

/// Returns a pair of (error count, warning count)
fn classify_diagnostics(diagnostics: &BTreeSet<Diagnostic>) -> (usize, usize) {
    let mut error_count = 0;
    let mut warning_count = 0;
    for diagnostic in diagnostics {
        match diagnostic.kind() {
            DiagnosticKind::Error => error_count += 1,
            DiagnosticKind::Warning => warning_count += 1,
            DiagnosticKind::Note => (),
        }
    }
    (error_count, warning_count)
}

/// Print each diagnostic followed by a summary line, returning the error count.
fn display_diagnostics(diagnostics: &BTreeSet<Diagnostic>, compiler: &Db, no_color: bool) -> usize {
    let (error_count, warning_count) = classify_diagnostics(diagnostics);
    for diagnostic in diagnostics {
        eprintln!("{}", diagnostic.display(!no_color, compiler));
    }

    let warnings = format!("{warning_count} warning{}", if warning_count == 1 { "" } else { "s" });
    let warnings = if no_color || warning_count == 0 { warnings.normal() } else { warnings.yellow() };

    if error_count != 0 {
        let errors = format!("{error_count} error{}", if error_count == 1 { "" } else { "s" });
        let errors = if no_color { errors.normal() } else { errors.red() };
        eprintln!("Found {errors} and {warnings}");
    } else if warning_count != 0 {
        eprintln!("Compiled with {warnings}");
    }
    error_count
}

fn display_tokens(compiler: &Db) {
    let crates = GetCrateGraph.get(compiler);
    let local_crate = &crates[&CrateId::LOCAL];

    for file_id in local_crate.source_files().values() {
        let file = file_id.get(compiler);
        let tokens = lexer::Lexer::new(&file.contents).collect::<Vec<_>>();
        for (token, _) in tokens {
            println!("{token}");
        }
    }
}

/// Iterate the source files of the local crate (or all crates when `emit_all`), invoking
/// `f` for each and collecting the diagnostics it returns.
fn for_each_emitted_file(
    compiler: &mut Db, emit_all: bool, mut f: impl FnMut(&mut Db, SourceFileId) -> BTreeSet<Diagnostic>,
) -> BTreeSet<Diagnostic> {
    let crates = GetCrateGraph.get(compiler);
    let mut diagnostics = BTreeSet::new();
    for (crate_id, crate_) in crates.iter() {
        if emit_all || *crate_id == CrateId::LOCAL {
            for file in crate_.source_files().values() {
                diagnostics.extend(f(compiler, *file));
            }
        }
    }
    diagnostics
}

fn display_parse_tree(compiler: &mut Db, emit_all: bool) -> BTreeSet<Diagnostic> {
    for_each_emitted_file(compiler, emit_all, |compiler, file| {
        let result = Parse(file).get(compiler);
        println!("{}", result.cst.display(&result.top_level_data));
        compiler.get_accumulated_uncached(Parse(file))
    })
}

fn display_name_resolution(compiler: &mut Db, emit_all: bool) -> BTreeSet<Diagnostic> {
    for_each_emitted_file(compiler, emit_all, |compiler, file| {
        let parse = Parse(file).get(compiler);
        let mut diagnostics = BTreeSet::new();
        for item in &parse.cst.top_level_items {
            diagnostics.extend(compiler.get_accumulated_uncached(Resolve(item.id)));
        }
        diagnostics.extend(compiler.get_accumulated_uncached(ValidateExports(file)));
        println!("{}", parse.cst.display_resolved(&parse.top_level_data, compiler));
        diagnostics
    })
}

fn display_type_checking(compiler: &mut Db, show_types: bool, emit_all: bool) -> BTreeSet<Diagnostic> {
    for_each_emitted_file(compiler, emit_all, |compiler, file| {
        let parse = Parse(file).get(compiler);
        let mut diagnostics = BTreeSet::new();
        for item in &parse.cst.top_level_items {
            diagnostics.extend(compiler.get_accumulated_uncached(TypeCheck(item.id)));
        }
        if show_types {
            println!("{}", parse.cst.display_typed(&parse.top_level_data, compiler));
        }
        diagnostics
    })
}

fn display_mir(compiler: &mut Db, emit_all: bool) -> BTreeSet<Diagnostic> {
    for_each_emitted_file(compiler, emit_all, |compiler, file| {
        let parse = Parse(file).get(compiler);
        let mut diagnostics = BTreeSet::new();
        for item in &parse.cst.top_level_items {
            let item_diagnostics = compiler.get_accumulated_uncached(TypeCheck(item.id));
            let item_has_errors = item_diagnostics.iter().any(|d| matches!(d.kind(), DiagnosticKind::Error));
            diagnostics.extend(item_diagnostics);

            if item_has_errors {
                continue;
            }

            if let Some(program) = mir::builder::build_item(compiler, item.id) {
                print!("{program}");
            }
        }
        diagnostics
    })
}

fn display_optimized_mir(compiler: &mut Db) -> BTreeSet<Diagnostic> {
    let diagnostics = collect_all_diagnostics(compiler);
    let (errors, _) = classify_diagnostics(&diagnostics);
    if errors == 0 {
        println!("{}", mir::pipeline::build_optimized(compiler, false));
    }
    diagnostics
}

fn display_lowered_mir(compiler: &mut Db, generics: GenericsStrategy) -> BTreeSet<Diagnostic> {
    let diagnostics = collect_all_diagnostics(compiler);
    let (errors, _) = classify_diagnostics(&diagnostics);
    if errors == 0 {
        let program = mir::pipeline::lower_generics(compiler, generics, false);
        println!("{program}");
    }
    diagnostics
}

/// Emit the backend IR to stdout: Either llvm-ir or C depending on the backend.
fn display_ir(
    compiler: &mut Db, backend: cli::Backend, show_time: bool, opt_level: OptLevel, target_cpu: TargetCpu,
    generics: GenericsStrategy,
) -> BTreeSet<Diagnostic> {
    let diagnostics = time_phase("Diagnostics", show_time, || collect_all_diagnostics(compiler));
    if classify_diagnostics(&diagnostics).0 == 0 {
        match backend {
            #[cfg(feature = "llvm")]
            cli::Backend::Llvm => {
                codegen_llvm(compiler, show_time, opt_level, target_cpu, generics, true, None);
            },
            cli::Backend::C => {
                let program = mir::pipeline::lower_generics(compiler, generics, false);
                print!("{}", codegen::c::build_c_file(&program, TargetPointerSize.get(compiler), None));
            },
            _ => unreachable!("resolve_backend only returns backends this compiler can run"),
        }
    }
    diagnostics
}

/// Collect the native libraries and search paths to link against from every crate's `ante.toml`
/// and the CLI flags, preserving order.
fn build_link_options(compiler: &mut Db, args: &CompileArgs) -> codegen::LinkOptions {
    let mut options = codegen::LinkOptions::default();

    let crates = GetCrateGraph.get(compiler);
    for crate_ in crates.values() {
        options.search_paths.extend(crate_.link_search_paths.iter().cloned());
        options.libs.extend(crate_.link_libs.iter().cloned());
    }

    options.search_paths.extend(args.link_search.iter().map(|p| p.to_string_lossy().into_owned()));
    options.libs.extend(args.link_lib.iter().cloned());

    options
}

/// Check the program, codegen the whole thing through the chosen backend, then optionally run it.
#[allow(clippy::too_many_arguments)]
fn codegen_all(
    compiler: &mut Db, backend: cli::Backend, program_name: &str, run: bool, delete_binary: bool, show_time: bool,
    opt_level: OptLevel, target_cpu: TargetCpu, generics: GenericsStrategy, bin: Option<&str>,
    link_options: &codegen::LinkOptions, program_args: &[OsString],
) -> (BTreeSet<Diagnostic>, i32) {
    let (diagnostics, selected_main) = match check_and_select_main(compiler, show_time, bin) {
        Ok(ok) => ok,
        Err(diagnostics) => return (diagnostics, 0),
    };

    let ready = match backend {
        #[cfg(feature = "llvm")]
        cli::Backend::Llvm => {
            let result = codegen_llvm(compiler, show_time, opt_level, target_cpu, generics, false, Some(selected_main));
            let (modules, runtime_linked) = match result {
                Some(result) => (result.objects, result.runtime_linked),
                None => (Vec::new(), false),
            };
            codegen::llvm::link(modules, runtime_linked, program_name, show_time, opt_level, link_options)
        },
        cli::Backend::C => {
            let program = time_phase("Lowering generics", show_time, || {
                mir::pipeline::lower_generics(compiler, generics, show_time)
            });
            let ptr_size = TargetPointerSize.get(compiler);
            let main = Some(selected_main);
            codegen::c::codegen_c(
                &program,
                ptr_size,
                program_name,
                opt_level,
                target_cpu,
                main,
                link_options,
                show_time,
            )
        },
        _ => unreachable!("resolve_backend only returns backends this compiler can run"),
    };

    let status = if ready && run { run_binary(program_name, delete_binary, program_args) } else { 0 };
    (diagnostics, status)
}

/// Collect diagnostics and pick the `main` function to use if there are multiple or 0.
fn check_and_select_main(
    compiler: &mut Db, show_time: bool, bin: Option<&str>,
) -> Result<(BTreeSet<Diagnostic>, TopLevelName), BTreeSet<Diagnostic>> {
    let diagnostics = time_phase("Diagnostics", show_time, || collect_all_diagnostics(compiler));
    if classify_diagnostics(&diagnostics).0 != 0 {
        return Err(diagnostics);
    }
    let selected = select_main(compiler, bin);
    Ok((diagnostics, selected))
}

/// Run the binary then optionally delete it. Returns the program's exit status.
fn run_binary(program_name: &str, delete_binary: bool, program_args: &[OsString]) -> i32 {
    let binary_path = binary_name(program_name);
    let run_path =
        if binary_path.components().count() == 1 { Path::new(".").join(&binary_path) } else { binary_path.clone() };
    let status = Command::new(&run_path).args(program_args).spawn().unwrap().wait().unwrap();
    if delete_binary {
        std::fs::remove_file(&binary_path).unwrap();
    }
    // A crash loses whatever the program had buffered, so it would otherwise look like a clean exit
    // Windows reports crashes as an NTSTATUS error code (e.g. 0xC0000005) rather than a signal
    let windows_crash = cfg!(target_os = "windows") && status.code().is_some_and(|code| code as u32 >= 0xC000_0000);
    if status.code().is_none() || windows_crash {
        eprintln!("{} exited with {status}", binary_path.display());
    }
    status.code().unwrap_or(1)
}

/// Return the default name of the program given the source files.
fn files_to_program_name(files: &[PathBuf]) -> String {
    let name = files.first().map_or_else(|| "a".into(), |file| file.with_extension(""));
    name.to_string_lossy().into_owned()
}

/// The output binary name for a project build
fn project_program_name(compiler: &mut Db) -> String {
    let crates = GetCrateGraph.get(compiler);
    let name = &crates[&CrateId::LOCAL].name;
    if name == find_files::DEFAULT_LOCAL_CRATE_NAME { "a".to_string() } else { name.clone() }
}

/// Choose which `main` function to compile into the binary's entry point.
/// This will exit and print to stderr if a `main` function was failed to be selected.
fn select_main(compiler: &Db, bin: Option<&str>) -> TopLevelName {
    let crates = GetCrateGraph.get(compiler);
    let local_crate = &crates[&CrateId::LOCAL];

    let mut mains = BTreeSet::new();
    for (path, file_id) in local_crate.source_files() {
        if let Some(main) = find_files::main_function(compiler, *file_id) {
            mains.insert((path.to_string_lossy().into_owned(), main));
        }
    }

    if mains.is_empty() {
        eprintln!("{}: This program has no main function", "error".red());
        std::process::exit(1);
    } else if mains.len() == 1 {
        mains.into_iter().next().unwrap().1
    } else {
        if let Some(requested) = bin
            && let Some((_, main)) = mains.iter().find(|(module, _)| module == requested)
        {
            return *main;
        }

        eprintln!("{}: This program has multiple main functions. Use --bin to specify which to use:", "error".red());
        for (path, _) in mains {
            eprintln!("  - {path}");
        }
        std::process::exit(1);
    }
}

pub fn path_to_id(crate_id: CrateId, path: &Path) -> SourceFileId {
    let local_module_id = LocalModuleId(parser::ids::hash(path) as u32);
    SourceFileId { crate_id, local_module_id }
}
