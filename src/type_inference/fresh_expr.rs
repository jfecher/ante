//! This file contains utilities for creating new expressions in the CST
//! during type-inference. This is most notably used when compiling match expressions
//! where intermediate variables are created to simplify the decision tree structure.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Index,
};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::Location,
    name_resolution::{Origin, ResolutionResult},
    parser::{
        cst::{Expr, Name, Path, Pattern},
        desugar_context::DesugarContext,
        ids::{ExprId, IdStore, NameId, NameStore, PathId, PatternId, TopLevelName},
    },
    shared_arc::Shared,
    type_inference::{
        TypeChecker,
        dictionary_coercions::DictionaryCoercion,
        patterns::DecisionTree,
        types::{Type, TypeVariableId},
    },
};

/// Extends a [TopLevelContext] with additional expressions, names, and paths
/// from the [TypeChecker] after performing type-checking and match compilation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtendedTopLevelContext {
    original: Shared<DesugarContext>,

    /// The TypeChecker may insert new variables into the code, most commonly
    /// during match compilation where each step is broken into a new variable.
    name_origins: BTreeMap<NameId, Origin>,

    /// The TypeChecker also resolves any paths with Origin::TypeResolution to
    /// a more specific origin (a union variant) if possible.
    path_origins: BTreeMap<PathId, Origin>,

    more_exprs: FxHashMap<ExprId, Expr>,
    more_patterns: FxHashMap<PatternId, Pattern>,
    more_paths: FxHashMap<PathId, Path>,
    more_names: FxHashMap<NameId, Name>,

    more_expr_locations: FxHashMap<ExprId, Location>,
    more_pattern_locations: FxHashMap<PatternId, Location>,
    more_path_locations: FxHashMap<PathId, Location>,
    more_name_locations: FxHashMap<NameId, Location>,

    /// Type checking translates match expressions into decision trees,
    /// which need to be stored here for later passes to use.
    ///
    /// The extra ExprId in the resulting pair refers to an extra Definition
    /// expression created by type-checking meant to be executed before the decision tree is.
    /// The final code should resemble `{ match_var = ...; decision_tree }`
    decision_trees: BTreeMap<ExprId, (ExprId, DecisionTree)>,

    /// Each member access expression translates to a tuple access in Mir
    /// so the type checker records which field index into the type the member
    /// access refers to to avoid later passes having to repeat this work.
    member_access_indices: BTreeMap<ExprId, u32>,

    /// For each constructor expression, we remember which order its type expects
    /// the fields to be packed into, regardless of the order the fields were given
    /// in the constructor.
    ///
    /// This maps expression to a map from each field name in the Constructor
    /// expresssion to the field's expected index in its type.
    constructor_field_orders: BTreeMap<ExprId, BTreeMap<NameId, u32>>,

    /// Maps each [PathId] that has been instantiated during type inference to
    /// it's non-generic type before instantiation, along with the instantiation bindings that were
    /// later used to instantiate it.
    ///
    /// The post-instantiation type is already associated with the [PathId] in the result of type
    /// inference.
    ///
    /// Non-generic [PathId]s are not in this map.
    instantiations: FxHashMap<PathId, Vec<Type>>,

    /// Each `dictionary.method` expression a use of a trait method was rewritten to, mapped to the
    /// path which named the method. The method's instantiation is recorded under that path.
    trait_member_paths: FxHashMap<ExprId, PathId>,

    /// Each method access on a dictionary written in the source, mapped to the dictionary's trait
    /// and its arguments, followed by the arguments of any generics promoted from its method
    /// signatures.
    method_instantiations: FxHashMap<ExprId, (TopLevelName, Vec<Type>)>,

    /// Any closure capturing an environment will have an entry into this map with the non-empty
    /// set of variables it captures. Free functions are excluded from the map entirely.
    closure_environments: FxHashMap<ExprId, BTreeSet<NameId>>,

    /// Closures declared with `move`, which capture by value instead of by reference.
    move_closures: FxHashSet<ExprId>,

    /// Names defined with `var` or as mutable parameters. No other local can be assigned to after
    /// it is bound. Closures capture these by mutable reference so that they share the same
    /// storage.
    mutable_names: FxHashSet<NameId>,

    /// The captures each other closure moves, which it captures by value
    moved_captures: FxHashMap<ExprId, BTreeSet<NameId>>,

    /// The name each generic of an inferred signature is shown by
    generic_names: FxHashMap<TypeVariableId, Name>,

    /// Function values coerced to a wider effect row, mapped to the function type they were
    /// coerced to. The Mir builder wraps each in a closure of that type capturing the original.
    function_coercions: FxHashMap<ExprId, Type>,

    /// Each trait dictionary coerced to wider effect args, mapped to the trait type it was coerced
    /// to and how the Mir builder adapts it to that type
    dictionary_coercions: FxHashMap<ExprId, (Type, DictionaryCoercion)>,

    /// Expressions for trait dictionaries that have no written impl. The Mir builder builds these
    /// itself.
    builtin_dictionaries: FxHashMap<ExprId, BuiltinDictionary>,

    /// The resume of each handler branch which uses it as a value, meaning in any way other than
    /// calling it directly in the branch. Only an operation declared `once` allows this. The body
    /// of a handle with such a branch runs in a coroutine.
    value_resumes: FxHashSet<NameId>,

    drops: Drops,

    /// The call `run_main main` for the program's entry point to run, if this item defines `main`
    entry_point: Option<ExprId>,
}

