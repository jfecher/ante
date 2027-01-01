//! This file contains the bulk of the logic for translating a [mir::Program] into C code which
//! can then be compiled & executed by cc. For this to be valid, the program must be at the end
//! of its pipeline, with generics removed via either monomorphization or existentialization,
//! largest union variants selected, and effects lowered.
//!
//! Creating C output is fairly straightforward:
//! - [Builder::build_definition] is called on each definition to translate it into a single C
//!   function. The nesting of a definition's continuations gives the C its structure. A join
//!   continuation is the code after an if, a loop continuation is a `for (;;)`, and only a
//!   jump which fits neither is a goto.
//! - The resulting [CFile] artifact is separated into sections so functions and types
//!   can be declared before their first use.
//! - This pass is parallelized by [build_c_file] very simply: for N workers, each worker
//!   compiles definitions with ids given by `id % n = i` where `i` is the worker index.
//! - The entry function [codegen_c] will compile & link the resulting C file.
use crate::mir::TypeKind;
use std::{
    borrow::Cow,
    fmt::Write as _,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use dashmap::{DashMap, mapref::entry::Entry};
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{iterator_extensions::mapvec, vecmap::VecMap};

use crate::{
    cli::{OptLevel, TargetCpu},
    lexer::token::{FloatKind, IntegerKind},
    mir::{
        self, BinaryOp, Callee, ContId, ContKind, DefinitionId, Expr, ExprId, FloatConstant, IntConstant, Prim,
        PrimitiveType, Type, UnaryOp, Value, Var, named::TypeTable, resolve::LetsCache,
    },
    parser::ids::TopLevelName,
};

mod cfile;
use cfile::CFile;

use crate::timings::time_phase;

use super::{
    OverflowingIntOp,
    constant::{self, ConstantValue},
};

/// Codegen the given program into a single C file, then invoke cc to create
/// a object file and a binary. On success, the object file is removed, but
/// the .c file is kept. Returns whether compiling and linking succeeded.
pub fn codegen_c(
    program: &mir::Program, ptr_size: u32, binary_name: &str, opt_level: OptLevel, target_cpu: TargetCpu,
    selected_main: Option<TopLevelName>, link_options: &super::LinkOptions, show_time: bool,
) -> bool {
    // Create the C file
    let c_file = time_phase("C codegen", show_time, || build_c_file(program, ptr_size, selected_main));
    let c_file_name = format!("{binary_name}.c");
    std::fs::write(&c_file_name, c_file).unwrap();

    // Create the .o file
    let o_file_name = format!("{binary_name}.o");
    let status = time_phase("C compilation", show_time, || {
        Command::new(crate::paths::c_compiler())
            .arg(&c_file_name)
            .arg(format!("-o{o_file_name}"))
            .arg(opt_level.as_cc_opt_string())
            .args(target_cpu_flag(target_cpu))
            .arg("-fno-strict-aliasing")
            .arg("-fwrapv")
            .arg("-c")
            .arg("-w")
            .status()
            .unwrap()
    });

    // And link it into a binary
    if !status.success() {
        return false;
    }
    let linked = time_phase("Linking", show_time, || {
        super::link_with_cc(&[o_file_name.clone()], binary_name, link_options, true)
    });
    std::fs::remove_file(&c_file_name).unwrap();
    linked
}

/// The gcc and clang flag to target the host CPU, or none for a generic one
fn target_cpu_flag(target_cpu: TargetCpu) -> Option<&'static str> {
    // Nix's cc wrapper strips native CPU flags and warns on stderr, so don't pass them there
    let enforce_no_native = std::env::var("NIX_ENFORCE_NO_NATIVE").is_ok_and(|value| value == "1");
    target_cpu_flag_for(target_cpu, enforce_no_native)
}

fn target_cpu_flag_for(target_cpu: TargetCpu, enforce_no_native: bool) -> Option<&'static str> {
    if target_cpu == TargetCpu::Generic || enforce_no_native {
        return None;
    }
    match std::env::consts::ARCH {
        "x86" | "x86_64" | "s390x" | "loongarch64" => Some("-march=native"),
        "aarch64" | "arm" | "powerpc" | "powerpc64" => Some("-mcpu=native"),
        _ => None,
    }
}

/// The main context struct to build a [CFile] from a [mir::Program]
#[derive(Default)]
struct Builder<'a> {
    file: CFile,

    /// The current item being worked on - either a type or a function.
    /// This will be appended to the appropriate position in `file` when finished.
    current_item: String,

    /// Shared across all builders so the same tuple type resolves to the same C type.
    tuples: TypeCache,

    /// The bodies of named types, which are written as C structs
    named: Option<&'a TypeTable>,

    /// The named types whose struct definitions are being written
    rendering: FxHashSet<Type>,

    /// The C name of each field of each named type written so far
    field_names: FxHashMap<mir::TypeId, Arc<[String]>>,

    /// Each external symbol's declared type
    externs: Arc<DashMap<String, Type>>,

    ptr_size: u32,
}

/// A concurrent cache mapping each tuple and named type written so far to its id and its C
/// struct definition. A tuple is named by its id. Cloning shares the same underlying maps, so
/// every [Builder] working in parallel names a given type the same way and emits its definition
/// exactly once. The definitions are emitted in the order [ordered_type_definitions] gives.
#[derive(Default, Clone)]
struct TypeCache {
    types: Arc<DashMap<Type, (u32, String)>>,
    next_id: Arc<AtomicU32>,
}

/// Builds a C File for the given program in-memory. Returns the file contents
pub fn build_c_file(program: &mir::Program, ptr_size: u32, selected_main: Option<TopLevelName>) -> String {
    // Split the definitions into N groups and compile in parallel.
    // Each worker `i` compiles definitions with id `Id % N = i`
    let n = rayon::current_num_threads() as u32;

    // One cache shared by every worker so a tuple type from any of them is named consistently.
    let tuples = TypeCache::default();

    let externs = Arc::new(DashMap::new());
    let lets = LetsCache::new(program);

    let file = (0..n)
        .into_par_iter()
        .map(|i| c_file_with_definitions_subset(&lets, ptr_size, n, i, tuples.clone(), externs.clone()))
        .reduce(CFile::default, CFile::extend);

    // Declared after the workers, which record each extern's first use. Must precede
    // collecting tuple definitions since declaring a type may register new tuples.
    let named = Some(&program.types);
    let mut declarations = Builder { tuples: tuples.clone(), named, ..Default::default() };
    let externs: std::collections::BTreeMap<_, _> = Arc::unwrap_or_clone(externs).into_iter().collect();
    for (name, typ) in externs {
        declarations.emit_extern_declaration(&name, &typ);
    }
    let mut file = file.extend(declarations.file);

    let (declarations, definitions) = ordered_type_definitions(&tuples, &program.types);
    declarations.iter().for_each(|declaration| file.add_type_declaration(declaration));
    definitions.iter().for_each(|definition| file.add_type_definition(definition));

    // Globals with non-constant initializers are assigned at startup. Order them so each is
    // assigned after every other deferred global it reads, then wrap them in a startup function.
    let initializers = order_global_initializers(file.take_global_initializers());
    let has_initializers = !initializers.is_empty();
    if has_initializers {
        let mut init = "static void __ante_init_globals(void) {".to_string();
        for global in &initializers {
            init += &global.statement;
        }
        init += "}";
        file.add_function_definition(&init);
    }

    // Emit `main` that captures argc/argv, runs the startup initializer, then calls the program's
    // entry point which will be mangled, and returns 0. Skipped for libraries.
    if let Some(id) = super::resolve_main_id(selected_main) {
        let init_call = if has_initializers { "__ante_init_globals();" } else { "" };
        let accessors = "static int32_t ante_argc = 0;\nstatic void* ante_argv = 0;\n\
            int32_t ante_get_argc(void) { return ante_argc; }\n\
            void* ante_get_argv(void) { return ante_argv; }\n";

        // Pass a zeroed value for each of the entry point's parameters
        let mut call = Builder { tuples: tuples.clone(), named, ..Default::default() };
        let entry = program.definitions.get(&id);
        let parameters = entry.map_or(&[][..], |entry| &entry.parameters[..]);
        let call = call.capture(|this| {
            this.write_mangled_name(crate::mir::builder::ENTRY_POINT_NAME, id);
            this.write("(");
            for (i, parameter) in parameters.iter().enumerate() {
                if i != 0 {
                    this.write(", ");
                }
                this.write_zeroed(&entry.unwrap().vars[*parameter].typ);
            }
            this.write(")");
        });
        let wrapper = format!(
            "int main(int argc, char** argv) {{ ante_argc = argc; ante_argv = (void*)argv; {init_call} {call}; return 0; }}"
        );
        file.add_function_definition(accessors);
        file.add_function_definition(&wrapper);
    }

    file.add_starter_items().into_contents()
}

/// Topologically order deferred global initializers so each global is assigned after every other
/// deferred global it reads by value. By-value references between globals cannot form a cycle (the
/// value would be infinite), so the dependency graph (restricted to the deferred set) is a DAG.
/// Ties are broken by definition id for deterministic output.
fn order_global_initializers(mut initializers: Vec<cfile::GlobalInitializer>) -> Vec<cfile::GlobalInitializer> {
    use std::collections::BTreeMap;

    initializers.sort_by_key(|init| init.id.0);
    let deferred: rustc_hash::FxHashSet<_> = initializers.iter().map(|init| init.id).collect();

    // Map each deferred id to its initializer, visiting in id order for determinism.
    let mut by_id: BTreeMap<u32, cfile::GlobalInitializer> =
        initializers.into_iter().map(|init| (init.id.0, init)).collect();

    let mut ordered = Vec::with_capacity(by_id.len());
    let mut visited = rustc_hash::FxHashSet::default();
    let ids: Vec<u32> = by_id.keys().copied().collect();
    for id in ids {
        visit_initializer(id, &deferred, &mut by_id, &mut visited, &mut ordered);
    }
    ordered
}

