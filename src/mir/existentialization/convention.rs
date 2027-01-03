//! This module defines the two calling conventions of existentialized code:
//! - The direct calling convention passes a pointer to the [TypeInfoTable] its callee needs, then
//!   its arguments, then a result pointer if the result is dynamic.
//! - The uniform calling convention, used by every function value, passes each argument by
//!   address, then the result pointer, then the function value's own address. A function value
//!   is `(code, type infos.., environment)`.

use crate::mir::TypeKind;
use crate::{
    lexer::token::IntegerKind,
    mir::{
        DefinitionId, FunctionType, Type,
        existentialization::{Shared, analysis::Kind, types::Types},
    },
};

// The direct calling convention

impl Shared<'_> {
    /// A parameter or result is passed by address when its type is indirect
    pub(super) fn by_address(&self, typ: &Type) -> bool {
        self.types.indirect(typ, false)
    }

    /// The type a passed parameter of type `typ` takes
    pub(super) fn parameter_type(&self, typ: &Type) -> Type {
        if self.by_address(typ) { Type::POINTER } else { self.types.lower(typ) }
    }

    /// Whether `id` writes its result through a pointer passed as its last parameter
    pub(super) fn has_result_slot(&self, id: DefinitionId) -> bool {
        matches!(self.kind(id), Kind::Function | Kind::ComputedGlobal) && self.by_address(&self.return_type(id))
    }

    /// Whether the direct calling convention of the function `target` differs from C's
    pub(super) fn needs_native_thunk(&self, target: DefinitionId) -> bool {
        let parameters = self.program.definitions[&target].parameter_types();
        parameters.iter().any(|typ| self.by_address(typ)) || self.has_result_slot(target)
    }
}

/// The type info table a definition takes as its first parameter. It starts with the
/// `(size, align, id, drop)` of each needed generic. Then for each precomputed layout it holds the
/// type's size, alignment mask, and, for a tuple or function value, the offset of each field.
///
/// Layouts are precomputed for the dynamic aggregates a definition uses. A direct caller
/// precomputes them so the callee need not.
pub(super) struct TypeInfoTable {
    pub(super) fields: Vec<Type>,
    /// The byte offset of each field
    pub(super) offsets: Vec<u32>,
    /// The index of the first field of each precomputed layout
    pub(super) key_fields: Vec<usize>,
}

/// The number of fields of a type info
pub(super) const TYPE_INFO_FIELDS: usize = 4;

/// The `(size, align, id, drop)` of a type. A type-level `U32` stores its value as its size.
pub(super) fn type_info_type() -> Type {
    Type::tuple(type_info_type_fields())
}

pub(super) fn type_info_type_fields() -> Vec<Type> {
    vec![Type::USZ, Type::USZ, Type::int(IntegerKind::U64), Type::POINTER]
}

impl Types<'_> {
    pub(super) fn table(&self, needed: usize, keys: &[Type]) -> TypeInfoTable {
        let mut fields = Vec::with_capacity(needed * TYPE_INFO_FIELDS + keys.len() * 2);
        for _ in 0..needed {
            fields.extend(type_info_type_fields());
        }
        let mut key_fields = Vec::with_capacity(keys.len());
        for key in keys {
            key_fields.push(fields.len());
            fields.extend(std::iter::repeat_n(Type::USZ, 2 + self.key_field_count(key)));
        }
        let offsets = self.output.field_offsets(&fields, self.ptr_size);
        TypeInfoTable { fields, offsets, key_fields }
    }

    /// The number of field offsets a type info table holds for the precomputed layout of `key`
    /// after its size and alignment
    pub(super) fn key_field_count(&self, key: &Type) -> usize {
        match self.named.unfold(key).kind() {
            TypeKind::Tuple(elements) => elements.len(),
            TypeKind::Function(function) => self.reserved(function.parameters.len()) + 2,
            _ => 0,
        }
    }
}

// The uniform calling convention

/// The code of a function value takes each argument by address followed by the result pointer
/// and its own address.
pub(super) fn existential_function_type(arity: usize) -> Type {
    Type::function(vec![Type::POINTER; arity + 2], Type::POINTER)
}

pub(super) fn arity(function: &Type) -> usize {
    match function.kind() {
        TypeKind::Function(function) => function.parameters.len(),
        other => panic!("existentialization: expected a function type, found `{other}`"),
    }
}

impl Types<'_> {
    /// A function value's code as a `Pointer`, reserved type infos, and environment
    pub(super) fn function_value_fields(&self, function: &FunctionType) -> Vec<Type> {
        let arity = function.parameters.len();
        let mut fields = vec![Type::POINTER];
        fields.extend(std::iter::repeat_n(type_info_type(), self.reserved(arity)));
        fields.push(function.environment);
        fields
    }

    /// A function value's code and reserved type infos, already lowered
    pub(super) fn function_value_prefix(&self, function: &FunctionType) -> Vec<Type> {
        let mut fields = self.function_value_fields(function);
        fields.truncate(self.reserved(function.parameters.len()) + 1);
        fields[0] = existential_function_type(function.parameters.len());
        fields
    }
}
