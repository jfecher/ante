//! Backend-neutral constant evaluation of globals.
//!
//! A [Definition] which is a [global](DefinitionKind::Global) is a run of bindings which can each
//! be evaluated at compile time, ending by returning the value the global holds. This module
//! folds such a global into a [ConstantValue] tree without committing to any particular backend
//! representation, so each backend can render the result however it likes.

use crate::mir::TypeKind;
use rustc_hash::FxHashMap;

use crate::{
    lexer::token::{F64, FloatKind, IntegerKind},
    mir::types::PrimitiveType,
    mir::{
        Callee, ContId, Definition, DefinitionId, Expr, FloatConstant, IntConstant, Prim, Program, Type, UnaryOp,
        Value, Var,
    },
};

/// The constant value a global evaluates to. Variants cover exactly the instructions that are
/// constant-foldable in a global initializer.
#[derive(Debug, Clone)]
pub(crate) enum ConstantValue {
    Bool(bool),
    Char(char),
    Int(IntConstant),
    Float(FloatConstant),
    Tuple {
        fields: Vec<ConstantValue>,
        #[cfg_attr(not(feature = "llvm"), allow(unused))]
        typ: Type,
    },
    Array {
        elements: Vec<ConstantValue>,
        #[cfg(feature = "llvm")]
        element_type: Type,
    },
    /// The bytes of a string literal in immutable static storage
    Bytes(Vec<u8>),
    /// A reference to a global or function
    Definition(DefinitionId),
    /// An external symbol
    Extern {
        name: String,
        typ: Type,
    },
    /// A value of a `shared type`
    Shared {
        value: Box<ConstantValue>,
        typ: Type,
        cell: SharedCell,
    },
    /// A value of `typ` whose bytes are all zero
    Zeroed {
        typ: Type,
    },
    /// A pointer of type `typ` with the address `bits`
    IntToPtr {
        bits: u64,
        typ: Type,
    },
    /// The low bytes of `pointer` as an integer no wider than a Usz
    PtrToInt {
        pointer: Box<ConstantValue>,
        kind: IntegerKind,
    },
    /// `value` of type `from` with its bytes reinterpreted as a `to`
    Reinterpret {
        value: Box<ConstantValue>,
        from: Type,
        to: Type,
    },
}

/// Used so that a global folded into another keeps its original pointer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SharedCell {
    /// The global whose initializer allocates the cell
    pub(crate) global: DefinitionId,

    /// Numbers `global`'s cells in the order they are evaluated
    pub(crate) index: u32,
}

/// Fold a global definition into a [ConstantValue]. Panics if the definition contains anything
/// which cannot be evaluated at compile time, since such a global is a function by now.
pub(crate) fn evaluate_global(program: &Program, global: &Definition, ptr_size: u32) -> ConstantValue {
    let mut next_cell = SharedCell { global: global.id, index: 0 };
    let value = evaluate_body(program, global, FxHashMap::default(), &mut next_cell, ptr_size);
    value.unwrap_or_else(|| panic!("the global `{}` holds nothing", global.name))
}

type Values = FxHashMap<Var, ConstantValue>;

