//! Helpers the passes share for changing a definition. They find the expressions it is made of,
//! put new ones in place of old, and build the bindings of generated code.
use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::{
    iterator_extensions::mapvec,
    mir::named::TypeTable,
    mir::types::{FunctionType, identity_bindings, next_definition_id},
    parser::cst::Name,
    vecmap::VecMap,
};

use super::{
    BinaryOp, Callee, ContId, ContKind, Definition, DefinitionId, DefinitionKind, Expr, ExprId, GenericBindings,
    IntConstant, Prim, Program, Type, UnaryOp, Value, Var,
};

/// A binding to prepend to an expression
pub(super) enum Binding {
    Let(Var, Prim),
    /// The last field is where the call unwinds to, if anywhere
    Call(Var, Callee, Vec<Value>, Option<ContId>),
}

impl Program {
    pub(crate) fn type_of(&self, definition: &Definition, value: &Value) -> Type {
        match value {
            Value::Definition(id) => {
                self.definition_type(*id).unwrap_or_else(|| unreachable!("no type for definition {}", id.0))
            },
            local => definition.local_type(local).unwrap(),
        }
    }

    /// The type of the definition or extern with this id
    pub(crate) fn definition_type(&self, id: DefinitionId) -> Option<Type> {
        let definition = self.definitions.get(&id).map(|definition| definition.typ);
        definition.or_else(|| self.externals.get(&id).map(|extern_| extern_.typ))
    }

    /// The name of the definition or extern with this id
    pub(crate) fn name_of(&self, id: DefinitionId) -> Option<&Name> {
        let definition = self.definitions.get(&id).map(|definition| &definition.name);
        definition.or_else(|| self.externals.get(&id).map(|extern_| &extern_.name))
    }

    /// The id of each definition with a handle
    pub(super) fn definitions_with_handles(&self) -> Vec<DefinitionId> {
        self.definitions.values().filter(|definition| definition.has_handle()).map(|definition| definition.id).collect()
    }

    /// True if id is a definition with generics
    pub(crate) fn is_generic(&self, id: DefinitionId) -> bool {
        self.definitions.get(&id).is_some_and(|definition| definition.generic_count > 0)
    }

    /// True if id is a definition or extern of this program
    pub(crate) fn contains(&self, id: DefinitionId) -> bool {
        self.definitions.contains_key(&id) || self.externals.contains_key(&id)
    }

    /// The type of each definition and extern, for a pass which changes definitions while it
    /// looks up others
    pub(super) fn definition_types(&self) -> FxHashMap<DefinitionId, Type> {
        let externals = self.externals.iter().map(|(id, extern_)| (*id, extern_.typ));
        externals.chain(self.definitions.iter().map(|(id, definition)| (*id, definition.typ))).collect()
    }

    /// Applies f to each type of each definition and extern
    pub(super) fn map_value_types(&mut self, f: impl Fn(&TypeTable, &Type) -> Type + Sync) {
        use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};
        let types = &self.types;
        self.definitions
            .par_iter_mut()
            .for_each(|(_, definition)| definition.for_each_type_mut(|typ| *typ = f(types, typ)));
        self.externals.values_mut().for_each(|extern_| extern_.typ = f(types, &extern_.typ));
    }
}

/// The type of a value within a definition, given the type of each definition
pub(super) fn type_in(types: &FxHashMap<DefinitionId, Type>, definition: &Definition, value: &Value) -> Type {
    match value {
        Value::Definition(id) => types[id],
        local => definition.local_type(local).unwrap(),
    }
}

/// Creates a function taking the given parameters, then an environment unless it is
/// [Type::NO_CLOSURE_ENV]. Returns it along with its parameters.
pub(super) fn new_definition(
    name: &str, generic_count: u32, parameters: Vec<Type>, environment: Type, return_type: Type,
) -> (Definition, Vec<Value>) {
    let function = FunctionType { parameters: parameters.clone(), environment, return_type };
    let typ = Type::from(function);
    let name = Arc::new(name.to_string());
    let mut definition = Definition::new(name, next_definition_id(), DefinitionKind::Function, generic_count, typ);
    let has_environment = environment != Type::NO_CLOSURE_ENV;
    let parameters = parameters.into_iter().chain(has_environment.then_some(environment));
    definition.parameters = mapvec(parameters, |typ| definition.new_var(typ));
    let values = mapvec(&definition.parameters, |var| Value::Var(*var));
    (definition, values)
}

/// The value of a definition generated for another definition, sharing its generics
pub(super) fn function_value(
    definition: &mut Definition, bindings: &mut Vec<Binding>, id: DefinitionId, typ: Type,
) -> Value {
    instantiate(definition, bindings, id, identity_bindings(definition.generic_count), typ)
}