/// Depth-first post-order visit emitting each global's deferred dependencies before itself.
fn visit_initializer(
    id: u32, deferred: &rustc_hash::FxHashSet<DefinitionId>,
    by_id: &mut std::collections::BTreeMap<u32, cfile::GlobalInitializer>, visited: &mut rustc_hash::FxHashSet<u32>,
    ordered: &mut Vec<cfile::GlobalInitializer>,
) {
    if !visited.insert(id) {
        return;
    }
    // Take the initializer out so its `deps` can be borrowed while recursing on others.
    let Some(init) = by_id.remove(&id) else {
        return;
    };
    for dep in &init.deps {
        if deferred.contains(dep) {
            visit_initializer(dep.0, deferred, by_id, visited, ordered);
        }
    }
    ordered.push(init);
}

/// Create a C file with only the definitions with ids such that `id % n = i`.
/// This is meant to distribute work over `n` workers evenly.
fn c_file_with_definitions_subset(
    lets: &LetsCache, ptr_size: u32, n: u32, i: u32, tuples: TypeCache, externs: Arc<DashMap<String, Type>>,
) -> CFile {
    let program = lets.program;
    let mut builder = Builder { tuples, externs, ptr_size, named: Some(&program.types), ..Default::default() };

    program
        .definitions
        .iter()
        .filter(|(id, _)| id.0 % n == i)
        .for_each(|(_id, definition)| builder.build_definition(definition, lets));

    program
        .externals
        .iter()
        .filter(|(id, _)| id.0 % n == i)
        .for_each(|(id, external)| builder.build_external(external, *id));

    builder.file
}