/// A trait dictionary the compiler provides rather than an impl
#[derive(Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BuiltinDictionary {
    /// `Copy t` for a `t` that is copied bit for bit. This is a reference, trait dictionary, or
    /// function whose environment is `Copy`. It has no impl data.
    Copy,

    /// `Drop t` for any `t`, which is dropped by its type. It has no impl data.
    Drop,

    /// `Send t` or `Sync t`, which have no members or impl data
    Marker,
}

/// Where a list of drops in [Drops] is run
#[derive(Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DropSlot {
    /// Before the expression is evaluated
    Before(ExprId),
    /// After the expression is evaluated, unless it diverged
    After(ExprId),
    /// Before the `return`, `break`, `continue` or [Expr::Fallthrough] jumps
    BeforeJump(ExprId),
    /// Before the assignment stores its new value, but after that value is evaluated
    BeforeStore(ExprId),
    /// Before the call is made but after its arguments are evaluated. Used for the tail `resume` of
    /// a handler branch
    BeforeCall(ExprId),
    /// When the `if` has no `else` and its condition is false
    Otherwise(ExprId),
    /// When the call or handle expression unwinds, which happens when a handler case it reached
    /// exits. The function then leaves from here and everything it still owns has to be dropped.
    OnAbort(ExprId),
}

impl DropSlot {
    /// The expression the slot is placed at
    pub fn expr(self) -> ExprId {
        match self {
            DropSlot::Before(expr)
            | DropSlot::After(expr)
            | DropSlot::BeforeJump(expr)
            | DropSlot::BeforeStore(expr)
            | DropSlot::BeforeCall(expr)
            | DropSlot::Otherwise(expr)
            | DropSlot::OnAbort(expr) => expr,
        }
    }
}

/// Drops inserted by the borrow checker for values going out of scope. Each drop is an ordinary
/// expression that isn't part of the item's tree, so it is only evaluated at the places recorded
/// here.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drops {
    slots: FxHashMap<DropSlot, Vec<ExprId>>,

    /// Expressions whose value is bound to a name so that a drop can refer to it
    temporaries: FxHashMap<ExprId, NameId>,

    /// The inverse of [Self::temporaries]
    temporary_exprs: FxHashMap<NameId, ExprId>,
}

