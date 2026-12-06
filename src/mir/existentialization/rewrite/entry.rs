//! Setting up a rewritten definition: its signature, its parameters' replacements, and the
//! storage of dynamic continuation parameters.

use rustc_hash::FxHashMap;

use crate::{
    iterator_extensions::mapvec,
    mir::{
        Definition, DefinitionKind, Type, Value, Var,
        existentialization::{
            Shared,
            analysis::Kind,
            builder::FunctionBuilder,
            resolve::Scope,
            rewrite::{Rewriter, destinations::destination_hints},
        },
    },
};

impl<'a> Rewriter<'a> {
    /// Rewrite a definition taking the direct calling convention
    pub(super) fn new(shared: &'a Shared<'a>, old: &'a Definition) -> Self {
        if shared.uniform(old.id) {
            return Self::new_uniform(shared, old);
        }
        let types = &shared.types;
        let needed = shared.needed(old.id);
        let kind = shared.kind(old.id);
        let stays_global = matches!(kind, Kind::Global | Kind::Extern);
        let has_result_slot = shared.has_result_slot(old.id);

        let old_parameters = &old.parameter_types();
        let mut parameters = Vec::with_capacity(old_parameters.len() + 2);
        if !needed.is_empty() {
            parameters.push(Type::POINTER);
        }
        parameters.extend(old_parameters.iter().map(|typ| shared.parameter_type(typ)));
        if has_result_slot {
            parameters.push(Type::POINTER);
        }

        let typ = if kind == Kind::Extern {
            types.lower_c(&old.typ)
        } else if stays_global {
            types.lower(&old.typ)
        } else {
            let return_type = if has_result_slot { Type::POINTER } else { types.lower(&shared.return_type(old.id)) };
            Type::function(parameters.clone(), return_type)
        };

        let definition_kind = if stays_global { DefinitionKind::Global } else { DefinitionKind::Function };
        let mut builder = FunctionBuilder::new(shared, old.name.clone(), old.id, definition_kind, typ, needed);
        if stays_global {
            builder.keep_aggregates_in_ssa();
        }
        let parameters = mapvec(parameters, |typ| builder.push_parameter(typ));
        let mut parameters = parameters.into_iter();
        if !needed.is_empty() {
            builder.set_metadata(parameters.next().unwrap(), shared.keys(old.id));
        }

        let mut values = FxHashMap::default();
        for parameter in &old.parameters {
            let value = parameters.next().unwrap();
            if let Value::Var(new) = value {
                builder.function.vars[new].name = old.vars[*parameter].name.clone();
            }
            values.insert(*parameter, value);
        }
        let result_slot = parameters.next();

        Self::finish_new(builder, old, values, result_slot)
    }

    /// Rewrite a function that is only ever used as a function value so it takes the uniform
    /// calling convention itself and needs no value thunk
    fn new_uniform(shared: &'a Shared<'a>, old: &'a Definition) -> Self {
        let (mut builder, addresses, result) = FunctionBuilder::new_uniform(shared, old.name.clone(), old.id, old);
        let mut values = FxHashMap::default();
        for (address, parameter) in addresses.into_iter().zip(&old.parameters) {
            let typ = &old.vars[*parameter].typ;
            let value = if builder.indirect(typ) { address } else { builder.load_immutable(address, typ) };
            if let Value::Var(new) = value
                && builder.function.vars[new].name.is_none()
            {
                builder.function.vars[new].name = old.vars[*parameter].name.clone();
            }
            values.insert(*parameter, value);
        }
        Self::finish_new(builder, old, values, Some(result))
    }

    fn finish_new(
        builder: FunctionBuilder<'a>, old: &'a Definition, values: FxHashMap<Var, Value>, result_slot: Option<Value>,
    ) -> Self {
        let materialized = &builder.shared.info[&old.id].materialized;
        let hints = destination_hints(old, result_slot.is_some(), &|typ: &Type| builder.indirect(typ));
        let scope = Scope::new(builder.shared.lets, old);
        Self {
            builder,
            old,
            scope,
            values,
            conts: FxHashMap::default(),
            materialized,
            parameter_slots: FxHashMap::default(),
            result_slot,
            hints,
            destinations: FxHashMap::default(),
            unfinished: Vec::new(),
        }
    }
}
