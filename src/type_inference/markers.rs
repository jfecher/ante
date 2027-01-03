//! `Send` and `Sync` are marker traits: they have no members, and the compiler derives them from
//! the structure of a type wherever no impl is written for it.
//!
//! - A primitive is both, except for `Ptr`, which is neither.
//! - A function is whatever its environment is.
//! - A `resume` is `Send` if everything its handle uses from outside is, along with the types its
//!   operations pass, and it performs no effect with operations.
//! - An `imm` or `ref` reference is both if its element is `Sync`. A `mut` reference also needs
//!   its element to be `Send`, since the element can be moved out through it.
//! - A type definition is whatever all of its fields are. A `shared` type is aliased by every
//!   copy of it, so its fields have to be both, and a `shared mut` type is neither.
//! - A trait dictionary is whatever the parameters of its impl are.
//!
//! Anything else needs an impl: a type holding a `Ptr` opts in by writing one.

use std::collections::BTreeSet;

use crate::{
    diagnostics::{Diagnostic, Location},
    incremental::{GetItem, TypeCheck},
    parser::{
        cst::{self, TopLevelItemKind},
        ids::{NameId, TopLevelId, TopLevelName},
    },
    type_inference::{
        TypeChecker,
        affine::prelude_trait,
        places::{EntryRoot, Mutability, PlaceRoot, RESUME_HANDLE_DEPTH},
        type_body::TypeBody,
        types::{PrimitiveType, Type, TypeBindings},
    },
};

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub(super) enum Marker {
    Send,
    Sync,
}

