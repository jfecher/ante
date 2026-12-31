//! Lowers [TypeKind::Evidence] and the evidence primitives to plain tuples. This requires every row
//! generic to already be substituted, either by monomorphization or by row specialization.
//!
//! After this pass, evidence is a tuple holding the capability of each slot in the same order as
//! its type, so each slot is just an index into the tuple.

use std::cell::RefCell;

use rustc_hash::FxHashMap;

use super::{
    Definition, EvidenceItem, Expr, Prim, Program, Type, TypeKind, Value,
    edit::{Binding, bind},
};
use crate::{
    iterator_extensions::mapvec,
    mir::types::{EffectName, EvidenceEntry, evidence},
};

impl Program {
    pub(crate) fn lower_evidence(mut self) -> Program {
        self.for_each_definition_mut(lower_definition);
        self.types.map_bodies(|_, body| lower_type(body, &Lowered::default()));
        self
    }
}

fn lower_definition(definition: &mut Definition) {
    // Primitives are rewritten first since they index into the still-unlowered evidence types
    for id in definition.reachable_exprs() {
        let Expr::Let { var, value, rest } = &mut definition.exprs[id] else { continue };
        if !matches!(value, Prim::LookupEvidence { .. } | Prim::RestEvidence { .. } | Prim::MakeEvidence(_)) {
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
                let slots = mapvec(Type::evidence_capabilities(result).enumerate(), |(i, (key, capability))| {
                    let ahead = count(prefix, key.effect) + count(&result[..i], key.effect);
                    let slot = slot(evidence, &held, key.effect, ahead);
                    bind(definition, &mut before, *capability, slot)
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
                            for (index, (key, capability)) in capabilities.enumerate() {
                                let slot = Prim::IndexTuple { tuple: spliced, index: index as u32 };
                                slots.push((key.effect, bind(definition, &mut before, *capability, slot)));
                            }
                        },
                    }
                }
                evidence::sort_by_effect(&mut slots, |(effect, _)| Some(*effect));
                Prim::MakeTuple(mapvec(slots, |(_, value)| value))
            },
            _ => continue,
        };

        before.push(Binding::Let(var, lowered));
        definition.replace(id, before, rest);
    }

    let lowered = Lowered::default();
    definition.for_each_type_mut(|typ| *typ = lower_type(typ, &lowered));
}

/// Each type lowered so far. A type may hold the same type many times over.
type Lowered = RefCell<FxHashMap<Type, Type>>;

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

fn lower_type(typ: &Type, lowered: &Lowered) -> Type {
    if !typ.contains_evidence() {
        return *typ;
    }
    if let Some(result) = lowered.borrow().get(typ) {
        return *result;
    }
    let result = match typ.kind() {
        TypeKind::Evidence(entries) => {
            Type::tuple(mapvec(Type::evidence_capabilities(entries), |(_, capability)| lower_type(capability, lowered)))
        },
        _ => typ.map_children(|child| lower_type(child, lowered)),
    };
    lowered.borrow_mut().insert(*typ, result);
    result
}
