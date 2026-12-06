//! A global whose value cannot be built at compile time is computed the first time it is used
//! and kept for every later use, so that it is computed once whichever way generics are compiled.
//!
//! Such a global becomes a function which returns the value held in a cell of static storage,
//! filling the cell first if it is empty. Each use of the global becomes a call of that function.
//!
//! Only a global without generics has a single value to keep. Monomorphization leaves no other
//! kind, but existentialization does, and computes a generic global again at each use.
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Callee, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, Prim, Program, Type, Value,
    edit::{Binding, bind, load_field, store_field, undefined},
    types::next_definition_id,
};
use crate::cli::GenericsStrategy;

/// The index of each field of a cell
const FILLED: u32 = 0;
const VALUE: u32 = 1;

/// Calls nested deeper than this are not looked through, so such a global is computed at runtime
const MAX_CALL_DEPTH: u32 = 16;

impl Program {
    pub(crate) fn lower_runtime_globals(mut self, strategy: GenericsStrategy) -> Program {
        // The constant evaluator code generation uses can call functions, but existentialization
        // decides what a global holds before then
        let folds_calls = strategy == GenericsStrategy::Mono;
        let mut runtime: Vec<DefinitionId> = self.runtime_globals(folds_calls).into_iter().collect();
        if runtime.is_empty() {
            return self;
        }
        runtime.sort_unstable_by_key(|id| id.0);

        let mut value_types = FxHashMap::default();
        for id in runtime {
            let global = self.definitions.get_mut(&id).unwrap();
            value_types.insert(id, global.typ);
            let cell_type = Type::tuple(vec![Type::BOOL, global.typ]);
            let cell = new_cell(global, cell_type);
            global.fill_cell_once(cell.id, cell_type);
            self.definitions.insert(cell.id, cell);
        }
        self.for_each_definition_mut(|definition| definition.call_runtime_globals(&value_types));
        self
    }

    /// Each global without generics which does more than build a constant, or which reads such
    /// a global
    fn runtime_globals(&self, folds_calls: bool) -> FxHashSet<DefinitionId> {
        let globals: Vec<&Definition> =
            self.definitions.values().filter(|global| global.is_global() && global.generic_count == 0).collect();
        let mut runtime = FxHashSet::default();
        while {
            let before = runtime.len();
            for global in &globals {
                if !runtime.contains(&global.id) && !self.is_constant(global, folds_calls, &runtime, 0) {
                    runtime.insert(global.id);
                }
            }
            runtime.len() != before
        } {}
        runtime
    }

    /// True if the body of the definition is a single run of bindings which each build a
    /// constant without reading a runtime global
    fn is_constant(
        &self, definition: &Definition, folds_calls: bool, runtime: &FxHashSet<DefinitionId>, depth: u32,
    ) -> bool {
        definition.reachable_exprs().into_iter().all(|expr| {
            let expr = &definition.exprs[expr];
            let mut reads_runtime = false;
            expr.for_each_value(|value| {
                reads_runtime |= matches!(value, Value::Definition(id) if runtime.contains(id));
            });
            if reads_runtime {
                return false;
            }
            match expr {
                Expr::Let { value, .. } => {
                    value.is_constant() || (folds_calls && matches!(value, Prim::IndexTuple { .. }))
                },
                Expr::Call { callee: Callee::Function(Value::Definition(callee)), .. } => {
                    let callee = self.definitions.get(callee).filter(|callee| !callee.is_global());
                    folds_calls
                        && depth < MAX_CALL_DEPTH
                        && callee.is_some_and(|callee| self.is_constant(callee, folds_calls, runtime, depth + 1))
                },
                Expr::LetCont { .. } | Expr::Jump { .. } => true,
                _ => false,
            }
        })
    }
}

/// The global holding a pointer to the cell of the given global. The cell stores whether it is
/// filled, followed by its value.
fn new_cell(global: &Definition, cell_type: Type) -> Definition {
    let name = Arc::new(format!("{}_cell", global.name));
    let mut cell = Definition::new(name, next_definition_id(), DefinitionKind::Global, 0, Type::POINTER);
    let mut bindings = Vec::new();
    let value = undefined(&mut cell, &mut bindings, global.typ);
    let empty = bind(&mut cell, &mut bindings, cell_type, Prim::MakeTuple(vec![Value::Bool(false), value]));
    let pointer = bind(&mut cell, &mut bindings, Type::POINTER, Prim::AllocShared(empty));
    cell.body = cell.returning(bindings, pointer);
    cell
}

impl Definition {
    /// Turns this global into a function returning what its cell holds, which runs the global's
    /// body to fill the cell if nothing has yet
    // TODO: Two threads which both find the cell empty both run the body
    fn fill_cell_once(&mut self, cell: DefinitionId, cell_type: Type) {
        let cell = Value::Definition(cell);
        let value_type = self.typ;
        self.kind = DefinitionKind::Function;
        self.typ = Type::function(Vec::new(), value_type);

        let computed = self.new_var(value_type);
        let fill = self.new_cont(ContKind::Join, vec![computed]);
        self.redirect_conts(self.body, ContId::RETURN, fill);
        let mut bindings = Vec::new();
        store_field(self, &mut bindings, cell, &cell_type, VALUE, Value::Var(computed));
        store_field(self, &mut bindings, cell, &cell_type, FILLED, Value::Bool(true));
        self.conts[fill].body = Some(self.returning(bindings, Value::Var(computed)));
        let compute = self.push(Expr::LetCont { conts: vec![fill], rest: self.body });

        let mut bindings = Vec::new();
        let kept = load_field(self, &mut bindings, cell, &cell_type, VALUE, value_type);
        let reuse = self.returning(bindings, kept);

        let mut bindings = Vec::new();
        let filled = load_field(self, &mut bindings, cell, &cell_type, FILLED, Type::BOOL);
        let test = self.push(Expr::If { condition: filled, then: reuse, else_: compute });
        self.body = self.prepend(bindings, test);
    }

    /// Wherever the value of a runtime global is used, calls the function that global has become
    fn call_runtime_globals(&mut self, value_types: &FxHashMap<DefinitionId, Type>) {
        for id in self.reachable_exprs() {
            let mut bindings = Vec::new();
            let mut expr = std::mem::replace(&mut self.exprs[id], Expr::Unreachable);
            expr.for_each_value_mut(|value| {
                if let Value::Definition(global) = value
                    && let Some(typ) = value_types.get(global)
                {
                    let result = self.new_var(*typ);
                    bindings.push(Binding::Call(result, Callee::Function(*value), Vec::new(), None));
                    *value = Value::Var(result);
                }
            });
            if bindings.is_empty() {
                self.exprs[id] = expr;
            } else {
                let rest = self.push(expr);
                self.replace(id, bindings, rest);
            }
        }
    }
}
