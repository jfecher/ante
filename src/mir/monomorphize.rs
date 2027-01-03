//! Monomorphization specializes each generic definition for every list of types it is
//! instantiated with, so that no generics are left afterward.
//!
//! It starts from the definitions without generics and from there builds a queue of
//! instantiations to create. Each starting definition is handled concurrently by its own [Context].
use std::sync::Arc;

use dashmap::{DashMap, mapref::entry::Entry};
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{
    Callee, Definition, DefinitionId, Expr, GenericBindings, NamedType, Prim, Program, Type, TypeId, TypeKind, UnaryOp,
    Value, Var, drops::DropGlue, named::TypeTable,
};
use crate::mir::{
    builder::{DefinitionKey, lookup_definition_id},
    types::next_definition_id,
};

impl Program {
    /// This needs the whole program at once since an instantiation of a missing definition cannot
    /// be created later.
    pub(crate) fn monomorphize(mut self) -> Program {
        let shared = Instances::default();
        let drops = self.add_drop_glue(Type::evidence(Vec::new()));

        let signatures: Signatures = self
            .definitions
            .values()
            .map(|definition| (definition.id, (definition.typ, definition.generic_count)))
            .collect();

        // A generic definition is either instantiated later, once we find its type arguments,
        // or never if it is unused
        let (mut roots, generic): (Vec<Definition>, Vec<Definition>) =
            self.definitions.into_values().partition(|definition| definition.generic_count == 0);
        let generic_mains = generic.iter().filter(|definition| definition.name.as_str() == "main");
        roots.extend(generic_mains.cloned());
        let generic: Definitions = generic.into_iter().map(|definition| (definition.id, definition)).collect();
        for root in &roots {
            shared.insert((root.id, Arc::new(Vec::new())), root.id);
        }
        let original = Original { generic, signatures, types: &self.types, drops };

        let merge = |mut all: Definitions, more: Definitions| {
            all.extend(more);
            all
        };
        let definitions = roots
            .into_par_iter()
            .fold(Definitions::default, |all, root| {
                merge(all, Context::new(&shared, &original).monomorphize_from(root))
            })
            .reduce(Definitions::default, merge);

        // Every named type now has concrete arguments, and becomes an instance with none
        let instances = NamedInstances::new(&self.types);
        let mut program = Program { definitions, externals: self.externals, types: TypeTable::default() };
        program.map_value_types(|_, typ| instances.instance_type(typ));
        program.types = instances.table;
        // Most glue is for types nothing drops
        // TODO: Only add glue for the types which are dropped
        program.remove_unreachable_definitions();
        program
    }
}

type Definitions = FxHashMap<DefinitionId, Definition>;

/// A named type may be instantiated with ever larger arguments through a function in its body,
/// such as `type P t = f: fn Unit -> P (t, t)`, so the instances of each are limited
const MAX_NAMED_INSTANCES: usize = 4096;

/// The named types of the monomorphized program. There is one without arguments for each named type
/// of the original program and each list of concrete arguments it is applied to.
struct NamedInstances<'a> {
    original: &'a TypeTable,
    table: TypeTable,
    instances: DashMap<Type, Type, FxBuildHasher>,
    counts: DashMap<TypeId, usize, FxBuildHasher>,
}

impl<'a> NamedInstances<'a> {
    fn new(original: &'a TypeTable) -> Self {
        Self { original, table: TypeTable::default(), instances: DashMap::default(), counts: DashMap::default() }
    }

    /// Returns the type with each named type within it replaced by its instance
    fn instance_type(&self, typ: &Type) -> Type {
        if !typ.contains_named() {
            return *typ;
        }
        match typ.kind() {
            TypeKind::Named(named) => self.instance(typ, named),
            _ => typ.map_children(|child| self.instance_type(child)),
        }
    }

    fn instance(&self, typ: &Type, named: &NamedType) -> Type {
        if let Some(instance) = self.instances.get(typ).map(|instance| *instance) {
            return instance;
        }
        let name = Arc::new(typ.to_string());
        let id = match self.instances.entry(*typ) {
            Entry::Occupied(instance) => return *instance.get(),
            Entry::Vacant(entry) => {
                // Declared before its body is converted, which may hold it
                let id = self.table.declare_copy(self.original, named.id, name.clone(), 0);
                entry.insert(Type::named(id, name.clone(), Vec::new()));
                id
            },
        };
        let mut count = self.counts.entry(named.id).or_insert(0);
        *count += 1;
        // TODO: Reject polymorphic recursion which grows a type with a proper error in the frontend.
        // Function instances have no limit at all, and never finish.
        assert!(*count <= MAX_NAMED_INSTANCES, "`{}` has too many instances, the last being `{typ}`", named.name);
        drop(count);

        let body = self.original.unfold(typ);
        self.table.define(id, self.instance_type(&body));
        Type::named(id, name, Vec::new())
    }
}

