//! This module rewrites one polymorphic definition into its single existentialized form. Its
//! submodules each rewrite one kind of instruction:
//! - `entry`: the definition's own parameters and continuation parameters
//! - `calls`: calls, function values, and calls to and from C
//! - `memory`: aggregates, loads, stores, allocations, and atomics
//! - `destinations`: choosing where dynamic values are built to avoid copying them

use crate::mir::TypeKind;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    iterator_extensions::mapvec,
    mir::{
        Callee, ContId, Definition, Expr, ExprId, Prim, Type, UnaryOp, Value, Var,
        existentialization::{
            AtomicOperation, Shared,
            analysis::Kind,
            builder::{Arg, FunctionBuilder, usz_value},
            resolve::{self, Bindings, Scope, Target},
        },
    },
};

mod calls;
mod destinations;
mod entry;
mod memory;

use destinations::Hint;

pub(super) fn rewrite_definition(shared: &Shared, old: &Definition) -> Definition {
    let mut rewriter = Rewriter::new(shared, old);
    let body = rewriter.later(old.body);
    // Continuations nest as deep as a function is long, so this must not recurse
    while let Some((expr, placeholder)) = rewriter.unfinished.pop() {
        let start = rewriter.rewrite_run(expr);
        let function = &mut rewriter.builder.function;
        function.exprs[placeholder] = function.exprs[start].clone();
    }
    rewriter.builder.finish(body)
}

struct Rewriter<'a> {
    builder: FunctionBuilder<'a>,
    old: &'a Definition,
    scope: Scope<'a>,

    /// Each old variable's replacement
    values: FxHashMap<Var, Value>,

    /// Each old local continuation's replacement
    conts: FxHashMap<ContId, ContId>,

    /// The old variables which must exist at runtime
    materialized: &'a FxHashSet<Var>,

    /// The storage of each continuation parameter with a dynamic type
    parameter_slots: FxHashMap<Var, Value>,

    /// Where a function with a dynamic result writes it
    result_slot: Option<Value>,

    /// Where each dynamic value used only once should be built
    hints: FxHashMap<Var, Hint>,

    /// The storage chosen for each dynamic value with a hint or which is the target of one
    destinations: FxHashMap<Var, Value>,

    /// Each old expression still to rewrite, with the expression its replacement goes in
    unfinished: Vec<(ExprId, ExprId)>,
}

impl<'a> Rewriter<'a> {
    /// Returns where the replacement of an old expression will be once it is rewritten
    fn later(&mut self, expr: ExprId) -> ExprId {
        let placeholder = self.builder.function.push(Expr::Unreachable);
        self.unfinished.push((expr, placeholder));
        placeholder
    }

    /// Rewrites the run of straight-line code starting at an expression, returning its replacement.
    /// What it branches to is rewritten later.
    fn rewrite_run(&mut self, mut expr: ExprId) -> ExprId {
        let old = self.old;
        self.builder.start_run();
        loop {
            match &old.exprs[expr] {
                Expr::Let { var, value, rest } => {
                    self.rewrite_let(*var, value);
                    expr = *rest;
                },
                Expr::Call { result, callee, arguments, unwind, rest, .. } => {
                    assert!(unwind.is_none(), "unwinding is lowered before existentialization");
                    let (Callee::Function(function) | Callee::Closure(function)) = callee else {
                        unreachable!("effects are lowered before existentialization")
                    };
                    let typ = old.vars[*result].typ;
                    let replacement = self.call(*result, function, arguments, &typ);
                    self.keep_name(*result, replacement);
                    self.values.insert(*result, replacement);
                    expr = *rest;
                },
                Expr::LetCont { conts, rest } => {
                    let new_conts = mapvec(conts, |cont| self.declare_cont(*cont));
                    for (cont, new_cont) in conts.iter().zip(&new_conts) {
                        let body = old.conts[*cont].body.expect("a local continuation has a body");
                        let body = self.later(body);
                        self.builder.function.conts[*new_cont].body = Some(body);
                    }
                    let rest = self.later(*rest);
                    return self.builder.end_run(Expr::LetCont { conts: new_conts, rest });
                },
                Expr::Jump { cont, arguments } if *cont == ContId::RETURN => {
                    let value = &arguments[0];
                    let result = match self.result_slot {
                        Some(slot) => {
                            let (arg, typ) = self.arg(value);
                            self.builder.store(slot, arg, &typ);
                            slot
                        },
                        None => self.direct(value),
                    };
                    return self.builder.end_run(Expr::Jump { cont: ContId::RETURN, arguments: vec![result] });
                },
                // A dynamic argument is passed through the storage of its parameter
                Expr::Jump { cont, arguments } => {
                    let mut new_arguments = Vec::with_capacity(arguments.len());
                    for (parameter, argument) in old.conts[*cont].parameters.iter().zip(arguments) {
                        match self.parameter_slots.get(parameter).copied() {
                            Some(slot) => {
                                let (arg, typ) = self.arg(argument);
                                self.builder.store(slot, arg, &typ);
                            },
                            None => new_arguments.push(self.direct(argument)),
                        }
                    }
                    return self.builder.end_run(Expr::Jump { cont: self.conts[cont], arguments: new_arguments });
                },
                Expr::If { condition, then, else_ } => {
                    let condition = self.direct(condition);
                    let (then, else_) = (self.later(*then), self.later(*else_));
                    return self.builder.end_run(Expr::If { condition, then, else_ });
                },
                Expr::Switch { value, cases, default } => {
                    let value = self.direct(value);
                    let cases = mapvec(cases, |(tag, body)| (*tag, self.later(*body)));
                    let default = self.later(*default);
                    return self.builder.end_run(Expr::Switch { value, cases, default });
                },
                Expr::Unreachable => return self.builder.end_run(Expr::Unreachable),
                Expr::Handle { .. } => unreachable!("effects are lowered before existentialization"),
            }
        }
    }

