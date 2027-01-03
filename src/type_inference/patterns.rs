//! patterns.rs handles compilation of Match expressions into decision trees
//!
//! This entire file is adapted from https://github.com/yorickpeterse/pattern-matching-in-rust/tree/main/jacobs2021

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::{Diagnostic, Location},
    incremental::{GetItem, GetItemRaw},
    iterator_extensions::{join_arc_str, map_btree, mapvec, opt_mapvec, try_mapvec},
    name_resolution::Origin,
    parser::{
        cst::{self, Literal, Name, Path, TopLevelItem},
        ids::{ExprId, NameId, PathId, PatternId, TopLevelName},
    },
    type_inference::{
        Locateable, TypeBody, TypeChecker,
        types::{PrimitiveType, Type},
    },
};

pub(super) const WILDCARD_PATTERN: &str = "_";

struct MatchCompiler<'tc, 'local, 'db> {
    checker: &'tc mut TypeChecker<'local, 'db>,

    has_missing_cases: bool,

    /// This is a BTreeMap for deterministic iteration later on
    unreachable_cases: BTreeMap<RowBody, Location>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionTree {
    /// Match succeeded, jump directly to the given branch
    Success(ExprId),

    Failure {
        missing_case: bool,
    },

    Guard {
        condition: ExprId,
        then: ExprId,
        else_: Box<DecisionTree>,
    },

    Switch(PathId, Vec<Case>, Option<Box<DecisionTree>>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Case {
    pub constructor: Constructor,
    pub arguments: Vec<PathId>,
    /// Set only for `Circle ..c` patterns
    pub whole_value: Option<PathId>,
    pub body: DecisionTree,
}

impl Case {
    pub fn new(
        constructor: Constructor, arguments: Vec<PathId>, whole_value: Option<PathId>, body: DecisionTree,
    ) -> Self {
        Self { constructor, arguments, whole_value, body }
    }
}

/// Anything that can appear before the `=>` in a match rule.
///
/// This form is a bit easier to work with than a [cst::Pattern].
#[derive(Debug, Clone)]
enum Pattern {
    /// A pattern checking for a tag and possibly binding variables such as `Some(42)`
    Constructor(Constructor, Vec<Pattern>),

    /// `Circle ..c` binds the entire matched value
    ConstructorRest(Constructor, Vec<Pattern>, Option<NameId>),

    /// A pattern binding a variable such as `a` or `_`
    Variable(NameId),

    /// An alias pattern `name @ pattern` binding `name` to the value matched against `pattern`
    Binding(NameId, Box<Pattern>),

    /// Multiple patterns combined with `|` where we should match this pattern if any
    /// constituent pattern matches. e.g. `Some(3) | None` or `Some(1) | Some(2) | None`
    Or(Vec<Pattern>),

    /// An integer range pattern such as `1..20` which will match any integer n such that
    /// 1 <= n < 20.
    #[allow(unused)]
    Range(u64, u64),
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Constructor {
    True,
    False,
    Unit,
    Int(u64),
    Variant(Type, /* variant index */ usize),

    /// Inclusive (!) range between start and end
    Range(u64, u64),
}

impl Constructor {
    /// Structs are treated as a single-variant enum
    fn struct_(typ: Type) -> Constructor {
        Constructor::Variant(typ, 0)
    }

    fn variant_index(&self) -> usize {
        match self {
            Constructor::False | Constructor::Int(_) | Constructor::Unit | Constructor::Range(_, _) => 0,
            Constructor::True => 1,
            Constructor::Variant(_, index) => *index,
        }
    }
}

#[derive(Clone)]
struct Column {
    variable_to_match: PathId,
    pattern: Pattern,
}

impl Column {
    fn new(variable_to_match: PathId, pattern: Pattern) -> Self {
        Column { variable_to_match, pattern }
    }
}

#[derive(Clone)]
pub(super) struct Row {
    columns: Vec<Column>,
    guard: Option<RowBody>,
    body: RowBody,
    original_body: RowBody,
    /// The binding of the row which is evaluated last, right before its body
    last_binding: Option<ExprId>,
    location: Location,
}

type RowBody = ExprId;

impl Row {
    fn new(columns: Vec<Column>, guard: Option<RowBody>, body: RowBody, location: Location) -> Row {
        Row { columns, guard, body, original_body: body, last_binding: None, location }
    }
}

impl Row {
    fn remove_column(&mut self, variable: PathId) -> Option<Column> {
        self.columns.iter().position(|c| c.variable_to_match == variable).map(|idx| self.columns.remove(idx))
    }
}

impl<'local, 'inner> TypeChecker<'local, 'inner> {
    /// Whether `pattern` binds any part of the value it matches. Wildcards are excluded.
    pub(super) fn pattern_binds_name(&self, pattern: PatternId) -> bool {
        match self.pattern_of(pattern).as_ref() {
            cst::Pattern::Variable(name) => !self.is_wildcard(*name),
            cst::Pattern::Alias(name, inner) => !self.is_wildcard(*name) || self.pattern_binds_name(*inner),
            cst::Pattern::Constructor(_, args) => args.iter().any(|arg| self.pattern_binds_name(*arg)),
            cst::Pattern::ConstructorRest(_, args, name) => {
                name.is_some() || args.iter().any(|arg| self.pattern_binds_name(*arg))
            },
            cst::Pattern::TypeAnnotation(inner, _) => self.pattern_binds_name(*inner),
            cst::Pattern::Or(alts) => alts.iter().any(|alt| self.pattern_binds_name(*alt)),
            cst::Pattern::Error | cst::Pattern::Literal(_) => false,
        }
    }

    pub(super) fn is_wildcard(&self, name: NameId) -> bool {
        self.current_extended_context()[name].as_str() == WILDCARD_PATTERN
    }

    /// Creates a decision tree from the given match expression
    pub(super) fn compile_decision_tree(
        &mut self, variable_to_match: PathId, rules: &[(PatternId, ExprId)], pattern_type: Type, location: Location,
    ) -> Option<DecisionTree> {
        let rows = opt_mapvec(rules, |(pattern, branch)| {
            let pattern_location = pattern.locate(self);
            let pattern = self.convert_pattern(*pattern)?;
            let columns = vec![Column::new(variable_to_match, pattern)];
            let guard = None;
            Some(Row::new(columns, guard, *branch, pattern_location))
        })?;

        Some(MatchCompiler::run(self, rows, pattern_type, location))
    }

    /// Converts a [cst::Pattern] into an easier form usable by the match compiler.
    ///
    /// Returns None if the given pattern cannot be converted. Every such pattern has been reported.
    fn convert_pattern(&mut self, pattern: PatternId) -> Option<Pattern> {
        Some(match self.pattern_of(pattern).as_ref() {
            // The parser already reported this, and checking exhaustiveness would report the
            // cases it was meant to cover as missing
            cst::Pattern::Error => return None,
            cst::Pattern::Variable(name_id) => Pattern::Variable(*name_id),
            cst::Pattern::Literal(Literal::Unit) => Pattern::Constructor(Constructor::Unit, Vec::new()),
            cst::Pattern::Literal(Literal::Bool(value)) => {
                let constructor = if *value { Constructor::True } else { Constructor::False };
                Pattern::Constructor(constructor, Vec::new())
            },
            cst::Pattern::Literal(Literal::Integer(value, _kind)) => {
                Pattern::Constructor(Constructor::Int(value.to_bits()), Vec::new())
            },
            cst::Pattern::Literal(Literal::Char(value)) => {
                Pattern::Constructor(Constructor::Int(*value as u8 as u64), Vec::new())
            },
            cst::Pattern::Literal(_) => {
                let location = pattern.locate(self);
                self.compiler.accumulate(Diagnostic::InvalidPattern { location });
                return None;
            },
            cst::Pattern::Constructor(path_id, arguments) => {
                let constructor = self.path_to_constructor(*path_id)?;
                let arguments = opt_mapvec(arguments, |argument| self.convert_pattern(*argument))?;
                Pattern::Constructor(constructor, arguments)
            },
            cst::Pattern::ConstructorRest(path_id, args, name) => {
                let constructor = self.path_to_constructor(*path_id)?;
                let arguments = opt_mapvec(args, |argument| self.convert_pattern(*argument))?;
                Pattern::ConstructorRest(constructor, arguments, *name)
            },
            cst::Pattern::TypeAnnotation(pattern, _) => return self.convert_pattern(*pattern),
            cst::Pattern::Or(alts) => Pattern::Or(opt_mapvec(alts, |alt| self.convert_pattern(*alt))?),
            cst::Pattern::Alias(name, inner) => {
                let (name, inner) = (*name, *inner);
                Pattern::Binding(name, Box::new(self.convert_pattern(inner)?))
            },
        })
    }

    /// Try to convert the given path to a constructor, issuing an error and returning [None] on
    /// failure.
    fn path_to_constructor(&mut self, path: PathId) -> Option<Constructor> {
        let mut origin = self.path_origin(path)?;
        // Most times we can immediately grab the origin, but in the case of
        // Origin::TypeResolution we need to grab it from another map. A loop
        // is used here instead of recursion to prevent infinite recursion in the
        // case of a bug elsewhere in the compiler.
        for _ in 0..2 {
            match origin {
                Origin::TopLevelDefinition(top_level_name) => {
                    let item = GetItem(top_level_name.top_level_item).get(self.compiler);
                    return self.item_to_constructor(&item.0, top_level_name.local_name_id, path);
                },
                Origin::Local(_) => unreachable!("Origin::Local used in path_to_constructor"),
                Origin::TypeResolution(_) => {
                    // The type checker should hold the origin of paths that require type resolution
                    origin = self.current_extended_context().path_origin(path)?;
                },
                Origin::TraitMember(_)
                | Origin::EffectOperation { .. }
                | Origin::Builtin(_)
                | Origin::ArgumentResolution => {
                    let location = self.current_context().path_location(path).clone();
                    self.compiler.accumulate(Diagnostic::InvalidPattern { location });
                    return None;
                },
            }
        }
        panic!("Unable to find origin of path in path_to_constructor!")
    }

    /// Given a source item (must be a TypeDefinition), and a name in that item, return the constructor
    /// corresponding to that name. The given `NameId` should be local to the given `TopLevelItem`.
    /// The `PathId` provided should be the path used in the match expression - its location is
    /// used for error messages.
    fn item_to_constructor(&mut self, item: &TopLevelItem, name: NameId, path: PathId) -> Option<Constructor> {
        let cst::TopLevelItemKind::TypeDefinition(type_definition) = &item.kind else {
            return None;
        };

        let variant_index = match &type_definition.body {
            cst::TypeDefinitionBody::Error => return None,
            // A struct only has 1 constructor, and its name should be the only NameId externally visible.
            cst::TypeDefinitionBody::Struct(_) => 0,
            cst::TypeDefinitionBody::Enum(variants, _) => {
                let result =
                    variants.iter().enumerate().find_map(|(i, (variant_name, _))| (*variant_name == name).then_some(i));
                // The only other name visible within the enum should be the type name.
                // Issue an error suggesting using a constructor instead.
                if result.is_none() {
                    self.issue_constructor_expected_found_type_error(item, variants, type_definition.name, path);
                }
                result?
            },
            // Name resolution should already resolve aliases to their underlying constructor,
            // so a path reaching here means that failed and it is not a constructor.
            cst::TypeDefinitionBody::Alias(_) => return None,
            // Effect aliases are never constructors
            cst::TypeDefinitionBody::EffectAlias(_) => return None,
        };

        let type_name = TopLevelName::new(item.id, type_definition.name);
        let typ = Type::UserDefined(Origin::TopLevelDefinition(type_name));
        Some(Constructor::Variant(typ, variant_index))
    }

    /// Issue a [Diagnostic::ConstructorExpectedFoundType] error using the location of the given [PathId].
    /// - `type_name` is local to `item` and is included as part of the error message.
    /// - `path` is local to the match and is used for its location.
    fn issue_constructor_expected_found_type_error(
        &self, item: &TopLevelItem, variants: &[(NameId, Vec<(Option<NameId>, cst::Type)>)], type_name: NameId,
        path: PathId,
    ) {
        // We don't need the desugaring [GetItem] provides since we don't need the item itself, only the context
        let item_context = GetItemRaw(item.id).get(self.compiler).1;
        let constructor_names = mapvec(variants.iter().take(2), |(name, _)| item_context.names[*name].clone());

        let type_name = item_context.names[type_name].clone();

        let location = self.current_context().path_location(path).clone();
        self.compiler.accumulate(Diagnostic::ConstructorExpectedFoundType { type_name, constructor_names, location });
    }

    /// Errors with [Diagnostic::MissingCases] if this constructor isn't its type's only variant.
    pub(super) fn check_constructor_exhaustive(&mut self, path: PathId, location: &Location) {
        let Some(constructor) = self.path_to_constructor(path) else { return };
        let variant_index = constructor.variant_index();

        // TODO: Make this more lightweight for the fast case
        let mut matcher = MatchCompiler { checker: self, has_missing_cases: false, unreachable_cases: BTreeMap::new() };
        let all = matcher.all_constructors(&constructor, location);
        let cases: BTreeSet<_> = all
            .iter()
            .filter(|(other, _)| other.variant_index() != variant_index)
            .map(|(other, _)| matcher.constructor_string(other))
            .collect();

        if !cases.is_empty() {
            self.compiler.accumulate(Diagnostic::MissingCases { cases, location: location.clone() });
        }
    }

    pub(super) fn fresh_variable(
        &mut self, name_prefix: &str, variable_type: Type, location: Location,
    ) -> (PathId, NameId) {
        let mut name: cst::Name = Arc::default();
        let path_id = self.current_extended_context_mut().push_path_with_id(location.clone(), |id| {
            name = Arc::new(format!("{name_prefix}{}", usize::from(id)));
            Path { components: vec![(name.clone(), location.clone())] }
        });

        self.path_types.insert(path_id, variable_type);

        let name_id = self.push_name(name, location);
        self.current_extended_context_mut().insert_name_origin(name_id, Origin::Local(name_id));
        self.current_extended_context_mut().insert_path_origin(path_id, Origin::Local(name_id));
        (path_id, name_id)
    }

    /// Creates `<variable> = <rhs>; <body>`. `last` is the binding evaluated right before the body.
    fn let_binding_with_path(
        &mut self, variable: NameId, rhs: PathId, body: ExprId, last: &mut Option<ExprId>,
    ) -> ExprId {
        let location = self.current_extended_context().path_location(rhs);
        let rhs_type = self.path_types[&rhs].clone();
        let rhs = self.push_expr(cst::Expr::Variable(rhs), rhs_type.clone(), location.clone());

        // A name for the whole of a borrowed shared value binds a clone of it
        if let Some(variable_type) = self.name_types.get(&variable)
            && variable_type.reference_element(&self.bindings).is_none()
            && let Some((_, shared)) = rhs_type.reference_element(&self.bindings)
            && self.is_shared_user_defined(&shared)
        {
            let dereferenced = self.auto_deref_coercion(rhs, shared.clone(), false);
            self.current_extended_context_mut().insert_expr(rhs, dereferenced);
            self.infer_expr(rhs, &shared);
        }

        let definition = self.let_binding(variable, rhs);
        let last = *last.get_or_insert(definition);
        if self.is_wildcard(variable) {
            // Copies of a row share the bindings made before it was copied
            let bindings = self.item.wildcard_bindings.entry(variable).or_default();
            if !bindings.contains(&last) {
                bindings.push(last);
            }
        }

        let seq_item = |expr| cst::SequenceItem { comments: Vec::new(), expr };
        let block = cst::Expr::Sequence(vec![seq_item(definition), seq_item(body)]);

        let body_type = self.expr_types[&body].clone();
        let location = self.current_extended_context().expr_location(rhs);
        self.push_expr(block, body_type, location)
    }

    /// Creates:
    /// `<variable> = <rhs>` (no body continuation, this is expected to be placed within a Sequence)
    pub(super) fn let_binding(&mut self, variable: NameId, rhs: ExprId) -> ExprId {
        let location = self.current_extended_context().expr_location(rhs);

        let pattern = cst::Pattern::Variable(variable);
        let pattern = self.push_pattern(pattern, location.clone());

        let definition = cst::Expr::Definition(cst::Definition::new(false, false, pattern, rhs));
        self.push_expr(definition, Type::UNIT, location.clone())
    }
}

/// Expand any rows that contain an OR-pattern in one of their columns into multiple rows,
/// one per alternative. Repeats until no OR-patterns remain in any column.
fn expand_or_patterns(rows: &mut Vec<Row>) {
    if !rows.iter().any(|row| row.columns.iter().any(|col| matches!(col.pattern, Pattern::Or(_)))) {
        return;
    }

    let mut new_rows = Vec::with_capacity(rows.len());
    let mut found = true;

    while found {
        found = false;

        for row in rows.drain(0..) {
            let or_pattern = row.columns.iter().enumerate().find_map(|(idx, col)| {
                if let Pattern::Or(alts) = &col.pattern {
                    Some((idx, col.variable_to_match, alts.clone()))
                } else {
                    None
                }
            });

            if let Some((column_index, match_var, alts)) = or_pattern {
                found = true;
                for pattern in alts {
                    let mut new_row = row.clone();
                    new_row.columns[column_index] = Column::new(match_var, pattern);
                    new_rows.push(new_row);
                }
            } else {
                new_rows.push(row);
            }
        }

        std::mem::swap(rows, &mut new_rows);
    }
}

impl<'tc, 'local, 'db> MatchCompiler<'tc, 'local, 'db> {
    fn run(
        checker: &'tc mut TypeChecker<'local, 'db>, rows: Vec<Row>, pattern_type: Type, location: Location,
    ) -> DecisionTree {
        let mut matcher = Self {
            checker,
            has_missing_cases: false,
            unreachable_cases: rows.iter().map(|row| (row.body, row.location.clone())).collect(),
        };

        let tree = matcher.compile_rows(rows).unwrap_or_else(|error| {
            matcher.checker.compiler.accumulate(error);
            DecisionTree::Failure { missing_case: false }
        });

        if matcher.has_missing_cases {
            matcher.issue_missing_cases_error(&tree, &pattern_type, location);
        }

        if !matcher.unreachable_cases.is_empty() {
            matcher.issue_unreachable_cases_warning();
        }

        tree
    }

    fn compile_rows(&mut self, mut rows: Vec<Row>) -> Result<DecisionTree, Diagnostic> {
        if rows.is_empty() {
            self.has_missing_cases = true;
            return Ok(DecisionTree::Failure { missing_case: true });
        }

        // Peel alias bindings first so any OR-pattern hidden behind a `name @ (..)` is
        // exposed before expansion; the trailing call handles variables OR-expansion exposes.
        self.push_tests_against_bare_variables(&mut rows);
        expand_or_patterns(&mut rows);
        self.push_tests_against_bare_variables(&mut rows);

        // If the first row is a match-all we match it and the remaining rows are ignored.
        if rows.first().is_some_and(|row| row.columns.is_empty()) {
            let row = rows.remove(0);

            return Ok(match row.guard {
                None => {
                    self.unreachable_cases.remove(&row.original_body);
                    DecisionTree::Success(row.body)
                },
                Some(condition) => {
                    let remaining = self.compile_rows(rows)?;
                    DecisionTree::Guard { condition, then: row.body, else_: Box::new(remaining) }
                },
            });
        }

        let branch_var = self.branch_variable(&rows);
        let location = self.checker.current_extended_context().path_location(branch_var);

        let definition_type = &self.checker.matched_type(&self.checker.path_types[&branch_var]);
        match self.checker.follow_type(definition_type) {
            Type::Primitive(PrimitiveType::Int(_) | PrimitiveType::Char) => {
                let (cases, fallback) = self.compile_int_cases(rows, branch_var)?;
                Ok(DecisionTree::Switch(branch_var, cases, Some(fallback)))
            },
            Type::Primitive(PrimitiveType::Bool) => {
                let cases = vec![
                    (Constructor::False, Vec::new(), None, Vec::new()),
                    (Constructor::True, Vec::new(), None, Vec::new()),
                ];

                let (cases, fallback) = self.compile_constructor_cases(rows, branch_var, cases)?;
                Ok(DecisionTree::Switch(branch_var, cases, fallback))
            },
            Type::Primitive(PrimitiveType::Unit) => {
                let cases = vec![(Constructor::Unit, Vec::new(), None, Vec::new())];
                let (cases, fallback) = self.compile_constructor_cases(rows, branch_var, cases)?;
                Ok(DecisionTree::Switch(branch_var, cases, fallback))
            },
            Type::Application(constructor, arguments) => match self.checker.follow_type(constructor) {
                Type::UserDefined(origin) => {
                    let origin = *origin;
                    let arguments = arguments.clone();
                    let definition_type = definition_type.clone();
                    self.compile_userdefined_cases(rows, branch_var, &definition_type, origin, &arguments, location)
                },
                _ => {
                    let typ = self.checker.type_to_string(definition_type);
                    Err(Diagnostic::CannotMatchOnType { typ, location })
                },
            },
            Type::UserDefined(origin) => {
                let definition_type = definition_type.clone();
                self.compile_userdefined_cases(rows, branch_var, &definition_type, *origin, &[], location)
            },
            Type::Variable(id) if self.checker.is_integer_type_variable(*id) => {
                let (cases, fallback) = self.compile_int_cases(rows, branch_var)?;
                Ok(DecisionTree::Switch(branch_var, cases, Some(fallback)))
            },
            Type::Generic(_)
            | Type::Variable(_)
            | Type::Primitive(_)
            | Type::Function(_)
            | Type::Forall(..)
            | Type::Tuple(_)
            | Type::U32(_)
            | Type::Effects(..)
            | Type::Place(..)
            | Type::Places(..)
            | Type::PlaceProjection(..) => {
                let typ = self.checker.type_to_string(definition_type);
                Err(Diagnostic::CannotMatchOnType { typ, location })
            },
        }
    }

    /// `typ` is the type `branch_var` refers to if it is a reference
    fn compile_userdefined_cases(
        &mut self, rows: Vec<Row>, branch_var: PathId, typ: &Type, origin: Origin, generics: &[Type],
        location: Location,
    ) -> Result<DecisionTree, Diagnostic> {
        let reference = self.checker.matched_reference(&self.checker.path_types[&branch_var]);
        let reference = reference.as_ref();

        // Which variant indices have a `Circle ..c`-style row
        let rest_variant_indices: BTreeSet<usize> = rows
            .iter()
            .filter_map(|row| row.columns.iter().find(|c| c.variable_to_match == branch_var))
            .filter_map(|col| match &col.pattern {
                Pattern::ConstructorRest(constructor, _, _) => Some(constructor.variant_index()),
                _ => None,
            })
            .collect();

        match self.classify_type_origin(origin, generics) {
            Some(UserDefinedTypeKind::Sum(variants)) => {
                let Origin::TopLevelDefinition(enum_name) = origin else { unreachable!() };

                let cases = mapvec(variants.iter().enumerate(), |(idx, (name_id, _name, fields))| {
                    let constructor = Constructor::Variant(typ.clone(), idx);
                    let arg_types = mapvec(fields, |(_, t)| t.clone());
                    let arg_types = self.checker.fields_through_reference(typ, reference, arg_types);
                    let args = self.fresh_match_variables(arg_types.iter(), location.clone());
                    let whole_value = rest_variant_indices.contains(&idx).then(|| {
                        let variant_name = TopLevelName::new(enum_name.top_level_item, *name_id);
                        let mut variant_type = typ.retarget_user_defined(variant_name);
                        if let Some(reference) = reference {
                            variant_type = self.checker.field_through_reference(reference, variant_type, true);
                        }
                        self.fresh_match_variables(std::iter::once(&variant_type), location.clone())[0]
                    });
                    (constructor, args, whole_value, Vec::new())
                });

                let (cases, fallback) = self.compile_constructor_cases(rows, branch_var, cases)?;
                Ok(DecisionTree::Switch(branch_var, cases, fallback))
            },
            Some(UserDefinedTypeKind::Product(fields, variant)) => {
                let constructor = Constructor::struct_(typ.clone());
                let fields = self.checker.fields_through_reference(typ, reference, fields);
                let field_variables = self.fresh_match_variables(fields.iter(), location.clone());
                // The whole of a union's only variant has the type of that variant
                let whole_type = variant.map_or_else(|| typ.clone(), |variant| typ.retarget_user_defined(variant));
                let whole_type = match reference {
                    Some(reference) => self.checker.field_through_reference(reference, whole_type, false),
                    None => whole_type,
                };
                let whole_value = rest_variant_indices
                    .contains(&0)
                    .then(|| self.fresh_match_variables(std::iter::once(&whole_type), location.clone())[0]);
                let cases = vec![(constructor, field_variables, whole_value, Vec::new())];
                let (cases, fallback) = self.compile_constructor_cases(rows, branch_var, cases)?;
                Ok(DecisionTree::Switch(branch_var, cases, fallback))
            },
            Some(UserDefinedTypeKind::NotUserDefined(typ)) => {
                let typ = self.checker.type_to_string(&typ);
                Err(Diagnostic::CannotMatchOnType { typ, location })
            },
            // Name resolution error, assume a relevant diagnostic has already been issued
            None => {
                // Prevent irrelevant unreachable pattern errors
                for row in rows {
                    self.unreachable_cases.remove(&row.original_body);
                }
                Ok(DecisionTree::Failure { missing_case: true })
            },
        }
    }

    fn fresh_match_variables<'a>(
        &mut self, variable_types: impl ExactSizeIterator<Item = &'a Type>, location: Location,
    ) -> Vec<PathId> {
        mapvec(variable_types, |typ| self.checker.fresh_variable("match_var", typ.clone(), location.clone()).0)
    }

    /// Compiles the cases and fallback cases for integer and range patterns.
    ///
    /// Integers have an infinite number of constructors, so we specialize the
    /// compilation of integer and range patterns.
    fn compile_int_cases(
        &mut self, rows: Vec<Row>, branch_var: PathId,
    ) -> Result<(Vec<Case>, Box<DecisionTree>), Diagnostic> {
        let mut raw_cases: Vec<(Constructor, Vec<PathId>, Vec<Row>)> = Vec::new();
        let mut fallback_rows = Vec::new();
        let mut tested: FxHashMap<(u64, u64), usize> = FxHashMap::default();

        for mut row in rows {
            if let Some(col) = row.remove_column(branch_var) {
                let (key, cons) = match &col.pattern {
                    Pattern::Constructor(Constructor::Int(val), _) => ((*val, *val), Constructor::Int(*val)),
                    Pattern::Range(start, stop) => ((*start, *stop), Constructor::Range(*start, *stop)),
                    // Any other pattern shouldn't have an integer type and we expect a type
                    // check error to already have been issued.
                    _ => continue,
                };

                if let Some(index) = tested.get(&key) {
                    raw_cases[*index].2.push(row);
                    continue;
                }

                tested.insert(key, raw_cases.len());

                let mut rows = fallback_rows.clone();

                rows.push(row);
                raw_cases.push((cons, Vec::new(), rows));
            } else {
                for (_, _, rows) in &mut raw_cases {
                    rows.push(row.clone());
                }

                fallback_rows.push(row);
            }
        }

        let cases = try_mapvec(raw_cases, |(cons, vars, rows)| {
            let rows = self.compile_rows(rows)?;
            Ok::<_, Diagnostic>(Case::new(cons, vars, None, rows))
        })?;

        Ok((cases, Box::new(self.compile_rows(fallback_rows)?)))
    }

    /// Compiles the cases and sub cases for the constructor located at the
    /// column of the branching variable.
    ///
    /// What exactly this method does may be a bit hard to understand from the
    /// code, as there's simply quite a bit going on. Roughly speaking, it does
    /// the following:
    ///
    /// 1. It takes the column we're branching on (based on the branching
    ///    variable) and removes it from every row.
    /// 2. We add additional columns to this row, if the constructor takes any
    ///    arguments (which we'll handle in a nested match).
    /// 3. We turn the resulting list of rows into a list of cases, then compile
    ///    those into decision (sub) trees.
    ///
    /// If a row didn't include the branching variable, we simply copy that row
    /// into the list of rows for every constructor to test.
    ///
    /// For this to work, the `cases` variable must be prepared such that it has
    /// a triple for every constructor we need to handle. For an ADT with 10
    /// constructors, that means 10 triples. This is needed so this method can
    /// assign the correct sub matches to these constructors.
    ///
    /// Types with infinite constructors (e.g. integers and strings) are handled
    /// separately; they don't need most of this work anyway.
    #[allow(clippy::type_complexity)]
    fn compile_constructor_cases(
        &mut self, rows: Vec<Row>, branch_var: PathId,
        mut cases: Vec<(Constructor, Vec<PathId>, Option<PathId>, Vec<Row>)>,
    ) -> Result<(Vec<Case>, Option<Box<DecisionTree>>), Diagnostic> {
        for mut row in rows {
            if let Some(col) = row.remove_column(branch_var) {
                let in_bounds = |constructor: &Constructor| constructor.variant_index() < cases.len();

                let (idx, extra_columns) = match col.pattern {
                    Pattern::Constructor(constructor, args) if in_bounds(&constructor) => {
                        let idx = constructor.variant_index();
                        let columns = mapvec(cases[idx].1.iter().zip(args), |(var, pat)| Column::new(*var, pat));
                        (idx, columns)
                    },
                    Pattern::ConstructorRest(constructor, args, name) if in_bounds(&constructor) => {
                        let idx = constructor.variant_index();
                        let mut columns = mapvec(cases[idx].1.iter().zip(args), |(var, pat)| Column::new(*var, pat));
                        if let Some(name) = name
                            && let Some(whole_var) = cases[idx].2
                        {
                            columns.push(Column::new(whole_var, Pattern::Variable(name)));
                        }
                        (idx, columns)
                    },
                    // Type-checking should reject any other pattern shape at this position.
                    _ => {
                        // Prevent an irrelevant unreachable pattern warning
                        self.unreachable_cases.remove(&row.original_body);
                        continue;
                    },
                };

                let mut cols = row.columns;
                cols.extend(extra_columns);
                let mut new_row = Row::new(cols, row.guard, row.body, row.location);
                new_row.original_body = row.original_body;
                new_row.last_binding = row.last_binding;
                cases[idx].3.push(new_row);
            } else {
                for (_, _, _, rows) in &mut cases {
                    rows.push(row.clone());
                }
            }
        }

        let cases = try_mapvec(cases, |(cons, vars, whole_value, rows)| {
            let rows = self.compile_rows(rows)?;
            Ok::<_, Diagnostic>(Case::new(cons, vars, whole_value, rows))
        })?;

        Ok(Self::deduplicate_cases(cases))
    }

    /// Move any cases with duplicate branches into a shared 'else' branch
    fn deduplicate_cases(mut cases: Vec<Case>) -> (Vec<Case>, Option<Box<DecisionTree>>) {
        let mut else_case = None;
        let mut ending_cases = Vec::with_capacity(cases.len());
        let mut previous_case: Option<Case> = None;

        // Go through each of the cases, looking for duplicates.
        // This is simplified such that the first (consecutive) duplicates
        // we find we move to an else case. Each case afterward is then compared
        // to the else case. This could be improved in a couple ways:
        // - Instead of the the first consecutive duplicates we find, we could
        //   expand the check to find non-consecutive duplicates as well.
        // - We should also ideally move the most duplicated case to the else
        //   case, not just the first duplicated case we find. I suspect in most
        //   actual code snippets these are the same but it could still be nice to guarantee.
        while let Some(case) = cases.pop() {
            if let Some(else_case) = &else_case {
                if case.body == *else_case {
                    // Delete the current case by not pushing it to `ending_cases`
                    continue;
                } else {
                    ending_cases.push(case);
                }
            } else if let Some(previous) = previous_case {
                if case.body == previous.body {
                    // else_case is known to be None here
                    else_case = Some(previous.body);

                    // Delete both previous_case and case
                    previous_case = None;
                    continue;
                } else {
                    previous_case = Some(case);
                    ending_cases.push(previous);
                }
            } else {
                previous_case = Some(case);
            }
        }

        if let Some(case) = previous_case {
            ending_cases.push(case);
        }

        ending_cases.reverse();
        (ending_cases, else_case.map(Box::new))
    }

    /// Return the variable that was referred to the most in `rows`
    fn branch_variable(&mut self, rows: &[Row]) -> PathId {
        let mut counts = FxHashMap::default();

        for row in rows {
            for col in &row.columns {
                *counts.entry(&col.variable_to_match).or_insert(0_usize) += 1;
            }
        }

        rows[0].columns.iter().map(|col| col.variable_to_match).max_by_key(|var| counts[var]).unwrap()
    }

    fn push_tests_against_bare_variables(&mut self, rows: &mut Vec<Row>) {
        for row in rows {
            let mut new_columns = Vec::with_capacity(row.columns.len());
            for mut col in std::mem::take(&mut row.columns) {
                // Peel alias bindings, binding each name, then drop a bare variable column
                // or keep the remaining pattern.
                loop {
                    let variable_to_match = col.variable_to_match;
                    match col.pattern {
                        Pattern::Binding(name, inner) => {
                            let last = &mut row.last_binding;
                            row.body = self.checker.let_binding_with_path(name, variable_to_match, row.body, last);
                            col = Column::new(variable_to_match, *inner);
                        },
                        Pattern::Variable(variable) => {
                            let last = &mut row.last_binding;
                            row.body = self.checker.let_binding_with_path(variable, variable_to_match, row.body, last);
                            break;
                        },
                        other => {
                            new_columns.push(Column::new(variable_to_match, other));
                            break;
                        },
                    }
                }
            }
            row.columns = new_columns;
        }
    }

    /// Any case that isn't branched to when the match is finished must be covered by another
    /// case and is thus redundant.
    fn issue_unreachable_cases_warning(&mut self) {
        for location in self.unreachable_cases.values().cloned() {
            self.checker.compiler.accumulate(Diagnostic::UnreachableCase { location });
        }
    }

    /// Traverse the resulting DecisionTree to build counter-examples of values which would
    /// not be covered by the match.
    fn issue_missing_cases_error(&mut self, tree: &DecisionTree, type_matched_on: &Type, location: Location) {
        let starting_id = match tree {
            DecisionTree::Switch(id, ..) => *id,
            _ => return self.issue_missing_cases_error_for_type(type_matched_on, location),
        };

        let mut cases = BTreeSet::new();
        self.find_missing_values(tree, &mut Default::default(), &mut cases, starting_id, &location);

        // It's possible to trigger this matching on an empty enum like `enum Void {}`
        if !cases.is_empty() {
            self.checker.compiler.accumulate(Diagnostic::MissingCases { cases, location });
        }
    }

    /// Issue a missing cases error if necessary for the given type, assuming that no
    /// case of the type is covered. This is the case for empty matches `match foo {}`.
    /// Note that this is expected not to error if the given type is an enum with zero variants.
    fn issue_missing_cases_error_for_type(&mut self, type_matched_on: &Type, location: Location) {
        match self.classify_type(type_matched_on) {
            Some(UserDefinedTypeKind::Sum(variants)) => {
                if !variants.is_empty() {
                    let cases: BTreeSet<_> = variants.into_iter().map(|(_, name, _)| name).collect();
                    self.checker.compiler.accumulate(Diagnostic::MissingCases { cases, location });
                }
                return;
            },
            Some(UserDefinedTypeKind::NotUserDefined(Type::BOOL)) => {
                let cases = vec![Arc::new("false".to_string()), Arc::new("true".to_string())].into_iter().collect();
                self.checker.compiler.accumulate(Diagnostic::MissingCases { cases, location });
                return;
            },
            _ => (),
        }
        let typ = self.checker.type_to_string(type_matched_on);
        self.checker.compiler.accumulate(Diagnostic::MissingManyCases { typ, location });
    }

    fn find_missing_values(
        &mut self, tree: &DecisionTree, env: &mut FxHashMap<PathId, (Name, Vec<Option<PathId>>)>,
        missing_cases: &mut BTreeSet<Name>, starting_id: PathId, location: &Location,
    ) {
        match tree {
            DecisionTree::Success(_) | DecisionTree::Failure { missing_case: false } => (),
            DecisionTree::Guard { else_, .. } => {
                self.find_missing_values(else_, env, missing_cases, starting_id, location);
            },
            DecisionTree::Failure { missing_case: true } => {
                let case = Self::construct_missing_case(Some(starting_id), env);
                missing_cases.insert(case);
            },
            DecisionTree::Switch(variable, cases, else_case) => {
                for case in cases {
                    let name = self.constructor_string(&case.constructor);
                    env.insert(*variable, (name, mapvec(case.arguments.iter().copied(), Some)));
                    self.find_missing_values(&case.body, env, missing_cases, starting_id, location);
                }

                if let Some(else_case) = else_case {
                    let typ = self.checker.matched_type(&self.checker.path_types[variable]);

                    for case in self.missing_cases(cases, &typ, location) {
                        env.insert(*variable, case);
                        self.find_missing_values(else_case, env, missing_cases, starting_id, location);
                    }
                }

                env.remove(variable);
            },
        }
    }

    fn missing_cases(&mut self, cases: &[Case], typ: &Type, location: &Location) -> Vec<(Name, Vec<Option<PathId>>)> {
        // We expect `cases` to come from a `Switch` which should always have
        // at least 2 cases, otherwise it should be a Success or Failure node.
        let Some(first) = cases.first() else { return Vec::new() };

        if matches!(&first.constructor, Constructor::Int(_) | Constructor::Range(..)) {
            return self.missing_integer_cases(cases, typ);
        }

        let all_constructors = self.all_constructors(&first.constructor, location);
        let mut all_constructors = map_btree(all_constructors, |(constructor, arg_count)| (constructor, arg_count));

        for case in cases {
            all_constructors.remove(&case.constructor);
        }

        mapvec(all_constructors, |(constructor, arg_count)| {
            let args = vec![None; arg_count];
            (self.constructor_string(&constructor), args)
        })
    }

    fn missing_integer_cases(&self, cases: &[Case], typ: &Type) -> Vec<(Name, Vec<Option<PathId>>)> {
        // We could give missed cases for field ranges of `0 .. field_modulus` but since the field
        // used in Noir may change we recommend a match-all pattern instead.
        // If the type is a type variable, we don't know exactly which integer type this may
        // resolve to so also just suggest a catch-all in that case.
        let is_char = matches!(self.checker.follow_type(typ), Type::Primitive(PrimitiveType::Char));
        if typ.is_integer() || is_char || self.type_is_bindable(typ) {
            return vec![(Arc::new(WILDCARD_PATTERN.to_string()), Vec::new())];
        }

        let mut missing_cases = rangemap::RangeInclusiveSet::new();
        missing_cases.insert(u64::MIN..=u64::MAX);

        for case in cases {
            match &case.constructor {
                Constructor::Int(signed_field) => {
                    missing_cases.remove(*signed_field..=*signed_field);
                },
                Constructor::Range(start, end) if start >= end => (),
                Constructor::Range(start, end) => {
                    // Ranges `a..b` in ante are exclusive, so we need to adapt it to an inclusive range
                    missing_cases.remove(*start..=end.saturating_sub(1));
                },
                _ => unreachable!("missing_integer_cases called with non-Int/Range constructor"),
            }
        }

        mapvec(missing_cases, |range| {
            let name = if range.start() == range.end() {
                format!("{}", range.start())
            } else {
                format!("{}..={}", range.start(), range.end())
            };
            (Arc::new(name), Vec::new())
        })
    }

    /// True if the type can be bound to (= is an unbound type variable)
    fn type_is_bindable(&self, typ: &Type) -> bool {
        matches!(self.checker.follow_type(typ), Type::Variable(_))
    }

    fn construct_missing_case(
        starting_id: Option<PathId>, env: &FxHashMap<PathId, (Name, Vec<Option<PathId>>)>,
    ) -> Name {
        let Some((constructor, arguments)) = starting_id.and_then(|id| env.get(&id)) else {
            return Arc::new(WILDCARD_PATTERN.to_string());
        };

        let args = mapvec(arguments, |arg| Self::construct_missing_case(*arg, env));

        if args.is_empty() {
            constructor.clone()
        } else if constructor.as_ref() == "," {
            Arc::new(join_arc_str(&args, ", ").to_string())
        } else {
            Arc::new(format!("{constructor} {}", join_arc_str(&args, " ")))
        }
    }

    fn constructor_string(&mut self, constructor: &Constructor) -> Name {
        match constructor {
            Constructor::True => Arc::new("true".to_string()),
            Constructor::False => Arc::new("false".to_string()),
            Constructor::Unit => Arc::new("()".to_string()),
            Constructor::Int(x) => Arc::new(format!("{x}")),
            Constructor::Variant(typ, variant_index) => self.user_defined_type_name(typ, *variant_index),
            Constructor::Range(start, end) => Arc::new(format!("{start} .. {end}")),
        }
    }

    fn user_defined_type_name(&mut self, typ: &Type, variant_index: usize) -> Name {
        match self.checker.follow_type(typ) {
            Type::UserDefined(origin) => match origin {
                Origin::TopLevelDefinition(top_level_name) => {
                    match top_level_name.top_level_item.type_body(None, self.checker.compiler) {
                        TypeBody::Product { type_name, .. } => type_name,
                        TypeBody::Sum(variants) => variants[variant_index].1.clone(),
                    }
                },
                Origin::Local(_)
                | Origin::TypeResolution(_)
                | Origin::ArgumentResolution
                | Origin::TraitMember(_)
                | Origin::EffectOperation { .. } => {
                    unreachable!()
                },
                Origin::Builtin(builtin) => Arc::new(builtin.to_string()),
            },
            Type::Application(constructor, _) => {
                let constructor = constructor.clone();
                self.user_defined_type_name(&constructor, variant_index)
            },
            _ => unreachable!("Non-struct or enum datatype: {}", self.checker.type_to_string(typ)),
        }
    }

    /// Return all the constructors of the result type of the given constructor. Intended to be used
    /// for error reporting in cases where there are at least 2 constructors.
    pub(crate) fn all_constructors(
        &mut self, constructor: &Constructor, location: &Location,
    ) -> Vec<(Constructor, /*arg count:*/ usize)> {
        match constructor {
            Constructor::True | Constructor::False => {
                vec![(Constructor::True, 0), (Constructor::False, 0)]
            },
            Constructor::Unit => vec![(Constructor::Unit, 0)],
            Constructor::Variant(typ, _) => match self.classify_type(typ) {
                Some(UserDefinedTypeKind::Product(fields, _)) => {
                    vec![(Constructor::Variant(typ.clone(), 0), fields.len())]
                },
                Some(UserDefinedTypeKind::Sum(variants)) => {
                    mapvec(variants.into_iter().enumerate(), |(i, (_, _, fields))| {
                        (Constructor::Variant(typ.clone(), i), fields.len())
                    })
                },
                Some(UserDefinedTypeKind::NotUserDefined(typ)) => {
                    let typ = self.checker.type_to_string(&typ);
                    let location = location.clone();
                    self.checker.compiler.accumulate(Diagnostic::CannotMatchOnType { typ, location });
                    Vec::new()
                },
                None => {
                    unreachable!("Unresolved type encountered in all_constructors")
                },
            },

            // Nothing great to return for these
            Constructor::Int(_) | Constructor::Range(..) => Vec::new(),
        }
    }

    fn classify_type(&mut self, typ: &Type) -> Option<UserDefinedTypeKind> {
        let typ = &self.checker.matched_type(typ);
        match self.checker.follow_type(typ) {
            Type::Application(constructor, arguments) => match self.checker.follow_type(constructor) {
                Type::UserDefined(origin) => {
                    let origin = *origin;
                    let arguments = arguments.clone();
                    self.classify_type_origin(origin, &arguments)
                },
                _ => Some(UserDefinedTypeKind::NotUserDefined(typ.clone())),
            },
            Type::UserDefined(origin) => self.classify_type_origin(*origin, &[]),
            _ => Some(UserDefinedTypeKind::NotUserDefined(typ.clone())),
        }
    }

    /// Try to return this type's body (its fields or variants).
    /// If we fail to do so, None is returned and no error is issued.
    fn classify_type_origin(&mut self, origin: Origin, arguments: &[Type]) -> Option<UserDefinedTypeKind> {
        // Most times we can immediately grab the origin, but in the case of
        // Origin::TypeResolution we need to grab it from another map. A loop
        // is used here instead of recursion to prevent infinite recursion in the
        // case of a bug elsewhere in the compiler.
        match origin {
            Origin::TopLevelDefinition(top_level_name) => {
                let compiler = self.checker.compiler;
                let body = top_level_name.type_body(Some(arguments), compiler);
                match body {
                    TypeBody::Product { type_name: _, fields, variant } => {
                        let fields = mapvec(fields, |(_name, typ)| typ);
                        let variant = variant.map(|variant| TopLevelName::new(top_level_name.top_level_item, variant));
                        Some(UserDefinedTypeKind::Product(fields, variant))
                    },
                    TypeBody::Sum(variants) => Some(UserDefinedTypeKind::Sum(variants)),
                }
            },
            Origin::Local(_) => unreachable!("Origin::Local used in classify_type_origin"),
            Origin::TraitMember(_) | Origin::EffectOperation { .. } => {
                unreachable!("Ability member used as a type in classify_type_origin")
            },
            Origin::TypeResolution(_) | Origin::ArgumentResolution => {
                unreachable!(
                    "Origin::TypeResolution or ArgumentResolution encountered in classify_type_origin, should be unreachable in a type position"
                )
            },
            Origin::Builtin(_) => None,
        }
    }
}

/// Not to be confused with the "kind" of a type (type of a type), this
/// is meant to classify user-defined types into product types or sum types.
enum UserDefinedTypeKind {
    NotUserDefined(Type),
    /// The fields, and the variant type if this is a union with only that variant
    Product(Vec<Type>, Option<TopLevelName>),
    Sum(Vec<(NameId, Name, Vec<(Name, Type)>)>),
}
