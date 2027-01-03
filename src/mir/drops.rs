//! Dropping a value by its type. [Prim::DropOf] is the function which drops a value of a type.
//!
//! A type with a known head is dropped by glue, which is a generic definition for each named
//! type, tuple size and function arity. A named type's glue calls the method of its `Drop` impl,
//! or drops each of its fields if it has none. The glue is generic over the arguments of the
//! type, so it drops each of them with another [Prim::DropOf].
//!
//! What is left is the drop of a generic, which depends on how generics are lowered. Once
//! monomorphized it is the glue of the type the generic is bound to. An existential generic
//! carries it in its type info.
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Definition, DefinitionId, Expr, ExprId, Prim, Program, Type, TypeId, TypeKind, UnaryOp, Value,
    edit::{Binding, bind, call, instantiate, new_definition},
    named::{DropMethod, NamedDrop, TypeTable},
    types::PrimitiveType,
};
use crate::iterator_extensions::mapvec;

/// The glue dropping each type of a program
pub(crate) struct DropGlue {
    /// The type of the evidence a drop is given, which is empty
    evidence: Type,
    /// Drops a value of its generic, for where a drop is held as a value
    pub(crate) by_type: DefinitionId,
    nothing: DefinitionId,
    named: FxHashMap<TypeId, DefinitionId>,
    tuples: FxHashMap<usize, DefinitionId>,
    functions: FxHashMap<usize, DefinitionId>,
    array: Option<DefinitionId>,
    resume: Option<DefinitionId>,
}

/// False if dropping a value of the type does nothing
pub(crate) fn needs_drop(types: &TypeTable, typ: &Type) -> bool {
    match typ.kind() {
        TypeKind::Primitive(primitive) => *primitive == PrimitiveType::ResumeEnv,
        TypeKind::U32(_) | TypeKind::Evidence(_) => false,
        TypeKind::Generic(_) | TypeKind::Apply(..) => true,
        TypeKind::Tuple(fields) | TypeKind::Union(fields) => fields.iter().any(|field| needs_drop(types, field)),
        TypeKind::Array { element, .. } => types.array_drop().is_some() && needs_drop(types, element),
        TypeKind::Function(function) => needs_drop(types, &function.environment),
        TypeKind::Named(named) => match types.definition(named.id).drop_kind() {
            NamedDrop::Nothing => false,
            NamedDrop::Fields => needs_drop(types, &types.unfold(typ)),
            NamedDrop::Method(_) => true,
        },
    }
}

impl Program {
    /// Adds the function dropping the environment of a resume, before unwinding is lowered
    pub(crate) fn add_resume_drop(&mut self) {
        let parameters = vec![Type::RESUME_ENV, Type::evidence(Vec::new())];
        let (mut drop, arguments) = new_definition("drop_resume", 0, parameters, Type::NO_CLOSURE_ENV, Type::UNIT);
        let mut b = Vec::new();
        let state = bind(&mut drop, &mut b, Type::POINTER, Prim::Unary(UnaryOp::Transmute, arguments[0]));
        // What a resume points to starts with the code which abandons it
        let abandon_type = Type::function(vec![Type::POINTER], Type::UNIT);
        let abandon = bind(&mut drop, &mut b, abandon_type, Prim::Unary(UnaryOp::Deref, state));
        call(&mut drop, &mut b, Type::UNIT, abandon, vec![state]);
        drop.body = drop.returning(b, Value::Unit);
        self.types.set_resume_drop(drop.id);
        self.definitions.insert(drop.id, drop);
    }

    /// Adds the glue dropping each type with a known head. A drop takes `evidence` last.
    pub(crate) fn add_drop_glue(&mut self, evidence: Type) -> DropGlue {
        let (tuples, functions) = self.shapes();
        let (mut nothing, ..) = new_glue("drop_nothing", 1, Type::generic(0), evidence);
        nothing.body = nothing.returning(Vec::new(), Value::Unit);
        let (mut by_type, value, given) = new_glue("drop_by_type", 1, Type::generic(0), evidence);
        let mut glue = DropGlue {
            evidence,
            by_type: by_type.id,
            nothing: nothing.id,
            named: FxHashMap::default(),
            tuples: FxHashMap::default(),
            functions: FxHashMap::default(),
            array: None,
            resume: self.types.resume_drop(),
        };
        let mut b = Vec::new();
        glue.call_drop(&mut by_type, &mut b, value, Type::generic(0), given);
        by_type.body = by_type.returning(b, Value::Unit);
        let mut definitions = vec![nothing, by_type];
        for id in self.types.ids() {
            let definition = self.types.definition(id);
            let subject = Type::named(id, definition.name.clone(), mapvec(0..definition.generic_count, Type::generic));
            let name = format!("drop_{}", definition.name);
            let drop = match definition.drop_kind() {
                NamedDrop::Nothing => continue,
                NamedDrop::Fields if !needs_drop(&self.types, &subject) => continue,
                NamedDrop::Fields => glue.drop_named_fields(&self.types, &name, definition.generic_count, subject),
                NamedDrop::Method(method) => glue.call_method(&name, definition.generic_count, subject, method),
            };
            glue.named.insert(id, drop.id);
            definitions.push(drop);
        }
        for size in tuples {
            let fields = mapvec(0..size as u32, Type::generic);
            let name = format!("drop_tuple_{size}");
            let (mut drop, value, evidence) = new_glue(&name, size as u32, Type::tuple(fields.clone()), evidence);
            drop.body = glue.drop_fields(&self.types, &mut drop, value, &fields, evidence);
            glue.tuples.insert(size, drop.id);
            definitions.push(drop);
        }
        for arity in functions {
            let drop = glue.drop_function(arity);
            glue.functions.insert(arity, drop.id);
            definitions.push(drop);
        }
        if let Some(method) = self.types.array_drop() {
            let subject = Type::array_with_length(Type::generic(0), Type::generic(1));
            let drop = glue.call_method("drop_array", 2, subject, method);
            glue.array = Some(drop.id);
            definitions.push(drop);
        }
        self.definitions.extend(definitions.into_iter().map(|definition| (definition.id, definition)));
        glue
    }

