use std::sync::Arc;

use inkwell::{
    AddressSpace, FloatPredicate, IntPredicate,
    attributes::{Attribute, AttributeLoc},
    basic_block::BasicBlock,
    builder::Builder,
    module::{Linkage, Module},
    passes::PassBuilderOptions,
    targets::{CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine},
    types::{BasicMetadataTypeEnum, BasicType, BasicTypeEnum, FunctionType, IntType, StructType},
    values::{
        AggregateValue, BasicValue, BasicValueEnum, FunctionValue, GlobalValue, InstructionOpcode, InstructionValue, IntValue,
        PhiValue, PointerValue,
    },
};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    cli::{GenericsStrategy, OptLevel, TargetCpu},
    codegen::{
        OverflowingIntOp,
        constant::{self, ConstantValue},
    },
    incremental::Db,
    iterator_extensions::mapvec,
    lexer::token::{FloatKind, IntegerKind},
    mir::{
        self, BinaryOp, Callee, ContId, DefinitionId, Expr, ExprId, FloatConstant, Prim, PrimitiveType, UnaryOp, Var,
    },
    parser::ids::TopLevelName,
    vecmap::VecMap,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodegenLlvmResult {
    pub objects: Vec<Arc<Vec<u8>>>,
    /// True if `objects` already contain the runtime
    pub runtime_linked: bool,
}

pub fn initialize_native_target() {
    let config = InitializationConfig::default();
    Target::initialize_native(&config).unwrap();
}

pub fn codegen_llvm(
    compiler: &Db, show_time: bool, opt_level: OptLevel, target_cpu: TargetCpu, generics: GenericsStrategy,
    emit_ir: bool, selected_main: Option<TopLevelName>,
) -> Option<CodegenLlvmResult> {
    // Whole-program for now; ideally `CodegenLlvmResult` could be split per item.
    // NOTE: Monomorphization being whole-program essentially prevents the above comment
    let program = crate::timings::time_phase("Lowering generics", show_time, || {
        mir::pipeline::lower_generics(compiler, generics, show_time)
    });
    crate::timings::time_phase("LLVM codegen", show_time, || {
        codegen_llvm_for_program(&program, opt_level, target_cpu, emit_ir, show_time, selected_main)
    })
}

/// LLVM IR generation & object emission for a [mir::Program] without generics.
/// If `emit_ir` is set, the textual IR is printed to stdout.
pub(crate) fn codegen_llvm_for_program(
    program: &mir::Program, opt_level: OptLevel, target_cpu: TargetCpu, emit_ir: bool, show_time: bool,
    selected_main: Option<TopLevelName>,
) -> Option<CodegenLlvmResult> {
    let main_id = super::resolve_main_id(selected_main);
    initialize_native_target();
    assert!(program.externals.is_empty(), "every compilation unit should be linked");

    // Unoptimized builds are split into parallel modules, optimized builds are a single module
    // so LLVM can do whole-program optimizations.
    let partitions = if opt_level == OptLevel::O0 && !emit_ir { partition_count() } else { 1 };
    if partitions > 1 {
        let parts = partition(program, partitions);
        let objects = crate::timings::time_phase("Object emission", show_time, || {
            parts.par_iter().map(|part| codegen_partition(program, part, target_cpu, main_id)).collect()
        });
        return Some(CodegenLlvmResult { objects, runtime_linked: false });
    }

    let name = &program.definitions.iter().next().map_or("_", |(_, function)| &function.name);
    let llvm = inkwell::context::Context::create();
    let target_machine = host_target_machine(opt_level, target_cpu);
    let module = build_module(&llvm, program, &target_machine, name, main_id, program.definitions.keys().copied());
    internalize_definitions(&module.module);
    if opt_level != OptLevel::O0 {
        keep_large_functions_out_of_line(&module);
    }

    let runtime_linked = opt_level != OptLevel::O0
        // Avoid linking the runtime if `--emit ir` is set so we don't emit that as part of it
        && !emit_ir
        && crate::timings::time_phase("Linking runtime bitcode", show_time, || link_runtime_bitcode(&module.module));

    if opt_level != OptLevel::O0 {
        module
            .module
            .run_passes(opt_level.as_passes_string(), &target_machine, PassBuilderOptions::create())
            .expect("LLVM pass pipeline failed");
    }

    if emit_ir {
        println!("{}", module.module.print_to_string().to_string_lossy());
    }

    let object = crate::timings::time_phase("Object emission", show_time, || emit_object(&module, &target_machine));
    Some(CodegenLlvmResult { objects: vec![object], runtime_linked })
}

/// Give every function defined in the whole-program `module` internal linkage, except for those
/// called externally. This lets LLVM remove a function's body once it is inlined everywhere, and
/// specialize functions on arguments they are always called with, such as dictionaries.
fn internalize_definitions(module: &inkwell::module::Module) {
    const EXTERNAL: [&str; 3] = ["main", "ante_get_argc", "ante_get_argv"];
    // Without an entry point, such as with `--emit ir`, we must assume any function is called externally
    if module.get_function("main").is_none_or(|main| main.count_basic_blocks() == 0) {
        return;
    }
    for function in module.get_functions() {
        let defined = function.count_basic_blocks() > 0;
        if defined && !function.get_name().to_str().is_ok_and(|name| EXTERNAL.contains(&name)) {
            function.set_linkage(Linkage::Internal);
        }
    }
}

/// The definitions which are only ever called directly by name, and never from within a
/// loop. Unlike a closure or trait method, which may turn out to run once per iteration of a
/// loop once inlined, inlining one of these only saves a call per call site.
fn called_outside_loops(program: &mir::Program) -> FxHashSet<DefinitionId> {
    let mut called = FxHashSet::default();
    let mut excluded = FxHashSet::default();
    for definition in program.definitions.values() {
        let mut in_loop = VecMap::filled(definition.exprs.len(), false);
        for cont in definition.conts.values() {
            let (mir::ContKind::Loop, Some(body)) = (cont.kind, cont.body) else { continue };
            // A marked expression's nested ones are too, which keeps nested loops linear
            let mut stack = vec![body];
            while let Some(expr) = stack.pop() {
                if !std::mem::replace(&mut in_loop[expr], true) {
                    definition.for_each_nested_expr(expr, |nested| stack.push(nested));
                }
            }
        }
        for expr in definition.reachable_exprs() {
            let mut callee = match &definition.exprs[expr] {
                Expr::Call { callee: Callee::Function(mir::Value::Definition(id)), .. } => {
                    let calls = if in_loop[expr] { &mut excluded } else { &mut called };
                    calls.insert(*id);
                    Some(*id)
                },
                Expr::Let { value: Prim::Instantiate(id, _), .. } => {
                    excluded.insert(*id);
                    None
                },
                _ => None,
            };
            definition.exprs[expr].for_each_value(|value| match value {
                mir::Value::Definition(id) if callee == Some(*id) => callee = None,
                mir::Value::Definition(id) => _ = excluded.insert(*id),
                _ => (),
            });
        }
    }
    called.retain(|id| !excluded.contains(id));
    called
}

/// Functions with more instructions than this, not counting stack slots, are kept out of line
/// where [called_outside_loops] allows
const MAX_INLINED_INSTRUCTIONS: usize = 150;

/// LLVM inlines a function into its last caller whatever its size, since that removes the
/// function. A program calling many large functions once each, such as a test driver, then
/// becomes a single huge function, on which LLVM's optimizations take superlinear time. LLVM has
/// no limit on how much a caller may grow, unlike GCC's large-function-growth, so such large
/// functions are kept out of line instead.
fn keep_large_functions_out_of_line(module: &ModuleContext) {
    let noinline = module.enum_attribute("noinline");
    for id in called_outside_loops(module.program) {
        let Some(CodegenValue::Function(function)) = module.definitions.get(&id) else { continue };
        let mut instructions = 0;
        for block in function.get_basic_block_iter() {
            let is_counted = |instruction: &InstructionValue| instruction.get_opcode() != InstructionOpcode::Alloca;
            instructions += block.get_instructions().filter(is_counted).count();
        }
        if instructions > MAX_INLINED_INSTRUCTIONS {
            function.add_attribute(AttributeLoc::Function, noinline);
        }
    }
}

/// Link the runtime's LLVM bitcode into `module` so the optimizer can inline its
/// helpers into the program. This is important for perf of effect handlers.
///
/// Returns false if the bitcode is unavailable or can't be read.
fn link_runtime_bitcode(module: &Module) -> bool {
    let Some(path) = crate::paths::runtime_bitcode_path() else { return false };
    let Ok(runtime) = Module::parse_bitcode_from_path(&path, module.get_context()) else { return false };

    runtime.set_triple(&module.get_triple());
    runtime.set_data_layout(&module.get_data_layout());

    // Llvm needs each of these to match to inline. We don't tag functions with these elsewhere
    // so we need to remove what clang added here to get this to inline.
    for function in runtime.get_functions() {
        for attribute in ["target-cpu", "target-features", "tune-cpu"] {
            function.remove_string_attribute(AttributeLoc::Function, attribute);
        }
    }

    match module.link_in_module(runtime) {
        Ok(()) => true,
        Err(error) => panic!("Failed to link the runtime bitcode from {}: {error}", path.display()),
    }
}

