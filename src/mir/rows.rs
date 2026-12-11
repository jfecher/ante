//! Specializes every definition over the effect rows its row generics are bound to. Any other
//! generics are left alone.
//!
//! Evidence holds a slot for each effect of a row, and the position of a slot depends on what the
//! row generics ahead of it are bound to. So we only ever compile
//! code for rows which are fully known. This is the case regardless of whether type generics are
//! later monomorphized or existentialized. After this pass no evidence type holds a row generic, so
//! evidence can be turned into plain tuples.
//!
//! The row a generic is bound to may still mention type generics from the code binding it, e.g. the
//! `a` in `Emit a`. The specialization takes each of these as an extra generic of its own so that
//! one specialization can be shared by every such row of the same shape.
use std::sync::Arc;

use dashmap::{DashMap, mapref::entry::Entry};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use super::{Definition, DefinitionId, Expr, Prim, Program, Type, TypeId, TypeKind, Value, named::TypeTable};
use crate::{iterator_extensions::mapvec, mir::types::next_definition_id};

/// If a single definition is specialized more times than this, we assume its rows are growing with
/// each recursive call and give up
const MAX_SPECIALIZATIONS: usize = 4096;

impl Program {
    pub(crate) fn specialize_rows(self) -> Program {
        let mut program = self.specialize_definition_rows();
        program.specialize_named_rows();
        program
    }

    fn specialize_definition_rows(mut self) -> Program {
        let row_generics = row_generics(&self);
        if row_generics.values().all(Vec::is_empty) {
            return self;
        }
        let mut templates = FxHashMap::default();
        let mut plain = Vec::new();
        for (id, definition) in std::mem::take(&mut self.definitions) {
            if row_generics[&id].is_empty() {
                plain.push((id, definition));
            } else {
                templates.insert(id, definition);
            }
        }
        let mut context =
            Context { templates: &templates, row_generics, specialized: FxHashMap::default(), queue: Vec::new() };

        for (id, definition) in plain {
            // Most definitions instantiate no template, which leaves them as they are
            let instantiates_template = definition.exprs.values().any(|expr| {
                matches!(expr, Expr::Let { value: Prim::Instantiate(target, _), .. } if templates.contains_key(target))
            });
            let definition = if instantiates_template { context.specialize(definition, None) } else { definition };
            self.definitions.insert(id, definition);
        }
        let mut counts: FxHashMap<DefinitionId, usize> = FxHashMap::default();
        while let Some(Specialization { old_id, new_id, mapping, generic_count }) = context.queue.pop() {
            let count = counts.entry(old_id).or_default();
            *count += 1;
            let original = &templates[&old_id];
            // TODO: Reject polymorphic recursion which grows a row with a proper error in the frontend
            assert!(
                *count <= MAX_SPECIALIZATIONS,
                "`{}` is used with an effect row that grows each time it calls itself",
                original.name
            );
            let mut definition = original.clone();
            definition.id = new_id;
            definition.generic_count = generic_count;
            self.definitions.insert(new_id, context.specialize(definition, Some(&mapping)));
        }
        self
    }
}

struct Context<'program> {
    /// Each definition with row generics. These are never output themselves, only their
    /// specializations are.
    templates: &'program FxHashMap<DefinitionId, Definition>,

    /// The generics of each definition which evidence is spliced into. These are the generics each
    /// definition is specialized over.
    row_generics: FxHashMap<DefinitionId, Vec<u32>>,

    /// Maps each definition and the rows its row generics are bound to, in order, to its
    /// specialization for those rows. The key also includes the number of generics the
    /// specialization has.
    specialized: FxHashMap<(DefinitionId, Vec<Type>, u32), DefinitionId>,

    queue: Vec<Specialization>,
}

struct Specialization {
    old_id: DefinitionId,
    new_id: DefinitionId,
    /// The type each generic of the original definition is replaced with
    mapping: Vec<Type>,
    generic_count: u32,
}

