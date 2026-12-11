//! Erases every zero-sized value once generics are lowered. Such
//! a value holds no data, so it is dropped from each tuple, call, jump and parameter list it is
//! in, and each primitive which only produces one is removed.
//!
//! Afterward [Type::UNIT] is only left as the return type of a function which returns nothing,
//! and as the type of a variable bound to a call to one or to a primitive with no result, such as
//! [Prim::Store]. Nothing uses such a variable. [Value::Unit] is gone.
//!
//! A pointer to a zero-sized value is never read through, so it is a dangling constant. Two
//! exceptions keep a byte. An uninitialized slot keeps one since its address may identify it, as
//! with the frame of a handle, and a shared allocation keeps one since it may be freed. A pointer
//! to a zero-sized field is the address of the struct holding it.
use dashmap::DashMap;
use rayon::iter::{IntoParallelRefMutIterator, ParallelIterator};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use super::{
    Definition, DefinitionId, Expr, ExprId, IntConstant, Prim, PrimitiveType, Program, Type, TypeKind, UnaryOp, Value,
    Var,
    edit::{null, type_in, usz},
    named::TypeTable,
    types::FunctionType,
};
use crate::{lexer::token::IntegerKind, vecmap::VecMap};

impl Program {
    pub(crate) fn erase_zero_sized(mut self) -> Program {
        let eraser = Eraser::default();
        let types_of_definitions = self.definition_types();
        let Program { definitions, externals, types } = &mut self;

        definitions.par_iter_mut().for_each(|(_, definition)| {
            erase_in_definition(definition, types, &eraser, &types_of_definitions);
        });
        // Nothing refers to these any more
        definitions.retain(|_, definition| !(definition.is_global() && definition.typ == Type::UNIT));
        for extern_ in externals.values_mut() {
            extern_.typ = eraser.erase(types, &extern_.typ);
        }

        types.filter_map_fields(|types, field| (!types.is_zero_sized(field)).then(|| eraser.erase(types, field)));
        let empty = Type::tuple(Vec::new());
        let erased: FxHashSet<_> = types.ids().into_iter().filter(|id| types.body(*id) == empty).collect();
        types.retain(|id| !erased.contains(&id));
        self
    }
}

/// Erases zero-sized types from within other types. A zero-sized type itself becomes
/// [Type::UNIT].
#[derive(Default)]
struct Eraser {
    erased: DashMap<Type, Type, FxBuildHasher>,
}

impl Eraser {
    fn erase(&self, types: &TypeTable, typ: &Type) -> Type {
        match typ.kind() {
            TypeKind::Primitive(PrimitiveType::Unit | PrimitiveType::NoClosureEnv) => return Type::UNIT,
            TypeKind::Primitive(_) | TypeKind::U32(_) => return *typ,
            _ => (),
        }
        if let Some(erased) = self.erased.get(typ) {
            return *erased;
        }
        let erased = match typ.kind() {
            _ if types.is_zero_sized(typ) => Type::UNIT,
            // A named type's body is erased on its own
            TypeKind::Named(_) => *typ,
            TypeKind::Tuple(fields) => Type::tuple(self.erase_each(types, fields)),
            TypeKind::Union(variants) => Type::union(self.erase_each(types, variants)),
            TypeKind::Array { length, element } => Type::array_with_length(*length, self.erase(types, element)),
            TypeKind::Function(function) => Type::from(FunctionType {
                parameters: self.erase_each(types, &function.parameters),
                environment: function.environment,
                return_type: self.erase(types, &function.return_type),
            }),
            TypeKind::Primitive(_) | TypeKind::U32(_) => unreachable!("handled above"),
            TypeKind::Generic(_) | TypeKind::Apply(..) | TypeKind::Evidence(_) | TypeKind::Capabilities(_) => {
                unreachable!("`{typ}` is lowered before zero-sized values are erased")
            },
        };
        self.erased.insert(*typ, erased);
        erased
    }

    /// Returns the erased form of each given type which is not zero-sized
    fn erase_each(&self, types: &TypeTable, typs: &[Type]) -> Vec<Type> {
        typs.iter().filter(|typ| !types.is_zero_sized(typ)).map(|typ| self.erase(types, typ)).collect()
    }
}

fn erase_in_definition(
    definition: &mut Definition, types: &TypeTable, eraser: &Eraser,
    types_of_definitions: &FxHashMap<DefinitionId, Type>,
) {
    let mut zero_sized = VecMap::filled(definition.vars.len(), false);
    for (var, info) in definition.vars.iter() {
        zero_sized[var] = types.is_zero_sized(&info.typ);
    }

    let reachable = definition.reachable_exprs();
    let mut exprs = std::mem::take(&mut definition.exprs);
    let mut erasure = Erasure {
        definition: &*definition,
        types,
        eraser,
        types_of_definitions,
        zero_sized: &zero_sized,
        aliases: FxHashMap::default(),
    };
    // A binding's rest comes after it, so it is rewritten first and a binding being removed can
    // be replaced by it. Nothing uses what a removed binding bound once zero-sized values are
    // erased.
    for expr in reachable.iter().rev() {
        let old = std::mem::replace(&mut exprs[*expr], Expr::Unreachable);
        exprs[*expr] = match erasure.rewrite(old) {
            Ok(new) => new,
            Err(rest) => std::mem::replace(&mut exprs[rest], Expr::Unreachable),
        };
    }
    let aliases = erasure.aliases;
    definition.exprs = exprs;

    if !aliases.is_empty() {
        definition.substitute_vars(&reachable, |var| aliases.get(&var).copied());
    }
    definition.parameters.retain(|parameter| !zero_sized[*parameter]);
    for cont in definition.conts.values_mut() {
        cont.parameters.retain(|parameter| !zero_sized[*parameter]);
    }
    definition.for_each_type_mut(|typ| *typ = eraser.erase(types, typ));
}

