//! Type infos, the `(size, align, id, drop)` of a type, and the type info tables passed to
//! callees. Type ids hash a type's structure so every definition computes the same id for the
//! same type.

use crate::mir::TypeKind;
use std::{hash::BuildHasher, sync::Arc};

use rustc_hash::FxBuildHasher;

use crate::{
    iterator_extensions::mapvec,
    lexer::token::IntegerKind,
    mir::{
        BinaryOp, DefinitionId, Prim, Type, Value,
        existentialization::{
            builder::{
                At, FunctionBuilder, Op,
                arithmetic::{u64_value, usz_value, word_value},
            },
            convention::{TYPE_INFO_FIELDS, type_info_type},
            resolve::Bindings,
        },
    },
};

const TYPE_ID_PRIME: u64 = 0x100000001b3;

impl FunctionBuilder<'_> {
    pub(super) fn generic_size_align(&mut self, generic: u32) -> (Op, Op) {
        (Op::Value(self.generic_word(generic, 0)), Op::Value(self.generic_word(generic, 1)))
    }

    /// Field `field` of the type info of `generic`, read from the type info table
    pub(super) fn generic_word(&mut self, generic: u32, field: usize) -> Value {
        let Ok(index) = self.needed.binary_search(&generic) else {
            panic!(
                "existentialization: `{}` needs the type info of '{generic} but was not given it",
                self.function.name
            )
        };
        self.table_field(index * TYPE_INFO_FIELDS + field)
    }

    /// The size, alignment, id, and drop of `typ`. The drop is only real if `drops`.
    pub(super) fn type_info_ops(&mut self, typ: &Type, drops: bool) -> [Op; TYPE_INFO_FIELDS] {
        let (size, align) = match typ.kind() {
            TypeKind::U32(length) => (Op::Const(*length as u64), Op::Const(1)),
            TypeKind::Generic(generic) => self.generic_size_align(generic.0),
            _ => {
                let layout = self.layout(typ);
                (layout.size, self.add(layout.align_mask, Op::Const(1)))
            },
        };
        let drop = if drops { self.drop_value(typ) } else { Value::Definition(self.shared.no_drop) };
        [size, align, self.type_id(typ), Op::Value(drop)]
    }

    /// The type info `target` is given for each generic it needs, with no id unless it reads them
    pub(super) fn needed_type_infos(
        &mut self, target: DefinitionId, bindings: &Bindings,
    ) -> Vec<[Op; TYPE_INFO_FIELDS]> {
        let shared = self.shared;
        let uses_ids = shared.uses_ids(target);
        mapvec(shared.needed(target), |generic| {
            let drops = shared.needs_drop(target, *generic);
            let mut info = self.type_info_ops(&bindings.get(*generic), drops);
            if !uses_ids {
                info[2] = Op::Const(0);
            }
            info
        })
    }

    /// A stack slot filled in by the prologue with each word at its offset
    pub(super) fn prologue_slot<O: Into<u64>>(
        &mut self, layout: Type, words: Vec<Value>, offsets: impl IntoIterator<Item = O>,
    ) -> Value {
        let slot = self.emit_prologue(Prim::StackAllocUninit(layout), Type::POINTER);
        for (word, offset) in words.into_iter().zip(offsets) {
            self.store_word_at(At::Prologue, slot, Op::Const(offset.into()), word);
        }
        slot
    }

    /// The type info of `typ`, see [Self::type_info_ops]
    pub(crate) fn type_info(&mut self, typ: &Type, drops: bool) -> Value {
        if let Some(info) = self.cache.type_infos.get(&(*typ, drops)) {
            return *info;
        }
        let [size, align, id, drop] = self.type_info_ops(typ, drops);
        let fields = vec![usz_value(size), usz_value(align), u64_value(id), usz_value(drop)];
        let info = self.emit_prologue(Prim::MakeTuple(fields), type_info_type());
        self.cache.type_infos.insert((*typ, drops), info);
        info
    }

    fn combine(&mut self, hash: Op, value: Op) -> Op {
        let u64_type = Type::int(IntegerKind::U64);
        let mixed = self.binary(hash, value, |a, b| a ^ b, BinaryOp::BitwiseXor, u64_type);
        self.binary(mixed, Op::Const(TYPE_ID_PRIME), u64::wrapping_mul, BinaryOp::MulInt, u64_type)
    }

    fn combine_all<'t>(&mut self, seed: u64, types: impl IntoIterator<Item = &'t Type>) -> Op {
        let mut hash = Op::Const(seed);
        for typ in types {
            let id = self.type_id(typ);
            hash = self.combine(hash, id);
        }
        hash
    }

    /// A runtime identity for `typ`, the same whichever definition computes it
    fn type_id(&mut self, typ: &Type) -> Op {
        if let Some(id) = self.cache.type_ids.get(typ) {
            return *id;
        }
        let id = match typ.kind() {
            TypeKind::Generic(generic) => Op::Value(self.generic_word(generic.0, 2)),
            TypeKind::Primitive(primitive) => Op::Const(FxBuildHasher.hash_one(primitive)),
            TypeKind::U32(n) => self.combine(Op::Const(1), Op::Const(*n as u64)),
            TypeKind::Evidence(_) => unreachable!("evidence is lowered to tuples before existentialization"),
            TypeKind::Tuple(fields) => self.combine_all(3 ^ fields.len() as u64, fields.iter()),
            TypeKind::Union(variants) => self.combine_all(4 ^ variants.len() as u64, variants.iter()),
            TypeKind::Array { length, element } => self.combine_all(5 ^ 2, [length, element]),
            TypeKind::Function(function) => {
                let types = function.parameters.iter().chain([&function.environment, &function.return_type]);
                self.combine_all(6 ^ (function.parameters.len() as u64 + 2), types)
            },
            TypeKind::Named(named) => self.combine_all(7 ^ ((named.id.0 as u64) << 8), named.args.iter()),
            TypeKind::Apply(..) => unreachable!("type constructor generics are specialized before existentialization"),
        };
        self.cache.type_ids.insert(*typ, id);
        id
    }

    /// A pointer to the type info table to pass to `callee`, if it takes one.
    /// With every type known it is a constant, otherwise it is filled in by the prologue.
    pub(super) fn metadata_argument(&mut self, callee: DefinitionId, bindings: &Bindings) -> Option<Value> {
        let needed = self.shared.needed(callee);
        if needed.is_empty() {
            return None;
        }
        // A type info table holding a prefix of another's precomputed layouts is laid out as a prefix of it
        let keys = self.shared.keys(callee);
        if let Some(table) = &self.table
            && matches!(bindings, Bindings::Identity)
            && needed == self.needed
            && table.keys.starts_with(keys)
        {
            return Some(table.pointer);
        }
        let mut words = Vec::with_capacity(needed.len() * TYPE_INFO_FIELDS + keys.len() * 2);
        words.extend(self.needed_type_infos(callee, bindings).into_iter().flatten());
        for key in keys {
            let key = bindings.substitute(key);
            let (layout, offsets) = match &key.kind() {
                TypeKind::Tuple(_) | TypeKind::Function(_) | TypeKind::Named(_) => self.tuple_layout(&key),
                _ => (self.layout(&key), Arc::new(Vec::new())),
            };
            words.extend([layout.size, layout.align_mask]);
            words.extend(offsets.iter());
        }
        if let Some(metadata) = self.cache.metadata_arguments.get(&words) {
            return Some(*metadata);
        }

        let table = self.shared.types.table(needed.len(), keys);
        let fields = mapvec(words.iter().zip(&table.fields), |(word, typ)| word_value(*word, typ));
        let metadata = if words.iter().all(Op::is_static) {
            let global = self.shared.static_table(Type::tuple(table.fields), fields);
            self.emit_prologue(Prim::GlobalAddress(global), Type::POINTER)
        } else {
            self.prologue_slot(Type::tuple(table.fields), fields, table.offsets)
        };
        self.cache.metadata_arguments.insert(words, metadata);
        Some(metadata)
    }
}