/// Evaluates the body of a definition to the value it returns, if any, given the values of its
/// parameters.
fn evaluate_body(
    program: &Program, definition: &Definition, mut values: Values, next_cell: &mut SharedCell, ptr_size: u32,
) -> Option<ConstantValue> {
    let mut expr = definition.body;
    loop {
        match &definition.exprs[expr] {
            Expr::Let { var, value, rest } => {
                let value = evaluate_prim(program, definition, *var, value, &values, next_cell, ptr_size);
                values.insert(*var, value);
                expr = *rest;
            },
            // Constructor-style calls appear in implicit globals. The callee can be evaluated
            // at compile time as well, so evaluate its body with the arguments as its parameters.
            Expr::Call { result, callee: Callee::Function(function), arguments, rest, .. } => {
                let ConstantValue::Definition(callee_id) = constant_value(*function, &values) else {
                    panic!("`{}` calls a function which is not known at compile time", definition.name)
                };
                let callee = program.definitions.get(&callee_id).unwrap_or_else(|| {
                    panic!("`{}` calls {callee_id}, which is not defined in this program", definition.name)
                });
                let arguments = arguments.iter().map(|argument| constant_value(*argument, &values));
                let callee_values = callee.parameters.iter().copied().zip(arguments).collect();
                if let Some(value) = evaluate_body(program, callee, callee_values, next_cell, ptr_size) {
                    values.insert(*result, value);
                }
                expr = *rest;
            },
            Expr::LetCont { rest, .. } => expr = *rest,
            Expr::Jump { cont, arguments } if *cont == ContId::RETURN => {
                return arguments.first().map(|argument| constant_value(*argument, &values));
            },
            Expr::Jump { cont, arguments } => {
                let cont = &definition.conts[*cont];
                for (parameter, argument) in cont.parameters.iter().zip(arguments) {
                    let argument = constant_value(*argument, &values);
                    values.insert(*parameter, argument);
                }
                expr = cont.body.expect("a local continuation has a body");
            },
            _ => panic!("`{}` cannot be evaluated at compile time", definition.name),
        }
    }
}

fn constant_value(value: Value, values: &Values) -> ConstantValue {
    match value {
        Value::Bool(b) => ConstantValue::Bool(b),
        Value::Char(c) => ConstantValue::Char(c),
        Value::Integer(constant) => ConstantValue::Int(constant),
        Value::Float(constant) => ConstantValue::Float(constant),
        Value::Var(var) => values.get(&var).cloned().unwrap_or_else(|| panic!("constant value not cached: {var:?}")),
        Value::Definition(id) => ConstantValue::Definition(id),
        Value::Unit => unreachable!("unit values are erased before codegen"),
    }
}

fn evaluate_prim(
    program: &Program, definition: &Definition, var: Var, prim: &Prim, values: &Values, next_cell: &mut SharedCell,
    ptr_size: u32,
) -> ConstantValue {
    let result_type = &definition.vars[var].typ;
    match prim {
        Prim::MakeTuple(fields) => ConstantValue::Tuple {
            fields: fields.iter().map(|f| constant_value(*f, values)).collect(),
            typ: *result_type,
        },
        Prim::MakeArray(elements) => ConstantValue::Array {
            elements: elements.iter().map(|e| constant_value(*e, values)).collect(),
            #[cfg(feature = "llvm")]
            element_type: match result_type.kind() {
                TypeKind::Array { element, .. } => *element,
                other => panic!("MakeArray result type is not an array: {other}"),
            },
        },
        Prim::IndexTuple { tuple, index } => {
            // Clone only the field
            if let Value::Var(var) = tuple
                && let Some(ConstantValue::Tuple { fields, .. }) = values.get(var)
            {
                return fields[*index as usize].clone();
            }
            let tuple_type = program.type_of(definition, tuple);
            let tuple = constant_value(*tuple, values);
            index_tuple(program, tuple, &tuple_type, *index as usize, result_type, ptr_size)
        },
        Prim::MakeBytes(bytes) => ConstantValue::Bytes(bytes.clone()),
        Prim::Unary(UnaryOp::Transmute, value) => {
            let from = program.type_of(definition, value);
            let value = constant_value(*value, values);
            let mut image = Image::new(program, ptr_size);
            let folded = image.write(&value, &from, 0).and_then(|()| image.read(result_type, 0));
            folded.unwrap_or_else(|| ConstantValue::Reinterpret { value: Box::new(value), from, to: *result_type })
        },
        Prim::Extern(name) => ConstantValue::Extern { name: name.clone(), typ: *result_type },
        // Never read, such as the payload of a sum type's variant without fields
        Prim::Undefined => ConstantValue::Zeroed { typ: *result_type },
        Prim::AllocShared(value) => {
            let typ = program.type_of(definition, value);
            let cell = *next_cell;
            next_cell.index += 1;
            ConstantValue::Shared { value: Box::new(constant_value(*value, values)), typ, cell }
        },
        other => panic!("Unsupported primitive in global initializer: {other:?}"),
    }
}

