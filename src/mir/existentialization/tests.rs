//! This module checks that the layouts existentialization computes at runtime from type infos
//! match the layouts of the same types once their type arguments are substituted in.
use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::{
    iterator_extensions::mapvec,
    lexer::token::{FloatKind, IntegerKind},
    mir::{
        BinaryOp, Definition, DefinitionKind, Expr, FunctionType, Prim, Program, Type, UnaryOp, Value, Var,
        existentialization::{Shared, builder::FunctionBuilder, types::Types},
        named::TypeTable,
        resolve::LetsCache,
    },
};

#[derive(Debug, Clone, PartialEq)]
enum Constant {
    Int(u64),
    Tuple(Vec<Constant>),
    /// A byte offset into the type info table
    Pointer(u64),
}

impl Constant {
    fn int(&self) -> u64 {
        match self {
            Constant::Int(n) => *n,
            other => panic!("{other:?} is not an integer"),
        }
    }
}

/// The size of a `(size, align, id, drop)` type info with 8-byte pointers
const TYPE_INFO_SIZE: u64 = 32;

/// Evaluates the `value` in `definition`, which may only use arithmetic and tuples. Its
/// parameter points to a type info table of the type infos in `parameter`.
fn evaluate(definition: &Definition, value: &Value, parameter: &Constant) -> Constant {
    let mut values: FxHashMap<Var, Constant> = FxHashMap::default();
    let mut expr = definition.body;
    while let Expr::Let { var, value, rest } = &definition.exprs[expr] {
        let get = |value: &Value| match value {
            Value::Integer(constant) => Constant::Int(constant.as_u64()),
            // The drop of a type, which is the same for every type here
            Value::Definition(_) => Constant::Int(0),
            Value::Var(var) if definition.parameters.contains(var) => Constant::Pointer(0),
            Value::Var(var) => values.get(var).cloned().unwrap_or_else(|| panic!("{var:?} not evaluated")),
            other => panic!("cannot evaluate `{other:?}`"),
        };
        let binary = |a: &Value, b: &Value, f: fn(u64, u64) -> u64| Constant::Int(f(get(a).int(), get(b).int()));
        let result = match value {
            Prim::IndexTuple { tuple, index } => match get(tuple) {
                Constant::Tuple(fields) => fields[*index as usize].clone(),
                other => panic!("{other:?} is not a tuple"),
            },
            Prim::MakeTuple(fields) => Constant::Tuple(mapvec(fields, get)),
            Prim::PointerOffset { pointer, offset } => match get(pointer) {
                Constant::Pointer(base) => Constant::Pointer(base + get(offset).int()),
                other => panic!("{other:?} is not a pointer"),
            },
            Prim::Unary(UnaryOp::Deref, pointer) => match (get(pointer), parameter) {
                (Constant::Pointer(offset), Constant::Tuple(infos)) => {
                    let info = infos[(offset / TYPE_INFO_SIZE) as usize].clone();
                    match info {
                        Constant::Tuple(fields) => fields[(offset % TYPE_INFO_SIZE / 8) as usize].clone(),
                        other => panic!("{other:?} is not a type info"),
                    }
                },
                other => panic!("cannot load from {other:?}"),
            },
            Prim::Binary(op, a, b) => match op {
                BinaryOp::AddInt => binary(a, b, u64::wrapping_add),
                BinaryOp::SubInt => binary(a, b, u64::wrapping_sub),
                BinaryOp::MulInt => binary(a, b, u64::wrapping_mul),
                BinaryOp::BitwiseAnd => binary(a, b, |a, b| a & b),
                BinaryOp::BitwiseOr => binary(a, b, |a, b| a | b),
                BinaryOp::BitwiseXor => binary(a, b, |a, b| a ^ b),
                BinaryOp::BitwiseShl => binary(a, b, |a, b| a.wrapping_shl(b as u32)),
                BinaryOp::BitwiseShr => binary(a, b, |a, b| a.wrapping_shr(b as u32)),
                BinaryOp::LessUnsigned => binary(a, b, |a, b| (a < b) as u64),
                other => panic!("cannot evaluate `{other:?}`"),
            },
            Prim::Unary(UnaryOp::BitwiseNot, a) => Constant::Int(!get(a).int()),
            Prim::Unary(UnaryOp::ZeroExtend, a) => get(a),
            other => panic!("cannot evaluate `{other:?}`"),
        };
        values.insert(*var, result);
        expr = *rest;
    }
    match value {
        Value::Var(var) => values[var].clone(),
        Value::Integer(constant) => Constant::Int(constant.as_u64()),
        other => panic!("cannot evaluate `{other:?}`"),
    }
}

