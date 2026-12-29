//! Finds what a value is statically known to be, by looking through the bindings of a definition
use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashMap;

use crate::mir::types::{EffectName, EvidenceEntry, evidence};

use super::{
    ContId, Definition, DefinitionId, EvidenceItem, Expr, ExprId, GenericBindings, Prim, Program, Type, TypeKind,
    UnaryOp, Value, Var,
};

/// Limits how deep resolving may recurse so that we don't get stuck on pathologically long chains
pub(super) const MAX_DEPTH: u32 = 64;

/// Where each variable of a definition is bound by an [Expr::Let]
#[derive(Default)]
pub(crate) struct Lets {
    /// Indexed by variable
    lets: Vec<Option<ExprId>>,
    /// The number of the definition's expressions seen so far
    seen: usize,
}

impl Lets {
    pub(super) fn new(definition: &Definition) -> Self {
        let mut this = Self::default();
        this.update(definition);
        this
    }

    /// Collects only the bindings control can reach, for a definition which is done changing. A
    /// rewrite may leave an older binding of a variable behind where nothing reaches it.
    pub(crate) fn of_reachable(definition: &Definition) -> Self {
        let mut lets = Lets { lets: vec![None; definition.vars.len()], seen: definition.exprs.len() };
        for expr in definition.reachable_exprs() {
            lets.record(definition, expr);
        }
        lets
    }

    /// The expression which binds the variable, if one does
    pub(super) fn binding(&self, var: Var) -> Option<ExprId> {
        self.lets.get(usize::from(var)).copied().flatten()
    }

    /// The primitive the variable is bound to in the definition, if it is bound by an [Expr::Let]
    pub(crate) fn prim<'d>(&self, definition: &'d Definition, var: Var) -> Option<&'d Prim> {
        match &definition.exprs[self.binding(var)?] {
            Expr::Let { var: bound, value, .. } if *bound == var => Some(value),
            _ => None,
        }
    }

    /// Finds the bindings among the expressions added to the definition since the last update
    pub(super) fn update(&mut self, definition: &Definition) {
        for index in self.seen..definition.exprs.len() {
            self.record(definition, ExprId::from(index));
        }
        self.seen = definition.exprs.len();
    }

    /// Records the binding at an expression which was rewritten in place
    pub(super) fn record(&mut self, definition: &Definition, expr: ExprId) {
        if let Expr::Let { var, .. } = &definition.exprs[expr] {
            let index = usize::from(*var);
            if self.lets.len() <= index {
                self.lets.resize(definition.vars.len().max(index + 1), None);
            }
            self.lets[index] = Some(expr);
        }
    }
}

/// Where the capability in a slot of evidence comes from
pub(super) enum KnownSlot {
    Capability(Value),
    /// Unknown, but it is the slot of this evidence which comes after these entries
    In(Value, Vec<EvidenceEntry>),
}

/// A function a value is statically known to be
pub(super) struct KnownFunction {
    pub(super) id: DefinitionId,
    /// The generics of the function's Instantiate, if any
    pub(super) generics: Option<Arc<GenericBindings>>,
    /// The environment, if the value is a closure of the function
    pub(super) environment: Option<Value>,
}

/// A function stored in a field of a constant global, usually a method of a trait impl
pub(super) struct ConstantField {
    /// The function as the global refers to it
    pub(super) function: Value,
    /// The closure's environment if the field is a closure of the function
    pub(super) environment: Option<ConstantEnvironment>,
}

/// The environment of a closure stored in a constant global
pub(super) enum ConstantEnvironment {
    Constant(Value),
    /// A constant transmuted to the environment's type, which this variable of the global is bound to
    Transmuted(Value, Var),
    /// Only known at runtime, so it must be read out of the function value
    Runtime,
}

#[derive(Clone, Copy)]
pub(super) struct Resolver<'a> {
    pub(super) definition: &'a Definition,
    pub(super) lets: &'a Lets,
}

impl<'a> Resolver<'a> {
    /// The primitive the value is bound to, if it is a variable bound by an [Expr::Let]
    pub(super) fn prim(&self, value: Value) -> Option<(Var, &'a Prim)> {
        let Value::Var(var) = value else { return None };
        Some((var, self.lets.prim(self.definition, var)?))
    }

    fn typ(&self, value: &Value) -> Option<Type> {
        self.definition.local_type(value)
    }

    /// Resolves the value through transmutes to its own type, fields of known tuples, slots of
    /// known evidence, and reads of immutable stack slots, returning the value it is known to be
    pub(super) fn resolve(&self, value: Value) -> Value {
        self.resolve_with_depth(value, 0)
    }