/// Returns the row generics of each definition. These are the generics which its own types splice
/// evidence into, along with the row generics of any generic definition it refers to without
/// instantiating, since such a definition shares its generics. A generic is also a row generic
/// when it is passed as a row to a definition this one instantiates.
fn row_generics(program: &Program) -> FxHashMap<DefinitionId, Vec<u32>> {
    let mut generics: FxHashMap<DefinitionId, FxHashSet<u32>> = FxHashMap::default();
    // Maps each generic definition to those using it, along with the bindings they instantiate it
    // with. A use without bindings shares the generics of the user.
    let mut referrers: FxHashMap<DefinitionId, Vec<(DefinitionId, Option<&[Type]>)>> = FxHashMap::default();

    for (id, definition) in &program.definitions {
        let mut own = FxHashSet::default();
        // Without any generics there is nothing to splice evidence into
        if definition.generic_count != 0 {
            definition.for_each_type(|typ| for_each_generic(typ, true, &mut |generic| _ = own.insert(generic)));
        }
        generics.insert(*id, own);
    }

    for (id, definition) in &program.definitions {
        if definition.generic_count == 0 {
            continue;
        }
        for expr in definition.reachable_exprs() {
            // An extern has no row generics to pass on
            if let Expr::Let { value: Prim::Instantiate(target, bindings), .. } = &definition.exprs[expr]
                && program.is_generic(*target)
            {
                referrers.entry(*target).or_default().push((*id, Some(bindings.as_slice())));
            }
            definition.exprs[expr].for_each_value(|value| {
                if let Value::Definition(referenced) = value
                    && referenced != id
                    && program.is_generic(*referenced)
                {
                    referrers.entry(*referenced).or_default().push((*id, None));
                }
            });
        }
    }

    let mut grown: Vec<DefinitionId> = referrers.keys().copied().collect();
    while let Some(referenced) = grown.pop() {
        for (id, bindings) in referrers.get(&referenced).into_iter().flatten() {
            let inherited: Vec<u32> = match bindings {
                None => generics[&referenced].iter().copied().collect(),
                Some(bindings) => {
                    let mut passed = Vec::new();
                    for row in &generics[&referenced] {
                        let Some(binding) = bindings.get(*row as usize) else { continue };
                        match binding.kind() {
                            TypeKind::Generic(generic) => passed.push(generic.0),
                            _ => for_each_generic(binding, true, &mut |generic| passed.push(generic)),
                        }
                    }
                    passed
                },
            };
            let own = generics.get_mut(id).expect("every definition has an entry");
            let count = own.len();
            own.extend(inherited);
            if own.len() != count {
                grown.push(*id);
            }
        }
    }

    generics
        .into_iter()
        .map(|(id, generics)| {
            let mut generics: Vec<u32> = generics.into_iter().collect();
            generics.sort_unstable();
            (id, generics)
        })
        .collect()
}

/// Calls the given function on each generic mentioned in the type. If rows_only is true, it is only
/// called on the generics which the type splices evidence into and on those standing for type
/// constructors, since both are specialized over.
fn for_each_generic(typ: &Type, rows_only: bool, f: &mut impl FnMut(u32)) {
    match typ.kind() {
        TypeKind::Generic(generic) if !rows_only => f(generic.0),
        TypeKind::Evidence(entries) => {
            entries.iter().filter_map(|entry| entry.rest_generic()).for_each(|generic| f(generic.0))
        },
        TypeKind::Apply(generic, _) => f(generic.0),
        _ => (),
    }
    typ.any_child(|child| {
        for_each_generic(child, rows_only, f);
        false
    });
}

