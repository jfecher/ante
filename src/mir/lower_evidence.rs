//! Lowers [TypeKind::Evidence] and the evidence primitives to plain tuples. This requires every row
//! generic to already be substituted, either by monomorphization or by row specialization.
//!
//! After this pass, evidence is a tuple holding a pointer to the capability of each slot in the
//! same order as its type, so each slot is just an index into the tuple. The capabilities of
//! evidence held by value are a tuple of them in the same order.

use super::{
    Definition, EvidenceItem, Expr, Prim, Program, Type, TypeKind, UnaryOp, Value,
    edit::{Binding, bind},
};
use crate::{
    iterator_extensions::mapvec,
    mir::types::{EffectName, EvidenceEntry, evidence},
};

impl Program {
    pub(crate) fn lower_evidence(mut self) -> Program {
        self.for_each_definition_mut(lower_definition);
        self.types.map_bodies(|_, body| lower_type(body));
        self
    }
}

fn lower_definition(definition: &mut Definition) {
    // Primitives are rewritten first since they index into the still-unlowered evidence types
    for id in definition.reachable_exprs() {
        let Expr::Let { var, value, rest } = &mut definition.exprs[id] else { continue };
        if !matches!(
            value,
            Prim::LookupEvidence { .. }
                | Prim::RestEvidence { .. }
                | Prim::MakeEvidence(_)
                | Prim::ReadCapabilities(_)
                | Prim::EvidenceInto(_)
        ) {
            continue;
        }
        let (var, rest) = (*var, *rest);
        // Any new bindings the lowered primitive needs
        let mut before = Vec::new();
        // `replace` below discards the old binding
        let lowered = match std::mem::replace(value, Prim::Undefined) {
            Prim::LookupEvidence { evidence, key, prefix } => {
                let held = value_type(definition, evidence);
                let ahead = count(evidence::entries(&prefix), key.effect);
                slot(evidence, &held, key.effect, ahead)
            },
            // Take each slot of the row generic. These come after any slots for the same effect
            // in the prefix.
            Prim::RestEvidence { evidence, prefix } => {
                let result = definition.vars[var].typ;
                let held = value_type(definition, evidence);
                let prefix = evidence::entries(&prefix);
                let result = evidence::entries(&result);
                let slots = mapvec(Type::evidence_capabilities(result).enumerate(), |(i, (key, _))| {
                    let ahead = count(prefix, key.effect) + count(&result[..i], key.effect);
                    let slot = slot(evidence, &held, key.effect, ahead);
                    bind(definition, &mut before, Type::POINTER, slot)
                });
                Prim::MakeTuple(slots)
            },
            Prim::MakeEvidence(items) => {
                let mut slots = Vec::new();
                for item in items {
                    match item {
                        EvidenceItem::Capability(key, value) => slots.push((key.effect, value)),
                        EvidenceItem::Splice(spliced) => {
                            let held = value_type(definition, spliced);
                            let capabilities = Type::evidence_capabilities(evidence::entries(&held));
                            for (index, (key, _)) in capabilities.enumerate() {
                                let slot = Prim::IndexTuple { tuple: spliced, index: index as u32 };
                                slots.push((key.effect, bind(definition, &mut before, Type::POINTER, slot)));
                            }
                        },
                    }
                }
                evidence::sort_by_effect(&mut slots, |(effect, _)| Some(*effect));
                Prim::MakeTuple(mapvec(slots, |(_, value)| value))
            },
            Prim::ReadCapabilities(evidence) => {
                let held = value_type(definition, evidence);
                let capabilities = Type::evidence_capabilities(evidence::entries(&held));
                Prim::MakeTuple(mapvec(capabilities.enumerate(), |(index, (_, capability))| {
                    let slot = Prim::IndexTuple { tuple: evidence, index: index as u32 };
                    let slot = bind(definition, &mut before, Type::POINTER, slot);
                    bind(definition, &mut before, *capability, Prim::Unary(UnaryOp::Deref, slot))
                }))
            },
            Prim::EvidenceInto(capabilities) => {
                let evidence = definition.vars[var].typ;
                let struct_type = lower_type(&Type::capabilities(evidence));
                let slots = evidence::entries(&evidence).iter().enumerate();
                Prim::MakeTuple(mapvec(slots, |(index, _)| {
                    let field = Prim::GetFieldPtr { struct_ptr: capabilities, struct_type, index: index as u32 };
                    bind(definition, &mut before, Type::POINTER, field)
                }))
            },
            _ => continue,
        };

        before.push(Binding::Let(var, lowered));
        definition.replace(id, before, rest);
    }

    definition.for_each_type_mut(|typ| *typ = lower_type(typ));
}

fn count(entries: &[EvidenceEntry], effect: EffectName) -> usize {
    evidence::count(entries, effect).expect("every row generic is substituted before evidence is lowered")
}

/// Returns the evidence type of the value `evidence`
fn value_type(definition: &Definition, evidence: Value) -> Type {
    definition.local_type(&evidence).unwrap_or_else(|| panic!("`{evidence:?}` is not an evidence value"))
}

/// Returns a primitive extracting the capability for an effect from evidence of the held type,
/// skipping as many capabilities for that effect as are ahead of it
fn slot(evidence: Value, held: &Type, effect: EffectName, ahead: usize) -> Prim {
    let index = evidence::slot_index(evidence::entries(held), effect, ahead)
        .unwrap_or_else(|| panic!("the evidence `{evidence:?}` holds no capability {ahead} for effect {effect}"));
    Prim::IndexTuple { tuple: evidence, index: index as u32 }
}

fn lower_type(typ: &Type) -> Type {
    if !typ.contains_evidence() {
        return *typ;
    }
    match typ.kind() {
        TypeKind::Evidence(entries) => Type::tuple(mapvec(Type::evidence_capabilities(entries), |_| Type::POINTER)),
        TypeKind::Capabilities(evidence) => {
            let capabilities = Type::evidence_capabilities(evidence::entries(evidence));
            Type::tuple(mapvec(capabilities, |(_, capability)| lower_type(capability)))
        },
        _ => typ.map_children(lower_type),
    }
}
