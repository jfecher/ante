use crate::mir::TypeKind;
use std::{cell::RefCell, sync::Arc};

use dashmap::{DashMap, mapref::entry::Entry};
use inc_complete::DbGet;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use crate::{
    definition_collection::{kind_of_generic_param, visible_implicits::TypeKey},
    incremental::{DropImpl, GetItem, GetItemRaw, GetTypeBody, RawItem, TypeCheck},
    iterator_extensions::mapvec,
    mir::{
        builder::{Context, DefinitionKey, SharedIdsMap},
        named::{DropMethod, NamedDrop, TypeTable},
        types::{EffectKey, EffectName, EvidenceEntry, FunctionType, Generic, Type, TypeId, next_type_id},
    },
    name_resolution::{Origin, builtin::Builtin},
    parser::{
        cst::{Name, TopLevelItemKind},
        get_item::TraitDefinition,
        ids::{PathId, PatternId, TopLevelId, TopLevelName},
    },
    type_inference::{
        TypeBody,
        kinds::Kind,
        types::{Type as TCType, TypeBindings, TypeVariableId},
    },
};

impl<'local, Db> Context<'local, Db>
where
    Db: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<DropImpl>,
{
    pub(super) fn convert_path_type(&self, path: PathId) -> Type {
        let typ = &self.types.result.maps.path_types[&path];
        self.convert_type(typ, None)
    }

    pub(super) fn convert_pattern_type(&self, pattern: PatternId) -> Type {
        let typ = &self.types.result.maps.pattern_types[&pattern];
        self.convert_type(typ, None)
    }

    pub(super) fn convert_context(&self) -> ConvertTypeContext<'_, Db> {
        ConvertTypeContext {
            compiler: self.compiler,
            type_bindings: &self.types.bindings,
            generics_in_scope: &self.generics_in_scope,
            named: self.named_types,
            ids: self.name_to_id,
            referenced: &self.referenced_items,
        }
    }

    pub(super) fn convert_type(&self, typ: &TCType, args: Option<&[TCType]>) -> Type {
        self.convert_context().convert_type(typ, args)
    }

    /// If `typ` resolves to a `shared` user-defined type, returns its inner layout behind the pointer.
    pub(super) fn shared_inner_layout_of(&self, typ: &TCType) -> Option<Type> {
        self.convert_context().shared_inner_layout_of(typ, None)
    }

    /// The structure of the type, which is the body of a named type applied to its arguments
    pub(super) fn unfold(&self, typ: &Type) -> Type {
        self.named_types.table.unfold(typ)
    }

    /// Returns the nth field of the tuple or named type
    pub(super) fn tuple_field_type(&self, tuple: &Type, n: usize) -> Type {
        let fields = self.named_types.table.fields(tuple);
        *fields.get(n).unwrap_or_else(|| panic!("`{tuple}` has no field {n}"))
    }

    /// The index of the impl data within a dictionary of the given type, which is always its last
    /// field.
    pub(super) fn impl_data_index(&self, dictionary_type: &Type) -> u32 {
        let fields = self.named_types.table.fields(dictionary_type);
        assert!(!fields.is_empty(), "`{dictionary_type}` is not a dictionary");
        fields.len() as u32 - 1
    }
}

/// Maps type inference generics to FlatProgram generics
type GenericsInScope = FxHashMap<crate::type_inference::generics::Generic, Generic>;

pub(super) struct ConvertTypeContext<'a, Db> {
    compiler: &'a Db,
    type_bindings: &'a TypeBindings,
    generics_in_scope: &'a GenericsInScope,
    named: &'a NamedTypes,
    ids: &'a SharedIdsMap,
    referenced: &'a RefCell<FxHashSet<TopLevelId>>,
}

/// The named type of each type definition and of each impl's data, along with its body. Shared by
/// the items of a program built in parallel.
#[derive(Default)]
pub(crate) struct NamedTypes {
    ids: DashMap<TopLevelName, Declared, FxBuildHasher>,
    pub(super) table: TypeTable,
}