/// Returns the generics mentioned by the rows among the arguments, in the order they first appear,
/// and the key of each of those rows. In each key these generics are renamed to come after the
/// first base generics.
fn row_keys(args: &[Type], rows: &[u32], base: u32) -> (Vec<u32>, Vec<Type>) {
    let mut mentioned: Vec<u32> = Vec::new();
    for row in rows {
        for_each_generic(&args[*row as usize], false, &mut |generic| {
            if !mentioned.contains(&generic) {
                mentioned.push(generic);
            }
        });
    }
    let rename_count = mentioned.iter().max().map_or(0, |max| max + 1);
    let mut rename = mapvec(0..rename_count, Type::generic);
    for (index, generic) in mentioned.iter().enumerate() {
        rename[*generic as usize] = Type::generic(base + index as u32);
    }
    let keys = mapvec(rows, |row| {
        let row = args[*row as usize];
        match row.kind() {
            // A residual row variable converts to `()`, which holds no effects
            TypeKind::Tuple(fields) if fields.is_empty() => Type::canonical_evidence(Vec::new()),
            // Evidence, or the type constructor a generic is bound to
            _ => row.substitute(&rename),
        }
    });
    (mentioned, keys)
}

impl Context<'_> {
    /// Applies the mapping to the definition and replaces each definition it uses with the
    /// specialization for the rows it is used with
    fn specialize(&mut self, mut definition: Definition, mapping: Option<&Vec<Type>>) -> Definition {
        if let Some(mapping) = mapping {
            definition.for_each_type_mut(|typ| {
                if typ.contains_generics() {
                    *typ = typ.substitute(mapping);
                }
            });
        }
        let generic_count = definition.generic_count;

        for expr_id in definition.reachable_exprs() {
            let mut expr = std::mem::replace(&mut definition.exprs[expr_id], Expr::Unreachable);
            if let Expr::Let { value, .. } = &mut expr
                && let Prim::Instantiate(id, bindings) = value
                && let Some((new_id, bindings)) = self.instantiation(*id, bindings)
            {
                *value = Prim::Instantiate(new_id, Arc::new(bindings));
            }

            // A generic definition used without an Instantiate shares this definition's generics,
            // so we need to specialize it over the same rows
            expr.for_each_value_mut(|value| {
                let Value::Definition(id) = value else { return };
                let Some(rows) = self.row_generics.get(id).filter(|rows| !rows.is_empty()) else { return };
                let mapping = mapping.expect("only a definition with row generics refers to another that shares them");
                let key = rows.iter().map(|generic| mapping[*generic as usize]).collect();
                let own_count = self.templates[id].generic_count as usize;
                *id =
                    self.specialization(*id, key, generic_count, |_| mapping[..own_count.min(mapping.len())].to_vec());
            });
            definition.exprs[expr_id] = expr;
        }
        definition
    }

    /// Returns the specialization of the definition for the bindings along with the bindings for
    /// its remaining generics. Returns None if it has no row generics to specialize over.
    fn instantiation(&mut self, id: DefinitionId, bindings: &[Type]) -> Option<(DefinitionId, Vec<Type>)> {
        let rows = &self.row_generics[&id];
        if rows.is_empty() {
            return None;
        }

        // Each generic mentioned by a row becomes a new generic of the specialization, numbered
        // after the definition's own generics
        let own_count = self.templates[&id].generic_count;
        let (mentioned, key) = row_keys(bindings, rows, own_count);
        let mut new_bindings = bindings.to_vec();
        for generic in rows {
            new_bindings[*generic as usize] = Type::UNIT;
        }
        new_bindings.extend(mentioned.iter().map(|generic| Type::generic(*generic)));

        let rows = rows.clone();
        let generic_count = own_count + mentioned.len() as u32;
        let new_id = self.specialization(id, key, generic_count, |key| {
            let mut mapping = mapvec(0..own_count, Type::generic);
            for (generic, row) in rows.iter().zip(key) {
                mapping[*generic as usize] = *row;
            }
            mapping
        });
        Some((new_id, new_bindings))
    }

    /// Returns the specialization of the definition for the rows in the key. If this is a new
    /// specialization, it is queued to be created later using the mapping which the given function
    /// returns for those rows.
    fn specialization(
        &mut self, id: DefinitionId, key: Vec<Type>, generic_count: u32, mapping: impl FnOnce(&[Type]) -> Vec<Type>,
    ) -> DefinitionId {
        let key = (id, key, generic_count);
        if let Some(existing) = self.specialized.get(&key) {
            return *existing;
        }
        let new_id = next_definition_id();
        self.queue.push(Specialization { old_id: id, new_id, mapping: mapping(&key.1), generic_count });
        self.specialized.insert(key, new_id);
        new_id
    }
}

