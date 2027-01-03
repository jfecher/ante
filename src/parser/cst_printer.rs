use std::{
    collections::BTreeMap,
    fmt::{Display, Formatter},
};

use rustc_hash::FxHashMap;

use crate::{
    incremental::{Db, GetItem, Resolve, TypeCheck},
    lexer::{
        Lexer,
        token::{INDEX_OPERATOR_FUNCTION_NAME, lookup_keyword},
    },
    name_resolution::{Origin, namespace::SourceFileId},
    parser::{
        cst::{Argument, Constructor, For, Loop, LoopParameter, Name, ReferenceKind, TopLevelItemKind, While},
        ids::{IdStore, NameId, PathId},
    },
    shared_arc::Shared,
    type_inference::{
        patterns::DecisionTree,
        types::{self, NO_CLOSURE_ENV_STRING},
    },
};

use super::{
    TopLevelContext,
    cst::{
        self, Attribute, Call, CompoundAssignOp, Comptime, Cst, Declaration, Definition, Do, ExportEntry, Expr, Extern,
        FunctionType, Handle, HandlePattern, If, Import, InterpolatedString, Is, Lambda, Literal, Match, MemberAccess,
        Parameter, Path, Pattern, Quoted, Reference, SequenceItem, TopLevelItem, TraitImpl, TraitOrEffectDefinition,
        Type, TypeAnnotation, TypeDefinition, TypeDefinitionBody, TypeKind,
    },
    ids::{ExprId, PatternId, TopLevelId},
};

pub struct CstDisplayContext<'a> {
    cst: &'a Cst,
    context: &'a BTreeMap<TopLevelId, Shared<TopLevelContext>>,
    config: CstDisplayConfig<'a>,
}

#[derive(Copy, Clone, Default)]
pub struct CstDisplayConfig<'db> {
    pub show_comments: bool,

    /// This field is required if `show_resolved` or `show_types` are set
    pub db: Option<&'db Db>,

    /// Show resolved definitions for each name. Requires `db` to bet set.
    pub show_resolved: bool,

    /// Show types for each name. Requires `db` to bet set.
    pub show_types: bool,

    /// Omit comments, attributes, and definition bodies
    pub signature_only: bool,
}

impl Cst {
    pub fn display<'a>(&'a self, context: &'a BTreeMap<TopLevelId, Shared<TopLevelContext>>) -> CstDisplayContext<'a> {
        CstDisplayContext { cst: self, context, config: CstDisplayConfig::default() }
    }

    /// Display this Cst, annotating each name with a number pointing to its
    /// resolved definition
    pub fn display_resolved<'a>(
        &'a self, context: &'a BTreeMap<TopLevelId, Shared<TopLevelContext>>, compiler: &'a Db,
    ) -> CstDisplayContext<'a> {
        let config = CstDisplayConfig { show_resolved: true, db: Some(compiler), ..Default::default() };
        CstDisplayContext { cst: self, context, config }
    }

    /// Display this Cst, annotating each name with its type
    pub fn display_typed<'a>(
        &'a self, context: &'a BTreeMap<TopLevelId, Shared<TopLevelContext>>, compiler: &'a Db,
    ) -> CstDisplayContext<'a> {
        let config = CstDisplayConfig { show_types: true, db: Some(compiler), ..Default::default() };
        CstDisplayContext { cst: self, context, config }
    }
}

pub struct SignatureDisplayContext<'a, C> {
    item: &'a TopLevelItem,
    context: &'a C,
    config: CstDisplayConfig<'a>,
}

impl TopLevelItem {
    /// Display this item's signature only
    pub fn display_signature<'a>(
        &'a self, context: &'a TopLevelContext,
    ) -> SignatureDisplayContext<'a, TopLevelContext> {
        let config = CstDisplayConfig { signature_only: true, ..Default::default() };
        SignatureDisplayContext { item: self, context, config }
    }

    /// Display a signature with inferred types
    pub fn display_typed_signature<'a, C: IdStore>(
        &'a self, context: &'a C, compiler: &'a Db,
    ) -> SignatureDisplayContext<'a, C> {
        let config =
            CstDisplayConfig { signature_only: true, show_types: true, db: Some(compiler), ..Default::default() };
        SignatureDisplayContext { item: self, context, config }
    }
}

/// Signatures longer than this are written with each parameter on a line of its own
const MAX_SIGNATURE_WIDTH: usize = 100;

impl<'a, C: IdStore> Display for SignatureDisplayContext<'a, C> {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        let layout = |wrap_parameters| SignatureLayout { signature: self, wrap_parameters };
        let has_parameters = match &self.item.kind {
            TopLevelItemKind::Definition(_) => true,
            TopLevelItemKind::TraitImpl(trait_impl) => !trait_impl.parameters.is_empty(),
            _ => false,
        };
        if !has_parameters {
            return layout(false).fmt(f);
        }

        let line = layout(false).to_string();
        if line.chars().count() > MAX_SIGNATURE_WIDTH { layout(true).fmt(f) } else { f.write_str(&line) }
    }
}

struct SignatureLayout<'a, C> {
    signature: &'a SignatureDisplayContext<'a, C>,
    wrap_parameters: bool,
}

impl<'a, C: IdStore> Display for SignatureLayout<'a, C> {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        let SignatureDisplayContext { item, context, config } = self.signature;
        let empty = BTreeMap::new();
        let mut printer = CstDisplay::new(&empty, *config);
        printer.current_item_id = Some(item.id);
        printer.wrap_parameters = self.wrap_parameters;
        let context = *context;
        printer.variable_mentions = item.signature_variable_mentions(context);

        match &item.kind {
            TopLevelItemKind::TypeDefinition(type_definition) => {
                printer.fmt_type_definition(type_definition, context, f)
            },
            TopLevelItemKind::Definition(definition) => printer.fmt_definition(definition, context, f),
            TopLevelItemKind::TraitDefinition(def) => printer.fmt_trait_or_effect("trait", def, context, f),
            TopLevelItemKind::EffectDefinition(def) => printer.fmt_trait_or_effect("effect", def, context, f),
            TopLevelItemKind::TraitImpl(trait_impl) => printer.fmt_trait_impl(trait_impl, context, f),
            TopLevelItemKind::Comptime(comptime) => printer.fmt_comptime(comptime, context, f),
        }
    }
}

impl TopLevelItem {
    /// How many times each type variable is named in this item's signature
    fn signature_variable_mentions(&self, context: &impl IdStore) -> FxHashMap<Name, usize> {
        let mut mentions = FxHashMap::default();
        let mut mention = |name: NameId| *mentions.entry(context.get_name(name).clone()).or_default() += 1;

        match &self.kind {
            TopLevelItemKind::Definition(definition) => {
                for_each_annotation_variable(definition.pattern, context, &mut mention);
                match context.get_expr(definition.rhs) {
                    Expr::Lambda(lambda) => {
                        for parameter in &lambda.parameters {
                            for_each_annotation_variable(parameter.pattern, context, &mut mention);
                        }
                        let types = lambda.return_type.iter().chain(lambda.effects.iter().flatten());
                        types.for_each(|typ| typ.for_each_variable(&mut mention));
                    },
                    Expr::TypeAnnotation(annotation) => annotation.rhs.for_each_variable(&mut mention),
                    _ => (),
                }
            },
            TopLevelItemKind::TraitDefinition(definition) | TopLevelItemKind::EffectDefinition(definition) => {
                definition.generics.iter().for_each(|generic| mention(generic.name));
                definition.body.iter().for_each(|declaration| declaration.typ.for_each_variable(&mut mention));
            },
            TopLevelItemKind::TraitImpl(trait_impl) => {
                for parameter in &trait_impl.parameters {
                    for_each_annotation_variable(parameter.pattern, context, &mut mention);
                }
                trait_impl.trait_arguments.iter().for_each(|typ| typ.for_each_variable(&mut mention));
            },
            // A type definition names each of its variables in its header as well
            TopLevelItemKind::TypeDefinition(_) | TopLevelItemKind::Comptime(_) => (),
        }
        mentions
    }
}

