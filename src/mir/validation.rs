//! Checks that a [Program] ready for code generation is well formed. These only run in debug
//! builds of the compiler.
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::FxHashMap;

use super::{
    BinaryOp, Callee, ContId, Definition, Expr, ExprId, Prim, PrimitiveType, Program, Type, TypeKind, UnaryOp, Value,
    Var,
};

impl Program {
    /// Asserts the following of every definition.
    /// - It only uses variables and continuations where they are in scope.
    /// - It gives each primitive, call and jump values of the types it expects.
    /// - It has no generics, unions, closures or evidence left in its types.
    /// - It holds no zero-sized value.
    ///
    /// If the program is linked, each definition referred to must also be part of it.
    pub(crate) fn assert_valid(&self, linked: bool) {
        for id in self.types.ids() {
            let (name, body) = (self.types.definition(id).name.clone(), self.types.body(id));
            assert!(matches!(body.kind(), TypeKind::Tuple(_)), "the body `{body}` of `{name}` is not a tuple");
            let lowered = !body.contains_generics() && !body.contains_union() && !body.contains_evidence();
            assert!(lowered, "the body `{body}` of `{name}` was not lowered");
            let fields = self.types.fields(&body);
            let erased = !fields.is_empty() && !fields.iter().any(|field| self.types.is_zero_sized(field));
            assert!(erased, "the body `{body}` of `{name}` holds zero-sized fields");
        }
        self.definitions.par_iter().for_each(|(_, definition)| {
            let spans = definition.spans();
            let (vars, conts) = scopes(definition, &spans);
            let checker = Checker { program: self, definition, spans, vars, conts };
            checker.check_signature();
            for expr in definition.reachable_exprs() {
                checker.check_expr(expr, linked);
            }
        });
    }
}

/// When each expression is entered and left by a walk of the definition's body. One expression
/// is within another if its span is.
type Spans = FxHashMap<ExprId, (u32, u32)>;

impl Definition {
    fn spans(&self) -> Spans {
        let mut spans = Spans::default();
        let mut time = 0;
        // Each expression is pushed twice, to be entered and then to be left once its children are
        let mut stack = vec![(self.body, false)];
        while let Some((expr, leaving)) = stack.pop() {
            time += 1;
            if leaving {
                spans.get_mut(&expr).unwrap().1 = time;
                continue;
            }
            let entered_before = spans.insert(expr, (time, 0)).is_some();
            assert!(!entered_before, "`{}` shares an expression between two others", self.name);
            stack.push((expr, true));
            self.for_each_nested_expr(expr, |nested| stack.push((nested, false)));
        }
        spans
    }
}

/// The scope of each variable and local continuation of the definition
fn scopes(definition: &Definition, spans: &Spans) -> (FxHashMap<Var, Scope>, FxHashMap<ContId, Scope>) {
    let mut vars: FxHashMap<Var, Scope> = FxHashMap::default();
    let mut conts = FxHashMap::default();
    let mut bind = |var: Var, scope: Scope| {
        let bound_before = vars.insert(var, scope).is_some();
        assert!(!bound_before, "{var:?} is bound twice in `{}`", definition.name);
    };
    for parameter in &definition.parameters {
        bind(*parameter, Scope::Everywhere);
    }
    for expr in spans.keys() {
        match &definition.exprs[*expr] {
            Expr::Let { var, rest, .. } | Expr::Call { result: var, rest, .. } => bind(*var, Scope::Within(*rest)),
            Expr::LetCont { conts: defined, .. } => {
                for cont in defined {
                    conts.insert(*cont, Scope::Within(*expr));
                    let body = definition.conts[*cont].body.expect("a local continuation has a body");
                    for parameter in &definition.conts[*cont].parameters {
                        bind(*parameter, Scope::Within(body));
                    }
                }
            },
            _ => (),
        }
    }
    (vars, conts)
}

