//! This module generates the globals which type infos of types without generics point to in
//! order to drop a value of the type. See [super::builder] for the drop of any other type.

use std::sync::Arc;

use crate::mir::{
    Definition, DefinitionId, DefinitionKind, Prim, Type, Value,
    existentialization::{Shared, builder::FunctionBuilder, convention::existential_function_type},
};

/// The global pointing to the function value dropping a value of `typ`, or dropping nothing
pub(super) fn drop_value(shared: &Shared, typ: Option<Type>, id: DefinitionId) -> Definition {
    let name = Arc::new(typ.map_or_else(|| "drop_nothing".to_string(), |typ| format!("drop_value<{typ}>")));
    let mut builder = FunctionBuilder::new(shared, name, id, DefinitionKind::Global, Type::POINTER, &[]);
    builder.keep_aggregates_in_ssa();
    let (words, fields) = match typ {
        Some(typ) => builder.drop_value_words(&typ),
        None => (vec![Value::Definition(shared.no_drop_code)], vec![existential_function_type(2)]),
    };
    let value = builder.emit(Prim::MakeTuple(words), Type::tuple(fields));
    // A constant, so this is a global of its own rather than an allocation
    let pointer = builder.emit(Prim::AllocShared(value), Type::POINTER);
    builder.finish_returning(pointer)
}

/// The code of the function value dropping nothing
pub(super) fn no_drop_code(shared: &Shared) -> Definition {
    let name = Arc::new("drop_nothing_value".to_string());
    let (id, typ) = (shared.no_drop_code, existential_function_type(2));
    let mut builder = FunctionBuilder::new(shared, name, id, DefinitionKind::Function, typ, &[]);
    let parameters = [(); 4].map(|()| builder.push_parameter(Type::POINTER));
    builder.start_run();
    builder.finish_returning(parameters[2])
}