impl Builder<'_> {
    /// Push the given string to `self.current_item`
    fn write(&mut self, s: &str) {
        self.current_item += s;
    }

    /// `(typ)`, converting what follows to `typ`
    fn write_cast(&mut self, typ: &Type) {
        self.write("(");
        self.write_type(typ, "");
        self.write(")");
    }

    /// `(typ*)`, converting the pointer which follows to a pointer to `typ`
    fn write_pointer_cast(&mut self, typ: &Type) {
        self.write("(");
        self.write_type(typ, "");
        self.write("*)");
    }

    /// A value of the given type whose bytes are all zero
    fn write_zeroed(&mut self, typ: &Type) {
        self.write_cast(typ);
        self.write_zero_initializer(typ);
    }

    /// The initializer of a value of the given type whose bytes are all zero. It has braces for
    /// each aggregate its first member is nested in, as -Wmissing-braces asks for. A struct whose
    /// first field is a struct gets `{{0}}`.
    fn write_zero_initializer(&mut self, typ: &Type) {
        let mut aggregates = 0;
        let mut first = *typ;
        loop {
            let unfolded = match first.kind() {
                TypeKind::Named(_) => {
                    self.named.expect("a named type is written with its table at hand").unfold(&first)
                },
                _ => first,
            };
            first = match unfolded.kind() {
                TypeKind::Tuple(fields) => fields[0],
                // The struct of the array, then the array within it
                TypeKind::Array { element, .. } => {
                    aggregates += 1;
                    *element
                },
                _ => break,
            };
            aggregates += 1;
        }
        let braces = aggregates.max(1);
        let _ = write!(self.current_item, "{}0{}", "{".repeat(braces), "}".repeat(braces));
    }

    /// Runs the given function with an empty current item, returning what it emitted and
    /// restoring the prior one. This is used to build a self-contained fragment such as a global,
    /// a typedef or an extern declaration, which is destined for a different output section,
    /// without disturbing the function body currently being assembled.
    fn capture(&mut self, f: impl FnOnce(&mut Self)) -> String {
        let saved = std::mem::take(&mut self.current_item);
        f(self);
        std::mem::replace(&mut self.current_item, saved)
    }

    fn write_byte_array(&mut self, name: &str, bytes: &[u8]) {
        let _ = write!(self.current_item, "static uint8_t {name}[] = {{");
        for (i, byte) in bytes.iter().enumerate() {
            if i != 0 {
                self.write(",");
            }
            let _ = write!(self.current_item, "{byte}");
        }
        self.write("};");
    }

    /// Build the given definition, adding it as a translated C function when finished. Globals
    /// become file-scope variables instead.
    fn build_definition(&mut self, definition: &mir::Definition, lets: &LetsCache) {
        let program = lets.program;
        if definition.is_global() {
            return self.build_global(definition, program);
        }

        let mut function = Function::new(definition, lets);
        self.build_fn_signature(&function);

        self.write("{");
        let body_start = self.current_item.len();
        self.write_expr(definition.body, None, &mut function, program);

        // The slots go first, and each continuation some goto jumps to is labelled
        let body = self.current_item.split_off(body_start);
        self.write(&function.slots);
        let mut written = 0;
        for (position, indent, cont) in &function.label_sites {
            if function.labels.contains(cont) {
                let position = position - body_start;
                self.write(&body[written..position]);
                let _ = write!(self.current_item, "\n{}{}:;", "    ".repeat(indent + 1), label(*cont));
                written = position;
            }
        }
        self.write(&body[written..]);
        self.write("\n}\n");

        self.file.add_function_definition(&self.current_item);
        self.current_item.clear();
    }

    /// Build a global definition as a file-scope C variable `T name_id = <initializer>;`. The
    /// initializer is folded by the shared [constant] evaluator and rendered by [Self::write_constant].
    fn build_global(&mut self, definition: &mir::Definition, program: &mir::Program) {
        let value = constant::evaluate_global(program, definition, self.ptr_size);

        // Globals are emitted in arbitrary order (by worker, then id, with no dependency sort), so
        // forward-declare every global. This lets one global's initializer reference another (e.g.
        // take its address via a `Shared` value) regardless of which is defined first textually.
        // `current_item` is empty here, so write the declaration directly then route it.
        self.write("extern ");
        self.write_declarator(&definition.typ, &|this| this.write_mangled_name(&definition.name, definition.id));
        self.write(";");
        self.file.add_global_declaration(&self.current_item);
        self.current_item.clear();

        let mut aux_index = 0;

        // C requires a file-scope initializer to be a constant expression. A global that reads
        // another global's value is not constant, so emit it zero-initialized and assign its real
        // value at startup (see `build_c_file`) instead.
        if constant::is_c_constant(&value, program, self.ptr_size) {
            self.write_declarator(&definition.typ, &|this| this.write_mangled_name(&definition.name, definition.id));
            self.write(" = ");
            self.write_constant(&value, definition.id, &mut aux_index, program);
            self.write(";");
            self.file.add_global_definition(&self.current_item);
            self.current_item.clear();
            return;
        }

        // `T name_id;` (file-scope, so zero-initialized until the startup assignment runs).
        self.write_declarator(&definition.typ, &|this| this.write_mangled_name(&definition.name, definition.id));
        self.write(";");
        self.file.add_global_definition(&self.current_item);
        self.current_item.clear();

        // `name_id = <value>;`, deferred to the startup initializer.
        self.write_mangled_name(&definition.name, definition.id);
        self.write(" = ");
        self.write_constant_rvalue(&value, &definition.typ, definition.id, &mut aux_index, program);
        self.write(";");
        let statement = std::mem::take(&mut self.current_item);

        let mut deps = Vec::new();
        constant::referenced_globals(&value, program, self.ptr_size, &mut deps);
        self.file.add_global_initializer(cfile::GlobalInitializer { id: definition.id, deps, statement });
    }

    /// Render a [ConstantValue] as a C *rvalue* for an assignment statement (as opposed to a
    /// file-scope initializer). Aggregates need a compound-literal cast since `name = {...}` is not
    /// valid statement syntax; scalars and name references are written as-is.
    fn write_constant_rvalue(
        &mut self, value: &ConstantValue, typ: &Type, global_id: DefinitionId, aux_index: &mut u32,
        program: &mir::Program,
    ) {
        if matches!(value, ConstantValue::Tuple { .. } | ConstantValue::Array { .. }) {
            self.write_cast(typ);
        }
        self.write_constant(value, global_id, aux_index, program);
    }

    /// Render a folded [ConstantValue] as a C initializer expression into `current_item`.
    /// `Shared` values are backed by file-scope statics named by their [constant::SharedCell], and
    /// `aux_index` keeps the names of `Bytes` statics distinct within this global.
    fn write_constant(
        &mut self, value: &ConstantValue, global_id: DefinitionId, aux_index: &mut u32, program: &mir::Program,
    ) {
        match value {
            ConstantValue::Bool(b) => self.write_constant_value(&Value::Bool(*b), program),
            ConstantValue::Char(c) => self.write_constant_value(&Value::Char(*c), program),
            ConstantValue::Int(int) => self.write_integer_constant(*int),
            ConstantValue::Float(float) => self.write_float_constant(*float),
            ConstantValue::Definition(id) => match constant::shared_address(program, *id, self.ptr_size) {
                Some(address) => self.write_constant(&address, global_id, aux_index, program),
                None => self.write_constant_value(&Value::Definition(*id), program),
            },
            ConstantValue::Tuple { fields, .. } => self.write_brace_list(fields, global_id, aux_index, program),
            ConstantValue::Array { elements, .. } => {
                self.write("{");
                self.write_brace_list(elements, global_id, aux_index, program);
                self.write("}");
            },
            ConstantValue::Bytes(bytes) => {
                // Back the blob with a uniquely-named static array and decay it to a pointer.
                let name = format!("__bytes_{}_{}", global_id.0, *aux_index);
                *aux_index += 1;

                let backing = self.capture(|this| this.write_byte_array(&name, bytes));
                self.file.add_global_definition(&backing);

                self.write(&name);
            },
            ConstantValue::Extern { name, typ } => self.write_extern_value(name, typ),
            ConstantValue::Shared { value, typ, cell } => {
                let name = format!("__shared_{}_{}", cell.global.0, cell.index);

                let owner = cell.global == global_id;
                let backing = self.capture(|this| {
                    this.write("static ");
                    this.write_declarator(typ, &|this| this.write(&name));
                    if owner {
                        this.write(" = ");
                        this.write_constant(value, global_id, aux_index, program);
                    }
                    this.write(";");
                });
                if owner {
                    self.file.add_global_definition(&backing);
                } else {
                    self.file.add_global_declaration(&backing);
                }

                self.write("&");
                self.write(&name);
            },
            ConstantValue::Zeroed { typ } => {
                self.write_zeroed(typ);
            },
            ConstantValue::IntToPtr { bits, typ } => {
                self.write("((");
                self.write_type(typ, "");
                let _ = write!(self.current_item, ")(uintptr_t){bits}ULL)");
            },
            ConstantValue::PtrToInt { pointer, kind } => {
                self.write("((");
                self.write_type(&Type::int(*kind), "");
                self.write(")(uintptr_t)");
                self.write_constant(pointer, global_id, aux_index, program);
                self.write(")");
            },
            // Punned through a union, so only valid in the startup initializer
            ConstantValue::Reinterpret { value, from, to } => {
                self.write("((union { ");
                self.write_declarator(from, &|this| this.write("a"));
                self.write("; ");
                self.write_declarator(to, &|this| this.write("b"));
                self.write("; }){ .a = ");
                self.write_constant(value, global_id, aux_index, program);
                self.write(" }).b");
            },
        }
    }

    fn write_brace_list(
        &mut self, values: &[ConstantValue], global_id: DefinitionId, aux_index: &mut u32, program: &mir::Program,
    ) {
        if values.is_empty() {
            self.write("{0}");
            return;
        }
        self.write("{");
        for (i, value) in values.iter().enumerate() {
            if i != 0 {
                self.write(", ");
            }
            self.write_constant(value, global_id, aux_index, program);
        }
        self.write("}");
    }

    /// Declare the given item
    fn build_external(&mut self, external: &mir::Extern, id: DefinitionId) {
        self.write_declarator(&external.typ, &|this| this.write_mangled_name(&external.name, id));

        self.file.add_function_declaration(&self.current_item);
        self.current_item.clear();
    }

    /// Write a mangled name `name_d<id>` directly to the current item. Ante allows operator
    /// names like `>=`, so characters C does not allow in an identifier are replaced with `_`.
    /// The unique id suffix keeps the result distinct regardless. The d keeps it distinct from
    /// every local variable as well. Locals are named `name_<number>`, and a local named like a
    /// definition would shadow it.
    fn write_mangled_name(&mut self, name: &str, id: DefinitionId) {
        self.current_item.extend(identifier_chars(name));
        let _ = write!(self.current_item, "_d{}", id.0);
    }

    /// Writes any value but a variable, which is local to a function
    fn write_constant_value(&mut self, value: &Value, program: &mir::Program) {
        let s = match value {
            Value::Unit => unreachable!("unit values are erased before codegen"),
            Value::Bool(true) => Cow::Borrowed("true"),
            Value::Bool(false) => Cow::Borrowed("false"),
            Value::Char(c) if c.is_ascii_alphanumeric() || *c == '_' => Cow::Owned(format!("'{c}'")),
            Value::Char(c) => Cow::Owned(format!("(char){}", *c as u32)),
            Value::Integer(int) => return self.write_integer_constant(*int),
            Value::Float(float) => return self.write_float_constant(*float),
            Value::Var(var) => unreachable!("{var:?} is used outside of its function"),
            Value::Definition(id) => {
                let name =
                    program.name_of(*id).unwrap_or_else(|| unreachable!("definition {id} is not part of the program"));
                return self.write_mangled_name(&name.clone(), *id);
            },
        };
        self.write(&s);
    }

    fn write_value(&mut self, value: &Value, function: &Function, program: &mir::Program) {
        match value {
            Value::Var(var) => match function.folded.get(var) {
                Some(expression) => self.write(expression),
                None => self.write_name(*var, function),
            },
            other => self.write_constant_value(other, program),
        }
    }

    /// Write an integer literal as a width-correct C constant, e.g. `(int32_t)5`. 64-bit
    /// kinds get an `ll`/`ull` suffix so the literal token isn't truncated to `int`.
    fn write_integer_constant(&mut self, int: IntConstant) {
        let c_type = int_kind_c_name(int.kind());
        let _ = match int {
            IntConstant::U8(x) => write!(self.current_item, "({c_type}){x}"),
            IntConstant::U16(x) => write!(self.current_item, "({c_type}){x}"),
            IntConstant::U32(x) => write!(self.current_item, "({c_type}){x}"),
            IntConstant::U64(x) => write!(self.current_item, "({c_type}){x}ull"),
            IntConstant::Usz(x) => write!(self.current_item, "({c_type}){x}ull"),
            IntConstant::I8(x) => write!(self.current_item, "({c_type}){x}"),
            IntConstant::I16(x) => write!(self.current_item, "({c_type}){x}"),
            IntConstant::I32(x) => write!(self.current_item, "({c_type}){x}"),
            // `(int64_t)-9223372036854775808ll` would negate a literal whose magnitude overflows
            // `ll`, so the minimum is written with the same idiom `stdint.h` uses for `INT64_MIN`.
            IntConstant::I64(i64::MIN) | IntConstant::Isz(isize::MIN) => {
                write!(self.current_item, "({c_type})(-9223372036854775807ll - 1)")
            },
            IntConstant::I64(x) => write!(self.current_item, "({c_type}){x}ll"),
            IntConstant::Isz(x) => write!(self.current_item, "({c_type}){x}ll"),
        };
    }

    /// Write a float literal as a cast C constant, e.g. `(ante_f64)1.5`.
    fn write_float_constant(&mut self, float: FloatConstant) {
        let (c_type, value) = match float {
            FloatConstant::F32(v) => (float_kind_c_name(FloatKind::F32), v.0),
            FloatConstant::F64(v) => (float_kind_c_name(FloatKind::F64), v.0),
        };
        // `inf`/`-inf`/`NaN` (how Rust formats non-finite floats) are not C tokens, we need to use
        // `ANTE_INF`/`ANTE_NAN` from [CFile::add_starter_items]
        let _ = if value.is_finite() {
            write!(self.current_item, "({c_type}){value}")
        } else if value.is_nan() {
            write!(self.current_item, "({c_type})ANTE_NAN()")
        } else if value < 0.0 {
            write!(self.current_item, "({c_type})(-ANTE_INF())")
        } else {
            write!(self.current_item, "({c_type})ANTE_INF()")
        };
    }

    /// Build the function's signature in `self.current_item` and also push it as a
    /// function declaration.
    fn build_fn_signature(&mut self, function: &Function) {
        let definition = function.definition;
        let TypeKind::Function(function_type) = &definition.typ.kind() else { panic!("Definition is not a function") };

        // The declared name is `foo(t0 arg0, ..., tN argN)`; weaving the return type
        // around it keeps even array or function-pointer return types correct.
        self.write_declarator(&function_type.return_type, &|this| {
            this.write_mangled_name(&definition.name, definition.id);
            this.write("(");
            if definition.parameters.is_empty() {
                this.write("void");
            }
            for (i, parameter) in definition.parameters.iter().enumerate() {
                if i != 0 {
                    this.write(", ");
                }
                this.write_declarator(&definition.vars[*parameter].typ, &|this| this.write_name(*parameter, function));
            }
            this.write(")");
        });
        self.write(";");

        // `ret_t foo(t0 arg0, ..., tN argN);` written. Forward-declare it then pop the `;`
        self.file.add_function_declaration(&self.current_item);
        self.current_item.pop(); // ;
        self.write(" ");
    }

    /// Writes `(t0, t1)` for a prototype taking the given parameters, or `(void)` without any
    fn write_parameter_types(&mut self, parameters: &[Type]) {
        self.write("(");
        if parameters.is_empty() {
            self.write("void");
        }
        for (i, parameter) in parameters.iter().enumerate() {
            if i != 0 {
                self.write(", ");
            }
            self.write_type(parameter, "");
        }
        self.write(")");
    }

    /// Write `typ` as a C declaration of `name` into `self.current_item`. Pass an
    /// empty `name` to write the bare type (e.g. a cast or an unnamed parameter type).
    fn write_type(&mut self, typ: &Type, name: &str) {
        self.write_declarator(typ, &|this| this.write(name));
    }

    /// Write `typ` as a C declaration whose name is produced by `write_name`, streaming
    /// directly to `current_item` with no intermediate allocations. C's declarator
    /// syntax weaves the name into the middle of the type for function pointers, as in
    /// `int32_t (*name)(bool)`, so that arm recurses into the inner type carrying an
    /// extended write_name. Pointers here are the opaque `void*`, so there is no
    /// pointer-vs-function precedence to juggle.
    fn write_declarator(&mut self, typ: &Type, write_name: &dyn Fn(&mut Self)) {
        match typ.kind() {
            TypeKind::Function(function) => {
                // A function value is a function pointer in C: `ret (*<name>)(params)`.
                self.write_declarator(&function.return_type, &|this| {
                    this.write("(*");
                    write_name(this);
                    this.write(")");
                    this.write_parameter_types(&function.parameters);
                });
            },
            _ => {
                self.write_base_type(typ);
                // Separate the base type from the name with a space, then drop it if
                // `write_name` turned out to be empty (a bare, unnamed type).
                let mark = self.current_item.len();
                self.write(" ");
                write_name(self);
                if self.current_item.len() == mark + 1 {
                    self.current_item.truncate(mark);
                }
            },
        }
    }

    /// Write the spelling of a type which has no name woven into it. These are primitives, the
    /// opaque pointer, type-level integers, and tuples and arrays by their cached struct name.
    fn write_base_type(&mut self, typ: &Type) {
        let s = match typ.kind() {
            TypeKind::Primitive(primitive) => match primitive {
                // Only a function which returns nothing has unit in its type once unit values are erased
                PrimitiveType::Unit => "void",
                PrimitiveType::Bool => "bool",
                PrimitiveType::Pointer => "void*",
                PrimitiveType::Char => "char",
                PrimitiveType::Int(kind) => int_kind_c_name(*kind),
                PrimitiveType::Float(kind) => float_kind_c_name(*kind),
                PrimitiveType::NoClosureEnv | PrimitiveType::ResumeEnv => {
                    unreachable!("`{primitive}` found in C codegen")
                },
            },
            TypeKind::Tuple(elements) => return self.write_cached_tuple_type(*typ, elements),
            TypeKind::U32(n) => {
                let _ = write!(self.current_item, "{n}");
                return;
            },
            TypeKind::Union(_) => unreachable!("Union types should be removed by the select_largest_variants pass"),
            TypeKind::Array { length, element } => return self.write_cached_array_type(*typ, length, element),
            TypeKind::Function(_) => unreachable!("a function type weaves in the name it declares"),
            TypeKind::Generic(_) => unreachable!("Generic found in C codegen"),
            TypeKind::Evidence(_) => unreachable!("evidence is lowered before codegen"),
            TypeKind::Named(named) => return self.write_named_type(*typ, named),
            TypeKind::Apply(..) => unreachable!("type constructors are applied before codegen"),
        };
        self.write(s);
    }

    /// Writes the struct of a named type, defining it first if no builder has. A struct being
    /// defined is only referred to by name, which its declaration allows.
    fn write_named_type(&mut self, typ: Type, named: &mir::NamedType) {
        let name = named_struct_name(named);
        if self.rendering.contains(&typ) || self.tuples.types.contains_key(&typ) {
            let _ = write!(self.current_item, "struct {name}");
            return;
        }
        self.rendering.insert(typ);
        let types = self.named.expect("a named type is written with its table at hand");
        let fields = types.fields(&typ);
        let field_names = self.c_field_names(named.id);
        let body = self.capture(|this| {
            let _ = write!(this.current_item, "struct {name} {{ ");
            assert!(!fields.is_empty(), "the zero-sized type `{typ}` was not erased");
            for (field, field_name) in fields.iter().zip(field_names.iter()) {
                this.write_type(field, field_name);
                this.write("; ");
            }
            this.write("};");
        });
        self.rendering.remove(&typ);
        if let Entry::Vacant(entry) = self.tuples.types.entry(typ) {
            entry.insert((self.tuples.next_id.fetch_add(1, Ordering::Relaxed), body));
        }
        let _ = write!(self.current_item, "struct {name}");
    }

    /// The C name of each field of the given named type. This is the field's source name where
    /// it has one which C allows, otherwise its index.
    fn c_field_names(&mut self, id: mir::TypeId) -> Arc<[String]> {
        if let Some(names) = self.field_names.get(&id) {
            return names.clone();
        }
        let types = self.named.expect("a named type is written with its table at hand");
        let field_names = types.definition(id).field_names();
        let count = types.fields(&types.body(id)).len();
        let mut seen = FxHashSet::default();
        let names: Arc<[String]> = (0..count)
            .map(|i| {
                let source = field_names.as_ref().and_then(|names| names.get(i));
                let sanitized = source.map(|name| identifier_chars(name).collect::<String>());
                let is_identifier = |name: &String| name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
                match sanitized {
                    Some(name)
                        if is_identifier(&name)
                            && !C_KEYWORDS.contains(&name.as_str())
                            && seen.insert(name.clone()) =>
                    {
                        name
                    },
                    Some(name) if is_identifier(&name) => format!("{name}_{i}"),
                    // Positional fields are named by their index
                    _ => format!("_{i}"),
                }
            })
            .collect();
        self.field_names.insert(id, names.clone());
        names
    }

    /// The C name of the field at the given index of a value of the given type
    fn field_name(&mut self, typ: &Type, index: u32) -> String {
        match typ.kind() {
            TypeKind::Named(named) => self.c_field_names(named.id)[index as usize].clone(),
            _ => format!("_{index}"),
        }
    }

    /// Retrieve the given tuple type from the cache if there is one and write it,
    /// otherwise cache it and write the newly generated name.
    fn write_cached_tuple_type(&mut self, tuple: Type, elements: &[Type]) {
        assert!(!elements.is_empty(), "the zero-sized type `{tuple}` was not erased");
        self.write_cached_struct(tuple, &|this| {
            for (i, element) in elements.iter().enumerate() {
                this.write_type(element, &format!("_{i}"));
                this.write("; ");
            }
        });
    }

    /// An array is a struct holding a C array, since C can neither assign, pass nor return an
    /// array itself. Its layout is that of the array.
    fn write_cached_array_type(&mut self, array: Type, length: &Type, element: &Type) {
        self.write_cached_struct(array, &|this| {
            this.write_declarator(element, &|this| {
                this.write("_0[");
                this.write_type(length, "");
                this.write("]");
            });
            this.write("; ");
        });
    }

    /// Writes the name of the struct of the given type. If it is not in the cache yet, it is
    /// given the fields which write_fields writes.
    fn write_cached_struct(&mut self, typ: Type, write_fields: &dyn Fn(&mut Self)) {
        // The fast path is that the struct was already named by this or another worker.
        if let Some(entry) = self.tuples.types.get(&typ) {
            let _ = write!(self.current_item, "Tuple{}", entry.value().0);
            return;
        }

        // Render the struct body first, which recurses through write_type into any nested
        // structs. No DashMap guard is held across the recursion, so re-entry can't deadlock.
        let body = self.capture(|this| {
            this.write("{ ");
            write_fields(this);
            this.write("}");
        });
        let tuple = typ;

        // Re-check on insert in case another worker raced us to the same tuple.
        let id = match self.tuples.types.entry(tuple) {
            Entry::Occupied(entry) => entry.get().0,
            Entry::Vacant(entry) => {
                let id = self.tuples.next_id.fetch_add(1, Ordering::Relaxed);
                entry.insert((id, format!("struct Tuple{id} {body};")));
                id
            },
        };
        let _ = write!(self.current_item, "Tuple{id}");
    }

    /// Starts a new statement on its own line
    fn statement(&mut self, function: &Function) {
        self.write("\n");
        for _ in 0..=function.indent {
            self.write("    ");
        }
    }

    /// Writes an expression as a sequence of statements. The fallthrough is the continuation
    /// control reaches by running off the end of these statements, if there is one.
    fn write_expr(
        &mut self, mut expr: ExprId, fallthrough: Option<ContId>, function: &mut Function, program: &mir::Program,
    ) {
        let definition = function.definition;
        loop {
            match &definition.exprs[expr] {
                Expr::Let { var, value, rest } => {
                    self.write_let(*var, value, function, program);
                    expr = *rest;
                },
                Expr::Call { result, callee, arguments, unwind, rest, .. } => {
                    assert!(unwind.is_none(), "unwinding is lowered before codegen");
                    let Callee::Function(callee) = callee else {
                        unreachable!("closure calls and handlers are lowered before codegen")
                    };
                    let uses = function.uses[*result];
                    let returned = uses == 1
                        && matches!(&definition.exprs[*rest], Expr::Jump { cont: ContId::RETURN, arguments }
                            if arguments[..] == [Value::Var(*result)]);
                    self.statement(function);
                    if returned {
                        self.write("return ");
                    } else if uses != 0 {
                        self.write_binding(*result, function);
                    }
                    self.write_call(callee, arguments, function, program);
                    self.write(";");
                    if returned {
                        return;
                    }
                    expr = *rest;
                },
                Expr::LetCont { conts, rest } => return self.write_conts(conts, *rest, fallthrough, function, program),
                Expr::Jump { cont, arguments } => {
                    return self.write_jump(*cont, arguments, fallthrough, function, program);
                },
                // Inlining leaves the odd branch on a constant behind
                Expr::If { condition: Value::Bool(condition), then, else_ } => {
                    expr = if *condition { *then } else { *else_ };
                },
                Expr::If { condition, then, else_ } => {
                    // Nothing is written for a branch which only continues after the if
                    let is_empty = |branch: &ExprId| {
                        matches!(&definition.exprs[*branch], Expr::Jump { cont, arguments }
                            if Some(*cont) == fallthrough && arguments.is_empty())
                    };
                    let (negate, then, else_) = match (is_empty(then), is_empty(else_)) {
                        (true, false) => (true, else_, None),
                        (_, true) => (false, then, None),
                        (false, false) => (false, then, Some(else_)),
                    };
                    self.statement(function);
                    self.write(if negate { "if (!" } else { "if (" });
                    self.write_value(condition, function, program);
                    self.write(") {");
                    self.write_block(*then, fallthrough, function, program);
                    if let Some(else_) = else_ {
                        self.write("} else {");
                        self.write_block(*else_, fallthrough, function, program);
                    }
                    self.write("}");
                    return;
                },
                Expr::Switch { value, cases, default } => {
                    let typ = program.type_of(definition, value);
                    let kind = match typ.kind() {
                        TypeKind::Primitive(PrimitiveType::Int(kind)) => *kind,
                        TypeKind::Primitive(PrimitiveType::Char) => IntegerKind::U8,
                        other => unreachable!("switch on a value of type `{other}`"),
                    };
                    self.statement(function);
                    // A C char may be signed, in which case a Char above 127 would be compared
                    // as a negative number and match none of the cases
                    let is_char = typ == Type::CHAR;
                    self.write(if is_char { "switch ((uint8_t)" } else { "switch (" });
                    self.write_value(value, function, program);
                    self.write(") {");
                    function.breakables.push(Breakable::Switch);
                    for (tag, body) in cases {
                        self.statement(function);
                        self.write("case ");
                        self.write_integer_constant(IntConstant::from_bits(kind, *tag));
                        self.write(": {");
                        self.write_case(*body, fallthrough, function, program);
                    }
                    self.statement(function);
                    self.write("default: {");
                    self.write_case(*default, fallthrough, function, program);
                    function.breakables.pop();
                    self.statement(function);
                    self.write("}");
                    return;
                },
                Expr::Unreachable => {
                    self.statement(function);
                    self.write("ANTE_UNREACHABLE();");
                    return;
                },
                Expr::Handle { .. } => unreachable!("handlers are lowered before codegen"),
            }
        }
    }

    /// Writes an expression indented, leaving the closing brace to the caller
    fn write_block(
        &mut self, expr: ExprId, fallthrough: Option<ContId>, function: &mut Function, program: &mir::Program,
    ) {
        function.indent += 1;
        self.write_expr(expr, fallthrough, function, program);
        function.indent -= 1;
        self.statement(function);
    }

    fn write_case(
        &mut self, expr: ExprId, fallthrough: Option<ContId>, function: &mut Function, program: &mir::Program,
    ) {
        function.indent += 1;
        self.write_expr(expr, fallthrough, function, program);
        self.statement(function);
        self.write("break;");
        function.indent -= 1;
        self.statement(function);
        self.write("}");
    }

    /// Writes the rest followed by the body of each continuation, so that jumping to the next
    /// one is only a matter of running off the end of what came before it
    fn write_conts(
        &mut self, conts: &[ContId], rest: ExprId, fallthrough: Option<ContId>, function: &mut Function,
        program: &mir::Program,
    ) {
        let definition = function.definition;
        // C has no block parameters, so each one becomes a variable which jumps assign to
        for parameter in conts.iter().flat_map(|cont| &definition.conts[*cont].parameters) {
            self.statement(function);
            let name = function.name(*parameter);
            self.write_type(&definition.vars[*parameter].typ, &name);
            self.write(";");
        }

        self.write_expr(rest, Some(conts[0]), function, program);
        for (i, cont) in conts.iter().enumerate() {
            let next = conts.get(i + 1).copied().or(fallthrough);
            let data = &definition.conts[*cont];
            let body = data.body.expect("a local continuation has a body");
            // Whether a continuation needs a label is only known once everything which can jump
            // to it is written
            function.label_sites.push((self.current_item.len(), function.indent, *cont));
            if data.kind != ContKind::Loop {
                self.write_expr(body, next, function, program);
                continue;
            }
            self.statement(function);
            self.write("for (;;) {");
            function.breakables.push(Breakable::Loop { header: *cont, after: next });
            self.write_block(body, Some(*cont), function, program);
            function.breakables.pop();
            self.write("}");
        }
    }

    fn write_jump(
        &mut self, cont: ContId, arguments: &[Value], fallthrough: Option<ContId>, function: &mut Function,
        program: &mir::Program,
    ) {
        let definition = function.definition;
        // Returning directly keeps a call whose result is passed along a tail call
        if cont == ContId::RETURN || function.returns_its_parameters(cont) {
            self.statement(function);
            match arguments {
                [] => self.write("return;"),
                [argument] => {
                    self.write("return ");
                    self.write_value(argument, function, program);
                    self.write(";");
                },
                _ => unreachable!("a function returns at most one value"),
            }
            return;
        }

        let parameters = &definition.conts[cont].parameters;
        let reads_parameter = |argument: &Value| match argument {
            Value::Var(var) => parameters.contains(var) || function.folded.contains_key(var),
            _ => false,
        };
        if parameters.len() > 1 && arguments.iter().any(reads_parameter) {
            // Every argument is read before any parameter is assigned
            self.statement(function);
            self.write("{");
            function.indent += 1;
            for (parameter, argument) in parameters.iter().zip(arguments) {
                let next = format!("{}_next", function.name(*parameter));
                self.statement(function);
                self.write_initialized(&next, &definition.vars[*parameter].typ, argument, function, program);
            }
            for parameter in parameters {
                let name = function.name(*parameter);
                self.statement(function);
                self.write_assignment(&name, &|this| {
                    this.write(&name);
                    this.write("_next");
                });
            }
            function.indent -= 1;
            self.statement(function);
            self.write("}");
        } else {
            for (parameter, argument) in parameters.iter().zip(arguments) {
                if *argument != Value::Var(*parameter) {
                    let name = function.name(*parameter);
                    self.statement(function);
                    self.write_assignment(&name, &|this| this.write_value(argument, function, program));
                }
            }
        }

        if Some(cont) == fallthrough {
            return;
        }
        self.statement(function);
        match function.breakables.last() {
            Some(Breakable::Loop { header, .. }) if *header == cont => self.write("continue;"),
            Some(Breakable::Loop { after, .. }) if *after == Some(cont) => self.write("break;"),
            _ => {
                function.labels.insert(cont);
                let _ = write!(self.current_item, "goto {};", label(cont));
            },
        }
    }

    /// `target = <value>;`
    fn write_assignment(&mut self, target: &str, write_value: &dyn Fn(&mut Self)) {
        let _ = write!(self.current_item, "{target} = ");
        write_value(self);
        self.write(";");
    }

    /// Declares the stack slot the named pointer refers to and returns its name.
    ///
    /// A pointer to a slot may be passed to a continuation defined further out, and so outlive
    /// the C block its binding is written in. A slot written inside of a block is therefore
    /// declared at the start of the function, where the LLVM backend puts every slot as well.
    fn declare_slot(&mut self, name: &str, typ: &Type, function: &mut Function) -> String {
        let slot = format!("{name}_slot");
        let declaration = self.capture(|this| {
            this.write_type(typ, &slot);
            this.write(";");
        });
        if function.indent == 0 {
            self.write(&declaration);
            self.write(" ");
        } else {
            function.slots.push_str("\n    ");
            function.slots.push_str(&declaration);
        }
        slot
    }

    /// `<typ> name = <value>;`
    fn write_initialized(
        &mut self, name: &str, typ: &Type, value: &Value, function: &Function, program: &mir::Program,
    ) {
        self.write_type(typ, name);
        self.write(" = ");
        self.write_value(value, function, program);
        self.write(";");
    }

    /// Writes the name of a variable
    fn write_name(&mut self, var: Var, function: &Function) {
        write_var_name(&mut self.current_item, function.definition, var);
    }

    /// Write `<type> name = ` for the given variable so the caller can append the expression it
    /// is bound to
    fn write_binding(&mut self, var: Var, function: &Function) {
        self.write_declarator(&function.definition.vars[var].typ, &|this| this.write_name(var, function));
        self.write(" = ");
    }

    fn write_call(&mut self, callee: &Value, arguments: &[Value], function: &Function, program: &mir::Program) {
        // Emit a direct call when the function position resolves to a known definition. That is
        // a free function, or a method stored in a constant trait dictionary global. cc can
        // inline a direct call but not an opaque call through a function pointer loaded from a
        // mutable global, so this is where most of the C backend's per-operation overhead is
        // removed.
        let is_known = |id: &DefinitionId| program.contains(*id);
        match function.cache.known_definition(function.definition, *callee).filter(is_known) {
            Some(target) => self.write_constant_value(&Value::Definition(target), program),
            None => self.write_value(callee, function, program),
        }
        self.write("(");
        self.write_values(arguments, function, program);
        self.write(")");
    }

    fn write_values(&mut self, values: &[Value], function: &Function, program: &mir::Program) {
        for (i, value) in values.iter().enumerate() {
            if i != 0 {
                self.write(", ");
            }
            self.write_value(value, function, program);
        }
    }

    /// Write `(intN_t)value` / `(uintN_t)value`, choosing the same-width type of the requested
    /// signedness so the following operation interprets the bits correctly. C's integer
    /// promotions would otherwise force a signedness that's wrong on widths narrower than int.
    fn write_int_operand(&mut self, value: &Value, signed: bool, function: &Function, program: &mir::Program) {
        match program.type_of(function.definition, value).kind() {
            TypeKind::Primitive(PrimitiveType::Int(kind)) => {
                let _ = write!(self.current_item, "({})", int_kind_with_sign(*kind, signed));
            },
            TypeKind::Primitive(PrimitiveType::Char) => self.write(if signed { "(int8_t)" } else { "(uint8_t)" }),
            _ => {},
        }
        self.write_value(value, function, program);
    }

    fn write_let(&mut self, var: Var, prim: &Prim, function: &mut Function, program: &mir::Program) {
        let definition = function.definition;
        let result = &definition.vars[var].typ;
        let uses = function.uses[var];
        if uses == 0 && prim.is_pure() {
            return;
        }

        let mut is_expression = false;
        let expression = self.capture(|this| is_expression = this.write_expression(var, prim, function, program));
        if is_expression {
            // A simple expression used once is written where it is used
            if uses == 1 && is_foldable(prim) {
                function.folded.insert(var, format!("({expression})"));
            } else {
                self.statement(function);
                if uses != 0 {
                    self.write_binding(var, function);
                }
                self.write(&expression);
                self.write(";");
            }
            return;
        }

        let name = function.name(var);
        self.statement(function);
        match prim {
            // `<result> v = <a> % <b>; if (v != 0 && (v ^ <b>) < 0) v += <b>;`
            // C's remainder truncates, so this adjusts it to take the sign of the divisor for floored modulo.
            Prim::Binary(BinaryOp::ModSigned, a, b) => {
                let signed = match result.kind() {
                    TypeKind::Primitive(PrimitiveType::Int(kind)) => int_kind_with_sign(*kind, true),
                    other => unreachable!("ModSigned result should be an integer, found {other}"),
                };
                self.write_type(result, &name);
                self.write(" = ");
                self.write_int_operand(a, true, function, program);
                self.write(" % ");
                self.write_int_operand(b, true, function, program);
                let _ = write!(self.current_item, "; if (({signed}){name} != 0 && (({signed}){name} ^ ");
                self.write_int_operand(b, true, function, program);
                let _ = write!(self.current_item, ") < 0) {name} += ");
                self.write_int_operand(b, true, function, program);
                self.write(";");
            },
            Prim::Binary(op, a, b) => {
                let (operation, traps) =
                    OverflowingIntOp::of(*op).unwrap_or_else(|| unreachable!("{op:?} is an expression"));
                let builtin = operation.c_builtin_name();
                self.write_type(result, &name);
                if traps {
                    self.record_extern_use(
                        "ante_write_stderr",
                        &Type::function(vec![Type::POINTER, Type::USZ], Type::UNIT),
                    );
                    self.record_extern_use("exit", &Type::function(vec![Type::int(IntegerKind::I32)], Type::UNIT));
                    // `<result> v; if (__builtin_<op>_overflow(a, b, &v)) ANTE_INTEGER_OVERFLOW();`
                    let _ = write!(self.current_item, "; if ({builtin}(");
                    self.write_values(&[*a, *b], function, program);
                    let _ = write!(self.current_item, ", &{name})) ANTE_INTEGER_OVERFLOW();");
                } else {
                    // `<result> v; v._1 = __builtin_<op>_overflow(a, b, &v._0);`
                    let _ = write!(self.current_item, "; {name}._1 = {builtin}(");
                    self.write_values(&[*a, *b], function, program);
                    let _ = write!(self.current_item, ", &{name}._0);");
                }
            },
            Prim::Unary(UnaryOp::Transmute, value) => {
                // C can't reinterpret an rvalue's bits directly, so round-trip through memcpy.
                // Copy only min(sizeof(src), sizeof(dst)) bytes: a widening transmute (e.g. a
                // small union variant into the max-size union type) would otherwise read past
                // the source. The destination is zero-initialized so the widened tail is defined.
                let source = program.type_of(definition, value);
                self.write_initialized(&format!("{name}_src"), &source, value, function, program);
                self.statement(function);
                self.write_type(result, &name);
                let _ = write!(
                    self.current_item,
                    "; memset(&{name}, 0, sizeof({name})); memcpy(&{name}, &{name}_src, sizeof({name}) < sizeof({name}_src) ? sizeof({name}) : sizeof({name}_src));"
                );
            },
            Prim::MakeBytes(bytes) => {
                // Embed the bytes as a static array and return a pointer to it.
                let bytes_name = format!("{name}_bytes");
                self.write_byte_array(&bytes_name, bytes);
                let _ = write!(self.current_item, " void* {name} = {bytes_name};");
            },
            Prim::MakeTuple(values) => {
                self.write_binding(var, function);
                self.write("{");
                self.write_values(values, function, program);
                self.write("};");
            },
            Prim::MakeArray(values) => {
                self.write_binding(var, function);
                self.write("{{");
                self.write_values(values, function, program);
                self.write("}};");
            },
            Prim::StackAlloc { value, .. } => {
                let typ = program.type_of(definition, value);
                let slot = self.declare_slot(&name, &typ, function);
                self.write_assignment(&slot, &|this| this.write_value(value, function, program));
                let _ = write!(self.current_item, " void* {name} = &{slot};");
            },
            Prim::Undefined => {
                self.write_type(result, &name);
                self.write(" = ");
                self.write_zero_initializer(result);
                self.write(";");
            },
            Prim::StackAllocUninit(typ) => {
                let slot = self.declare_slot(&name, typ, function);
                let _ = write!(self.current_item, "void* {name} = &{slot};");
            },
            Prim::MemCopy { destination, source, size } => {
                self.write("__builtin_memmove(");
                self.write_values(&[*destination, *source, *size], function, program);
                self.write(");");
            },
            Prim::AllocShared(value) => {
                let typ = program.type_of(definition, value);
                let _ = write!(self.current_item, "void* {name} = malloc(sizeof(");
                self.write_type(&typ, "");
                self.write(")); ");
                self.write_store(&Value::Var(var), value, &typ, function, program);
            },
            Prim::Store { pointer, value } => {
                let typ = program.type_of(definition, value);
                self.write_store(pointer, value, &typ, function, program);
            },
            Prim::AtomicStore { pointer, value, ordering } => {
                let typ = program.type_of(definition, value);
                self.write("__atomic_store_n(");
                self.write_pointer_cast(&typ);
                self.write_values(&[*pointer, *value], function, program);
                let _ = write!(self.current_item, ", {});", c_atomic_order(*ordering));
            },
            Prim::AtomicCmpxchg { pointer, expected, desired, success, failure } => {
                let typ = program.type_of(definition, expected);
                self.write_type(&typ, &format!("{name}_exp"));
                self.write(" = ");
                self.write_value(expected, function, program);
                self.write("; __atomic_compare_exchange_n(");
                self.write_pointer_cast(&typ);
                self.write_value(pointer, function, program);
                let _ = write!(self.current_item, ", &{name}_exp, ");
                self.write_value(desired, function, program);
                let _ = write!(self.current_item, ", 0, {}, {}); ", c_atomic_order(*success), c_atomic_order(*failure));
                self.write_type(&typ, &name);
                let _ = write!(self.current_item, " = {name}_exp;");
            },
            // The following are removed by earlier passes before codegen, mirroring the LLVM backend.
            other => unreachable!("{other:?} remaining in C codegen"),
        }
    }

    /// `*(T*)pointer = value;`
    fn write_store(&mut self, pointer: &Value, value: &Value, typ: &Type, function: &Function, program: &mir::Program) {
        self.write("*(");
        self.write_declarator(typ, &|this| this.write("*"));
        self.write(")");
        self.write_value(pointer, function, program);
        self.write(" = ");
        self.write_value(value, function, program);
        self.write(";");
    }

    /// Writes the C expression for a primitive, or returns false if it takes statements to compute
    fn write_expression(&mut self, var: Var, prim: &Prim, function: &Function, program: &mir::Program) -> bool {
        let definition = function.definition;
        let result = &definition.vars[var].typ;
        match prim {
            Prim::Binary(op, a, b) => {
                use BinaryOp::*;
                // Division, remainder and comparison depend on the signedness of their operands
                let (operator, signed) = match op {
                    AddInt | AddFloat => (" + ", None),
                    SubInt | SubFloat => (" - ", None),
                    MulInt | MulFloat => (" * ", None),
                    DivFloat => (" / ", None),
                    DivSigned => (" / ", Some(true)),
                    DivUnsigned => (" / ", Some(false)),
                    ModUnsigned => (" % ", Some(false)),
                    LessFloat => (" < ", None),
                    LessSigned => (" < ", Some(true)),
                    LessUnsigned => (" < ", Some(false)),
                    EqInt | EqFloat => (" == ", None),
                    BitwiseAnd => (" & ", None),
                    BitwiseOr => (" | ", None),
                    BitwiseXor => (" ^ ", None),
                    BitwiseShl => (" << ", None),
                    BitwiseShr => (" >> ", Some(program.type_of(definition, a).is_signed_int())),
                    ModFloat => {
                        self.write("fmod(");
                        self.write_values(&[*a, *b], function, program);
                        self.write(")");
                        return true;
                    },
                    ModSigned | OverflowingAddInt | OverflowingSubInt | OverflowingMulInt | TrappingAddInt
                    | TrappingSubInt | TrappingMulInt => return false,
                };
                match signed {
                    Some(signed) => {
                        self.write_int_operand(a, signed, function, program);
                        self.write(operator);
                        self.write_int_operand(b, signed, function, program);
                    },
                    None => {
                        self.write_value(a, function, program);
                        self.write(operator);
                        self.write_value(b, function, program);
                    },
                }
            },
            Prim::Unary(op, value) => match op {
                UnaryOp::BitwiseNot => {
                    self.write("~");
                    self.write_value(value, function, program);
                },
                // Sign and zero extension force the source's signedness. The conversion to the
                // wider result type then sign- or zero-extends as C's conversion rules dictate.
                UnaryOp::SignExtend | UnaryOp::ZeroExtend => {
                    self.write_cast(result);
                    self.write_int_operand(value, *op == UnaryOp::SignExtend, function, program);
                },
                UnaryOp::SignedToFloat
                | UnaryOp::UnsignedToFloat
                | UnaryOp::FloatToSigned
                | UnaryOp::FloatToUnsigned
                | UnaryOp::FloatPromote
                | UnaryOp::FloatDemote
                | UnaryOp::Truncate => {
                    self.write_cast(result);
                    self.write_value(value, function, program);
                },
                UnaryOp::Deref => {
                    // `T (**)(args)`
                    self.write("*(");
                    self.write_declarator(result, &|this| this.write("*"));
                    self.write(")");
                    self.write_value(value, function, program);
                },
                // Reinterprets the bytes
                UnaryOp::Transmute => return false,
            },
            Prim::IndexTuple { tuple, index } => {
                let field = self.field_name(&program.type_of(definition, tuple), *index);
                self.write_value(tuple, function, program);
                let _ = write!(self.current_item, ".{field}");
            },
            Prim::PointerOffset { pointer, offset } => {
                self.write("(void*)((char*)");
                self.write_value(pointer, function, program);
                self.write(" + ");
                self.write_value(offset, function, program);
                self.write(")");
            },
            Prim::GetFieldPtr { struct_ptr, struct_type, index } => {
                let field = self.field_name(struct_type, *index);
                self.write("(void*)&(");
                self.write_pointer_cast(struct_type);
                self.write_value(struct_ptr, function, program);
                let _ = write!(self.current_item, ")->{field}");
            },
            Prim::UnwindMarker => self.write("(void*)&ante_abort_target"),
            Prim::GlobalAddress(global) => {
                self.write("(void*)&");
                self.write_constant_value(&Value::Definition(*global), program);
            },
            Prim::StackAllocBytes(size) => {
                self.write("__builtin_alloca_with_align(");
                self.write_value(size, function, program);
                let _ = write!(self.current_item, ", {})", mir::MAX_ALIGNMENT * 8);
            },
            Prim::Extern(name) => self.write_extern_value(name, result),
            Prim::AtomicLoad { pointer, ordering } => {
                self.write("__atomic_load_n(");
                self.write_pointer_cast(result);
                self.write_value(pointer, function, program);
                let _ = write!(self.current_item, ", {})", c_atomic_order(*ordering));
            },
            Prim::AtomicRmw { op, pointer, value, ordering } => {
                let typ = program.type_of(definition, value);
                let operation = match op {
                    mir::AtomicRmwOp::Xchg => "__atomic_exchange_n",
                    mir::AtomicRmwOp::Add => "__atomic_fetch_add",
                    mir::AtomicRmwOp::Sub => "__atomic_fetch_sub",
                    mir::AtomicRmwOp::And => "__atomic_fetch_and",
                    mir::AtomicRmwOp::Or => "__atomic_fetch_or",
                    mir::AtomicRmwOp::Xor => "__atomic_fetch_xor",
                };
                let _ = write!(self.current_item, "{operation}(");
                self.write_pointer_cast(&typ);
                self.write_values(&[*pointer, *value], function, program);
                let _ = write!(self.current_item, ", {})", c_atomic_order(*ordering));
            },
            _ => return false,
        }
        true
    }

    /// Write an external symbol's value through its address
    fn write_extern_value(&mut self, name: &str, typ: &Type) {
        self.record_extern_use(name, typ);
        if matches!(typ.kind(), TypeKind::Function(_)) {
            self.write("((");
            self.write_type(typ, "");
            self.write(")&");
            self.write(name);
            self.write(")");
        } else {
            self.write("(*(");
            self.write_type(typ, "");
            self.write("*)&");
            self.write(name);
            self.write(")");
        }
    }

    /// Record `name`'s declared type as the type of its first use
    fn record_extern_use(&self, name: &str, typ: &Type) {
        // These are already declared in [CFile::add_starter_items], redeclaring would conflict.
        if matches!(name, "malloc" | "memcpy" | "fmod") {
            return;
        }
        self.externs.entry(name.to_string()).or_insert_with(|| *typ);
    }

    /// Forward-declare an external symbol as a function prototype or an `extern` variable
    fn emit_extern_declaration(&mut self, name: &str, typ: &Type) {
        let declaration = self.capture(|this| {
            match typ.kind() {
                TypeKind::Function(function) => {
                    this.write_declarator(&function.return_type, &|this| {
                        this.write(name);
                        this.write_parameter_types(&function.parameters);
                    });
                },
                _ => {
                    this.write("extern ");
                    this.write_type(typ, name);
                },
            }
            this.write(";");
        });
        self.file.add_function_declaration(&declaration);
    }
}