/// True if `value` can be emitted as a C static initializer, which must be a constant expression
pub(crate) fn is_c_constant(value: &ConstantValue, program: &Program, ptr_size: u32) -> bool {
    match value {
        ConstantValue::PtrToInt { .. } | ConstantValue::Reinterpret { .. } => false,
        // A function's address is constant but reading an extern variable is not
        ConstantValue::Extern { typ, .. } => matches!(typ.kind(), TypeKind::Function(_)),
        ConstantValue::Definition(id) => !reads_global(*id, program, ptr_size),
        other => other.children().iter().all(|v| is_c_constant(v, program, ptr_size)),
    }
}

/// Collect into `out` every other global variable this value reads by value.
/// These are the globals whose runtime initialization must precede this one's. Functions are skipped.
pub(crate) fn referenced_globals(value: &ConstantValue, program: &Program, ptr_size: u32, out: &mut Vec<DefinitionId>) {
    if let ConstantValue::Definition(id) = value
        && reads_global(*id, program, ptr_size)
    {
        out.push(*id);
    }
    value.children().iter().for_each(|v| referenced_globals(v, program, ptr_size, out));
}

/// True if using `id` reads a global's stored value
fn reads_global(id: DefinitionId, program: &Program, ptr_size: u32) -> bool {
    program.definitions.get(&id).is_some_and(Definition::is_global) && shared_address(program, id, ptr_size).is_none()
}

/// The value of the global `id` if it is the address of its own shared value, which is known statically
pub(crate) fn shared_address(program: &Program, id: DefinitionId, ptr_size: u32) -> Option<ConstantValue> {
    let global = program.definitions.get(&id).filter(|definition| definition.is_global())?;
    let value = evaluate_global(program, global, ptr_size);
    matches!(value, ConstantValue::Shared { .. }).then_some(value)
}

impl ConstantValue {
    fn children(&self) -> &[ConstantValue] {
        match self {
            ConstantValue::Tuple { fields: values, .. } | ConstantValue::Array { elements: values, .. } => values,
            ConstantValue::Shared { value, .. } | ConstantValue::Reinterpret { value, .. } => {
                std::slice::from_ref(value)
            },
            ConstantValue::PtrToInt { pointer, .. } => std::slice::from_ref(pointer),
            _ => &[],
        }
    }
}

/// Field `index` of the constant `tuple`
fn index_tuple(
    program: &Program, tuple: ConstantValue, tuple_type: &Type, index: usize, field_type: &Type, ptr_size: u32,
) -> ConstantValue {
    match tuple {
        ConstantValue::Definition(id) if program.definitions.get(&id).is_some_and(Definition::is_global) => {
            let tuple = evaluate_global(program, &program.definitions[&id], ptr_size);
            index_tuple(program, tuple, tuple_type, index, field_type, ptr_size)
        },
        ConstantValue::Tuple { mut fields, .. } => fields.swap_remove(index),
        ConstantValue::Zeroed { .. } => ConstantValue::Zeroed { typ: *field_type },
        other => {
            let fields = program.types.fields(tuple_type);
            let offset = program.types.field_offsets(&fields, ptr_size)[index] as usize;
            let mut image = Image::new(program, ptr_size);
            let field = image.write(&other, tuple_type, 0).and_then(|()| image.read(field_type, offset));
            field.unwrap_or_else(|| panic!("cannot fold a field of {other:?} in a global initializer"))
        },
    }
}

