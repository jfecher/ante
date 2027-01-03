//! Lowers closures to explicit tuples, so that the backends have fewer primitives to worry about.
//!
//! The pass runs in three steps.
//!   1. Remove the closures monomorphization made redundant. A function whose generic environment
//!      was instantiated with [Type::NO_CLOSURE_ENV] is a plain function, calling it is a plain
//!      call, and packing it into a closure is a no-op.
//!   2. Rewrite each closure type to a tuple `(function, environment)`. A function with an
//!      environment takes it as its last parameter.
//!   3. Lower [Prim::PackClosure] to [Prim::MakeTuple], and [Callee::Closure] calls to
//!      [Prim::IndexTuple]s and a plain call.
//!
//! After this pass there are no closure values or types left.

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Callee, Definition, DefinitionId, DefinitionKind, Expr, Prim, Program, Type, TypeKind, UnaryOp, Value, Var,
    edit::type_in,
};
use crate::mir::types::{FunctionType, PrimitiveType};

impl Program {
    pub(crate) fn lower_closures(mut self) -> Program {
        let types = self.definition_types();
        self.for_each_definition_mut(|definition| {
            remove_redundant_closures(definition, &types);
            rewrite_types(definition);
        });
        self.types.map_bodies(|_, body| rewrite_value_type(body));
        for extern_ in self.externals.values_mut() {
            extern_.typ = rewrite_signature(&extern_.typ);
        }

        let types = self.definition_types();
        self.for_each_definition_mut(|definition| lower_closure_primitives(definition, &types));
        self
    }
}

fn remove_redundant_closures(definition: &mut Definition, types: &FxHashMap<DefinitionId, Type>) {
    remove_empty_environment_parameter(definition);
    let reachable = definition.reachable_exprs();

    // A function with an environment which is called directly is given the environment as an
    // ordinary argument, so the call is a plain one
    let functions = raw_functions(definition);
    for expr in &reachable {
        if let Expr::Call { callee: Callee::Closure(Value::Var(function)), .. } = &definition.exprs[*expr]
            && functions.contains(function)
            && let TypeKind::Function(function_type) = &definition.vars[*function].typ.kind()
        {
            let function_type = FunctionType { environment: Type::NO_CLOSURE_ENV, ..function_type.clone() };
            definition.vars[*function].typ = Type::from(function_type);
        }
    }

    // Packing a plain function into a closure only renames it, so its uses are given the function
    let mut aliases = FxHashMap::default();
    let mut alias_lets = Vec::new();
    for &expr in &reachable {
        match &definition.exprs[expr] {
            Expr::Call { callee: Callee::Closure(closure), .. } => {
                let is_closure = match closure {
                    Value::Var(var) => definition.vars[*var].typ.is_closure(),
                    Value::Definition(id) => types[id].is_closure(),
                    _ => true,
                };
                if !is_closure {
                    let function = *closure;
                    let Expr::Call { callee, .. } = &mut definition.exprs[expr] else { unreachable!() };
                    *callee = Callee::Function(function);
                }
            },
            Expr::Let { var, value: Prim::PackClosure { function, .. }, .. } => {
                let typ = definition.vars[*var].typ;
                if typ.is_closure() {
                    continue;
                }
                if type_in(types, definition, function) == typ {
                    aliases.insert(*var, *function);
                    alias_lets.push(expr);
                } else {
                    let transmute = Prim::Unary(UnaryOp::Transmute, *function);
                    let Expr::Let { value, .. } = &mut definition.exprs[expr] else { unreachable!() };
                    *value = transmute;
                }
            },
            // A plain function has nothing in its environment
            Expr::Let { var, value: Prim::ClosureEnvironment(_), .. } => {
                if definition.vars[*var].typ == Type::NO_CLOSURE_ENV {
                    let Expr::Let { value, .. } = &mut definition.exprs[expr] else { unreachable!() };
                    *value = Prim::Unary(UnaryOp::Transmute, Value::Unit);
                }
            },
            _ => (),
        }
    }
    definition.inline_lets(&reachable, &alias_lets, |var| aliases.get(&var).copied());
}

/// Removes the environment parameter of a function whose environment turned out to be empty.
/// It may still be passed along to the functions this one calls, which no longer take it either.
fn remove_empty_environment_parameter(definition: &mut Definition) {
    // Only the environment parameter is removed, which comes after the function's own
    // parameters. Any other parameter of this type is a generic value which happened to be
    // instantiated with a plain function's environment, so it still needs to be passed.
    let own_parameters = match &definition.typ.kind() {
        TypeKind::Function(function) => function.parameters.len(),
        _ => return,
    };
    let is_empty = |var: &Var| definition.vars[*var].typ == Type::NO_CLOSURE_ENV;
    let removed: Vec<Var> = definition.parameters.iter().skip(own_parameters).copied().filter(is_empty).collect();
    if removed.is_empty() {
        return;
    }
    definition.parameters.retain(|parameter| !removed.contains(parameter));

    let is_removed = |value: &Value| matches!(value, Value::Var(var) if removed.contains(var));
    for expr in definition.exprs.values_mut() {
        if let Expr::Call { arguments, .. } = expr {
            arguments.retain(|argument| !is_removed(argument));
        }
        expr.for_each_value_mut(|value| {
            if is_removed(value) {
                *value = Value::Unit;
            }
        });
    }
}