/// What [Builder] keeps track of while writing a single function
struct Function<'a> {
    definition: &'a mir::Definition,

    /// The number of times each variable is used
    uses: VecMap<Var, u32>,

    /// The bindings of every definition, for looking through globals
    cache: &'a LetsCache<'a>,

    /// The expression of each variable which is written where it is used instead of being
    /// declared
    folded: FxHashMap<Var, String>,

    /// Each continuation which some goto jumps to
    labels: FxHashSet<ContId>,

    /// Where the label of each local continuation would go, and the indentation there
    label_sites: Vec<(usize, usize, ContId)>,

    /// The declarations of the stack slots to write at the start of the function
    slots: String,

    /// The enclosing statements a break would leave, innermost last
    breakables: Vec<Breakable>,

    indent: usize,
}

enum Breakable {
    /// A `for (;;)` running the body of the header continuation. Leaving it reaches the
    /// continuation after it.
    Loop {
        header: ContId,
        after: Option<ContId>,
    },
    Switch,
}

impl<'a> Function<'a> {
    fn new(definition: &'a mir::Definition, cache: &'a LetsCache<'a>) -> Self {
        let uses = definition.use_counts(&definition.reachable_exprs());
        Self {
            definition,
            uses,
            cache,
            folded: FxHashMap::default(),
            labels: FxHashSet::default(),
            label_sites: Vec::new(),
            slots: String::new(),
            breakables: Vec::new(),
            indent: 0,
        }
    }

