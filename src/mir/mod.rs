//! Mir is Ante's intermediate representation in continuation-passing style with second-class
//! continuations. Everything between type checking and code generation works on it.
//!
//! A definition's body is an [Expr]. This is a tree of bindings which always ends by transferring
//! control, either by jumping to a continuation or by diverging. Continuations are never values.
//! There are four kinds of continuation.
//! - A function's return point is [ContId::RETURN]. Jumping to it returns the argument, and a call
//!   whose result is passed straight to it is a tail call.
//! - A local continuation introduced by [Expr::LetCont] is a join point after a branch, or a loop
//!   header when it is jumped to from its own body.
//! - A function's unwind point is [ContId::UNWIND]. Jumping to it returns as well, but tells each
//!   caller to unwind in turn until the handle expression being exited is reached.
//! - A handler case has extra return points.
//!
//! Since they are never values, no continuation is allocated at runtime. Each one is a label or a
//! return address. The one exception is the resume of a [ResumeUse::Value] handler case, which is
//! a coroutine.
//!
//! The nesting of [Expr::LetCont] also gives each definition its structured control flow. A join
//! continuation holds the code after an if, and a loop continuation is a while loop.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::{parser::cst::Name, vecmap::VecMap};

use named::TypeTable;

pub(crate) use types::{
    AtomicOrdering, AtomicRmwOp, DefinitionId, EffectKey, Extern, FloatConstant, FunctionType, GenericBindings,
    IntConstant, MAX_ALIGNMENT, NamedType, PrimitiveType, Type, TypeId, TypeKind,
};

// Defined ahead of the modules so they can use it too
macro_rules! id {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub(crate) struct $name(u32);

        impl From<$name> for usize {
            fn from(value: $name) -> usize {
                value.0 as usize
            }
        }

        impl From<usize> for $name {
            fn from(value: usize) -> Self {
                Self(value as u32)
            }
        }
    };
}

pub(crate) mod builder;
mod closures;
mod coroutine;
pub(crate) mod cycles;
mod display;
mod edit;
pub(crate) mod evidence;
mod existentialization;
mod frames;
mod globals;
pub(crate) mod handlers;
mod inline;
mod local_handlers;
mod lower_evidence;
mod monomorphize;
pub(crate) mod named;
pub(crate) mod pipeline;
pub(crate) mod resolve;
mod rows;
mod simplify;
pub(crate) mod types;
mod unwind;
#[cfg(debug_assertions)]
mod validation;
mod variants;
mod zero_sized;

#[derive(Default)]
pub(crate) struct Program {
    pub(crate) definitions: FxHashMap<DefinitionId, Definition>,

    /// Any extern symbols used but not defined in this [Program]
    pub(crate) externals: FxHashMap<DefinitionId, Extern>,

    /// The body of each named type
    pub(crate) types: TypeTable,
}

/// What a handler case does with its resume. The type checker decides this from the source
/// alone, and it alone decides how the case and its handle are compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeUse {
    /// No case of the handle uses resume as a value. Each case only calls it directly, at most
    /// once. The body of the handle runs as an ordinary call on the current stack.
    Scoped,
    /// This case is like [ResumeUse::Scoped], but another case of the same handle is a
    /// [ResumeUse::Value], so the body runs in a coroutine
    Driven,
    /// The case uses resume as a value which may be stored or captured. The body of the handle
    /// runs in a coroutine, which the resume value owns.
    Value,
}

