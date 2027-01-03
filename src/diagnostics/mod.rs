use std::{
    cmp::Ordering,
    collections::BTreeSet,
    fmt::{Display, Formatter},
    path::PathBuf,
    sync::Arc,
};

use colored::{Color, ColoredString, Colorize};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use serde::{Deserialize, Serialize};

use crate::{
    incremental::{
        self, CheckAll, CheckFile, CheckImports, Db, DbHandle, GetCrateGraph, Parse, SourceFile, TypeCheck,
        TypeCheckDependencyGraph, ValidateExports,
    },
    iterator_extensions::mapvec,
    lexer::{
        Lexer,
        token::{Integer, IntegerKind, LexerError, LexerWarning, Token, lookup_keyword},
    },
    parser::cst::Name,
    type_inference::{
        errors::{FunctionPart, TypeErrorKind, requires_ambient_effect},
        kinds::Kind,
    },
};

mod location;
mod unimplemented_item;

pub use location::*;
pub use unimplemented_item::*;

/// Where an unmovable value lives. Values behind a reference or in a global cannot be moved out of.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnownedHolder {
    Reference,
    Global,
}

/// Any diagnostic that the compiler can issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Diagnostic {
    LexerError {
        error: LexerError,
        location: Location,
    },
    LexerWarning {
        warning: LexerWarning,
        location: Location,
    },
    // TODO: `message` could be an enum to save allocation costs
    ParserExpected {
        message: String,
        actual: Token,
        location: Location,
        hint: Option<Hint>,
    },
    ExpectedPathForImport {
        location: Arc<LocationData>,
    },
    NameAlreadyInScope {
        name: Name,
        first_location: Location,
        second_location: Location,
    },
    ImportedNameAlreadyInScope {
        name: Name,
        first_location: Location,
        second_location: Location,
    },
    UnusedName {
        name: Name,
        location: Location,
    },
    UnusedImport {
        name: String,
        location: Location,
    },
    UnusedResult {
        typ: String,
        location: Location,
    },
    UnknownImportFile {
        crate_name: String,
        module_name: Arc<PathBuf>,
        location: Location,
    },
    AmbiguousModule {
        /// The module as written, e.g. `Std.Collections.Vec`
        module: String,
        files: Vec<Arc<PathBuf>>,
        location: Location,
    },
    UnknownImportItem {
        name: Name,
        module: Arc<PathBuf>,
        location: Location,
    },
    ItemNotExported {
        name: Name,
        module: Arc<PathBuf>,
        location: Location,
    },
    NoTypeNamedAfterModule {
        name: Name,
        module: Arc<PathBuf>,
        location: Location,
    },
    ExportedItemNotFound {
        name: Name,
        location: Location,
    },
    VariantExportRequiresType {
        name: Name,
        type_name: Name,
        location: Location,
    },
    RedundantExport {
        name: Name,
        location: Location,
    },
    PubWithArguments {
        location: Location,
    },
    NameNotInScope {
        name: Name,
        location: Location,
    },
    /// `Type.name` where `name` is a function in the module declaring `Type`, rather than a variant
    FunctionQualifiedByType {
        name: Name,
        location: Location,
    },
    /// A callee not found by name was also not found in the module declaring its first argument's type
    NameNotInArgumentModule {
        name: Name,
        typ: String,
        location: Location,
    },
    /// A callee not found by name needs its first argument's type to be looked up
    ArgumentTypeMustBeKnown {
        name: Name,
        location: Location,
    },
    ValueUsedAsType {
        name: Name,
        location: Location,
    },
    ExpectedType {
        actual: String,
        expected: String,
        location: Location,
    },
    ExpectedTypeKind {
        actual: Kind,
        location: Location,
    },
    ExpectedKind {
        actual: Kind,
        expected: Kind,
        location: Location,
    },
    MultipleEffectRowVariables {
        location: Location,
    },
    RecursiveType {
        typ: String,
        location: Location,
    },
    RecursiveTypeAlias {
        typ: String,
        location: Location,
    },
    NamespaceNotFound {
        name: String,
        location: Location,
    },
    LiteralUsedAsName {
        location: Location,
    },
    /// A name referring to an `actual` was used where an `expected` was expected
    UnexpectedNameKind {
        name: Name,
        actual: NameKind,
        expected: NameKind,
        location: Location,
    },
    TypeError {
        actual: String,
        expected: String,
        kind: TypeErrorKind,
        /// True when `actual` and `expected` are equal except for their function environments.
        function_environments_differ: bool,
        location: Location,
    },
    /// A function's `actual` type for one `part` of it differs from the `expected` type of that part.
    /// `kind` is the kind of type error the function as a whole would otherwise cause.
    FunctionTypeError {
        part: FunctionPart,
        actual: String,
        expected: String,
        kind: TypeErrorKind,
        location: Location,
    },
    FunctionArgCountMismatch {
        actual: usize,
        expected: usize,
        location: Location,
    },
    FunctionParameterCountMismatch {
        actual: usize,
        expected: usize,
        location: Location,
    },
    DuplicateField {
        name: Name,
        first_location: Location,
        second_location: Location,
    },
    ConstructorMissingFields {
        missing_fields: Vec<String>,
        location: Location,
    },
    ConstructorNotAStruct {
        typ: String,
        location: Location,
    },
    NoSuchFieldForType {
        name: Name,
        typ: String,
        location: Location,
    },
    ParserComplexImplItemName {
        location: Location,
    },
    /// A once marker in front of a declaration which is not an effect operation
    ParserOnceOutsideEffect {
        location: Location,
    },
    /// A keyword written where a name was expected, as in `handle = open path`
    ParserKeywordAsName {
        keyword: Token,
        location: Location,
    },
    /// A mutable variable declared with mut instead of var
    ParserMutDefinition {
        location: Location,
    },
    /// A `(mut 'p)` parameter on a trait or effect
    ParserMutPlaceOutsideType {
        location: Location,
    },
    TypeMustBeKnownMemberAccess {
        location: Location,
    },
    CannotMatchOnType {
        typ: String,
        location: Location,
    },
    UnreachableCase {
        location: Location,
    },
    HandledEffectNotPerformed {
        effect: String,
        location: Location,
    },
    ResumeNotSend {
        /// The effects the resume performs, unless what its handle uses is what is not `Send`
        effects: Option<String>,
        location: Location,
    },
    MissingCases {
        cases: BTreeSet<Name>,
        location: Location,
    },
    MissingManyCases {
        typ: String,
        location: Location,
    },
    InvalidRangeInPattern {
        start: u64,
        end: u64,
        location: Location,
    },
    InvalidPattern {
        location: Location,
    },
    /// A variable is bound by some but not all alternatives of an OR-pattern.
    OrPatternBindingMismatch {
        name: Name,
        location: Location,
    },
    OrInIrrefutablePattern {
        location: Location,
    },
    Unimplemented {
        item: UnimplementedItem,
        location: Location,
    },
    /// `constructor_names` here is limited to 2 for brevity
    ConstructorExpectedFoundType {
        type_name: Name,
        constructor_names: Vec<Name>,
        location: Location,
    },
    NoImplicitFound {
        type_string: String,
        function_name: Option<String>,
        parameter_index: usize,
        location: Location,
        suggestions: Vec<ImportSuggestion>,
    },
    /// An impl of a `#coherent` trait which isn't for every instance of a type
    CoherentImplNotGeneral {
        trait_name: String,
        location: Location,
    },
    /// An impl of a `#coherent` trait outside the module of its trait and of its type
    CoherentImplMisplaced {
        trait_name: String,
        location: Location,
    },
    /// A second impl of a `#coherent` trait for a type
    DuplicateCoherentImpl {
        trait_name: String,
        first_location: Location,
        location: Location,
    },
    /// An impl of `Drop` which takes parameters
    DropImplWithParameters {
        location: Location,
    },
    ImplicitNotAVariable {
        location: Location,
    },
    MultipleImplicitsFound {
        matches: Vec<Name>,
        type_string: String,
        function_name: Option<String>,
        parameter_index: usize,
        location: Location,
    },
    AmbiguousImplicit {
        type_string: String,
        function_name: Option<String>,
        parameter_index: usize,
        location: Location,
    },
    TopLevelImplicitTypeAnnotationRequired {
        location: Location,
    },
    ReturnNotInFunction {
        location: Location,
    },
    IntegerTooLarge {
        value: Integer,
        kind: IntegerKind,
        location: Location,
    },
    TypeAnnotationNeeded {
        location: Location,
    },
    NotAType {
        name: String,
        location: Location,
    },
    UseOfMovedValue {
        name: String,
        location: Location,
        moved_in: Location,
    },
    MoveInRepeatedContext {
        name: String,
        context: RepeatedContext,
        location: Location,
    },
    MoveOfAmbiguousBinding {
        name: String,
        location: Location,
    },
    MoveOutOfReferenceCapture {
        name: String,
        location: Location,
        /// Where the closure may be left while the value is still moved, if not at its end
        exit: Option<CaptureExit>,
    },
    MoveOutOfFn {
        name: String,
        location: Location,
    },
    CallOfUnownedOnceFn {
        holder: UnownedHolder,
        location: Location,
    },
    ReferenceToMovedValue {
        name: String,
        location: Location,
        moved_in: Location,
    },
    UseOfInvalidatedReference {
        /// The variable holding the reference, unless it is a temporary value
        name: Option<String>,
        location: Location,
        invalidated_at: Location,
        /// True if a closure called again while it is suspended is what mutates
        reentry: bool,
    },
    MutatedByReentry {
        place: Option<String>,
        location: Location,
    },
    InvalidatedInRepeatedContext {
        name: String,
        context: RepeatedContext,
        location: Location,
        invalidated_at: Location,
    },
    PlacesMayAlias {
        function: String,
        first: String,
        second: String,
        place: Option<String>,
        location: Location,
    },
    MutatedByHandler {
        place: Option<String>,
        location: Location,
        mutated_at: Location,
    },
    UndeclaredOperationMutation {
        operation: String,
        place: Option<String>,
        location: Location,
    },
    ParBorrowConflict {
        place: Option<String>,
        /// True if the earlier borrow is the mutable one
        mutably: bool,
        location: Location,
        borrowed_at: Location,
    },
    AccessWhileParBorrowed {
        access: ParAccess,
        place: Option<String>,
        location: Location,
        borrowed_at: Location,
    },
    ParBorrowOutlivesPlace {
        place: Option<String>,
        /// True if the function takes the place by value without being a `move fn`
        moved: bool,
        location: Location,
    },
    ParBorrowInLoop {
        place: Option<String>,
        location: Location,
    },
    ParBorrowByRepeatedFunction {
        place: Option<String>,
        /// False if the place is borrowed immutably but also mutated
        mutably: bool,
        location: Location,
    },
    ParBorrowByAnotherArgument {
        place: Option<String>,
        location: Location,
    },
    AbilityTypeCantBeUsed {
        location: Location,
    },
    HoleCantBeUsed {
        location: Location,
    },
    ParFunctionParameters {
        location: Location,
    },
    ParBorrowNotAllowed {
        place: String,
        location: Location,
    },
    ParFunctionNotSend {
        captures: String,
        location: Location,
    },
    ParFunctionMutates {
        place: String,
        location: Location,
    },
    DefaultHoleCantBeUsed {
        typ: String,
        param: String,
        location: Location,
    },
    ImmPlaceForMutParameter {
        typ: String,
        param: String,
        location: Location,
    },
    RequiredTypeParameterAfterDefault {
        location: Location,
    },
    MissingExplicitPlace {
        location: Location,
    },
    ImplicitOmitsHoleTypeArgument {
        typ: String,
        /// The names of the omitted generics of `typ` which default to `_`
        missing: Vec<String>,
        location: Location,
    },
    TraitConstructedOutsideImpl {
        trait_name: Name,
        location: Location,
    },
    TraitMethodEnvironment {
        location: Location,
    },
    ImplParameterNotCopy {
        typ: String,
        location: Location,
    },
    CannotWidenDictionaryEffects {
        actual: String,
        expected: String,
        /// The field which can't be adapted to the wider effects, if any
        field: Option<Name>,
        location: Location,
    },
    AmbiguousElidedPlace {
        location: Location,
    },
    FreeVarsInTypeConstructor {
        location: Location,
    },
    EffectOperationMustBeFunction {
        location: Location,
    },
    EffectOperationWithEffectClause {
        location: Location,
    },
    HandlerMissingMethods {
        effect_name: Name,
        missing_methods: Vec<String>,
        location: Location,
    },
    HandlerDuplicateMethod {
        name: Name,
        first_location: Location,
        second_location: Location,
    },
    HandlerCrossEffect {
        first_effect: Name,
        second_effect: Name,
        location: Location,
    },
    AssignToImmutable {
        name: Option<Name>,
        location: Location,
    },
    AssignThroughImmutableReference {
        typ: String,
        location: Location,
    },
    AssignThroughPointer {
        typ: String,
        location: Location,
    },
    MutableReferenceToImmutable {
        name: String,
        location: Location,
    },
    ConfusingOperatorAfterBody {
        body_kind: ConfusingBodyKind,
        operator_location: Location,
        body_location: Location,
    },
    EscapingReference {
        name: Option<String>,
        location: Location,
        declared_at: Location,
    },
    /// A reference to a capture leaves the closure or `move handle` body which took it by value
    OwnedCaptureEscapes {
        name: String,
        /// The captured variable `name` is or is part of
        capture: String,
        location: Location,
        captured_at: Location,
        /// True if a `move handle` body is what captures it, rather than a closure
        handle: bool,
    },
    /// A resume leaves the function or handle whose handlers the code it resumes relies on
    ResumeOutlivesHandlers {
        location: Location,
        handle: Location,
    },
    /// A resume outlives a local which the body or a branch of its handle refers to
    ResumeOutlivesCapture {
        name: String,
        location: Location,
        declared_at: Location,
    },
    /// The resume of an operation without a once marker is used other than by calling it directly
    /// in its handler branch
    ResumeUsedAsValue {
        operation: String,
        location: Location,
    },
}

