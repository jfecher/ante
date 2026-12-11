use std::fmt::{Display, Formatter, Result};

use super::{
    Callee, ContId, ContKind, Definition, DefinitionKind, EvidenceItem, Expr, ExprId, Prim, Program, Type, TypeKind,
    Value, Var,
};

impl Display for Program {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let mut types: Vec<_> = self.types.ids().into_iter().map(|id| (self.types.definition(id), id)).collect();
        types.sort_by(|(a, a_id), (b, b_id)| (&a.name, a_id).cmp(&(&b.name, b_id)));
        for (definition, id) in types {
            write!(f, "type {}", definition.name)?;
            for generic in 0..definition.generic_count {
                write!(f, " t{generic}")?;
            }
            let fields = self.types.fields(&self.types.body(id));
            let names = definition.field_names().filter(|names| names.iter().any(|name| !is_index(name)));
            let names_shown = names.is_some();
            let fields: Vec<_> =
                match names {
                    Some(names) => fields
                        .iter()
                        .zip(names.iter())
                        .map(|(field, name)| {
                            if is_identifier(name) { format!("{name}: {field}") } else { format!("({name}): {field}") }
                        })
                        .collect(),
                    None => fields.iter().map(|field| field.to_string()).collect(),
                };
            // Without names a body is a tuple rather than a struct
            if names_shown {
                writeln!(f, " = {}", fields.join(", "))?;
            } else {
                writeln!(f, " = ({})", fields.join(", "))?;
            }
        }
        for (id, extern_) in self.externals.iter() {
            writeln!(f, "extern {}_{}: {}", extern_.name, id.0, extern_.typ)?;
        }
        let mut ids: Vec<_> = self.definitions.keys().collect();
        ids.sort_by_key(|id| id.0);
        for id in ids {
            writeln!(f, "\n{}", self.definitions[id].display(Some(self)))?;
        }
        Ok(())
    }
}

/// True if the name can be written as is where Ante expects a name
fn is_identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_alphabetic() || c == '_') && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// True if the name is only the index of a positional field
fn is_index(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_digit())
}

impl Definition {
    /// If the [Program] is given, definitions are printed with their names
    pub(crate) fn display<'a>(&'a self, program: Option<&'a Program>) -> DefinitionDisplay<'a> {
        DefinitionDisplay { definition: self, program }
    }
}

pub(crate) struct DefinitionDisplay<'a> {
    definition: &'a Definition,
    program: Option<&'a Program>,
}

impl Display for DefinitionDisplay<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let definition = self.definition;
        if definition.generic_count != 0 {
            let generics: Vec<_> = (0..definition.generic_count).map(|generic| format!("t{generic}")).collect();
            writeln!(f, "// generic over {}", generics.join(" "))?;
        }
        if let DefinitionKind::HandlerCase(_) = definition.kind {
            writeln!(f, "// handler case")?;
        }
        write!(f, "{}_{}", definition.name, definition.id.0)?;
        let typ = match (definition.kind, definition.typ.kind()) {
            (DefinitionKind::Global, _) => definition.typ,
            (_, TypeKind::Function(function)) => {
                write!(f, "{}", self.parameters(&definition.parameters))?;
                function.return_type
            },
            _ => definition.typ,
        };
        writeln!(f, ": {typ} =")?;
        self.expr(definition.body, 1, f)
    }
}