/// The type and generic count of each definition
type Signatures = FxHashMap<DefinitionId, (Type, u32)>;

/// The program before monomorphization
struct Original<'a> {
    /// Each generic definition, which is copied for each of its instantiations
    generic: Definitions,
    signatures: Signatures,

    /// The named types of the program, still applied to their arguments
    types: &'a TypeTable,

    drops: DropGlue,
}

/// Maps each definition and the types it is instantiated with to the id of that instantiation
type Instances = DashMap<(DefinitionId, Arc<GenericBindings>), DefinitionId>;

struct Context<'local> {
    /// The type of each generic of the definition being instantiated
    bindings: Arc<GenericBindings>,
    queue: Vec<Pending>,
    finished: Definitions,

    /// Shared between every [Context]
    instances: &'local Instances,

    original: &'local Original<'local>,
}

struct Pending {
    old_id: DefinitionId,
    new_id: DefinitionId,
    bindings: Arc<GenericBindings>,
}

impl<'local> Context<'local> {
    fn new(instances: &'local Instances, original: &'local Original<'local>) -> Self {
        Self { instances, original, bindings: Default::default(), queue: Vec::new(), finished: Definitions::default() }
    }

    fn monomorphize_from(mut self, root: Definition) -> Definitions {
        self.monomorphize_definition(root);

        while let Some(item) = self.queue.pop() {
            let original = self.original.generic.get(&item.old_id).unwrap_or_else(|| {
                panic!("no definition for id {}, monomorphization needs the whole program at once", item.old_id)
            });
            let mut definition = original.clone();
            definition.id = item.new_id;
            definition.generic_count = 0;
            self.bindings = if original.generic_count == 0 { Arc::new(Vec::new()) } else { item.bindings };
            self.monomorphize_definition(definition);
        }
        self.finished
    }

    fn monomorphize_definition(&mut self, mut definition: Definition) {
        let generic = !self.bindings.is_empty();
        if generic {
            definition.for_each_type_mut(|typ| self.specialize(typ));
        }

        // Each instantiation is another name for its instance, which its uses are given instead
        let mut aliases: FxHashMap<Var, Value> = FxHashMap::default();
        let mut alias_lets = Vec::new();

        // The struct type and field index of each pointer to a field, in case it is a method
        let mut field_pointers: FxHashMap<Var, (Type, u32)> = FxHashMap::default();

        // Each expression is visited after the ones binding the variables it uses
        let reachable = definition.reachable_exprs();
        for &id in &reachable {
            let mut expr = std::mem::replace(&mut definition.exprs[id], Expr::Unreachable);
            if generic {
                if let Expr::Let { value: Prim::GlobalAddress(global), .. } = &mut expr {
                    self.remap(global);
                }
                // A generic definition referred to without an Instantiate, such as in a recursive
                // call, shares our generics
                expr.for_each_value_mut(|value| {
                    if let Value::Definition(id) = value {
                        self.remap(id);
                    }
                });
            }

            match &mut expr {
                Expr::Let { var, value, .. } => {
                    if let Prim::DropOf(typ) = value {
                        let Some((glue, generics)) = self.original.drops.resolve(self.original.types, typ) else {
                            unreachable!("the drop of `{typ}` is still generic in monomorphization")
                        };
                        *value = Prim::Instantiate(glue, Arc::new(generics));
                    }
                    if let Prim::Instantiate(target, bindings) = value {
                        let new_id = self.instance(*target, bindings.clone());
                        // The variable's type was predicted where the definition is used. The
                        // definition's own type is the accurate one if the two disagree, such as on
                        // the environment of a returned closure.
                        let instance = Value::Definition(new_id);
                        if let Some((typ, _)) = self.original.signatures.get(target) {
                            definition.vars[*var].typ = typ.substitute(bindings);
                            aliases.insert(*var, instance);
                            alias_lets.push(id);
                        }
                        *value = Prim::Unary(UnaryOp::Transmute, instance);
                    } else if let Prim::GetFieldPtr { struct_type, index, .. } = value {
                        field_pointers.insert(*var, (*struct_type, *index));
                    } else if let Some((data, slot)) = self.method_read(&definition, &field_pointers, value)
                        // Code beside data of a known producer is that producer's own
                        && let Some(code) = self.known_code(data, slot, definition.vars[*var].typ)
                    {
                        aliases.insert(*var, Value::Definition(code));
                        alias_lets.push(id);
                        *value = Prim::Unary(UnaryOp::Transmute, Value::Definition(code));
                    }
                },
                // Likewise the type of a call's result is the return type of what is called
                Expr::Call { result, callee: Callee::Function(function) | Callee::Closure(function), .. } => {
                    let function_type = match function {
                        Value::Var(function) => Some(&definition.vars[*function].typ),
                        Value::Definition(id) => self.original.signatures.get(id).map(|(typ, _)| typ),
                        _ => None,
                    };
                    if let Some(&return_type) = function_type.and_then(Type::function_return_type) {
                        definition.vars[*result].typ = return_type;
                    }
                },
                _ => (),
            }
            definition.exprs[id] = expr;
        }
        definition.inline_lets(&reachable, &alias_lets, |var| aliases.get(&var).copied());
        self.finished.insert(definition.id, definition);
    }

