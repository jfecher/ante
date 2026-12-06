//! Choosing where dynamic values are built. A dynamic value used only once, as a tuple field, as
//! the source of a transmute, or as the result, is built directly in the storage of that use so
//! it need not be copied there.

use crate::mir::TypeKind;
use rustc_hash::FxHashMap;

use crate::mir::{ContId, Definition, Expr, Prim, Type, UnaryOp, Value, Var, existentialization::rewrite::Rewriter};

/// Where a dynamic value used only once should be built to prevent extra copies
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hint {
    /// Directly through the function's result pointer
    Result,
    /// Into this field of the dynamic tuple built by this instruction
    Field(Var, usize),
    /// Into the storage of this transmute to a union containing its type
    Into(Var),
}

impl Rewriter<'_> {
    /// Where the dynamic value `id` of type `typ` should be stored
    pub(super) fn storage(&mut self, id: Var, typ: &Type) -> Value {
        if let Some(destination) = self.destination(id) {
            return destination;
        }
        let slot = self.builder.slot(typ);
        self.destinations.insert(id, slot);
        slot
    }

    /// The storage chosen for `id` by its hint, if it has one
    pub(super) fn destination(&mut self, id: Var) -> Option<Value> {
        if let Some(destination) = self.destinations.get(&id) {
            return Some(*destination);
        }
        let destination = match *self.hints.get(&id)? {
            Hint::Result => self.result_slot?,
            Hint::Field(tuple, index) => {
                let tuple_type = self.old.vars[tuple].typ;
                let base = self.storage(tuple, &tuple_type);
                let offset = self.builder.offsets(&tuple_type)[index];
                self.builder.offset(base, offset)
            },
            Hint::Into(target) => {
                let target_type = self.old.vars[target].typ;
                self.storage(target, &target_type)
            },
        };
        self.destinations.insert(id, destination);
        Some(destination)
    }
}

/// Choose where each dynamic value with a single use is built
pub(super) fn destination_hints(
    old: &Definition, has_result_slot: bool, indirect: &impl Fn(&Type) -> bool,
) -> FxHashMap<Var, Hint> {
    let reachable = old.reachable_exprs();
    let uses = old.use_counts(&reachable);
    let single_use = |value: &Value| match value {
        Value::Var(id) => (uses[*id] == 1).then_some(*id),
        _ => None,
    };
    let dynamic = |id: Var| indirect(&old.vars[id].typ);

    let mut hints = FxHashMap::default();
    let mut returned = Vec::new();
    for expr in &reachable {
        match &old.exprs[*expr] {
            Expr::Let { var: id, value: Prim::MakeTuple(fields), .. } if dynamic(*id) => {
                for (index, field) in fields.iter().enumerate() {
                    if let Some(field) = single_use(field).filter(|field| dynamic(*field)) {
                        hints.insert(field, Hint::Field(*id, index));
                    }
                }
            },
            Expr::Let { var: id, value: Prim::Unary(UnaryOp::Transmute, value), .. } if dynamic(*id) => {
                let Some(source) = single_use(value).filter(|source| dynamic(*source)) else { continue };
                let source_type = &old.vars[source].typ;
                if let TypeKind::Union(variants) = old.vars[*id].typ.kind()
                    && variants.contains(source_type)
                {
                    hints.insert(source, Hint::Into(*id));
                }
            },
            Expr::Jump { cont: ContId::RETURN, arguments } => {
                returned.extend(arguments.first().and_then(single_use).filter(|id| dynamic(*id)));
            },
            _ => (),
        }
    }

    // Values returned by different branches may all be built before the branch choosing which
    // is returned, and the fields hinted into them earlier still, so at most one value may be
    // built through the result pointer.
    if has_result_slot && let [id] = returned[..] {
        hints.insert(id, Hint::Result);
    }
    hints
}