/// Which construct's body was just parsed when a confusing trailing operator
/// was detected. Used to phrase the diagnostic.
/// What the code around a `par` function does to a place the function borrows
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum ParAccess {
    Mutate,
    Move,
    /// Only an error while the place is borrowed mutably
    Use,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum ConfusingBodyKind {
    Lambda,
    Return,
}

impl ConfusingBodyKind {
    fn description(&self) -> &'static str {
        match self {
            ConfusingBodyKind::Lambda => "lambda body",
            ConfusingBodyKind::Return => "return expression",
        }
    }
}

/// What a name refers to. Used when a name is used in a position expecting
/// a different kind of item, e.g. a module or value used as a type.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum NameKind {
    Module,
    Type,
    Value,
}

impl NameKind {
    /// The kind expected in a type position if `is_type` is set, otherwise in a value position
    pub fn of_position(is_type: bool) -> NameKind {
        if is_type { NameKind::Type } else { NameKind::Value }
    }
}

impl Display for NameKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            NameKind::Module => write!(f, "module"),
            NameKind::Type => write!(f, "type"),
            NameKind::Value => write!(f, "value"),
        }
    }
}

/// A hint the compiler can add to a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Hint {
    FieldlessTypesNeedConstructors,
    NoMethods,
    EqualityUsesDoubleEquals,
    ImplNeedsName,
    PubOnOwnLine,
}

impl Display for Hint {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Hint::FieldlessTypesNeedConstructors => {
                write!(f, "for a fieldless type, define a constructor with no arguments")
            },
            Hint::NoMethods => {
                write!(f, "there are no methods, define a function taking the type as its first argument instead")
            },
            Hint::EqualityUsesDoubleEquals => write!(f, "use `==` to compare values"),
            Hint::ImplNeedsName => write!(f, "an impl needs a name, as in `impl name: Trait args with`"),
            Hint::PubOnOwnLine => write!(f, "`#pub` goes on its own line before the item it exports"),
        }
    }
}

/// A suggestion to import an out-of-scope item, attached to a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct ImportSuggestion {
    /// Fully-qualified import path, e.g. `Std.Collections.HashMap.empty`
    pub qualified_path: String,
    pub location: Location,
}

/// Where a closure may be left while a variable it captures by reference is moved
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum CaptureExit {
    Return(Location),
    Unwind(Location),
}

/// Identifies a syntactic context whose body may execute more than once.
/// Used by the affine checker to describe where an outer non-Copy value
/// was moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum RepeatedContext {
    HandlerBranch,
    ForLoop,
    WhileLoop,
    Closure,
}

impl RepeatedContext {
    fn description(&self) -> &'static str {
        match self {
            RepeatedContext::HandlerBranch => "a handler branch",
            RepeatedContext::ForLoop => "a for loop",
            RepeatedContext::WhileLoop => "a while loop",
            RepeatedContext::Closure => "a closure",
        }
    }
}

impl Ord for Diagnostic {
    fn cmp(&self, other: &Self) -> Ordering {
        let order = self.location().cmp(other.location());
        if order != Ordering::Equal {
            return order;
        }
        self.message().cmp(&other.message())
    }
}

impl PartialOrd for Diagnostic {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Diagnostic {
    pub fn kind(&self) -> DiagnosticKind {
        use Diagnostic::*;
        match self {
            LexerWarning { .. }
            | NameAlreadyInScope { .. }
            | ImportedNameAlreadyInScope { .. }
            | UnusedName { .. }
            | UnusedImport { .. }
            | UnusedResult { .. }
            | RedundantExport { .. }
            | UnreachableCase { .. }
            | HandledEffectNotPerformed { .. }
            | InvalidRangeInPattern { .. }
            | ConfusingOperatorAfterBody { .. } => DiagnosticKind::Warning,
            _ => DiagnosticKind::Error,
        }
    }