    /// The source name of a variable if it has one, made unique by its number
    fn name(&self, var: Var) -> String {
        let mut name = String::new();
        write_var_name(&mut name, self.definition, var);
        name
    }

    /// True if the continuation only returns the argument it is given
    fn returns_its_parameters(&self, cont: ContId) -> bool {
        let cont = &self.definition.conts[cont];
        let body = cont.body.map(|body| &self.definition.exprs[body]);
        let is_parameter = |argument: &Value| matches!(argument, Value::Var(var) if cont.parameters.contains(var));
        matches!(body, Some(Expr::Jump { cont: ContId::RETURN, arguments })
            if arguments.len() == cont.parameters.len() && arguments.iter().all(is_parameter))
    }
}

fn label(cont: ContId) -> String {
    format!("k{}", usize::from(cont))
}

/// True if a primitive is cheap, has no side effects and reads no memory, so that it can be written
/// where its result is used rather than where it is bound
fn is_foldable(prim: &Prim) -> bool {
    use BinaryOp::*;
    match prim {
        Prim::Binary(op, ..) => matches!(
            op,
            AddInt
                | AddFloat
                | SubInt
                | SubFloat
                | MulInt
                | MulFloat
                | LessSigned
                | LessUnsigned
                | LessFloat
                | EqInt
                | EqFloat
                | BitwiseAnd
                | BitwiseOr
                | BitwiseXor
                | BitwiseShl
                | BitwiseShr
        ),
        Prim::Unary(op, _) => *op != UnaryOp::Deref,
        Prim::IndexTuple { .. } | Prim::PointerOffset { .. } | Prim::GetFieldPtr { .. } | Prim::GlobalAddress(_) => {
            true
        },
        _ => false,
    }
}