impl Program {
    /// Specializes each named type over the evidence its row parameters are given, as is done
    /// for definitions, so that no body holds a row generic either
    fn specialize_named_rows(&mut self) {
        let row_parameters: FxHashMap<TypeId, Vec<u32>> = self
            .types
            .ids()
            .into_iter()
            .map(|id| {
                let mut rows = Vec::new();
                for_each_generic(&self.types.body(id), true, &mut |generic| rows.push(generic));
                rows.sort_unstable();
                rows.dedup();
                (id, rows)
            })
            .collect();
        if row_parameters.values().all(Vec::is_empty) {
            return;
        }
        let rows = NamedRows { row_parameters, specialized: DashMap::default() };
        self.map_value_types(|types, typ| rows.specialize(types, typ));
        // The bodies of the types with row parameters are only copied into their specializations
        let is_template = |id: &TypeId| rows.row_parameters.get(id).is_some_and(|rows| !rows.is_empty());
        let others = rows.row_parameters.keys().copied().filter(|id| !is_template(id)).collect();
        self.types.map_bodies_of(others, |types, body| rows.specialize(types, body));
        self.types.retain(|id| !is_template(&id));
    }
}

struct NamedRows {
    /// The parameters of each named type which its body splices evidence into
    row_parameters: FxHashMap<TypeId, Vec<u32>>,

    /// The specialization of each named type for the rows given to its row parameters, with any
    /// generics they mention renamed to come after its other parameters
    specialized: DashMap<(TypeId, Vec<Type>), TypeId, FxBuildHasher>,
}

impl NamedRows {
    /// Returns the type with each named type with row parameters replaced by its specialization
    fn specialize(&self, types: &TypeTable, typ: &Type) -> Type {
        if !typ.contains_named() {
            return *typ;
        }
        let TypeKind::Named(named) = typ.kind() else {
            return typ.map_children(|child| self.specialize(types, child));
        };
        let args = mapvec(&named.args, |arg| self.specialize(types, arg));
        let rows = match self.row_parameters.get(&named.id) {
            Some(rows) if !rows.is_empty() => rows,
            _ => return Type::named(named.id, named.name.clone(), args),
        };

        let kept: Vec<u32> = (0..args.len() as u32).filter(|parameter| !rows.contains(parameter)).collect();
        let (mentioned, key) = row_keys(&args, rows, kept.len() as u32);

        let new_args = kept.iter().map(|parameter| args[*parameter as usize]);
        let new_args = new_args.chain(mentioned.iter().map(|generic| Type::generic(*generic))).collect();
        let id = match self.specialized.entry((named.id, key)) {
            Entry::Occupied(specialized) => *specialized.get(),
            Entry::Vacant(entry) => {
                let generic_count = (kept.len() + mentioned.len()) as u32;
                let id = types.declare_copy(types, named.id, named.name.clone(), generic_count);
                let key = entry.key().1.clone();
                entry.insert(id);

                let mut mapping = mapvec(0..args.len() as u32, Type::generic);
                for (index, parameter) in kept.iter().enumerate() {
                    mapping[*parameter as usize] = Type::generic(index as u32);
                }
                for (row, evidence) in rows.iter().zip(&key) {
                    mapping[*row as usize] = *evidence;
                }
                let body = types.body(named.id).substitute(&mapping);
                types.define(id, self.specialize(types, &body));
                id
            },
        };
        Type::named(id, named.name.clone(), new_args)
    }
}