    /// Sets the hint on this error, if this kind of error can have a hint.
    ///
    /// If the error already has a hint, it is replaced.
    pub fn with_hint(self, hint: Hint) -> Self {
        match self {
            Diagnostic::ParserExpected { message, actual, location, hint: _ } => {
                Diagnostic::ParserExpected { message, actual, location, hint: Some(hint) }
            },
            other => other,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Diagnostic::LexerError { error, .. } => error.to_string(),
            Diagnostic::LexerWarning { warning, .. } => warning.to_string(),
            Diagnostic::ParserExpected { message, actual, .. } => {
                if actual.to_string().contains(" ") {
                    format!("Expected {message} but found {actual}")
                } else {
                    format!("Expected {message} but found `{actual}`")
                }
            },
            Diagnostic::ParserComplexImplItemName { location: _ } => {
                "Impl item names should only be a single identifier".to_string()
            },
            Diagnostic::ParserOnceOutsideEffect { location: _ } => {
                format!("Only an operation of an effect can be declared {}", color_keyword("once"))
            },
            Diagnostic::ParserKeywordAsName { keyword, location: _ } => {
                let keyword = color_keyword(&keyword.to_string());
                format!("{keyword} is a keyword and cannot be used as a name")
            },
            Diagnostic::ParserMutDefinition { location: _ } => {
                let (var, mutable) = (color_keyword("var"), color_keyword("mut"));
                format!("Mutable variables are declared with {var}, not {mutable}")
            },
            Diagnostic::ParserMutPlaceOutsideType { location: _ } => {
                format!("Only a type can declare a {} place parameter", color_keyword("mut"))
            },
            Diagnostic::ExpectedPathForImport { .. } => {
                "Imports paths should have at least 2 components (e.g. `Foo.Bar`), otherwise nothing gets imported"
                    .to_string()
            },
            Diagnostic::NameAlreadyInScope { name, first_location: _, second_location: _ } => {
                format!("`{name}` was already defined")
            },
            Diagnostic::ImportedNameAlreadyInScope { name, first_location: _, second_location: _ } => {
                format!("This imports `{name}`, which has already been defined")
            },
            Diagnostic::UnusedName { name, location: _ } => {
                format!("`{name}` is never used")
            },
            Diagnostic::UnusedImport { name, location: _ } => {
                format!("Unused import `{name}`")
            },
            Diagnostic::UnusedResult { typ, location: _ } => {
                format!("Unused result of type {}", color_type(typ))
            },
            Diagnostic::UnknownImportFile { crate_name, module_name, location: _ } => {
                if module_name.display().to_string().is_empty() {
                    format!("Could not find crate `{crate_name}`")
                } else {
                    format!("Could not find module `{}` in crate `{crate_name}`", module_name.display())
                }
            },
            Diagnostic::AmbiguousModule { module, files, location: _ } => {
                let files = files.iter().map(|file| format!("`{}`", file.display())).collect::<Vec<_>>().join(", ");
                format!("Module `{}` matches multiple files: {files}", color_type(module))
            },
            Diagnostic::UnknownImportItem { name, module, location: _ } => {
                format!("`{name}` not found in module `{}`", color_type(&module.to_string_lossy()))
            },
            Diagnostic::ItemNotExported { name, module, location: _ } => {
                format!("`{name}` is not exported from module `{}`", module.display())
            },
            Diagnostic::NoTypeNamedAfterModule { name, module, location: _ } => {
                format!(
                    "Module {} does not export a type named {}",
                    color_type(&module.to_string_lossy()),
                    color_type(name)
                )
            },
            Diagnostic::ExportedItemNotFound { name, location: _ } => {
                format!("`{name}` is not defined")
            },
            Diagnostic::VariantExportRequiresType { name, type_name, location: _ } => {
                format!("`{name}` must be exported as `{type_name}.{name}`")
            },
            Diagnostic::RedundantExport { name, location: _ } => {
                format!("`{name}` is already exported by `#pub`")
            },
            Diagnostic::PubWithArguments { location: _ } => "`#pub` takes no arguments".to_string(),
            Diagnostic::NameNotInScope { name, location: _ } => {
                format!("`{name}` not found in scope")
            },
            Diagnostic::FunctionQualifiedByType { name, location: _ } => {
                format!("{} is not a variant of this type", color_name(name))
            },
            Diagnostic::NameNotInArgumentModule { name, typ, location: _ } => {
                format!("`{name}` not found in scope or in the module declaring {}", color_type(typ))
            },
            Diagnostic::ArgumentTypeMustBeKnown { name, location: _ } => {
                format!("{} not found in scope", color_name(name))
            },
            Diagnostic::ValueUsedAsType { name, location: _ } => {
                format!("`{name}` is a value in scope, not a type variable")
            },
            Diagnostic::ExpectedType { actual, expected, location: _ } => {
                format!("Expected type `{expected}` but found `{actual}`")
            },
            Diagnostic::RecursiveType { typ, location: _ } => {
                format!("`{}` is infinitely recursive", color_type(typ))
            },
            Diagnostic::RecursiveTypeAlias { typ, location: _ } => {
                format!("`{}` is infinitely recursive", color_type(typ))
            },
            Diagnostic::NamespaceNotFound { name, location: _ } => {
                format!("Namespace `{name}` not found in path")
            },
            Diagnostic::LiteralUsedAsName { location: _ } => {
                "Expected a definition name but found a literal".to_string()
            },
            Diagnostic::UnexpectedNameKind { name, actual, expected, location: _ } => {
                let name = match actual {
                    NameKind::Module | NameKind::Type => color_type(name),
                    NameKind::Value => color_name(name),
                };
                format!("{name} is a {actual}, not a {expected}")
            },
            Diagnostic::TypeError { actual, expected, kind, function_environments_differ: _, location: _ } => {
                kind.message(actual, expected)
            },
            Diagnostic::FunctionTypeError { part, actual, expected, kind, location: _ } => {
                part.message(*kind, actual, expected)
            },
            Diagnostic::FunctionArgCountMismatch { actual, expected, location: _ } => {
                let s = if *expected == 1 { "" } else { "s" };
                format!("Expected {expected} argument{s} but found {actual}")
            },
            Diagnostic::FunctionParameterCountMismatch { actual, expected, location: _ } => {
                let s = if *expected == 1 { "" } else { "s" };
                format!("Expected {expected} parameter{s} but found {actual}")
            },
            Diagnostic::NoSuchFieldForType { name, typ, location: _ } => {
                format!("{} has no field named `{name}`", color_type(typ))
            },
            Diagnostic::DuplicateField { name, first_location: _, second_location: _ } => {
                format!("Duplicate field `{name}`")
            },
            Diagnostic::ConstructorMissingFields { missing_fields, location: _ } => {
                let s = if missing_fields.len() == 1 { "" } else { "s" };
                let fields = missing_fields.join(", ");
                format!("Missing field{s}: {fields}")
            },
            Diagnostic::ConstructorNotAStruct { typ, location: _ } => {
                format!("{} is not a struct", color_type(typ))
            },
            Diagnostic::TypeMustBeKnownMemberAccess { location: _ } => {
                "Object type must be known by this point to access its field".to_string()
            },
            Diagnostic::CannotMatchOnType { typ, location: _ } => {
                format!("Cannot match on an object of type {}", color_type(typ))
            },
            Diagnostic::UnreachableCase { location: _ } => "This case is already matched by prior patterns".to_string(),
            Diagnostic::ResumeNotSend { effects, location: _ } => {
                let send = color_type("Send");
                let reason = match effects {
                    Some(effects) => {
                        format!("it performs {} which the thread it came from handles", color_type(effects))
                    },
                    None => format!("its handle uses a value which is not {send}"),
                };
                format!("A `resume` needs to be {send} here, but {reason}")
            },
            Diagnostic::HandledEffectNotPerformed { effect, location: _ } => {
                format!("This handles {} but the handled expression never performs it", color_type(effect))
            },
            Diagnostic::MissingCases { cases, location: _ } => {
                let cases_string = mapvec(cases.iter().take(5), |case| color_type(case).to_string()).join(", ");

                if cases.len() == 1 {
                    format!("Missing case: {cases_string}")
                } else if cases.len() <= 5 {
                    format!("Missing cases: {cases_string}")
                } else {
                    format!("Missing cases: {cases_string}, ...")
                }
            },
            Diagnostic::MissingManyCases { typ, location: _ } => {
                format!(
                    "Missing cases for type {}, values of this type require a catch-all pattern like `_`",
                    color_type(typ)
                )
            },
            Diagnostic::InvalidRangeInPattern { start, end, location: _ } => {
                if start == end {
                    format!(
                        "Ranges in Ante are end-exclusive so a range from {} to {} will not match anything",
                        color_constant(&start.to_string()),
                        color_constant(&end.to_string())
                    )
                } else {
                    assert!(start > end);
                    format!(
                        "Range from {} to {} is backwards and will not match anything",
                        color_constant(&start.to_string()),
                        color_constant(&end.to_string())
                    )
                }
            },
            Diagnostic::InvalidPattern { location: _ } => {
                "Invalid pattern syntax, expected a variable, constructor, or integer".to_string()
            },
            Diagnostic::OrPatternBindingMismatch { name, location: _ } => {
                format!("Variable {} is not bound by every alternative of this OR-pattern", color_constant(name))
            },
            Diagnostic::OrInIrrefutablePattern { location: _ } => {
                format!("`|` can only be used in {} or {} patterns, ", color_keyword("match"), color_keyword("is"))
            },
            Diagnostic::Unimplemented { item, location: _ } => {
                format!("{item} are currently unimplemented")
            },
            Diagnostic::ConstructorExpectedFoundType { type_name, constructor_names, location: _ } => {
                if constructor_names.is_empty() {
                    format!("The type {} has no variants and thus cannot be matched on", color_type(type_name))
                } else if constructor_names.len() == 1 {
                    let constructor = &constructor_names[0];
                    format!(
                        "{} is a type name, not a constructor. Try {}.{} instead",
                        color_type(type_name),
                        color_type(type_name),
                        color_type(constructor)
                    )
                } else {
                    let first = &constructor_names[0];
                    let second = &constructor_names[1];
                    format!(
                        "{} is a type name, not a constructor. Try a constructor such as {}.{} or {}.{} instead",
                        color_type(type_name),
                        color_type(type_name),
                        color_type(first),
                        color_type(type_name),
                        color_type(second)
                    )
                }
            },
            Diagnostic::NoImplicitFound {
                type_string,
                function_name,
                parameter_index: _,
                location: _,
                suggestions: _,
            } => {
                let function = function_name.as_ref().map(|s| format!("{}", color_name(s)));
                let of_function = function.as_deref().unwrap_or("call");
                format!("No implicit found for type {} required by {of_function}", color_type(type_string),)
            },
            Diagnostic::CoherentImplNotGeneral { trait_name, .. } => {
                let trait_name = color_type(trait_name);
                format!(
                    "{trait_name} is coherent, so an impl of it must be for a type whose arguments are all distinct generics"
                )
            },
            Diagnostic::CoherentImplMisplaced { trait_name, .. } => {
                let trait_name = color_type(trait_name);
                format!(
                    "{trait_name} is coherent, so an impl of it must be in the module defining {trait_name} or the type it is for"
                )
            },
            Diagnostic::DuplicateCoherentImpl { trait_name, .. } => {
                let trait_name = color_type(trait_name);
                format!("{trait_name} is coherent, but this is a second impl of it for the same type")
            },
            Diagnostic::DropImplWithParameters { .. } => {
                format!("An impl of {} cannot take parameters", color_type("Drop"))
            },
            Diagnostic::ImplicitNotAVariable { location: _ } => {
                "Implicits must be a simple variable, more complex patterns are not supported".to_string()
            },
            Diagnostic::MultipleImplicitsFound {
                matches,
                type_string,
                function_name,
                parameter_index: _,
                location: _,
            } => {
                let function = function_name.as_ref().map(|s| format!("{}", color_name(s)));
                let of_function = function.as_deref().unwrap_or("call");
                let matches = crate::iterator_extensions::join_arc_str(matches, ", ");
                format!(
                    "Multiple matching implicits found for type {} required by {of_function}: {matches}",
                    color_type(type_string),
                )
            },
            Diagnostic::AmbiguousImplicit { type_string, function_name, parameter_index: _, location: _ } => {
                let function = function_name.as_ref().map(|s| format!("{}", color_name(s)));
                let of_function = function.as_deref().unwrap_or("call");
                format!(
                    "Ambiguous implicit of type {} required by {of_function}, type annotation required",
                    color_type(type_string),
                )
            },
            Diagnostic::TopLevelImplicitTypeAnnotationRequired { location: _ } => {
                "Type annotations are required on top-level implicits".to_string()
            },
            Diagnostic::ExpectedTypeKind { actual, location: _ } => {
                if actual.result_kind() == Kind::Effect {
                    "This is an effect and cannot be used as an ordinary type".to_string()
                } else {
                    let n = actual.required_argument_count();
                    let s = if n == 1 { "" } else { "s" };
                    format!("Expected a type here, this type constructor is missing {n} argument{s}")
                }
            },
            Diagnostic::ExpectedKind { actual, expected, location } => {
                if *expected == Kind::Type {
                    Diagnostic::ExpectedTypeKind { actual: actual.clone(), location: location.clone() }.message()
                } else {
                    let expected = color_type(&expected.to_string());
                    let actual = color_type(&actual.to_string());
                    format!("Expected a type constructor of kind {expected}, but found one of kind {actual}")
                }
            },
            Diagnostic::MultipleEffectRowVariables { location: _ } => {
                format!("A {} clause may only have one variable", color_keyword("can"))
            },
            Diagnostic::ReturnNotInFunction { location: _ } => "`return` can only be used in a function".to_string(),
            Diagnostic::IntegerTooLarge { value, kind, location: _ } => {
                format!("{} is too large for type {}", color_name(&value.to_string()), color_type(&kind.to_string()))
            },
            Diagnostic::TypeAnnotationNeeded { location: _ } => "Type annotation needed".to_string(),
            Diagnostic::NotAType { name, location: _ } => {
                format!("{} is not a type", color_name(name))
            },
            Diagnostic::UseOfMovedValue { name, location: _, moved_in: _ } => {
                format!("Use of moved value {}", color_name(name))
            },
            Diagnostic::MoveOfAmbiguousBinding { name, location: _ } => {
                format!(
                    "Cannot move {} because each alternative binds it to a different part of the aliased value",
                    color_name(name)
                )
            },
            Diagnostic::MoveInRepeatedContext { name, context, location: _ } => {
                format!(
                    "Cannot move {} in {} because it may be executed multiple times",
                    color_name(name),
                    context.description()
                )
            },
            Diagnostic::MoveOutOfReferenceCapture { name, .. } => {
                format!(
                    "Cannot move {} because this closure captures it by reference. Use a {} to capture it by value",
                    color_name(name),
                    color_keyword("move fn")
                )
            },
            Diagnostic::MoveOutOfFn { name, location: _ } => {
                format!(
                    "Cannot move {} out of this closure because it is used as a {}, which may be called more than once. Only a {} may move what it captures",
                    color_name(name),
                    color_keyword("fn"),
                    color_keyword("once fn")
                )
            },
            Diagnostic::CallOfUnownedOnceFn { holder, location: _ } => {
                let holder = match holder {
                    UnownedHolder::Reference => "it is behind a reference",
                    UnownedHolder::Global => "it is a global",
                };
                format!("Calling a {} moves it, but {holder} so it cannot be moved", color_keyword("once fn"))
            },
            Diagnostic::ReferenceToMovedValue { name, location: _, moved_in: _ } => {
                format!("This reference may refer to {} which has already been moved", color_name(name))
            },
            Diagnostic::MutatedByReentry { place, location: _ } => {
                let place = place_or(place, "A place this call refers to");
                format!("{place} may be mutated if a handler calls this closure again while this call is suspended")
            },
            Diagnostic::UseOfInvalidatedReference { name, location: _, invalidated_at: _, reentry: _ } => {
                format!("{} may have been invalidated by an earlier mutation", place_or(name, "This value"))
            },
            Diagnostic::PlacesMayAlias { function, first, second, place, location: _ } => {
                let function = color_name(function);
                let shared = match place {
                    Some(place) => format!("{} was used for both", color_name(place)),
                    None => "both may refer to the same place".to_string(),
                };
                format!("{first} cannot alias {second} in this use of {function}, but {shared}")
            },
            Diagnostic::MutatedByHandler { place, location: _, mutated_at: _ } => {
                let place = place_or(place, "A place this call refers to");
                format!("{place} may be mutated by a handler while this call is suspended")
            },
            Diagnostic::ParBorrowConflict { place, mutably, location: _, borrowed_at: _ } => {
                let place = borrowed_place(place);
                match mutably {
                    true => format!("{place} cannot be borrowed here while a `par` function borrows it mutably"),
                    false => {
                        format!("{place} cannot be borrowed mutably here while a `par` function already borrows it")
                    },
                }
            },
            Diagnostic::AccessWhileParBorrowed { access, place, location: _, borrowed_at: _ } => {
                let place = borrowed_place(place);
                match access {
                    ParAccess::Mutate => format!("{place} cannot be mutated while a `par` function borrows it"),
                    ParAccess::Move => format!("{place} cannot be moved while a `par` function borrows it"),
                    ParAccess::Use => format!("{place} cannot be used while a `par` function borrows it mutably"),
                }
            },
            Diagnostic::ParBorrowOutlivesPlace { place, moved: false, location: _ } => {
                format!(
                    "{} is borrowed by a `par` function here, which may still run after it goes out of scope",
                    borrowed_place(place)
                )
            },
            Diagnostic::ParBorrowOutlivesPlace { place, moved: true, location: _ } => {
                format!(
                    "{} is moved by a `par` function here, which has to be a `move fn` to own it",
                    borrowed_place(place)
                )
            },
            Diagnostic::ParBorrowInLoop { place, location: _ } => {
                format!(
                    "{} is borrowed mutably by a `par` function in a loop, so another may borrow it while this one still does",
                    borrowed_place(place)
                )
            },
            Diagnostic::ParBorrowByRepeatedFunction { place, mutably, location: _ } => {
                let place = borrowed_place(place);
                let borrowed = if *mutably { "borrowed mutably" } else { "both mutated and borrowed" };
                format!(
                    "{place} is {borrowed} within this function, which may be called again while a `par` function still borrows it"
                )
            },
            Diagnostic::ParBorrowByAnotherArgument { place, location: _ } => {
                format!(
                    "{} is borrowed by a `par` function within this function, but another argument of this call mutates or borrows it as well",
                    borrowed_place(place)
                )
            },
            Diagnostic::UndeclaredOperationMutation { operation, place, location: _ } => {
                let place = place_or(place, "a place of the handled effect");
                let operation = color_name(operation);
                format!("This mutates {place}, but {operation} does not declare `can Mutate` for it")
            },
            Diagnostic::InvalidatedInRepeatedContext { name, context, location: _, invalidated_at: _ } => {
                format!(
                    "{} may be invalidated by a later mutation in {}, which may run again",
                    color_name(name),
                    context.description()
                )
            },
            Diagnostic::AbilityTypeCantBeUsed { location: _ } => {
                "Ability types can't be used in this position".to_string()
            },
            Diagnostic::HoleCantBeUsed { location: _ } => "A type hole can't be used in this position".to_string(),
            Diagnostic::ParFunctionNotSend { captures, location: _ } => {
                format!(
                    "A `par` function may run on another thread, but this function captures {}, which is not {}",
                    color_type(captures),
                    color_type("Send")
                )
            },
            Diagnostic::ParBorrowNotAllowed { place, location: _ } => {
                format!(
                    "This function needs {}, which the `par` function type expected here does not allow",
                    color_name(place)
                )
            },
            Diagnostic::ParFunctionMutates { place, location: _ } => {
                format!(
                    "A `par` function can only mutate what it captures, but this also mutates {}",
                    color_name(place)
                )
            },
            Diagnostic::ParFunctionParameters { location: _ } => {
                "A function with a `par` environment takes exactly one parameter".to_string()
            },
            Diagnostic::DefaultHoleCantBeUsed { typ, param, location: _ } => {
                let suffix = possessive(typ);
                format!(
                    "{}{suffix} omitted parameter {} defaults to `_`, which can't be used in this position",
                    color_type(typ),
                    color_type(param)
                )
            },
            Diagnostic::ImmPlaceForMutParameter { typ, param, location: _ } => {
                let suffix = possessive(typ);
                format!(
                    "{}{suffix} parameter {} is always `mut`, so it can't be given an `imm` place",
                    color_type(typ),
                    color_type(param)
                )
            },
            Diagnostic::RequiredTypeParameterAfterDefault { location: _ } => {
                "Type parameters without a default must come before those with one".to_string()
            },
            Diagnostic::MissingExplicitPlace { location: _ } => {
                "A reference in this position requires an explicit `'a` place".to_string()
            },
            Diagnostic::ImplicitOmitsHoleTypeArgument { typ, missing, location: _ } => {
                let suffix = possessive(typ);
                let names = mapvec(missing, |name| color_type(name).to_string()).join(", ");
                let parameter = if missing.len() == 1 { "parameter" } else { "parameters" };
                let needs = if missing.len() == 1 { "needs" } else { "need" };
                format!("{}{suffix} omitted {parameter} {names} {needs} to be specified here", color_type(typ))
            },
            Diagnostic::TraitConstructedOutsideImpl { trait_name, location: _ } => {
                format!("{} values can only be created with an {}", color_type(trait_name), color_keyword("impl"),)
            },
            Diagnostic::ImplParameterNotCopy { typ, location: _ } => {
                let impl_ = color_keyword("impl");
                let copy = color_type("Copy");
                format!(
                    "This {impl_} parameter has type {}, which is not {copy}. All {impl_} parameters must implement {copy}",
                    color_type(typ),
                )
            },
            Diagnostic::TraitMethodEnvironment { location: _ } => {
                format!("Trait methods cannot have a closure environment",)
            },
            Diagnostic::CannotWidenDictionaryEffects { actual, expected, field: None, location: _ } => {
                format!(
                    "Expected {} but found {}. Effects can't be added to this impl here since the expected type requires a specific impl",
                    color_type(expected),
                    color_type(actual)
                )
            },
            Diagnostic::CannotWidenDictionaryEffects { actual, expected, field: Some(field), location: _ } => {
                format!(
                    "Expected {} but found {}. Its field {} cannot be given more effects since it is not a method",
                    color_type(expected),
                    color_type(actual),
                    color_name(field)
                )
            },
            Diagnostic::AmbiguousElidedPlace { location: _ } => "Place annotation required here".to_string(),
            Diagnostic::FreeVarsInTypeConstructor { location: _ } => {
                "Internal compiler error: there are free variables in this type constructor".to_string()
            },
            Diagnostic::EffectOperationMustBeFunction { location: _ } => {
                "Effect operations must be function types".to_string()
            },
            Diagnostic::EffectOperationWithEffectClause { location: _ } => {
                "Effect operations can only declare `Mutate` of a place parameter of their effect".to_string()
            },
            Diagnostic::HandlerMissingMethods { effect_name, missing_methods, location: _ } => {
                let s = if missing_methods.len() == 1 { "" } else { "s" };
                let methods = missing_methods.join(", ");
                format!("Handler for effect {} is missing method{s}: {methods}", color_type(effect_name))
            },
            Diagnostic::HandlerDuplicateMethod { name, first_location: _, second_location: _ } => {
                format!("Effect method {} is handled more than once", color_type(name))
            },
            Diagnostic::HandlerCrossEffect { first_effect, second_effect, location: _ } => {
                let first = color_type(first_effect);
                let second = color_type(second_effect);
                format!("Handler mixes methods from effects {first} and {second}",)
            },
            Diagnostic::AssignToImmutable { name, location: _ } => {
                let var = color_keyword("var");
                if let Some(name) = name {
                    let name = color_name(name);
                    format!("Cannot assign to {name}, declare it with {var} to make it mutable")
                } else {
                    format!("Cannot assign to a temporary value, declare it as a mutable variable first with {var}")
                }
            },
            Diagnostic::AssignThroughImmutableReference { typ, location: _ } => {
                let typ = color_type(typ);
                let mutable = color_keyword("mut");
                format!("Cannot assign through a value of type {typ}, a {mutable} reference is required")
            },
            Diagnostic::AssignThroughPointer { typ, location: _ } => {
                let typ = color_type(typ);
                format!("Cannot assign through a value of type {typ}, convert the pointer to a reference first")
            },
            Diagnostic::MutableReferenceToImmutable { name, location: _ } => {
                let name = color_name(name);
                let var = color_keyword("var");
                let mutable = color_keyword("mut");
                format!("Cannot take a {mutable} reference to {name}, declare it with {var} to make it mutable")
            },
            Diagnostic::ConfusingOperatorAfterBody { body_kind, .. } => {
                let kind = body_kind.description();
                format!(
                    "This operator looks like it is in the {kind}, but it is actually part of the outer expression. Use parentheses to avoid confusion"
                )
            },
            Diagnostic::ResumeUsedAsValue { operation, location: _ } => {
                format!(
                    "{} can only be called directly in its handler branch unless {operation} is declared {}",
                    color_keyword("resume"),
                    color_keyword("once"),
                )
            },
            Diagnostic::ResumeOutlivesHandlers { .. } => {
                format!(
                    "This holds a {} which would outlive the handlers of the effects it resumes into",
                    color_keyword("resume"),
                )
            },
            Diagnostic::ResumeOutlivesCapture { name, .. } => {
                format!(
                    "This holds a {} which would outlive {}, which its {} captures",
                    color_keyword("resume"),
                    color_name(name),
                    color_keyword("handle"),
                )
            },
            Diagnostic::OwnedCaptureEscapes { name, capture, location: _, captured_at: _, handle } => {
                let (name, capture) = (color_name(name), color_name(capture));
                let owner = if *handle { format!("{} body", color_keyword("move handle")) } else { "closure".into() };
                format!("This reference to {name} outlives the {owner} which captures {capture} by value")
            },
            Diagnostic::EscapingReference { name, location: _, declared_at: _ } => {
                if let Some(name) = name {
                    format!("This reference to {} outlives its scope", color_name(name))
                } else {
                    "This reference to a temporary value outlives its scope".to_string()
                }
            },
        }
    }