/// The type info of `typ` computed by `shared` with `bindings` given at runtime
fn type_info(shared: &Shared, typ: &Type, bindings: &[Type]) -> Constant {
    let needed = mapvec(0..bindings.len() as u32, |generic| generic);
    let name = Arc::new("test".to_string());
    let id = crate::mir::types::next_definition_id();
    let mut builder = FunctionBuilder::new(shared, name, id, DefinitionKind::Function, Type::UNIT, &needed);
    let table = builder.push_parameter(Type::POINTER);
    builder.set_metadata(table, &[]);
    let info = builder.type_info(typ, false);

    // Returned so it is not removed as unused
    let definition = builder.finish_returning(info);

    // The concrete bindings' own type infos, which need no runtime information
    let concrete = mapvec(bindings, |binding| type_info(shared, binding, &[]));
    evaluate(&definition, &info, &Constant::Tuple(concrete))
}

fn shared(program: &Program, reserved: FxHashMap<usize, usize>) -> Shared<'_> {
    let lets = Box::leak(Box::new(LetsCache::new(program)));
    let glue = Box::leak(Box::new(Program::default().add_drop_glue(Type::tuple(Vec::new()))));
    Shared::new(lets, Default::default(), Types::new(&program.types, 8, reserved), glue)
}

fn function(arity: usize, environment: Type) -> Type {
    let parameters = vec![Type::UNIT; arity];
    Type::from(FunctionType { parameters, environment, return_type: Type::UNIT })
}

#[test]
fn runtime_layouts_match_static_layouts() {
    let program = Program::default();
    let reserved = [(1, 2)].into_iter().collect();
    let shared = shared(&program, reserved);

    let (g0, g1) = (Type::generic(0), Type::generic(1));
    let templates = [
        Type::tuple(vec![g0.clone(), Type::int(IntegerKind::U8), g1.clone()]),
        Type::tuple(vec![
            Type::int(IntegerKind::U8),
            Type::tuple(vec![g0.clone(), Type::int(IntegerKind::U16)]),
            g1.clone(),
        ]),
        Type::tuple(vec![
            Type::tag_type(),
            Type::union(vec![
                Type::tuple(vec![Type::int(IntegerKind::U8)]),
                Type::tuple(vec![g0.clone(), g1.clone()]),
                Type::tuple(vec![Type::int(IntegerKind::U32)]),
            ]),
        ]),
        Type::tuple(vec![g0.clone()]),
        Type::tuple(vec![g0.clone(), g1.clone()]),
        Type::array_with_length(Type::u32(3), Type::tuple(vec![g0.clone(), Type::BOOL])),
        function(1, Type::tuple(vec![g0.clone(), Type::POINTER])),
        function(1, g1.clone()),
    ];
    let bindings = [
        Type::int(IntegerKind::U8),
        Type::int(IntegerKind::U16),
        Type::int(IntegerKind::U64),
        Type::CHAR,
        Type::BOOL,
        Type::POINTER,
        Type::UNIT,
        Type::float(FloatKind::F32),
        Type::tuple(Vec::new()),
        Type::NO_CLOSURE_ENV,
        Type::tuple(vec![Type::int(IntegerKind::U8), Type::int(IntegerKind::U64)]),
        Type::tuple(vec![Type::int(IntegerKind::U16), Type::int(IntegerKind::U8), Type::int(IntegerKind::U8)]),
        Type::array_with_length(Type::u32(3), Type::int(IntegerKind::U16)),
        Type::union(vec![
            Type::tuple(vec![Type::int(IntegerKind::U8)]),
            Type::tuple(vec![Type::int(IntegerKind::U32), Type::CHAR]),
        ]),
        function(1, Type::tuple(vec![Type::int(IntegerKind::U32)])),
    ];

    for template in &templates {
        for first in &bindings {
            for second in &bindings {
                let arguments = vec![first.clone(), second.clone()];
                let substituted = template.substitute(&arguments);
                let expected = type_info(&shared, &substituted, &[]);
                let actual = type_info(&shared, template, &arguments);
                assert_eq!(actual, expected, "the layout of `{template}` with `{first}` and `{second}`");
            }
        }
    }
}