impl Drops {
    pub(crate) fn push(&mut self, slot: DropSlot, drops: Vec<ExprId>) {
        if !drops.is_empty() {
            self.slots.entry(slot).or_default().extend(drops);
        }
    }

    pub(crate) fn name_temporary(&mut self, expr: ExprId, name: NameId) {
        self.temporaries.insert(expr, name);
        self.temporary_exprs.insert(name, expr);
    }

    pub fn get(&self, slot: DropSlot) -> &[ExprId] {
        self.slots.get(&slot).map_or(&[], Vec::as_slice)
    }

    pub fn temporary(&self, expr: ExprId) -> Option<NameId> {
        self.temporaries.get(&expr).copied()
    }

    /// True if `name` is the name given to some temporary
    pub(crate) fn names_temporary(&self, name: NameId) -> bool {
        self.temporary_exprs.contains_key(&name)
    }

    /// Returns the expression whose value is held by the temporary `name`
    pub(crate) fn temporary_expr(&self, name: NameId) -> Option<ExprId> {
        self.temporary_exprs.get(&name).copied()
    }
}

impl<'local, 'innter> TypeChecker<'local, 'innter> {
    pub(super) fn push_expr(&mut self, expr: Expr, typ: Type, location: Location) -> ExprId {
        let id = self.current_extended_context_mut().push_expr(expr, location);
        self.expr_types.insert(id, typ);
        id
    }

    /// Create a new expression of type `typ` referring to the Prelude definition `name`
    pub(super) fn prelude_variable(&mut self, name: &'static str, typ: Type, location: Location) -> ExprId {
        let origin = self.prelude_definition_origin(name);
        self.variable_of_origin(name, origin, typ, location)
    }

    /// Create a new expression of type `typ` referring to the possibly private Prelude definition `name`
    pub(super) fn private_prelude_variable(&mut self, name: &'static str, typ: Type, location: Location) -> ExprId {
        let origin = self.private_prelude_definition_origin(name);
        self.variable_of_origin(name, origin, typ, location)
    }

    /// Create a new expression of type `typ` referring to the definition `origin` by `name`
    pub(super) fn variable_of_origin(&mut self, name: &str, origin: Origin, typ: Type, location: Location) -> ExprId {
        // The path's type is overwritten if the expression is type checked
        let path = Path::ident(std::sync::Arc::new(name.to_string()), location.clone());
        let path = self.push_path(path, Type::ERROR, location.clone());
        self.current_extended_context_mut().insert_path_origin(path, origin);
        self.push_expr(Expr::Variable(path), typ, location)
    }

    pub(super) fn push_pattern(&mut self, pattern: Pattern, location: Location) -> PatternId {
        self.current_extended_context_mut().push_pattern(pattern, location)
    }

    pub(super) fn push_name(&mut self, name: Name, location: Location) -> NameId {
        self.current_extended_context_mut().push_name(name, location)
    }

    pub(super) fn push_path(&mut self, path: Path, typ: Type, location: Location) -> PathId {
        let id = self.current_extended_context_mut().push_path(path, location);
        self.path_types.insert(id, typ);
        id
    }
}

impl ExtendedTopLevelContext {
    pub(crate) fn new(original: Shared<DesugarContext>) -> Self {
        Self {
            original,
            name_origins: Default::default(),
            path_origins: Default::default(),
            more_exprs: Default::default(),
            more_patterns: Default::default(),
            more_paths: Default::default(),
            more_names: Default::default(),
            more_expr_locations: Default::default(),
            more_pattern_locations: Default::default(),
            more_path_locations: Default::default(),
            more_name_locations: Default::default(),
            decision_trees: Default::default(),
            member_access_indices: Default::default(),
            constructor_field_orders: Default::default(),
            instantiations: Default::default(),
            trait_member_paths: Default::default(),
            method_instantiations: Default::default(),
            closure_environments: Default::default(),
            move_closures: Default::default(),
            mutable_names: Default::default(),
            moved_captures: Default::default(),
            generic_names: Default::default(),
            function_coercions: Default::default(),
            dictionary_coercions: Default::default(),
            builtin_dictionaries: Default::default(),
            value_resumes: Default::default(),
            drops: Default::default(),
            entry_point: None,
        }
    }

