//! Turns the flat blocks of a finished definition into Mir. Each block becomes a continuation
//! nested in the block which dominates it, or is written in place when only one edge enters it.
use petgraph::{
    algo::dominators::simple_fast,
    graph::{DiGraph, NodeIndex},
};
use rustc_hash::{FxHashMap, FxHashSet};

use super::flat::{Block, BlockId, Definition, FlatProgram, HandleStep, Step, Terminator};
use crate::{
    iterator_extensions::mapvec,
    mir::{
        self, Callee, ContId, ContKind, Expr, ExprId, Prim, Value, Var,
        edit::{call_value, catch_at_frame},
        named::TypeTable,
        resolve::{Lets, Resolver},
        types::Type,
    },
    vecmap::VecMap,
};

impl FlatProgram {
    pub(crate) fn to_mir(self, types: TypeTable) -> mir::Program {
        use rayon::iter::{IntoParallelIterator, ParallelIterator};
        let definitions = self.definitions.into_par_iter().map(|(id, definition)| (id, definition.to_mir()));
        mir::Program { definitions: definitions.collect(), externals: self.externals, types }
    }
}

/// The dominator tree of a definition's reachable blocks
struct Dominators {
    /// Reachable blocks in reverse postorder
    order: Vec<BlockId>,
    /// The position of each reachable block in the reverse postorder
    order_index: VecMap<BlockId, usize>,
    /// The immediate dominator of each reachable block. The entry block is its own.
    immediate: VecMap<BlockId, Option<BlockId>>,
    predecessors: VecMap<BlockId, Vec<BlockId>>,
}

/// Returns the blocks a block may continue in. These are where its terminator jumps and where its
/// calls unwind to.
fn successors(block: &Block) -> Vec<BlockId> {
    let mut successors: Vec<BlockId> = block.steps.iter().filter_map(Step::unwind).collect();
    block.terminator.as_ref().expect("every block is terminated").for_each_successor(|block| successors.push(block));
    successors
}

impl Dominators {
    fn new(blocks: &VecMap<BlockId, Block>) -> Self {
        let count = blocks.len();
        let mut postorder = Vec::new();
        let mut visited = VecMap::filled(count, false);
        let mut stack = vec![(BlockId::ENTRY, successors(&blocks[BlockId::ENTRY]), 0)];
        visited[BlockId::ENTRY] = true;
        let mut predecessors = VecMap::filled(count, Vec::new());
        while let Some((block, block_successors, next)) = stack.last_mut() {
            let Some(successor) = block_successors.get(*next).copied() else {
                postorder.push(*block);
                stack.pop();
                continue;
            };
            *next += 1;
            predecessors[successor].push(*block);
            if !std::mem::replace(&mut visited[successor], true) {
                stack.push((successor, successors(&blocks[successor]), 0));
            }
        }
        postorder.reverse();

        let mut graph = DiGraph::<(), ()>::with_capacity(count, 0);
        (0..count).for_each(|_| _ = graph.add_node(()));
        let node = |block: BlockId| usize::from(block) as u32;
        for (block, block_predecessors) in predecessors.iter() {
            graph.extend_with_edges(block_predecessors.iter().map(|predecessor| (node(*predecessor), node(block))));
        }
        let dominators = simple_fast(&graph, NodeIndex::new(0));
        let mut immediate = VecMap::filled(count, None);
        for (block, dominator) in immediate.iter_mut() {
            let node = NodeIndex::new(usize::from(block));
            *dominator = dominators.immediate_dominator(node).map(|dominator| BlockId::from(dominator.index()));
        }
        immediate[BlockId::ENTRY] = Some(BlockId::ENTRY);
        let mut order_index = VecMap::filled(count, 0);
        for (index, block) in postorder.iter().enumerate() {
            order_index[*block] = index;
        }
        Dominators { order: postorder, order_index, immediate, predecessors }
    }

    fn dominates(&self, dominator: BlockId, mut block: BlockId) -> bool {
        while block != dominator {
            if block == BlockId::ENTRY {
                return false;
            }
            block = self.immediate[block].unwrap();
        }
        true
    }

    /// True if some edge into the block comes from a block it dominates. A dominator comes first in
    /// reverse postorder, so only a backward edge needs the dominator walk.
    fn is_loop_header(&self, block: BlockId) -> bool {
        self.predecessors[block].iter().any(|predecessor| {
            self.order_index[*predecessor] >= self.order_index[block] && self.dominates(block, *predecessor)
        })
    }
}

struct Nest<'a> {
    blocks: &'a VecMap<BlockId, Block>,
    out: mir::Definition,

    /// The continuation of each block which is not written inline where it is jumped to
    conts: FxHashMap<BlockId, ContId>,

    /// The blocks immediately dominated by each block
    children: VecMap<BlockId, Vec<BlockId>>,
}

