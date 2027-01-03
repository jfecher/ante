use inc_complete::DbGet;

use crate::{
    incremental::{DropImpl, GetItem, GetItemRaw, GetTypeBody, TypeCheck},
    iterator_extensions::mapvec,
    mir::{
        BinaryOp, Prim, UnaryOp, Value,
        builder::Context,
        types::{AtomicOrdering, AtomicRmwOp},
    },
    name_resolution::{Origin, builtin::Builtin},
    parser::{
        cst::{self, Argument},
        ids::ExprId,
    },
    type_inference::types::Type as TCType,
};

impl<'local, Db> Context<'local, Db>
where
    Db: DbGet<TypeCheck> + DbGet<GetItem> + DbGet<GetItemRaw> + DbGet<GetTypeBody> + DbGet<DropImpl>,
{
    pub(super) fn try_lower_intrinsic(&mut self, call: &cst::Call, call_id: ExprId) -> Option<Value> {
        // Function must be the `intrinsic` defined only within the stdlib
        let cst::Expr::Variable(path) = &self.context()[call.function] else { return None };
        if !matches!(self.context().path_origin(*path), Some(Origin::Builtin(Builtin::Intrinsic))) {
            return None;
        }

        // Assumes the stdlib is well-formed: a string literal tag followed by 0+ other arguments.
        let cst::Expr::Literal(cst::Literal::String(intrinsic)) = &self.context()[call.arguments[0].expr] else {
            panic!("Malformed call to `intrinsic`")
        };

        let args = &call.arguments[1..];
        let result_type = self.convert_type(&self.types.result.maps.expr_types[&call_id], None);

        let push_prim = |this: &mut Self, arity: usize, prim: &dyn Fn(&[Value]) -> Prim| {
            assert_eq!(args.len(), arity);
            let arguments = mapvec(args, |arg| this.expression(arg.expr));
            this.push(prim(&arguments), result_type)
        };

        let push_atomic_rmw = |this: &mut Self, op: AtomicRmwOp, ordering: AtomicOrdering| {
            assert!(ordering != AtomicOrdering::Unordered, "only a load or a store may be unordered");
            push_prim(this, 2, &|a| Prim::AtomicRmw { op, pointer: a[0], value: a[1], ordering })
        };

        let name = match intrinsic.as_ref() {
            "AddInt" | "SubInt" | "MulInt" if self.overflow_checks => format!("Trapping{intrinsic}"),
            wrapping if wrapping.starts_with("Wrapping") => wrapping["Wrapping".len()..].to_string(),
            other => other.to_string(),
        };
        if let Some(op) = binary_op(&name) {
            if !matches!(op, BinaryOp::OverflowingAddInt | BinaryOp::OverflowingSubInt | BinaryOp::OverflowingMulInt) {
                return Some(push_prim(self, 2, &|a| Prim::Binary(op, a[0], a[1])));
            }
            // The operation gives a plain tuple, which is repacked as the pair type of the result
            let [a, b] = [0, 1].map(|i| self.expression(args[i].expr));
            let fields = [self.type_of_value(&a), super::Type::BOOL];
            let tuple = self.push(Prim::Binary(op, a, b), super::Type::tuple(fields.to_vec()));
            let fields = mapvec(0..2, |index| self.push(Prim::IndexTuple { tuple, index }, fields[index as usize]));
            return Some(self.push(Prim::MakeTuple(fields), result_type));
        }
        if let Some(op) = unary_op(&name) {
            return Some(push_prim(self, 1, &|a| Prim::Unary(op, a[0])));
        }

        // An atomic intrinsic may end in the ordering it uses, and is sequentially consistent otherwise
        let (name, ordering) = atomic_ordering(&name);

        Some(match name {
            "Write" => {
                push_prim(self, 2, &|a| Prim::Store { pointer: a[0], value: a[1] });
                Value::Unit
            },
            "PointerOffset" => push_prim(self, 2, &|a| Prim::PointerOffset { pointer: a[0], offset: a[1] }),
            "ClosureEnvironment" => push_prim(self, 1, &|a| Prim::ClosureEnvironment(a[0])),
            "Forget" => {
                assert_eq!(args.len(), 1);
                self.expression(args[0].expr);
                Value::Unit
            },
            "SizeOf" => {
                let t = self.get_t_from_type_t(args);
                self.push(Prim::SizeOf(t), result_type)
            },
            "ArrayLen" => {
                // The argument has type `Type (Array n t)`. We need the inner type so
                // monomorphization can specialize the array's length to a constant.
                let t = self.get_t_from_type_t(args);
                self.push(Prim::ArrayLen(t), result_type)
            },
            "AtomicLoad" => {
                assert!(
                    !matches!(ordering, AtomicOrdering::Release | AtomicOrdering::AcqRel),
                    "a load releases nothing"
                );
                push_prim(self, 1, &|a| Prim::AtomicLoad { pointer: a[0], ordering })
            },
            "AtomicStore" => {
                assert!(
                    !matches!(ordering, AtomicOrdering::Acquire | AtomicOrdering::AcqRel),
                    "a store acquires nothing"
                );
                push_prim(self, 2, &|a| Prim::AtomicStore { pointer: a[0], value: a[1], ordering })
            },
            "AtomicSwap" => push_atomic_rmw(self, AtomicRmwOp::Xchg, ordering),
            "AtomicFetchAdd" => push_atomic_rmw(self, AtomicRmwOp::Add, ordering),
            "AtomicFetchSub" => push_atomic_rmw(self, AtomicRmwOp::Sub, ordering),
            "AtomicFetchAnd" => push_atomic_rmw(self, AtomicRmwOp::And, ordering),
            "AtomicFetchOr" => push_atomic_rmw(self, AtomicRmwOp::Or, ordering),
            "AtomicFetchXor" => push_atomic_rmw(self, AtomicRmwOp::Xor, ordering),
            "AtomicCompareAndSwap" => {
                assert!(ordering != AtomicOrdering::Unordered, "only a load or a store may be unordered");
                // A failed exchange stores nothing, so it has nothing to release
                let failure = match ordering {
                    AtomicOrdering::AcqRel => AtomicOrdering::Acquire,
                    AtomicOrdering::Release => AtomicOrdering::Relaxed,
                    other => other,
                };
                push_prim(self, 3, &|a| Prim::AtomicCmpxchg {
                    pointer: a[0],
                    expected: a[1],
                    desired: a[2],
                    success: ordering,
                    failure,
                })
            },
            other => panic!("Unknown intrinsic `{other}`"),
        })
    }

    /// Given arguments where the first (and only) argument has the type `Type t`, return `t`
    fn get_t_from_type_t(&self, args: &[Argument]) -> super::Type {
        let type_t = match args {
            [arg] => self.types.result.maps.expr_types[&arg.expr].follow(&self.types.bindings),
            _ => panic!("a type intrinsic takes one argument"),
        };
        match &type_t {
            TCType::Application(_, args) if args.len() == 1 => self.convert_type(&args[0], None),
            _ => panic!("the argument of a type intrinsic is a `Type t`"),
        }
    }
}