    fn resolve_with_depth(&self, value: Value, depth: u32) -> Value {
        if depth > MAX_DEPTH {
            return value;
        }
        let Some((var, prim)) = self.prim(value) else { return value };
        let next = depth + 1;
        match prim {
            Prim::Unary(UnaryOp::Transmute, inner) if self.typ(inner) == self.typ(&value) => {
                self.resolve_with_depth(*inner, next)
            },
            Prim::IndexTuple { tuple, index } => match self.prim(self.resolve_with_depth(*tuple, next)) {
                Some((_, Prim::MakeTuple(fields))) if (*index as usize) < fields.len() => {
                    self.resolve_with_depth(fields[*index as usize], next)
                },
                _ => value,
            },
            Prim::LookupEvidence { evidence, key, prefix } => {
                match self.known_slot(*evidence, key.effect, evidence::entries(prefix), depth) {
                    KnownSlot::Capability(capability) => self.resolve_with_depth(capability, next),
                    KnownSlot::In(..) => value,
                }
            },
            // Everything after an empty prefix is the evidence itself
            Prim::RestEvidence { evidence, prefix }
                if evidence::entries(prefix).is_empty() && self.typ(evidence) == self.typ(&value) =>
            {
                self.resolve_with_depth(*evidence, next)
            },
            Prim::RestEvidence { evidence, prefix } => {
                match self.known_rest(var, *evidence, evidence::entries(prefix), depth) {
                    Some(rest) => self.resolve_with_depth(rest, next),
                    None => value,
                }
            },
            Prim::MakeEvidence(items) => match self.repacked_evidence(var, items, depth) {
                Some(source) => self.resolve_with_depth(source, next),
                None => value,
            },
            // Immutable slots are never stored to after they're created, so anywhere the slot can
            // be read from will still see the value it was created with
            Prim::Unary(UnaryOp::Deref, pointer) => self.known_pointee(*pointer, next).unwrap_or(value),
            _ => value,
        }
    }