    /// Replaces each drop of a type with a known head by the glue of the type
    pub(crate) fn resolve_drops(&mut self, glue: &DropGlue) {
        let types = &self.types;
        self.definitions.values_mut().for_each(|definition| glue.resolve_in(types, definition));
    }

    /// The size of each tuple type and the parameter count of each function type in the program
    fn shapes(&self) -> (FxHashSet<usize>, FxHashSet<usize>) {
        let mut shapes = Shapes::default();
        for definition in self.definitions.values() {
            definition.for_each_type(|typ| shapes.visit(typ));
        }
        for id in self.types.ids() {
            shapes.visit(&self.types.body(id));
        }
        (shapes.tuples, shapes.functions)
    }
}

#[derive(Default)]
struct Shapes {
    seen: FxHashSet<Type>,
    tuples: FxHashSet<usize>,
    functions: FxHashSet<usize>,
}

impl Shapes {
    fn visit(&mut self, typ: &Type) {
        if !self.seen.insert(*typ) {
            return;
        }
        match typ.kind() {
            TypeKind::Tuple(fields) => _ = self.tuples.insert(fields.len()),
            TypeKind::Function(function) => _ = self.functions.insert(function.parameters.len()),
            _ => (),
        }
        typ.any_child(|child| {
            self.visit(child);
            false
        });
    }
}

/// A new function `fn subject evidence -> Unit`, along with its two parameters
fn new_glue(name: &str, generic_count: u32, subject: Type, evidence: Type) -> (Definition, Value, Value) {
    let (definition, parameters) =
        new_definition(name, generic_count, vec![subject, evidence], Type::NO_CLOSURE_ENV, Type::UNIT);
    (definition, parameters[0], parameters[1])
}

impl DropGlue {
    /// The glue dropping the type and the generics to give it, unless its head is a generic
    pub(crate) fn resolve(&self, types: &TypeTable, typ: &Type) -> Option<(DefinitionId, Vec<Type>)> {
        let missing = |shape: &str| -> ! { panic!("there is no glue to drop the {shape} `{typ}`") };
        Some(match typ.kind() {
            TypeKind::Generic(_) | TypeKind::Apply(..) => return None,
            _ if !needs_drop(types, typ) => (self.nothing, vec![*typ]),
            TypeKind::Primitive(_) => (self.resume.unwrap_or_else(|| missing("resume")), Vec::new()),
            TypeKind::Tuple(fields) => {
                (*self.tuples.get(&fields.len()).unwrap_or_else(|| missing("tuple")), fields.clone())
            },
            TypeKind::Function(function) => {
                let arity = function.parameters.len();
                let mut generics = function.parameters.clone();
                generics.extend([function.return_type, function.environment]);
                (*self.functions.get(&arity).unwrap_or_else(|| missing("function")), generics)
            },
            TypeKind::Array { length, element } => {
                (self.array.unwrap_or_else(|| missing("array")), vec![*length, *element])
            },
            TypeKind::Named(named) => {
                (*self.named.get(&named.id).unwrap_or_else(|| missing("named type")), named.args.clone())
            },
            TypeKind::Union(_) | TypeKind::U32(_) | TypeKind::Evidence(_) => missing("value of the type"),
        })
    }

    /// The type of the function dropping a value of the type
    pub(crate) fn drop_type(&self, typ: Type) -> Type {
        Type::function(vec![typ, self.evidence], Type::UNIT)
    }

    /// Replaces each drop of a type with a known head by its glue
    fn resolve_in(&self, types: &TypeTable, definition: &mut Definition) {
        for expr in definition.exprs.values_mut() {
            if let Expr::Let { value, .. } = expr
                && let Prim::DropOf(typ) = value
                && let Some((glue, generics)) = self.resolve(types, typ)
            {
                *value = Prim::Instantiate(glue, Arc::new(generics));
            }
        }
    }

