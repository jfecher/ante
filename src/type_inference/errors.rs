use colored::Colorize;
use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::Location,
    parser::{
        cst::Expr,
        ids::{ExprId, NameId, PathId, PatternId, TopLevelId},
    },
    type_inference::{
        TypeChecker,
        types::{FunctionType, NO_CLOSURE_ENV_STRING, ONCE_STRING, PURE_ROW_STRING, Type, UNKNOWN_TYPE_STRING},
    },
};

/// Different kinds of type errors.
/// All of these boil down to "expected {expected}, but found {actual}" but each
/// variant carries more contextual information on the location of this error.
/// E.g. "then-clause of type {expected} does not match the else-clause's type of {actual}"
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum TypeErrorKind {
    /// A general type error with no specific verbage
    General,
    /// `expr : Type` where `Type` does not match the inferred type of `expr`
    TypeAnnotationMismatch,
    /// if's `else` type (actual) does not match its `then` type (expected)
    Else,
    /// match branch type (actual) does not match the type of the first branch (expected)
    MatchBranch,
    /// `if` is used without an `else` so it always returns Unit, but a non-Unit return was expected
    IfStatement,
    /// A lambda is used where a type other than a function (actual) is expected
    Lambda,
    /// A function call argument with the given 0-based index
    CallArgument { index: usize },
    /// The return type of a function call (actual) does not match the
    /// type expected by the surrounding context (expected)
    CallReturn,
    /// `main` defined with a type other than `fn Unit -> Unit`
    MainFn,
    /// Effects other than those in `IO` were used in `main`
    MainEffects,
    /// A name is bound (actual) with a type conflicting with a previous binding (expected)
    NameAlreadyBound,
    /// A pattern's type (actual) does not match the type of the value being matched (expected)
    Pattern,
    /// A called expression's type (actual) does not match the function type it is called as (expected)
    Callee,
    /// A function body's type (actual) does not match the function's return type (expected)
    FunctionBody,
    /// An if/while condition (actual) is not a Bool (expected)
    Condition,
    /// A constructor field value (actual) does not match the field's declared type (expected)
    ConstructorField,
    /// An effect operation's type (actual) does not match its handler pattern (expected)
    EffectPattern,
    /// A compound assignment operator's type (actual) does not match its operand types (expected)
    CompoundOperator,
    /// An assigned value (actual) does not match the assignment target's type (expected)
    Assignment,
    /// A returned value (actual) does not match the enclosing function's return type (expected)
    Return,
    /// An array literal element (actual) does not match the array's element type (expected)
    ArrayElement,
    /// A call performs an effect (actual) not permitted by the enclosing function's effects clause (expected)
    Effects,
}