/// Build a module defining only `ids`
fn build_module<'ctx>(
    llvm: &'ctx inkwell::context::Context, program: &'ctx mir::Program, target_machine: &TargetMachine, name: &str,
    main_id: Option<DefinitionId>, ids: impl IntoIterator<Item = DefinitionId>,
) -> ModuleContext<'ctx> {
    let mut module = ModuleContext::new(llvm, program, target_machine, name, main_id);
    for id in ids {
        module.codegen_function(&program.definitions[&id], id);
    }
    module.codegen_main_wrapper();

    if let Err(error) = module.module.verify() {
        module.module.print_to_stderr();
        eprintln!("llvm module failed to verify: {error}");
    }
    module
}

fn emit_object(module: &ModuleContext, target_machine: &TargetMachine) -> Arc<Vec<u8>> {
    let object =
        target_machine.write_to_memory_buffer(&module.module, FileType::Object).expect("Failed to emit object code");
    Arc::new(object.as_slice().to_vec())
}

fn partition_count() -> usize {
    rayon::current_num_threads().min(16)
}

/// Split the definitions into `count` groups of about the same number of instructions
fn partition(program: &mir::Program, count: usize) -> Vec<Vec<DefinitionId>> {
    let mut definitions = mapvec(&program.definitions, |(id, definition)| (*id, definition.exprs.len() + 1));

    // Largest first so it balances well
    definitions.sort_unstable_by_key(|(id, size)| (std::cmp::Reverse(*size), id.0));
    let mut parts = vec![(0usize, Vec::new()); count];
    for (id, size) in definitions {
        let smallest = parts.iter_mut().min_by_key(|(total, _)| *total).unwrap();
        smallest.0 += size;
        smallest.1.push(id);
    }
    parts.into_iter().map(|(_, ids)| ids).filter(|ids| !ids.is_empty()).collect()
}

fn codegen_partition(
    program: &mir::Program, part: &[DefinitionId], target_cpu: TargetCpu, main_id: Option<DefinitionId>,
) -> Arc<Vec<u8>> {
    let llvm = inkwell::context::Context::create();
    let name = format!("part{}", part[0]);
    let target_machine = host_target_machine(OptLevel::O0, target_cpu);
    let module = build_module(&llvm, program, &target_machine, &name, main_id, part.iter().copied());
    emit_object(&module, &target_machine)
}

/// Link the given list of object code blobs into an executable.
/// Returns `true` if linking succeeded, `false` otherwise.
pub fn link(
    objects: Vec<Arc<Vec<u8>>>, runtime_linked: bool, binary_name: &str, show_time: bool, _opt_level: OptLevel,
    link_options: &super::LinkOptions,
) -> bool {
    let paths = crate::timings::time_phase("Object emission", show_time, || {
        assert!(!objects.is_empty(), "Expected at least one object to link");
        mapvec(objects.iter().enumerate(), |(index, object)| {
            let extension = if objects.len() == 1 { "o".to_string() } else { format!("{index}.o") };
            let path = std::path::Path::new(binary_name).with_extension(extension);
            std::fs::write(&path, object.as_slice()).expect("Failed to write object file");
            path.to_string_lossy().into_owned()
        })
    });

    crate::timings::time_phase("Linking", show_time, || {
        super::link_with_cc(&paths, binary_name, link_options, !runtime_linked)
    })
}

/// A target machine for the host's triple and the CPU that `--target-cpu` names
fn host_target_machine(opt_level: OptLevel, target_cpu: TargetCpu) -> TargetMachine {
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).unwrap();
    let (cpu, features) = match target_cpu {
        TargetCpu::Native => {
            let cpu = TargetMachine::get_host_cpu_name().to_string_lossy().into_owned();
            (cpu, TargetMachine::get_host_cpu_features().to_string_lossy().into_owned())
        },
        TargetCpu::Generic => (String::new(), String::new()),
    };
    target
        .create_target_machine(&triple, &cpu, &features, opt_level.inkwell(), RelocMode::PIC, CodeModel::Default)
        .unwrap()
}

/// The codegen-side representation of a [mir::Definition].
///
/// Functions get a real LLVM function definition/declaration; "let"-style globals
/// constant-fold to a value that's inlined at every use site so we don't need to
/// allocate a backing global slot or emit a load before each call.
#[derive(Copy, Clone)]
enum CodegenValue<'ctx> {
    Function(FunctionValue<'ctx>),
    Literal(BasicValueEnum<'ctx>),

    /// A global holding a [ConstantValue::Reinterpret], which no constant of its type can express.
    /// Its bytes live in immutable static storage and each use loads them as `typ`.
    /// TODO: All globals should be in storage and having them be constants should only be an
    /// optimization
    Stored {
        pointer: PointerValue<'ctx>,
        typ: BasicTypeEnum<'ctx>,
        /// The initial element of `pointer`, may be a different LLVM type than `typ`
        initializer: BasicValueEnum<'ctx>,
    },
}

impl<'ctx> CodegenValue<'ctx> {
    /// This is `None` for [CodegenValue::Stored] which is loaded instead
    fn into_basic_value(self) -> Option<BasicValueEnum<'ctx>> {
        match self {
            CodegenValue::Function(function) => Some(function.as_global_value().as_pointer_value().into()),
            CodegenValue::Literal(value) => Some(value),
            CodegenValue::Stored { .. } => None,
        }
    }
}

struct ModuleContext<'ctx> {
    llvm: &'ctx inkwell::context::Context,
    module: Module<'ctx>,
    builder: Builder<'ctx>,

    program: &'ctx mir::Program,

    /// The block of each local continuation in scope
    conts: FxHashMap<ContId, BasicBlock<'ctx>>,

    current_function: Option<DefinitionId>,
    current_function_value: Option<FunctionValue<'ctx>>,

    /// This is the source-level `main` which we create a wrapper around to return 0 even though
    /// Ante's main has a signature returning a Unit value.
    /// This is `None` for libraries that do not define `main`.
    ante_main: Option<FunctionValue<'ctx>>,

    /// The entry-point selected for this binary. `None` for libraries with no `main`.
    main_id: Option<DefinitionId>,

    definitions: FxHashMap<DefinitionId, CodegenValue<'ctx>>,
    values: FxHashMap<Var, BasicValueEnum<'ctx>>,

    /// The storage holding each global whose address was taken with [Prim::GlobalAddress]
    /// TODO: Should we store all globals and just rely on llvm to inline/remove those that never
    /// have their address taken?
    global_addresses: FxHashMap<DefinitionId, PointerValue<'ctx>>,

    /// See [Self::copy_function]
    copy_function: Option<FunctionValue<'ctx>>,

    /// The phi of each continuation parameter. A jump to the continuation adds its arguments.
    phis: FxHashMap<Var, PhiValue<'ctx>>,

    /// The integer type the size of a pointer, which is costly to look up
    pointer_sized_int: IntType<'ctx>,

    /// The sizes and alignments of the target machine
    target_data: inkwell::targets::TargetData,

    /// Positioned by [Self::entry_alloca] at the start of the current function
    alloca_builder: Builder<'ctx>,

    /// The struct type of each named type converted so far in this module
    named_types: FxHashMap<mir::TypeId, StructType<'ctx>>,

    /// Each tuple and array type converted so far. A type may hold the same type many times over.
    converted_types: FxHashMap<mir::Type, BasicTypeEnum<'ctx>>,
}

impl<'ctx> ModuleContext<'ctx> {
    fn new(
        llvm: &'ctx inkwell::context::Context, program: &'ctx mir::Program, target_machine: &TargetMachine, name: &str,
        main_id: Option<DefinitionId>,
    ) -> Self {
        let module = llvm.create_module(name);
        module.set_triple(&target_machine.get_triple());
        let target_data = target_machine.get_target_data();
        module.set_data_layout(&target_data.get_data_layout());

        let pointer_sized_int = llvm.ptr_sized_int_type(&target_data, None);
        Self {
            pointer_sized_int,
            target_data,
            llvm,
            module,
            program,
            current_function: None,
            current_function_value: None,
            ante_main: None,
            main_id,
            definitions: Default::default(),
            values: Default::default(),
            global_addresses: Default::default(),
            copy_function: None,
            builder: llvm.create_builder(),
            alloca_builder: llvm.create_builder(),
            conts: Default::default(),
            phis: Default::default(),
            named_types: Default::default(),
            converted_types: Default::default(),
        }
    }

    fn ptr_size(&self) -> u32 {
        self.pointer_sized_int.get_bit_width() / 8
    }

    fn codegen_global(&mut self, global: &mir::Definition, id: mir::DefinitionId) {
        let value = constant::evaluate_global(self.program, global, self.ptr_size());
        let codegen_value = if self.needs_stored_value(&value) {
            let image = self.lower_constant_image(&value, &global.typ);
            let storage = self.private_constant(&image, &format!("{id}_stored"));

            storage.set_alignment(self.program.types.layout(&global.typ, self.ptr_size()).1);
            CodegenValue::Stored {
                pointer: storage.as_pointer_value(),
                typ: self.convert_type(&global.typ),
                initializer: image,
            }
        } else {
            CodegenValue::Literal(self.lower_constant(&value))
        };
        self.definitions.insert(id, codegen_value);
    }