    pub(crate) fn set_generic_names(&mut self, names: FxHashMap<TypeVariableId, Name>) {
        self.generic_names = names;
    }

    /// Inserts an expression with an existing Id, remapping it to a new value
    pub fn insert_expr(&mut self, id: ExprId, expr: Expr) {
        self.more_exprs.insert(id, expr);
    }

    /// Inserts a pattern with an existing Id, remapping it to a new value
    pub fn insert_pattern(&mut self, id: PatternId, pattern: Pattern) {
        self.more_patterns.insert(id, pattern);
    }

    /// Return the given expression only if it is extended, and thus not part
    /// of `Self::original`. This can be used to prevent cloning in some cases.
    pub fn extended_expr(&self, id: ExprId) -> Option<&Expr> {
        self.more_exprs.get(&id)
    }

    /// Mutable version of [`Self::extended_expr`]
    pub fn extended_expr_mut(&mut self, id: ExprId) -> Option<&mut Expr> {
        self.more_exprs.get_mut(&id)
    }

    /// Return the given pattern only if it is extended, and thus not part
    /// of `Self::original`. This can be used to prevent cloning in some cases.
    pub fn extended_pattern(&self, id: PatternId) -> Option<&Pattern> {
        self.more_patterns.get(&id)
    }

    /// Push a new expression to the context
    pub fn push_expr(&mut self, expr: Expr, location: Location) -> ExprId {
        // We assume all expressions are dense and thus no id is skipped
        let new_id = self.original.exprs_len() + self.more_exprs.len();
        let new_id = ExprId::new(new_id as u32);

        self.more_exprs.insert(new_id, expr);
        self.more_expr_locations.insert(new_id, location);
        new_id
    }

    /// Push a new path to the context
    pub fn push_path(&mut self, path: Path, location: Location) -> PathId {
        let new_id = self.original.paths_len() + self.more_paths.len();
        let new_id = PathId::new(new_id as u32);

        self.more_paths.insert(new_id, path);
        self.more_path_locations.insert(new_id, location);
        new_id
    }

    /// Push a new path to the context with the given id
    pub fn push_path_with_id(&mut self, location: Location, make_path: impl FnOnce(PathId) -> Path) -> PathId {
        let new_id = self.original.paths_len() + self.more_paths.len();
        let new_id = PathId::new(new_id as u32);

        self.more_paths.insert(new_id, make_path(new_id));
        self.more_path_locations.insert(new_id, location);
        new_id
    }

    pub fn push_pattern(&mut self, pattern: Pattern, location: Location) -> PatternId {
        // We assume all nameessions are dense and thus no id is skipped
        let new_id = self.original.patterns_len() + self.more_patterns.len();
        let new_id = PatternId::new(new_id as u32);

        self.more_patterns.insert(new_id, pattern);
        self.more_pattern_locations.insert(new_id, location);
        new_id
    }

    /// Push a new name to the context
    pub fn push_name(&mut self, name: Name, location: Location) -> NameId {
        let new_id = self.original.names_len() + self.more_names.len();
        let new_id = NameId::new(new_id as u32);

        self.more_names.insert(new_id, name);
        self.more_name_locations.insert(new_id, location);
        new_id
    }

    /// Retrieve the location of the corresponding [Path] of the given [PathId]
    pub fn path_location(&self, path: PathId) -> Location {
        match self.more_path_locations.get(&path) {
            Some(location) => location.clone(),
            None => self.original.path_location(path).clone(),
        }
    }