#[derive(Clone)]
struct Declared {
    id: TypeId,
    name: Name,
    /// The kind of each parameter, which decides how the argument given to it is converted
    kinds: Arc<[Kind]>,
}

#[derive(Clone)]
pub(super) struct Effects {
    /// Each effect in the row along with any in-scope row generics the row is still polymorphic
    /// over, in the same order as the row. Once a row generic is bound, the effects it is bound to
    /// are put in its place. So the ordering between repeats of an effect also needs to account for
    /// any generics between them.
    pub(super) items: Vec<RowItem>,
}

impl Effects {
    /// The concrete effects of the row, each carrying its capability
    pub(super) fn effects(&self) -> impl Iterator<Item = &TCType> {
        self.items.iter().filter_map(|item| match item {
            RowItem::Effect(effect) => Some(effect),
            RowItem::Generic(_) => None,
        })
    }
}

#[derive(Clone)]
pub(super) enum RowItem {
    Effect(TCType),
    Generic(Generic),
}

impl<Db> ConvertTypeContext<'_, Db>
where
    Db: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<DropImpl>,
{
    /// TODO: Converting types separately from the builder's own context ended up being unnecessary.
    pub(super) fn convert_type(&self, typ: &TCType, args: Option<&[TCType]>) -> Type {
        match typ.follow(self.type_bindings) {
            TCType::Primitive(primitive_type) => self.convert_primitive_type(*primitive_type),
            TCType::Generic(generic) => match self.generics_in_scope.get(generic) {
                Some(generic) => TypeKind::Generic(*generic).into(),
                None => panic!("the generic `{generic}` is not in scope"),
            },
            TCType::Variable(id) => {
                // Any unbound variables at this point should be defaultable with only slight
                // changes in behavior. Implicits should already be found so this won't affect
                // impl search. A residual row variable also becomes `()`, which
                // `Type::substitute_evidence` treats as empty evidence.
                self.convert_type_variable(*id, Type::tuple(Vec::new()))
            },
            TCType::Function(function_type) => {
                // Uniform evidence convention: every function takes one trailing evidence parameter.
                let mut parameters = mapvec(&function_type.parameters, |typ| self.convert_type(&typ.typ, None));
                parameters.push(self.evidence_type(&function_type.effects));
                self.build_function_type(function_type, parameters)
            },
            TCType::Application(constructor, new_args) => {
                assert!(args.is_none());
                match constructor.follow(self.type_bindings) {
                    TCType::Primitive(crate::type_inference::types::PrimitiveType::Array) => {
                        return self.convert_array_application(new_args);
                    },
                    TCType::Primitive(crate::type_inference::types::PrimitiveType::ImplData(name)) => {
                        return self.impl_data_type(*name, new_args);
                    },
                    // A generic standing for a type constructor, such as the f in `f a`
                    head @ (TCType::Generic(_) | TCType::Variable(_)) => {
                        let new_args = mapvec(new_args.iter(), |arg| self.convert_type(arg, None));
                        return Type::apply(self.convert_type(head, None), &new_args);
                    },
                    _ => (),
                }
                self.convert_type(constructor, Some(new_args))
            },
            TCType::UserDefined(origin) => self.convert_type_origin(*origin, args),
            TCType::Forall(_, typ) => self.convert_type(typ, args),
            TCType::Tuple(elements) => {
                let elements = mapvec(elements.iter(), |t| self.convert_type(t, None));
                Type::tuple(elements)
            },
            // Carry through to Mir so monomorphization can substitute into Array lengths.
            TCType::U32(n) => Type::u32(*n),
            // A row used as a type (e.g. a row-generic instantiation binding) is its evidence.
            TCType::Effects(_) => self.evidence_type(typ),
            TCType::Place(..) | TCType::Places(_) | TCType::PlaceProjection(..) => Type::UNIT,
        }
    }

    /// The canonical evidence type of an effect row
    pub(super) fn evidence_type(&self, effects: &TCType) -> Type {
        self.row_evidence_type(&self.split_row(effects))
    }

    pub(super) fn row_evidence_type(&self, row: &Effects) -> Type {
        Type::evidence(self.row_evidence_entries(row))
    }

    /// Returns the evidence entries for `row`, in the same order as the row
    pub(super) fn row_evidence_entries(&self, row: &Effects) -> Vec<EvidenceEntry> {
        mapvec(&row.items, |item| match item {
            RowItem::Effect(effect) => EvidenceEntry::Capability {
                key: self.effect_key(effect),
                capability: self.effect_capability_tuple_type_of(effect),
            },
            RowItem::Generic(generic) => EvidenceEntry::Rest { generic: *generic },
        })
    }

    /// The generic a row's open end converts to
    fn row_generic(&self, generic: &TCType) -> Generic {
        match self.convert_type(generic, None).kind() {
            TypeKind::Generic(generic) => *generic,
            other => panic!("row end `{generic:?}` is not a generic in scope, it converted to `{other}`"),
        }
    }

    /// Converts an effect in a row to the key used to refer to it within evidence
    pub(super) fn effect_key(&self, effect: &TCType) -> EffectKey {
        if is_non_local_return(effect, self.type_bindings) {
            return EffectKey { effect: EffectName::NonLocalReturn, args: Vec::new() };
        }
        let Some((name, args)) = effect.definition_head(self.type_bindings) else {
            panic!("effect_key: not an effect type: {effect:?}");
        };
        self.effect_key_of(name, args)
    }

    /// The identity of the effect `name` applied to `args` within evidence
    pub(super) fn effect_key_of(&self, name: TopLevelName, args: Option<&[TCType]>) -> EffectKey {
        let kinds = self.declare_named(name).kinds;
        // An effect may be performed where other places are allowed, so its key leaves them out
        let args = mapvec(args.unwrap_or(&[]).iter().enumerate(), |(index, arg)| match kinds.get(index) {
            Some(Kind::Place) => Type::UNIT,
            _ => self.convert_type(arg, None),
        });
        EffectKey { effect: EffectName::Declared(name), args }
    }

    /// Resolves a row into its concrete effects and its open ends.
    pub(super) fn split_row(&self, effects: &TCType) -> Effects {
        let mut items = Vec::new();
        self.collect_row_items(effects, &mut items);
        Effects { items }
    }

    /// Recursively flattens `typ` into concrete effects and any open ends
    fn collect_row_items(&self, typ: &TCType, items: &mut Vec<RowItem>) {
        let followed = typ.follow(self.type_bindings);
        match followed {
            TCType::Effects(_) => {
                for effect in followed.effect_entries() {
                    self.collect_row_items(effect, items);
                }
            },
            // An unbound variable is only open if it is one of the enclosing function's own generics,
            // anything else is defaulted to `pure`
            TCType::Generic(_) | TCType::Variable(_) if self.is_open_end(followed) => {
                items.push(RowItem::Generic(self.row_generic(followed)));
            },
            TCType::Variable(_) => (),
            other if other.is_error() => (),
            // No reason to carry capabilities for effects with no operations
            effect if effect.is_empty_effect(self.type_bindings, self.compiler) => (),
            effect => items.push(RowItem::Effect(effect.clone())),
        }
    }

    /// The data of the impl `name` applied to its generics, a named type holding the impl's parameters
    pub(super) fn impl_data_type(&self, name: TopLevelName, generics: &[TCType]) -> Type {
        self.apply_declared(self.declare_impl_data(name), generics)
    }

    fn declare_impl_data(&self, name: TopLevelName) -> Declared {
        if let Some(declared) = self.named.ids.get(&name) {
            return declared.clone();
        }
        let RawItem(_, context) = GetItemRaw(name.top_level_item).get(self.compiler);
        let type_name = Arc::new(format!("{}_data", context.names[name.local_name_id]));
        let impl_type = TypeCheck(name.top_level_item).get(self.compiler).get_generalized(name.local_name_id);
        let (generics, kinds, parameters) = match &impl_type {
            TCType::Forall(generics, body) => {
                (generics.iter().copied().collect(), generics.kinds().into(), body.as_ref())
            },
            other => (Vec::new(), Arc::from([]), other),
        };
        let declared = Declared { id: next_type_id(), name: type_name, kinds };
        if let Some(existing) = self.declare_once(name, &declared, Some(name)) {
            return existing;
        }

        // The body holds each parameter, in terms of the impl's own generics
        let fields = self.with_own_generics(&generics, |context| match parameters {
            TCType::Function(function) => {
                mapvec(&function.parameters, |parameter| context.convert_type(&parameter.typ, None))
            },
            _ => Vec::new(),
        });
        self.named.table.define(declared.id, Type::tuple(fields));
        declared
    }

    /// Declares `declared` as the named type of `name`, unless another thread already declared one
    fn declare_once(
        &self, name: TopLevelName, declared: &Declared, producer: Option<TopLevelName>,
    ) -> Option<Declared> {
        match self.named.ids.entry(name) {
            Entry::Occupied(existing) => Some(existing.get().clone()),
            Entry::Vacant(entry) => {
                // Declared before anyone else can find the id, since they may unfold it
                let generic_count = declared.kinds.len() as u32;
                self.named.table.declare_with_producer(declared.id, declared.name.clone(), generic_count, producer);
                entry.insert(declared.clone());
                None
            },
        }
    }

    /// Calls `f` with a context converting types in terms of `generics`, numbered in order
    fn with_own_generics<T>(
        &self, generics: &[crate::type_inference::generics::Generic], f: impl FnOnce(&ConvertTypeContext<Db>) -> T,
    ) -> T {
        let generics_in_scope = generics.iter().enumerate().map(|(i, generic)| (*generic, Generic(i as u32))).collect();
        f(&ConvertTypeContext {
            generics_in_scope: &generics_in_scope,
            type_bindings: &TypeBindings::default(),
            ..*self
        })
    }

    /// The layout of a dictionary of the given trait applied to the arguments. It holds each of the
    /// trait's members followed by the data of the impl the dictionary was created from. Each
    /// method takes a pointer to that impl data as its first parameter, which is how it reads the
    /// impl's parameters.
    fn dictionary_type(&self, trait_: &TraitDefinition, args: Option<&[TCType]>) -> (Type, Option<Arc<[Name]>>) {
        let body = GetTypeBody(trait_.type_name(), args.map(<[_]>::to_vec)).get(self.compiler);
        let methods = trait_.method_flags(self.compiler);
        let members = trait_fields(&body);
        let mut fields = mapvec(members.iter().zip(methods), |((_, member), is_method)| {
            let member = self.convert_type(member, None);
            if is_method { method_field_type(member) } else { member }
        });

        let impl_data = args.and_then(|args| args.get(trait_.impl_generic_index()));
        let impl_data = impl_data.expect("a dictionary type is given its impl data");
        fields.push(self.convert_type(impl_data, None));
        let names = members.iter().map(|(name, _)| name.clone()).chain([Arc::new("impl_data".to_string())]);
        (Type::tuple(fields), Some(names.collect()))
    }

    /// The type body of the trait of a trait dictionary type
    pub(super) fn trait_members(&self, dictionary: &TCType) -> Arc<TypeBody> {
        let Some((name, args)) = dictionary.definition_head(self.type_bindings) else {
            panic!("`{dictionary:?}` is not a trait");
        };
        GetTypeBody(name, args.map(<[_]>::to_vec)).get(self.compiler)
    }

    /// C-compatible conversion (no evidence parameter) for `extern` symbols and `resume`
    pub(super) fn convert_c_function_type(&self, typ: &TCType) -> Type {
        let TCType::Function(function_type) = typ.follow(self.type_bindings) else {
            return self.convert_type(typ, None);
        };
        let parameters = mapvec(&function_type.parameters, |typ| self.convert_type(&typ.typ, None));
        self.build_function_type(function_type, parameters)
    }

    /// The capability of the effect applied to the arguments, which is the named type holding each
    /// of its operations
    pub(super) fn effect_capability_tuple_type(&self, effect: TopLevelName, args: Option<&[TCType]>) -> Type {
        self.named_type(effect, args)
    }

    /// The body of an effect's capability, holding each operation in declared order, along with
    /// their names. An operation may take a function performing the effect itself, so this is
    /// only ever converted once, as the body of a named type.
    fn capability_body(&self, effect_item: TopLevelId, args: Option<&[TCType]>) -> (Type, Option<Arc<[Name]>>) {
        let RawItem(item, context) = GetItemRaw(effect_item).get(self.compiler);
        let TopLevelItemKind::EffectDefinition(effect) = &item.kind else {
            panic!("capability_body: item is not an effect definition");
        };
        let checked = TypeCheck(effect_item).get(self.compiler);
        let fields = mapvec(effect.body.iter(), |decl| {
            let method_type = checked.get_generalized(decl.name);
            let method_type = crate::type_inference::type_body::apply_type_constructor(&method_type, args, &checked);
            self.convert_operation_type(&method_type)
        });
        let names = effect.body.iter().map(|decl| context.names[decl.name].clone()).collect();
        (Type::tuple(fields), Some(names))
    }

    /// An effect operation's own signature, as provided by a handler branch: no capability parameters, `Pointer` environment.
    fn convert_operation_type(&self, typ: &TCType) -> Type {
        let TCType::Function(function_type) = typ.follow(self.type_bindings) else {
            return self.convert_type(typ, None);
        };
        let parameters = mapvec(&function_type.parameters, |typ| self.convert_type(&typ.typ, None));
        let return_type = self.convert_type(&function_type.return_type, None);
        Type::from(FunctionType { parameters, environment: Type::POINTER, return_type })
    }

    pub(super) fn build_function_type(
        &self, function_type: &crate::type_inference::types::FunctionType, parameters: Vec<Type>,
    ) -> Type {
        let environment = match function_type.environment.follow(self.type_bindings) {
            TCType::Variable(id) => self.convert_type_variable(*id, Type::NO_CLOSURE_ENV),
            other => self.convert_type(other, None),
        };
        let return_type = self.convert_type(&function_type.return_type, None);
        Type::from(FunctionType { parameters, environment, return_type })
    }

    fn is_open_end(&self, typ: &TCType) -> bool {
        match typ {
            TCType::Generic(_) => true,
            TCType::Variable(id) => {
                let generic = crate::type_inference::generics::Generic::Inferred(*id);
                self.generics_in_scope.contains_key(&generic)
            },
            _ => false,
        }
    }

    /// Resolves an entry of an effect row to its capability tuple type
    pub(super) fn effect_capability_tuple_type_of(&self, effect: &TCType) -> Type {
        // The capability is the return point being returned to
        if is_non_local_return(effect, self.type_bindings) {
            return Type::POINTER;
        }
        let Some((name, args)) = effect.definition_head(self.type_bindings) else {
            panic!("effect_capability_tuple_type_of: not an effect type: {effect:?}");
        };
        self.effect_capability_tuple_type(name, args)
    }

    fn convert_type_variable(&self, id: TypeVariableId, default: Type) -> Type {
        let generic = crate::type_inference::generics::Generic::Inferred(id);
        self.generics_in_scope.get(&generic).map_or(default, |g| TypeKind::Generic(*g).into())
    }

    /// Builds the Mir array type for an applied `Array n t`.
    fn convert_array_application(&self, new_args: &[TCType]) -> Type {
        assert_eq!(new_args.len(), 2, "Array applied to wrong arity; kind-checking should reject this");
        let length_type = new_args[0].follow(self.type_bindings);
        let elem = self.convert_type(&new_args[1], None);
        let array = TypeKey::Primitive(crate::type_inference::types::PrimitiveType::Array);
        if self.named.table.array_drop().is_none()
            && let Some(impl_name) = DropImpl(array).get(self.compiler)
        {
            self.named.table.set_array_drop(self.drop_method(impl_name));
        }
        let length = match length_type {
            TCType::U32(n) => Type::u32(*n),
            TCType::Generic(generic) => match self.generics_in_scope.get(generic) {
                Some(generic) => TypeKind::Generic(*generic).into(),
                None => panic!("the array length `{generic}` is not in scope"),
            },
            other => unreachable!("Array length is not a TypeLevelU32 or Generic: {other:?}"),
        };
        Type::array_with_length(length, elem)
    }

    fn convert_type_origin(&self, origin: Origin, args: Option<&[TCType]>) -> Type {
        match origin {
            Origin::TopLevelDefinition(id) => {
                let (item, _) = GetItem(id.top_level_item).get(self.compiler);
                if let Some(definition) = item.type_definition() {
                    // Shared types are always represented as a pointer in Mir.
                    if definition.shared_mutability(id.local_name_id).is_some() {
                        return Type::POINTER;
                    }
                    // An effect used as a type is the evidence of the row holding just that effect
                    if definition.kind.is_effect() {
                        if definition.is_empty_effect() {
                            return Type::evidence(Vec::new());
                        }
                        let capability = self.effect_capability_tuple_type(id, args);
                        let key = self.effect_key_of(id, args);
                        return Type::evidence(vec![EvidenceEntry::Capability { key, capability }]);
                    }
                }
                self.named_type(id, args)
            },
            Origin::Local(_) => unreachable!("Types cannot be declared locally"),
            Origin::TraitMember(_) | Origin::EffectOperation { .. } => unreachable!("Ability members are not types"),
            Origin::TypeResolution(_) | Origin::ArgumentResolution => {
                unreachable!("Types should never be Origin::TypeResolution or ArgumentResolution")
            },
            Origin::Builtin(builtin) => self.convert_builtin_type(builtin),
        }
    }

    /// The named type of the given type definition applied to the arguments. Its body is converted
    /// the first time any item refers to it.
    fn named_type(&self, name: TopLevelName, args: Option<&[TCType]>) -> Type {
        self.apply_declared(self.declare_named(name), args.unwrap_or(&[]))
    }

    /// The declared named type applied to `args`, each converted according to its parameter's kind
    fn apply_declared(&self, declared: Declared, args: &[TCType]) -> Type {
        let args = args.iter().zip(declared.kinds.iter());
        let args = mapvec(args, |(arg, kind)| match kind {
            Kind::Effect => self.evidence_type(arg),
            Kind::Place => Type::UNIT,
            _ => self.convert_type(arg, None),
        });
        Type::named(declared.id, declared.name, args)
    }

    fn declare_named(&self, name: TopLevelName) -> Declared {
        if let Some(declared) = self.named.ids.get(&name) {
            return declared.clone();
        }
        let (item, context) = GetItem(name.top_level_item).get(self.compiler);
        let definition = item.type_definition().expect("a named type is a type definition");
        let declared = Declared {
            id: next_type_id(),
            name: context[name.local_name_id].clone(),
            kinds: definition.generics.iter().map(kind_of_generic_param).collect(),
        };
        let id = declared.id;
        if let Some(existing) = self.declare_once(name, &declared, None) {
            return existing;
        }
        let key = TypeKey::UserDefined(Origin::TopLevelDefinition(name));
        let drop = match DropImpl(key).get(self.compiler) {
            _ if definition.kind.is_ability() => NamedDrop::Nothing,
            Some(impl_name) => NamedDrop::Method(self.drop_method(impl_name)),
            None => NamedDrop::Fields,
        };
        self.named.table.set_drop(id, drop);

        // The body is in terms of the definition's own generics, in the order it declares them
        let own = mapvec(&definition.generics, |parameter| {
            crate::type_inference::generics::Generic::Named(Origin::Local(parameter.name))
        });
        let (body, field_names) = self.with_own_generics(&own, |context| {
            let own = mapvec(&own, |generic| TCType::Generic(*generic));
            context.expand_user_defined_body(name, (!own.is_empty()).then_some(&own[..]))
        });
        self.named.table.set_field_names(id, field_names);
        self.named.table.define(id, body);
        declared
    }

    /// The method of a `Drop` impl, with its generics in terms of the arguments of the type it is for
    fn drop_method(&self, impl_name: TopLevelName) -> DropMethod {
        let id = super::definition_id(self.ids, self.referenced, DefinitionKey::ImplMethod(impl_name, 0));

        let impl_type = TypeCheck(impl_name.top_level_item).get(self.compiler).get_generalized(impl_name.local_name_id);
        let TCType::Forall(generics, body) = &impl_type else { return (id, Arc::new(Vec::new())) };
        let subject_args = match body.as_ref() {
            TCType::Application(_, args) => match args.first() {
                Some(TCType::Application(_, subject_args)) => subject_args.as_slice(),
                _ => &[],
            },
            _ => &[],
        };
        let bindings = mapvec(generics.iter(), |generic| {
            let position = subject_args.iter().position(|arg| matches!(arg, TCType::Generic(arg) if arg == generic));
            position.map_or(Type::UNIT, |position| Type::generic(position as u32))
        });
        (id, Arc::new(bindings))
    }

    /// Look through `Type::Application` and `Type::UserDefined` to find a top-level type
    /// definition. If it is shared, return the inner layout the pointer wraps.
    fn shared_inner_layout_of(&self, typ: &TCType, args: Option<&[TCType]>) -> Option<Type> {
        match typ.follow(self.type_bindings) {
            TCType::Application(constructor, new_args) => {
                assert!(args.is_none());
                self.shared_inner_layout_of(constructor, Some(new_args))
            },
            TCType::Forall(_, inner) => self.shared_inner_layout_of(inner, args),
            TCType::UserDefined(Origin::TopLevelDefinition(id)) => {
                let (item, _) = GetItem(id.top_level_item).get(self.compiler);
                let definition = item.type_definition()?;
                definition.shared_mutability(id.local_name_id).map(|_| self.named_type(*id, args))
            },
            _ => None,
        }
    }

    /// The body of the given type definition applied to the arguments, along with the source name
    /// of each of its fields if it is a struct
    fn expand_user_defined_body(&self, id: TopLevelName, args: Option<&[TCType]>) -> (Type, Option<Arc<[Name]>>) {
        if let Some(trait_) = TraitDefinition::get(id, self.compiler) {
            return self.dictionary_type(&trait_, args);
        }
        let (item, _) = GetItem(id.top_level_item).get(self.compiler);
        if item.type_definition().is_some_and(|definition| definition.kind.is_effect()) {
            return self.capability_body(id.top_level_item, args);
        }
        let body = GetTypeBody(id, args.map(|args| args.to_vec())).get(self.compiler);
        let field_names = match body.as_ref() {
            TypeBody::Product { fields, .. } => Some(fields.iter().map(|(name, _)| name.clone()).collect()),
            TypeBody::Sum(_) => None,
        };
        (self.convert_type_body(&body, self.common_field_count(id)), field_names)
    }

    /// Number of with-clause fields on the union type `id` names
    pub(super) fn common_field_count(&self, id: TopLevelName) -> usize {
        id.common_field_count(self.compiler)
    }

    /// Like `common_field_count`, but resolves `typ` to its top-level definition first.
    pub(super) fn common_field_count_of_type(&self, typ: &TCType) -> usize {
        match typ.follow(self.type_bindings) {
            TCType::Application(constructor, _) => self.common_field_count_of_type(constructor),
            TCType::Forall(_, inner) => self.common_field_count_of_type(inner),
            TCType::UserDefined(Origin::TopLevelDefinition(id)) => self.common_field_count(*id),
            _ => 0,
        }
    }

    /// Converts a type body to the general representation of that type.
    ///
    /// Generally this is straightforward but with-clause fields on a union type are hoisted out
    /// of the union into an outer tuple: `(common_fields.., (tag, Union[variant_tuples...]))`.
    fn convert_type_body(&self, body: &TypeBody, common_field_count: usize) -> Type {
        match body {
            TypeBody::Product { fields, .. } => {
                Type::tuple(mapvec(fields, |(_, field)| self.convert_type(field, None)))
            },
            TypeBody::Sum(variants) => {
                let k = common_field_count;
                let union = Type::union(mapvec(variants, |(_, _, fields)| {
                    Type::tuple(mapvec(&fields[..fields.len() - k], |(_, field)| self.convert_type(field, None)))
                }));
                let tagged = Type::tuple(vec![Type::tag_type(), union]);
                if k == 0 {
                    tagged
                } else {
                    let (_, _, first_variant_fields) = &variants[0];
                    let mut outer = mapvec(&first_variant_fields[first_variant_fields.len() - k..], |(_, field)| {
                        self.convert_type(field, None)
                    });
                    outer.push(tagged);
                    Type::tuple(outer)
                }
            },
        }
    }

    fn convert_builtin_type(&self, builtin: Builtin) -> Type {
        match builtin {
            Builtin::Unit => Type::UNIT,
            Builtin::Char => Type::CHAR,
            Builtin::Bool => Type::BOOL,
            Builtin::Ptr => Type::POINTER,
            Builtin::Array => unreachable!("bare Array reached Mir; kind-checking should reject partial application"),
            // LLVM has no bottom type. The builder pairs every divergent call with an
            // `Unreachable` terminator, so the erased Unit is dead at runtime.
            Builtin::Never => Type::UNIT,
            Builtin::Intrinsic => unreachable!("Builtin::Intrinsic is not a type"),
            // An effect used as a type is the evidence of the row holding just that effect
            Builtin::NonLocalReturn => {
                let key = EffectKey { effect: EffectName::NonLocalReturn, args: Vec::new() };
                Type::evidence(vec![EvidenceEntry::Capability { key, capability: Type::POINTER }])
            },
        }
    }

    fn convert_primitive_type(&self, typ: crate::type_inference::types::PrimitiveType) -> Type {
        match typ {
            crate::type_inference::types::PrimitiveType::Error => unreachable!("a program with errors reached Mir"),
            crate::type_inference::types::PrimitiveType::Unit => Type::UNIT,
            crate::type_inference::types::PrimitiveType::Bool => Type::BOOL,
            crate::type_inference::types::PrimitiveType::Pointer => Type::POINTER,
            crate::type_inference::types::PrimitiveType::Char => Type::CHAR,
            // Nothing ever holds a value of it
            crate::type_inference::types::PrimitiveType::Never => Type::UNIT,
            crate::type_inference::types::PrimitiveType::Int(kind) => Type::int(kind),
            crate::type_inference::types::PrimitiveType::Float(kind) => Type::float(kind),
            crate::type_inference::types::PrimitiveType::Reference => Type::POINTER,
            crate::type_inference::types::PrimitiveType::Array => {
                unreachable!("bare Array reached Mir; applied form is handled in convert_type")
            },
            crate::type_inference::types::PrimitiveType::NoClosureEnv => Type::NO_CLOSURE_ENV,
            crate::type_inference::types::PrimitiveType::ResumeEnv => Type::RESUME_ENV,
            crate::type_inference::types::PrimitiveType::Once | crate::type_inference::types::PrimitiveType::Many => {
                unreachable!("only found in a function type's `once`, which is not converted")
            },
            crate::type_inference::types::PrimitiveType::ImplData(name) => self.impl_data_type(name, &[]),
        }
    }
}

/// The name and type of each member of a trait's type body
pub(super) fn trait_fields(body: &TypeBody) -> &[(Name, TCType)] {
    match body {
        TypeBody::Product { fields, .. } => fields,
        TypeBody::Sum(_) => unreachable!("a trait's type body is always a product"),
    }
}

/// The type of a dictionary field holding a method of the function type `method`, which takes a
/// pointer to its impl's data as its first parameter
pub(super) fn method_field_type(method: Type) -> Type {
    match method.kind() {
        TypeKind::Function(function) => {
            let mut function = function.clone();
            function.parameters.insert(0, Type::POINTER);
            Type::from(function)
        },
        _ => method,
    }
}

/// True if the effect is [Builtin::NonLocalReturn]
fn is_non_local_return(effect: &TCType, bindings: &crate::type_inference::types::TypeBindings) -> bool {
    *effect.follow(bindings) == TCType::NON_LOCAL_RETURN
}