/// Writes the name of a variable
fn write_var_name(out: &mut String, definition: &mir::Definition, var: Var) {
    let number = usize::from(var);
    let _ = match &definition.vars[var].name {
        Some(name) => {
            out.extend(identifier_chars(name));
            write!(out, "_{number}")
        },
        None => write!(out, "v{number}"),
    };
}

/// The given name with each character C does not allow in an identifier replaced by `_`
fn identifier_chars(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
}

/// The declaration of each type in the cache, then the definition of each. Every struct is
/// declared ahead of every definition, so that a function pointer within one may refer to any
/// struct. Each is defined after every struct it holds by value, which C needs to be complete.
/// The order types were written in does not ensure this, since a type may hold a tuple through
/// a function pointer which holds the type by value, and either may be written first.
fn ordered_type_definitions(cache: &TypeCache, types: &TypeTable) -> (Vec<String>, Vec<String>) {
    let mut entries: Vec<_> = cache.types.iter().map(|entry| (*entry.key(), entry.value().clone())).collect();
    entries.sort_by_key(|(_, (id, _))| *id);
    let declarations = mapvec(&entries, |(typ, (id, _))| match typ.kind() {
        TypeKind::Named(named) => format!("struct {};", named_struct_name(&named)),
        _ => format!("typedef struct Tuple{id} Tuple{id};"),
    });
    let mut order = DefinitionOrder {
        index: entries.iter().enumerate().map(|(i, (typ, _))| (*typ, i)).collect(),
        defined: vec![false; entries.len()],
        definitions: Vec::with_capacity(entries.len()),
        entries: &entries,
        types,
    };
    (0..entries.len()).for_each(|i| order.define(i));
    (declarations, order.definitions)
}