    /// Retrieve the location of the corresponding [Expr] of the given [ExprId]
    pub(crate) fn expr_location(&self, expr: ExprId) -> Location {
        match self.more_expr_locations.get(&expr) {
            Some(location) => location.clone(),
            None => self.original.expr_location(expr).clone(),
        }
    }

    /// Retrieve the location of the corresponding [Pattern] of the given [PatternId]
    pub(crate) fn pattern_location(&self, pattern: PatternId) -> Location {
        match self.more_pattern_locations.get(&pattern) {
            Some(location) => location.clone(),
            None => self.original.pattern_location(pattern).clone(),
        }
    }

    /// Retrieve the location of the corresponding [Name] of the given [NameId]
    pub fn name_location(&self, name: NameId) -> Location {
        match self.more_name_locations.get(&name) {
            Some(location) => location.clone(),
            None => self.original.name_location(name).clone(),
        }
    }

    /// Add each name & path origin from the given [ResolutionResult] to the current extended
    /// context.
    ///
    /// TODO: Restructure type checking so we don't have to clone internally here
    pub(crate) fn extend_from_resolution_result(&mut self, resolution_result: &ResolutionResult) {
        self.name_origins.extend(resolution_result.name_origins.iter().map(|(name, origin)| (*name, *origin)));

        for (path, origin) in resolution_result.path_origins.iter() {
            self.path_origins.entry(*path).or_insert(*origin);
        }
    }

    pub(crate) fn insert_path_origin(&mut self, path_id: PathId, origin: Origin) {
        self.path_origins.insert(path_id, origin);
    }

    pub(crate) fn insert_name_origin(&mut self, name_id: NameId, origin: Origin) {
        self.name_origins.insert(name_id, origin);
    }

    pub fn path_origin(&self, path_id: PathId) -> Option<Origin> {
        self.path_origins.get(&path_id).copied()
    }

    pub fn name_origin(&self, name_id: NameId) -> Option<Origin> {
        self.name_origins.get(&name_id).copied()
    }

    pub fn path_origins(&self) -> impl ExactSizeIterator<Item = (PathId, Origin)> {
        self.path_origins.iter().map(|(id, origin)| (*id, *origin))
    }

    pub fn name_origins(&self) -> impl ExactSizeIterator<Item = (NameId, Origin)> {
        self.name_origins.iter().map(|(id, origin)| (*id, *origin))
    }

    /// Insert a decision tree, replacing the expression at the given id
    ///
    /// The [match_var_decl_expr] parameter refers to the extra variable definition
    /// created by type checking since the match compiler works only on variables rather than full
    /// expressions. This definition is meant to precede the decision tree when executed.
    ///
    /// Note that because [DecisionTree] is a distinct type, this will not
    /// be checked when indexing the [ExtendedTopLevelContext] with an [ExprId].
    /// Instead, developers must remember to manually check for this case when
    /// retrieving a match expression.
    pub(crate) fn insert_decision_tree(&mut self, expr: ExprId, match_var_decl_expr: ExprId, tree: DecisionTree) {
        self.decision_trees.insert(expr, (match_var_decl_expr, tree));
    }

    /// Retrieve a given tree from the given expression (expected to be a match expression)
    /// or panic if there is none.
    pub(crate) fn decision_tree(&self, expr: ExprId) -> Option<&(ExprId, DecisionTree)> {
        self.decision_trees.get(&expr)
    }

    /// Remember that the field that the MemberAccess at the given [ExprId] refers
    /// to is the Nth field of its type, where N is `field_index`.
    pub(crate) fn push_member_access_index(&mut self, expr: ExprId, field_index: u32) {
        self.member_access_indices.insert(expr, field_index);
    }

    /// Retrieve which field index the member access' field refers to in the object type
    pub fn member_access_index(&self, expr: ExprId) -> Option<u32> {
        self.member_access_indices.get(&expr).copied()
    }

    pub(crate) fn push_constructor_field_order(&mut self, id: ExprId, field_order: BTreeMap<NameId, u32>) {
        self.constructor_field_orders.insert(id, field_order);
    }