    /// The value the pointer is known to point to. This is what an immutable slot was created with,
    /// or a field of that, such as a method of a dictionary which was passed by pointer.
    fn known_pointee(&self, pointer: Value, depth: u32) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.prim(self.resolve_with_depth(pointer, depth))? {
            (_, Prim::StackAlloc { value, immutable: true }) => Some(self.resolve_with_depth(*value, depth + 1)),
            (_, Prim::GetFieldPtr { struct_ptr, index, .. }) => {
                let (_, Prim::MakeTuple(fields)) = self.prim(self.known_pointee(*struct_ptr, depth + 1)?)? else {
                    return None;
                };
                Some(self.resolve_with_depth(*fields.get(*index as usize)?, depth + 1))
            },
            _ => None,
        }
    }

    /// Finds where the capability for the effect in the slot of the evidence after the prefix comes
    /// from, looking through any known MakeEvidence and RestEvidence along the way
    pub(super) fn known_slot(
        &self, evidence: Value, effect: EffectName, prefix: &[EvidenceEntry], depth: u32,
    ) -> KnownSlot {
        let unknown = || KnownSlot::In(evidence, prefix.to_vec());
        if depth > MAX_DEPTH {
            return unknown();
        }
        let Some((_, prim)) = self.prim(self.resolve_with_depth(evidence, depth + 1)) else { return unknown() };
        match prim {
            // The slot we're looking for also comes after everything ahead of the row generic
            Prim::RestEvidence { evidence: inner, prefix: inner_prefix } => {
                let ahead = [evidence::entries(inner_prefix), prefix].concat();
                self.known_slot(*inner, effect, &ahead, depth + 1)
            },
            Prim::MakeEvidence(items) => {
                let Some(mut ahead) = evidence::count(prefix, effect) else { return unknown() };
                for item in items {
                    match item {
                        EvidenceItem::Capability(key, value) if key.effect == effect => {
                            if ahead == 0 {
                                return KnownSlot::Capability(*value);
                            }
                            ahead -= 1;
                        },
                        EvidenceItem::Capability(..) => (),
                        EvidenceItem::Splice(spliced) => {
                            let Some(TypeKind::Evidence(entries)) = self.typ(spliced).map(Type::kind) else {
                                return unknown();
                            };
                            let Some(held) = evidence::count(&entries, effect) else { return unknown() };
                            if ahead < held {
                                let slot = evidence::slot_index(&entries, effect, ahead).unwrap();
                                return self.known_slot(*spliced, effect, &entries[..slot], depth + 1);
                            }
                            ahead -= held;
                        },
                    }
                }
                unknown()
            },
            _ => unknown(),
        }
    }

    /// If the MakeEvidence bound to the variable only rebuilds a single evidence value with every
    /// slot in its original position, return that value. This is what a function builds when
    /// calling itself with its own row.
    fn repacked_evidence(&self, var: Var, items: &[EvidenceItem], depth: u32) -> Option<Value> {
        if let [EvidenceItem::Splice(spliced)] = items
            && self.typ(spliced) == Some(self.definition.vars[var].typ)
        {
            return Some(*spliced);
        }
        let mut source = None;
        for (index, item) in items.iter().enumerate() {
            let (EvidenceItem::Capability(_, value) | EvidenceItem::Splice(value)) = item;
            let read = self.resolve_with_depth(*value, depth + 1);
            let (evidence, prefix) = match (item, self.prim(read)?.1) {
                (EvidenceItem::Capability(..), Prim::LookupEvidence { evidence, prefix, .. }) => (evidence, prefix),
                (EvidenceItem::Splice(_), Prim::RestEvidence { evidence, prefix })
                    if self.typ(&read).is_some_and(|typ| typ.is_single_rest()) =>
                {
                    (evidence, prefix)
                },
                _ => return None,
            };
            // This only reads the slot at the index if everything ahead of both slots is the same
            let held = self.typ(evidence)?;
            let held = evidence::entries(&held);
            let prefix = evidence::entries(prefix);
            if prefix.len() != index || !held.starts_with(prefix) || *source.get_or_insert(*evidence) != *evidence {
                return None;
            }
        }
        let source = source?;
        (self.typ(&source) == Some(self.definition.vars[var].typ)).then_some(source)
    }

    /// If the RestEvidence bound to the variable reads a single row generic we know the source of,
    /// return the value which is that generic's evidence
    fn known_rest(&self, var: Var, evidence: Value, prefix: &[EvidenceEntry], depth: u32) -> Option<Value> {
        let result = &self.definition.vars[var].typ;
        if !result.is_single_rest() {
            return None;
        }
        let mut known = None;
        self.rest_sources(evidence, prefix, depth, |source, ahead| {
            if ahead.is_empty() && self.typ(&source).as_ref() == Some(result) {
                known = Some(source);
            }
        });
        known
    }

    /// Returns the item of a MakeEvidence which holds the row generic after the prefix, along with
    /// the entries ahead of that row generic within the item
    fn spliced_rest(&self, items: &[EvidenceItem], prefix: &[EvidenceEntry]) -> Option<(Value, Vec<EvidenceEntry>)> {
        let mut ahead = evidence::rest_count(prefix);
        for item in items {
            let EvidenceItem::Splice(spliced) = item else { continue };
            let Some(TypeKind::Evidence(entries)) = self.typ(spliced).map(Type::kind) else { return None };
            let held = evidence::rest_count(&entries);
            if ahead < held {
                let index = evidence::rest_index(&entries, ahead)?;
                return Some((*spliced, entries[..index].to_vec()));
            }
            ahead -= held;
        }
        None
    }

    /// Returns the innermost evidence value we know holds the row generic after the prefix in the
    /// evidence
    pub(super) fn rest_source(&self, evidence: Value, prefix: &[EvidenceEntry]) -> Value {
        let mut innermost = evidence;
        self.rest_sources(evidence, prefix, 0, |source, _| innermost = source);
        innermost
    }

    /// Visits each value we know holds the row generic after the prefix in the evidence, outermost
    /// first, along with the entries ahead of that generic within the value
    fn rest_sources(
        &self, evidence: Value, prefix: &[EvidenceEntry], depth: u32, mut visit: impl FnMut(Value, &[EvidenceEntry]),
    ) {
        let (mut evidence, mut prefix) = (evidence, prefix.to_vec());
        for depth in depth..=MAX_DEPTH {
            visit(evidence, &prefix);
            let next = match self.prim(self.resolve_with_depth(evidence, depth + 1)) {
                Some((_, Prim::MakeEvidence(items))) => self.spliced_rest(items, &prefix),
                Some((_, Prim::RestEvidence { evidence: inner, prefix: inner_prefix })) => {
                    Some((*inner, [evidence::entries(inner_prefix), &prefix].concat()))
                },
                _ => None,
            };
            let Some(next) = next else { return };
            (evidence, prefix) = next;
        }
    }

    /// The definition the value is, along with the generics of its Instantiate if any
    pub(super) fn definition_of(&self, value: Value) -> Option<(DefinitionId, Option<Arc<GenericBindings>>)> {
        match value {
            Value::Definition(id) => Some((id, None)),
            _ => match self.prim(value)?.1 {
                Prim::Instantiate(id, generics) => Some((*id, Some(generics.clone()))),
                _ => None,
            },
        }
    }

    /// The given field of the tuple this definition returns, if it is a constant global
    pub(super) fn constant_field(&self, index: u32) -> Option<ConstantField> {
        let (_, Prim::MakeTuple(fields)) = self.prim(self.definition.returned_value()?)? else { return None };
        let field = *fields.get(index as usize)?;
        let Some((_, Prim::PackClosure { function, environment })) = self.prim(field) else {
            return Some(ConstantField { function: field, environment: None });
        };
        let is_constant = |value: &Value| !matches!(value, Value::Var(_) | Value::Definition(_));
        let environment = match self.prim(*environment) {
            None if is_constant(environment) => ConstantEnvironment::Constant(*environment),
            Some((var, Prim::Unary(UnaryOp::Transmute, constant))) if is_constant(constant) => {
                ConstantEnvironment::Transmuted(*constant, var)
            },
            _ => ConstantEnvironment::Runtime,
        };
        Some(ConstantField { function: *function, environment: Some(environment) })
    }

    /// The function the value is statically known to be, if any
    pub(super) fn known_function(&self, value: Value) -> Option<KnownFunction> {
        let value = self.resolve(value);
        let (function, environment) = match self.prim(value) {
            Some((_, Prim::PackClosure { function, environment })) => (self.resolve(*function), Some(*environment)),
            _ => (value, None),
        };
        let (id, generics) = self.definition_of(function)?;
        Some(KnownFunction { id, generics, environment })
    }
}

