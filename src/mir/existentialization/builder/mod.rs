//! This module contains [FunctionBuilder], which builds one existentialized function. Its
//! submodules each extend it with one concern:
//! - `arithmetic`: size arithmetic, folded when both sides are known
//! - `layout`: the layouts of dynamic types, computed from the type infos in scope
//! - `type_info`: type infos and ids of types, and the type info tables passed to callees
//! - `storage`: stack slots, loads, stores, and converting values to and from addresses
//! - `calls`: both calling conventions
//! - `drops`: the function value dropping a type, which a type info points to
//!
//! Layout arithmetic and stack slots only depend on the type infos, so they go in the prologue
//! at the start of the function. Each slot is then allocated once per call rather than once per
//! loop iteration.

use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    mir::{
        Callee, ContId, Definition, DefinitionId, DefinitionKind, Expr, ExprId, Prim, Type, Value, Var,
        edit::{self, Binding},
        existentialization::{Shared, convention::TypeInfoTable},
    },
    parser::cst::Name,
};

mod arithmetic;
mod calls;
mod drops;
mod layout;
mod storage;
mod type_info;

pub(super) use arithmetic::{Op, usz_value};
pub(super) use storage::Arg;

use layout::Layout;

pub(super) struct FunctionBuilder<'a> {
    pub(super) shared: &'a Shared<'a>,
    pub(super) function: Definition,

    /// The bindings of the run of straight-line code being built, in order
    pending: Vec<Binding>,

    /// Identifies the run being built. A value stored during one run may not have been stored
    /// when another runs.
    run: u32,
    runs: u32,

    prologue: Vec<Binding>,

    /// The generics in scope with a type info, in the order they are held by `table`
    needed: &'a [u32],

    /// The type info table this function reads, if it has one
    table: Option<ScopeTable<'a>>,

    /// Whether static aggregates stay SSA values, as a global's constant initializer needs
    ssa_aggregates: bool,

    cache: Caches,
}

/// A pointer to a type info table holding `needed` and the precomputed layouts of `keys`
struct ScopeTable<'a> {
    pointer: Value,

    /// The types whose precomputed layouts the table holds
    keys: &'a [Type],

    layout: TypeInfoTable,

    /// The index of each of `keys`
    key_indices: FxHashMap<Type, usize>,

    /// Each field of the table read so far
    reads: FxHashMap<usize, Value>,
}

/// Values computed once per function and reused
#[derive(Default)]
struct Caches {
    layouts: FxHashMap<Type, Layout>,

    /// The layout and field offsets of each tuple or function value
    tuples: FxHashMap<Type, (Layout, Arc<Vec<Op>>)>,

    /// Each type info, by whether it holds how to drop the type
    type_infos: FxHashMap<(Type, bool), Value>,

    /// The function value dropping each type which depends on a generic
    drops: FxHashMap<Type, Value>,

    type_ids: FxHashMap<Type, Op>,

    /// Each type info table passed to a callee
    metadata_arguments: FxHashMap<Vec<Op>, Value>,

    /// Values loaded from storage which is never written again, mapped to that storage
    addresses: FxHashMap<Value, Value>,

    /// Where each static value was spilled within each run, or within the prologue
    spills: FxHashMap<(Option<u32>, Value), Value>,

    /// The result of each arithmetic operation in the prologue, keyed by its operation and operands
    arithmetic: FxHashMap<(arithmetic::Operator, Value, Value), Value>,

    null: Option<Value>,
}

/// Where an instruction is emitted
#[derive(Debug, Clone, Copy)]
enum At {
    /// The end of the current run
    Run,
    /// The prologue, which runs once per call
    Prologue,
}

impl<'a> FunctionBuilder<'a> {
    pub(super) fn new(
        shared: &'a Shared<'a>, name: Name, id: DefinitionId, kind: DefinitionKind, typ: Type, needed: &'a [u32],
    ) -> Self {
        Self {
            shared,
            function: Definition::new(name, id, kind, 0, typ),
            pending: Vec::new(),
            run: 0,
            runs: 1,
            prologue: Vec::new(),
            needed,
            table: None,
            ssa_aggregates: false,
            cache: Caches::default(),
        }
    }

    /// Read type infos from the type info table `pointer` points to, which holds the precomputed
    /// layouts of `keys` too
    pub(super) fn set_metadata(&mut self, pointer: Value, keys: &'a [Type]) {
        let layout = self.shared.types.table(self.needed.len(), keys);
        let key_indices = keys.iter().enumerate().map(|(index, key)| (*key, index)).collect();
        self.table = Some(ScopeTable { pointer, keys, layout, key_indices, reads: Default::default() });
    }