    /// The primary source location of this diagnostic
    pub fn location(&self) -> &Location {
        match self {
            Diagnostic::LexerError { location, .. }
            | Diagnostic::LexerWarning { location, .. }
            | Diagnostic::ParserExpected { location, .. }
            | Diagnostic::ParserComplexImplItemName { location, .. }
            | Diagnostic::ParserOnceOutsideEffect { location, .. }
            | Diagnostic::ParserKeywordAsName { location, .. }
            | Diagnostic::ParserMutDefinition { location }
            | Diagnostic::ParserMutPlaceOutsideType { location }
            | Diagnostic::ExpectedPathForImport { location }
            | Diagnostic::NameAlreadyInScope { second_location: location, .. }
            | Diagnostic::ImportedNameAlreadyInScope { second_location: location, .. }
            | Diagnostic::UnusedName { location, .. }
            | Diagnostic::UnusedImport { location, .. }
            | Diagnostic::UnusedResult { location, .. }
            | Diagnostic::HandledEffectNotPerformed { location, .. }
            | Diagnostic::ResumeNotSend { location, .. }
            | Diagnostic::UnknownImportFile { location, .. }
            | Diagnostic::AmbiguousModule { location, .. }
            | Diagnostic::UnknownImportItem { location, .. }
            | Diagnostic::ItemNotExported { location, .. }
            | Diagnostic::NoTypeNamedAfterModule { location, .. }
            | Diagnostic::ExportedItemNotFound { location, .. }
            | Diagnostic::VariantExportRequiresType { location, .. }
            | Diagnostic::RedundantExport { location, .. }
            | Diagnostic::PubWithArguments { location, .. }
            | Diagnostic::NameNotInScope { location, .. }
            | Diagnostic::NameNotInArgumentModule { location, .. }
            | Diagnostic::FunctionQualifiedByType { location, .. }
            | Diagnostic::ArgumentTypeMustBeKnown { location, .. }
            | Diagnostic::ValueUsedAsType { location, .. }
            | Diagnostic::ExpectedType { location, .. }
            | Diagnostic::RecursiveType { location, .. }
            | Diagnostic::RecursiveTypeAlias { location, .. }
            | Diagnostic::NamespaceNotFound { location, .. }
            | Diagnostic::LiteralUsedAsName { location }
            | Diagnostic::UnexpectedNameKind { location, .. }
            | Diagnostic::TypeError { location, .. }
            | Diagnostic::FunctionTypeError { location, .. }
            | Diagnostic::FunctionArgCountMismatch { location, .. }
            | Diagnostic::FunctionParameterCountMismatch { location, .. }
            | Diagnostic::NoSuchFieldForType { location, .. }
            | Diagnostic::ConstructorMissingFields { location, .. }
            | Diagnostic::ConstructorNotAStruct { location, .. }
            | Diagnostic::DuplicateField { second_location: location, .. }
            | Diagnostic::CannotMatchOnType { location, .. }
            | Diagnostic::UnreachableCase { location, .. }
            | Diagnostic::MissingCases { location, .. }
            | Diagnostic::MissingManyCases { location, .. }
            | Diagnostic::InvalidRangeInPattern { location, .. }
            | Diagnostic::InvalidPattern { location }
            | Diagnostic::OrPatternBindingMismatch { location, .. }
            | Diagnostic::OrInIrrefutablePattern { location }
            | Diagnostic::TypeMustBeKnownMemberAccess { location }
            | Diagnostic::ConstructorExpectedFoundType { location, .. }
            | Diagnostic::CoherentImplNotGeneral { location, .. }
            | Diagnostic::CoherentImplMisplaced { location, .. }
            | Diagnostic::DuplicateCoherentImpl { location, .. }
            | Diagnostic::DropImplWithParameters { location }
            | Diagnostic::ImplicitNotAVariable { location }
            | Diagnostic::NoImplicitFound { location, .. }
            | Diagnostic::MultipleImplicitsFound { location, .. }
            | Diagnostic::AmbiguousImplicit { location, .. }
            | Diagnostic::TopLevelImplicitTypeAnnotationRequired { location }
            | Diagnostic::ExpectedTypeKind { location, .. }
            | Diagnostic::ExpectedKind { location, .. }
            | Diagnostic::MultipleEffectRowVariables { location }
            | Diagnostic::ReturnNotInFunction { location }
            | Diagnostic::IntegerTooLarge { location, .. }
            | Diagnostic::Unimplemented { location, .. }
            | Diagnostic::TypeAnnotationNeeded { location, .. }
            | Diagnostic::NotAType { location, .. }
            | Diagnostic::UseOfMovedValue { location, .. }
            | Diagnostic::MoveInRepeatedContext { location, .. }
            | Diagnostic::MoveOfAmbiguousBinding { location, .. }
            | Diagnostic::MoveOutOfReferenceCapture { location, .. }
            | Diagnostic::MoveOutOfFn { location, .. }
            | Diagnostic::CallOfUnownedOnceFn { location, .. }
            | Diagnostic::ReferenceToMovedValue { location, .. }
            | Diagnostic::UseOfInvalidatedReference { location, .. }
            | Diagnostic::InvalidatedInRepeatedContext { location, .. }
            | Diagnostic::PlacesMayAlias { location, .. }
            | Diagnostic::MutatedByHandler { location, .. }
            | Diagnostic::MutatedByReentry { location, .. }
            | Diagnostic::UndeclaredOperationMutation { location, .. }
            | Diagnostic::ParBorrowConflict { location, .. }
            | Diagnostic::AccessWhileParBorrowed { location, .. }
            | Diagnostic::ParBorrowOutlivesPlace { location, .. }
            | Diagnostic::ParBorrowInLoop { location, .. }
            | Diagnostic::ParBorrowByRepeatedFunction { location, .. }
            | Diagnostic::ParBorrowByAnotherArgument { location, .. }
            | Diagnostic::AbilityTypeCantBeUsed { location, .. }
            | Diagnostic::HoleCantBeUsed { location, .. }
            | Diagnostic::ParFunctionParameters { location, .. }
            | Diagnostic::ParBorrowNotAllowed { location, .. }
            | Diagnostic::ParFunctionNotSend { location, .. }
            | Diagnostic::ParFunctionMutates { location, .. }
            | Diagnostic::DefaultHoleCantBeUsed { location, .. }
            | Diagnostic::ImmPlaceForMutParameter { location, .. }
            | Diagnostic::RequiredTypeParameterAfterDefault { location, .. }
            | Diagnostic::MissingExplicitPlace { location, .. }
            | Diagnostic::ImplicitOmitsHoleTypeArgument { location, .. }
            | Diagnostic::TraitConstructedOutsideImpl { location, .. }
            | Diagnostic::TraitMethodEnvironment { location, .. }
            | Diagnostic::ImplParameterNotCopy { location, .. }
            | Diagnostic::CannotWidenDictionaryEffects { location, .. }
            | Diagnostic::AmbiguousElidedPlace { location, .. }
            | Diagnostic::FreeVarsInTypeConstructor { location, .. }
            | Diagnostic::EffectOperationMustBeFunction { location, .. }
            | Diagnostic::EffectOperationWithEffectClause { location, .. }
            | Diagnostic::HandlerMissingMethods { location, .. }
            | Diagnostic::HandlerDuplicateMethod { second_location: location, .. }
            | Diagnostic::HandlerCrossEffect { location, .. }
            | Diagnostic::AssignToImmutable { location, .. }
            | Diagnostic::AssignThroughImmutableReference { location, .. }
            | Diagnostic::AssignThroughPointer { location, .. }
            | Diagnostic::MutableReferenceToImmutable { location, .. }
            | Diagnostic::ConfusingOperatorAfterBody { operator_location: location, .. }
            | Diagnostic::ResumeUsedAsValue { location, .. }
            | Diagnostic::ResumeOutlivesHandlers { location, .. }
            | Diagnostic::ResumeOutlivesCapture { location, .. }
            | Diagnostic::OwnedCaptureEscapes { location, .. }
            | Diagnostic::EscapingReference { location, .. } => location,
        }
    }