/// The state of ordering type definitions
struct DefinitionOrder<'a> {
    entries: &'a [(Type, (u32, String))],
    index: FxHashMap<Type, usize>,
    defined: Vec<bool>,
    definitions: Vec<String>,
    types: &'a TypeTable,
}

impl DefinitionOrder<'_> {
    /// Adds the definition of the entry at the given index once each struct it holds by value
    /// is defined. A type can't hold itself by value, so this always finishes.
    fn define(&mut self, i: usize) {
        if std::mem::replace(&mut self.defined[i], true) {
            return;
        }
        let (typ, (_, definition)) = &self.entries[i];
        let mut held = Vec::new();
        match typ.kind() {
            TypeKind::Array { element, .. } => structs_held_by_value(element, &mut held),
            _ => self.types.fields(typ).iter().for_each(|field| structs_held_by_value(field, &mut held)),
        }
        for struct_type in held {
            if let Some(j) = self.index.get(&struct_type) {
                self.define(*j);
            }
        }
        self.definitions.push(definition.clone());
    }
}

/// Adds the type if a value of it is a struct, rather than a pointer or a number
fn structs_held_by_value(typ: &Type, held: &mut Vec<Type>) {
    if matches!(typ.kind(), TypeKind::Tuple(_) | TypeKind::Named(_) | TypeKind::Array { .. }) {
        held.push(*typ);
    }
}

/// The name of the C struct of a named type, unique by its id. An instance is named after the
/// type it was made from, without its arguments. The pair type is a tuple.
fn named_struct_name(named: &mir::NamedType) -> String {
    let base: String = named.name.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    let base = if base.is_empty() { "Tuple" } else { &base };
    format!("{base}_t{}", named.id.0)
}

/// Words C reserves, which a field may not be named
const C_KEYWORDS: &[&str] = &[
    "auto", "bool", "break", "case", "char", "const", "continue", "default", "do", "double", "else", "enum", "extern",
    "false", "float", "for", "goto", "if", "inline", "int", "long", "register", "restrict", "return", "short",
    "signed", "sizeof", "static", "struct", "switch", "true", "typedef", "union", "unsigned", "void", "volatile",
    "while",
];

/// The GCC/Clang `__ATOMIC_*` memory-order constant for a given ordering.
/// TODO: Support more C compilers
fn c_atomic_order(ordering: mir::AtomicOrdering) -> &'static str {
    match ordering {
        // C has no weaker order than relaxed
        mir::AtomicOrdering::Unordered | mir::AtomicOrdering::Relaxed => "__ATOMIC_RELAXED",
        mir::AtomicOrdering::Acquire => "__ATOMIC_ACQUIRE",
        mir::AtomicOrdering::Release => "__ATOMIC_RELEASE",
        mir::AtomicOrdering::AcqRel => "__ATOMIC_ACQ_REL",
        mir::AtomicOrdering::SeqCst => "__ATOMIC_SEQ_CST",
    }
}

/// The C spelling of an integer kind, used both for type declarations and casts.
fn int_kind_c_name(kind: IntegerKind) -> &'static str {
    match kind {
        IntegerKind::I8 => "int8_t",
        IntegerKind::I16 => "int16_t",
        IntegerKind::I32 => "int32_t",
        IntegerKind::I64 => "int64_t",
        IntegerKind::Isz => "ptrdiff_t",
        IntegerKind::U8 => "uint8_t",
        IntegerKind::U16 => "uint16_t",
        IntegerKind::U32 => "uint32_t",
        IntegerKind::U64 => "uint64_t",
        IntegerKind::Usz => "size_t",
    }
}

/// The same-width counterpart of `kind` with the given signedness, used to force the
/// correct interpretation of an operand before a sign-sensitive operation (division,
/// remainder, comparison, or a zero/sign extend).
fn int_kind_with_sign(kind: IntegerKind, signed: bool) -> &'static str {
    let signed_kind = match kind {
        IntegerKind::I8 | IntegerKind::U8 => IntegerKind::I8,
        IntegerKind::I16 | IntegerKind::U16 => IntegerKind::I16,
        IntegerKind::I32 | IntegerKind::U32 => IntegerKind::I32,
        IntegerKind::I64 | IntegerKind::U64 => IntegerKind::I64,
        IntegerKind::Isz | IntegerKind::Usz => IntegerKind::Isz,
    };
    let unsigned_kind = match kind {
        IntegerKind::I8 | IntegerKind::U8 => IntegerKind::U8,
        IntegerKind::I16 | IntegerKind::U16 => IntegerKind::U16,
        IntegerKind::I32 | IntegerKind::U32 => IntegerKind::U32,
        IntegerKind::I64 | IntegerKind::U64 => IntegerKind::U64,
        IntegerKind::Isz | IntegerKind::Usz => IntegerKind::Usz,
    };
    int_kind_c_name(if signed { signed_kind } else { unsigned_kind })
}