/// The bytes of a constant being transmuted, with pointers kept symbolically. Unwritten bytes are zero.
struct Image<'a> {
    program: &'a Program,
    ptr_size: u32,
    bytes: Vec<u8>,
    pointers: std::collections::BTreeMap<usize, ConstantValue>,
}

impl<'a> Image<'a> {
    fn new(program: &'a Program, ptr_size: u32) -> Self {
        Self { program, ptr_size, bytes: Vec::new(), pointers: Default::default() }
    }

    fn field_offsets(&self, fields: &[Type]) -> Vec<u32> {
        self.program.types.field_offsets(fields, self.ptr_size)
    }

    fn write_bytes(&mut self, offset: usize, bytes: &[u8]) {
        if self.bytes.len() < offset + bytes.len() {
            self.bytes.resize(offset + bytes.len(), 0);
        }
        self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// The pointers overlapping `length` bytes at `offset`
    fn overlapping_pointers(&self, offset: usize, length: usize) -> impl Iterator<Item = (&usize, &ConstantValue)> {
        self.pointers.range(offset.saturating_sub(self.ptr_size as usize - 1)..offset + length)
    }

    fn read_bytes(&self, offset: usize, length: usize) -> Option<[u8; 8]> {
        if self.overlapping_pointers(offset, length).next().is_some() {
            return None;
        }
        let mut bytes = [0; 8];
        for (i, byte) in bytes.iter_mut().take(length).enumerate() {
            *byte = self.bytes.get(offset + i).copied().unwrap_or(0);
        }
        Some(bytes)
    }

    fn write(&mut self, value: &ConstantValue, typ: &Type, offset: usize) -> Option<()> {
        use PrimitiveType as P;
        match (value, self.program.types.unfold(typ).kind()) {
            (ConstantValue::Definition(id), _)
                if self.program.definitions.get(id).is_some_and(Definition::is_global) =>
            {
                let value = evaluate_global(self.program, &self.program.definitions[id], self.ptr_size);
                self.write(&value, typ, offset)?;
            },
            (ConstantValue::Zeroed { .. }, _) => (),
            (ConstantValue::Int(int), _) => {
                let size = int.kind().size_in_bytes(self.ptr_size) as usize;
                self.write_bytes(offset, &int.as_u64().to_le_bytes()[..size]);
            },
            (ConstantValue::Float(FloatConstant::F32(float)), _) => {
                self.write_bytes(offset, &(float.0 as f32).to_bits().to_le_bytes());
            },
            (ConstantValue::Float(FloatConstant::F64(float)), _) => {
                self.write_bytes(offset, &float.0.to_bits().to_le_bytes());
            },
            (ConstantValue::Bool(b), _) => self.write_bytes(offset, &[*b as u8]),
            (ConstantValue::Char(c), _) => self.write_bytes(offset, &[*c as u8]),
            (ConstantValue::Tuple { fields: values, .. }, TypeKind::Tuple(fields)) => {
                for ((value, field), field_offset) in values.iter().zip(fields.iter()).zip(self.field_offsets(fields)) {
                    self.write(value, field, offset + field_offset as usize)?;
                }
            },
            (ConstantValue::Array { elements, .. }, TypeKind::Array { element, .. }) => {
                let stride = self.program.types.stride(element, self.ptr_size) as usize;
                for (i, value) in elements.iter().enumerate() {
                    self.write(value, element, offset + i * stride)?;
                }
            },
            (ConstantValue::IntToPtr { bits, .. }, _) => {
                self.write_bytes(offset, &bits.to_le_bytes()[..self.ptr_size as usize]);
            },
            (ConstantValue::PtrToInt { pointer, kind }, _) if kind.size_in_bytes(self.ptr_size) == self.ptr_size => {
                self.pointers.insert(offset, (**pointer).clone());
            },
            (ConstantValue::Reinterpret { value, from, .. }, _) => self.write(value, from, offset)?,
            (_, TypeKind::Primitive(P::Pointer) | TypeKind::Function(_)) => {
                self.pointers.insert(offset, value.clone());
            },
            _ => return None,
        }
        Some(())
    }

    fn read(&self, typ: &Type, offset: usize) -> Option<ConstantValue> {
        use {IntConstant as I, PrimitiveType as P};
        Some(match self.program.types.unfold(typ).kind() {
            TypeKind::Primitive(P::Int(kind)) => {
                let size = kind.size_in_bytes(self.ptr_size) as usize;

                // TODO: This assumes the target is little-endian
                let mut pointers = self.overlapping_pointers(offset, size);
                if let Some((pointer_offset, pointer)) = pointers.next() {
                    let one_pointer = pointers.next().is_none();
                    return (*pointer_offset == offset && size <= self.ptr_size as usize && one_pointer)
                        .then(|| ConstantValue::PtrToInt { pointer: Box::new(pointer.clone()), kind: *kind });
                }
                let bits = u64::from_le_bytes(self.read_bytes(offset, size)?);
                ConstantValue::Int(match kind {
                    IntegerKind::U8 => I::U8(bits as u8),
                    IntegerKind::U16 => I::U16(bits as u16),
                    IntegerKind::U32 => I::U32(bits as u32),
                    IntegerKind::U64 => I::U64(bits),
                    IntegerKind::Usz => I::Usz(bits as usize),
                    IntegerKind::I8 => I::I8(bits as i8),
                    IntegerKind::I16 => I::I16(bits as i16),
                    IntegerKind::I32 => I::I32(bits as i32),
                    IntegerKind::I64 => I::I64(bits as i64),
                    IntegerKind::Isz => I::Isz(bits as isize),
                })
            },
            TypeKind::Primitive(P::Float(FloatKind::F32)) => {
                let bits = u32::from_le_bytes(self.read_bytes(offset, 4)?[..4].try_into().unwrap());
                ConstantValue::Float(FloatConstant::F32(F64(f32::from_bits(bits) as f64)))
            },
            TypeKind::Primitive(P::Float(FloatKind::F64)) => {
                let bits = u64::from_le_bytes(self.read_bytes(offset, 8)?);
                ConstantValue::Float(FloatConstant::F64(F64(f64::from_bits(bits))))
            },
            TypeKind::Primitive(P::Bool) => ConstantValue::Bool(self.read_bytes(offset, 1)?[0] != 0),
            TypeKind::Primitive(P::Char) => ConstantValue::Char(self.read_bytes(offset, 1)?[0] as char),
            TypeKind::Primitive(P::Pointer) | TypeKind::Function(_) => match self.pointers.get(&offset) {
                Some(pointer) if self.overlapping_pointers(offset, self.ptr_size as usize).count() == 1 => {
                    pointer.clone()
                },
                Some(_) => return None,
                None => match u64::from_le_bytes(self.read_bytes(offset, self.ptr_size as usize)?) {
                    0 => ConstantValue::Zeroed { typ: *typ },
                    bits => ConstantValue::IntToPtr { bits, typ: *typ },
                },
            },
            TypeKind::Tuple(fields) => {
                let offsets = self.field_offsets(fields);
                let fields = fields.iter().zip(offsets);
                let fields = fields.map(|(field, field_offset)| self.read(field, offset + field_offset as usize));
                ConstantValue::Tuple { fields: fields.collect::<Option<_>>()?, typ: *typ }
            },
            TypeKind::Array { length, element } => {
                let TypeKind::U32(length) = length.kind() else { return None };
                let stride = self.program.types.stride(element, self.ptr_size) as usize;
                let elements = (0..*length as usize).map(|i| self.read(element, offset + i * stride));
                ConstantValue::Array {
                    elements: elements.collect::<Option<_>>()?,
                    #[cfg(feature = "llvm")]
                    element_type: *element,
                }
            },
            _ => return None,
        })
    }
}