/// Each intrinsic named after an operator is that operator
macro_rules! operators {
    ($($binary:ident),*; $($unary:ident),*) => {
        fn binary_op(name: &str) -> Option<BinaryOp> {
            [$((stringify!($binary), BinaryOp::$binary)),*].into_iter().find(|(op, _)| *op == name).map(|(_, op)| op)
        }

        fn unary_op(name: &str) -> Option<UnaryOp> {
            [$((stringify!($unary), UnaryOp::$unary)),*].into_iter().find(|(op, _)| *op == name).map(|(_, op)| op)
        }
    };
}

operators!(
    AddInt, OverflowingAddInt, TrappingAddInt, AddFloat, SubInt, OverflowingSubInt, TrappingSubInt, SubFloat, MulInt,
    OverflowingMulInt, TrappingMulInt, MulFloat, DivSigned, DivUnsigned, DivFloat, ModSigned, ModUnsigned, ModFloat,
    LessSigned, LessUnsigned, LessFloat, EqInt, EqFloat, BitwiseAnd, BitwiseOr, BitwiseXor, BitwiseShl, BitwiseShr;
    BitwiseNot, SignExtend, ZeroExtend, SignedToFloat, UnsignedToFloat, FloatToSigned, FloatToUnsigned, FloatPromote,
    FloatDemote, Truncate, Deref, Transmute
);

/// Splits the ordering off the end of an atomic intrinsic's name, such as `AtomicLoadAcquire`.
/// Any other name is returned whole.
fn atomic_ordering(name: &str) -> (&str, AtomicOrdering) {
    let orderings = [
        ("Unordered", AtomicOrdering::Unordered),
        ("Relaxed", AtomicOrdering::Relaxed),
        ("Acquire", AtomicOrdering::Acquire),
        ("Release", AtomicOrdering::Release),
        ("AcqRel", AtomicOrdering::AcqRel),
    ];
    if name.starts_with("Atomic") {
        for (suffix, ordering) in orderings {
            if let Some(base) = name.strip_suffix(suffix) {
                return (base, ordering);
            }
        }
    }
    (name, AtomicOrdering::SeqCst)
}