/// Each variable which names a definition with an environment directly, possibly through other
/// variables. These hold the function itself and not a closure of it.
fn raw_functions(definition: &Definition) -> FxHashSet<Var> {
    let mut functions = FxHashSet::default();
    for expr in definition.reachable_exprs() {
        let Expr::Let { var, value, .. } = &definition.exprs[expr] else { continue };
        let is_function = match value {
            Prim::Instantiate(..) | Prim::Unary(UnaryOp::Transmute, Value::Definition(_)) => true,
            Prim::Unary(UnaryOp::Transmute, Value::Var(other)) => functions.contains(other),
            _ => false,
        };
        if is_function {
            functions.insert(*var);
        }
    }
    functions.retain(|var| definition.vars[*var].typ.is_closure());
    functions
}

/// The type of a value, where a closure becomes the tuple `(function, environment)`
fn rewrite_value_type(typ: &Type) -> Type {
    if !typ.contains_function() {
        return *typ;
    }
    match typ.kind() {
        // A plain function's environment, which can still appear as a value in code that is
        // generic over environments
        TypeKind::Primitive(PrimitiveType::NoClosureEnv) => Type::UNIT,
        TypeKind::Primitive(PrimitiveType::ResumeEnv) => Type::POINTER,
        // A named type's body is rewritten on its own
        TypeKind::Primitive(_) | TypeKind::Generic(_) | TypeKind::U32(_) | TypeKind::Named(_) => *typ,
        TypeKind::Evidence(_) => unreachable!("evidence is lowered before closures"),
        TypeKind::Apply(..) => unreachable!("type constructors are applied by monomorphization"),
        TypeKind::Function(function) => {
            let signature = rewrite_signature(typ);
            match function.environment() {
                Some(environment) => Type::tuple(vec![signature, rewrite_value_type(environment)]),
                None => signature,
            }
        },
        TypeKind::Tuple(_) | TypeKind::Union(_) | TypeKind::Array { .. } => typ.map_children(rewrite_value_type),
    }
}

/// The type of a function itself, which takes its environment as its last parameter if it has one
fn rewrite_signature(typ: &Type) -> Type {
    let TypeKind::Function(function) = typ.kind() else {
        return rewrite_value_type(typ);
    };
    let return_type = rewrite_value_type(&function.return_type);
    let mut parameters: Vec<Type> = function.parameters.iter().map(rewrite_value_type).collect();
    parameters.extend(function.environment().map(rewrite_value_type));
    Type::from(FunctionType { parameters, environment: Type::NO_CLOSURE_ENV, return_type })
}

fn rewrite_types(definition: &mut Definition) {
    let functions = raw_functions(definition);
    let typ = match definition.kind {
        DefinitionKind::Global => rewrite_value_type(&definition.typ),
        _ => rewrite_signature(&definition.typ),
    };
    definition.for_each_type_mut(|typ| *typ = rewrite_value_type(typ));
    definition.typ = typ;

    // These were just rewritten as closures but are the functions themselves
    for function in functions {
        if let TypeKind::Tuple(fields) = &definition.vars[function].typ.kind() {
            definition.vars[function].typ = fields[0];
        }
    }
}

fn lower_closure_primitives(definition: &mut Definition, types: &FxHashMap<DefinitionId, Type>) {
    for id in definition.reachable_exprs() {
        match &mut definition.exprs[id] {
            Expr::Let { value, .. } => match value {
                Prim::PackClosure { function, environment } => *value = Prim::MakeTuple(vec![*function, *environment]),
                Prim::ClosureEnvironment(closure) => *value = Prim::IndexTuple { tuple: *closure, index: 1 },
                _ => (),
            },
            // `closure(arguments)` becomes `closure.0(arguments, closure.1)`
            Expr::Call { result, callee: Callee::Closure(closure), arguments, unwind, rest } => {
                let (result, closure, unwind, rest) = (*result, *closure, *unwind, *rest);
                let mut arguments = arguments.clone();
                let closure_type = type_in(types, definition, &closure);
                let TypeKind::Tuple(fields) = closure_type.kind() else {
                    panic!("the closure called in `{}` has the type `{closure_type}`", definition.name)
                };
                assert_eq!(fields.len(), 2, "a closure is a function and its environment");
                let function = definition.new_var(fields[0]);
                let environment = definition.new_var(fields[1]);
                arguments.push(Value::Var(environment));

                let callee = Callee::Function(Value::Var(function));
                let call = definition.push(Expr::Call { result, callee, arguments, unwind, rest });
                let value = Prim::IndexTuple { tuple: closure, index: 1 };
                let rest = definition.push(Expr::Let { var: environment, value, rest: call });
                let value = Prim::IndexTuple { tuple: closure, index: 0 };
                definition.exprs[id] = Expr::Let { var: function, value, rest };
            },
            _ => (),
        }
    }
}
