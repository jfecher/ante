//! This module collects what each definition contributes to the analysis on its own

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::mir::{
    Callee, Definition, DefinitionId, Expr, Prim, Type, UnaryOp, Value, Var,
    drops::DropGlue,
    existentialization::{
        analysis::Kind,
        resolve::{Bindings, Scope, Target, known_closure, resolve},
        types::{for_each_generic, is_key},
    },
    named::TypeTable,
    resolve::LetsCache,
};

/// What a single definition contributes to the analysis
pub(super) struct Facts {
    /// The generics which the layouts of this definition's own values depend on
    pub(super) layout_generics: FxHashSet<u32>,

    /// Each generic definition it references, with the bindings it references it with
    pub(super) references: Vec<(DefinitionId, Bindings)>,

    /// Each function it uses as a function value
    pub(super) function_values: Vec<DefinitionId>,

    /// Each function it calls directly or hands to C, which need the function's direct calling convention
    pub(super) direct_uses: Vec<DefinitionId>,

    /// Each global it references
    pub(super) globals: Vec<DefinitionId>,

    /// Whether it does anything a global's constant initializer cannot
    pub(super) runtime_work: bool,

    /// The dynamic aggregates whose layouts direct callers pass precomputed
    pub(super) keys: Vec<Type>,

    /// Each type it drops a value of by a [Prim::DropOf]
    pub(super) drops: Vec<Type>,

    pub(super) materialized: FxHashSet<Var>,
}

pub(super) fn kind_of(definition: &Definition) -> Kind {
    if !definition.is_global() {
        Kind::Function
    } else if definition.is_extern_function() {
        Kind::Extern
    } else {
        Kind::Global
    }
}

/// The facts of every definition in the program
pub(super) fn collect(
    lets: &LetsCache, glue: &DropGlue, kind: &(impl Fn(DefinitionId) -> Kind + Sync),
) -> FxHashMap<DefinitionId, Facts> {
    let definitions = lets.program.definitions.par_iter();
    definitions.map(|(id, definition)| (*id, facts(definition, lets, glue, kind))).collect()
}