/// Nesting limit for deriving a marker of a type recursive at ever larger arguments
const MAX_DERIVATION_DEPTH: usize = 64;

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    /// The Prelude's trait for `marker` and its number of generics, caching them
    fn marker_trait(&mut self, marker: Marker) -> (TopLevelName, usize) {
        let compiler = self.compiler;
        match marker {
            Marker::Send => *self.send_trait.get_or_insert_with(|| prelude_trait(compiler, "Send", 1)),
            Marker::Sync => *self.sync_trait.get_or_insert_with(|| prelude_trait(compiler, "Sync", 1)),
        }
    }

    /// If `target` is `Send t` or `Sync t`, returns which along with `t`
    pub(super) fn marker_subject(&mut self, target: &Type) -> Option<(Marker, Type)> {
        [Marker::Send, Marker::Sync].into_iter().find_map(|marker| {
            let trait_ = self.marker_trait(marker).0;
            Some((marker, self.trait_subject(target, trait_)?))
        })
    }

    /// True if `typ` is known to be `marker` using the local implicits `in_scope`
    pub(super) fn type_is_marker_in(
        &mut self, marker: Marker, typ: &Type, location: &Location, in_scope: &[NameId],
    ) -> bool {
        if let Some(decided) = self.structural_marker(marker, typ, location, in_scope) {
            return decided;
        }
        if self.item.markers_in_progress.contains(&(marker, typ.follow_all(&self.bindings))) {
            return true;
        }
        // A type derived within another may only hold while that one is in progress
        let cacheable = self.item.markers_in_progress.is_empty();
        let trait_ = self.marker_trait(marker);
        self.trait_holds_memoized(trait_, typ, location.clone(), in_scope, cacheable)
    }

    /// Whether `typ` is `marker`, if that is decided by its structure rather than by an impl
    pub(super) fn structural_marker(
        &mut self, marker: Marker, typ: &Type, location: &Location, in_scope: &[NameId],
    ) -> Option<bool> {
        let typ = self.follow_type(typ).clone();
        if let Some(impl_) = typ.impl_data_name(&self.bindings) {
            return Some(self.impl_data_is_marker(marker, impl_, &typ, location, in_scope));
        }
        if typ.is_resume_env(&self.bindings) {
            return Some(marker == Marker::Send && self.resume_is_send(&typ, location, in_scope));
        }
        if let Some(impl_data) = typ.impl_arg(&self.bindings, self.compiler).cloned() {
            return Some(self.type_is_marker_in(marker, &impl_data, location, in_scope));
        }
        match &typ {
            Type::Primitive(PrimitiveType::Pointer) => Some(false),
            Type::Primitive(_) | Type::U32(_) => Some(true),
            Type::Function(function) => Some(self.type_is_marker_in(marker, &function.environment, location, in_scope)),
            Type::Tuple(elements) => {
                Some(elements.iter().all(|element| self.type_is_marker_in(marker, element, location, in_scope)))
            },
            Type::Application(constructor, arguments) => match self.follow_type(constructor) {
                Type::Primitive(PrimitiveType::Pointer) => Some(false),
                Type::Primitive(PrimitiveType::Reference) if arguments.len() == 2 => {
                    let mutable =
                        self.places_mutability(&arguments[0], &TypeBindings::default()) == Mutability::Mutable;
                    Some(
                        self.type_is_marker_in(Marker::Sync, &arguments[1], location, in_scope)
                            && (!mutable || self.type_is_marker_in(Marker::Send, &arguments[1], location, in_scope)),
                    )
                },
                Type::Primitive(_) => {
                    Some(arguments.iter().all(|argument| self.type_is_marker_in(marker, argument, location, in_scope)))
                },
                _ => None,
            },
            // Rows are not values
            Type::Places(_) | Type::Place(..) | Type::PlaceProjection(..) | Type::Effects(_) => Some(true),
            Type::Forall(_, body) => self.structural_marker(marker, body, location, in_scope),
            Type::UserDefined(_) | Type::Generic(_) | Type::Variable(_) => None,
        }
    }

    /// A resume runs the rest of its handled expression and its handle's branches on the thread calling it
    fn resume_is_send(&mut self, environment: &Type, location: &Location, in_scope: &[NameId]) -> bool {
        let Type::Application(_, arguments) = environment else { return false };
        let [_, handles, effects] = arguments.as_slice() else { return false };
        if !self.resume_effects_need_no_handler(effects) {
            return false;
        }
        // What a handle captures may hold its own resume
        let in_progress = (Marker::Send, environment.follow_all(&self.bindings));
        if self.item.markers_in_progress.contains(&in_progress) {
            return true;
        }
        self.item.markers_in_progress.push(in_progress);
        let send = self.resume_handles_are_send(handles, location, in_scope);
        self.item.markers_in_progress.pop();

        if send && let Some(item) = self.current_item {
            let (handles, effects) = (handles.clone(), effects.clone());
            let (location, in_scope) = (location.clone(), in_scope.to_vec());
            self.sent_resumes.push(super::SentResume { handles, effects, item, location, in_scope });
        }
        send
    }

    /// True if the resume comes from a handle of this item, and only from handles whose captures are `Send`
    fn resume_handles_are_send(&mut self, handles: &Type, location: &Location, in_scope: &[NameId]) -> bool {
        let mut known = false;
        let send = self.place_entries(handles).into_iter().all(|handle| match handle.root {
            EntryRoot::Unbound(_) => true,
            EntryRoot::Concrete(PlaceRoot::Anonymous(index, RESUME_HANDLE_DEPTH)) => {
                known = true;
                self.resume_handle_is_send(index.index() as usize, location, in_scope)
            },
            _ => false,
        });
        known && send
    }

    /// An effect with operations is still handled on the thread the resume came from
    fn resume_effects_need_no_handler(&self, effects: &Type) -> bool {
        let effects = self.collect_effects(effects, &TypeBindings::default());
        effects.iter().all(|effect| match self.follow_type(effect) {
            Type::Variable(id) => self.effect_variable_is_pure(*id),
            _ => self.effect_has_no_operations(effect),
        })
    }

    /// Reports each resume of the item which was `Send` until it could come from a handle which is not
    pub(super) fn check_sent_resume_handles(&mut self, item: TopLevelId) {
        let mut reported = Vec::new();
        for sent in self.sent_resumes.clone() {
            if sent.item != item || reported.contains(&sent.location) {
                continue;
            }
            if !self.resume_handles_are_send(&sent.handles, &sent.location, &sent.in_scope) {
                reported.push(sent.location.clone());
                self.compiler.accumulate(Diagnostic::ResumeNotSend { effects: None, location: sent.location });
            }
        }
        self.sent_resumes.retain(|sent| !reported.contains(&sent.location));
    }

    /// Reports each resume which was `Send` until its row gained an effect which needs a handler
    pub(super) fn check_sent_resume_effects(&mut self) {
        let mut reported = Vec::new();
        for sent in std::mem::take(&mut self.sent_resumes) {
            if !self.resume_effects_need_no_handler(&sent.effects) && !reported.contains(&sent.location) {
                self.current_item = Some(sent.item);
                let effects = Some(self.type_to_string(&sent.effects));
                reported.push(sent.location.clone());
                self.compiler.accumulate(Diagnostic::ResumeNotSend { effects, location: sent.location });
            }
        }
        self.current_item = None;
    }

    /// True if everything the handle's resume uses from outside of the handle is `Send`
    fn resume_handle_is_send(&mut self, index: usize, location: &Location, in_scope: &[NameId]) -> bool {
        let Some(handle) = self.resume_handles.get(index).cloned() else { return false };
        if self.current_item != Some(handle.item) {
            return false;
        }
        let operations = handle.operation_types.iter();
        let mut send = operations.into_iter().all(|typ| self.type_is_marker_in(Marker::Send, typ, location, in_scope));
        for (lambda, self_name) in handle.lambdas {
            let context = self.current_extended_context();
            let decided = context.get_closure_environment(lambda).cloned();
            let is_move = matches!(&context[lambda], cst::Expr::Lambda(lambda) if lambda.is_move);
            let captures = decided.unwrap_or_else(|| self.lambda_free_vars(lambda, self_name).free_vars);
            let environment = self.environment_type(lambda, &captures, is_move, &BTreeSet::new());
            send = send && self.type_is_marker_in(Marker::Send, &environment, location, in_scope);
        }
        send
    }

    /// A dictionary holds the parameters of its impl
    fn impl_data_is_marker(
        &mut self, marker: Marker, impl_: TopLevelName, typ: &Type, location: &Location, in_scope: &[NameId],
    ) -> bool {
        // The types of impls still being checked may change
        if self.item_types.contains_key(&impl_) {
            return false;
        }
        let (item, _) = GetItem(impl_.top_level_item).get(self.compiler);
        // Calling a method of an impl with a `var` parameter assigns to it through any reference
        if marker == Marker::Sync
            && let TopLevelItemKind::TraitImpl(trait_impl) = &item.kind
            && trait_impl.parameters.iter().any(|parameter| parameter.is_mutable)
        {
            return false;
        }
        let impl_type = TypeCheck(impl_.top_level_item).get(self.compiler).get_generalized(impl_.local_name_id);
        let arguments = match typ {
            Type::Application(_, arguments) => arguments.as_slice(),
            _ => &[],
        };
        let Type::Function(function) = impl_type.apply_type(arguments, &self.bindings) else { return true };
        function.parameters.iter().all(|parameter| self.type_is_marker_in(marker, &parameter.typ, location, in_scope))
    }

    /// Whether each field of the type definition `subject` is `marker`, if it is one
    pub(super) fn derived_marker(
        &mut self, marker: Marker, subject: &Type, location: &Location, in_scope: &[NameId],
    ) -> Option<bool> {
        let subject = subject.follow_all(&self.bindings);
        let (name, arguments) = subject.definition_head(&self.bindings)?;
        let (item, _) = GetItem(name.top_level_item).get(self.compiler);
        let definition = item.type_definition()?;
        if definition.kind.is_ability() || (definition.shared && definition.mutable) {
            return Some(false);
        }
        let key = (marker, subject.clone());
        // A recursive type is `marker` if everything else in it is
        if self.item.markers_in_progress.contains(&key) {
            return Some(true);
        }
        if self.item.markers_in_progress.len() >= MAX_DERIVATION_DEPTH {
            return Some(false);
        }
        let type_name = TopLevelName::new(name.top_level_item, definition.name);
        let fields = match type_name.type_body(arguments, self.compiler) {
            TypeBody::Product { fields, .. } => fields,
            TypeBody::Sum(variants) => variants.into_iter().flat_map(|(_, _, fields)| fields).collect(),
        };
        let markers: &[Marker] = if definition.shared { &[Marker::Send, Marker::Sync] } else { &[marker] };

        self.item.markers_in_progress.push(key);
        let derived = fields
            .iter()
            .all(|(_, field)| markers.iter().all(|marker| self.type_is_marker_in(*marker, field, location, in_scope)));
        self.item.markers_in_progress.pop();
        Some(derived)
    }
}