    /// An optional secondary message for additional information
    pub fn note(&self) -> Option<(&Location, String)> {
        match self {
            Diagnostic::ParserExpected { location, hint: Some(hint), .. } => Some((location, hint.to_string())),
            Diagnostic::DuplicateCoherentImpl { first_location, .. } => {
                Some((first_location, "the first impl is here".to_string()))
            },
            Diagnostic::PubWithArguments { location } => Some((location, Hint::PubOnOwnLine.to_string())),
            Diagnostic::UseOfMovedValue { name, location: _, moved_in }
            | Diagnostic::ReferenceToMovedValue { name, location: _, moved_in } => {
                let message = format!("{} was previously moved here", color_name(name));
                Some((moved_in, message))
            },
            Diagnostic::MoveOutOfReferenceCapture { name, exit: Some(exit), .. } => {
                let (location, exit) = match exit {
                    CaptureExit::Return(location) => (location, "returning here"),
                    CaptureExit::Unwind(location) => (location, "this, which may unwind"),
                };
                Some((location, format!("{} must be assigned again before {exit}", color_name(name))))
            },
            Diagnostic::UseOfInvalidatedReference { name, location: _, invalidated_at, reentry } => {
                let how = match reentry {
                    true => "if a handler calls this closure again while this call is suspended",
                    false => "by this mutation",
                };
                Some((invalidated_at, format!("{} may be invalidated {how}", place_or(name, "it"))))
            },
            Diagnostic::InvalidatedInRepeatedContext { name, location: _, invalidated_at, .. } => {
                let message = format!("{} may be invalidated by this mutation", color_name(name));
                Some((invalidated_at, message))
            },
            Diagnostic::MutatedByHandler { mutated_at, .. } => {
                Some((mutated_at, "the handler mutates it here".to_string()))
            },
            Diagnostic::AccessWhileParBorrowed { access: ParAccess::Use, borrowed_at, .. } => {
                Some((borrowed_at, "a `par` function borrows it mutably here, and may run in parallel".to_string()))
            },
            Diagnostic::ParBorrowConflict { borrowed_at, .. }
            | Diagnostic::AccessWhileParBorrowed { borrowed_at, .. } => {
                Some((borrowed_at, "a `par` function borrows it here, and may run in parallel".to_string()))
            },
            Diagnostic::NoImplicitFound { suggestions, .. } if !suggestions.is_empty() => {
                let first = color_name(&suggestions[0].qualified_path);
                let message = match suggestions.len() {
                    1 => format!("did you mean to import {first}?"),
                    2 => {
                        let second = color_name(&suggestions[1].qualified_path);
                        format!("did you mean to import {first} or {second}?")
                    },
                    n => {
                        let second = color_name(&suggestions[1].qualified_path);
                        format!("did you mean to import {first} or {second}? (or {} more)", n - 2)
                    },
                };
                Some((&suggestions[0].location, message))
            },
            Diagnostic::HandlerDuplicateMethod { name, first_location, .. } => {
                let message = format!("{} was previously handled here", color_name(name));
                Some((first_location, message))
            },
            Diagnostic::ConfusingOperatorAfterBody { body_kind, body_location, .. } => {
                let kind = body_kind.description();
                Some((body_location, format!("this is where the {kind} body ends")))
            },
            Diagnostic::TypeError { function_environments_differ: true, location, .. } => {
                Some((location, SEPARATE_CLOSURES_NOTE.to_string()))
            },
            Diagnostic::FunctionTypeError { part, actual, expected, location, .. }
                if part.is_between_closures(actual, expected) =>
            {
                Some((location, SEPARATE_CLOSURES_NOTE.to_string()))
            },
            Diagnostic::TypeError { kind: TypeErrorKind::Effects, actual, expected, location, .. }
            | Diagnostic::FunctionTypeError { part: FunctionPart::Effects, actual, expected, location, .. }
                if requires_ambient_effect(actual, expected) =>
            {
                let message = "Ambient effects come from a function type written without a `can` or `pure` clause";
                Some((location, message.to_string()))
            },
            Diagnostic::RecursiveType { typ: _, location } => Some((
                location,
                "Declare the type as `shared` or wrap each instance in a pointer type like `Rc`".to_string(),
            )),
            Diagnostic::UnusedName { name: _, location } => {
                Some((location, "Prefix the name with `_` to silence this warning".to_string()))
            },
            Diagnostic::UnusedResult { typ: _, location } => {
                Some((location, "Bind the result to `_` to silence this warning".to_string()))
            },
            Diagnostic::DuplicateField { first_location, .. } => {
                Some((first_location, "Originally used here".to_string()))
            },
            Diagnostic::ResumeOutlivesHandlers { handle, .. } => {
                let note = format!(
                    "this {} performs other effects, so its {} has to stay within the function or {} handling them",
                    color_keyword("handle"),
                    color_keyword("resume"),
                    color_keyword("handle"),
                );
                Some((handle, note))
            },
            Diagnostic::ResumeOutlivesCapture { name, declared_at, .. } => {
                let note = format!(
                    "{} is only valid until the end of this scope, and resuming runs code which refers to it",
                    color_name(name)
                );
                Some((declared_at, note))
            },
            Diagnostic::OwnedCaptureEscapes { capture, captured_at, .. } => {
                Some((captured_at, format!("{} is captured by value here", color_name(capture))))
            },
            Diagnostic::EscapingReference { name, declared_at, .. } => {
                let message = if let Some(name) = name {
                    format!("{} is only valid until the end of this scope", color_name(name))
                } else {
                    "this value is only valid until the end of this scope".to_string()
                };
                Some((declared_at, message))
            },
            Diagnostic::ImplParameterNotCopy { typ: _, location } => {
                Some((location, "This restriction is temporary!".to_string()))
            },
            Diagnostic::FunctionQualifiedByType { name: _, location } => {
                Some((location, "Functions are stored in modules, not types".to_string()))
            },
            Diagnostic::ArgumentTypeMustBeKnown { name: _, location } => Some((
                location,
                "The first argument's type is unknown so its source module was not searched".to_string(),
            )),
            _ => None,
        }
    }