    fn call_drop(&self, d: &mut Definition, b: &mut Vec<Binding>, value: Value, typ: Type, evidence: Value) {
        let drop = bind(d, b, self.drop_type(typ), Prim::DropOf(typ));
        call(d, b, Type::UNIT, drop, vec![value, evidence]);
    }

    /// Glue calling the method of the `Drop` impl for the subject, whose data is empty
    fn call_method(&self, name: &str, generic_count: u32, subject: Type, method: DropMethod) -> Definition {
        let (mut drop, value, evidence) = new_glue(name, generic_count, subject, self.evidence);
        let (method, generics) = method;
        let mut b = Vec::new();
        let data = bind(&mut drop, &mut b, Type::POINTER, Prim::StackAlloc { value: Value::Unit, immutable: true });
        let method_type = Type::function(vec![Type::POINTER, subject, self.evidence], Type::UNIT);
        let generics = (!generics.is_empty()).then_some(generics);
        let method = instantiate(&mut drop, &mut b, method, generics, method_type);
        call(&mut drop, &mut b, Type::UNIT, method, vec![data, value, evidence]);
        drop.body = drop.returning(b, Value::Unit);
        drop
    }

    /// Glue dropping each field of a named type with no `Drop` impl
    fn drop_named_fields(&self, types: &TypeTable, name: &str, generic_count: u32, subject: Type) -> Definition {
        let (mut drop, value, evidence) = new_glue(name, generic_count, subject, self.evidence);
        let body = types.unfold(&subject);
        drop.body = match (body.tagged_variants(), body.kind()) {
            (Some(variants), _) => self.drop_variants(types, &mut drop, value, variants, evidence),
            (None, TypeKind::Tuple(fields)) => self.drop_fields(types, &mut drop, value, fields, evidence),
            (None, other) => panic!("`{subject}` is dropped field by field but is `{other}`"),
        };
        drop
    }

    /// Drops each field of a tuple then returns. The last field may be a tagged union.
    fn drop_fields(
        &self, types: &TypeTable, d: &mut Definition, tuple: Value, fields: &[Type], evidence: Value,
    ) -> ExprId {
        let mut b = Vec::new();
        for (index, field) in fields.iter().enumerate() {
            if !needs_drop(types, field) {
                continue;
            }
            let value = bind(d, &mut b, *field, Prim::IndexTuple { tuple, index: index as u32 });
            if let Some(variants) = field.tagged_variants() {
                assert_eq!(index + 1, fields.len(), "a tagged union is the last field of the tuple holding it");
                let rest = self.drop_variants(types, d, value, variants, evidence);
                return d.prepend(b, rest);
            }
            self.call_drop(d, &mut b, value, *field, evidence);
        }
        d.returning(b, Value::Unit)
    }

    /// Drops each field of the variant a tagged union holds, then returns
    fn drop_variants(
        &self, types: &TypeTable, d: &mut Definition, tagged: Value, variants: &[Type], evidence: Value,
    ) -> ExprId {
        let mut b = Vec::new();
        let tag = bind(d, &mut b, Type::tag_type(), Prim::IndexTuple { tuple: tagged, index: 0 });
        let union = bind(d, &mut b, Type::union(variants.to_vec()), Prim::IndexTuple { tuple: tagged, index: 1 });
        let mut cases = Vec::new();
        for (index, variant) in variants.iter().enumerate() {
            if !needs_drop(types, variant) {
                continue;
            }
            let TypeKind::Tuple(fields) = variant.kind() else { panic!("the variant `{variant}` is not a tuple") };
            let mut b = Vec::new();
            let payload = bind(d, &mut b, *variant, Prim::Unary(UnaryOp::Transmute, union));
            let rest = self.drop_fields(types, d, payload, fields, evidence);
            cases.push((index as u64, d.prepend(b, rest)));
        }
        let default = d.returning(Vec::new(), Value::Unit);
        let switch = d.push(Expr::Switch { value: tag, cases, default });
        d.prepend(b, switch)
    }

    /// Glue dropping a function with the given number of parameters, which drops its environment
    fn drop_function(&self, arity: usize) -> Definition {
        let parameters = mapvec(0..arity as u32, Type::generic);
        let (return_type, environment) = (Type::generic(arity as u32), Type::generic(arity as u32 + 1));
        let function = super::types::FunctionType { parameters, environment, return_type };
        let name = format!("drop_function_{arity}");
        let (mut drop, value, evidence) = new_glue(&name, arity as u32 + 2, Type::from(function), self.evidence);
        let mut b = Vec::new();
        let captured = bind(&mut drop, &mut b, environment, Prim::ClosureEnvironment(value));
        self.call_drop(&mut drop, &mut b, captured, environment, evidence);
        drop.body = drop.returning(b, Value::Unit);
        drop
    }
}