/// Calls `f` with each type variable named in a type annotation within the given pattern
fn for_each_annotation_variable(pattern: PatternId, context: &impl IdStore, f: &mut impl FnMut(NameId)) {
    match context.get_pattern(pattern) {
        Pattern::TypeAnnotation(inner, typ) => {
            typ.for_each_variable(f);
            for_each_annotation_variable(*inner, context, f);
        },
        Pattern::Constructor(_, patterns) | Pattern::ConstructorRest(_, patterns, _) | Pattern::Or(patterns) => {
            patterns.iter().for_each(|pattern| for_each_annotation_variable(*pattern, context, f));
        },
        Pattern::Alias(_, inner) => for_each_annotation_variable(*inner, context, f),
        Pattern::Variable(_) | Pattern::Literal(_) | Pattern::Error => (),
    }
}

impl Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mut path = self.components.iter();
        write!(f, "{}", path.next().unwrap().0)?;
        for (item, _) in path {
            write!(f, ".{item}")?;
        }
        Ok(())
    }
}

pub struct PatternDisplayContext<'a> {
    pattern: PatternId,
    context: &'a TopLevelContext,
    config: CstDisplayConfig<'a>,
}

impl PatternId {
    pub fn display_cst(self, context: &TopLevelContext) -> PatternDisplayContext {
        PatternDisplayContext { pattern: self, context, config: Default::default() }
    }
}

impl<'a> Display for PatternDisplayContext<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        CstDisplay::new(&BTreeMap::new(), self.config).fmt_pattern(self.pattern, self.context, f)
    }
}

pub struct ExprDisplayContext<'a> {
    expr: ExprId,
    context: &'a TopLevelContext,
    config: CstDisplayConfig<'a>,
}

impl ExprId {
    pub fn display_cst(self, context: &TopLevelContext) -> ExprDisplayContext {
        ExprDisplayContext { expr: self, context, config: Default::default() }
    }
}

impl<'a> Display for ExprDisplayContext<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        CstDisplay::new(&BTreeMap::new(), self.config).fmt_expr(self.expr, self.context, f)
    }
}

pub struct TypeDisplayContext<'a> {
    typ: &'a Type,
    context: &'a TopLevelContext,
    config: CstDisplayConfig<'a>,
}

impl Type {
    pub fn display<'a>(&'a self, context: &'a TopLevelContext) -> TypeDisplayContext {
        TypeDisplayContext { typ: self, context, config: Default::default() }
    }
}

impl<'a> Display for TypeDisplayContext<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        CstDisplay::new(&BTreeMap::new(), self.config).fmt_type(self.typ, self.context, f)
    }
}

/// This needs to be separate from `CstDisplayContext` since fmt requires `self` to be immutable
/// but we need to mutate indent_level.
struct CstDisplay<'a> {
    indent_level: u32,
    /// Write each parameter of a signature on a line of its own
    wrap_parameters: bool,
    current_item_id: Option<TopLevelId>,
    context: &'a BTreeMap<TopLevelId, Shared<TopLevelContext>>,
    config: CstDisplayConfig<'a>,
    /// How many times a signature names each type variable. Empty unless printing a signature.
    variable_mentions: FxHashMap<Name, usize>,
}

impl<'a> Display for CstDisplayContext<'a> {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        CstDisplay::new(self.context, self.config).fmt_cst(self.cst, f)
    }
}

impl<'a> CstDisplay<'a> {
    fn new(context: &'a BTreeMap<TopLevelId, Shared<TopLevelContext>>, config: CstDisplayConfig<'a>) -> Self {
        Self {
            context,
            current_item_id: None,
            indent_level: 0,
            wrap_parameters: false,
            config,
            variable_mentions: FxHashMap::default(),
        }
    }

    fn fmt_cst(&mut self, cst: &Cst, f: &mut Formatter) -> std::fmt::Result {
        for import in &cst.imports {
            self.fmt_import(import, f)?;
            writeln!(f)?;
        }

        if !cst.imports.is_empty() {
            writeln!(f)?;
        }

        self.fmt_export(cst.exports.as_deref(), f)?;

        for item in &cst.top_level_items {
            if let Some(db) = self.db_resolve() {
                let (item, context) = GetItem(item.id).get(db);
                self.fmt_top_level_item(&item, context.as_ref(), f)?;
            } else if let Some(db) = self.db_type_check() {
                let (item, _) = GetItem(item.id).get(db);
                let result = TypeCheck(item.id).get(db);
                self.fmt_top_level_item(&item, &result.result.context, f)?;
            } else {
                let context = &self.context[&item.id];
                self.fmt_top_level_item(item, context.as_ref(), f)?;
            }
            writeln!(f)?;
        }

        self.fmt_comments(&cst.ending_comments, f)
    }

    fn fmt_import(&mut self, import: &Import, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_comments(&import.comments, f)?;

        write!(f, "import {}.", import.crate_name)?;

        let path = import.module_path.to_string_lossy().replace("/", ".");
        if !path.is_empty() {
            write!(f, "{path}.")?;
        }

        for (i, (item, _location)) in import.items.iter().enumerate() {
            if i != 0 {
                write!(f, ", ")?;
            }
            write!(f, "{item}")?;
        }
        Ok(())
    }

    fn fmt_export(&mut self, exports: Option<&[ExportEntry]>, f: &mut Formatter) -> std::fmt::Result {
        if let Some(exports) = exports {
            write!(f, "export ")?;
            for (i, entry) in exports.iter().enumerate() {
                if i != 0 {
                    write!(f, ", ")?;
                }
                if let Some((qualifier, _)) = &entry.qualifier {
                    write!(f, "{qualifier}.")?;
                }
                write!(f, "{}", entry.name)?;
            }
            writeln!(f, "\n")?;
        }
        Ok(())
    }

    fn fmt_top_level_item(
        &mut self, item: &TopLevelItem, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        self.current_item_id = Some(item.id);

        self.fmt_comments(&item.comments, f)?;
        self.fmt_attributes(&item.attributes, context, f)?;

        if self.config.show_resolved {
            writeln!(f, "// id = {}", item.id)?;
            self.indent(f)?;
        }

        match &item.kind {
            TopLevelItemKind::TypeDefinition(type_definition) => self.fmt_type_definition(type_definition, context, f),
            TopLevelItemKind::Definition(definition) => self.fmt_definition(definition, context, f),
            TopLevelItemKind::TraitDefinition(def) => self.fmt_trait_or_effect("trait", def, context, f),
            TopLevelItemKind::EffectDefinition(def) => self.fmt_trait_or_effect("effect", def, context, f),
            TopLevelItemKind::TraitImpl(trait_impl) => self.fmt_trait_impl(trait_impl, context, f),
            TopLevelItemKind::Comptime(comptime) => self.fmt_comptime(comptime, context, f),
        }?;
        writeln!(f)
    }

    fn fmt_comments(&self, comments: &[String], f: &mut Formatter) -> std::fmt::Result {
        if self.config.show_comments {
            for comment in comments {
                writeln!(f, "{comment}")?;
                self.indent(f)?;
            }
        }
        Ok(())
    }

    fn fmt_attributes(
        &mut self, attributes: &[Attribute], context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        for attribute in attributes {
            write!(f, "#{}", attribute.name)?;
            for arg in &attribute.args {
                write!(f, " ")?;
                self.fmt_expr(*arg, context, f)?;
            }
            writeln!(f)?;
            self.indent(f)?;
        }
        Ok(())
    }

    fn fmt_definition(
        &mut self, definition: &Definition, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if definition.implicit {
            write!(f, "implicit ")?;
        }

        if definition.mutable {
            write!(f, "mut ")?;
        }

        if self.typed_signature()
            && let Some(name) = self.binding(definition.pattern, context)
        {
            return self.fmt_typed_signature(name, definition.rhs, context, f);
        }

        if let Expr::Lambda(lambda) = &context.get_expr(definition.rhs) {
            return self.fmt_function(definition, lambda, definition.rhs, context, f);
        }

        self.fmt_pattern(definition.pattern, context, f)?;

        if self.config.signature_only {
            // Keep `extern "f": fn a -> b` style annotations, which live on the rhs
            if !self.config.show_types
                && let Expr::TypeAnnotation(annotation) = context.get_expr(definition.rhs)
            {
                write!(f, ": ")?;
                self.fmt_type(&annotation.rhs, context, f)?;
            }
            return Ok(());
        }

        write!(f, " =")?;
        if !self.is_block(definition.rhs, context) {
            write!(f, " ")?;
        }

        self.fmt_expr(definition.rhs, context, f)
    }