    pub fn display<'a>(&'a self, show_color: bool, compiler: &'a Db) -> DiagnosticDisplay {
        DiagnosticDisplay { diagnostic: self, compiler, show_color }
    }

    fn format(&self, f: &mut Formatter, show_color: bool, compiler: &Db) -> std::fmt::Result {
        let location = self.location();
        let message = self.message();
        let kind = self.kind();
        let note = self.note();

        let start = location.span.start;
        let file = location.file_id.get(compiler);
        writeln!(
            f,
            "{}:{}:{}",
            os_agnostic_display_path(&file.path, show_color),
            start.line_number,
            start.column_number
        )?;

        // When the note is in another file, render the main block normally and emit
        // the note as a trailing standalone line.
        let inline_note = note.as_ref().filter(|(loc, _)| loc.file_id == location.file_id);
        let blocks = line_blocks(location, inline_note.map(|(loc, _)| *loc));
        let digit_len = blocks.iter().map(|b| b.end).max().unwrap_or(1).ilog10() as usize + 1;

        for (i, block) in blocks.iter().enumerate() {
            if i > 0 {
                // Pads '...' with spaces if needed, or truncates a dot or two
                writeln!(f, "{:digit_len$} | ", &"..."[..digit_len.min(3)])?;
            }
            for line_no in block.clone() {
                let main = (start.line_number == line_no).then(|| (location.span, &message));
                let note_span =
                    inline_note.and_then(|(loc, msg)| (loc.span.start.line_number == line_no).then(|| (loc.span, msg)));
                output_source_line(&file, line_no as usize, digit_len, main, note_span, show_color, kind, f)?;
            }
        }

        if let Some((_, msg)) = note.as_ref().filter(|(loc, _)| loc.file_id != location.file_id) {
            write_trailing_note(f, digit_len, msg, show_color)?;
        }
        Ok(())
    }
}