    pub fn constructor_field_order(&self, id: ExprId) -> Option<&BTreeMap<NameId, u32>> {
        self.constructor_field_orders.get(&id)
    }

    pub(crate) fn insert_instantiation(&mut self, path: PathId, bindings: Vec<Type>) {
        self.instantiations.insert(path, bindings);
    }

    pub fn get_instantiation(&self, path: PathId) -> Option<&Vec<Type>> {
        self.instantiations.get(&path)
    }

    pub(crate) fn insert_trait_member_path(&mut self, access: ExprId, path: PathId) {
        self.trait_member_paths.insert(access, path);
    }

    pub fn trait_member_path(&self, access: ExprId) -> Option<PathId> {
        self.trait_member_paths.get(&access).copied()
    }

    pub(crate) fn insert_method_instantiation(&mut self, access: ExprId, trait_: TopLevelName, arguments: Vec<Type>) {
        self.method_instantiations.insert(access, (trait_, arguments));
    }

    pub fn method_instantiation(&self, access: ExprId) -> Option<&(TopLevelName, Vec<Type>)> {
        self.method_instantiations.get(&access)
    }

    pub(crate) fn insert_closure_environment(&mut self, expr: ExprId, free_vars: BTreeSet<NameId>) {
        self.closure_environments.insert(expr, free_vars);
    }

    /// Retrieves a closure's captured variables. Returns `None` if no variables are captured.
    pub(crate) fn get_closure_environment(&self, expr: ExprId) -> Option<&BTreeSet<NameId>> {
        self.closure_environments.get(&expr)
    }

    pub(crate) fn mark_mutable_name(&mut self, name: NameId) {
        self.mutable_names.insert(name);
    }

    /// True if `name` was defined with `var` or as a mutable parameter
    pub fn is_mutable_name(&self, name: NameId) -> bool {
        self.mutable_names.contains(&name)
    }

    /// Every name captured by reference by some closure
    pub fn names_captured_by_reference(&self) -> FxHashSet<NameId> {
        let captures =
            self.closure_environments.iter().flat_map(|(closure, names)| names.iter().map(|name| (*closure, *name)));
        captures.filter(|(closure, name)| !self.captures_by_value(*closure, *name)).map(|(_, name)| name).collect()
    }

    pub(crate) fn insert_moved_captures(&mut self, closure: ExprId, names: BTreeSet<NameId>) {
        self.moved_captures.insert(closure, names);
    }

    /// True if `closure` captures `name` by value rather than by reference
    pub fn captures_by_value(&self, closure: ExprId, name: NameId) -> bool {
        self.is_move_closure(closure) || self.moved_captures.get(&closure).is_some_and(|names| names.contains(&name))
    }

    pub(crate) fn insert_function_coercion(&mut self, expr: ExprId, expected: Type) {
        self.function_coercions.insert(expr, expected);
    }

    pub(crate) fn get_function_coercion(&self, expr: ExprId) -> Option<&Type> {
        self.function_coercions.get(&expr)
    }

    pub(crate) fn mark_move_closure(&mut self, expr: ExprId) {
        self.move_closures.insert(expr);
    }

    pub(crate) fn insert_dictionary_coercion(&mut self, expr: ExprId, expected: Type, coercion: DictionaryCoercion) {
        self.dictionary_coercions.insert(expr, (expected, coercion));
    }

    /// The trait type a dictionary was coerced to with wider effect args, and how it is adapted to it
    pub fn get_dictionary_coercion(&self, expr: ExprId) -> Option<&(Type, DictionaryCoercion)> {
        self.dictionary_coercions.get(&expr)
    }

    pub(crate) fn insert_builtin_dictionary(&mut self, expr: ExprId, dictionary: BuiltinDictionary) {
        self.builtin_dictionaries.insert(expr, dictionary);
    }