/// The [Lets] of each definition of a program which is done changing, found the first time they
/// are asked for. Shared by the threads working on the program.
pub(crate) struct LetsCache<'a> {
    pub(crate) program: &'a Program,
    lets: FxHashMap<DefinitionId, OnceLock<Lets>>,
}

impl<'a> LetsCache<'a> {
    pub(crate) fn new(program: &'a Program) -> Self {
        let lets = program.definitions.keys().map(|id| (*id, OnceLock::new())).collect();
        LetsCache { program, lets }
    }

    /// The bindings of a definition which is part of the program
    pub(crate) fn of(&self, definition: &Definition) -> &Lets {
        self.lets[&definition.id].get_or_init(|| Lets::of_reachable(definition))
    }

    /// The definition with the given id along with its bindings
    pub(crate) fn get(&self, id: DefinitionId) -> Option<(&'a Definition, &Lets)> {
        let definition = self.program.definitions.get(&id)?;
        Some((definition, self.of(definition)))
    }

    /// The definition which a value of the given definition always refers to, if that is known
    /// statically. Looks through fields of tuples, built in place or held by constant globals such
    /// as trait dictionaries, and through globals holding another value.
    pub(crate) fn known_definition(&self, definition: &Definition, value: Value) -> Option<DefinitionId> {
        let resolver = Resolver { definition, lets: self.of(definition) };
        self.known_definition_within(resolver, value, &mut Vec::new(), 0)
    }

    /// The fields are those still to read out of the value, the outermost first
    fn known_definition_within(
        &self, resolver: Resolver, value: Value, fields: &mut Vec<u32>, depth: u32,
    ) -> Option<DefinitionId> {
        if depth > MAX_DEPTH {
            return None;
        }
        let next = depth + 1;
        if let Value::Definition(id) = value {
            return match self.get(id) {
                Some((global, lets)) if global.is_global() => {
                    let resolver = Resolver { definition: global, lets };
                    self.known_definition_within(resolver, global.returned_value()?, fields, next)
                },
                _ => fields.is_empty().then_some(id),
            };
        }
        match resolver.prim(value)?.1 {
            Prim::Instantiate(id, _) => fields.is_empty().then_some(*id),
            Prim::IndexTuple { tuple, index } => {
                fields.push(*index);
                self.known_definition_within(resolver, *tuple, fields, next)
            },
            Prim::MakeTuple(values) => {
                let field = *values.get(fields.pop()? as usize)?;
                self.known_definition_within(resolver, field, fields, next)
            },
            _ => None,
        }
    }
}

impl Definition {
    /// The value a global returns, if its body is a single run of bindings and calls
    pub(crate) fn returned_value(&self) -> Option<Value> {
        let mut expr = self.body;
        loop {
            match &self.exprs[expr] {
                Expr::Let { rest, .. } | Expr::Call { rest, .. } => expr = *rest,
                Expr::Jump { cont: ContId::RETURN, arguments } => return arguments.first().copied(),
                _ => return None,
            }
        }
    }

    /// True if this is a global bound to an extern function
    pub(crate) fn is_extern_function(&self) -> bool {
        if !self.is_global() || !matches!(self.typ.kind(), TypeKind::Function(_)) {
            return false;
        }
        let Some(Value::Var(result)) = self.returned_value() else { return false };
        matches!(Lets::of_reachable(self).prim(self, result), Some(Prim::Extern(_)))
    }
}
