//! The drop of a type, which is the last field of its type info. It points to a function value
//! `(code, type infos..)` dropping a value of the type, called with the uniform calling
//! convention. The code is the glue of the type, and it is followed by only the type infos the
//! glue needs, which are those of the arguments of the type.
//!
//! - The drop of a generic is the one in its own type info.
//! - The drop of a type without generics is a global, see [super::super::drops].
//! - The drop of any other type, such as a `Vec t`, is built from the type infos in scope. A
//!   function value may keep it in a type info for longer than this call lasts, so the runtime
//!   keeps a copy of each different one for the rest of the program.

use std::sync::Arc;

use crate::mir::{
    IntConstant, Type, TypeKind, Value,
    drops::needs_drop,
    edit,
    existentialization::{
        builder::{At, FunctionBuilder, Op, arithmetic::word_value},
        convention::{existential_function_type, type_info_type_fields},
        resolve::Bindings,
    },
    types::next_definition_id,
};

/// The function of the runtime which keeps a drop built by a call
const INTERN_DROP: &str = "ante_intern_drop";

impl FunctionBuilder<'_> {
    /// A pointer to the function value dropping a value of `typ`
    pub(crate) fn drop_value(&mut self, typ: &Type) -> Value {
        if let TypeKind::Generic(generic) = typ.kind() {
            return self.generic_word(generic.0, 3);
        }
        if let Some(drop) = self.cache.drops.get(typ) {
            return *drop;
        }
        let shared = self.shared;
        let drop = if !needs_drop(&shared.program.types, typ) {
            Value::Definition(shared.no_drop)
        } else if !typ.contains_generics() {
            Value::Definition(*shared.drop_values.entry(*typ).or_insert_with(next_definition_id))
        } else {
            let (words, fields) = self.drop_value_words(typ);
            let layout = Type::tuple(fields.clone());
            let output = &shared.types.output;
            let offsets = output.field_offsets(&fields, shared.types.ptr_size);
            let size = output.size_of(&layout, shared.types.ptr_size);
            let slot = self.prologue_slot(layout, words, offsets.iter().copied());
            self.zero_padding(slot, &fields, &offsets, size);
            let arguments = vec![slot, edit::usz(size as usize)];
            edit::runtime(&mut self.function, &mut self.prologue, INTERN_DROP, arguments, Type::POINTER)
        };
        self.cache.drops.insert(*typ, drop);
        drop
    }

    /// Zero the bytes of `slot` between its fields, which the runtime compares along with them
    fn zero_padding(&mut self, slot: Value, fields: &[Type], offsets: &[u32], size: u32) {
        let types = &self.shared.types;
        let ends =
            fields.iter().zip(offsets).map(|(field, offset)| offset + types.output.size_of(field, types.ptr_size));
        let gaps = std::iter::once(0).chain(ends).zip(offsets.iter().copied().chain([size]));
        // TODO: Zero each gap with a single memset
        for byte in gaps.flat_map(|(end, next)| end..next).collect::<Vec<_>>() {
            let zero = Value::Integer(IntConstant::U8(0));
            self.store_word_at(At::Prologue, slot, Op::Const(byte.into()), zero);
        }
    }

    /// Each field of the function value dropping a value of `typ`, and the type of each
    pub(crate) fn drop_value_words(&mut self, typ: &Type) -> (Vec<Value>, Vec<Type>) {
        let shared = self.shared;
        let (target, generics) = shared.glue.resolve(&shared.program.types, typ).expect("only a generic has no glue");
        let bindings = Bindings::Explicit(Arc::new(generics));
        let mut words = vec![Value::Definition(shared.thunk(target))];
        let mut fields = vec![existential_function_type(2)];
        let info_fields = type_info_type_fields();
        for info in self.needed_type_infos(target, &bindings) {
            words.extend(info.into_iter().zip(&info_fields).map(|(word, field)| word_value(word, field)));
            fields.extend(info_fields.iter().copied());
        }
        (words, fields)
    }
}
