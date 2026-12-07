//! This module implements atomic operations on values whose size is only known at runtime. Each
//! calls a helper which switches on the size to the atomic instruction of that width.

use crate::{
    iterator_extensions::mapvec,
    lexer::token::IntegerKind,
    mir::{
        AtomicOrdering, AtomicRmwOp, ContId, ContKind, Definition, DefinitionId, Expr, Prim, Type, UnaryOp, Value,
        edit::{Binding, bind, new_definition},
        existentialization::builder::{FunctionBuilder, Op, usz_value},
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AtomicOperation {
    Load(AtomicOrdering),
    Store(AtomicOrdering),
    Rmw(AtomicRmwOp, AtomicOrdering),
    Cmpxchg(AtomicOrdering, AtomicOrdering),
}

/// How many operands an atomic operation takes besides its pointer, and whether it has a result
fn atomic_signature(operation: AtomicOperation) -> (usize, bool) {
    match operation {
        AtomicOperation::Load(_) => (0, true),
        AtomicOperation::Store(_) => (1, false),
        AtomicOperation::Rmw(..) => (1, true),
        AtomicOperation::Cmpxchg(..) => (2, true),
    }
}

impl FunctionBuilder<'_> {
    /// Perform `operation` on the `size` bytes at `pointer`, with `operands` given by address
    pub(crate) fn call_atomic(
        &mut self, operation: AtomicOperation, pointer: Value, size: Op, operands: Vec<Value>, result_type: &Type,
    ) -> Value {
        let (_, has_result) = atomic_signature(operation);
        let mut arguments = vec![pointer, usz_value(size)];
        arguments.extend(operands);
        let slot = has_result.then(|| self.slot(result_type));
        arguments.extend(slot);
        let function = Value::Definition(self.shared.helper(operation));
        let unit = self.call(function, arguments, Type::UNIT);
        slot.unwrap_or(unit)
    }
}

/// `fn (pointer: Pointer) (size: Usz) (operands: Pointer..) (result: Pointer) -> Unit`
pub(super) fn helper(operation: AtomicOperation, id: DefinitionId, ptr_size: u32) -> Definition {
    let (operand_count, has_result) = atomic_signature(operation);
    let mut parameters = vec![Type::POINTER, Type::USZ];
    parameters.extend(std::iter::repeat_n(Type::POINTER, operand_count + has_result as usize));
    let (mut definition, parameters) = new_definition("atomic", 0, parameters, Type::NO_CLOSURE_ENV, Type::UNIT);
    definition.id = id;
    let parameter = |index: usize| parameters[index];
    let (pointer, size) = (parameter(0), parameter(1));
    let result_pointer = has_result.then(|| parameter(2 + operand_count));
    let operand_pointers = mapvec(0..operand_count, |index| parameter(2 + index));

    let exit = definition.new_cont(ContKind::Join, Vec::new());
    let returned = definition.push(Expr::Jump { cont: ContId::RETURN, arguments: vec![Value::Unit] });
    definition.conts[exit].body = Some(returned);

    // One case per width, each running the operation on an integer of that width
    let mut cases = Vec::new();
    for kind in [IntegerKind::U8, IntegerKind::U16, IntegerKind::U32, IntegerKind::U64] {
        let int = Type::int(kind);
        let mut bindings = Vec::new();
        let mut emit =
            |definition: &mut Definition, value: Prim, typ: Type| bind(definition, &mut bindings, typ, value);
        let operands =
            mapvec(&operand_pointers, |operand| emit(&mut definition, Prim::Unary(UnaryOp::Deref, *operand), int));
        let (value, result_type) = match operation {
            AtomicOperation::Load(ordering) => (Prim::AtomicLoad { pointer, ordering }, int),
            AtomicOperation::Store(ordering) => {
                (Prim::AtomicStore { pointer, value: operands[0], ordering }, Type::UNIT)
            },
            AtomicOperation::Rmw(op, ordering) => (Prim::AtomicRmw { op, pointer, value: operands[0], ordering }, int),
            AtomicOperation::Cmpxchg(success, failure) => {
                let (expected, desired) = (operands[0], operands[1]);
                (Prim::AtomicCmpxchg { pointer, expected, desired, success, failure }, int)
            },
        };
        let result = emit(&mut definition, value, result_type);
        if let Some(result_pointer) = result_pointer {
            emit(&mut definition, Prim::Store { pointer: result_pointer, value: result }, Type::UNIT);
        }
        let jump = definition.push(Expr::Jump { cont: exit, arguments: Vec::new() });
        cases.push((kind.size_in_bytes(ptr_size) as u64, definition.prepend(bindings, jump)));
    }

    let width = definition.new_var(Type::int(IntegerKind::U32));
    let default = definition.push(Expr::Unreachable);
    let switch = definition.push(Expr::Switch { value: Value::Var(width), cases, default });
    let truncate = Binding::Let(width, Prim::Unary(UnaryOp::Truncate, size));
    let switch = definition.prepend(vec![truncate], switch);
    definition.body = definition.push(Expr::LetCont { conts: vec![exit], rest: switch });
    definition
}