/// What erasing within a definition needs while rewriting each expression. The expressions
/// themselves are taken out of the definition meanwhile.
struct Erasure<'a> {
    definition: &'a Definition,
    types: &'a TypeTable,
    eraser: &'a Eraser,
    types_of_definitions: &'a FxHashMap<DefinitionId, Type>,
    zero_sized: &'a VecMap<Var, bool>,

    /// Each variable which turned out to be the same as another value, so its uses are replaced
    aliases: FxHashMap<Var, Value>,
}

impl Erasure<'_> {
    fn is_erased(&self, value: &Value) -> bool {
        match value {
            Value::Unit => true,
            Value::Var(var) => self.zero_sized[*var],
            Value::Definition(id) => self.types.is_zero_sized(&self.types_of_definitions[id]),
            Value::Bool(_) | Value::Char(_) | Value::Integer(_) | Value::Float(_) => false,
        }
    }

    /// The type of the value before erasure
    fn type_of(&self, value: &Value) -> Type {
        type_in(self.types_of_definitions, self.definition, value)
    }

    /// Returns the expression once zero-sized values are erased, or an error holding what follows
    /// it if it is removed
    fn rewrite(&mut self, expr: Expr) -> Result<Expr, ExprId> {
        Ok(match expr {
            Expr::Let { var, value, rest } => match self.rewrite_prim(var, value) {
                Some(value) => Expr::Let { var, value, rest },
                None => return Err(rest),
            },
            Expr::Call { result, callee, mut arguments, unwind, rest } => {
                arguments.retain(|argument| !self.is_erased(argument));
                Expr::Call { result, callee, arguments, unwind, rest }
            },
            Expr::Jump { cont, mut arguments } => {
                arguments.retain(|argument| !self.is_erased(argument));
                Expr::Jump { cont, arguments }
            },
            Expr::Handle { .. } => unreachable!("handlers are lowered before zero-sized values are erased"),
            Expr::LetCont { .. } | Expr::If { .. } | Expr::Switch { .. } | Expr::Unreachable => expr,
        })
    }

    /// Returns the primitive the variable is bound to once zero-sized values are erased, or None if
    /// it is no longer needed
    fn rewrite_prim(&mut self, var: Var, prim: Prim) -> Option<Prim> {
        if self.zero_sized[var] {
            return match prim {
                Prim::Store { value, .. } if self.is_erased(&value) => None,
                Prim::Store { .. } | Prim::MemCopy { .. } | Prim::AtomicStore { .. } => Some(prim),
                _ if prim.is_pure() => None,
                _ => panic!("`{prim:?}` in `{}` has side effects and a zero-sized result", self.definition.name),
            };
        }
        Some(match prim {
            Prim::MakeTuple(mut fields) => {
                fields.retain(|field| !self.is_erased(field));
                Prim::MakeTuple(fields)
            },
            Prim::IndexTuple { tuple, index } => {
                let fields = self.types.fields(&self.type_of(&tuple));
                Prim::IndexTuple { tuple, index: self.index_after_erasure(&fields, index) }
            },
            Prim::GetFieldPtr { struct_ptr, struct_type, index } => {
                let fields = self.types.fields(&struct_type);
                if self.types.is_zero_sized(&fields[index as usize]) {
                    self.aliases.insert(var, struct_ptr);
                    return None;
                }
                Prim::GetFieldPtr { struct_ptr, struct_type, index: self.index_after_erasure(&fields, index) }
            },
            // Code reading part of a zero-sized value as a larger one, such as a variant of a
            // sum type without fields, never reads what it gets. A pointer is still made null,
            // as a closure environment nothing reads is.
            Prim::Unary(UnaryOp::Transmute, value) if self.is_erased(&value) => {
                if self.definition.vars[var].typ == Type::POINTER { null() } else { Prim::Undefined }
            },
            Prim::StackAlloc { value, .. } if self.is_erased(&value) => dangling(),
            Prim::StackAllocUninit(typ) if self.types.is_zero_sized(&typ) => {
                Prim::StackAllocUninit(Type::int(IntegerKind::U8))
            },
            Prim::GlobalAddress(id) if self.is_erased(&Value::Definition(id)) => dangling(),
            Prim::AllocShared(value) if self.is_erased(&value) => Prim::AllocShared(Value::Integer(IntConstant::U8(0))),
            // Converting between types which are the same once erased only renames the value, such
            // as a transmute whose generic types turned out equal
            Prim::Unary(UnaryOp::Transmute, value)
                if self.erase(&self.type_of(&value)) == self.erase(&self.definition.vars[var].typ) =>
            {
                self.aliases.insert(var, value);
                return None;
            },
            prim => prim,
        })
    }

    fn erase(&self, typ: &Type) -> Type {
        self.eraser.erase(self.types, typ)
    }

    /// Returns the index of a field once the zero-sized fields before it are erased
    fn index_after_erasure(&self, fields: &[Type], index: u32) -> u32 {
        fields[..index as usize].iter().filter(|field| !self.types.is_zero_sized(field)).count() as u32
    }
}

/// A pointer to a zero-sized value. It is never null, and it is aligned since every zero-sized type
/// is aligned to 1.
fn dangling() -> Prim {
    Prim::Unary(UnaryOp::Transmute, usz(1))
}