    fn db_resolve(&self) -> Option<&'a Db> {
        self.config
            .show_resolved
            .then(|| self.config.db.expect("Expected `CstDisplayConfig::db` to be set when `show_resolved` is set"))
    }

    fn db_type_check(&self) -> Option<&'a Db> {
        self.config
            .show_types
            .then(|| self.config.db.expect("Expected `CstDisplayConfig::db` to be set when `show_types` is set"))
    }

    fn fmt_name(&self, name: NameId, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_name_helper(name, context, f, true)
    }

    fn fmt_type_name(&self, name: NameId, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_name_helper(name, context, f, false)
    }

    fn fmt_generic_param(
        &self, param: &cst::GenericParam, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        match (param.kind, &param.default) {
            (Some(cst::KindAnnotation::Place), None) if !param.mutable => {
                write!(f, "'")?;
                self.fmt_type_name(param.name, context, f)
            },
            (None, None) => self.fmt_type_name(param.name, context, f),
            (kind, default) => {
                write!(f, "(")?;
                if param.mutable {
                    write!(f, "mut ")?;
                }
                if kind == Some(cst::KindAnnotation::Place) {
                    write!(f, "'")?;
                }
                self.fmt_type_name(param.name, context, f)?;
                match kind {
                    Some(cst::KindAnnotation::Type) => write!(f, ": type")?,
                    Some(cst::KindAnnotation::U32) => write!(f, ": U32")?,
                    Some(cst::KindAnnotation::Effect) => write!(f, ": effect")?,
                    Some(cst::KindAnnotation::Place) | None => (),
                }
                if let Some(default) = default {
                    write!(f, " = ")?;
                    self.fmt_type(default, context, f)?;
                }
                write!(f, ")")
            },
        }
    }

    fn fmt_name_helper(
        &self, name: NameId, context: &impl IdStore, f: &mut Formatter, show_type: bool,
    ) -> std::fmt::Result {
        if self.config.show_types && show_type {
            write!(f, "(")?;
        }

        // An operator is only a name within parentheses
        let name_string = context.get_name(name);
        let is_operator = is_operator_name(name_string);
        if is_operator {
            write!(f, "(")?;
        }
        write!(f, "{name_string}")?;

        if let Some(db) = self.db_resolve() {
            let resolved = Resolve(self.current_item_id.unwrap()).get(db);
            let origin = resolved.name_origins.get(&name);
            let id = origin.map(ToString::to_string).unwrap_or_else(|| "?".into());
            write!(f, "_{id}")?;
        }
        if is_operator {
            write!(f, ")")?;
        }

        if self.config.show_types && show_type {
            write!(f, ": ")?;
            self.fmt_name_type(name, false, context, f)?;
            write!(f, ")")?;
        }

        Ok(())
    }

    /// Write `name`'s inferred type. A signature elides the places of `name` if it is a parameter
    fn fmt_name_type(
        &self, name: NameId, is_parameter: bool, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        self.with_name_type(name, context, |printer| {
            let printer = match (self.typed_signature(), is_parameter) {
                (false, _) => printer,
                (true, true) => printer.as_parameter(name),
                (true, false) => printer.in_signature(),
            };
            write!(f, "{printer}")
        })
    }

    /// Call `print` with a printer of `name`'s inferred type
    fn with_name_type<C: IdStore>(
        &self, name: NameId, context: &C, print: impl FnOnce(types::TypePrinter<Db, C>) -> std::fmt::Result,
    ) -> std::fmt::Result {
        let db = self.db_type_check().expect("a name's type requires show_types");
        let check = TypeCheck(self.current_item_id.unwrap()).get(db);
        let typ = check.result.maps.name_types.get(&name).cloned().unwrap_or(types::Type::ERROR);
        let printer = typ.display(&check.bindings, context, db);
        print(if self.config.signature_only { printer.hiding_unshared_environments() } else { printer })
    }

    /// True if printing a signature laid out as a definition annotated with its inferred types
    fn typed_signature(&self) -> bool {
        self.config.signature_only && self.config.show_types
    }

    /// The name a pattern binds, if it only binds a name
    fn binding(&self, pattern: PatternId, context: &impl IdStore) -> Option<NameId> {
        match context.get_pattern(pattern) {
            Pattern::Variable(name) => Some(*name),
            Pattern::TypeAnnotation(inner, _) => match context.get_pattern(*inner) {
                Pattern::Variable(name) => Some(*name),
                _ => None,
            },
            _ => None,
        }
    }

    fn type_to_string(
        &self, typ: &types::Type, bindings: &types::TypeBindings, context: &impl IdStore, db: &Db,
    ) -> String {
        let printer = typ.display(bindings, context, db);
        match self.config.signature_only {
            true => printer.hiding_unshared_environments().to_string(),
            false => printer.to_string(),
        }
    }

    fn fmt_path(&self, path: PathId, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_path_helper(path, context, f, true)
    }

    fn fmt_type_path(&self, path: PathId, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_path_helper(path, context, f, false)
    }

    fn fmt_path_helper(
        &self, path: PathId, context: &impl IdStore, f: &mut Formatter, show_type: bool,
    ) -> std::fmt::Result {
        if self.config.show_types && show_type {
            write!(f, "(")?;
        }

        let path_string = context.get_path(path);
        write!(f, "{path_string}")?;

        if let Some(db) = self.db_resolve() {
            let resolved = Resolve(self.current_item_id.unwrap()).get(db);
            let origin = resolved.path_origins.get(&path);
            let id = origin.map(ToString::to_string).unwrap_or_else(|| "?".into());
            write!(f, "_{id}")?;
        }

        if show_type && let Some(db) = self.db_type_check() {
            let check = TypeCheck(self.current_item_id.unwrap()).get(db);
            let typ = check.result.maps.path_types.get(&path).cloned().unwrap_or(types::Type::ERROR);
            write!(f, ": {})", self.type_to_string(&typ, &check.bindings, context, db))?
        }

        Ok(())
    }

    fn fmt_function(
        &mut self, definition: &Definition, lambda: &Lambda, lambda_id: ExprId, context: &impl IdStore,
        f: &mut Formatter,
    ) -> std::fmt::Result {
        self.fmt_pattern_atom(definition.pattern, context, f)?;
        self.fmt_lambda_inner(lambda, lambda_id, context, f, false)
    }

    /// Write the definition of `name` as it would be declared with its inferred type
    fn fmt_typed_signature(
        &mut self, name: NameId, rhs: ExprId, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        self.fmt_type_name(name, context, f)?;
        let Expr::Lambda(lambda) = context.get_expr(rhs) else {
            write!(f, ": ")?;
            return self.fmt_name_type(name, false, context, f);
        };

        self.fmt_parameters(&lambda.parameters, context, f)?;
        self.end_parameters(f)?;
        self.with_name_type(name, context, |printer| printer.fmt_signature_tail(f))
    }

    /// Format each part of a lambda except the leading `fn`
    ///
    /// If `write_arrow` is true, `->` will be used as the body separator. Otherwise `=` is used.
    fn fmt_lambda_inner(
        &mut self, lambda: &Lambda, expr: ExprId, context: &impl IdStore, f: &mut Formatter, write_arrow: bool,
    ) -> std::fmt::Result {
        self.fmt_parameters(&lambda.parameters, context, f)?;

        // Show the captured closure environment if we have it
        if let Some(db) = self.db_type_check() {
            let check = TypeCheck(self.current_item_id.unwrap()).get(db);
            if let Some(env) = check.result.context.get_closure_environment(expr) {
                write!(f, " [")?;
                for (i, name) in env.iter().enumerate() {
                    if i != 0 {
                        write!(f, ", ")?;
                    }
                    self.fmt_name(*name, context, f)?;
                }
                write!(f, "]")?;
            }
        }

        if let Some(typ) = &lambda.return_type {
            self.end_parameters(f)?;
            write!(f, ": ")?;
            self.fmt_type(typ, context, f)?;
        }

        if lambda.effects.is_some() {
            self.fmt_effects_clause(&lambda.effects, context, f)?;
        }

        if self.config.signature_only {
            return Ok(());
        }

        write!(f, " {}", if write_arrow { "->" } else { "=" })?;
        if !self.is_block(lambda.body, context) {
            write!(f, " ")?;
        }
        self.fmt_expr(lambda.body, context, f)
    }

    /// Formats type arguments with a leading space in front of each (including the first)
    fn fmt_type_args<'b>(
        &self, args: impl IntoIterator<Item = &'b Type>, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        for arg in args {
            write!(f, " ")?;
            self.parenthesize_type(arg, Self::requires_parens(arg), context, f)?;
        }
        Ok(())
    }

    /// True if `typ` is only a type argument or a function type's parameter within parentheses
    fn requires_parens(typ: &Type) -> bool {
        matches!(typ.kind, TypeKind::Function(_) | TypeKind::Application(..) | TypeKind::EffectUnion(_))
    }

    fn parenthesize_type<'b>(
        &self, typ: &Type, should_parenthesize: bool, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if should_parenthesize {
            write!(f, "(")?;
            self.fmt_type(typ, context, f)?;
            write!(f, ")")
        } else {
            self.fmt_type(typ, context, f)
        }
    }

    fn fmt_variant_fields(
        &self, fields: &[(Option<NameId>, Type)], context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        for (name, typ) in fields {
            write!(f, " ")?;
            if let Some(name) = name {
                write!(f, "(")?;
                self.fmt_name(*name, context, f)?;
                write!(f, ": ")?;
                self.fmt_type(typ, context, f)?;
                write!(f, ")")?;
            } else {
                self.parenthesize_type(typ, Self::requires_parens(typ), context, f)?;
            }
        }
        Ok(())
    }

    fn indent(&self, f: &mut Formatter) -> std::fmt::Result {
        for _ in 0..self.indent_level {
            write!(f, "    ")?;
        }
        Ok(())
    }

    fn newline(&self, f: &mut Formatter) -> std::fmt::Result {
        writeln!(f)?;
        self.indent(f)
    }

    fn fmt_type_definition(
        &mut self, type_definition: &TypeDefinition, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if type_definition.shared {
            write!(f, "shared ")?;
        }
        if type_definition.mutable {
            write!(f, "mut ")?;
        }

        let keyword = if type_definition.kind.is_effect() { "effect" } else { "type" };
        write!(f, "{keyword} ")?;
        self.fmt_type_name(type_definition.name, context, f)?;

        for generic in &type_definition.generics {
            write!(f, " ")?;
            self.fmt_generic_param(generic, context, f)?;
        }

        write!(f, " =")?;

        match &type_definition.body {
            TypeDefinitionBody::Error => {
                write!(f, " (error)")?;
            },
            TypeDefinitionBody::Struct(fields) => {
                self.indent_level += 1;
                for (name, typ) in fields {
                    self.newline(f)?;
                    self.fmt_type_name(*name, context, f)?;
                    write!(f, ": ")?;
                    self.fmt_type(typ, context, f)?;
                }
                self.indent_level -= 1;
            },
            TypeDefinitionBody::Enum(variants, common_fields) => {
                self.indent_level += 1;
                let common_field_count = common_fields.len();
                for (name, params) in variants {
                    self.newline(f)?;
                    write!(f, "| ")?;
                    self.fmt_type_name(*name, context, f)?;
                    // Avoid repeating the with-clause fields in each variant
                    self.fmt_variant_fields(&params[..params.len() - common_field_count], context, f)?;
                }
                if common_field_count > 0 {
                    self.newline(f)?;
                    write!(f, "with ")?;
                    for (i, (name, typ)) in common_fields.iter().enumerate() {
                        if i != 0 {
                            write!(f, ", ")?;
                        }
                        self.fmt_name(*name, context, f)?;
                        write!(f, ": ")?;
                        self.fmt_type(typ, context, f)?;
                    }
                }
                self.indent_level -= 1;
            },
            TypeDefinitionBody::Alias(typ) => {
                write!(f, " ")?;
                self.fmt_type(typ, context, f)?;
            },
            TypeDefinitionBody::EffectAlias(effects) => {
                write!(f, " ")?;
                for (i, effect) in effects.iter().enumerate() {
                    if i != 0 {
                        write!(f, ", ")?;
                    }
                    self.fmt_type(effect, context, f)?;
                }
            },
        }
        Ok(())
    }

    fn fmt_type(&self, typ: &Type, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        match &typ.kind {
            TypeKind::Error => write!(f, "(error)"),
            TypeKind::Named(path) => self.fmt_type_path(*path, context, f),
            TypeKind::Variable(name) => self.fmt_type_name(*name, context, f),
            TypeKind::Place(paths) => {
                write!(f, "'")?;
                if let [path] = paths.as_slice() {
                    return self.fmt_place_path(path, context, f);
                }
                write!(f, "(")?;
                for (i, path) in paths.iter().enumerate() {
                    if i != 0 {
                        write!(f, ", ")?;
                    }
                    self.fmt_place_path(path, context, f)?;
                }
                write!(f, ")")
            },
            TypeKind::Unit => write!(f, "Unit"),
            TypeKind::Integer(kind) => write!(f, "{kind}"),
            TypeKind::Float(kind) => write!(f, "{kind}"),
            TypeKind::Function(function_type) => self.fmt_function_type(function_type, context, f),
            TypeKind::Application(constructor, args) => self.fmt_type_application(constructor, args, context, f),
            TypeKind::Char => write!(f, "Char"),
            TypeKind::Reference(kind) => self.fmt_reference_type(*kind, f),
            TypeKind::PlaceMode(kind, place) => {
                write!(f, "(")?;
                self.fmt_reference_type(*kind, f)?;
                write!(f, " ")?;
                self.fmt_type(place, context, f)?;
                write!(f, ")")
            },
            TypeKind::Par(place) => {
                write!(f, "(par ")?;
                self.fmt_par_place(place, context, f)?;
                write!(f, ")")
            },
            TypeKind::NoClosureEnv => write!(f, "{}", NO_CLOSURE_ENV_STRING),
            TypeKind::Tuple(elements) => self.fmt_tuple_type(elements, context, f),
            TypeKind::EffectUnion(operands) => {
                for (i, operand) in operands.iter().enumerate() {
                    if i > 0 {
                        write!(f, " & ")?;
                    }
                    self.fmt_type(operand, context, f)?;
                }
                Ok(())
            },
            TypeKind::Hole | TypeKind::RigidHole => write!(f, "_"),
            TypeKind::ImplicitPlace { unstable } => write!(f, "'_{}", if *unstable { "!" } else { "" }),
            TypeKind::Pure => write!(f, "pure"),
            TypeKind::IntegerConstant(n) => write!(f, "{n}"),
            TypeKind::Forall(generics, body) => {
                write!(f, "forall")?;
                for generic in generics {
                    write!(f, " ")?;
                    self.fmt_generic_param(generic, context, f)?;
                }
                write!(f, ". ")?;
                self.fmt_type(body, context, f)
            },
        }
    }

    fn fmt_place_path(&self, path: &cst::PlacePath, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_type_name(path.root, context, f)?;
        write!(f, "{}", cst::Segments(&path.segments))
    }

    /// Print the place after a `par`, as `mut 'a` rather than `(mut 'a)`
    fn fmt_par_place(&self, place: &Type, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        match &place.kind {
            TypeKind::PlaceMode(kind, place) => {
                self.fmt_reference_type(*kind, f)?;
                write!(f, " ")?;
                self.fmt_type(place, context, f)
            },
            _ => self.fmt_type(place, context, f),
        }
    }

    fn fmt_reference_type(&self, kind: ReferenceKind, f: &mut Formatter) -> std::fmt::Result {
        match kind {
            ReferenceKind::Ref => write!(f, "ref"),
            ReferenceKind::Mut => write!(f, "mut"),
            ReferenceKind::Imm => write!(f, "imm"),
        }
    }

    fn fmt_tuple_type(&self, elements: &[Type], context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "(")?;
        for (i, element) in elements.iter().enumerate() {
            if i != 0 {
                write!(f, ", ")?;
            }
            self.fmt_type(element, context, f)?;
        }
        write!(f, ")")
    }

    fn fmt_type_application(
        &self, constructor: &Type, args: &[Type], context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if self.is_pair_type(constructor, context) {
            return self.fmt_pair_type(args, context, f);
        }

        if let TypeKind::Reference(kind) = &constructor.kind
            && args.len() == 2
        {
            self.fmt_reference_type(*kind, f)?;
            match &args[0].kind {
                TypeKind::ImplicitPlace { unstable } => {
                    if *unstable {
                        write!(f, "!")?;
                    }
                },
                _ => {
                    write!(f, " ")?;
                    self.fmt_type(&args[0], context, f)?;
                },
            }
            write!(f, " ")?;
            let is_function = matches!(args[1].kind, TypeKind::Function(_));
            return self.parenthesize_type(&args[1], is_function, context, f);
        }

        if Self::requires_parens(constructor) {
            write!(f, "(")?;
            self.fmt_type(constructor, context, f)?;
            write!(f, ")")?;
        } else {
            self.fmt_type(constructor, context, f)?;
        }

        self.fmt_type_args(args, context, f)
    }

    fn is_pair_type(&self, typ: &Type, context: &impl IdStore) -> bool {
        match &typ.kind {
            TypeKind::Named(path) => context.get_path(*path).last_ident() == ",",
            _ => false,
        }
    }

    fn fmt_pair_type(&self, args: &[Type], context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        assert_eq!(args.len(), 2);

        let lhs_requires_parens = |typ: &Type| match &typ.kind {
            TypeKind::Function(_) => true,
            TypeKind::Application(function, _) => self.is_pair_type(function, context),
            _ => false,
        };

        if lhs_requires_parens(&args[0]) {
            write!(f, "(")?;
            self.fmt_type(&args[0], context, f)?;
            write!(f, ")")?;
        } else {
            self.fmt_type(&args[0], context, f)?;
        }

        write!(f, ", ")?;
        self.fmt_type(&args[1], context, f)
    }

    fn fmt_function_type(
        &self, function_type: &FunctionType, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if Self::is_thunk_shorthand(function_type) {
            let return_type = &function_type.return_type;
            if matches!(return_type.kind, TypeKind::Function(_) | TypeKind::Forall(..)) {
                write!(f, "(")?;
                self.fmt_type(return_type, context, f)?;
                write!(f, ")")?;
            } else {
                self.fmt_type(return_type, context, f)?;
            }
            return self.fmt_effects_clause(&function_type.effects, context, f);
        }

        if function_type.once {
            write!(f, "once ")?;
        }
        write!(f, "fn")?;

        for parameter in &function_type.parameters {
            write!(f, " ")?;
            if parameter.is_implicit {
                write!(f, "{{")?;
                self.fmt_type(&parameter.typ, context, f)?;
                write!(f, "}}")?;
            } else if Self::requires_parens(&parameter.typ) {
                write!(f, "(")?;
                self.fmt_type(&parameter.typ, context, f)?;
                write!(f, ")")?;
            } else {
                self.fmt_type(&parameter.typ, context, f)?;
            }
        }

        match function_type.environment.as_deref() {
            Some(environment) if self.is_unnamed_environment(environment, context) => write!(f, " => ")?,
            Some(Type { kind: TypeKind::Par(place), .. }) => {
                write!(f, " [par ")?;
                self.fmt_par_place(place, context, f)?;
                write!(f, "] -> ")?;
            },
            Some(environment) => {
                write!(f, " [")?;
                self.fmt_type(environment, context, f)?;
                write!(f, "] -> ")?;
            },
            None => write!(f, " -> ")?,
        }
        self.fmt_type(&function_type.return_type, context, f)?;
        self.fmt_effects_clause(&function_type.effects, context, f)
    }

    /// True if a closure environment can be written as `=>` since nothing else refers to it
    fn is_unnamed_environment(&self, environment: &Type, context: &impl IdStore) -> bool {
        match &environment.kind {
            TypeKind::RigidHole => true,
            TypeKind::Variable(name) => self.variable_mentions.get(context.get_name(*name)) == Some(&1),
            _ => false,
        }
    }

    /// Can this be written as `a can e`
    fn is_thunk_shorthand(function_type: &FunctionType) -> bool {
        let [parameter] = function_type.parameters.as_slice() else { return false };
        let unit_parameter = !parameter.is_implicit && matches!(parameter.typ.kind, TypeKind::Unit);
        let hole_environment =
            matches!(function_type.environment.as_deref(), Some(env) if matches!(env.kind, TypeKind::RigidHole));
        let has_effects = function_type.effects.as_ref().is_some_and(|effects| !effects.is_empty());
        unit_parameter && hole_environment && has_effects && function_type.once
    }

    fn fmt_effects_clause(
        &self, effects: &Option<Vec<Type>>, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        match effects {
            None => Ok(()),
            Some(effects) if effects.is_empty() => write!(f, " is pure"),
            Some(effects) => {
                write!(f, " can ")?;
                for (i, effect) in effects.iter().enumerate() {
                    if i != 0 {
                        write!(f, ", ")?;
                    }
                    self.fmt_type(effect, context, f)?;
                }
                Ok(())
            },
        }
    }

    fn fmt_expr(&mut self, id: ExprId, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        match context.get_expr(id) {
            Expr::Error => write!(f, "(error)"),
            Expr::Literal(literal) => self.fmt_literal(literal, f),
            Expr::Variable(path) => self.fmt_path(*path, context, f),
            Expr::Sequence(seq) => self.fmt_sequence(seq, context, f),
            Expr::Definition(definition) => self.fmt_definition(definition, context, f),
            Expr::Call(call) => self.fmt_call(call, context, f),
            Expr::MemberAccess(access) => self.fmt_member_access(access, context, f),
            Expr::Lambda(lambda) => self.fmt_lambda(lambda, id, context, f),
            Expr::If(if_) => self.fmt_if(if_, context, f),
            Expr::Match(match_) => self.fmt_match(match_, context, id, f),
            Expr::Is(is_) => self.fmt_is(is_, context, f),
            Expr::Do(do_) => self.fmt_do(do_, context, f),
            Expr::Handle(handle_) => self.fmt_handle(handle_, context, f),
            Expr::Reference(reference) => self.fmt_reference(reference, context, f),
            Expr::TypeAnnotation(type_annotation) => self.fmt_type_annotation(type_annotation, context, f),
            Expr::Quoted(quoted) => self.fmt_quoted(quoted, f),
            Expr::Constructor(constructor) => self.fmt_constructor(constructor, context, f),
            Expr::Loop(loop_) => self.fmt_loop(loop_, context, f),
            Expr::While(while_) => self.fmt_while(while_, context, f),
            Expr::For(for_) => self.fmt_for(for_, context, f),
            Expr::Break => write!(f, "break"),
            Expr::Continue => write!(f, "continue"),
            Expr::Chain(_) | Expr::Fallthrough => unreachable!("only created by desugaring"),
            Expr::ReturnPoint(point) => {
                write!(f, "return_point ")?;
                self.fmt_expr(point.body, context, f)
            },
            Expr::Return(return_) => {
                write!(f, "return ")?;
                self.fmt_expr(return_.expression, context, f)
            },
            Expr::Assignment(assignment) => {
                let lhs_parens = self.is_infix_operator_or_assignment(assignment.lhs, context);
                self.parenthesize(assignment.lhs, lhs_parens, context, f)?;
                match &assignment.op {
                    Some((CompoundAssignOp::Add, _)) => write!(f, " += ")?,
                    Some((CompoundAssignOp::Sub, _)) => write!(f, " -= ")?,
                    Some((CompoundAssignOp::Mul, _)) => write!(f, " *= ")?,
                    Some((CompoundAssignOp::Div, _)) => write!(f, " /= ")?,
                    Some((CompoundAssignOp::Mod, _)) => write!(f, " %= ")?,
                    None => write!(f, " := ")?,
                }
                let rhs_parens = self.is_infix_operator_or_assignment(assignment.rhs, context);
                self.parenthesize(assignment.rhs, rhs_parens, context, f)
            },
            Expr::Extern(extern_) => self.fmt_extern(extern_, f),
            Expr::InterpolatedString(interpolated) => self.fmt_interpolated_string(interpolated, context, f),
            Expr::ArrayLiteral(elements) => {
                write!(f, "[")?;
                for (i, element) in elements.iter().enumerate() {
                    if i != 0 {
                        write!(f, ", ")?;
                    }
                    self.fmt_expr(*element, context, f)?;
                }
                write!(f, "]")
            },
        }
    }

    fn fmt_interpolated_string(
        &mut self, interpolated: &InterpolatedString, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        write!(f, "\"{}", interpolated.fragments[0])?;
        for (part, fragment) in interpolated.exprs.iter().zip(interpolated.fragments.iter().skip(1)) {
            write!(f, "${{")?;
            self.fmt_expr(*part, context, f)?;
            write!(f, "}}{fragment}")?;
        }
        write!(f, "\"")
    }

    fn fmt_literal(&mut self, literal: &Literal, f: &mut Formatter) -> std::fmt::Result {
        match literal {
            Literal::Unit => write!(f, "()"),
            Literal::Bool(value) => write!(f, "{value}"),
            Literal::String(s) => write!(f, "\"{s}\""),
            Literal::Char(c) if *c == '\n' => write!(f, "'\\n'"),
            Literal::Char(c) if *c == '\r' => write!(f, "'\\r'"),
            Literal::Char(c) if *c == '\t' => write!(f, "'\\t'"),
            Literal::Char(c) if *c == '\0' => write!(f, "'\\0'"),
            Literal::Char(c) => write!(f, "'{c}'"),
            Literal::Integer(x, Some(kind)) => write!(f, "{x}_{kind}"),
            Literal::Integer(x, None) => write!(f, "{x}"),
            Literal::Float(x, Some(kind)) => write!(f, "{x}_{kind}"),
            Literal::Float(x, None) => write!(f, "{x}"),
        }
    }

    fn fmt_sequence(&mut self, seq: &[SequenceItem], context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.indent_level += 1;
        for item in seq {
            self.newline(f)?;
            self.fmt_comments(&item.comments, f)?;
            self.fmt_expr(item.expr, context, f)?;
        }
        self.indent_level -= 1;
        Ok(())
    }

    fn is_block(&self, expr: ExprId, context: &impl IdStore) -> bool {
        matches!(context.get_expr(expr), Expr::Sequence(_))
    }

    fn fmt_call(&mut self, call: &Call, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        if call.arguments.len() == 2 {
            match self.classify_operator(call.function, context) {
                FmtOperatorKind::Index => {
                    return self.fmt_index(call.arguments[0].expr, call.arguments[1].expr, context, f);
                },
                FmtOperatorKind::Infix => return self.fmt_infix_operator(call, context, f),
                FmtOperatorKind::NotAnOperator => (),
            }
        }

        let parenthesize = !context.get_expr(call.function).is_atom();
        self.parenthesize(call.function, parenthesize, context, f)?;

        for arg in call.arguments.iter() {
            write!(f, " ")?;
            self.fmt_argument(arg, context, f)?;
        }

        Ok(())
    }

    fn fmt_argument(&mut self, arg: &Argument, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        if arg.is_implicit {
            write!(f, "{{")?;
            self.fmt_expr(arg.expr, context, f)?;
            write!(f, "}}")
        } else {
            let parenthesize = !context.get_expr(arg.expr).is_atom();
            self.parenthesize(arg.expr, parenthesize, context, f)
        }
    }

    fn fmt_infix_operator(&mut self, call: &Call, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        assert_eq!(call.arguments.len(), 2);
        let lhs = call.arguments[0];
        let rhs = call.arguments[1];

        let parenthesize = |this: &Self, expr| match context.get_expr(expr) {
            Expr::Call(call) => {
                !matches!(this.classify_operator(call.function, context), FmtOperatorKind::NotAnOperator)
            },
            other => !other.is_atom(),
        };

        self.parenthesize(lhs.expr, parenthesize(self, lhs.expr), context, f)?;
        write!(f, " ")?;
        self.fmt_expr(call.function, context, f)?;
        write!(f, " ")?;
        self.parenthesize(rhs.expr, parenthesize(self, rhs.expr), context, f)
    }

    /// If `should_parenthesize` is true, format the given expression surrounded by parenthesis.
    /// Otherwise, format it normally.
    fn parenthesize(
        &mut self, expr: ExprId, should_parenthesize: bool, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if should_parenthesize {
            write!(f, "(")?;
            self.fmt_expr(expr, context, f)?;
            write!(f, ")")
        } else {
            self.fmt_expr(expr, context, f)
        }
    }

    fn is_infix_operator_or_assignment(&self, expr: ExprId, context: &impl IdStore) -> bool {
        match context.get_expr(expr) {
            Expr::Call(call) => {
                call.arguments.len() == 2
                    && matches!(self.classify_operator(call.function, context), FmtOperatorKind::Infix)
            },
            Expr::Assignment(_) => true,
            _ => false,
        }
    }

    fn classify_operator(&self, function: ExprId, context: &impl IdStore) -> FmtOperatorKind {
        let Expr::Variable(path) = context.get_expr(function) else {
            return FmtOperatorKind::NotAnOperator;
        };

        let path = context.get_path(*path);
        if path.components.len() != 1 {
            return FmtOperatorKind::NotAnOperator;
        }

        let name = &path.components[0].0;
        if name.as_str() == INDEX_OPERATOR_FUNCTION_NAME {
            FmtOperatorKind::Index
        } else if !name.chars().next().unwrap().is_alphanumeric() {
            FmtOperatorKind::Infix
        } else {
            FmtOperatorKind::NotAnOperator
        }
    }

    fn fmt_member_access(
        &mut self, access: &MemberAccess, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if context.get_expr(access.object).is_atom() {
            self.fmt_expr(access.object, context, f)?;
        } else {
            write!(f, "(")?;
            self.fmt_expr(access.object, context, f)?;
            write!(f, ")")?;
        }

        write!(f, ".{}", context.get_name(access.member))
    }

    fn fmt_index(
        &mut self, object: ExprId, index: ExprId, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if context.get_expr(object).is_atom() {
            self.fmt_expr(object, context, f)?;
        } else {
            write!(f, "(")?;
            self.fmt_expr(object, context, f)?;
            write!(f, ")")?;
        }

        write!(f, ".[")?;
        self.fmt_expr(index, context, f)?;
        write!(f, "]")
    }

    fn fmt_declaration(
        &self, declaration: &Declaration, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        match declaration.resume {
            crate::parser::cst::ResumeKind::Scoped => (),
            crate::parser::cst::ResumeKind::Once => write!(f, "once ")?,
        }
        self.fmt_name(declaration.name, context, f)?;
        write!(f, ": ")?;
        self.fmt_type(&declaration.typ, context, f)
    }

    fn fmt_trait_or_effect(
        &mut self, keyword: &str, def: &TraitOrEffectDefinition, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        write!(f, "{keyword} ")?;
        self.fmt_type_name(def.name, context, f)?;

        for generic in &def.generics {
            write!(f, " ")?;
            self.fmt_generic_param(generic, context, f)?;
        }

        write!(f, " =")?;
        self.indent_level += 1;
        for declaration in &def.body {
            self.newline(f)?;
            self.fmt_declaration(declaration, context, f)?;
        }
        self.indent_level -= 1;
        Ok(())
    }

    fn fmt_trait_impl(
        &mut self, trait_impl: &TraitImpl, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        write!(f, "impl ")?;
        self.fmt_name(trait_impl.name, context, f)?;
        self.fmt_parameters(&trait_impl.parameters, context, f)?;
        self.end_parameters(f)?;

        write!(f, ": ")?;
        self.fmt_path(trait_impl.trait_path, context, f)?;
        self.fmt_type_args(&trait_impl.trait_arguments, context, f)?;

        if self.config.signature_only {
            return Ok(());
        }

        write!(f, " with")?;
        self.indent_level += 1;
        for (name, expr) in &trait_impl.body {
            self.newline(f)?;
            self.fmt_name(*name, context, f)?;

            if let Expr::Lambda(lambda) = &context.get_expr(*expr) {
                self.fmt_lambda_inner(lambda, *expr, context, f, false)?;
            } else {
                write!(f, " =")?;
                if !self.is_block(*expr, context) {
                    write!(f, " ")?;
                }
                self.fmt_expr(*expr, context, f)?;
            }
        }
        self.indent_level -= 1;
        Ok(())
    }

    fn fmt_extern(&mut self, extern_: &Extern, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "extern \"{}\"", extern_.name)
    }

    fn fmt_lambda(
        &mut self, lambda: &Lambda, id: ExprId, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        if lambda.is_move {
            write!(f, "move ")?;
        }
        write!(f, "fn")?;
        self.fmt_lambda_inner(lambda, id, context, f, true)
    }

    fn fmt_if(&mut self, if_: &If, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_if_then(if_.condition, if_.then, context, f)?;

        if let Some(else_) = if_.else_ {
            if self.is_block(if_.then, context) {
                self.newline(f)?;
            } else {
                write!(f, " ")?;
            }
            write!(f, "else ")?;
            self.fmt_expr(else_, context, f)?;
        }
        Ok(())
    }

    fn fmt_is(&mut self, is_: &Is, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        let paren_lhs = !context.get_expr(is_.lhs).is_atom();
        self.parenthesize(is_.lhs, paren_lhs, context, f)?;
        write!(f, " is ")?;
        self.fmt_pattern(is_.pattern, context, f)
    }

    fn fmt_do(&mut self, bind: &Do, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "do ")?;

        // Print the rest of the body at the same indent level
        if let Expr::Sequence(items) = context.get_expr(bind.body) {
            for item in items {
                self.newline(f)?;
                self.fmt_comments(&item.comments, f)?;
                self.fmt_expr(item.expr, context, f)?;
            }
            Ok(())
        } else {
            self.newline(f)?;
            self.fmt_expr(bind.body, context, f)
        }
    }

    /// Format the `if c then t` portion, but not the else portion
    fn fmt_if_then(
        &mut self, condition: ExprId, then: ExprId, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        write!(f, "if ")?;
        self.fmt_expr(condition, context, f)?;

        if !self.is_block(condition, context) {
            write!(f, " ")?;
        }
        write!(f, "then ")?;
        self.fmt_expr(then, context, f)
    }

    fn fmt_match(
        &mut self, match_: &Match, context: &impl IdStore, expr: ExprId, f: &mut Formatter,
    ) -> std::fmt::Result {
        // Check if type-checking has compiled this into a decision tree
        if let Some(db) = self.db_type_check() {
            let check = TypeCheck(self.current_item_id.unwrap()).get(db);
            if let Some((preamble, tree)) = check.result.context.decision_tree(expr) {
                self.fmt_expr(*preamble, context, f)?;
                self.newline(f)?;
                return self.fmt_decision_tree(tree, context, f);
            }
        }

        write!(f, "match ")?;
        self.fmt_expr(match_.expression, context, f)?;

        for (pattern, branch) in &match_.cases {
            self.newline(f)?;
            write!(f, "| ")?;
            self.fmt_pattern(*pattern, context, f)?;
            write!(f, " -> ")?;
            self.fmt_expr(*branch, context, f)?;
        }

        Ok(())
    }

    fn fmt_handle(&mut self, handle_: &Handle, context: &impl IdStore, f: &mut Formatter<'_>) -> std::fmt::Result {
        match context.get_expr(handle_.expression) {
            Expr::Lambda(body) if body.is_move => {
                write!(f, "move handle fn")?;
                self.fmt_lambda_inner(body, handle_.expression, context, f, true)?;
            },
            _ => {
                write!(f, "handle ")?;
                self.fmt_expr(handle_.expression, context, f)?;
            },
        }

        for (pattern, branch) in &handle_.cases {
            self.newline(f)?;
            write!(f, "| ")?;
            self.fmt_handle_pattern(pattern, context, f)?;
            write!(f, " -> ")?;
            self.fmt_expr(*branch, context, f)?;
        }

        Ok(())
    }

    fn fmt_handle_pattern(
        &mut self, pattern: &HandlePattern, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        self.fmt_path(pattern.function, context, f)?;
        for arg in pattern.args.iter() {
            write!(f, " ")?;
            self.fmt_pattern_atom(*arg, context, f)?;
        }
        Ok(())
    }

    fn fmt_constructor_path_and_args(
        &mut self, path: PathId, args: &[PatternId], context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        self.fmt_path(path, context, f)?;
        for arg in args {
            write!(f, " ")?;
            self.fmt_pattern_atom(*arg, context, f)?;
        }
        Ok(())
    }

    fn fmt_pattern_atom(&mut self, id: PatternId, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        if self.is_pattern_atom(id, context) {
            self.fmt_pattern(id, context, f)
        } else {
            write!(f, "(")?;
            self.fmt_pattern(id, context, f)?;
            write!(f, ")")
        }
    }

    fn is_pair_pattern(&self, id: PatternId, context: &impl IdStore) -> bool {
        match context.get_pattern(id) {
            Pattern::Constructor(path, args) => args.len() == 2 && context.get_path(*path).last_ident() == ",",
            _ => false,
        }
    }

    fn fmt_pattern(&mut self, id: PatternId, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        match context.get_pattern(id) {
            Pattern::Variable(name) => self.fmt_name(*name, context, f),
            Pattern::Literal(literal) => self.fmt_literal(literal, f),
            Pattern::Constructor(_, args) if self.is_pair_pattern(id, context) => {
                self.fmt_pattern_atom(args[0], context, f)?;
                write!(f, ", ")?;
                // Pairs nest to the right
                if self.is_pair_pattern(args[1], context) {
                    self.fmt_pattern(args[1], context, f)
                } else {
                    self.fmt_pattern_atom(args[1], context, f)
                }
            },
            Pattern::Constructor(path, args) => self.fmt_constructor_path_and_args(*path, args, context, f),
            Pattern::ConstructorRest(path, args, name) => {
                self.fmt_constructor_path_and_args(*path, args, context, f)?;
                write!(f, " ..")?;
                if let Some(name) = name {
                    self.fmt_name(*name, context, f)?;
                }
                Ok(())
            },
            Pattern::Error => write!(f, "(error)"),
            Pattern::TypeAnnotation(pattern, typ) => {
                self.fmt_pattern(*pattern, context, f)?;

                // If show types is set we don't want to print annotations twice
                if !(matches!(context.get_pattern(*pattern), Pattern::Variable(_)) && self.config.show_types) {
                    write!(f, ": ")?;
                    self.fmt_type(typ, context, f)?;
                }
                Ok(())
            },
            Pattern::Or(alts) => {
                let mut first = true;
                for alt in alts {
                    if !first {
                        write!(f, " | ")?;
                    }
                    first = false;
                    self.fmt_pattern_atom(*alt, context, f)?;
                }
                Ok(())
            },
            Pattern::Alias(name, pattern) => {
                self.fmt_name(*name, context, f)?;
                write!(f, " @ ")?;
                self.fmt_pattern_atom(*pattern, context, f)
            },
        }
    }

    fn fmt_reference(&mut self, reference: &Reference, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        self.fmt_reference_type(reference.kind, f)?;
        write!(f, " ")?;
        self.fmt_expr(reference.rhs, context, f)
    }

    fn fmt_type_annotation(
        &mut self, type_annotation: &TypeAnnotation, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        self.fmt_expr(type_annotation.lhs, context, f)?;

        // If show types is set we don't want to print annotations twice
        if !(matches!(context.get_expr(type_annotation.lhs), Expr::Variable(_)) && self.config.show_types) {
            write!(f, ": ")?;
            self.fmt_type(&type_annotation.rhs, context, f)?;
        }
        Ok(())
    }

    fn fmt_constructor(
        &mut self, constructor: &Constructor, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        self.fmt_type(&constructor.typ, context, f)?;
        write!(f, " with")?;
        self.indent_level += 1;
        for (name, expr) in &constructor.fields {
            self.newline(f)?;
            self.fmt_name(*name, context, f)?;
            write!(f, " = ")?;
            self.fmt_expr(*expr, context, f)?;
        }
        self.indent_level -= 1;
        Ok(())
    }

    fn fmt_comptime(&mut self, comptime: &Comptime, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        match comptime {
            Comptime::Expr(expr_id) => {
                write!(f, "#")?;
                self.fmt_expr(*expr_id, context, f)
            },
            Comptime::Derive(paths) => {
                write!(f, "derive")?;
                for path in paths {
                    write!(f, " ")?;
                    self.fmt_path(*path, context, f)?;
                }
                Ok(())
            },
            Comptime::Definition(definition) => {
                write!(f, "#")?;
                self.fmt_definition(definition, context, f)
            },
        }
    }

    fn fmt_quoted(&self, quoted: &Quoted, f: &mut Formatter) -> std::fmt::Result {
        assert!(!quoted.tokens.is_empty());
        write!(f, "'{}", quoted.tokens.first().unwrap())?;

        for token in quoted.tokens.iter().skip(1) {
            write!(f, " {token}")?;
        }
        Ok(())
    }

    /// True if this pattern never requires parenthesis
    fn is_pattern_atom(&self, pattern: PatternId, context: &impl IdStore) -> bool {
        use Pattern::*;
        match context.get_pattern(pattern) {
            Error | Variable(_) | Literal(_) => true,
            Constructor(_, args) => args.is_empty(),
            ConstructorRest(_, _, _) => false,
            TypeAnnotation(inner, _) => self.config.show_types && matches!(context.get_pattern(*inner), Variable(_)),
            Or(_) => false,
            Alias(_, _) => false,
        }
    }

    fn fmt_parameters(
        &mut self, parameters: &[Parameter], context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        for parameter in parameters {
            write!(f, "{}", if self.wrap_parameters { "\n    " } else { " " })?;
            let typed = self.typed_signature() && self.binding(parameter.pattern, context).is_some();
            if parameter.is_implicit || parameter.is_mutable || typed {
                let (open, close) = if parameter.is_implicit { ("{", "}") } else { ("(", ")") };
                write!(f, "{open}{}", if parameter.is_mutable { "var " } else { "" })?;
                self.fmt_delimited_parameter(parameter, context, f)?;
                write!(f, "{close}")?;
            } else {
                self.fmt_pattern_atom(parameter.pattern, context, f)?;
            }
        }
        Ok(())
    }

    /// Start the line of a wrapped signature's return type
    fn end_parameters(&self, f: &mut Formatter) -> std::fmt::Result {
        if self.wrap_parameters { writeln!(f) } else { Ok(()) }
    }

    /// Format a parameter within its delimiters. An unnamed implicit `_: T` is written `T`
    fn fmt_delimited_parameter(
        &mut self, parameter: &Parameter, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        let Some(name) = self.binding(parameter.pattern, context) else {
            return self.fmt_pattern(parameter.pattern, context, f);
        };
        let unnamed = parameter.is_implicit && context.get_name(name).as_str() == "_";

        if self.config.show_types {
            if !unnamed {
                self.fmt_type_name(name, context, f)?;
                write!(f, ": ")?;
            }
            return self.fmt_name_type(name, true, context, f);
        }
        match context.get_pattern(parameter.pattern) {
            Pattern::TypeAnnotation(_, typ) if unnamed => self.fmt_type(typ, context, f),
            _ => self.fmt_pattern(parameter.pattern, context, f),
        }
    }

    fn fmt_decision_tree(
        &mut self, tree: &DecisionTree, context: &impl IdStore, f: &mut Formatter,
    ) -> std::fmt::Result {
        match tree {
            DecisionTree::Success(expr_id) => self.fmt_expr(*expr_id, context, f),
            DecisionTree::Failure { missing_case: false } => write!(f, "#match_fail"),
            DecisionTree::Failure { missing_case: true } => write!(f, "#missing_case"),
            DecisionTree::Guard { condition, then, else_ } => {
                self.fmt_if_then(*condition, *then, context, f)?;

                if self.is_block(*then, context) {
                    self.newline(f)?;
                } else {
                    write!(f, " ")?;
                }
                write!(f, "else ")?;
                self.fmt_decision_tree(else_, context, f)
            },
            DecisionTree::Switch(tag, cases, else_) => {
                write!(f, "switch ")?;
                self.fmt_path(*tag, context, f)?;
                for case in cases {
                    self.newline(f)?;
                    write!(f, "| ")?;
                    self.fmt_decision_tree_constructor(&case.constructor, f)?;
                    for argument in &case.arguments {
                        write!(f, ", ")?;
                        self.fmt_path(*argument, context, f)?;
                    }
                    write!(f, " -> ")?;
                    self.indent_level += 1;
                    self.fmt_decision_tree(&case.body, context, f)?;
                    self.indent_level -= 1;
                }
                if let Some(else_) = else_ {
                    self.newline(f)?;
                    write!(f, "| _ -> ")?;
                    self.indent_level += 1;
                    self.fmt_decision_tree(else_, context, f)?;
                    self.indent_level -= 1;
                }
                Ok(())
            },
        }
    }

    fn fmt_decision_tree_constructor(
        &mut self, constructor: &crate::type_inference::patterns::Constructor, f: &mut Formatter,
    ) -> std::fmt::Result {
        match constructor {
            crate::type_inference::patterns::Constructor::True => write!(f, "true"),
            crate::type_inference::patterns::Constructor::False => write!(f, "false"),
            crate::type_inference::patterns::Constructor::Unit => write!(f, "()"),
            crate::type_inference::patterns::Constructor::Int(x) => write!(f, "{x}"),
            crate::type_inference::patterns::Constructor::Range(start, end) => write!(f, "{start}..={end}"),
            crate::type_inference::patterns::Constructor::Variant(_, variant_index) => write!(f, "{variant_index}"),
        }
    }

    fn fmt_loop(&mut self, loop_: &Loop, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "loop")?;

        for parameter in &loop_.parameters {
            write!(f, " ")?;
            match parameter {
                LoopParameter::Pattern(pattern) => {
                    if matches!(context.get_pattern(*pattern), Pattern::Variable(_)) {
                        self.fmt_pattern(*pattern, context, f)?;
                    } else {
                        write!(f, "(")?;
                        self.fmt_pattern(*pattern, context, f)?;
                        write!(f, ")")?;
                    }
                },
                LoopParameter::PatternAndExpr(pattern, expr) => {
                    write!(f, "(")?;
                    self.fmt_pattern(*pattern, context, f)?;
                    write!(f, " = ")?;
                    self.fmt_expr(*expr, context, f)?;
                    write!(f, ")")?;
                },
                LoopParameter::UnitLiteral(_) => write!(f, "()")?,
            }
        }

        write!(f, " -> ")?;
        self.fmt_expr(loop_.body, context, f)
    }

    fn fmt_while(&mut self, while_: &While, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "while ")?;
        self.fmt_expr(while_.condition, context, f)?;
        write!(f, " do ")?;
        self.fmt_expr(while_.body, context, f)
    }

    fn fmt_for(&mut self, for_: &For, context: &impl IdStore, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "for ")?;
        self.fmt_pattern(for_.pattern, context, f)?;
        write!(f, " in ")?;
        self.fmt_expr(for_.iterable, context, f)?;
        write!(f, " do ")?;
        self.fmt_expr(for_.body, context, f)
    }
}