impl ResumeUse {
    /// True if the body of the case's handle runs in a coroutine
    pub(crate) fn in_coroutine(self) -> bool {
        self != ResumeUse::Scoped
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefinitionKind {
    Function,

    /// A value computed once. It has no parameters and its body jumps to [ContId::RETURN] with
    /// the value.
    Global,

    /// One case of a handle expression. Besides the operation's arguments it is given two
    /// continuations.
    /// - [ContId::RETURN] resumes the code which performed the operation. Jumping to it is a
    ///   resume in tail position, so a case which only ever does this is an ordinary function.
    /// - [ContId::EXIT] leaves the handle expression with the given result. Whatever is between
    ///   the code performing the operation and the handle is unwound first.
    ///
    /// A resume which is not in tail position is a [Callee::Resume] call, and [Prim::ReifyResume]
    /// binds resume as a value for a case which is not [ResumeUse::Scoped].
    HandlerCase(ResumeUse),
}

#[derive(Clone)]
pub(crate) struct Definition {
    pub(crate) name: Name,
    pub(crate) id: DefinitionId,
    pub(crate) kind: DefinitionKind,

    /// The number of generic type arguments of this definition
    pub(crate) generic_count: u32,

    /// The type of this definition when used as a value
    pub(crate) typ: Type,

    pub(crate) parameters: Vec<Var>,
    pub(crate) body: ExprId,

    pub(crate) vars: VecMap<Var, VarInfo>,
    pub(crate) conts: VecMap<ContId, Cont>,
    pub(crate) exprs: VecMap<ExprId, Expr>,
}

#[derive(Clone)]
pub(crate) struct VarInfo {
    pub(crate) typ: Type,

    /// The name of the source variable this holds, if any
    pub(crate) name: Option<Name>,
}

id!(Var);
id!(ContId);
id!(ExprId);

impl ContId {
    /// Every definition's return continuation
    pub(crate) const RETURN: ContId = ContId(0);

    /// Every definition's unwind continuation. Its argument is a pointer identifying the handle
    /// expression being exited
    pub(crate) const UNWIND: ContId = ContId(1);

    /// The continuation of a handler case which leaves its handle expression with a result
    pub(crate) const EXIT: ContId = ContId(2);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Value {
    /// Erased before code generation along with every other zero-sized value
    Unit,
    Bool(bool),
    Char(char),
    Integer(IntConstant),
    Float(FloatConstant),
    Var(Var),

    /// A global, often a function
    Definition(DefinitionId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContKind {
    /// Given to the definition by its caller, so it has no body
    Parameter,
    Join,

    /// A continuation which is jumped to from within its own body
    Loop,
}

#[derive(Clone)]
pub(crate) struct Cont {
    pub(crate) kind: ContKind,
    pub(crate) parameters: Vec<Var>,

    /// None only for [ContKind::Parameter]
    pub(crate) body: Option<ExprId>,
}

#[derive(Clone)]
pub(crate) enum Expr {
    /// `let var = value; rest`
    Let {
        var: Var,
        value: Prim,
        rest: ExprId,
    },

    /// Defines each continuation, in scope of the rest expression and of each other's bodies
    LetCont {
        conts: Vec<ContId>,
        rest: ExprId,
    },

    /// `let result = callee(arguments); rest`
    ///
    /// The continuation of a call is the rest expression with the result as its parameter. It is
    /// written inline since a call's continuation is only ever used by that call.
    ///
    /// If the callee unwinds by jumping to its [ContId::UNWIND], control goes to the unwind
    /// continuation instead, with the same argument. This is where the caller drops what it owns
    /// before unwinding further. A call without one is expected not to unwind unless it is a tail
    /// call. A tail call's result is returned as is, so the caller's own caller then sees it
    /// unwinding.
    ///
    /// Once zero-sized values are erased, a call to a function which returns nothing binds a
    /// result of type [Type::UNIT] which nothing uses.
    Call {
        result: Var,
        callee: Callee,
        arguments: Vec<Value>,
        unwind: Option<ContId>,
        rest: ExprId,
    },

    Jump {
        cont: ContId,
        arguments: Vec<Value>,
    },

    If {
        condition: Value,
        then: ExprId,
        else_: ExprId,
    },

    /// Each case's value is stored as raw bits. Only the bits within the width of the matched
    /// value's type count, and a negative case is stored sign-extended.
    Switch {
        value: Value,
        cases: Vec<(u64, ExprId)>,
        default: ExprId,
    },

    /// Runs the body with a variable bound to the capability of the handled effect. This is a
    /// tuple holding one function per operation, each of which runs the matching case. The result
    /// of the handle is whatever is passed to the exit continuation, by the body or by one of the
    /// cases.
    ///
    /// The frame points to an uninitialized stack slot for the result, and identifies this
    /// handle. A case exits by storing its result there and unwinding with the frame as the
    /// argument. The body unwinds to the landing, which catches that by jumping to the exit
    /// continuation with the stored result if the argument is the frame, and by unwinding further
    /// otherwise.
    Handle {
        capability: Var,
        frame: Value,
        landing: ContId,
        further: ContId,
        cases: Vec<HandlerCase>,
        body: ExprId,
        exit: ContId,
    },

    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Callee {
    Function(Value),

    /// A closure value, whose function is called with its environment as an additional last
    /// argument
    Closure(Value),

    /// A resume which is not in tail position, only within a [DefinitionKind::HandlerCase].
    /// It returns the result of the handle expression once the resumed code finishes.
    Resume,
}

impl Callee {
    pub(crate) fn new(function: Value, is_closure: bool) -> Callee {
        if is_closure { Callee::Closure(function) } else { Callee::Function(function) }
    }

    /// The called value and whether it is a closure, or None for [Callee::Resume]
    pub(crate) fn function(self) -> Option<(Value, bool)> {
        match self {
            Callee::Function(function) => Some((function, false)),
            Callee::Closure(closure) => Some((closure, true)),
            Callee::Resume => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HandlerCase {
    pub(crate) effect_op: DefinitionId,

    /// A closure of a [DefinitionKind::HandlerCase] definition
    pub(crate) handler: Value,
}

/// A single item given to a [Prim::MakeEvidence]. Items are added to the resulting evidence in order.
#[derive(Debug, Clone)]
pub(crate) enum EvidenceItem {
    /// The capability for this key's effect
    Capability(EffectKey, Value),
    /// Copies every slot of this evidence value into the new evidence
    Splice(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BinaryOp {
    AddInt,
    OverflowingAddInt,
    /// Like [BinaryOp::AddInt] but exits the program on overflow
    TrappingAddInt,
    AddFloat,
    SubInt,
    OverflowingSubInt,
    TrappingSubInt,
    SubFloat,
    MulInt,
    OverflowingMulInt,
    TrappingMulInt,
    MulFloat,
    DivSigned,
    DivUnsigned,
    DivFloat,
    ModSigned,
    ModUnsigned,
    ModFloat,
    LessSigned,
    LessUnsigned,
    LessFloat,
    EqInt,
    EqFloat,
    BitwiseAnd,
    BitwiseOr,
    BitwiseXor,
    BitwiseShl,
    BitwiseShr,
}

/// The destination type of each conversion is the type of the variable it is bound to
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum UnaryOp {
    BitwiseNot,
    SignExtend,
    ZeroExtend,
    SignedToFloat,
    UnsignedToFloat,
    FloatToSigned,
    FloatToUnsigned,
    FloatPromote,
    FloatDemote,
    Truncate,
    Deref,
    /// Reinterpret a value as another type which is no larger than the original
    Transmute,
}

/// A primitive operation which always continues to the next expression
#[derive(Debug, Clone)]
pub(crate) enum Prim {
    Binary(BinaryOp, Value, Value),
    Unary(UnaryOp, Value),

    MakeTuple(Vec<Value>),
    MakeArray(Vec<Value>),
    /// Embed an immutable byte array into the binary and return a pointer to it
    MakeBytes(Vec<u8>),
    IndexTuple {
        tuple: Value,
        index: u32,
    },

    PackClosure {
        function: Value,
        environment: Value,
    },
    ClosureEnvironment(Value),

    /// Retrieves the capability for the effect of the key from the slot of the evidence which
    /// comes after the prefix.
    LookupEvidence {
        evidence: Value,
        key: EffectKey,
        prefix: Type,
    },
    /// Retrieves the evidence for the row generic of the evidence which comes after the prefix
    RestEvidence {
        evidence: Value,
        prefix: Type,
    },
    MakeEvidence(Vec<EvidenceItem>),
    /// Copies each capability the evidence points to, giving [TypeKind::Capabilities] for its type
    ReadCapabilities(Value),
    /// Evidence pointing to each capability held by the [TypeKind::Capabilities] the pointer points to
    EvidenceInto(Value),

    /// A stack slot holding the value, marked immutable if it is never stored to afterward
    StackAlloc {
        value: Value,
        immutable: bool,
    },
    StackAllocUninit(Type),
    /// Allocate a runtime number of bytes on the stack with the maximum alignment
    StackAllocBytes(Value),
    /// A pointer to immutable static storage holding the value of the global definition
    GlobalAddress(DefinitionId),
    MemCopy {
        destination: Value,
        source: Value,
        size: Value,
    },
    PointerOffset {
        pointer: Value,
        offset: Value,
    },
    /// Heap-allocate and store a shared value, returning its pointer
    AllocShared(Value),
    Store {
        pointer: Value,
        value: Value,
    },
    GetFieldPtr {
        struct_ptr: Value,
        struct_type: Type,
        index: u32,
    },

    Instantiate(DefinitionId, Arc<GenericBindings>),
    /// The value of the given external symbol, such as the C function puts
    Extern(String),
    SizeOf(Type),
    ArrayLen(Type),

    AtomicLoad {
        pointer: Value,
        ordering: AtomicOrdering,
    },
    AtomicStore {
        pointer: Value,
        value: Value,
        ordering: AtomicOrdering,
    },
    AtomicRmw {
        op: AtomicRmwOp,
        pointer: Value,
        value: Value,
        ordering: AtomicOrdering,
    },
    AtomicCmpxchg {
        pointer: Value,
        expected: Value,
        desired: Value,
        success: AtomicOrdering,
        failure: AtomicOrdering,
    },

    /// The resume of a [DefinitionKind::HandlerCase] as a function value
    ReifyResume,

    /// A pointer to the thread-local marker which is set while a function returns in order to
    /// unwind. It is ante_abort_target in the runtime.
    UnwindMarker,

    /// A value which is never read, for where one is required anyway, such as what a function
    /// returns while it unwinds
    Undefined,
}

impl Definition {
    /// An empty definition. Its [ContId::RETURN] and [ContId::UNWIND] are declared, as is
    /// [ContId::EXIT] for a handler case, but its body still has to be set.
    pub(crate) fn new(name: Name, id: DefinitionId, kind: DefinitionKind, generic_count: u32, typ: Type) -> Self {
        let mut conts = VecMap::default();
        let parameter = || Cont { kind: ContKind::Parameter, parameters: Vec::new(), body: None };
        assert_eq!(conts.push(parameter()), ContId::RETURN);
        assert_eq!(conts.push(parameter()), ContId::UNWIND);
        if matches!(kind, DefinitionKind::HandlerCase(_)) {
            assert_eq!(conts.push(parameter()), ContId::EXIT);
        }
        let mut exprs = VecMap::default();
        let body = exprs.push(Expr::Unreachable);
        Definition {
            name,
            id,
            kind,
            generic_count,
            typ,
            parameters: Vec::new(),
            body,
            vars: VecMap::default(),
            conts,
            exprs,
        }
    }

    pub(crate) fn parameter_types(&self) -> Vec<Type> {
        self.parameters.iter().map(|parameter| self.vars[*parameter].typ).collect()
    }

    pub(crate) fn is_global(&self) -> bool {
        self.kind == DefinitionKind::Global
    }

    pub(crate) fn is_handler_case(&self) -> bool {
        matches!(self.kind, DefinitionKind::HandlerCase(_))
    }

    pub(crate) fn new_var(&mut self, typ: Type) -> Var {
        self.vars.push(VarInfo { typ, name: None })
    }

    pub(crate) fn new_cont(&mut self, kind: ContKind, parameters: Vec<Var>) -> ContId {
        self.conts.push(Cont { kind, parameters, body: None })
    }

    pub(crate) fn push(&mut self, expr: Expr) -> ExprId {
        self.exprs.push(expr)
    }

    /// The type of a variable or constant. This is None for a [Value::Definition], whose type is
    /// found in the [Program].
    pub(crate) fn local_type(&self, value: &Value) -> Option<Type> {
        Some(match value {
            Value::Unit => Type::UNIT,
            Value::Bool(_) => Type::BOOL,
            Value::Char(_) => Type::CHAR,
            Value::Integer(constant) => Type::int(constant.kind()),
            Value::Float(constant) => Type::float(constant.kind()),
            Value::Var(var) => self.vars[*var].typ,
            Value::Definition(_) => return None,
        })
    }
}

impl Program {
    /// Runs f on each definition in parallel
    pub(crate) fn for_each_definition_mut(&mut self, f: impl Fn(&mut Definition) + Sync) {
        use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};
        self.definitions.par_iter_mut().for_each(|(_, definition)| f(definition));
    }

    /// The definitions which are only ever called directly by name, and never from within a
    /// loop. Unlike a closure or trait method, which may turn out to run once per iteration of a
    /// loop once inlined, inlining one of these only saves a call per call site.
    pub(crate) fn called_outside_loops(&self) -> rustc_hash::FxHashSet<DefinitionId> {
        let mut called = rustc_hash::FxHashSet::default();
        let mut excluded = rustc_hash::FxHashSet::default();
        for definition in self.definitions.values() {
            let mut in_loop = VecMap::filled(definition.exprs.len(), false);
            for cont in definition.conts.values() {
                let (ContKind::Loop, Some(body)) = (cont.kind, cont.body) else { continue };
                // A marked expression's nested ones are too, which keeps nested loops linear
                let mut stack = vec![body];
                while let Some(expr) = stack.pop() {
                    if !std::mem::replace(&mut in_loop[expr], true) {
                        definition.for_each_nested_expr(expr, |nested| stack.push(nested));
                    }
                }
            }
            for expr in definition.reachable_exprs() {
                let mut callee = match &definition.exprs[expr] {
                    Expr::Call { callee: Callee::Function(Value::Definition(id)), .. } => {
                        let calls = if in_loop[expr] { &mut excluded } else { &mut called };
                        calls.insert(*id);
                        Some(*id)
                    },
                    Expr::Let { value: Prim::Instantiate(id, _), .. } => {
                        excluded.insert(*id);
                        None
                    },
                    _ => None,
                };
                definition.exprs[expr].for_each_value(|value| match value {
                    Value::Definition(id) if callee == Some(*id) => callee = None,
                    Value::Definition(id) => _ = excluded.insert(*id),
                    _ => (),
                });
            }
        }
        called.retain(|id| !excluded.contains(id));
        called
    }
}

impl Definition {
    /// Invoke f on each type in this definition
    pub(crate) fn for_each_type_mut(&mut self, mut f: impl FnMut(&mut Type)) {
        f(&mut self.typ);
        self.vars.values_mut().for_each(|var| f(&mut var.typ));
        for expr in self.exprs.values_mut() {
            match expr {
                Expr::Let { value, .. } => value.for_each_type_mut(&mut f),
                _ => (),
            }
        }
    }

    /// Invoke f on each type this definition mentions
    pub(crate) fn for_each_type(&self, mut f: impl FnMut(&Type)) {
        f(&self.typ);
        self.vars.values().for_each(|var| f(&var.typ));
        for expr in self.exprs.values() {
            match expr {
                Expr::Let { value, .. } => value.for_each_type(&mut f),
                _ => (),
            }
        }
    }

    /// How many times each variable is used among exprs
    pub(crate) fn use_counts(&self, exprs: &[ExprId]) -> VecMap<Var, u32> {
        let mut uses = VecMap::filled(self.vars.len(), 0);
        for expr in exprs {
            self.exprs[*expr].for_each_value(|value| {
                if let Value::Var(var) = value {
                    uses[*var] += 1;
                }
            });
        }
        uses
    }

    /// Drops what control cannot reach, then renumbers the variables so that only those still in
    /// use are kept. The variables of a continuation nothing jumps to any more are dropped with it.
    pub(crate) fn compact_all(&mut self) {
        self.compact();
        for cont in self.conts.values_mut() {
            if cont.body.is_none() && cont.kind != ContKind::Parameter {
                cont.parameters.clear();
            }
        }

        let old_vars = std::mem::take(&mut self.vars);
        let mut new_ids: VecMap<Var, Option<Var>> = VecMap::filled(old_vars.len(), None);
        let mut renumber = |var: &mut Var| {
            *var = *new_ids[*var].get_or_insert_with(|| self.vars.push(old_vars[*var].clone()));
        };
        self.parameters.iter_mut().for_each(&mut renumber);
        for cont in self.conts.values_mut() {
            cont.parameters.iter_mut().for_each(&mut renumber);
        }
        for expr in self.exprs.values_mut() {
            if let Some(var) = expr.bound_var_mut() {
                renumber(var);
            }
            expr.for_each_value_mut(|value| {
                if let Value::Var(var) = value {
                    renumber(var);
                }
            });
        }
    }

    /// Drops each expression which is no longer reachable, and each [Expr::LetCont] left
    /// without continuations. Passes which rewrite an expression in place leave these behind.
    pub(crate) fn compact(&mut self) {
        let (mut reachable, live) = self.reachable();
        self.keep_conts(&live);
        let is_empty = |expr: &Expr| matches!(expr, Expr::LetCont { conts, .. } if conts.is_empty());
        if reachable.len() == self.exprs.len() && !self.exprs.values().any(is_empty) {
            return;
        }
        // What an expression is once the empty expressions leading to it are skipped
        let skip_empty = |exprs: &VecMap<ExprId, Expr>, mut expr: ExprId| {
            while let Expr::LetCont { conts, rest } = &exprs[expr]
                && conts.is_empty()
            {
                expr = *rest;
            }
            expr
        };
        reachable.retain(|expr| !is_empty(&self.exprs[*expr]));
        let mut new_ids = VecMap::filled(self.exprs.len(), None);
        for (index, expr) in reachable.iter().enumerate() {
            let numbered_before = new_ids[*expr].replace(ExprId::from(index)).is_some();
            assert!(!numbered_before, "`{}` shares an expression between two others", self.name);
        }
        let new_id = |exprs: &VecMap<ExprId, Expr>, expr: ExprId| new_ids[skip_empty(exprs, expr)].unwrap();

        let mut exprs = VecMap::default();
        for old in &reachable {
            let mut expr = std::mem::replace(&mut self.exprs[*old], Expr::Unreachable);
            expr.sub_exprs_mut(|sub| *sub = new_id(&self.exprs, *sub));
            exprs.push(expr);
        }
        self.body = new_id(&self.exprs, self.body);
        for cont in self.conts.values_mut() {
            cont.body = cont.body.and_then(|body| new_ids[skip_empty(&self.exprs, body)]);
        }
        self.exprs = exprs;
    }
}

// The `&` and `&mut` visitors share these so their variant lists can't drift apart
macro_rules! visit_expr_values {
    ($expr:expr, $f:ident, $prim_visit:ident) => {
        match $expr {
            Expr::Let { value, .. } => value.$prim_visit($f),
            Expr::Call { callee, arguments, .. } => {
                match callee {
                    Callee::Function(function) | Callee::Closure(function) => $f(function),
                    Callee::Resume => (),
                }
                arguments.into_iter().for_each($f);
            },
            Expr::Jump { arguments, .. } => arguments.into_iter().for_each($f),
            Expr::If { condition: value, .. } | Expr::Switch { value, .. } => $f(value),
            Expr::Handle { frame, cases, .. } => {
                $f(frame);
                cases.into_iter().for_each(|HandlerCase { handler, .. }| $f(handler));
            },
            Expr::LetCont { .. } | Expr::Unreachable => (),
        }
    };
}

macro_rules! visit_prim_values {
    ($prim:expr, $f:ident) => {
        match $prim {
            Prim::Binary(_, a, b)
            | Prim::PackClosure { function: a, environment: b }
            | Prim::PointerOffset { pointer: a, offset: b }
            | Prim::Store { pointer: a, value: b }
            | Prim::AtomicStore { pointer: a, value: b, .. }
            | Prim::AtomicRmw { pointer: a, value: b, .. } => {
                $f(a);
                $f(b);
            },
            Prim::Unary(_, a)
            | Prim::IndexTuple { tuple: a, .. }
            | Prim::ClosureEnvironment(a)
            | Prim::LookupEvidence { evidence: a, .. }
            | Prim::RestEvidence { evidence: a, .. }
            | Prim::ReadCapabilities(a)
            | Prim::EvidenceInto(a)
            | Prim::StackAlloc { value: a, .. }
            | Prim::StackAllocBytes(a)
            | Prim::AllocShared(a)
            | Prim::GetFieldPtr { struct_ptr: a, .. }
            | Prim::AtomicLoad { pointer: a, .. } => $f(a),
            Prim::MakeTuple(values) | Prim::MakeArray(values) => values.into_iter().for_each($f),
            Prim::MakeEvidence(items) => items.into_iter().for_each(|item| match item {
                EvidenceItem::Capability(_, value) | EvidenceItem::Splice(value) => $f(value),
            }),
            Prim::MemCopy { destination, source, size } => {
                $f(destination);
                $f(source);
                $f(size);
            },
            Prim::AtomicCmpxchg { pointer, expected, desired, .. } => {
                $f(pointer);
                $f(expected);
                $f(desired);
            },
            Prim::MakeBytes(_)
            | Prim::StackAllocUninit(_)
            | Prim::GlobalAddress(_)
            | Prim::Instantiate(..)
            | Prim::Extern(_)
            | Prim::SizeOf(_)
            | Prim::ArrayLen(_)
            | Prim::ReifyResume
            | Prim::UnwindMarker
            | Prim::Undefined => (),
        }
    };
}

macro_rules! visit_prim_types {
    ($prim:expr, $f:ident, $iter:ident, |$generics:ident| $instantiate:expr) => {
        match $prim {
            Prim::StackAllocUninit(typ) | Prim::SizeOf(typ) | Prim::ArrayLen(typ) => $f(typ),
            Prim::GetFieldPtr { struct_type, .. } => $f(struct_type),
            Prim::Instantiate(_, $generics) => $instantiate,
            Prim::LookupEvidence { key, prefix, .. } => {
                key.args.$iter().for_each(&mut *$f);
                $f(prefix);
            },
            Prim::RestEvidence { prefix, .. } => $f(prefix),
            Prim::MakeEvidence(items) => {
                for item in items {
                    if let EvidenceItem::Capability(key, _) = item {
                        key.args.$iter().for_each(&mut *$f);
                    }
                }
            },
            _ => (),
        }
    };
}

macro_rules! visit_sub_exprs {
    ($expr:expr, $f:ident) => {
        match $expr {
            Expr::Let { rest, .. } | Expr::Call { rest, .. } | Expr::LetCont { rest, .. } => $f(rest),
            Expr::If { then, else_, .. } => {
                $f(then);
                $f(else_);
            },
            Expr::Switch { cases, default, .. } => {
                cases.into_iter().for_each(|(_, body)| $f(body));
                $f(default);
            },
            Expr::Handle { body, .. } => $f(body),
            Expr::Jump { .. } | Expr::Unreachable => (),
        }
    };
}

impl Expr {
    /// The variable this expression binds for the expressions after it, if any
    pub(crate) fn bound_var(&self) -> Option<Var> {
        match self {
            Expr::Let { var, .. } | Expr::Call { result: var, .. } | Expr::Handle { capability: var, .. } => Some(*var),
            _ => None,
        }
    }

    /// The variable this expression binds, if any
    pub(crate) fn bound_var_mut(&mut self) -> Option<&mut Var> {
        match self {
            Expr::Let { var, .. } | Expr::Call { result: var, .. } | Expr::Handle { capability: var, .. } => Some(var),
            _ => None,
        }
    }

    /// The continuations control may go to from this expression itself
    pub(crate) fn conts_used(&self) -> [Option<ContId>; 3] {
        match self {
            Expr::Jump { cont, .. } => [Some(*cont), None, None],
            Expr::Call { unwind, .. } => [*unwind, None, None],
            Expr::Handle { landing, further, exit, .. } => [Some(*exit), Some(*landing), Some(*further)],
            _ => [None, None, None],
        }
    }

    /// Invoke f on each continuation this expression may transfer control to
    pub(crate) fn for_each_cont_mut(&mut self, mut f: impl FnMut(&mut ContId)) {
        match self {
            Expr::Jump { cont, .. } | Expr::Call { unwind: Some(cont), .. } => f(cont),
            Expr::Handle { landing, further, exit, .. } => {
                f(exit);
                f(landing);
                f(further);
            },
            _ => (),
        }
    }

    /// Invoke f on each expression this one leads to directly. This excludes the bodies of the
    /// continuations an [Expr::LetCont] defines.
    pub(crate) fn for_each_sub_expr(&self, mut f: impl FnMut(ExprId)) {
        let mut f = |expr: &ExprId| f(*expr);
        visit_sub_exprs!(self, f)
    }

    /// Invoke f on each expression this one leads to directly, which excludes the bodies of
    /// the continuations an [Expr::LetCont] defines
    pub(crate) fn sub_exprs_mut(&mut self, mut f: impl FnMut(&mut ExprId)) {
        visit_sub_exprs!(self, f)
    }
}

impl Definition {
    /// Invoke f on each expression directly nested in expr, including the bodies of the
    /// continuations it defines
    pub(crate) fn for_each_nested_expr(&self, expr: ExprId, mut f: impl FnMut(ExprId)) {
        self.exprs[expr].for_each_sub_expr(&mut f);
        if let Expr::LetCont { conts, .. } = &self.exprs[expr] {
            conts.iter().filter_map(|cont| self.conts[*cont].body).for_each(f);
        }
    }
}

impl Expr {
    /// True if this expression itself uses value
    pub(crate) fn uses(&self, value: Value) -> bool {
        let mut found = false;
        self.for_each_value(|used| found |= *used == value);
        found
    }

    /// Invoke f on each value this expression itself uses, not those of its sub-expressions
    pub(crate) fn for_each_value(&self, mut f: impl FnMut(&Value)) {
        let f = &mut f;
        visit_expr_values!(self, f, for_each_value)
    }

    /// Invoke f on each value this expression itself uses
    pub(crate) fn for_each_value_mut<'a>(&'a mut self, mut f: impl FnMut(&'a mut Value)) {
        let f = &mut f;
        visit_expr_values!(self, f, for_each_value_mut)
    }
}

impl Prim {
    pub(crate) fn is_stack_alloc(&self) -> bool {
        matches!(self, Prim::StackAlloc { .. } | Prim::StackAllocUninit(_) | Prim::StackAllocBytes(_))
    }

    /// True if this builds a value which a global can hold without anything running first
    pub(crate) fn is_constant(&self) -> bool {
        matches!(
            self,
            Prim::MakeTuple(_)
                | Prim::MakeArray(_)
                | Prim::MakeBytes(_)
                | Prim::Unary(UnaryOp::Transmute, _)
                | Prim::Extern(_)
                | Prim::AllocShared(_)
                | Prim::PackClosure { .. }
                | Prim::Instantiate(..)
                | Prim::Undefined
        )
    }

    /// True if this has no side effects, so it can be removed if its result is unused
    pub(crate) fn is_pure(&self) -> bool {
        use BinaryOp::{TrappingAddInt, TrappingMulInt, TrappingSubInt};
        match self {
            Prim::Binary(op, ..) => !matches!(op, TrappingAddInt | TrappingSubInt | TrappingMulInt),
            Prim::Unary(..)
            | Prim::IndexTuple { .. }
            | Prim::MakeTuple(_)
            | Prim::MakeArray(_)
            | Prim::MakeBytes(_)
            | Prim::MakeEvidence(_)
            | Prim::LookupEvidence { .. }
            | Prim::RestEvidence { .. }
            | Prim::ReadCapabilities(_)
            | Prim::EvidenceInto(_)
            | Prim::PackClosure { .. }
            | Prim::ClosureEnvironment(_)
            | Prim::Instantiate(..)
            | Prim::Extern(_)
            | Prim::SizeOf(_)
            | Prim::ArrayLen(_)
            | Prim::GlobalAddress(_)
            | Prim::PointerOffset { .. }
            | Prim::GetFieldPtr { .. }
            // A slot can't be read if nothing points to it
            | Prim::StackAlloc { .. }
            | Prim::StackAllocUninit(_)
            | Prim::UnwindMarker
            | Prim::Undefined => true,
            Prim::StackAllocBytes(_)
            | Prim::MemCopy { .. }
            | Prim::AllocShared(_)
            | Prim::Store { .. }
            | Prim::AtomicLoad { .. }
            | Prim::AtomicStore { .. }
            | Prim::AtomicRmw { .. }
            | Prim::AtomicCmpxchg { .. }
            | Prim::ReifyResume => false,
        }
    }

    /// Invoke f on each value this uses
    pub(crate) fn for_each_value_mut<'a>(&'a mut self, mut f: impl FnMut(&'a mut Value)) {
        let f = &mut f;
        visit_prim_values!(self, f)
    }

    /// Invoke f on each type this primitive holds, excluding the type of its result
    pub(crate) fn for_each_type_mut(&mut self, f: &mut impl FnMut(&mut Type)) {
        // Bindings are often shared with a copy of this definition, so they are only copied once
        // one of them changes
        visit_prim_types!(self, f, iter_mut, |generics| {
            for index in 0..generics.len() {
                let mut binding = generics[index];
                f(&mut binding);
                if binding != generics[index] {
                    Arc::make_mut(generics)[index] = binding;
                }
            }
        })
    }

    /// Invoke f on each type this primitive mentions
    pub(crate) fn for_each_type(&self, f: &mut impl FnMut(&Type)) {
        visit_prim_types!(self, f, iter, |generics| generics.iter().for_each(&mut *f))
    }

    /// Invoke f on each value this uses
    pub(crate) fn for_each_value(&self, mut f: impl FnMut(&Value)) {
        let f = &mut f;
        visit_prim_values!(self, f)
    }
}
