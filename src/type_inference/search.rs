//! Encodes a type as a small JSON tree for documentation search to match queries against.
//!
//! The encoding keeps only what a user searching by type would write:
//! - `"Usz"`: a type's name
//! - `0`, `1`, ..: a generic or unknown type, numbered by first appearance. `-1` is an error type.
//! - `["Vec", 0]`: a type applied to arguments. A reference is `["ref", t]`, `["mut", t]` or
//!   `["imm", t]`, and a tuple is `[",", a, b]`.
//! - `{"p": [..], "i": [..], "r": t, "e": [..]}`: a function with its explicit parameters, its
//!   implicit parameters, its return type and its known effects.
//!
//! Places, closure environments, effect arguments, the impl argument of a trait and whether a
//! function is `once` are left out.
use std::fmt::Write;

use inc_complete::DbGet;
use rustc_hash::FxHashMap;

use crate::{
    incremental::GetItem,
    parser::{cst::KindAnnotation, ids::NameStore},
    type_inference::{
        row::is_open,
        types::{PrimitiveType, Type, TypeBindings, TypePrinter},
    },
};

/// Numbers each generic and unbound variable by first appearance
type Unknowns = FxHashMap<Type, usize>;

impl Type {
    /// This type encoded for documentation search. See the module documentation for the format.
    pub fn search_json<Db>(&self, bindings: &TypeBindings, names: &impl NameStore, db: &Db) -> String
    where
        Db: DbGet<GetItem>,
    {
        let mut out = String::new();
        let printer = self.display(bindings, names, db).omitting_unknown_and_impl_args();
        printer.encode(self, &mut Unknowns::default(), &mut out);
        out
    }
}

impl<Db, Names> TypePrinter<'_, Db, Names>
where
    Db: DbGet<GetItem>,
    Names: NameStore,
{
    fn encode(&self, typ: &Type, unknowns: &mut Unknowns, out: &mut String) {
        match typ.follow(self.bindings) {
            typ @ (Type::Generic(_) | Type::Variable(_)) => {
                let next = unknowns.len();
                let number = *unknowns.entry(typ.clone()).or_insert(next);
                write!(out, "{number}").unwrap();
            },
            Type::Forall(_, typ) => self.encode(typ, unknowns, out),
            Type::Function(function) => {
                let parameters = |implicit| {
                    let parameters =
                        function.parameters.iter().filter(move |parameter| parameter.is_implicit == implicit);
                    parameters.map(|parameter| &parameter.typ)
                };
                out.push_str("{\"p\":[");
                self.encode_list(parameters(false), unknowns, out);
                out.push_str("],\"i\":[");
                self.encode_list(parameters(true), unknowns, out);
                out.push_str("],\"r\":");
                self.encode(&function.return_type, unknowns, out);
                out.push_str(",\"e\":[");
                self.encode_effects(&function.effects, unknowns, out);
                out.push_str("]}");
            },
            Type::Application(constructor, args) => self.encode_application(constructor, args, unknowns, out),
            Type::Tuple(elements) => {
                out.push_str("[\",\"");
                for element in elements.iter() {
                    out.push(',');
                    self.encode(element, unknowns, out);
                }
                out.push(']');
            },
            Type::Primitive(PrimitiveType::Error)
            | Type::Effects(_)
            | Type::Place(..)
            | Type::Places(_)
            | Type::PlaceProjection(..) => out.push_str("-1"),
            typ @ (Type::Primitive(_) | Type::UserDefined(_) | Type::U32(_)) => self.push_name(typ, out),
        }
    }

    fn encode_list<'t>(&self, types: impl Iterator<Item = &'t Type>, unknowns: &mut Unknowns, out: &mut String) {
        for (i, typ) in types.enumerate() {
            if i != 0 {
                out.push(',');
            }
            self.encode(typ, unknowns, out);
        }
    }

    /// Only the effects known to be performed are listed, an open row's tail is not
    fn encode_effects(&self, effects: &Type, unknowns: &mut Unknowns, out: &mut String) {
        let Type::Effects(effects) = effects.follow(self.bindings) else { return };
        let effects = self.canonicalize(effects);
        let known = effects.iter().filter(|effect| !is_open(effect) && !matches!(effect, Type::Generic(_)));
        self.encode_list(known, unknowns, out);
    }

    fn encode_application(&self, constructor: &Type, args: &[Type], unknowns: &mut Unknowns, out: &mut String) {
        let constructor = constructor.follow(self.bindings);

        if args.len() == 2 && matches!(constructor, Type::Primitive(PrimitiveType::Reference)) {
            let mode = self.uniform_place_mode(&args[0]).map_or("ref".to_string(), |mode| mode.to_string());
            write!(out, "[\"{mode}\",").unwrap();
            self.encode(&args[1], unknowns, out);
            out.push(']');
            return;
        }

        let item = constructor.defining_item(self.bindings, self.db);
        let definition = item.as_ref().and_then(|(item, _)| item.type_definition());
        let shown = args.len() - self.omittable_trailing_args(definition, args);

        // Place and effect arguments are never searched for
        let is_shown = |(i, arg): &(usize, &Type)| {
            let kind = definition.and_then(|definition| definition.generics.get(*i)).and_then(|param| param.kind);
            let arg = arg.follow(self.bindings);
            !matches!(kind, Some(KindAnnotation::Place | KindAnnotation::Effect))
                && !arg.is_place_row()
                && !matches!(arg, Type::Effects(_))
        };
        let args: Vec<_> = args[..shown].iter().enumerate().filter(is_shown).collect();

        if args.is_empty() {
            return self.encode(constructor, unknowns, out);
        }

        out.push('[');
        self.encode(constructor, unknowns, out);
        for (_, arg) in args {
            out.push(',');
            self.encode(arg, unknowns, out);
        }
        out.push(']');
    }

    /// Push the name `typ` is displayed with as a JSON string
    fn push_name(&self, typ: &Type, out: &mut String) {
        write!(out, "{:?}", typ.to_string(self.bindings, self.names, self.db)).unwrap();
    }
}