    /// True if `value` holds bytes no constant of its own type can express
    fn needs_stored_value(&mut self, value: &ConstantValue) -> bool {
        match value {
            ConstantValue::Reinterpret { .. } => true,
            ConstantValue::Tuple { fields: values, .. } => values.iter().any(|value| self.needs_stored_value(value)),
            ConstantValue::Array { elements, .. } => elements.iter().any(|value| self.needs_stored_value(value)),
            ConstantValue::Definition(id) => matches!(self.codegen_value_for(*id), CodegenValue::Stored { .. }),
            _ => false,
        }
    }

    /// Render `value` of type `typ` into a constant with the same bytes as `typ`'s layout, whose
    /// LLVM type differs from `typ`'s if [Self::needs_stored_value]
    fn lower_constant_image(&mut self, value: &ConstantValue, typ: &mir::Type) -> BasicValueEnum<'ctx> {
        if !self.needs_stored_value(value) {
            return self.lower_constant(value);
        }
        let ptr_size = self.ptr_size();
        let types = &self.program.types;
        let size = types.size_of(typ, ptr_size);
        match (value, types.unfold(typ).kind()) {
            (ConstantValue::Reinterpret { value, from, .. }, _) => {
                let image = self.lower_constant_image(value, from);
                let from_size = types.size_of(from, ptr_size);
                self.packed_image(vec![(0, from_size, image)], size.max(from_size))
            },
            (ConstantValue::Tuple { fields: values, .. }, mir::TypeKind::Tuple(fields)) => {
                let offsets = types.field_offsets(fields, ptr_size);
                let parts = values.iter().zip(fields.iter()).zip(offsets);
                let parts = mapvec(parts, |((value, field), offset)| {
                    (offset, types.size_of(field, ptr_size), self.lower_constant_image(value, field))
                });
                self.packed_image(parts, size)
            },
            (ConstantValue::Array { elements, .. }, mir::TypeKind::Array { element, .. }) => {
                let stride = types.stride(element, ptr_size);
                let element_size = types.size_of(element, ptr_size);
                let parts = mapvec(elements.iter().enumerate(), |(i, value)| {
                    (i as u32 * stride, element_size, self.lower_constant_image(value, element))
                });
                self.packed_image(parts, size)
            },
            (ConstantValue::Definition(id), _) => match self.codegen_value_for(*id) {
                CodegenValue::Stored { initializer: image, .. } => image,
                _ => unreachable!("needs_image only holds for a stored global"),
            },
            (value, typ) => unreachable!("needs_image holds for {value:?} of type `{typ}`"),
        }
    }

    /// A packed struct placing each `(offset, size, part)` at its offset, zero-padded to `size`
    fn packed_image(&self, parts: Vec<(u32, u32, BasicValueEnum<'ctx>)>, size: u32) -> BasicValueEnum<'ctx> {
        let mut fields = Vec::new();
        let mut end = 0;
        for (offset, part_size, part) in parts {
            if offset > end {
                fields.push(self.llvm.i8_type().array_type(offset - end).const_zero().into());
            }
            fields.push(part);
            end = offset + part_size;
        }
        if size > end {
            fields.push(self.llvm.i8_type().array_type(size - end).const_zero().into());
        }
        self.llvm.const_struct(&fields, true).into()
    }

    /// The value of the definition `id` where it is used within a function
    fn definition_value(&mut self, id: DefinitionId) -> BasicValueEnum<'ctx> {
        match self.codegen_value_for(id) {
            CodegenValue::Stored { pointer, typ, .. } => self.builder.build_load(typ, pointer, "").unwrap(),
            value => value.into_basic_value().unwrap(),
        }
    }

    /// Render a folded [ConstantValue] into an inkwell constant
    fn lower_constant(&mut self, value: &ConstantValue) -> BasicValueEnum<'ctx> {
        match value {
            ConstantValue::Bool(b) => self.lookup_value(&mir::Value::Bool(*b)),
            ConstantValue::Char(c) => self.lookup_value(&mir::Value::Char(*c)),
            ConstantValue::Int(constant) => self.lookup_value(&mir::Value::Integer(*constant)),
            ConstantValue::Float(float) => self.lookup_value(&mir::Value::Float(*float)),
            ConstantValue::Tuple { fields, typ } => {
                let fields = mapvec(fields, |v| self.lower_constant(v));
                self.convert_type(typ).into_struct_type().const_named_struct(&fields).into()
            },
            ConstantValue::Array { elements, element_type } => {
                let values = mapvec(elements, |v| self.lower_constant(v));
                let array_type = self.convert_type(element_type).array_type(elements.len() as u32);
                Self::const_array_of(array_type, &values).into()
            },
            ConstantValue::Bytes(bytes) => {
                let byte_values = mapvec(bytes, |b| self.llvm.i8_type().const_int(*b as u64, false));
                let array = self.llvm.i8_type().const_array(&byte_values);
                self.private_constant(&array, "__bytes").as_pointer_value().into()
            },
            ConstantValue::Definition(id) => self
                .codegen_value_for(*id)
                .into_basic_value()
                .expect("a stored global is lowered with lower_constant_image"),
            ConstantValue::Extern { name, typ } => self.extern_value(name, typ),
            ConstantValue::Shared { value, typ, cell } => {
                // No malloc in a constant initializer, so back the value with a global instead.
                // Every module referencing the cell builds this backing under the same name, so
                // the linker merges them into one value.
                let name = format!("{}_shared_{}", cell.global, cell.index);
                if let Some(backing) = self.module.get_global(&name) {
                    return backing.as_pointer_value().into();
                }
                let init_value = self.lower_constant_image(value, typ);
                let backing = self.module.add_global(init_value.get_type(), None, &name);
                backing.set_alignment(self.program.types.layout(typ, self.ptr_size()).1);
                backing.set_linkage(Linkage::WeakAny);
                backing.set_initializer(&init_value);
                backing.as_pointer_value().into()
            },
            ConstantValue::Zeroed { typ } => self.convert_type(typ).const_zero(),
            ConstantValue::IntToPtr { bits, typ } => {
                let pointer_type = self.convert_type(typ).into_pointer_type();
                self.pointer_sized_int.const_int(*bits, false).const_to_pointer(pointer_type).into()
            },
            ConstantValue::PtrToInt { pointer, kind } => {
                let pointer = self.lower_constant(pointer).into_pointer_value();
                pointer.const_to_int(self.convert_integer_kind(*kind)).into()
            },
            ConstantValue::Reinterpret { .. } => {
                unreachable!("a global holding a Reinterpret is lowered with lower_constant_image")
            },
        }
    }

    fn codegen_function(&mut self, function: &mir::Definition, id: mir::DefinitionId) {
        if function.is_global() {
            self.codegen_global(function, id);
            return;
        }

        let is_ante_main = self.main_id == Some(id);
        let function_value = match self.definitions.get(&id) {
            Some(CodegenValue::Function(fv)) => *fv,
            Some(CodegenValue::Literal(_) | CodegenValue::Stored { .. }) => panic!(
                "codegen_function: definition {id} was already codegen'd as a literal global, but its body is a function"
            ),
            None => {
                let function_type = self.convert_function_type(&function.typ).unwrap();
                let function_value = self.module.add_function(&self.function_name(id), function_type, None);
                self.definitions.insert(id, CodegenValue::Function(function_value));
                function_value
            },
        };

        if is_ante_main {
            self.ante_main = Some(function_value);
        }

        self.current_function = Some(id);
        self.current_function_value = Some(function_value);

        for (i, parameter) in function.parameters.iter().enumerate() {
            self.values.insert(*parameter, function_value.get_nth_param(i as u32).unwrap());
        }
        self.codegen_body(function, function_value);

        self.values.clear();
        self.conts.clear();
        self.phis.clear();
    }

    /// Each local continuation is a block whose parameters are phis, and a jump to it adds its
    /// arguments to them
    fn codegen_body(&mut self, function: &mir::Definition, function_value: FunctionValue<'ctx>) {
        let entry = self.llvm.append_basic_block(function_value, "");
        let mut pending = vec![(function.body, entry)];
        while let Some((mut expr, block)) = pending.pop() {
            self.builder.position_at_end(block);
            loop {
                match &function.exprs[expr] {
                    Expr::Let { var, value, rest } => {
                        if let Some(value) = self.codegen_prim(function, *var, value) {
                            self.values.insert(*var, value);
                        }
                        expr = *rest;
                    },
                    Expr::Call { result, callee, arguments, unwind, rest, .. } => {
                        assert!(unwind.is_none(), "unwinding is lowered before codegen");
                        let Callee::Function(callee) = callee else {
                            unreachable!("closure calls and handlers are lowered before codegen")
                        };
                        // A function value is an opaque pointer, so the call's own types give its signature
                        let result_type = &function.vars[*result].typ;
                        let callee_value = self.lookup_value(callee).into_pointer_value();
                        let argument_values = mapvec(arguments, |arg| self.lookup_value(arg));
                        let parameters = mapvec(&argument_values, |argument| argument.get_type().into());
                        let typ = self.function_type(result_type, &parameters);
                        let argument_values = mapvec(argument_values, |argument| argument.into());
                        let call = self.builder.build_indirect_call(typ, callee_value, &argument_values, "").unwrap();
                        if *result_type != mir::Type::UNIT {
                            self.values.insert(*result, call.try_as_basic_value().unwrap_basic());
                        }
                        expr = *rest;
                    },
                    Expr::LetCont { conts, rest } => {
                        let current = self.builder.get_insert_block().unwrap();
                        for cont in conts {
                            let data = &function.conts[*cont];
                            let block = self.llvm.append_basic_block(function_value, "");
                            self.builder.position_at_end(block);
                            for parameter in &data.parameters {
                                let typ = self.convert_type(&function.vars[*parameter].typ);
                                let phi = self.builder.build_phi(typ, "").unwrap();
                                self.values.insert(*parameter, phi.as_basic_value());
                                self.phis.insert(*parameter, phi);
                            }
                            self.conts.insert(*cont, block);
                            pending.push((data.body.expect("a local continuation has a body"), block));
                        }
                        self.builder.position_at_end(current);
                        expr = *rest;
                    },
                    Expr::Jump { cont, arguments } if *cont == ContId::RETURN => {
                        let value = arguments.first().map(|argument| self.lookup_value(argument));
                        self.builder.build_return(value.as_ref().map(|value| value as &dyn BasicValue)).unwrap();
                        break;
                    },
                    Expr::Jump { cont, arguments } => {
                        let target = self.conts[cont];
                        for (parameter, argument) in function.conts[*cont].parameters.iter().zip(arguments) {
                            // Looking up a value can emit a load, so the current block is only
                            // known afterward
                            let argument = self.lookup_value(argument);
                            let current = self.builder.get_insert_block().unwrap();
                            self.phis[parameter].add_incoming(&[(&argument, current)]);
                        }
                        self.builder.build_unconditional_branch(target).unwrap();
                        break;
                    },
                    Expr::If { condition, then, else_ } => {
                        let condition = self.lookup_value(condition).into_int_value();
                        let then = self.branch_target(function, function_value, *then, &mut pending);
                        let else_ = self.branch_target(function, function_value, *else_, &mut pending);
                        self.builder.build_conditional_branch(condition, then, else_).unwrap();
                        break;
                    },
                    Expr::Switch { value, cases, default } => {
                        let value = self.lookup_value(value).into_int_value();
                        let cases = mapvec(cases, |(case, body)| {
                            let block = self.branch_target(function, function_value, *body, &mut pending);
                            (truncated_constant(value.get_type(), *case), block)
                        });
                        let default = self.branch_target(function, function_value, *default, &mut pending);
                        self.builder.build_switch(value, default, &cases).unwrap();
                        break;
                    },
                    Expr::Unreachable => {
                        self.builder.build_unreachable().unwrap();
                        break;
                    },
                    Expr::Handle { .. } => unreachable!("handlers are lowered before codegen"),
                }
            }
        }
    }

    /// The block a branch running the given expression goes to. A jump passing no arguments
    /// needs no block of its own.
    fn branch_target(
        &mut self, function: &mir::Definition, function_value: FunctionValue<'ctx>, expr: ExprId,
        pending: &mut Vec<(ExprId, BasicBlock<'ctx>)>,
    ) -> BasicBlock<'ctx> {
        if let Expr::Jump { cont, arguments } = &function.exprs[expr]
            && arguments.is_empty()
            && let Some(block) = self.conts.get(cont)
        {
            return *block;
        }
        let block = self.llvm.append_basic_block(function_value, "");
        pending.push((expr, block));
        block
    }

    /// Emit a `main (argc, argv): I32` wrapper around the source `main` that
    /// stashes the OS-supplied argc/argv into module-level globals (so
    /// `Std.Env.args` can read them later via the accessor functions defined
    /// below) and then calls the user's main, returning 0.
    fn codegen_main_wrapper(&mut self) {
        let Some(ante_main) = self.ante_main else { return };

        let i32_type = self.llvm.i32_type();
        let ptr_type = self.llvm.ptr_type(AddressSpace::default());

        // Module-local globals holding argc/argv for the lifetime of the process.
        let argc_global = self.module.add_global(i32_type, None, "ante_argc");
        argc_global.set_initializer(&i32_type.const_zero());
        argc_global.set_linkage(Linkage::Private);

        let argv_global = self.module.add_global(ptr_type, None, "ante_argv");
        argv_global.set_initializer(&ptr_type.const_null());
        argv_global.set_linkage(Linkage::Private);

        // Accessors used by `Std.Env`. If the program imported `Env.args`,
        // codegen has already declared `ante_get_argc` / `ante_get_argv` as
        // externs. Their signature is `fn Unit -> X` with the unit parameter erased, which
        // gives `i32 ()` and `ptr ()`.
        // Reuse those declarations so the names line up; otherwise add fresh
        // declarations with the matching signature.
        let getc = self.function("ante_get_argc", i32_type.fn_type(&[], false));
        let bb = self.llvm.append_basic_block(getc, "");
        self.builder.position_at_end(bb);
        let v = self.builder.build_load(i32_type, argc_global.as_pointer_value(), "").unwrap();
        self.builder.build_return(Some(&v)).unwrap();

        let getv = self.function("ante_get_argv", ptr_type.fn_type(&[], false));
        let bb = self.llvm.append_basic_block(getv, "");
        self.builder.position_at_end(bb);
        let v = self.builder.build_load(ptr_type, argv_global.as_pointer_value(), "").unwrap();
        self.builder.build_return(Some(&v)).unwrap();

        // The C-callable main: (i32, i8**) -> i32.
        let wrapper_type = i32_type.fn_type(&[i32_type.into(), ptr_type.into()], false);
        let wrapper = self.module.add_function("main", wrapper_type, None);

        let entry = self.llvm.append_basic_block(wrapper, "");
        self.builder.position_at_end(entry);

        let argc = wrapper.get_nth_param(0).unwrap();
        let argv = wrapper.get_nth_param(1).unwrap();
        self.builder.build_store(argc_global.as_pointer_value(), argc).unwrap();
        self.builder.build_store(argv_global.as_pointer_value(), argv).unwrap();

        // Pass a zeroed value for each of `main`'s parameters
        let arguments = mapvec(ante_main.get_param_iter(), |parameter| parameter.get_type().const_zero().into());
        self.builder.build_direct_call(ante_main, &arguments, "").unwrap();
        self.builder.build_return(Some(&i32_type.const_int(0, false))).unwrap();
    }

    fn convert_type(&mut self, typ: &mir::Type) -> BasicTypeEnum<'ctx> {
        match typ.kind() {
            mir::TypeKind::Primitive(primitive_type) => self.convert_primitive_type(*primitive_type),
            mir::TypeKind::Tuple(fields) => {
                if let Some(converted) = self.converted_types.get(typ) {
                    return *converted;
                }
                let fields = mapvec(fields.iter(), |typ| self.convert_type(typ));
                let struct_type = BasicTypeEnum::StructType(self.llvm.struct_type(&fields, false));
                self.converted_types.insert(*typ, struct_type);
                struct_type
            },
            // After `lower_closures`, every Function type is a raw fn ptr; closures
            // are explicit Tuples handled by the `Tuple` arm above.
            mir::TypeKind::Function(_) => self.llvm.ptr_type(AddressSpace::default()).into(),
            mir::TypeKind::Union(_) => self.llvm.ptr_type(AddressSpace::default()).into(),
            mir::TypeKind::Array { length, element } => {
                let length = match length.kind() {
                    mir::TypeKind::U32(n) => *n,
                    other => panic!("LLVM codegen: Array with non-constant length {other}"),
                };
                if let Some(converted) = self.converted_types.get(typ) {
                    return *converted;
                }
                let array_type = self.convert_type(element).array_type(length).into();
                self.converted_types.insert(*typ, array_type);
                array_type
            },
            mir::TypeKind::U32(_) => self.llvm.struct_type(&[], false).into(),
            mir::TypeKind::Generic(_) => self.llvm.ptr_type(AddressSpace::default()).into(),
            mir::TypeKind::Evidence(_) => unreachable!("evidence is lowered before codegen"),
            mir::TypeKind::Named(named) => self.named_struct_type(named.id, &named.name, typ).into(),
            mir::TypeKind::Apply(..) => unreachable!("type constructors are applied before codegen"),
        }
    }

    /// The struct type of a named type. It is declared before its body is converted, which may
    /// refer back to it.
    fn named_struct_type(&mut self, id: mir::TypeId, name: &str, typ: &mir::Type) -> StructType<'ctx> {
        if let Some(struct_type) = self.named_types.get(&id) {
            return *struct_type;
        }
        let struct_type = self.llvm.opaque_struct_type(name);
        self.named_types.insert(id, struct_type);
        let fields = mapvec(self.program.types.fields(typ), |field| self.convert_type(&field));
        struct_type.set_body(&fields, false);
        struct_type
    }

    fn convert_primitive_type(&self, primitive_type: PrimitiveType) -> BasicTypeEnum<'ctx> {
        match primitive_type {
            PrimitiveType::Unit => unreachable!("unit values are erased before codegen"),
            PrimitiveType::Bool => self.llvm.bool_type().into(),
            PrimitiveType::Pointer => self.llvm.ptr_type(AddressSpace::default()).into(),
            PrimitiveType::Char => self.llvm.i8_type().into(),
            PrimitiveType::Int(kind) => self.convert_integer_kind(kind).into(),
            PrimitiveType::Float(FloatKind::F32) => self.llvm.f32_type().into(),
            PrimitiveType::Float(FloatKind::F64) => self.llvm.f64_type().into(),
            PrimitiveType::NoClosureEnv | PrimitiveType::ResumeEnv => {
                unreachable!("Cannot convert `{primitive_type}`")
            },
        }
    }

    fn convert_integer_kind(&self, kind: IntegerKind) -> IntType<'ctx> {
        match kind {
            IntegerKind::I8 | IntegerKind::U8 => self.llvm.i8_type(),
            IntegerKind::I16 | IntegerKind::U16 => self.llvm.i16_type(),
            IntegerKind::I32 | IntegerKind::U32 => self.llvm.i32_type(),
            IntegerKind::I64 | IntegerKind::U64 => self.llvm.i64_type(),
            IntegerKind::Isz | IntegerKind::Usz => self.pointer_sized_int,
        }
    }

    /// Convert a type into a function type, returns None if the given type is not a function.
    /// When passed to [Self::convert_type], function types are translated to pointers by default,
    /// necessitating this function when an actual function type is required.
    fn convert_function_type(&mut self, typ: &mir::Type) -> Option<inkwell::types::FunctionType<'ctx>> {
        let mir::TypeKind::Function(function_type) = typ.kind() else {
            return None;
        };

        let parameters = mapvec(&function_type.parameters, |parameter| self.convert_type(parameter).into());
        Some(self.function_type(&function_type.return_type, &parameters))
    }

    /// The type of a function returning the given type, which is void if it returns nothing
    fn function_type(
        &mut self, return_type: &mir::Type, parameters: &[BasicMetadataTypeEnum<'ctx>],
    ) -> inkwell::types::FunctionType<'ctx> {
        if *return_type == mir::Type::UNIT {
            self.llvm.void_type().fn_type(parameters, false)
        } else {
            self.convert_type(return_type).fn_type(parameters, false)
        }
    }

    /// Returns the name of the given [DefinitionId].
    /// As long as the [DefinitionId] is referenced in `self.program`, this should never panic.
    fn get_name(&self, id: DefinitionId) -> &'ctx str {
        self.program.definitions[&id].name.as_ref()
    }

    fn function_name(&self, id: DefinitionId) -> String {
        // See [Self::codegen_main_wrapper]
        if self.main_id == Some(id) { format!("main_{id}%") } else { format!("{}_{id}", self.get_name(id)) }
    }

    /// Resolve a [DefinitionId] to its [CodegenValue], codegen-ing the definition on demand
    /// when this is the first reference to it (e.g. a forward reference from another function,
    /// or a global referenced inside another global initializer).
    fn codegen_value_for(&mut self, id: DefinitionId) -> CodegenValue<'ctx> {
        if let Some(existing) = self.definitions.get(&id) {
            return *existing;
        }

        let program = self.program;
        let def = program.definitions.get(&id).expect("codegen_value_for: definition not found");
        if def.is_global() {
            self.codegen_global(def, id);
        } else {
            // Forward-declare the function with the mangled name `codegen_function`
            // to avoid colliding with C extern names.
            let fn_type = self
                .convert_function_type(&def.typ)
                .expect("codegen_value_for: non-global definition must have a function type");
            let fv = self.module.add_function(&self.function_name(id), fn_type, None);
            self.definitions.insert(id, CodegenValue::Function(fv));
        }
        self.definitions[&id]
    }

    fn lookup_value(&mut self, value: &mir::Value) -> BasicValueEnum<'ctx> {
        match value {
            mir::Value::Unit => unreachable!("unit values are erased before codegen"),
            mir::Value::Bool(value) => self.llvm.bool_type().const_int(*value as u64, false).into(),
            mir::Value::Char(value) => truncated_constant(self.llvm.i8_type(), *value as u64).into(),
            mir::Value::Integer(constant) => {
                let kind = constant.kind();
                let typ = self.convert_integer_kind(kind);
                typ.const_int(constant.as_u64(), kind.is_signed()).into()
            },
            mir::Value::Float(FloatConstant::F32(value)) => self.llvm.f32_type().const_float(value.0).into(),
            mir::Value::Float(FloatConstant::F64(value)) => self.llvm.f64_type().const_float(value.0).into(),
            mir::Value::Var(var) => {
                *self.values.get(var).unwrap_or_else(|| panic!("llvm codegen: {var:?} is used before it is bound"))
            },
            mir::Value::Definition(id) => self.definition_value(*id),
        }
    }

    /// A module-local constant holding `value`, whose address is not significant
    fn private_constant(&self, value: &dyn BasicValue<'ctx>, name: &str) -> GlobalValue<'ctx> {
        let value = value.as_basic_value_enum();
        let global = self.module.add_global(value.get_type(), None, name);
        global.set_initializer(&value);
        global.set_constant(true);
        global.set_linkage(Linkage::Private);
        global.set_unnamed_addr(true);
        global
    }

    /// A function copying a runtime number of bytes, which handles the common small sizes itself
    /// rather than calling `memmove`. This is primarily used to speed up compilation of code
    /// lowered via existentialization.
    /// TODO: Refactor, clean up
    fn copy_function(&mut self, size_type: inkwell::types::IntType<'ctx>) -> FunctionValue<'ctx> {
        if let Some(function) = self.copy_function {
            return function;
        }
        let ptr_type = self.llvm.ptr_type(AddressSpace::default());
        let fn_type = ptr_type.fn_type(&[ptr_type.into(), ptr_type.into(), size_type.into()], false);
        let function = self.module.add_function("ante_copy", fn_type, Some(Linkage::Private));
        self.copy_function = Some(function);

        let caller_block = self.builder.get_insert_block();
        let destination = function.get_nth_param(0).unwrap().into_pointer_value();
        let source = function.get_nth_param(1).unwrap().into_pointer_value();
        let size = function.get_nth_param(2).unwrap().into_int_value();
        let entry = self.llvm.append_basic_block(function, "");
        self.builder.position_at_end(entry);

        // Every load comes before any store, so overlapping copies work
        let (i8_type, i64_type) = (self.llvm.i8_type(), self.llvm.i64_type());
        let byte_at = |base, offset| unsafe {
            self.builder.build_in_bounds_gep(i8_type, base, &[i64_type.const_int(offset, false)], "").unwrap()
        };
        for bytes in [8u64, 16, 24, 4, 1, 2] {
            let width = bytes.min(8);
            let word_type = self.llvm.custom_width_int_type(std::num::NonZero::new(width as u32 * 8).unwrap()).unwrap();
            let words = mapvec((0..bytes).step_by(width as usize), |offset| (word_type, offset));
            let matched = self.llvm.append_basic_block(function, "");
            let next = self.llvm.append_basic_block(function, "");
            let expected = size_type.const_int(bytes, false);
            let equal = self.builder.build_int_compare(inkwell::IntPredicate::EQ, size, expected, "").unwrap();
            self.builder.build_conditional_branch(equal, matched, next).unwrap();

            self.builder.position_at_end(matched);
            let loaded = mapvec(&words, |(typ, offset)| {
                let load = self.builder.build_load(*typ, byte_at(source, *offset), "").unwrap();
                load.as_instruction_value().unwrap().set_alignment(1).unwrap();
                load
            });
            for ((_, offset), value) in words.iter().zip(loaded) {
                self.builder.build_store(byte_at(destination, *offset), value).unwrap().set_alignment(1).unwrap();
            }
            self.builder.build_return(Some(&destination)).unwrap();
            self.builder.position_at_end(next);
        }

        // LLVM's FastISel handles a plain call but not the intrinsic with a runtime size
        let memmove = self.function("memmove", fn_type);
        let arguments = [destination.into(), source.into(), size.into()];
        let function_pointer = memmove.as_global_value().as_pointer_value();
        self.builder.build_indirect_call(fn_type, function_pointer, &arguments, "").unwrap();
        self.builder.build_return(Some(&destination)).unwrap();

        if let Some(block) = caller_block {
            self.builder.position_at_end(block);
        }
        function
    }

    /// if `offset` is `index * size` for a constant 32-bit or less `size`, return index and size
    fn scaled_index(offset: IntValue<'ctx>) -> Option<(IntValue<'ctx>, u32)> {
        let multiply = offset.as_instruction().filter(|i| i.get_opcode() == InstructionOpcode::Mul)?;
        let operand = |i| Some(multiply.get_operand(i)?.value()?.into_int_value());
        let (a, b) = (operand(0)?, operand(1)?);
        let (index, size) = if b.is_const() { (a, b) } else { (b, a) };
        let size = u32::try_from(size.get_zero_extended_constant()?).ok()?;
        (size > 1).then_some((index, size))
    }

    fn enum_attribute(&self, name: &str) -> Attribute {
        self.llvm.create_enum_attribute(Attribute::get_named_enum_kind_id(name), 0)
    }

    /// The value of a primitive, or None for one with no result such as a store
    fn codegen_prim(&mut self, function: &mir::Definition, var: Var, prim: &Prim) -> Option<BasicValueEnum<'ctx>> {
        let result_type = &function.vars[var].typ;
        Some(match prim {
            Prim::Binary(op, a, b) => self.codegen_binary(function, result_type, *op, a, b),
            Prim::Unary(op, value) => self.codegen_unary(result_type, *op, value),
            Prim::LookupEvidence { .. } | Prim::RestEvidence { .. } | Prim::MakeEvidence(_) => {
                unreachable!("evidence remaining in LLVM codegen")
            },
            Prim::PackClosure { .. } | Prim::ClosureEnvironment(_) => {
                unreachable!("closure remaining in LLVM codegen")
            },
            Prim::ReifyResume => {
                unreachable!("handler remaining in LLVM codegen")
            },
            Prim::Undefined => Self::undef_value(self.convert_type(result_type)),
            // LLVM's fast instruction selection, which unoptimized builds rely on, gives up on
            // a reference to a thread-local variable. The runtime's accessor is inlined when optimizing.
            Prim::UnwindMarker => {
                let pointer = self.convert_type(result_type);
                let accessor = self.function("ante_abort_marker", pointer.fn_type(&[], false));
                self.builder.build_direct_call(accessor, &[], "").unwrap().try_as_basic_value().unwrap_basic()
            },
            Prim::IndexTuple { tuple, index } => {
                let tuple = self.lookup_value(tuple).into_struct_value();
                self.builder.build_extract_value(tuple, *index, "").unwrap()
            },
            Prim::MakeBytes(bytes) => {
                let bytes_data = self.llvm.const_string(bytes, false);
                // Llvm doesn't rename across modules so we mangle this with the current function id.
                let name = format!("{}_bytes", self.current_function.unwrap());
                let global = self.module.add_global(bytes_data.get_type(), None, &name);
                global.set_initializer(&bytes_data);
                global.as_pointer_value().into()
            },
            Prim::MakeTuple(fields) => self.make_tuple(fields, result_type),
            Prim::MakeArray(elements) => {
                let result_type = self.convert_type(result_type).into_array_type();
                self.make_array(result_type, elements)
            },
            Prim::StackAlloc { value, .. } => {
                let value = self.lookup_value(value);
                let alloca = self.entry_alloca(value.get_type());
                self.builder.build_store(alloca, value).unwrap();
                alloca.into()
            },
            Prim::StackAllocUninit(typ) => {
                let typ = self.convert_type(typ);
                self.entry_alloca(typ).into()
            },
            Prim::StackAllocBytes(size) => {
                let size = self.lookup_value(size).into_int_value();
                let alloca = self.builder.build_array_alloca(self.llvm.i8_type(), size, "").unwrap();
                alloca.as_instruction().unwrap().set_alignment(mir::MAX_ALIGNMENT).unwrap();
                alloca.into()
            },
            Prim::GlobalAddress(global) => match self.global_addresses.get(global) {
                Some(address) => (*address).into(),
                None => {
                    let address = match self.codegen_value_for(*global) {
                        CodegenValue::Stored { pointer, .. } => pointer,
                        _ => {
                            let value = self.definition_value(*global);
                            self.private_constant(&value, &format!("{global}_address")).as_pointer_value()
                        },
                    };
                    self.global_addresses.insert(*global, address);
                    address.into()
                },
            },
            Prim::MemCopy { destination, source, size } => {
                let destination = self.lookup_value(destination).into_pointer_value();
                let source = self.lookup_value(source).into_pointer_value();
                let size = self.lookup_value(size).into_int_value();
                if size.is_const() {
                    // This makes existentialized code a bit faster to compile
                    self.builder.build_memcpy(destination, 1, source, 1, size).unwrap();
                } else {
                    let copy = self.copy_function(size.get_type());
                    let arguments = [destination.into(), source.into(), size.into()];
                    self.builder.build_direct_call(copy, &arguments, "").unwrap();
                }
                return None;
            },
            Prim::PointerOffset { pointer, offset } => {
                let pointer = self.lookup_value(pointer).into_pointer_value();
                let offset = self.lookup_value(offset).into_int_value();
                let i8_type = self.llvm.i8_type();
                // Indexing by elements tells alias analysis the scaling cannot wrap
                if let Some((index, size)) = Self::scaled_index(offset) {
                    let element = i8_type.array_type(size);
                    return Some(unsafe { self.builder.build_in_bounds_gep(element, pointer, &[index], "") }.unwrap().into());
                }
                unsafe { self.builder.build_in_bounds_gep(i8_type, pointer, &[offset], "").unwrap().into() }
            },
            Prim::AllocShared(value) => {
                let value = self.lookup_value(value);
                let ptr = self.builder.build_malloc(value.get_type(), "").unwrap();
                self.builder.build_store(ptr, value).unwrap();
                ptr.into()
            },
            Prim::Instantiate(..) => unreachable!("Instantiate remaining in LLVM codegen"),
            Prim::Store { pointer, value } => {
                let pointer = self.lookup_value(pointer).into_pointer_value();
                let value = self.lookup_value(value);
                self.builder.build_store(pointer, value).unwrap();
                return None;
            },
            Prim::GetFieldPtr { struct_ptr, struct_type, index } => {
                let struct_ptr = self.lookup_value(struct_ptr).into_pointer_value();
                let struct_llvm_type = self.convert_type(struct_type).into_struct_type();
                self.builder.build_struct_gep(struct_llvm_type, struct_ptr, *index, "").unwrap().into()
            },
            Prim::DropOf(_) => unreachable!("DropOf remaining in LLVM codegen"),
            Prim::SizeOf(_) | Prim::ArrayLen(_) => unreachable!("sizes are constants once generics are removed"),
            Prim::AtomicLoad { pointer, ordering } => {
                let ptr = self.lookup_value(pointer).into_pointer_value();
                let typ = self.convert_type(result_type);
                let load = self.builder.build_load(typ, ptr, "").unwrap();
                let instruction = load.as_instruction_value().expect("a load is always an instruction");
                instruction
                    .set_atomic_ordering(to_llvm_ordering(*ordering))
                    .expect("Invalid ordering for an atomic load");
                load
            },
            Prim::AtomicStore { pointer, value, ordering } => {
                let ptr = self.lookup_value(pointer).into_pointer_value();
                let value = self.lookup_value(value);
                let store = self.builder.build_store(ptr, value).unwrap();
                store.set_atomic_ordering(to_llvm_ordering(*ordering)).expect("Invalid ordering for an atomic store");
                return None;
            },
            Prim::AtomicRmw { op, pointer, value, ordering } => {
                let ptr = self.lookup_value(pointer).into_pointer_value();
                let value = self.lookup_value(value).into_int_value();
                self.builder
                    .build_atomicrmw(to_llvm_rmw(*op), ptr, value, to_llvm_ordering(*ordering))
                    .unwrap()
                    .as_basic_value_enum()
            },
            Prim::AtomicCmpxchg { pointer, expected, desired, success, failure } => {
                let ptr = self.lookup_value(pointer).into_pointer_value();
                let expected = self.lookup_value(expected).into_int_value();
                let desired = self.lookup_value(desired).into_int_value();
                let result = self
                    .builder
                    .build_cmpxchg(ptr, expected, desired, to_llvm_ordering(*success), to_llvm_ordering(*failure))
                    .unwrap();
                // cmpxchg yields `{ old_value, success_flag }`; return the previous value.
                self.builder.build_extract_value(result, 0, "").unwrap()
            },
            Prim::Extern(name) => self.extern_value(name, result_type),
        })
    }

    fn codegen_binary(
        &mut self, function: &mir::Definition, result_type: &mir::Type, op: BinaryOp, a: &mir::Value, b: &mir::Value,
    ) -> BasicValueEnum<'ctx> {
        use BinaryOp::*;
        match OverflowingIntOp::of(op) {
            Some((operation, true)) => return self.trapping_int_op(function, a, b, operation),
            Some((operation, false)) => return self.overflowing_int_op(function, a, b, operation),
            None => (),
        }
        let (a, b) = (self.lookup_value(a), self.lookup_value(b));
        let builder = &self.builder;
        if matches!(op, AddFloat | SubFloat | MulFloat | DivFloat | ModFloat | LessFloat | EqFloat) {
            let (a, b) = (a.into_float_value(), b.into_float_value());
            return match op {
                AddFloat => builder.build_float_add(a, b, "").unwrap().into(),
                SubFloat => builder.build_float_sub(a, b, "").unwrap().into(),
                MulFloat => builder.build_float_mul(a, b, "").unwrap().into(),
                DivFloat => builder.build_float_div(a, b, "").unwrap().into(),
                ModFloat => builder.build_float_rem(a, b, "").unwrap().into(),
                LessFloat => builder.build_float_compare(FloatPredicate::OLT, a, b, "").unwrap().into(),
                EqFloat => builder.build_float_compare(FloatPredicate::OEQ, a, b, "").unwrap().into(),
                _ => unreachable!(),
            };
        }
        if let (EqInt, BasicValueEnum::PointerValue(a)) = (op, a) {
            return builder.build_int_compare(IntPredicate::EQ, a, b.into_pointer_value(), "").unwrap().into();
        }
        let (a, b) = (a.into_int_value(), b.into_int_value());
        if op == ModSigned {
            // srem truncates, so adjust a nonzero remainder to take the sign of the divisor for floored modulo
            let remainder = builder.build_int_signed_rem(a, b, "").unwrap();
            let zero = remainder.get_type().const_zero();
            let nonzero = builder.build_int_compare(IntPredicate::NE, remainder, zero, "").unwrap();
            let sign_bits = builder.build_xor(remainder, b, "").unwrap();
            let signs_differ = builder.build_int_compare(IntPredicate::SLT, sign_bits, zero, "").unwrap();
            let adjust = builder.build_and(nonzero, signs_differ, "").unwrap();
            let adjusted = builder.build_int_add(remainder, b, "").unwrap();
            return builder.build_select(adjust, adjusted, remainder, "").unwrap();
        }
        let result = match op {
            AddInt => builder.build_int_add(a, b, ""),
            SubInt => builder.build_int_sub(a, b, ""),
            MulInt => builder.build_int_mul(a, b, ""),
            DivSigned => builder.build_int_signed_div(a, b, ""),
            DivUnsigned => builder.build_int_unsigned_div(a, b, ""),
            ModUnsigned => builder.build_int_unsigned_rem(a, b, ""),
            LessSigned => builder.build_int_compare(IntPredicate::SLT, a, b, ""),
            LessUnsigned => builder.build_int_compare(IntPredicate::ULT, a, b, ""),
            EqInt => builder.build_int_compare(IntPredicate::EQ, a, b, ""),
            BitwiseAnd => builder.build_and(a, b, ""),
            BitwiseOr => builder.build_or(a, b, ""),
            BitwiseXor => builder.build_xor(a, b, ""),
            BitwiseShl => builder.build_left_shift(a, b, ""),
            BitwiseShr => builder.build_right_shift(a, b, result_type.is_signed_int(), ""),
            _ => unreachable!("handled above"),
        };
        result.unwrap().into()
    }

    fn codegen_unary(&mut self, result_type: &mir::Type, op: UnaryOp, value: &mir::Value) -> BasicValueEnum<'ctx> {
        if op == UnaryOp::Transmute {
            return self.transmute(value, result_type);
        }
        let value = self.lookup_value(value);
        let typ = self.convert_type(result_type);
        let builder = &self.builder;
        match op {
            UnaryOp::BitwiseNot => builder.build_not(value.into_int_value(), "").unwrap().into(),
            UnaryOp::SignExtend => {
                builder.build_int_s_extend(value.into_int_value(), typ.into_int_type(), "").unwrap().into()
            },
            UnaryOp::ZeroExtend => {
                builder.build_int_z_extend(value.into_int_value(), typ.into_int_type(), "").unwrap().into()
            },
            UnaryOp::SignedToFloat => {
                builder.build_signed_int_to_float(value.into_int_value(), typ.into_float_type(), "").unwrap().into()
            },
            UnaryOp::UnsignedToFloat => {
                builder.build_unsigned_int_to_float(value.into_int_value(), typ.into_float_type(), "").unwrap().into()
            },
            UnaryOp::FloatToSigned => {
                builder.build_float_to_signed_int(value.into_float_value(), typ.into_int_type(), "").unwrap().into()
            },
            UnaryOp::FloatToUnsigned => {
                builder.build_float_to_unsigned_int(value.into_float_value(), typ.into_int_type(), "").unwrap().into()
            },
            UnaryOp::FloatPromote | UnaryOp::FloatDemote => {
                builder.build_float_cast(value.into_float_value(), typ.into_float_type(), "").unwrap().into()
            },
            UnaryOp::Truncate => {
                builder.build_int_truncate(value.into_int_value(), typ.into_int_type(), "").unwrap().into()
            },
            UnaryOp::Deref => builder.build_load(typ, value.into_pointer_value(), "").unwrap(),
            UnaryOp::Transmute => unreachable!("handled above"),
        }
    }

    fn overflowing_int_op(
        &mut self, function: &mir::Definition, a: &mir::Value, b: &mir::Value, op: OverflowingIntOp,
    ) -> BasicValueEnum<'ctx> {
        let a_type = self.program.type_of(function, a);
        let signedness = match a_type.kind() {
            mir::TypeKind::Primitive(PrimitiveType::Int(kind)) if kind.is_signed() => "s",
            mir::TypeKind::Primitive(PrimitiveType::Int(_)) => "u",
            other => panic!("overflowing_int_op expected integer operand, got {other}"),
        };

        let a = self.lookup_value(a).into_int_value();
        let b = self.lookup_value(b).into_int_value();
        let int_type = a.get_type();
        let overflow_type = self.llvm.struct_type(&[int_type.into(), self.llvm.bool_type().into()], false);
        let fn_type = overflow_type.fn_type(&[int_type.into(), int_type.into()], false);
        let intrinsic_name =
            format!("llvm.{signedness}{}.with.overflow.i{}", op.llvm_name_part(), int_type.get_bit_width());
        let intrinsic = self.function(&intrinsic_name, fn_type);

        self.builder.build_call(intrinsic, &[a.into(), b.into()], "").unwrap().try_as_basic_value().basic().unwrap()
    }

    fn trapping_int_op(
        &mut self, function: &mir::Definition, a: &mir::Value, b: &mir::Value, op: OverflowingIntOp,
    ) -> BasicValueEnum<'ctx> {
        let pair = self.overflowing_int_op(function, a, b, op).into_struct_value();
        let result = self.builder.build_extract_value(pair, 0, "").unwrap();
        let overflowed = self.builder.build_extract_value(pair, 1, "").unwrap().into_int_value();

        let current_function = self.current_function_value.unwrap();
        let trap_block = self.llvm.append_basic_block(current_function, "overflow");
        let continue_block = self.llvm.append_basic_block(current_function, "");
        self.builder.build_conditional_branch(overflowed, trap_block, continue_block).unwrap();

        self.builder.position_at_end(trap_block);
        let trap = self.overflow_trap_function();
        self.builder.build_call(trap, &[], "").unwrap();
        self.builder.build_unreachable().unwrap();

        self.builder.position_at_end(continue_block);
        result
    }

    /// A function printing an overflow error and exiting. Defined privately in each module so
    /// parallel debug partitions don't clash.
    fn overflow_trap_function(&self) -> FunctionValue<'ctx> {
        const NAME: &str = "ante_integer_overflow";
        if let Some(function) = self.module.get_function(NAME) {
            return function;
        }
        let void = self.llvm.void_type();
        let i32_type = self.llvm.i32_type();
        let ptr_type = self.llvm.ptr_type(Default::default());

        let function = self.module.add_function(NAME, void.fn_type(&[], false), Some(Linkage::Private));
        function.add_attribute(AttributeLoc::Function, self.enum_attribute("noreturn"));
        function.add_attribute(AttributeLoc::Function, self.enum_attribute("cold"));
        function.add_attribute(AttributeLoc::Function, self.enum_attribute("noinline"));

        // Other modules may declare these with Ante's own signatures, so call through pointers
        let write_type = void.fn_type(&[ptr_type.into(), self.pointer_sized_int.into()], false);
        let write = self.declared_function("ante_write_stderr", write_type);
        let exit_type = void.fn_type(&[i32_type.into()], false);
        let exit = self.declared_function("exit", exit_type);

        let builder = self.llvm.create_builder();
        builder.position_at_end(self.llvm.append_basic_block(function, ""));
        let message = b"Integer overflow\n";
        let data = self.llvm.const_string(message, false);
        let global = self.module.add_global(data.get_type(), None, "ante_integer_overflow_message");
        global.set_linkage(Linkage::Private);
        global.set_constant(true);
        global.set_initializer(&data);

        let length = self.pointer_sized_int.const_int(message.len() as u64, false);
        let arguments = [global.as_pointer_value().into(), length.into()];
        builder.build_indirect_call(write_type, write, &arguments, "").unwrap();
        let status = i32_type.const_int(1, false).into();
        builder.build_indirect_call(exit_type, exit, &[status], "").unwrap();
        builder.build_unreachable().unwrap();
        function
    }

    /// The function with the given name, declaring it with the given type if this module hasn't yet
    fn function(&self, name: &str, typ: FunctionType<'ctx>) -> FunctionValue<'ctx> {
        self.module.get_function(name).unwrap_or_else(|| self.module.add_function(name, typ, None))
    }

    /// A pointer to the external function with the given name, declaring it if needed
    fn declared_function(&self, name: &str, typ: FunctionType<'ctx>) -> PointerValue<'ctx> {
        self.function(name, typ).as_global_value().as_pointer_value()
    }

    /// The address of the external function or global with the given name and type
    fn extern_value(&mut self, name: &str, typ: &mir::Type) -> BasicValueEnum<'ctx> {
        match self.convert_function_type(typ) {
            Some(fn_type) => self.declared_function(name, fn_type).into(),
            None => {
                let global = match self.module.get_global(name) {
                    Some(global) => global,
                    None => {
                        let typ = self.convert_type(typ);
                        self.module.add_global(typ, None, name)
                    },
                };
                global.as_pointer_value().into()
            },
        }
    }

    fn transmute(&mut self, value: &mir::Value, result_type: &mir::Type) -> BasicValueEnum<'ctx> {
        let result_type = self.convert_type(result_type);
        let value = self.lookup_value(value);
        // Another name for the same value
        if value.get_type() == result_type {
            return value;
        }
        // A cast is used where one does the job, since going through memory costs a stack slot
        // which the optimizer has to remove again and which stays in unoptimized builds
        let pointer_bits = self.pointer_sized_int.get_bit_width();
        let bits = |typ: BasicTypeEnum| match typ {
            BasicTypeEnum::IntType(int) => Some(int.get_bit_width()),
            BasicTypeEnum::FloatType(float) if float == self.llvm.f32_type() => Some(32),
            BasicTypeEnum::FloatType(float) if float == self.llvm.f64_type() => Some(64),
            _ => None,
        };
        let builder = &self.builder;
        match (value, result_type) {
            (BasicValueEnum::PointerValue(pointer), BasicTypeEnum::IntType(int))
                if int.get_bit_width() == pointer_bits =>
            {
                return builder.build_ptr_to_int(pointer, int, "").unwrap().into();
            },
            (BasicValueEnum::IntValue(int), BasicTypeEnum::PointerType(pointer))
                if int.get_type().get_bit_width() == pointer_bits =>
            {
                return builder.build_int_to_ptr(int, pointer, "").unwrap().into();
            },
            (BasicValueEnum::IntValue(_) | BasicValueEnum::FloatValue(_), _)
                if bits(result_type).is_some() && bits(value.get_type()) == bits(result_type) =>
            {
                return builder.build_bit_cast(value, result_type, "").unwrap();
            },
            _ => (),
        }
        // The slot fits the larger of the two types, so the load never reads past what was allocated
        let (from, data) = (value.get_type(), &self.target_data);
        let slot = if data.get_abi_size(&result_type) > data.get_abi_size(&from) { result_type } else { from };
        let alloca = self.entry_alloca(slot);
        let align = data.get_abi_alignment(&result_type).max(data.get_abi_alignment(&from));
        alloca.as_instruction().unwrap().set_alignment(align).unwrap();
        self.builder.build_store(alloca, value).unwrap();
        self.builder.build_load(result_type, alloca, "").unwrap()
    }

    /// An alloca in the entry block, since one elsewhere allocates more stack each time it runs
    fn entry_alloca(&self, typ: BasicTypeEnum<'ctx>) -> inkwell::values::PointerValue<'ctx> {
        let entry = self.current_function_value.unwrap().get_first_basic_block().unwrap();
        match entry.get_first_instruction() {
            Some(first) => self.alloca_builder.position_before(&first),
            None => self.alloca_builder.position_at_end(entry),
        }
        self.alloca_builder.build_alloca(typ, "").unwrap()
    }

    /// The tuple or named struct of the given type holding the given fields
    fn make_tuple(&mut self, fields: &[mir::Value], typ: &mir::Type) -> BasicValueEnum<'ctx> {
        let fields = mapvec(fields, |field| self.lookup_value(field));
        let const_fields =
            mapvec(&fields, |field| if field.is_const() { *field } else { Self::undef_value(field.get_type()) });
        let struct_type = self.convert_type(typ).into_struct_type();
        let seed = struct_type.const_named_struct(&const_fields).as_aggregate_value_enum();
        self.fill_aggregate(seed, fields)
    }

    /// Inserts each value which is not a constant into an aggregate already holding the constants
    fn fill_aggregate(
        &self, mut aggregate: inkwell::values::AggregateValueEnum<'ctx>, values: Vec<BasicValueEnum<'ctx>>,
    ) -> BasicValueEnum<'ctx> {
        for (i, value) in values.into_iter().enumerate() {
            if !value.is_const() {
                aggregate = self.builder.build_insert_value(aggregate, value, i as u32, "").unwrap();
            }
        }
        aggregate.as_basic_value_enum()
    }

    fn make_array(
        &mut self, array_type: inkwell::types::ArrayType<'ctx>, elements: &[mir::Value],
    ) -> BasicValueEnum<'ctx> {
        let element_type = array_type.get_element_type();
        let values = mapvec(elements, |e| self.lookup_value(e));
        let seed = mapvec(&values, |v| if v.is_const() { *v } else { Self::undef_value(element_type) });
        let seed = Self::const_array_of(array_type, &seed).as_aggregate_value_enum();
        self.fill_aggregate(seed, values)
    }

    /// Build an LLVM constant array of `array_type` with the given element values. Inkwell's
    /// `const_array` is type-specific, so we dispatch on the element type.
    fn const_array_of(
        array_type: inkwell::types::ArrayType<'ctx>, elements: &[BasicValueEnum<'ctx>],
    ) -> inkwell::values::ArrayValue<'ctx> {
        let element_type = array_type.get_element_type();
        match element_type {
            BasicTypeEnum::IntType(t) => {
                let vals: Vec<_> = elements.iter().map(|e| e.into_int_value()).collect();
                t.const_array(&vals)
            },
            BasicTypeEnum::FloatType(t) => {
                let vals: Vec<_> = elements.iter().map(|e| e.into_float_value()).collect();
                t.const_array(&vals)
            },
            BasicTypeEnum::PointerType(t) => {
                let vals: Vec<_> = elements.iter().map(|e| e.into_pointer_value()).collect();
                t.const_array(&vals)
            },
            BasicTypeEnum::StructType(t) => {
                let vals: Vec<_> = elements.iter().map(|e| e.into_struct_value()).collect();
                t.const_array(&vals)
            },
            BasicTypeEnum::ArrayType(t) => {
                let vals: Vec<_> = elements.iter().map(|e| e.into_array_value()).collect();
                t.const_array(&vals)
            },
            BasicTypeEnum::VectorType(t) => {
                let vals: Vec<_> = elements.iter().map(|e| e.into_vector_value()).collect();
                t.const_array(&vals)
            },
            BasicTypeEnum::ScalableVectorType(t) => {
                let vals: Vec<_> = elements.iter().map(|e| e.into_scalable_vector_value()).collect();
                t.const_array(&vals)
            },
        }
    }

    fn undef_value(typ: BasicTypeEnum<'ctx>) -> BasicValueEnum<'ctx> {
        match typ {
            BasicTypeEnum::ArrayType(array) => array.get_undef().into(),
            BasicTypeEnum::FloatType(float) => float.get_undef().into(),
            BasicTypeEnum::IntType(int) => int.get_undef().into(),
            BasicTypeEnum::PointerType(pointer) => pointer.get_undef().into(),
            BasicTypeEnum::StructType(tuple) => tuple.get_undef().into(),
            BasicTypeEnum::VectorType(vector) => vector.get_undef().into(),
            BasicTypeEnum::ScalableVectorType(vector) => vector.get_undef().into(),
        }
    }
}