/// The suffix making `name` possessive
fn possessive(name: &str) -> &'static str {
    if name.ends_with("s") { "'" } else { "'s" }
}

fn color_type(s: &str) -> ColoredString {
    s.color(TYPE_COLOR)
}

/// The name of a place a `par` function borrows, or a description of one which has no name
fn borrowed_place(place: &Option<String>) -> String {
    place_or(place, "A place")
}

/// The name of a place, or `unnamed` if it has none
fn place_or(place: &Option<String>, unnamed: &str) -> String {
    place.as_deref().map_or(unnamed.to_string(), |place| color_name(place).to_string())
}

fn color_name(s: &str) -> ColoredString {
    s.color(NAME_COLOR)
}

fn color_constant(s: &str) -> ColoredString {
    s.color(CONSTANT_COLOR)
}

fn color_keyword(s: &str) -> ColoredString {
    s.color(KEYWORD_COLOR)
}

/// Emit a `= note: <msg>` line for a note whose location is in a different file
/// than the primary diagnostic.
fn write_trailing_note(f: &mut Formatter, digit_len: usize, msg: &str, show_color: bool) -> std::fmt::Result {
    writeln!(f, "{:digit_len$} = {} {}", "", DiagnosticKind::Note.marker(show_color), msg)
}

/// Given a location, return the line numbers to display the code for
fn lines_to_display(location: &Location) -> std::ops::Range<u32> {
    location.span.start.line_number.saturating_sub(1).max(1)..location.span.start.line_number + 2
}

/// Compute the line blocks to display. Returns 1 merged block if ranges
/// intersect or there's no note, or 2 blocks in source order if disjoint.
fn line_blocks(main_loc: &Location, note_loc: Option<&Location>) -> Vec<std::ops::Range<u32>> {
    let main = lines_to_display(main_loc);
    let Some(note_loc) = note_loc else {
        return vec![main];
    };
    let note = lines_to_display(note_loc);

    if main.start <= note.end && note.start <= main.end {
        vec![main.start.min(note.start)..main.end.max(note.end)]
    } else if note.start < main.start {
        vec![note, main]
    } else {
        vec![main, note]
    }
}

const MAX_LINE_WIDTH: usize = 100;

/// "\t// error:" roughly 9 chars minimum (1-space tab + "note" kind)
/// to 19 char maximum (8-space tab + "warning" kind)
const APPROX_COMMENT_OVERHEAD: usize = 15;

/// Convert a span to a `(start_column, end_column)` range clamped to the line length
fn span_to_columns(span: Span, line_len: usize) -> (usize, usize) {
    let start = span.start.column_number.max(1) as usize - 1;
    let len = (span.end.byte_index - span.start.byte_index).min(line_len - start);
    (start, start + len)
}

const SEPARATE_CLOSURES_NOTE: &str = "Separate closures are not equal because they may capture different data";

const KEYWORD_COLOR: Color = Color::Cyan;
const TYPE_COLOR: Color = Color::Blue;
const CONSTANT_COLOR: Color = Color::BrightMagenta;
const NAME_COLOR: Color = Color::Magenta;

/// Map a lexer token to a syntax highlight color.
fn syntax_color(token: &Token, snippet: &str) -> Option<Color> {
    match token {
        Token::TypeName(_) | Token::IntegerType(_) | Token::FloatType(_) => Some(TYPE_COLOR),

        Token::StringLiteral(_)
        | Token::CharLiteral(_)
        | Token::IntegerLiteral(..)
        | Token::FloatLiteral(..)
        | Token::BooleanLiteral(_)
        | Token::UnitLiteral => Some(CONSTANT_COLOR),

        _ if lookup_keyword(snippet).is_some() => Some(KEYWORD_COLOR),
        _ => None,
    }
}

/// Write `text` with syntax highlighting when `show_color` is true, otherwise plain.
fn write_syntax_highlighted(text: &str, show_color: bool, f: &mut Formatter) -> std::fmt::Result {
    if !show_color {
        return write!(f, "{text}");
    }

    let mut last_end = 0;
    for (token, span) in Lexer::new(text) {
        if matches!(token, Token::EndOfInput | Token::Newline | Token::Indent | Token::Unindent) {
            continue;
        }
        let start = span.start.byte_index;
        let end = span.end.byte_index.min(text.len());
        // Gaps between tokens are whitespace (or comments)
        if start > last_end {
            let text = &text[last_end..start];
            write_whitespace(text, f)?;
        }
        let snippet = &text[start..end];
        // Dim unhighlighted source text so error messages stand out against it
        let snippet =
            syntax_color(&token, snippet).map(|color| snippet.color(color)).unwrap_or_else(|| snippet.bright_black());
        write!(f, "{snippet}")?;
        last_end = end;
    }
    // Print any remaining whitespace
    if last_end < text.len() {
        write_whitespace(&text[last_end..], f)?;
    }
    Ok(())
}

fn write_whitespace(text: &str, f: &mut Formatter) -> std::fmt::Result {
    // Whitespace can contain comments that were ignored by the parser.
    // Highlight comments in bright_black.
    // TODO: Is avoiding unnecessary color codes for just whitespace worth the check here?
    if !text.chars().all(|c| c.is_whitespace()) { write!(f, "{}", text.bright_black()) } else { write!(f, "{text}") }
}