impl Definition {
    fn to_mir(self) -> mir::Definition {
        let kind = self.kind();
        let flat = self.out;
        let mut out = mir::Definition::new(flat.name, flat.id, kind, flat.generic_count, flat.typ);
        (out.vars, out.exprs) = (flat.vars, flat.exprs);
        out.parameters = self.blocks[BlockId::ENTRY].parameters.clone();
        out.parameters.retain(|parameter| Some(*parameter) != self.resume.map(|(resume, _)| resume));

        let dominators = Dominators::new(&self.blocks);
        let mut children = VecMap::filled(self.blocks.len(), Vec::new());
        let mut conts = FxHashMap::default();
        for block in dominators.order.iter().copied().skip(1) {
            children[dominators.immediate[block].unwrap()].push(block);

            // A block which only one edge enters is written where it is jumped to
            let parameters = &self.blocks[block].parameters;
            if dominators.predecessors[block].len() > 1 || !parameters.is_empty() {
                let kind = if dominators.is_loop_header(block) { ContKind::Loop } else { ContKind::Join };
                conts.insert(block, out.new_cont(kind, parameters.clone()));
            }
        }

        let mut nest = Nest { blocks: &self.blocks, out, conts, children };
        nest.out.body = nest.block(BlockId::ENTRY);
        let mut out = nest.out;
        if let Some((resume, resume_use)) = self.resume {
            out.direct_resumes(resume, resume_use);
            out.resumes_to_returns();
        }
        out.prepare_tail_calls();
        out.compact();
        out
    }
}

impl mir::Definition {
    /// Makes each call of the resume parameter of this handler case a [Callee::Resume]. If the case
    /// uses resume as a value, it is instead bound by a [Prim::ReifyResume] and called like any
    /// closure.
    ///
    /// A case whose handle runs its body in a coroutine also drops resume wherever it does not call
    /// it, so it is bound as a value for that. In any other handle the type checker leaves resume
    /// to be called only.
    fn direct_resumes(&mut self, resume: Var, resume_use: mir::ResumeUse) {
        if resume_use != mir::ResumeUse::Value {
            let lets = Lets::new(self);
            let resolver = Resolver { definition: self, lets: &lets };
            let is_resume = |expr: &ExprId| {
                matches!(&self.exprs[*expr], Expr::Call { callee: Callee::Closure(closure), .. }
                    if resolver.resolve(*closure) == Value::Var(resume))
            };
            let resumes: Vec<ExprId> = self.reachable_exprs().into_iter().filter(is_resume).collect();
            for expr in resumes {
                let Expr::Call { callee, arguments, .. } = &mut self.exprs[expr] else { unreachable!() };
                *callee = Callee::Resume;
                // Outside a coroutine the handled code keeps the capabilities of its handle. In one,
                // the case passes its own evidence once it is lowered.
                arguments.truncate(1);
            }
        }
        if self.reachable_exprs().iter().any(|expr| self.exprs[*expr].uses(Value::Var(resume))) {
            assert!(
                resume_use != mir::ResumeUse::Scoped,
                "`resume` is used as a value in `{}`, which only calls it",
                self.name
            );
            self.body = self.push(Expr::Let { var: resume, value: Prim::ReifyResume, rest: self.body });
        }
    }
}