impl TypeErrorKind {
    pub fn message(self, actual_type: &str, expected_type: &str) -> String {
        let actual = actual_type.blue();
        let expected = expected_type.blue();
        match self {
            TypeErrorKind::General => format!("Expected {expected} but found {actual}"),
            TypeErrorKind::TypeAnnotationMismatch => {
                format!("Type annotation {expected} does not match the inferred type {actual}")
            },
            TypeErrorKind::Else => {
                format!("Then branch's type of {expected} does not match the else branch's type {actual}")
            },
            TypeErrorKind::MatchBranch => format!(
                "This match branch has type {actual} which does not match the first branch's type of {expected}"
            ),
            TypeErrorKind::IfStatement => {
                format!("This `if` has no `else` so it always returns {actual}, but {expected} was expected instead")
            },
            TypeErrorKind::Lambda => {
                format!("This is a function but {} {actual} was expected", article(actual_type))
            },
            TypeErrorKind::CallArgument { index } => {
                format!("Argument {} has type {actual} but {expected} was expected", index + 1)
            },
            TypeErrorKind::CallReturn => {
                format!("This function call returns {actual} but {expected} was expected")
            },
            TypeErrorKind::MainFn => {
                format!("{} here has type {actual} but it should always have type {expected}", "main".purple())
            },
            TypeErrorKind::MainEffects => {
                format!("{} here uses {actual} but it should only use {expected}", "main".purple())
            },
            TypeErrorKind::NameAlreadyBound => {
                format!("This is bound to type {actual} here but was previously bound to type {expected}")
            },
            TypeErrorKind::Pattern => {
                format!("This pattern has type {actual} but the matched value has type {expected}")
            },
            TypeErrorKind::Callee => {
                format!("This is called as a function but it has type {actual}")
            },
            TypeErrorKind::FunctionBody => {
                format!("The body of this function has type {actual} but it is expected to return {expected}")
            },
            TypeErrorKind::Condition => {
                format!("Conditions must have type {expected} but this condition has type {actual}")
            },
            TypeErrorKind::ConstructorField => {
                format!("This field value has type {actual} but the field is declared with type {expected}")
            },
            TypeErrorKind::EffectPattern => {
                format!("This handler pattern has type {expected} but the effect operation has type {actual}")
            },
            TypeErrorKind::Effects => {
                effects_message("This", actual_type, expected_type, format!("only {expected} is allowed here"))
            },
            TypeErrorKind::CompoundOperator => {
                format!("This operator has type {actual} but its operands require it to have type {expected}")
            },
            TypeErrorKind::Assignment => {
                format!("Cannot assign a value of type {actual} to a target of type {expected}")
            },
            TypeErrorKind::Return => {
                format!("This returns a value of type {actual} but the enclosing function returns {expected}")
            },
            TypeErrorKind::ArrayElement => {
                format!("This array element has type {actual} but {expected} was expected")
            },
        }
    }

    /// How to refer to a function which caused a type error of this kind
    fn function_subject(self) -> String {
        match self {
            TypeErrorKind::CallArgument { index } => format!("Argument {}", index + 1),
            TypeErrorKind::CallReturn => "The function returned by this call".to_string(),
            TypeErrorKind::MainFn => "main".purple().to_string(),
            TypeErrorKind::Pattern => "This constructor".to_string(),
            TypeErrorKind::EffectPattern => "This effect operation".to_string(),
            TypeErrorKind::CompoundOperator => "This operator".to_string(),
            _ => "This function".to_string(),
        }
    }

    /// True if the expected function type of this kind of error is built from the arguments
    /// written at a call or pattern, leaving the callee's own type to say how many it takes
    pub(super) fn is_call(self) -> bool {
        matches!(
            self,
            TypeErrorKind::Callee
                | TypeErrorKind::Pattern
                | TypeErrorKind::EffectPattern
                | TypeErrorKind::CompoundOperator
        )
    }
}

/// A part of a function type which can differ from the same part of another
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum FunctionPart {
    /// The parameter with the given 0-based index
    Parameter(usize),
    Once,
    Environment,
    ReturnType,
    Effects,
}

impl FunctionPart {
    pub(super) fn of(self, function: &FunctionType) -> &Type {
        match self {
            FunctionPart::Parameter(index) => &function.parameters[index].typ,
            FunctionPart::Once => &function.once,
            FunctionPart::Environment => &function.environment,
            FunctionPart::ReturnType => &function.return_type,
            FunctionPart::Effects => &function.effects,
        }
    }