/// The value of the definition id given generics, if it has any
pub(super) fn instantiate(
    definition: &mut Definition, bindings: &mut Vec<Binding>, id: DefinitionId, generics: Option<Arc<GenericBindings>>,
    typ: Type,
) -> Value {
    match generics {
        Some(generics) => bind(definition, bindings, typ, Prim::Instantiate(id, generics)),
        None => Value::Definition(id),
    }
}

pub(super) fn bind(definition: &mut Definition, bindings: &mut Vec<Binding>, typ: Type, value: Prim) -> Value {
    let var = definition.new_var(typ);
    bindings.push(Binding::Let(var, value));
    Value::Var(var)
}

pub(super) fn call(
    definition: &mut Definition, bindings: &mut Vec<Binding>, return_type: Type, function: Value, arguments: Vec<Value>,
) -> Value {
    call_value(definition, bindings, return_type, Callee::Function(function), arguments, None)
}

/// A call which unwinds to the given continuation if its callee does
pub(super) fn call_value(
    definition: &mut Definition, bindings: &mut Vec<Binding>, return_type: Type, callee: Callee, arguments: Vec<Value>,
    unwind: Option<ContId>,
) -> Value {
    let result = definition.new_var(return_type);
    bindings.push(Binding::Call(result, callee, arguments, unwind));
    Value::Var(result)
}

/// Calls a function of the runtime, which is defined in runtime/runtime.c
pub(super) fn runtime(
    definition: &mut Definition, bindings: &mut Vec<Binding>, name: &str, arguments: Vec<Value>, result: Type,
) -> Value {
    let parameters =
        mapvec(&arguments, |argument| definition.local_type(argument).expect("runtime arguments are local"));
    let function = bind(definition, bindings, Type::function(parameters, result), Prim::Extern(name.to_string()));
    call(definition, bindings, result, function, arguments)
}

pub(super) fn malloc(definition: &mut Definition, bindings: &mut Vec<Binding>, size: Value) -> Value {
    runtime(definition, bindings, "malloc", vec![size], Type::POINTER)
}

pub(super) fn free(definition: &mut Definition, bindings: &mut Vec<Binding>, pointer: Value) {
    runtime(definition, bindings, "free", vec![pointer], Type::UNIT);
}

pub(super) fn field_pointer(
    definition: &mut Definition, bindings: &mut Vec<Binding>, pointer: Value, struct_type: &Type, index: u32,
) -> Value {
    let field = Prim::GetFieldPtr { struct_ptr: pointer, struct_type: *struct_type, index };
    bind(definition, bindings, Type::POINTER, field)
}

pub(super) fn load_field(
    definition: &mut Definition, bindings: &mut Vec<Binding>, pointer: Value, struct_type: &Type, index: u32, typ: Type,
) -> Value {
    let field = field_pointer(definition, bindings, pointer, struct_type, index);
    bind(definition, bindings, typ, Prim::Unary(UnaryOp::Deref, field))
}

/// Loads a field of the struct which pointer points to into an existing variable. Returns the
/// field's pointer.
pub(super) fn load_field_into(
    definition: &mut Definition, bindings: &mut Vec<Binding>, var: Var, pointer: Value, struct_type: &Type, index: u32,
) -> Value {
    let field = field_pointer(definition, bindings, pointer, struct_type, index);
    bindings.push(Binding::Let(var, Prim::Unary(UnaryOp::Deref, field)));
    field
}

pub(super) fn store_field(
    definition: &mut Definition, bindings: &mut Vec<Binding>, pointer: Value, struct_type: &Type, index: u32,
    value: Value,
) {
    let field = field_pointer(definition, bindings, pointer, struct_type, index);
    bind(definition, bindings, Type::UNIT, Prim::Store { pointer: field, value });
}

pub(super) fn usz(value: usize) -> Value {
    Value::Integer(IntConstant::Usz(value))
}

pub(super) fn null() -> Prim {
    Prim::Unary(UnaryOp::Transmute, usz(0))
}

pub(super) fn null_pointer(definition: &mut Definition, bindings: &mut Vec<Binding>) -> Value {
    bind(definition, bindings, Type::POINTER, null())
}

/// Converts a pointer to a Usz
pub(super) fn address(definition: &mut Definition, bindings: &mut Vec<Binding>, pointer: Value) -> Value {
    bind(definition, bindings, Type::USZ, Prim::Unary(UnaryOp::Transmute, pointer))
}

/// Compares pointers rather than addresses, since LLVM takes a pointer converted to an integer
/// to escape. That would keep it from seeing that a stack slot nothing else holds is never equal
/// to a pointer read from memory.
pub(super) fn pointers_equal(definition: &mut Definition, bindings: &mut Vec<Binding>, a: Value, b: Value) -> Value {
    bind(definition, bindings, Type::BOOL, Prim::Binary(BinaryOp::EqInt, a, b))
}