fn facts(definition: &Definition, lets: &LetsCache, glue: &DropGlue, kind: &impl Fn(DefinitionId) -> Kind) -> Facts {
    let program = lets.program;
    let scope = Scope::new(lets, definition);
    let reachable = definition.reachable_exprs();
    let (mut layout_generics, keys) = layout_facts(&program.types, definition, &reachable);

    // References to generic definitions without an `Instantiate` use the caller's own generics
    let add_reference = |value: &Value, references: &mut Vec<_>, globals: &mut Vec<_>| {
        if let Value::Definition(id) = value
            && kind(*id) != Kind::Extern
        {
            globals.push(*id);
            if program.is_generic(*id) {
                references.push((*id, Bindings::Identity));
            }
        }
    };

    let mut references = Vec::new();
    let mut function_values = Vec::new();
    let mut direct_uses = Vec::new();
    let mut globals = Vec::new();
    let mut drops = Vec::new();
    let mut runtime_work = false;
    for expr in &reachable {
        let expr = &definition.exprs[*expr];
        expr.for_each_value(|value| add_reference(value, &mut references, &mut globals));
        match expr {
            Expr::Let { value, .. } => {
                runtime_work |= !value.is_constant();
                match value {
                    Prim::Instantiate(id, bindings) => {
                        references.push((*id, Bindings::Explicit(bindings.clone())));
                        globals.push(*id);
                    },
                    Prim::PackClosure { function, .. } => {
                        if let Target::Function(id, _) = resolve(function, &scope, kind) {
                            function_values.push(id);
                        }
                    },
                    Prim::DropOf(typ) => drops.push(*typ),
                    // Turning a function into data is how a function pointer is handed to C
                    Prim::Unary(UnaryOp::Transmute, value) => {
                        if let Target::Function(id, _) = resolve(value, &scope, kind) {
                            direct_uses.push(id);
                        }
                    },
                    _ => (),
                }
            },
            Expr::Call { callee: Callee::Function(function) | Callee::Closure(function), arguments, .. } => {
                runtime_work = true;
                match resolve(function, &scope, kind) {
                    Target::Function(id, _) => direct_uses.push(id),
                    Target::Extern => direct_uses.extend(arguments.iter().filter_map(|argument| {
                        match resolve(argument, &scope, kind) {
                            Target::Function(id, _) => Some(id),
                            _ => None,
                        }
                    })),
                    Target::Drop(_) => (),
                    Target::Value => {
                        if let Some(known) = known_closure(function, &scope, kind) {
                            direct_uses.push(known.function);
                        }
                    },
                }
            },
            // A global is a single run of bindings
            Expr::Jump { .. } => (),
            _ => runtime_work = true,
        }
    }
    layout_generics.retain(|generic| *generic < definition.generic_count);

    let used: Vec<Value> =
        reachable.iter().flat_map(|expr| used_values(&scope, &definition.exprs[*expr], kind)).collect();
    // The variables which must exist at runtime rather than only being called
    let materialized: FxHashSet<Var> = used
        .iter()
        .filter_map(|value| match value {
            Value::Var(var) => Some(*var),
            _ => None,
        })
        .collect();
    for value in &materialized {
        match resolve(&Value::Var(*value), &scope, kind) {
            Target::Function(id, _) => function_values.push(id),
            // A drop held as a value is a function which drops by the type it is given
            Target::Drop(typ) => {
                function_values.push(glue.by_type);
                references.push((glue.by_type, Bindings::Explicit(std::sync::Arc::new(vec![typ]))));
            },
            Target::Extern | Target::Value => (),
        }
    }
    // A definition named directly where a value is needed is a function value as well
    for value in &used {
        if let Value::Definition(id) = value
            && kind(*id) == Kind::Function
        {
            function_values.push(*id);
        }
    }

    globals.retain(|id| kind(*id) == Kind::Global);
    Facts {
        layout_generics,
        references,
        function_values,
        direct_uses,
        globals,
        runtime_work,
        materialized,
        keys,
        drops,
    }
}

/// The generics the layouts of the types in the definition depend on, and the dynamic aggregates
/// whose layouts its direct callers pass precomputed
fn layout_facts(
    named: &TypeTable, definition: &Definition, reachable: &[crate::mir::ExprId],
) -> (FxHashSet<u32>, Vec<Type>) {
    let mut layout_generics = FxHashSet::default();
    let mut keys = Vec::new();
    let mut seen_keys = FxHashSet::default();
    let mut add = |typ: &Type| {
        for_each_generic(named, typ, true, &mut |generic| _ = layout_generics.insert(generic));
        if is_key(named, typ) && seen_keys.insert(*typ) {
            keys.push(*typ);
        }
    };
    definition.vars.values().for_each(|var| add(&var.typ));
    if definition.is_global() {
        add(&definition.typ);
    }
    for expr in reachable {
        match &definition.exprs[*expr] {
            Expr::Let { value: Prim::StackAllocUninit(typ) | Prim::SizeOf(typ) | Prim::ArrayLen(typ), .. } => add(typ),
            Expr::Let { value: Prim::GetFieldPtr { struct_type, .. }, .. } => add(struct_type),
            _ => (),
        }
    }
    (layout_generics, keys)
}

/// Each value the expression uses which must exist at runtime. This is every value except a
/// callee which is called directly.
fn used_values(scope: &Scope, expr: &Expr, kind: &impl Fn(DefinitionId) -> Kind) -> Vec<Value> {
    let callee = match expr {
        Expr::Call { callee: Callee::Function(function) | Callee::Closure(function), .. } => Some(function),
        Expr::Let { value: Prim::PackClosure { function, .. }, .. } => Some(function),
        _ => None,
    };
    let callee = callee.filter(|callee| !matches!(resolve(callee, scope, kind), Target::Value));
    let mut values = Vec::new();
    expr.for_each_value(|value| {
        if Some(value) != callee {
            values.push(*value);
        }
    });
    values
}