impl DefinitionDisplay<'_> {
    fn var(&self, var: Var) -> String {
        match &self.definition.vars[var].name {
            Some(name) => format!("{name}_{}", var.0),
            None => format!("v{}", var.0),
        }
    }

    fn value(&self, value: &Value) -> String {
        match value {
            Value::Unit => "()".to_string(),
            Value::Bool(value) => value.to_string(),
            Value::Char(value) => format!("{value:?}"),
            Value::Integer(value) => value.to_string(),
            Value::Float(value) => value.to_string(),
            Value::Var(var) => self.var(*var),
            Value::Definition(id) => {
                let name = self.program.and_then(|program| program.name_of(*id));
                match name {
                    Some(name) => format!("{name}_{}", id.0),
                    None => format!("d{}", id.0),
                }
            },
        }
    }

    /// A value as an argument of a call, where a negative number is parenthesized
    fn argument(&self, value: &Value) -> String {
        let value = self.value(value);
        if value.starts_with('-') { format!("({value})") } else { value }
    }

    /// The values as the arguments of a call, or `()` if there are none
    fn arguments(&self, values: &[Value]) -> String {
        if values.is_empty() {
            return " ()".to_string();
        }
        values.iter().map(|value| format!(" {}", self.argument(value))).collect()
    }

    /// The parameters with their types, or `()` if there are none
    fn parameters(&self, parameters: &[Var]) -> String {
        if parameters.is_empty() {
            return " ()".to_string();
        }
        parameters.iter().map(|parameter| format!(" ({})", self.parameter(*parameter))).collect()
    }

    /// A type as the argument of a primitive
    fn type_argument(typ: &Type) -> String {
        let typ = typ.to_string();
        if typ.contains(' ') && !typ.starts_with(['(', '{']) { format!("({typ})") } else { typ }
    }

    fn parameter(&self, parameter: Var) -> String {
        format!("{}: {}", self.var(parameter), self.definition.vars[parameter].typ)
    }

    fn cont(&self, cont: ContId) -> String {
        match (cont, self.definition.kind) {
            (ContId::RETURN, _) => "return".to_string(),
            (ContId::UNWIND, _) => "unwind".to_string(),
            (ContId::EXIT, DefinitionKind::HandlerCase(_)) => "exit".to_string(),
            _ => format!("k{}", cont.0),
        }
    }

    /// The name of a field of the tuple, which is its source name if its type has one
    fn field(&self, tuple: &Value, index: u32) -> String {
        let typ = match tuple {
            Value::Var(var) => Some(self.definition.vars[*var].typ),
            Value::Definition(id) => self.program.and_then(|program| program.definition_type(*id)),
            _ => None,
        };
        let name = match (typ.map(|typ| typ.kind()), self.program) {
            (Some(TypeKind::Named(named)), Some(program)) => program.types.definition(named.id).field_names(),
            _ => None,
        };
        match name.as_ref().and_then(|names| names.get(index as usize)) {
            Some(name) if is_identifier(name) => name.to_string(),
            _ => index.to_string(),
        }
    }

    fn expr(&self, mut expr: ExprId, indent: usize, f: &mut Formatter) -> Result {
        let pad = "  ".repeat(indent);
        loop {
            match &self.definition.exprs[expr] {
                Expr::Let { var, value, rest } => {
                    let typ = &self.definition.vars[*var].typ;
                    writeln!(f, "{pad}{}: {typ} = {}", self.var(*var), self.prim(value))?;
                    expr = *rest;
                },
                Expr::LetCont { conts, rest } => {
                    for cont in conts {
                        let data = &self.definition.conts[*cont];
                        let keyword = if data.kind == ContKind::Loop { "loop" } else { "cont" };
                        writeln!(f, "{pad}{keyword} {}{} =", self.cont(*cont), self.parameters(&data.parameters))?;
                        if let Some(body) = data.body {
                            self.expr(body, indent + 1, f)?;
                        }
                    }
                    expr = *rest;
                },
                Expr::Call { result, callee, arguments, unwind, rest } => {
                    let typ = &self.definition.vars[*result].typ;
                    let callee = match callee {
                        Callee::Function(function) => self.value(function),
                        Callee::Closure(closure) => format!("closure {}", self.value(closure)),
                        Callee::Resume => "resume".to_string(),
                    };
                    let unwind = unwind.map_or(String::new(), |unwind| format!(" unwinding to {}", self.cont(unwind)));
                    let arguments = self.arguments(arguments);
                    writeln!(f, "{pad}{}: {typ} = {callee}{arguments}{unwind}", self.var(*result))?;
                    expr = *rest;
                },
                Expr::Jump { cont: ContId::RETURN, arguments } => {
                    return writeln!(f, "{pad}return{}", self.arguments(arguments));
                },
                Expr::Jump { cont, arguments } => {
                    return writeln!(f, "{pad}jump {}{}", self.cont(*cont), self.arguments(arguments));
                },
                Expr::If { condition, then, else_ } => {
                    writeln!(f, "{pad}if {} then", self.value(condition))?;
                    self.expr(*then, indent + 1, f)?;
                    writeln!(f, "{pad}else")?;
                    return self.expr(*else_, indent + 1, f);
                },
                Expr::Switch { value, cases, default } => {
                    writeln!(f, "{pad}match {}", self.value(value))?;
                    for (case, body) in cases {
                        writeln!(f, "{pad}| {case} ->")?;
                        self.expr(*body, indent + 1, f)?;
                    }
                    writeln!(f, "{pad}| _ ->")?;
                    return self.expr(*default, indent + 1, f);
                },
                Expr::Handle { capability, frame, landing: _, further, cases, body, exit } => {
                    writeln!(
                        f,
                        "{pad}handle {} (frame {}, exit {}, unwinding further to {})",
                        self.var(*capability),
                        self.value(frame),
                        self.cont(*exit),
                        self.cont(*further)
                    )?;
                    self.expr(*body, indent + 1, f)?;
                    for case in cases {
                        let handler = self.value(&case.handler);
                        writeln!(f, "{pad}| {} -> {handler}", self.value(&Value::Definition(case.effect_op)))?;
                    }
                    return Ok(());
                },
                Expr::Unreachable => return writeln!(f, "{pad}unreachable"),
            }
        }
    }

    fn prim(&self, prim: &Prim) -> String {
        let a = |value: &Value| self.argument(value);
        let t = |typ: &Type| Self::type_argument(typ);
        match prim {
            Prim::Binary(op, x, y) => format!("{op:?} {} {}", a(x), a(y)),
            Prim::Unary(op, x) => format!("{op:?} {}", a(x)),
            Prim::MakeTuple(values) => {
                format!("({})", values.iter().map(|value| self.value(value)).collect::<Vec<_>>().join(", "))
            },
            Prim::MakeArray(values) => {
                format!("[{}]", values.iter().map(|value| self.value(value)).collect::<Vec<_>>().join(", "))
            },
            Prim::MakeBytes(bytes) => format!("bytes {:?}", String::from_utf8_lossy(bytes)),
            Prim::IndexTuple { tuple, index } => format!("{}.{}", self.value(tuple), self.field(tuple, *index)),
            Prim::PackClosure { function, environment } => format!("PackClosure {} {}", a(function), a(environment)),
            Prim::ClosureEnvironment(closure) => format!("ClosureEnvironment {}", a(closure)),
            Prim::LookupEvidence { evidence, prefix, .. } => {
                format!("LookupEvidence {} after {}", a(evidence), t(prefix))
            },
            Prim::RestEvidence { evidence, prefix } => format!("RestEvidence {} after {}", a(evidence), t(prefix)),
            Prim::ReadCapabilities(evidence) => format!("ReadCapabilities {}", a(evidence)),
            Prim::EvidenceInto(capabilities) => format!("EvidenceInto {}", a(capabilities)),
            Prim::MakeEvidence(items) => {
                let items = items.iter().map(|item| match item {
                    EvidenceItem::Capability(_, value) => self.value(value),
                    EvidenceItem::Splice(value) => format!("..{}", self.value(value)),
                });
                format!("MakeEvidence [{}]", items.collect::<Vec<_>>().join(", "))
            },
            Prim::StackAlloc { value, immutable: true } => format!("StackAlloc immutable {}", a(value)),
            Prim::StackAlloc { value, immutable: false } => format!("StackAlloc {}", a(value)),
            Prim::StackAllocUninit(typ) => format!("StackAllocUninit {}", t(typ)),
            Prim::StackAllocBytes(size) => format!("StackAllocBytes {}", a(size)),
            Prim::GlobalAddress(id) => format!("GlobalAddress {}", a(&Value::Definition(*id))),
            Prim::MemCopy { destination, source, size } => {
                format!("MemCopy {} {} {}", a(destination), a(source), a(size))
            },
            Prim::PointerOffset { pointer, offset } => format!("PointerOffset {} {}", a(pointer), a(offset)),
            Prim::AllocShared(value) => format!("AllocShared {}", a(value)),
            Prim::Store { pointer, value } => format!("Store {} {}", a(pointer), a(value)),
            Prim::GetFieldPtr { struct_ptr, struct_type, index } => {
                format!("GetFieldPtr {} {} {index}", a(struct_ptr), t(struct_type))
            },
            Prim::Instantiate(id, bindings) => {
                let bindings: String = bindings.iter().map(|typ| format!(" {}", t(typ))).collect();
                format!("Instantiate {}{bindings}", a(&Value::Definition(*id)))
            },
            Prim::Extern(name) => format!("Extern {name}"),
            Prim::SizeOf(typ) => format!("SizeOf {}", t(typ)),
            Prim::ArrayLen(typ) => format!("ArrayLen {}", t(typ)),
            Prim::AtomicLoad { pointer, .. } => format!("AtomicLoad {}", a(pointer)),
            Prim::AtomicStore { pointer, value, .. } => format!("AtomicStore {} {}", a(pointer), a(value)),
            Prim::AtomicRmw { op, pointer, value, .. } => format!("AtomicRmw {op:?} {} {}", a(pointer), a(value)),
            Prim::AtomicCmpxchg { pointer, expected, desired, .. } => {
                format!("AtomicCmpxchg {} {} {}", a(pointer), a(expected), a(desired))
            },
            Prim::ReifyResume => "ReifyResume".to_string(),
            Prim::UnwindMarker => "UnwindMarker".to_string(),
            Prim::Undefined => "Undefined".to_string(),
        }
    }
}
