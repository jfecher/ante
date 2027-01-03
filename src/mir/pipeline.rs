//! The passes run between type checking and code generation, in order
use inc_complete::DbGet;

use super::{Program, builder, cycles::Cycles};
use crate::{
    cli::GenericsStrategy,
    find_files::main_function,
    incremental::{
        AllDefinitions, DropImpl, GetCrateGraph, GetItem, GetItemRaw, GetTypeBody, OverflowChecks, Parse,
        TargetPointerSize, TypeCheck,
    },
    name_resolution::namespace::CrateId,
    parser::ids::TopLevelId,
    timings::time_subphase,
};

/// Builds the whole program and lowers its effects. Generics and unwinding are still to be
/// lowered.
pub fn build_optimized<Db>(compiler: &Db, show_time: bool) -> Program
where
    Db: DbGet<TypeCheck>
        + DbGet<GetItem>
        + DbGet<GetItemRaw>
        + DbGet<GetTypeBody>
        + DbGet<DropImpl>
        + DbGet<GetCrateGraph>
        + DbGet<AllDefinitions>
        + DbGet<Parse>
        + DbGet<OverflowChecks>
        + Sync,
{
    let mut program = time_subphase("build", show_time, || {
        // Most of a program is unused library code, so only what a local main refers to is built
        let crates = GetCrateGraph.get(compiler);
        let files = crates.get(&CrateId::LOCAL).into_iter().flat_map(|local| local.source_files().values());
        let mains: Vec<TopLevelId> =
            files.filter_map(|file| Some(main_function(compiler, *file)?.top_level_item)).collect();
        if mains.is_empty() {
            builder::build_program(compiler, collect_all_items(compiler), false)
        } else {
            builder::build_program(compiler, mains, true)
        }
    });
    program.add_resume_drop();
    program.lower_effects(show_time);
    program
}

/// Builds the whole program and lowers its effects and generics away with the given strategy,
/// after which it is ready for code generation
pub fn lower_generics<Db>(compiler: &Db, strategy: GenericsStrategy, show_time: bool) -> Program
where
    Db: DbGet<TypeCheck>
        + DbGet<GetItem>
        + DbGet<GetItemRaw>
        + DbGet<GetTypeBody>
        + DbGet<DropImpl>
        + DbGet<GetCrateGraph>
        + DbGet<AllDefinitions>
        + DbGet<Parse>
        + DbGet<TargetPointerSize>
        + DbGet<OverflowChecks>
        + Sync,
{
    let ptr_size = TargetPointerSize.get(compiler);
    let mut program = build_optimized(compiler, show_time);
    let pass = |program, label, f: &dyn Fn(Program) -> Program| time_subphase(label, show_time, || f(program));
    program = match strategy {
        GenericsStrategy::Mono => pass(program, "monomorphize", &Program::monomorphize),
        GenericsStrategy::Existential => pass(program, "specialize rows", &Program::specialize_rows),
    };
    program = pass(program, "lower unwinding", &Program::lower_unwinding);
    program = pass(program, "lower evidence", &Program::lower_evidence);
    program = pass(program, "runtime globals", &|program| program.lower_runtime_globals(strategy));
    match strategy {
        GenericsStrategy::Mono => {
            program = pass(program, "largest variants", &|program| program.select_largest_variants(ptr_size));
            program = pass(program, "lower closures", &Program::lower_closures);
        },
        GenericsStrategy::Existential => {
            program = pass(program, "existentialize", &|mut program| {
                let glue = program.add_drop_glue(super::Type::tuple(Vec::new()));
                program.resolve_drops(&glue);
                let mut program = program.existentialize(ptr_size, &glue);
                // Most of the glue is for types no type info drops
                // TODO: Only add glue for the types which are dropped
                program.remove_unreachable_definitions();
                program
            });
        },
    }
    program = pass(program, "erase zero-sized", &Program::erase_zero_sized);

    #[cfg(debug_assertions)]
    program.assert_valid(strategy == GenericsStrategy::Mono);

    program
}

/// Collect all items in the program.
/// This is discouraged since it limits parallelism but required for certain passes like
/// monomorphization which need access to the entire program.
pub fn collect_all_items<Db>(compiler: &Db) -> Vec<TopLevelId>
where
    Db: DbGet<GetCrateGraph> + DbGet<Parse>,
{
    let mut items = Vec::new();
    for crate_ in GetCrateGraph.get(compiler).values() {
        for file in crate_.source_files().values() {
            let parse = Parse(*file).get(compiler);
            items.extend(parse.cst.top_level_items.iter().map(|item| item.id));
        }
    }
    items
}

impl Program {
    /// Lowers every handle expression, so that only functions are left. Leaving a handle is
    /// still explicit unwinding. Needs the whole program at once.
    pub(crate) fn lower_effects(&mut self, show_time: bool) {
        let time = |label, f: &mut dyn FnMut()| time_subphase(label, show_time, f);
        self.remove_unreachable_definitions();

        // Inlining a function which may recurse would only expose another call to inline
        let cycles = Cycles::new(self);
        let recursive = self.definitions.keys().copied().filter(|id| cycles.is_recursive(*id)).collect();
        time("inline hof", &mut || self.inline_higher_order_functions(|a, b| cycles.same(a, b)));
        let cases = self.classify_cases();
        time("inline handlers", &mut || self.inline_local_handlers(&cases, &recursive));
        // Inlining leaves definitions nothing calls any more, with handle expressions of their own
        self.remove_unreachable_definitions();
        time("lower handlers", &mut || self.lower_handlers(&cases));
        // Before unwinding is lowered, so that a call which is inlined needs no check after it
        time("inline small", &mut || self.inline_small_functions());
        // What inlining left unused would otherwise be copied by every instance
        time("fold frame tests and compact", &mut || {
            self.for_each_definition_mut(|definition| {
                if definition.fold_frame_tests() {
                    definition.simplify();
                } else {
                    definition.remove_unused_bindings();
                }
                definition.compact_all();
            })
        });
    }

    /// Lowers the remaining explicit unwinding, adding resume copies of definitions which may suspend
    pub(crate) fn lower_unwinding(mut self) -> Program {
        use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};
        // An extern function never unwinds
        let unwinds = |(id, definition): (&_, &super::Definition)| {
            (!definition.takes_evidence() && !definition.is_extern_function()).then_some(*id)
        };
        let unwinds_without_evidence = self.definitions.iter().filter_map(unwinds).collect();
        let suspends = self.definitions.values().any(|definition| definition.name.as_str() == super::suspend::RUN);
        let types = suspends.then(|| (self.definition_types(), self.suspending()));
        let resumes: Vec<_> = self
            .definitions
            .par_iter_mut()
            .filter_map(|(_, definition)| definition.lower_unwind(&unwinds_without_evidence, types.as_ref()))
            .collect();
        for resume in resumes {
            self.definitions.insert(resume.id, resume);
        }
        self
    }
}