    /// Describes a function whose `actual_type` for this part differs from the `expected_type`.
    /// `kind` is the kind of type error the function as a whole would otherwise cause.
    pub fn message(self, kind: TypeErrorKind, actual_type: &str, expected_type: &str) -> String {
        let subject = kind.function_subject();
        let actual = actual_type.blue();
        let expected = expected_type.blue();
        match self {
            FunctionPart::Parameter(index) => {
                format!("{subject}'s parameter {} has type {actual} but {expected} was expected", index + 1)
            },
            FunctionPart::Once => {
                let once_fn = "once fn".cyan();
                let fn_ = "fn".cyan();
                if expected_type == ONCE_STRING {
                    format!("{subject} is a {fn_} but a {once_fn} was expected")
                } else {
                    format!("{subject} is a {once_fn} but a {fn_}, which may be called more than once, was expected")
                }
            },
            FunctionPart::Environment => {
                if expected_type == NO_CLOSURE_ENV_STRING {
                    format!("{subject} is a closure but it is expected to be a free function")
                } else if actual_type == NO_CLOSURE_ENV_STRING {
                    format!("{subject} is a free function but it is expected to be a closure")
                } else {
                    format!("{subject} is a different closure than the one expected")
                }
            },
            FunctionPart::ReturnType => {
                format!("{subject} returns {actual} but {} {expected} was expected", article(expected_type))
            },
            // Two rows can hold the same effects in different slots, so the expected row isn't described as a limit
            FunctionPart::Effects => {
                let expectation = format!("it is expected to perform {expected}");
                effects_message(&subject, actual_type, expected_type, expectation)
            },
        }
    }

    /// True if this is a mismatch between the environments of two closures
    pub fn is_between_closures(self, actual_type: &str, expected_type: &str) -> bool {
        self == FunctionPart::Environment
            && actual_type != NO_CLOSURE_ENV_STRING
            && expected_type != NO_CLOSURE_ENV_STRING
    }
}

/// Describes `subject` performing the effects `actual` where `expected` is required.
/// `expectation` describes the expected effects when both rows name some.
fn effects_message(subject: &str, actual: &str, expected: &str, expectation: String) -> String {
    let performed = if actual == UNKNOWN_TYPE_STRING { "effects".normal() } else { actual.blue() };
    match (actual, expected) {
        (PURE_ROW_STRING, UNKNOWN_TYPE_STRING) => {
            format!("{subject} performs no effects but an ambient effect is required")
        },
        (PURE_ROW_STRING, _) => format!("{subject} performs no effects but {} is required", expected.blue()),
        (_, PURE_ROW_STRING) => format!("{subject} can perform {performed} but no effects are allowed here"),
        (_, UNKNOWN_TYPE_STRING) => format!("{subject} can perform {performed} but that is not allowed here"),
        _ => format!("{subject} can perform {performed} but {expectation}"),
    }
}

/// True if a pure `actual` row was found where the `expected` row holds only ambient effects
pub fn requires_ambient_effect(actual: &str, expected: &str) -> bool {
    actual == PURE_ROW_STRING && expected == UNKNOWN_TYPE_STRING
}

/// The indefinite article for a type. A leading U is read as in Unit and U32.
fn article(typ: &str) -> &'static str {
    match typ.chars().next() {
        Some('a' | 'e' | 'i' | 'o' | 'A' | 'E' | 'I' | 'O') => "an",
        _ => "a",
    }
}

pub(super) trait Locateable {
    fn locate(&self, context: &TypeChecker) -> Location;
}

impl Locateable for Location {
    fn locate(&self, _: &TypeChecker) -> Location {
        self.clone()
    }
}

impl Locateable for ExprId {
    fn locate(&self, context: &TypeChecker) -> Location {
        let mut id = *self;
        while let Expr::Sequence(items) = context.resolved_expr(id).as_ref()
            && let Some(last) = items.last()
        {
            id = last.expr;
        }
        context.current_extended_context().expr_location(id)
    }
}

impl Locateable for PatternId {
    fn locate(&self, context: &TypeChecker) -> Location {
        context.current_extended_context().pattern_location(*self)
    }
}

impl Locateable for PathId {
    fn locate(&self, context: &TypeChecker) -> Location {
        context.current_extended_context().path_location(*self)
    }
}

impl Locateable for NameId {
    fn locate(&self, context: &TypeChecker) -> Location {
        context.current_extended_context().name_location(*self)
    }
}

impl Locateable for TopLevelId {
    fn locate(&self, context: &TypeChecker) -> Location {
        let (_, context, _) = &context.item_contexts[self];
        context.location().clone()
    }
}
