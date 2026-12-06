//! The flat form each definition is built in while walking the syntax tree. It is made of basic
//! blocks which can be jumped to before they are filled in. A block's steps are already Mir
//! expressions, missing only the expression after them, which is filled in when the blocks are
//! nested.
use rustc_hash::FxHashMap;

use crate::{
    mir::{self, Callee, DefinitionKind, Expr, ExprId, HandlerCase, Prim, Type, Value, Var, types::DefinitionId},
    parser::cst::Name,
    vecmap::VecMap,
};

#[derive(Default)]
pub(super) struct FlatProgram {
    pub(super) definitions: FxHashMap<DefinitionId, Definition>,

    /// Any extern symbols used but not defined in this [FlatProgram]
    pub(super) externals: FxHashMap<DefinitionId, mir::Extern>,
}

impl FlatProgram {
    pub(super) fn extend(mut self, other: FlatProgram) -> FlatProgram {
        self.definitions.extend(other.definitions);
        self.externals.extend(other.externals);
        self
    }

    /// Remove any externals which are also present in the definitions
    pub(super) fn remove_internal_externs(mut self) -> Self {
        self.externals.retain(|k, _| !self.definitions.contains_key(k));
        self
    }
}

pub(super) struct Definition {
    /// Holds the variables of the definition and the expressions of its steps
    pub(super) out: mir::Definition,

    /// The entry block is first
    pub(super) blocks: VecMap<BlockId, Block>,

    /// The resume parameter and how it is used, if this is a handler case
    pub(super) resume: Option<(Var, mir::ResumeUse)>,
}

id!(BlockId);

impl BlockId {
    pub(super) const ENTRY: BlockId = BlockId(0);
}

#[derive(Default)]
pub(super) struct Block {
    pub(super) parameters: Vec<Var>,
    pub(super) steps: Vec<Step>,
    pub(super) terminator: Option<Terminator>,
}

pub(super) enum Step {
    /// An [Expr::Let] or [Expr::Call]. A call which unwinds continues at its unwind block.
    Expr {
        expr: ExprId,
        unwind: Option<BlockId>,
    },

    Handle {
        handle: HandleStep,
        unwind: Option<BlockId>,
    },
}

/// `result = handle callee(arguments) | cases` where the first argument is the capability
pub(super) struct HandleStep {
    pub(super) result: Var,
    pub(super) capability: Var,
    pub(super) callee: Callee,
    pub(super) arguments: Vec<Value>,
    pub(super) cases: Vec<HandlerCase>,
}

pub(super) enum Terminator {
    Jump(BlockId, Option<Value>),
    /// The end is the block expected to merge the branches
    If {
        condition: Value,
        then: BlockId,
        else_: BlockId,
        end: BlockId,
    },
    /// Each case's value is stored as raw bits, of which only those within the width of the matched
    /// value's type count, since a negative case is stored sign-extended
    Switch {
        value: Value,
        cases: Vec<(u64, BlockId)>,
        default: BlockId,
        end: BlockId,
    },
    Unreachable,
    Return(Value),
    /// The value of a global which is not a function
    Result(Value),
    /// Unwind out of the definition with this argument
    Unwind(Value),
}

impl Definition {
    pub(super) fn new(name: Name, id: DefinitionId, generic_count: u32, typ: Type) -> Definition {
        let out = mir::Definition::new(name, id, DefinitionKind::Function, generic_count, typ);
        let mut blocks = VecMap::default();
        blocks.push(Block::default());
        Definition { out, blocks, resume: None }
    }

    /// True if this is a global value rather than a function. A global may still branch, such as
    /// for a match or a handle, and its type may be a function.
    pub(super) fn is_global(&self) -> bool {
        self.blocks.values().any(|block| matches!(block.terminator, Some(Terminator::Result(_))))
    }

    pub(super) fn kind(&self) -> DefinitionKind {
        if let Some((_, resume_use)) = self.resume {
            DefinitionKind::HandlerCase(resume_use)
        } else if self.is_global() {
            DefinitionKind::Global
        } else {
            DefinitionKind::Function
        }
    }

    /// Binds the value at the end of the block. What follows the binding is filled in once the
    /// blocks are nested.
    pub(super) fn push(&mut self, block: BlockId, value: Prim, typ: Type) -> Value {
        let var = self.out.new_var(typ);
        self.push_step(block, Expr::Let { var, value, rest: self.out.body });
        Value::Var(var)
    }

    pub(super) fn push_call(&mut self, block: BlockId, callee: Callee, arguments: Vec<Value>, typ: Type) -> Value {
        let result = self.out.new_var(typ);
        self.push_step(
            block,
            Expr::Call { result, callee, arguments, unwind: None, unwinds_if: None, rest: self.out.body },
        );
        Value::Var(result)
    }

    fn push_step(&mut self, block: BlockId, expr: Expr) {
        let expr = self.out.push(expr);
        self.blocks[block].steps.push(Step::Expr { expr, unwind: None });
    }
}

impl Terminator {
    pub(super) fn jump(target: BlockId, argument: Value) -> Self {
        Terminator::Jump(target, Some(argument))
    }

    pub(super) fn if_(condition: Value, then: BlockId, else_: BlockId, end: BlockId) -> Self {
        Terminator::If { condition, then, else_, end }
    }

    /// Invokes the given function on each block this may jump to
    pub(super) fn for_each_successor(&self, mut f: impl FnMut(BlockId)) {
        match self {
            Terminator::Jump(target, _) => f(*target),
            Terminator::If { then, else_, .. } => {
                f(*then);
                f(*else_);
            },
            Terminator::Switch { cases, default, .. } => {
                cases.iter().for_each(|(_, target)| f(*target));
                f(*default);
            },
            Terminator::Unreachable | Terminator::Return(_) | Terminator::Result(_) | Terminator::Unwind(_) => (),
        }
    }
}

impl Step {
    pub(super) fn unwind(&self) -> Option<BlockId> {
        match self {
            Step::Expr { unwind, .. } | Step::Handle { unwind, .. } => *unwind,
        }
    }
}