impl Nest<'_> {
    fn block(&mut self, id: BlockId) -> ExprId {
        let block = &self.blocks[id];
        let terminator = block.terminator.as_ref().unwrap();
        let mut expr = self.terminator(terminator);

        // The blocks this one dominates are in scope of everything which can jump to them when
        // defined around its terminator. The block merging the branches of the terminator goes first.
        let merge = match terminator {
            Terminator::If { end, .. } | Terminator::Switch { end, .. } => Some(*end),
            _ => None,
        };
        let mut children: Vec<BlockId> =
            self.children[id].iter().copied().filter(|child| self.conts.contains_key(child)).collect();
        children.sort_by_key(|child| Some(*child) != merge);

        // A continuation which one of this block's own calls unwinds to, directly or through
        // another continuation, has to be defined before that call rather than around the
        // terminator. It only uses what the function owned by then. Steps are searched in order, so
        // a block seen from an earlier step is not searched again.
        let mut needed_at: FxHashMap<BlockId, usize> = FxHashMap::default();
        let mut seen = FxHashSet::default();
        let steps = if children.is_empty() { &[][..] } else { &block.steps[..] };
        for (i, cleanup) in steps.iter().enumerate().filter_map(|(i, step)| Some((i, step.unwind()?))) {
            let mut stack = vec![cleanup];
            while let Some(reached) = stack.pop() {
                if !seen.insert(reached) || needed_at.contains_key(&reached) {
                    continue;
                }
                if children.contains(&reached) {
                    needed_at.insert(reached, i);
                }
                stack.extend(successors(&self.blocks[reached]));
            }
        }
        children.retain(|child| !needed_at.contains_key(child));
        expr = self.define_blocks(&children, expr);

        for (i, step) in block.steps.iter().enumerate().rev() {
            expr = self.step(step, expr);
            let mut needed: Vec<BlockId> =
                needed_at.iter().filter(|(_, at)| **at == i).map(|(block, _)| *block).collect();
            needed.sort();
            expr = self.define_blocks(&needed, expr);
        }
        expr
    }

    /// Defines the continuation of each of the given blocks around the rest of the expression
    fn define_blocks(&mut self, blocks: &[BlockId], rest: ExprId) -> ExprId {
        if blocks.is_empty() {
            return rest;
        }
        let conts = mapvec(blocks, |block| {
            let cont = self.conts[block];
            let body = self.block(*block);
            self.out.conts[cont].body = Some(body);
            cont
        });
        self.out.push(Expr::LetCont { conts, rest })
    }

    fn jump(&mut self, target: BlockId, argument: Option<Value>) -> ExprId {
        match self.conts.get(&target) {
            Some(cont) => self.out.push(Expr::Jump { cont: *cont, arguments: argument.into_iter().collect() }),
            None => self.block(target),
        }
    }

    fn terminator(&mut self, terminator: &Terminator) -> ExprId {
        let expr = match terminator {
            Terminator::Jump(target, argument) => return self.jump(*target, *argument),
            Terminator::If { condition, then, else_, end: _ } => {
                let (then, else_) = (self.jump(*then, None), self.jump(*else_, None));
                Expr::If { condition: *condition, then, else_ }
            },
            Terminator::Switch { value, cases, default, end: _ } => {
                let cases = mapvec(cases, |(case, target)| (*case, self.jump(*target, None)));
                Expr::Switch { value: *value, cases, default: self.jump(*default, None) }
            },
            Terminator::Unreachable => Expr::Unreachable,
            // A handler case which returns leaves the handle expression
            Terminator::Return(value) | Terminator::Result(value) => {
                let cont = if self.out.is_handler_case() { ContId::EXIT } else { ContId::RETURN };
                Expr::Jump { cont, arguments: vec![*value] }
            },
            Terminator::Unwind(target) => Expr::Jump { cont: ContId::UNWIND, arguments: vec![*target] },
        };
        self.out.push(expr)
    }

    /// Returns the expression running the step followed by the rest
    fn step(&mut self, step: &Step, rest: ExprId) -> ExprId {
        let unwind = step.unwind().map(|cleanup| self.conts[&cleanup]);
        match step {
            Step::Expr { expr, .. } => {
                self.out.exprs[*expr].sub_exprs_mut(|next| *next = rest);
                if let Expr::Call { unwind: call_unwind, .. } = &mut self.out.exprs[*expr] {
                    *call_unwind = unwind;
                }
                *expr
            },
            Step::Handle { handle, .. } => self.handle(handle, unwind, rest),
        }
    }

    /// `result = handle callee(arguments) | cases; rest`. The handle expression unwinds to the
    /// given continuation when its body or a case exits a handle outside of it.
    fn handle(&mut self, handle: &HandleStep, unwind: Option<ContId>, rest: ExprId) -> ExprId {
        let HandleStep { result, capability, callee, ref arguments, ref cases } = *handle;
        let out = &mut self.out;
        let result_type = out.vars[result].typ;
        let exit = out.new_cont(ContKind::Join, vec![result]);
        out.conts[exit].body = Some(rest);

        // The frame is where a case which exits leaves its result, and the landing is where the
        // body unwinds to. The landing is built as follows.
        //
        // landing(target):
        //     if target == frame then jump exit(*frame) else jump further(target)
        let frame = out.new_var(Type::POINTER);
        let target = out.new_var(Type::POINTER);
        let landing = out.new_cont(ContKind::Join, vec![target]);
        let (frame_value, target_value) = (Value::Var(frame), Value::Var(target));

        let further = unwind.unwrap_or(ContId::UNWIND);
        let unwound = out.push(Expr::Jump { cont: further, arguments: vec![target_value] });
        out.conts[landing].body = Some(catch_at_frame(out, target_value, frame_value, result_type, exit, unwound));

        let mut call = Vec::new();
        let body_result = call_value(out, &mut call, result_type, callee, arguments.clone(), Some(landing));
        let jump = out.push(Expr::Jump { cont: exit, arguments: vec![body_result] });
        let body = out.prepend(call, jump);

        let cases = cases.clone();
        let handle = out.push(Expr::Handle { capability, frame: frame_value, landing, further, cases, body, exit });
        let handle = out.push(Expr::LetCont { conts: vec![exit, landing], rest: handle });
        out.push(Expr::Let { var: frame, value: Prim::StackAllocUninit(result_type), rest: handle })
    }
}