    /// Keep static aggregates as SSA values, for a global's constant initializer
    pub(super) fn keep_aggregates_in_ssa(&mut self) {
        self.ssa_aggregates = true;
    }

    /// True if a value of this type needs to be behind a pointer
    pub(super) fn indirect(&self, typ: &Type) -> bool {
        self.shared.types.indirect(typ, self.ssa_aggregates)
    }

    pub(super) fn push_parameter(&mut self, typ: Type) -> Value {
        let parameter = self.function.new_var(typ);
        self.function.parameters.push(parameter);
        Value::Var(parameter)
    }

    /// Starts a run of straight-line code
    pub(super) fn start_run(&mut self) {
        self.run = self.runs;
        self.runs += 1;
    }

    /// Ends the current run with the given expression, returning the one which runs all of it
    pub(super) fn end_run(&mut self, end: Expr) -> ExprId {
        let end = self.function.push(end);
        let pending = std::mem::take(&mut self.pending);
        self.function.prepend(pending, end)
    }

    /// Finish a function whose only run returns the given result
    pub(super) fn finish_returning(mut self, result: Value) -> Definition {
        let body = self.end_run(Expr::Jump { cont: ContId::RETURN, arguments: vec![result] });
        self.finish(body)
    }

    /// Finish the function, placing the prologue before its body
    pub(super) fn finish(mut self, body: ExprId) -> Definition {
        assert!(self.pending.is_empty(), "the last run was never ended");
        self.remove_unused_prologue(body);
        let prologue = std::mem::take(&mut self.prologue);
        self.function.body = self.function.prepend(prologue, body);
        self.function
    }

    /// Layouts are computed eagerly, so drop the parts of them nothing ended up using
    fn remove_unused_prologue(&mut self, body: ExprId) {
        if self.prologue.is_empty() {
            return;
        }
        let mut used = FxHashSet::default();
        let mark = |value: &Value, used: &mut FxHashSet<Var>| {
            if let Value::Var(var) = value {
                used.insert(*var);
            }
        };
        for expr in self.function.exprs_within(body) {
            self.function.exprs[expr].for_each_value(|value| mark(value, &mut used));
        }
        let mut kept = Vec::with_capacity(self.prologue.len());
        for binding in std::mem::take(&mut self.prologue).into_iter().rev() {
            match &binding {
                Binding::Let(var, value) => {
                    let pure = !matches!(value, Prim::Store { .. } | Prim::MemCopy { .. });
                    if pure && !used.contains(var) {
                        continue;
                    }
                    value.for_each_value(|value| mark(value, &mut used));
                },
                // The only call is the one which keeps the drop of a type, see `drops`
                Binding::Call(var, callee, arguments, _) => {
                    if !used.contains(var) {
                        continue;
                    }
                    let (Callee::Function(function) | Callee::Closure(function)) = callee else {
                        unreachable!("effects are lowered before existentialization")
                    };
                    std::iter::once(function).chain(arguments).for_each(|value| mark(value, &mut used));
                },
            }
            kept.push(binding);
        }
        kept.reverse();
        self.prologue = kept;
    }

    /// Emit a primitive into the current run
    pub(super) fn emit(&mut self, value: Prim, typ: Type) -> Value {
        self.emit_at(At::Run, value, typ)
    }

    /// Emit a primitive into the prologue, which runs once per call
    pub(super) fn emit_prologue(&mut self, value: Prim, typ: Type) -> Value {
        self.emit_at(At::Prologue, value, typ)
    }

    fn emit_at(&mut self, at: At, value: Prim, typ: Type) -> Value {
        match at {
            At::Run => edit::bind(&mut self.function, &mut self.pending, typ, value),
            At::Prologue => edit::bind(&mut self.function, &mut self.prologue, typ, value),
        }
    }

    /// Emit a call into the current run
    pub(super) fn call(&mut self, function: Value, arguments: Vec<Value>, typ: Type) -> Value {
        edit::call(&mut self.function, &mut self.pending, typ, function, arguments)
    }

    /// Emit a call to malloc into the current run
    pub(super) fn malloc(&mut self, size: Value) -> Value {
        edit::malloc(&mut self.function, &mut self.pending, size)
    }
}