/// These type aliases are defined in [CFile::add_starter_items]
fn float_kind_c_name(kind: FloatKind) -> &'static str {
    match kind {
        FloatKind::F32 => "ante_f32",
        FloatKind::F64 => "ante_f64",
    }
}

#[cfg(test)]
mod tests {

    use super::{Builder, ordered_type_definitions, target_cpu_flag_for};
    use crate::cli::TargetCpu;
    use crate::lexer::token::IntegerKind;
    use crate::mir::Type;

    #[test]
    fn target_cpu_flags_respect_generic_and_nix() {
        assert_eq!(target_cpu_flag_for(TargetCpu::Native, true), None);
        assert_eq!(target_cpu_flag_for(TargetCpu::Generic, false), None);
        assert_eq!(target_cpu_flag_for(TargetCpu::Generic, true), None);

        let expected = match std::env::consts::ARCH {
            "x86" | "x86_64" | "s390x" | "loongarch64" => Some("-march=native"),
            "aarch64" | "arm" | "powerpc" | "powerpc64" => Some("-mcpu=native"),
            _ => None,
        };
        assert_eq!(target_cpu_flag_for(TargetCpu::Native, false), expected);
    }

    fn func(params: Vec<Type>, ret: Type) -> Type {
        Type::from(crate::mir::FunctionType { parameters: params, environment: Type::NO_CLOSURE_ENV, return_type: ret })
    }

    fn check(typ: &Type, name: &str, expected: &str) {
        let mut builder = Builder::default();
        builder.write_type(typ, name);
        assert_eq!(builder.current_item, expected);
    }

    #[test]
    fn primitive() {
        check(&Type::int(IntegerKind::I8), "x", "int8_t x");
    }

    #[test]
    fn pointer() {
        check(&Type::POINTER, "p", "void* p");
    }

    /// Checks the struct an array type is written as
    fn check_array(typ: &Type, expected: &str) {
        let mut builder = Builder::default();
        builder.write_type(typ, "");
        assert_eq!(builder.tuples.types.get(typ).unwrap().1, expected);
    }

    #[test]
    fn array() {
        let array = Type::array_with_length(Type::u32(5), Type::int(IntegerKind::I8));
        check(&array, "arr", "Tuple0 arr");
        check_array(&array, "struct Tuple0 { int8_t _0[5]; };");
    }

    #[test]
    fn nested_array() {
        let inner = Type::array_with_length(Type::u32(5), Type::int(IntegerKind::I8));
        check_array(&Type::array_with_length(Type::u32(3), inner), "struct Tuple1 { Tuple0 _0[3]; };");
    }

    #[test]
    fn function_pointer() {
        check(&func(vec![Type::BOOL], Type::int(IntegerKind::I32)), "f", "int32_t (*f)(bool)");
    }

    #[test]
    fn function_pointer_multiple_params() {
        check(&func(vec![Type::BOOL, Type::CHAR], Type::int(IntegerKind::I32)), "f", "int32_t (*f)(bool, char)");
    }

    #[test]
    fn unnamed_function_pointer() {
        check(&func(vec![Type::BOOL], Type::int(IntegerKind::I32)), "", "int32_t (*)(bool)");
    }

    #[test]
    fn function_returning_function() {
        let inner = func(vec![Type::CHAR], Type::int(IntegerKind::I32));
        check(&func(vec![Type::BOOL], inner), "f", "int32_t (*(*f)(bool))(char)");
    }

    #[test]
    fn array_of_function_pointers() {
        let element = func(vec![Type::BOOL], Type::int(IntegerKind::I32));
        check_array(&Type::array_with_length(Type::u32(3), element), "struct Tuple0 { int32_t (*_0[3])(bool); };");
    }

    #[test]
    fn array_of_function_pointers_returning_function_pointers() {
        let inner = func(vec![Type::BOOL], Type::int(IntegerKind::I8));
        let element = func(vec![Type::CHAR], inner);
        let array = Type::array_with_length(Type::u32(2), element);
        check_array(&array, "struct Tuple0 { int8_t (*(*_0[2])(char))(bool); };");
    }

    #[test]
    fn tuple_writes_name_and_caches_definition() {
        let tuple = Type::tuple(vec![Type::int(IntegerKind::I8), Type::POINTER]);
        let mut builder = Builder::default();
        builder.write_type(&tuple, "t");

        assert_eq!(builder.current_item, "Tuple0 t");
        let definition = builder.tuples.types.get(&tuple).unwrap();
        assert_eq!(definition.value().1, "struct Tuple0 { int8_t _0; void* _1; };");
    }

    #[test]
    fn identical_tuples_share_one_name() {
        let tuple = Type::tuple(vec![Type::int(IntegerKind::I8), Type::POINTER]);
        let mut builder = Builder::default();
        builder.write_type(&tuple, "a");
        builder.write(", ");
        builder.write_type(&tuple, "b");

        assert_eq!(builder.current_item, "Tuple0 a, Tuple0 b");
        assert_eq!(builder.tuples.types.len(), 1);
    }

    #[test]
    fn nested_tuple_inner_gets_lower_id() {
        // The inner tuple is registered while generating the outer's body, so it gets id 0.
        let inner = Type::tuple(vec![Type::int(IntegerKind::I8)]);
        let outer = Type::tuple(vec![inner.clone(), Type::int(IntegerKind::I8)]);
        let mut builder = Builder::default();
        builder.write_type(&outer, "t");

        assert_eq!(builder.current_item, "Tuple1 t");
        assert_eq!(builder.tuples.types.get(&inner).unwrap().value().0, 0);
    }

    #[test]
    fn named_type_refers_to_itself_through_a_function_pointer() {
        use crate::mir::{named::TypeTable, types::next_type_id};
        let table = TypeTable::default();
        let id = next_type_id();
        let name = std::sync::Arc::new("S".to_string());
        table.declare(id, name.clone(), 0);
        let s = Type::named(id, name, Vec::new());
        table.define(id, Type::tuple(vec![func(vec![s], Type::int(IntegerKind::I32)), Type::int(IntegerKind::I32)]));
        table.set_field_names(
            id,
            Some(vec![std::sync::Arc::new("f".to_string()), std::sync::Arc::new("int".to_string())].into()),
        );

        let mut builder = Builder { named: Some(&table), ..Default::default() };
        builder.write_type(&s, "s");
        let struct_name = format!("S_t{}", id.0);
        assert_eq!(builder.current_item, format!("struct {struct_name} s"));
        let definition = builder.tuples.types.get(&s).unwrap();
        // C reserves int, so that field also gets its index
        let expected = format!("struct {struct_name} {{ int32_t (*f)(struct {struct_name}); int32_t int_1; }};");
        assert_eq!(definition.value().1, expected);
    }

    #[test]
    fn a_type_is_defined_before_a_tuple_holding_it_by_value() {
        use crate::mir::{named::TypeTable, types::next_type_id};
        // Given `type S = f: fn (S,) -> I32`, writing S registers the tuple `(S,)` first, through
        // the function pointer, although the tuple needs S to be complete
        let table = TypeTable::default();
        let id = next_type_id();
        let name = std::sync::Arc::new("S".to_string());
        table.declare(id, name.clone(), 0);
        table.set_field_names(id, None);
        let s = Type::named(id, name, Vec::new());
        let holding_s = Type::tuple(vec![s]);
        table.define(id, Type::tuple(vec![func(vec![holding_s], Type::int(IntegerKind::I32))]));

        let mut builder = Builder { named: Some(&table), ..Default::default() };
        builder.write_type(&s, "s");
        assert!(builder.tuples.types.get(&holding_s).unwrap().0 < builder.tuples.types.get(&s).unwrap().0);

        let (declarations, definitions) = ordered_type_definitions(&builder.tuples, &table);
        let struct_name = format!("S_t{}", id.0);
        assert_eq!(declarations, vec!["typedef struct Tuple0 Tuple0;".to_string(), format!("struct {struct_name};")]);
        assert_eq!(
            definitions,
            vec![
                format!("struct {struct_name} {{ int32_t (*_0)(Tuple0); }};"),
                format!("struct Tuple0 {{ struct {struct_name} _0; }};"),
            ]
        );
    }

    #[test]
    fn integer_literals_are_valid_c() {
        use crate::mir::IntConstant;
        let cases = [
            (IntConstant::I32(5), "(int32_t)5"),
            (IntConstant::I8(-3), "(int8_t)-3"),
            (IntConstant::U8(200), "(uint8_t)200"),
            (IntConstant::I64(-3), "(int64_t)-3ll"),
            (IntConstant::U64(9), "(uint64_t)9ull"),
            (IntConstant::Usz(9), "(size_t)9ull"),
            (IntConstant::Isz(-1), "(ptrdiff_t)-1ll"),
            // The minimum can't be written as a negated literal without overflowing `ll`.
            (IntConstant::I64(i64::MIN), "(int64_t)(-9223372036854775807ll - 1)"),
            (IntConstant::Isz(isize::MIN), "(ptrdiff_t)(-9223372036854775807ll - 1)"),
        ];
        for (constant, expected) in cases {
            let mut builder = Builder::default();
            builder.write_integer_constant(constant);
            assert_eq!(builder.current_item, expected);
        }
    }

    #[test]
    fn mangled_names_are_valid_identifiers() {
        use crate::mir::DefinitionId;
        // Operator names sanitize their non-identifier characters to `_`; the id keeps them unique.
        let mut builder = Builder::default();
        builder.write_mangled_name(">=", DefinitionId(9));
        assert_eq!(builder.current_item, "___d9");

        let mut builder = Builder::default();
        builder.write_mangled_name("main", DefinitionId(5));
        assert_eq!(builder.current_item, "main_d5");
    }
}