/// True if `name` is only a name within parentheses, like `(+)`
fn is_operator_name(name: &str) -> bool {
    let token = match name.chars().next() {
        Some(first) if first.is_alphanumeric() || first == '_' => lookup_keyword(name),
        _ => Lexer::new(name).next().map(|(token, _)| token),
    };
    token.is_some_and(|token| token.is_overloadable_operator())
}

enum FmtOperatorKind {
    Infix,
    Index,
    NotAnOperator,
}

impl Display for Origin {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            Origin::TopLevelDefinition(top_level_id)
            | Origin::TraitMember(crate::name_resolution::TraitMember { name: top_level_id, .. })
            | Origin::EffectOperation { name: top_level_id, .. } => write!(f, "{top_level_id}"),
            Origin::Local(name_id) => write!(f, "{name_id}"),
            Origin::TypeResolution(_) => write!(f, "td"),  // type-directed
            Origin::ArgumentResolution => write!(f, "ad"), // argument-directed
            Origin::Builtin(builtin) => write!(f, "b{builtin}"),
        }
    }
}

impl Display for SourceFileId {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        // Limit to 3 digits, otherwise it is too long and hurts the debug format
        write!(f, "c{}m{}", self.crate_id.0, self.local_module_id.0 % 1000)
    }
}