pub(super) fn is_null(definition: &mut Definition, bindings: &mut Vec<Binding>, pointer: Value) -> Value {
    let null = null_pointer(definition, bindings);
    pointers_equal(definition, bindings, pointer, null)
}

/// Catches what a case of the handle with this frame exits with. This builds
/// `if target == frame then jump caught(*frame) else otherwise`.
pub(super) fn catch_at_frame(
    definition: &mut Definition, target: Value, frame: Value, result_type: Type, caught: ContId, otherwise: ExprId,
) -> ExprId {
    let mut exited = Vec::new();
    let stored = bind(definition, &mut exited, result_type, Prim::Unary(UnaryOp::Deref, frame));
    let jump = definition.push(Expr::Jump { cont: caught, arguments: vec![stored] });
    let ours = definition.prepend(exited, jump);
    let mut test = Vec::new();
    let is_ours = pointers_equal(definition, &mut test, target, frame);
    let branch = definition.push(Expr::If { condition: is_ours, then: ours, else_: otherwise });
    definition.prepend(test, branch)
}

/// A value of the given type for where one is required but never read
pub(super) fn undefined(definition: &mut Definition, bindings: &mut Vec<Binding>, typ: Type) -> Value {
    if typ == Type::UNIT { Value::Unit } else { bind(definition, bindings, typ, Prim::Undefined) }
}

impl Definition {
    /// Each expression control can reach from this definition's body, with every expression
    /// ahead of those which use what it binds. A continuation's body is only reached once
    /// something which is jumps to it, so the code a rewrite cut off is not part of this.
    pub(crate) fn reachable_exprs(&self) -> Vec<ExprId> {
        self.reachable().0
    }

    /// Each expression control can reach, in the same order, and each continuation which is
    /// jumped to
    pub(crate) fn reachable(&self) -> (Vec<ExprId>, VecMap<ContId, bool>) {
        self.reachable_following(true)
    }

    /// Each expression control can reach and each continuation which is jumped to. Without
    /// follow_unwinds, the continuations which only run while unwinding are not entered. These
    /// are where calls unwind to and the landing of a handle.
    pub(super) fn reachable_following(&self, follow_unwinds: bool) -> (Vec<ExprId>, VecMap<ContId, bool>) {
        let mut reachable = Vec::with_capacity(self.exprs.len());
        let mut live = VecMap::filled(self.conts.len(), false);
        let mut stack = vec![self.body];
        while let Some(expr) = stack.pop() {
            reachable.push(expr);
            let expr = &self.exprs[expr];
            expr.for_each_sub_expr(|sub| stack.push(sub));
            let used = expr.conts_used();
            let followed = match expr {
                _ if follow_unwinds => used.len(),
                Expr::Call { .. } => 0,
                _ => 1,
            };
            for cont in used.into_iter().take(followed).flatten() {
                if !std::mem::replace(&mut live[cont], true) {
                    stack.extend(self.conts[cont].body);
                }
            }
        }
        (reachable, live)
    }

    /// The type of the parameter of cont, such as the result of a handle exiting to it
    pub(super) fn parameter_type(&self, cont: ContId) -> Type {
        self.vars[self.conts[cont].parameters[0]].typ
    }

    /// Replaces one expression with another which nothing else leads to. Rewriting an expression
    /// this way keeps a single copy of what it binds.
    pub(crate) fn splice(&mut self, at: ExprId, from: ExprId) {
        self.exprs[at] = std::mem::replace(&mut self.exprs[from], Expr::Unreachable);
    }

    /// Wraps an expression in a definition of the given continuations
    pub(super) fn wrap_in_conts(&mut self, at: ExprId, conts: Vec<ContId>) {
        let expr = std::mem::replace(&mut self.exprs[at], Expr::Unreachable);
        let rest = self.push(expr);
        self.exprs[at] = Expr::LetCont { conts, rest };
    }

    /// Returns root and each expression nested within it, including the bodies of the
    /// continuations it defines
    pub(super) fn exprs_within(&self, root: ExprId) -> Vec<ExprId> {
        let mut reachable = Vec::new();
        let mut stack = vec![root];
        while let Some(expr) = stack.pop() {
            reachable.push(expr);
            self.for_each_nested_expr(expr, |nested| stack.push(nested));
        }
        reachable
    }

    /// Returns the expression running each binding in order followed by the rest expression
    pub(super) fn prepend(&mut self, bindings: Vec<Binding>, mut rest: ExprId) -> ExprId {
        for binding in bindings.into_iter().rev() {
            rest = self.push(match binding {
                Binding::Let(var, value) => Expr::Let { var, value, rest },
                Binding::Call(result, callee, arguments, unwind) => {
                    Expr::Call { result, callee, arguments, unwind, rest }
                },
            });
        }
        rest
    }