    /// Declares the replacement of an old local continuation. A parameter with a dynamic type
    /// becomes storage which each jump writes its argument to.
    fn declare_cont(&mut self, cont: ContId) -> ContId {
        let old = self.old;
        let data = &old.conts[cont];
        let mut parameters = Vec::with_capacity(data.parameters.len());
        for parameter in &data.parameters {
            let typ = &old.vars[*parameter].typ;
            if self.builder.indirect(typ) {
                let slot = self.builder.slot(typ);
                self.parameter_slots.insert(*parameter, slot);
                self.keep_name(*parameter, slot);
                self.values.insert(*parameter, slot);
            } else {
                let new_parameter = self.builder.function.new_var(self.lower(typ));
                self.keep_name(*parameter, Value::Var(new_parameter));
                self.values.insert(*parameter, Value::Var(new_parameter));
                parameters.push(new_parameter);
            }
        }
        let new_cont = self.builder.function.new_cont(data.kind, parameters);
        self.conts.insert(cont, new_cont);
        new_cont
    }

    // Values

    fn shared(&self) -> &'a Shared<'a> {
        self.builder.shared
    }

    fn old_type(&self, value: &Value) -> Type {
        self.shared().program.type_of(self.old, value)
    }

    fn resolve(&self, value: &Value) -> Target {
        resolve::resolve(value, &self.scope, &|id| self.shared().kind(id))
    }

    /// The replacement of an old value
    fn value(&mut self, value: &Value) -> Value {
        match value {
            Value::Definition(id) if self.shared().kind(*id) == Kind::Extern => *value,
            Value::Definition(id) => {
                let typ = self.old_type(value);
                self.builder.definition_value(*id, &Bindings::Identity, &typ)
            },
            Value::Var(var) => *self
                .values
                .get(var)
                .unwrap_or_else(|| panic!("existentialization: {var:?} in `{}` has no replacement", self.old.name)),
            constant => *constant,
        }
    }

    fn arg(&mut self, value: &Value) -> (Arg, Type) {
        (Arg::Value(self.value(value)), self.old_type(value))
    }

    /// The replacement of `value`, which must have a static type
    fn direct(&mut self, value: &Value) -> Value {
        let (arg, typ) = self.arg(value);
        self.builder.direct(arg, &typ)
    }

    fn address(&mut self, value: &Value) -> Value {
        let (arg, typ) = self.arg(value);
        self.builder.address_of(arg, &typ)
    }

    fn lower(&self, typ: &Type) -> Type {
        self.shared().types.lower(typ)
    }

    // Primitives