#[test]
fn nat_generic_array_lengths() {
    let program = Program::default();
    let shared = shared(&program, Default::default());
    let template = Type::array_with_length(Type::generic(0), Type::tuple(vec![Type::generic(1), Type::BOOL]));
    for length in [0, 1, 5] {
        for element in [Type::int(IntegerKind::U8), Type::int(IntegerKind::U32), Type::tuple(Vec::new())] {
            let arguments = vec![Type::u32(length), element];
            let expected = type_info(&shared, &template.substitute(&arguments), &[]);
            let actual = type_info(&shared, &template, &arguments);
            assert_eq!(actual, expected, "the layout of `{template}` with {arguments:?}");
        }
    }
}

#[test]
fn plain_functions_are_closures_over_an_empty_environment() {
    let named = TypeTable::default();
    let types = Types::new(&named, 8, [(1, 1)].into_iter().collect());
    let plain = function(1, Type::NO_CLOSURE_ENV);
    let closure = function(1, Type::UNIT);
    assert_eq!(types.static_layout(&plain), types.static_layout(&closure));
}

#[test]
fn runtime_layouts_of_named_types_match_static_layouts() {
    use crate::mir::types::next_type_id;
    let program = Program::default();
    let declare = |name: &str, body: Type| {
        let id = next_type_id();
        let name = Arc::new(name.to_string());
        program.types.declare(id, name.clone(), 2);
        program.types.define(id, body);
        move |args: Vec<Type>| Type::named(id, name.clone(), args)
    };
    let (g0, g1) = (Type::generic(0), Type::generic(1));
    let pair = declare("Pair", Type::tuple(vec![g0.clone(), Type::int(IntegerKind::U8), g1.clone()]));
    let either = declare(
        "Either",
        Type::tuple(vec![
            Type::tag_type(),
            Type::union(vec![Type::tuple(vec![g0.clone()]), Type::tuple(vec![g1.clone()])]),
        ]),
    );
    let shared = shared(&program, Default::default());

    let templates = [
        pair(vec![g0.clone(), g1.clone()]),
        either(vec![g1.clone(), Type::int(IntegerKind::U32)]),
        // A named type holding another
        pair(vec![either(vec![g0.clone(), Type::BOOL]), g1.clone()]),
    ];
    let bindings = [
        Type::int(IntegerKind::U8),
        Type::int(IntegerKind::U64),
        Type::UNIT,
        Type::tuple(vec![Type::int(IntegerKind::U16), Type::int(IntegerKind::U8)]),
        pair(vec![Type::CHAR, Type::int(IntegerKind::U32)]),
    ];
    for template in &templates {
        for first in &bindings {
            for second in &bindings {
                let arguments = vec![first.clone(), second.clone()];
                let expected = type_info(&shared, &template.substitute(&arguments), &[]);
                let actual = type_info(&shared, template, &arguments);
                assert_eq!(actual, expected, "the layout of `{template}` with `{first}` and `{second}`");
            }
        }
    }
}
