//! This module resolves what a value refers to when it is called. Both the analysis and the
//! rewrite rely on it.

use std::sync::Arc;

use crate::mir::{
    Definition, DefinitionId, Prim, Type, Value, Var,
    existentialization::analysis::Kind,
    resolve::{ConstantEnvironment, ConstantField, Lets, LetsCache, Resolver},
};

/// A definition before it is rewritten, along with what each of its variables is bound to
pub(super) struct Scope<'a> {
    cache: &'a LetsCache<'a>,
    pub(super) definition: &'a Definition,
    lets: &'a Lets,
}

impl<'a> Scope<'a> {
    pub(super) fn new(cache: &'a LetsCache<'a>, definition: &'a Definition) -> Self {
        Self { cache, definition, lets: cache.of(definition) }
    }

    fn resolver(&self) -> Resolver<'a> {
        Resolver { definition: self.definition, lets: self.lets }
    }

    /// The primitive the value is bound to, if it is a variable bound by an [Expr::Let]
    pub(super) fn prim(&self, value: Value) -> Option<(Var, &'a Prim)> {
        self.resolver().prim(value)
    }
}

/// The type arguments a definition is referenced with
#[derive(Debug, Clone)]
pub(super) enum Bindings {
    /// The referencing definition's own generics, for a reference without an `Instantiate`
    Identity,
    Explicit(Arc<Vec<Type>>),
}

impl Bindings {
    pub(super) fn get(&self, generic: u32) -> Type {
        match self {
            Bindings::Identity => Type::generic(generic),
            Bindings::Explicit(bindings) => bindings[generic as usize],
        }
    }

    /// `typ` with each generic replaced by its binding
    pub(super) fn substitute(&self, typ: &Type) -> Type {
        match self {
            Bindings::Identity => *typ,
            Bindings::Explicit(bindings) => typ.substitute(bindings),
        }
    }
}

/// What a value refers to when it is called
pub(super) enum Target {
    /// A function definition, called with the direct calling convention
    Function(DefinitionId, Bindings),
    /// A C function
    Extern,
    /// The drop of a type, read from its type info
    Drop(Type),
    /// A function value
    Value,
}

/// Resolve what a value refers to within the scope
pub(super) fn resolve(value: &Value, scope: &Scope, kind: &impl Fn(DefinitionId) -> Kind) -> Target {
    let (id, bindings) = match scope.resolver().definition_of(*value) {
        Some((id, None)) => (id, Bindings::Identity),
        Some((id, Some(bindings))) => (id, Bindings::Explicit(bindings)),
        None => {
            return match scope.prim(*value) {
                Some((_, Prim::Extern(_))) => Target::Extern,
                Some((_, Prim::DropOf(typ))) => Target::Drop(*typ),
                _ => Target::Value,
            };
        },
    };
    match kind(id) {
        Kind::Function => Target::Function(id, bindings),
        Kind::Extern => Target::Extern,
        Kind::Global | Kind::ComputedGlobal => Target::Value,
    }
}

/// A function or closure read out of a constant global. This is usually a method of a trait impl
pub(super) struct KnownClosure {
    pub(super) function: DefinitionId,
    pub(super) bindings: Bindings,
    /// The closure's environment, or `None` for a plain function
    pub(super) environment: Option<ConstantEnvironment>,
}

/// Resolve a value of the form `global.index` where `global` is a constant tuple holding a known
/// function or a closure of one, so the call can skip the uniform calling convention.
///
/// This helps speed up existentialized code noticeably.
pub(super) fn known_closure(
    value: &Value, scope: &Scope, kind: &impl Fn(DefinitionId) -> Kind,
) -> Option<KnownClosure> {
    let (_, Prim::IndexTuple { tuple, index }) = scope.prim(*value)? else { return None };
    let Value::Definition(global_id) = *tuple else { return None };
    if kind(global_id) != Kind::Global {
        return None;
    }
    let (global, _) = scope.cache.get(global_id)?;
    if global.generic_count > 0 {
        return None;
    }
    let global = Scope::new(scope.cache, global);
    let ConstantField { function, environment } = global.resolver().constant_field(*index)?;
    let Target::Function(function, bindings) = resolve(&function, &global, kind) else { return None };
    Some(KnownClosure { function, bindings, environment })
}