    fn rewrite_let(&mut self, id: Var, value: &Prim) {
        let typ = self.old.vars[id].typ;
        let replacement = match value {
            Prim::PackClosure { function, environment } => Some(self.pack_closure(function, environment, &typ)),
            Prim::ClosureEnvironment(closure) => Some(self.environment_of(closure, &typ)),
            Prim::Instantiate(target, bindings) => self.materialized.contains(&id).then(|| {
                let bindings = Bindings::Explicit(bindings.clone());
                self.builder.definition_value(*target, &bindings, &typ)
            }),
            // A call of it reads the drop of the type instead, see [Rewriter::call]
            Prim::DropOf(dropped) => self.materialized.contains(&id).then(|| {
                let bindings = Bindings::Explicit(std::sync::Arc::new(vec![*dropped]));
                self.builder.definition_value(self.shared().glue.by_type, &bindings, &typ)
            }),
            Prim::IndexTuple { tuple, index } => Some(self.index_tuple(tuple, *index, &typ)),
            Prim::MakeTuple(fields) => Some(self.make_tuple(id, fields, &typ)),
            Prim::MakeArray(elements) => Some(self.make_array(id, elements, &typ)),
            Prim::MakeBytes(bytes) => Some(self.builder.emit(Prim::MakeBytes(bytes.clone()), Type::POINTER)),
            Prim::StackAlloc { value, .. } => Some(self.stack_alloc(value)),
            Prim::StackAllocUninit(element) => Some(self.stack_alloc_uninit(element)),
            Prim::AllocShared(value) => Some(self.alloc_shared(value)),
            Prim::Store { pointer, value } => Some(self.store(pointer, value)),
            Prim::GetFieldPtr { struct_ptr, struct_type, index } => {
                Some(self.get_field_ptr(struct_ptr, struct_type, *index))
            },
            Prim::Unary(UnaryOp::Transmute, value) => Some(self.transmute(id, value, &typ)),
            Prim::Unary(UnaryOp::Deref, pointer) => Some(self.deref(id, pointer, &typ)),
            Prim::SizeOf(sized) => Some(usz_value(self.builder.layout(sized).size)),
            Prim::ArrayLen(array) => match array.kind() {
                TypeKind::Array { length, .. } => Some(usz_value(self.builder.array_length(length))),
                _ => panic!("ArrayLen of the non-array `{array}`"),
            },
            Prim::LookupEvidence { .. } | Prim::RestEvidence { .. } | Prim::MakeEvidence(_) => {
                unreachable!("evidence is lowered to tuples before existentialization")
            },
            Prim::Extern(name) => Some(self.extern_symbol(name, &typ)),
            Prim::AtomicLoad { pointer, ordering } if self.builder.shared.types.is_dynamic(&typ) => {
                Some(self.dynamic_atomic(AtomicOperation::Load(*ordering), pointer, &[], &typ))
            },
            Prim::AtomicStore { pointer, value, ordering }
                if self.builder.shared.types.is_dynamic(&self.old_type(value)) =>
            {
                Some(self.dynamic_atomic(AtomicOperation::Store(*ordering), pointer, &[*value], &typ))
            },
            Prim::AtomicRmw { op, pointer, value, ordering } if self.builder.shared.types.is_dynamic(&typ) => {
                Some(self.dynamic_atomic(AtomicOperation::Rmw(*op, *ordering), pointer, &[*value], &typ))
            },
            Prim::AtomicCmpxchg { pointer, expected, desired, success, failure }
                if self.builder.shared.types.is_dynamic(&typ) =>
            {
                let operation = AtomicOperation::Cmpxchg(*success, *failure);
                Some(self.dynamic_atomic(operation, pointer, &[*expected, *desired], &typ))
            },
            Prim::ReifyResume => unreachable!("effects are lowered before existentialization"),
            // Whatever its storage holds will do
            Prim::Undefined if self.builder.indirect(&typ) => Some(self.storage(id, &typ)),
            Prim::MemCopy { .. } | Prim::GlobalAddress(_) => {
                unreachable!("these are only created by existentialization")
            },
            other => Some(self.scalar(id, other, &typ)),
        };
        if let Some(replacement) = replacement {
            self.keep_name(id, replacement);
            self.values.insert(id, replacement);
        }
    }

    /// Names the replacement of an old variable after it, if it is a new variable of its own
    fn keep_name(&mut self, old: Var, replacement: Value) {
        if let (Value::Var(new), Some(name)) = (replacement, &self.old.vars[old].name) {
            let new = &mut self.builder.function.vars[new];
            if new.name.is_none() {
                new.name = Some(name.clone());
            }
        }
    }

    /// A primitive on static values, which is kept as is
    fn scalar(&mut self, id: Var, value: &Prim, typ: &Type) -> Value {
        assert!(
            !self.builder.shared.types.is_dynamic(typ),
            "existentialization: `{value:?}` in `{}` on a dynamic type",
            self.old.name
        );
        let mut value = value.clone();
        value.for_each_value_mut(|operand| *operand = self.direct(operand));
        let lowered = self.lower(typ);
        let result = self.builder.emit(value, lowered);
        if !self.builder.indirect(typ) {
            return result;
        }
        // A primitive with an aggregate result, such as overflowing arithmetic
        let slot = self.storage(id, typ);
        self.builder.emit(Prim::Store { pointer: slot, value: result }, Type::UNIT);
        slot
    }
}