/// The constant of the given type holding the low bits of the given integer. LLVM does not
/// truncate a constant itself. Bits beyond the type's width are kept, and what the constant
/// then compares equal to is undefined.
fn truncated_constant(typ: inkwell::types::IntType, bits: u64) -> inkwell::values::IntValue {
    let width = typ.get_bit_width();
    let mask = if width >= u64::BITS { u64::MAX } else { (1 << width) - 1 };
    typ.const_int(bits & mask, false)
}

fn to_llvm_ordering(ordering: mir::AtomicOrdering) -> inkwell::AtomicOrdering {
    use mir::AtomicOrdering as O;
    match ordering {
        O::Unordered => inkwell::AtomicOrdering::Unordered,
        O::Relaxed => inkwell::AtomicOrdering::Monotonic,
        O::Acquire => inkwell::AtomicOrdering::Acquire,
        O::Release => inkwell::AtomicOrdering::Release,
        O::AcqRel => inkwell::AtomicOrdering::AcquireRelease,
        O::SeqCst => inkwell::AtomicOrdering::SequentiallyConsistent,
    }
}

fn to_llvm_rmw(op: mir::AtomicRmwOp) -> inkwell::AtomicRMWBinOp {
    use mir::AtomicRmwOp as Op;
    match op {
        Op::Xchg => inkwell::AtomicRMWBinOp::Xchg,
        Op::Add => inkwell::AtomicRMWBinOp::Add,
        Op::Sub => inkwell::AtomicRMWBinOp::Sub,
        Op::And => inkwell::AtomicRMWBinOp::And,
        Op::Or => inkwell::AtomicRMWBinOp::Or,
        Op::Xor => inkwell::AtomicRMWBinOp::Xor,
    }
}
