//! Arithmetic on sizes, folded when both sides are known. Anything left for runtime goes in the
//! prologue, reusing an earlier identical result.

use crate::mir::{
    BinaryOp, IntConstant, Prim, Type, UnaryOp, Value, edit, existentialization::builder::FunctionBuilder,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Operator {
    Binary(BinaryOp),
    Unary(UnaryOp),
}

/// A `Usz` or `U64` known either at compile time or only at runtime
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Op {
    Const(u64),
    Value(Value),
}

impl Op {
    /// True if a global can hold it, which the address of another global is as well
    pub(super) fn is_static(&self) -> bool {
        matches!(self, Op::Const(_) | Op::Value(Value::Definition(_)))
    }
}

impl FunctionBuilder<'_> {
    pub(super) fn binary(&mut self, a: Op, b: Op, fold: fn(u64, u64) -> u64, operator: BinaryOp, typ: Type) -> Op {
        match (a, b) {
            (Op::Const(a), Op::Const(b)) => Op::Const(fold(a, b)),
            _ => {
                let (a, b) = (word_value(a, &typ), word_value(b, &typ));
                Op::Value(self.binary_in_prologue(operator, a, b, typ))
            },
        }
    }

    fn binary_in_prologue(&mut self, operator: BinaryOp, a: Value, b: Value, typ: Type) -> Value {
        self.pure_in_prologue((Operator::Binary(operator), a, b), Prim::Binary(operator, a, b), typ)
    }

    fn unary_in_prologue(&mut self, operator: UnaryOp, value: Value, typ: Type) -> Value {
        self.pure_in_prologue((Operator::Unary(operator), value, value), Prim::Unary(operator, value), typ)
    }

    /// Emit pure arithmetic into the prologue, reusing an earlier identical result
    fn pure_in_prologue(&mut self, key: (Operator, Value, Value), prim: Prim, typ: Type) -> Value {
        if let Some(result) = self.cache.arithmetic.get(&key) {
            return *result;
        }
        let result = self.emit_prologue(prim, typ);
        self.cache.arithmetic.insert(key, result);
        result
    }

    pub(crate) fn add(&mut self, a: Op, b: Op) -> Op {
        match (a, b) {
            (Op::Const(0), other) | (other, Op::Const(0)) => other,
            _ => self.binary(a, b, u64::wrapping_add, BinaryOp::AddInt, Type::USZ),
        }
    }

    pub(super) fn mul(&mut self, a: Op, b: Op) -> Op {
        match (a, b) {
            (Op::Const(1), other) | (other, Op::Const(1)) => other,
            _ => self.binary(a, b, u64::wrapping_mul, BinaryOp::MulInt, Type::USZ),
        }
    }

    pub(super) fn sub(&mut self, a: Op, b: Op) -> Op {
        self.binary(a, b, u64::wrapping_sub, BinaryOp::SubInt, Type::USZ)
    }

    fn and(&mut self, a: Op, b: Op) -> Op {
        match (a, b) {
            (Op::Const(0), _) | (_, Op::Const(0)) => Op::Const(0),
            _ => self.binary(a, b, |a, b| a & b, BinaryOp::BitwiseAnd, Type::USZ),
        }
    }

    pub(super) fn or(&mut self, a: Op, b: Op) -> Op {
        match (a, b) {
            (Op::Const(0), other) | (other, Op::Const(0)) => other,
            _ if a == b => a,
            _ => self.binary(a, b, |a, b| a | b, BinaryOp::BitwiseOr, Type::USZ),
        }
    }

    fn xor(&mut self, a: Op, b: Op) -> Op {
        self.binary(a, b, |a, b| a ^ b, BinaryOp::BitwiseXor, Type::USZ)
    }

    fn not(&mut self, a: Op) -> Op {
        match a {
            Op::Const(n) => Op::Const(!n),
            Op::Value(value) => Op::Value(self.unary_in_prologue(UnaryOp::BitwiseNot, value, Type::USZ)),
        }
    }

    /// `x` rounded up to a multiple of the alignment `mask + 1`
    pub(super) fn align_up(&mut self, x: Op, mask: Op) -> Op {
        match (x, mask) {
            (Op::Const(0), _) | (_, Op::Const(0)) => x,
            _ => {
                let sum = self.add(x, mask);
                let inverse = self.not(mask);
                self.and(sum, inverse)
            },
        }
    }

    /// All ones if `a < b`, otherwise zero
    pub(super) fn less_mask(&mut self, a: Op, b: Op) -> Op {
        match (a, b) {
            (Op::Const(a), Op::Const(b)) => Op::Const(if a < b { u64::MAX } else { 0 }),
            _ => {
                let (a, b) = (usz_value(a), usz_value(b));
                let less = self.binary_in_prologue(BinaryOp::LessUnsigned, a, b, Type::BOOL);
                let less = self.unary_in_prologue(UnaryOp::ZeroExtend, less, Type::USZ);
                self.sub(Op::Const(0), Op::Value(less))
            },
        }
    }

    /// `then_` if `mask` is all ones, `else_` if it is zero
    pub(super) fn select(&mut self, mask: Op, then_: Op, else_: Op) -> Op {
        match mask {
            Op::Const(0) => else_,
            Op::Const(_) => then_,
            _ if then_ == else_ => then_,
            _ => {
                let difference = self.xor(then_, else_);
                let masked = self.and(difference, mask);
                self.xor(else_, masked)
            },
        }
    }

    pub(crate) fn min(&mut self, a: Op, b: Op) -> Op {
        let mask = self.less_mask(a, b);
        self.select(mask, a, b)
    }
}

pub(crate) fn usz_value(op: Op) -> Value {
    match op {
        Op::Const(n) => edit::usz(n as usize),
        Op::Value(value) => value,
    }
}

pub(super) fn u64_value(op: Op) -> Value {
    match op {
        Op::Const(n) => Value::Integer(IntConstant::U64(n)),
        Op::Value(value) => value,
    }
}

/// A word of a type info or type info table, whose type is `usz`, `u64`, or a pointer
pub(super) fn word_value(word: Op, typ: &Type) -> Value {
    if *typ == Type::USZ { usz_value(word) } else { u64_value(word) }
}