    pub fn builtin_dictionary(&self, expr: ExprId) -> Option<BuiltinDictionary> {
        self.builtin_dictionaries.get(&expr).copied()
    }

    /// Copy all per-`ExprId` codegen metadata recorded for `from` onto `to`.
    pub(crate) fn copy_expr_metadata(&mut self, from: ExprId, to: ExprId) {
        if let Some(&index) = self.member_access_indices.get(&from) {
            self.member_access_indices.insert(to, index);
        }
        if let Some(order) = self.constructor_field_orders.get(&from).cloned() {
            self.constructor_field_orders.insert(to, order);
        }
        if let Some(tree) = self.decision_trees.get(&from).cloned() {
            self.decision_trees.insert(to, tree);
        }
        if let Some(env) = self.closure_environments.get(&from).cloned() {
            self.closure_environments.insert(to, env);
        }
        if self.move_closures.contains(&from) {
            self.move_closures.insert(to);
        }
        if let Some(moved) = self.moved_captures.get(&from).cloned() {
            self.moved_captures.insert(to, moved);
        }
        if let Some(coercion) = self.function_coercions.get(&from).cloned() {
            self.function_coercions.insert(to, coercion);
        }
    }

    pub fn is_move_closure(&self, expr: ExprId) -> bool {
        self.move_closures.contains(&expr)
    }

    pub(crate) fn set_entry_point(&mut self, call: ExprId) {
        self.entry_point = Some(call);
    }

    pub fn entry_point(&self) -> Option<ExprId> {
        self.entry_point
    }

    pub fn drops(&self) -> &Drops {
        &self.drops
    }

    /// True if the handler branch whose resume has the given name uses it as a value
    pub fn resume_is_value(&self, name: NameId) -> bool {
        self.value_resumes.contains(&name)
    }

    pub(crate) fn mark_resume_value(&mut self, name: NameId) {
        self.value_resumes.insert(name);
    }

    pub(crate) fn drops_mut(&mut self) -> &mut Drops {
        &mut self.drops
    }
}

impl Index<ExprId> for ExtendedTopLevelContext {
    type Output = Expr;

    fn index(&self, index: ExprId) -> &Self::Output {
        match self.more_exprs.get(&index) {
            Some(expr) => expr,
            None => &self.original[index],
        }
    }
}

impl Index<PathId> for ExtendedTopLevelContext {
    type Output = Path;

    fn index(&self, index: PathId) -> &Self::Output {
        match self.more_paths.get(&index) {
            Some(path) => path,
            None => &self.original[index],
        }
    }
}

impl Index<NameId> for ExtendedTopLevelContext {
    type Output = Name;

    fn index(&self, index: NameId) -> &Self::Output {
        match self.more_names.get(&index) {
            Some(name) => name,
            None => &self.original[index],
        }
    }
}

impl Index<PatternId> for ExtendedTopLevelContext {
    type Output = Pattern;

    fn index(&self, index: PatternId) -> &Self::Output {
        match self.more_patterns.get(&index) {
            Some(pattern) => pattern,
            None => &self.original[index],
        }
    }
}

impl IdStore for ExtendedTopLevelContext {
    fn get_expr(&self, id: ExprId) -> &crate::parser::cst::Expr {
        &self[id]
    }

    fn get_pattern(&self, id: PatternId) -> &crate::parser::cst::Pattern {
        &self[id]
    }

    fn get_path(&self, id: PathId) -> &crate::parser::cst::Path {
        &self[id]
    }
}

impl NameStore for ExtendedTopLevelContext {
    fn get_name(&self, id: NameId) -> &Name {
        &self[id]
    }

    fn try_get_name(&self, id: NameId) -> Option<&Name> {
        self.more_names.get(&id).or_else(|| self.original.try_get_name(id))
    }

    fn generic_name(&self, id: TypeVariableId) -> Option<&Name> {
        self.generic_names.get(&id)
    }
}