/// Write the source line with colored segments. Main span color takes priority over note.
fn write_colored_line(
    line: &str, main_range: Option<(usize, usize)>, note_range: Option<(usize, usize)>, show_color: bool,
    kind: DiagnosticKind, f: &mut Formatter,
) -> std::fmt::Result {
    let mut bounds = vec![0, line.len()];
    if let Some((s, e)) = main_range {
        bounds.extend([s, e]);
    }
    if let Some((s, e)) = note_range {
        bounds.extend([s, e]);
    }
    bounds.sort();
    bounds.dedup();

    for pair in bounds.windows(2) {
        let range = pair[0]..pair[1];
        let segment = &line[range.clone()];

        if range_contains(main_range, range.start, range.end) {
            let styled = kind.color(segment, show_color);
            write!(f, "{}", if show_color { styled.underline() } else { styled })?;
        } else if range_contains(note_range, range.start, range.end) {
            let styled = DiagnosticKind::Note.color(segment, show_color);
            write!(f, "{}", if show_color { styled.underline() } else { styled })?;
        } else {
            write_syntax_highlighted(segment, show_color, f)?;
        }
    }
    Ok(())
}

/// Write `^^^` / `---` indicators for no-color mode, aligned under the source line
fn write_no_color_indicator(
    digit_len: usize, main_range: Option<(usize, usize)>, note_range: Option<(usize, usize)>, f: &mut Formatter,
) -> std::fmt::Result {
    let end = main_range.map_or(0, |(_, e)| e).max(note_range.map_or(0, |(_, e)| e));
    let indicator: String = (0..end)
        .map(|i| {
            if range_contains(main_range, i, i + 1) {
                '^'
            } else if range_contains(note_range, i, i + 1) {
                '-'
            } else {
                ' '
            }
        })
        .collect();
    writeln!(f, "{:digit_len$} | {}", "", indicator.trim_end())
}

/// Format a message comment: ` // error: <message>`
fn format_message_comment(kind: DiagnosticKind, message: &str, show_color: bool) -> String {
    let comment = if show_color { "//".bright_black() } else { "//".into() };
    format!("\t{comment} {} {message}", kind.marker(show_color))
}

/// Write a message comment on its own line, aligned to the source indentation.
/// Uses blank padding instead of a line number.
fn write_overflow_message(
    digit_len: usize, indent: usize, kind: DiagnosticKind, message: &str, show_color: bool, f: &mut Formatter,
) -> std::fmt::Result {
    let comment = if show_color { "//".bright_black() } else { "//".into() };
    writeln!(f, "{:digit_len$} | {:indent$}{comment} {} {message}", "", "", kind.marker(show_color))
}

/// Outputs a formatted source line to the formatter (`line_no` is 1-indexed).
///
/// If `main`/`note` are set, their spans are highlighted and their messages
/// shown as comments. These comments are inline if they fit within [MAX_LINE_WIDTH],
/// otherwise they're on the line above.
fn output_source_line(
    file: &SourceFile, line_no: usize, digit_len: usize, main: Option<(Span, &String)>, note: Option<(Span, &String)>,
    show_color: bool, kind: DiagnosticKind, f: &mut Formatter,
) -> std::fmt::Result {
    let line = file.contents.lines().nth(line_no.saturating_sub(1)).unwrap_or("");
    if line.is_empty() && main.is_none() && note.is_none() {
        return Ok(());
    }

    let main_range = main.map(|(span, _)| span_to_columns(span, line.len()));
    let note_range = note.map(|(span, _)| span_to_columns(span, line.len()));

    if main_range.is_none() && note_range.is_none() {
        write!(f, "{line_no:digit_len$} | ")?;
        write_syntax_highlighted(line, show_color, f)?;
        return writeln!(f);
    }

    let messages = collect_messages(main, note, kind);
    let inline = messages_fit_inline(digit_len, line, &messages);

    if !inline {
        let indent = line.len() - line.trim_start().len();
        for (msg_kind, text) in &messages {
            write_overflow_message(digit_len, indent, *msg_kind, text, show_color, f)?;
        }
    }

    write!(f, "{line_no:digit_len$} | ")?;
    write_colored_line(line, main_range, note_range, show_color, kind, f)?;

    if inline {
        for (msg_kind, text) in &messages {
            write!(f, "{}", format_message_comment(*msg_kind, text, show_color))?;
        }
    }
    writeln!(f)?;

    if !show_color {
        write_no_color_indicator(digit_len, main_range, note_range, f)?;
    }
    Ok(())
}

/// Collect the diagnostic messages to display for a source line
fn collect_messages<'a>(
    main: Option<(Span, &'a String)>, note: Option<(Span, &'a String)>, kind: DiagnosticKind,
) -> Vec<(DiagnosticKind, &'a str)> {
    let mut messages = Vec::new();
    if let Some((_, msg)) = main {
        messages.push((kind, msg.as_str()));
    }
    if let Some((_, msg)) = note {
        messages.push((DiagnosticKind::Note, msg.as_str()));
    }
    messages
}

/// Compute the length of a string, ignoring ANSI escape sequences.
fn visible_len(s: &str) -> usize {
    let mut len = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c == 'm' {
                    break;
                }
            }
        } else {
            len += 1;
        }
    }
    len
}

/// Check whether all message comments fit inline on the source line.
/// Multiple messages are never inlined together to keep each on its own line.
fn messages_fit_inline(digit_len: usize, line: &str, messages: &[(DiagnosticKind, &str)]) -> bool {
    if messages.len() > 1 {
        return false;
    }
    let prefix_len = digit_len + 3; // "{line_no} | "
    let suffix_len: usize = messages.iter().map(|(_, m)| visible_len(m) + APPROX_COMMENT_OVERHEAD).sum();
    prefix_len + line.len() + suffix_len <= MAX_LINE_WIDTH
}

/// True if the given range is `Some` and fully contains `[start, end)`
fn range_contains(range: Option<(usize, usize)>, start: usize, end: usize) -> bool {
    range.is_some_and(|(s, e)| start >= s && end <= e)
}

#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticKind {
    Error,
    Warning,
    Note,
}

impl DiagnosticKind {
    fn marker(self, show_color: bool) -> ColoredString {
        match self {
            DiagnosticKind::Error => self.color("error:", show_color),
            DiagnosticKind::Warning => self.color("warning:", show_color),
            DiagnosticKind::Note => self.color("note:", show_color),
        }
    }

    /// Color the given string in either the error, warning, or note color
    fn color(self, msg: &str, show_color: bool) -> ColoredString {
        match (show_color, self) {
            (false, _) => msg.normal(),
            (_, DiagnosticKind::Error) => msg.red(),
            (_, DiagnosticKind::Warning) => msg.yellow(),
            (_, DiagnosticKind::Note) => msg.purple(),
        }
    }
}

/// Format the path in an OS-agnostic way. By default rust uses "/" on Unix
/// and "\" on windows as the path separator. This makes testing more
/// difficult and isn't needed for error reporting so we implement our own
/// path-Displaying here that is roughly the same as printing Unix paths.
fn os_agnostic_display_path(path: &std::path::Path, show_color: bool) -> ColoredString {
    let mut ret = String::new();

    for (i, component) in path.components().enumerate() {
        use std::path::Component;

        // Use / as the separator regardless of the host OS so
        // we can use the same tests for Linux/Mac/Windows
        if i != 0 && ret != "/" {
            ret += "/";
        }

        ret += match component {
            Component::CurDir => ".",
            Component::Normal(s) => s.to_str().expect("Path contains invalid utf-8"),
            Component::ParentDir => "..",
            Component::Prefix(_) => "",
            Component::RootDir => "/",
        }
    }

    if show_color { ret.italic() } else { ret.normal() }
}

pub struct DiagnosticDisplay<'a> {
    diagnostic: &'a Diagnostic,
    compiler: &'a Db,
    show_color: bool,
}

impl std::fmt::Display for DiagnosticDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.diagnostic.format(f, self.show_color, self.compiler)
    }
}

/// Check the entire program, collecting all diagnostics
pub(crate) fn check_all(_: &CheckAll, compiler: &DbHandle) {
    incremental::enter_query();
    incremental::println(format_args!("Checking the entire program"));

    let crates = GetCrateGraph.get(compiler);

    // Built first so rayon workers aren't all blocked on them while they run their own par_iter
    for crate_id in crates.keys() {
        TypeCheckDependencyGraph(*crate_id).get(compiler);
    }

    crates.par_iter().for_each(|(_, crate_)| {
        crate_.source_files().par_iter().for_each(|(_, file)| CheckFile(*file).get(compiler));
    });

    incremental::exit_query();
}

/// Run every check which reports diagnostics for one file
pub(crate) fn check_file(context: &CheckFile, compiler: &DbHandle) {
    incremental::enter_query();
    incremental::println(format_args!("Checking {:?}", context.0));
    let parse = Parse(context.0).get(compiler);

    parse.cst.top_level_items.par_iter().for_each(|item| {
        TypeCheck(item.id).get(compiler);
    });

    ValidateExports(context.0).get(compiler);
    CheckImports(context.0).get(compiler);
    incremental::exit_query();
}

pub fn collect_all_diagnostics(compiler: &mut Db) -> BTreeSet<Diagnostic> {
    compiler.get_accumulated_uncached(CheckAll)
}