    /// Returns the expression running each binding in order, then returning the given value
    pub(super) fn returning(&mut self, bindings: Vec<Binding>, value: Value) -> ExprId {
        let done = self.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![value] });
        self.prepend(bindings, done)
    }

    /// Returns an undefined continuation which runs `bindings` then keeps unwinding
    pub(super) fn unwinding_after(&mut self, bindings: Vec<Binding>) -> ContId {
        let target = self.new_var(Type::POINTER);
        let unwound = self.new_cont(ContKind::Join, vec![target]);
        let further = self.push(Expr::Jump { cont: ContId::UNWIND, arguments: vec![Value::Var(target)] });
        self.conts[unwound].body = Some(self.prepend(bindings, further));
        unwound
    }

    /// Makes expr run each binding in order followed by the rest expression
    pub(super) fn replace(&mut self, expr: ExprId, bindings: Vec<Binding>, rest: ExprId) {
        let replacement = self.prepend(bindings, rest);
        self.splice(expr, replacement);
    }

    /// Redirects each use of one continuation within root to another
    pub(super) fn redirect_conts(&mut self, root: ExprId, from: ContId, to: ContId) {
        for expr in self.exprs_within(root) {
            self.exprs[expr].for_each_cont_mut(|cont| {
                if *cont == from {
                    *cont = to;
                }
            });
        }
    }

    /// Replaces each use among exprs of a variable which lookup gives a value for with that value,
    /// repeating while that value is itself such a variable
    pub(super) fn substitute_vars(&mut self, exprs: &[ExprId], lookup: impl Fn(Var) -> Option<Value>) {
        for expr in exprs {
            self.exprs[*expr].for_each_value_mut(|value| {
                while let Value::Var(var) = value
                    && let Some(substitute) = lookup(*var)
                {
                    *value = substitute;
                }
            });
        }
    }

    /// Removes the given [Expr::Let]s, which are listed with each ahead of those using what it
    /// binds
    pub(super) fn remove_lets(&mut self, lets: &[ExprId]) {
        // Backward, so that a binding is still where it was when the one before it is removed
        for expr in lets.iter().rev() {
            let Expr::Let { rest, .. } = self.exprs[*expr] else { unreachable!("only bindings are removed") };
            self.splice(*expr, rest);
        }
    }

    /// Replaces the variables which the given lets bind among reachable with what lookup gives for
    /// them, then removes those lets
    pub(super) fn inline_lets(&mut self, reachable: &[ExprId], lets: &[ExprId], lookup: impl Fn(Var) -> Option<Value>) {
        if !lets.is_empty() {
            self.substitute_vars(reachable, lookup);
            self.remove_lets(lets);
        }
    }

    /// Changes the primitive which var is bound to
    pub(super) fn rebind(&mut self, var: Var, new_value: Prim) {
        for expr in self.reachable_exprs() {
            if let Expr::Let { var: bound, value, .. } = &mut self.exprs[expr]
                && *bound == var
            {
                *value = new_value;
                return;
            }
        }
    }

    /// True if expr only jumps to target with value, possibly through continuations
    /// which do nothing but pass their parameter on. A unit value may be passed as the unit constant.
    pub(super) fn passes_to(&self, mut expr: ExprId, value: Var, target: ContId) -> bool {
        let is_unit = self.vars[value].typ == Type::UNIT;
        let mut value = Some(Value::Var(value));
        // Bounded, since a loop which only jumps to itself never gets anywhere
        for _ in 0..=self.conts.len() {
            // Declaring continuations runs nothing
            while let Expr::LetCont { rest, .. } = &self.exprs[expr] {
                expr = *rest;
            }
            let Expr::Jump { cont, arguments } = &self.exprs[expr] else { return false };
            let passed = match arguments.as_slice() {
                [argument] => Some(*argument) == value || (is_unit && *argument == Value::Unit),
                [] => is_unit && *cont != target,
                _ => false,
            };
            if !passed {
                return false;
            }
            if *cont == target {
                return true;
            }
            let cont = &self.conts[*cont];
            let Some(body) = cont.body else { return false };
            value = cont.parameters.first().map(|parameter| Value::Var(*parameter));
            expr = body;
        }
        false
    }

    /// Stops defining each local continuation which is not in the live set
    pub(crate) fn keep_conts(&mut self, live: &VecMap<ContId, bool>) {
        for expr in self.exprs.values_mut() {
            if let Expr::LetCont { conts, .. } = expr {
                conts.retain(|cont| live[*cont]);
            }
        }
    }
}