    /// If `value` reads a field of a dictionary, returns the type of the dictionary's data and the field's index
    fn method_read(
        &self, definition: &Definition, field_pointers: &FxHashMap<Var, (Type, u32)>, value: &Prim,
    ) -> Option<(Type, u32)> {
        let (dictionary, index) = match value {
            Prim::IndexTuple { tuple, index } => {
                let typ = match tuple {
                    Value::Definition(id) => self.original.signatures.get(id).filter(|(_, generics)| *generics == 0)?.0,
                    other => definition.local_type(other)?,
                };
                (typ, *index)
            },
            Prim::Unary(UnaryOp::Deref, Value::Var(pointer)) => field_pointers.get(pointer).copied()?,
            _ => return None,
        };
        // A dictionary's data comes after each of its fields
        let TypeKind::Named(named) = dictionary.kind() else { return None };
        let body = self.original.types.body(named.id);
        let TypeKind::Tuple(fields) = body.kind() else { return None };
        let (data, fields) = fields.split_last()?;
        ((index as usize) < fields.len()).then(|| (data.substitute(&named.args), index))
    }

    /// The instance of the code in `slot` beside data of type `data`, if that type names its producer
    fn known_code(&mut self, data: Type, slot: u32, expected: Type) -> Option<DefinitionId> {
        let TypeKind::Named(named) = data.kind() else { return None };
        let impl_name = self.original.types.definition(named.id).producer?;
        let code = lookup_definition_id(DefinitionKey::ImplMethod(impl_name, slot))?;
        let (code_type, generic_count) = self.original.signatures.get(&code)?;
        // A dictionary coerced to wider effects holds adapters rather than the impl's methods
        let matches = *generic_count as usize == named.args.len() && code_type.substitute(&named.args) == expected;
        matches.then(|| self.instance(code, Arc::new(named.args.clone())))
    }

    /// Returns the id of the given definition instantiated with the bindings, queueing it to be
    /// created if it is new
    fn instance(&mut self, id: DefinitionId, bindings: Arc<GenericBindings>) -> DefinitionId {
        let instances = self.instances;
        let key = (id, bindings);
        // Most instances already exist, and a lookup only takes a read lock
        if let Some(existing) = instances.get(&key).map(|existing| *existing) {
            return existing;
        }
        let bindings = key.1.clone();
        *instances.entry(key).or_insert_with(|| {
            let new_id = next_definition_id();
            self.queue.push(Pending { old_id: id, new_id, bindings });
            new_id
        })
    }

    /// Makes a reference to a definition from within the definition being instantiated refer to
    /// its instantiation with the same types
    fn remap(&mut self, id: &mut DefinitionId) {
        if self.original.signatures.get(id).is_some_and(|(_, generic_count)| *generic_count != 0) {
            *id = self.instance(*id, self.bindings.clone());
        }
    }

    /// Replaces each generic in the type with the type it is bound to
    fn specialize(&self, typ: &mut Type) {
        if let Some(new_type) = self.specialized(typ) {
            *typ = new_type;
        }
    }

    /// Returns None if the type contains no generic, so that it can be reused as is
    fn specialized(&self, typ: &Type) -> Option<Type> {
        typ.try_substitute(&|generic| {
            let binding = self.bindings.get(generic.0 as usize);
            Some(*binding.unwrap_or_else(|| unreachable!("unbound generic {generic:?} in monomorphization")))
        })
    }
}