struct Checker<'a> {
    program: &'a Program,
    definition: &'a Definition,
    spans: Spans,
    vars: FxHashMap<Var, Scope>,
    conts: FxHashMap<ContId, Scope>,
}

/// Where a variable or continuation is in scope
#[derive(Clone, Copy)]
enum Scope {
    Everywhere,
    Within(ExprId),
}

impl Checker<'_> {
    #[track_caller]
    fn fail(&self, message: String) -> ! {
        panic!("{}\n{message}", self.definition.display(Some(self.program)))
    }

    #[track_caller]
    fn check(&self, condition: bool, message: impl FnOnce() -> String) {
        if !condition {
            self.fail(message());
        }
    }

    fn type_of(&self, value: &Value) -> Type {
        self.program.type_of(self.definition, value)
    }

    fn is_within(&self, expr: ExprId, scope: Scope) -> bool {
        match scope {
            Scope::Everywhere => true,
            Scope::Within(root) => {
                let (inner, outer) = (self.spans[&expr], self.spans[&root]);
                outer.0 <= inner.0 && inner.1 <= outer.1
            },
        }
    }

    fn check_signature(&self) {
        let definition = self.definition;
        let parameters = definition.parameter_types();
        self.check(!definition.is_handler_case(), || "handlers are lowered before validation".into());
        self.check_type(&definition.typ);
        // A variable bound to a call or store may hold nothing
        definition.vars.values().filter(|var| var.typ != Type::UNIT).for_each(|var| self.check_type(&var.typ));
        for cont in definition.conts.values() {
            let holds_something = cont.parameters.iter().all(|parameter| definition.vars[*parameter].typ != Type::UNIT);
            self.check(holds_something, || "a continuation takes a zero-sized parameter".into());
        }
        match &definition.typ.kind() {
            _ if definition.is_global() => self.check(parameters.is_empty(), || "a global has no parameters".into()),
            TypeKind::Function(function) => {
                self.check(function.parameters == parameters, || {
                    "the parameters do not match the definition's type".into()
                });
            },
            other => self.fail(format!("a function has the type `{other}`")),
        }
    }

    /// Generics, unions, closures and evidence are lowered into more explicit forms before the
    /// program is handed to a backend, and zero-sized types are erased. Only a function's return
    /// type may still be [Type::UNIT], when it returns nothing.
    fn check_type(&self, typ: &Type) {
        self.check(!self.program.types.is_zero_sized(typ), || format!("the zero-sized type `{typ}` was not erased"));
        match typ.kind() {
            TypeKind::Primitive(_) | TypeKind::U32(_) => (),
            TypeKind::Generic(_) | TypeKind::Union(_) | TypeKind::Evidence(_) | TypeKind::Capabilities(_) => {
                self.fail(format!("`{typ}` was not lowered"))
            },
            TypeKind::Tuple(fields) => fields.iter().for_each(|field| self.check_type(field)),
            TypeKind::Array { element, .. } => self.check_type(element),
            TypeKind::Function(function) => {
                let is_plain = function.environment == Type::NO_CLOSURE_ENV;
                self.check(is_plain, || format!("the closure type `{typ}` was not lowered"));
                function.parameters.iter().for_each(|parameter| self.check_type(parameter));
                if function.return_type != Type::UNIT {
                    self.check_type(&function.return_type);
                }
            },
            TypeKind::Named(named) => {
                let generic_count = self.program.types.definition(named.id).generic_count as usize;
                self.check(named.args.len() == generic_count, || format!("`{typ}` is not fully applied"));
                named.args.iter().for_each(|arg| self.check_type(arg));
            },
            TypeKind::Apply(..) => self.fail(format!("the type constructor application `{typ}` was not lowered")),
        }
    }

    fn check_expr(&self, expr: ExprId, linked: bool) {
        self.check_scopes(expr, linked);
        self.check_types(expr);
    }

    fn check_scopes(&self, expr: ExprId, linked: bool) {
        let definition = self.definition;
        definition.exprs[expr].for_each_value(|value| {
            match value {
                Value::Var(var) => {
                    let in_scope = self.vars.get(var).is_some_and(|scope| self.is_within(expr, *scope));
                    self.check(in_scope, || format!("{var:?} is used where it is not in scope"));
                },
                Value::Definition(id) if linked => {
                    let exists = self.program.contains(*id);
                    self.check(exists, || format!("{id} is not part of the program"));
                },
                Value::Unit => self.fail("a unit value was not erased".into()),
                _ => (),
            }
            let holds_something = self.type_of(value) != Type::UNIT;
            self.check(holds_something, || format!("{value:?}, which holds nothing, is used"));
        });
        if let Expr::Jump { cont, .. } = &definition.exprs[expr]
            && *cont != ContId::RETURN
        {
            let in_scope = self.conts.get(cont).is_some_and(|scope| self.is_within(expr, *scope));
            self.check(in_scope, || format!("{cont:?} is jumped to where it is not in scope"));
        }
    }

    fn check_types(&self, expr: ExprId) {
        let definition = self.definition;
        match &definition.exprs[expr] {
            Expr::Let { var, value, .. } => {
                self.check_prim(*var, value);
                let has_no_result =
                    matches!(value, Prim::Store { .. } | Prim::MemCopy { .. } | Prim::AtomicStore { .. });
                let typ = self.definition.vars[*var].typ;
                self.check(has_no_result == (typ == Type::UNIT), || format!("{var:?} is a `{typ}`"));
            },
            Expr::Call { result, callee, arguments, unwind, .. } => {
                self.check(unwind.is_none(), || "unwinding is lowered before validation".into());
                let Callee::Function(function) = callee else {
                    self.fail("closure calls and `resume` are lowered before validation".into())
                };
                let function_type = self.type_of(function);
                let TypeKind::Function(function_type) = function_type.kind() else {
                    self.fail(format!("{result:?} calls a value of type `{function_type}`"))
                };
                let count_matches = function_type.parameters.len() == arguments.len();
                self.check(count_matches, || format!("{result:?} passes the wrong number of arguments"));
                for (i, (parameter, argument)) in function_type.parameters.iter().zip(arguments).enumerate() {
                    let argument = self.type_of(argument);
                    self.check(*parameter == argument, || {
                        format!("argument {i} of {result:?} is a `{argument}` but a `{parameter}` is expected")
                    });
                }
                let result_type = &definition.vars[*result].typ;
                self.check(function_type.return_type == *result_type, || {
                    format!("{result:?} is a `{result_type}` but its callee returns a `{}`", function_type.return_type)
                });
            },
            Expr::Jump { cont, arguments } => {
                let expected = match *cont {
                    ContId::RETURN => {
                        let returned = definition.typ.function_return_type().filter(|_| !definition.is_global());
                        let returned = *returned.unwrap_or(&definition.typ);
                        if returned == Type::UNIT { Vec::new() } else { vec![returned] }
                    },
                    cont => definition.conts[cont].parameters.iter().map(|var| definition.vars[*var].typ).collect(),
                };
                let actual: Vec<Type> = arguments.iter().map(|argument| self.type_of(argument)).collect();
                self.check(expected == actual, || format!("{cont:?} is passed {actual:?} but expects {expected:?}"));
            },
            Expr::If { condition, .. } => {
                let typ = self.type_of(condition);
                self.check(typ == Type::BOOL, || format!("an `if` branches on a `{typ}`"));
            },
            Expr::Switch { value, .. } => {
                let typ = self.type_of(value);
                let is_integer = matches!(typ.kind(), TypeKind::Primitive(PrimitiveType::Int(_) | PrimitiveType::Char));
                self.check(is_integer, || format!("a `switch` branches on a `{typ}`"));
            },
            Expr::Handle { .. } => self.fail("handlers are lowered before validation".into()),
            Expr::LetCont { conts, .. } => self.check(!conts.is_empty(), || "a `LetCont` defines nothing".into()),
            Expr::Unreachable => (),
        }
    }

    fn check_prim(&self, var: Var, prim: &Prim) {
        let result = &self.definition.vars[var].typ;
        let expect = |actual: &Type, expected: &Type, what: &str| {
            self.check(actual == expected, || format!("{what} of {var:?} is a `{actual}`, expected a `{expected}`"));
        };
        let expect_that = |holds: bool, what: &str| self.check(holds, || format!("{what} in {var:?}"));
        let pointer = |value: &Value, what: &str| expect(&self.type_of(value), &Type::POINTER, what);

        match prim {
            Prim::Binary(op, a, b) => {
                use BinaryOp::*;
                let (a, b) = (self.type_of(a), self.type_of(b));
                expect(&b, &a, "the second operand");
                let is_valid = match op {
                    AddInt | SubInt | MulInt | TrappingAddInt | TrappingSubInt | TrappingMulInt | BitwiseAnd
                    | BitwiseOr | BitwiseXor | BitwiseShl | BitwiseShr | OverflowingAddInt | OverflowingSubInt
                    | OverflowingMulInt => a.is_int(),
                    AddFloat | SubFloat | MulFloat | DivFloat | ModFloat | LessFloat | EqFloat => a.is_float(),
                    DivSigned | ModSigned | LessSigned => a.is_signed_int(),
                    DivUnsigned | ModUnsigned => a.is_unsigned_int(),
                    LessUnsigned => a.is_unsigned_int() || a == Type::CHAR,
                    EqInt => a.can_be_compared_for_equality(),
                };
                expect_that(is_valid, "an operand of the wrong type");
                match op {
                    LessSigned | LessUnsigned | LessFloat | EqInt | EqFloat => {
                        expect(result, &Type::BOOL, "the result")
                    },
                    OverflowingAddInt | OverflowingSubInt | OverflowingMulInt => {
                        expect(result, &Type::tuple(vec![a, Type::BOOL]), "the result");
                    },
                    _ => expect(result, &a, "the result"),
                }
            },
            Prim::Unary(op, value) => {
                let value = self.type_of(value);
                let (is_valid, result_is_valid) = match op {
                    UnaryOp::BitwiseNot => (value.is_int(), *result == value),
                    UnaryOp::SignExtend => (value.is_signed_int(), result.is_int()),
                    UnaryOp::ZeroExtend => {
                        (value.is_unsigned_int() || value == Type::BOOL || value == Type::CHAR, result.is_int())
                    },
                    UnaryOp::SignedToFloat => (value.is_signed_int(), result.is_float()),
                    UnaryOp::UnsignedToFloat => (value.is_unsigned_int(), result.is_float()),
                    UnaryOp::FloatToSigned => (value.is_float(), result.is_signed_int()),
                    UnaryOp::FloatToUnsigned => (value.is_float(), result.is_unsigned_int()),
                    UnaryOp::FloatPromote | UnaryOp::FloatDemote => (value.is_float(), result.is_float()),
                    UnaryOp::Truncate => (value.can_be_used_as_integer(), result.can_be_used_as_integer()),
                    UnaryOp::Deref => (value == Type::POINTER, true),
                    // Another name for a value is replaced by that value
                    UnaryOp::Transmute => (value != *result, true),
                };
                expect_that(is_valid, "an operand of the wrong type");
                expect_that(result_is_valid, "a result of the wrong type");
            },
            Prim::MakeTuple(elements) => {
                let actual = Type::tuple(elements.iter().map(|element| self.type_of(element)).collect());
                expect(&actual, &self.program.types.unfold(result), "the tuple");
            },
            Prim::MakeArray(elements) => {
                let TypeKind::Array { length, element } = result.kind() else {
                    self.fail(format!("the array {var:?} is a `{result}`"))
                };
                expect_that(*length == Type::u32(elements.len() as u32), "the wrong number of elements");
                elements.iter().for_each(|value| expect(&self.type_of(value), element, "an element"));
            },
            Prim::IndexTuple { tuple, index } => {
                let tuple = self.program.types.unfold(&self.type_of(tuple));
                let TypeKind::Tuple(fields) = &tuple.kind() else {
                    self.fail(format!("{var:?} takes a field of a `{tuple}`"))
                };
                expect_that((*index as usize) < fields.len(), "a field which does not exist");
                expect(result, &fields[*index as usize], "the field");
            },
            Prim::MakeBytes(_)
            | Prim::UnwindMarker
            | Prim::StackAlloc { .. }
            | Prim::StackAllocUninit(_)
            | Prim::AllocShared(_)
            | Prim::GlobalAddress(_) => {
                expect(result, &Type::POINTER, "the result");
            },
            Prim::StackAllocBytes(size) => {
                expect(&self.type_of(size), &Type::USZ, "the size");
                expect(result, &Type::POINTER, "the result");
            },
            Prim::MemCopy { destination, source, size } => {
                pointer(destination, "the destination");
                pointer(source, "the source");
                expect(&self.type_of(size), &Type::USZ, "the size");
                expect(result, &Type::UNIT, "the result");
            },
            Prim::PointerOffset { pointer: base, offset } => {
                pointer(base, "the pointer");
                expect(&self.type_of(offset), &Type::USZ, "the offset");
                expect(result, &Type::POINTER, "the result");
            },
            Prim::Store { pointer: target, .. } | Prim::AtomicStore { pointer: target, .. } => {
                pointer(target, "the pointer");
                expect(result, &Type::UNIT, "the result");
            },
            Prim::GetFieldPtr { struct_ptr, struct_type, index } => {
                pointer(struct_ptr, "the pointer");
                expect(result, &Type::POINTER, "the result");
                let fields = match self.program.types.unfold(struct_type).kind() {
                    TypeKind::Tuple(fields) => fields.len(),
                    _ => self.fail(format!("{var:?} points into a field of a `{struct_type}`")),
                };
                expect_that((*index as usize) < fields, "a field which does not exist");
            },
            Prim::AtomicLoad { pointer: target, .. }
            | Prim::AtomicRmw { pointer: target, .. }
            | Prim::AtomicCmpxchg { pointer: target, .. } => pointer(target, "the pointer"),
            Prim::Extern(_) => (),
            Prim::PackClosure { .. } | Prim::ClosureEnvironment(_) => {
                self.fail(format!("the closure {var:?} was not lowered"))
            },
            Prim::LookupEvidence { .. }
            | Prim::RestEvidence { .. }
            | Prim::MakeEvidence(_)
            | Prim::ReadCapabilities(_)
            | Prim::EvidenceInto(_) => {
                self.fail(format!("the evidence {var:?} was not lowered"))
            },
            Prim::Instantiate(..) | Prim::SizeOf(_) | Prim::ArrayLen(_) => {
                self.fail(format!("{var:?} still depends on generics"))
            },
            Prim::ReifyResume => self.fail("handlers are lowered before validation".into()),
            Prim::Undefined => (),
        }
    }
}

// Only validation asks these
impl Type {
    /// True if the underlying representation of this type can be treated as an integer,
    /// often for casting intrinsics.
    fn can_be_used_as_integer(&self) -> bool {
        matches!(self.kind(), TypeKind::Primitive(PrimitiveType::Int(_) | PrimitiveType::Bool | PrimitiveType::Char))
    }

    fn can_be_compared_for_equality(&self) -> bool {
        self.can_be_used_as_integer() || *self == Type::POINTER
    }

    fn is_int(&self) -> bool {
        matches!(self.kind(), TypeKind::Primitive(PrimitiveType::Int(_)))
    }

    fn is_float(&self) -> bool {
        matches!(self.kind(), TypeKind::Primitive(PrimitiveType::Float(_)))
    }

    fn is_unsigned_int(&self) -> bool {
        match self.kind() {
            TypeKind::Primitive(PrimitiveType::Int(kind)) => !kind.is_signed(),
            _ => false,
        }
    }
}
