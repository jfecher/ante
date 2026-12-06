//! The frame stack of a handle whose cases resume outside of tail position. Such a case pushes
//! a frame holding what the code after its resume needs.
//!
//! Frames live in chunks which are never moved or reallocated. The first chunk is a buffer of
//! [INLINE_FRAMES] frames on the stack of the function containing the handle. Each later chunk
//! is heap allocated with twice the frames of the one before it.
use crate::{iterator_extensions::mapvec, lexer::token::IntegerKind, mir::types::MAX_ALIGNMENT};

use super::{
    BinaryOp, ContKind, Definition, DefinitionId, Expr, Prim, Program, Type, UnaryOp, Value,
    edit::{
        Binding, address, bind, field_pointer, free, is_null, malloc, new_definition, null_pointer, pointers_equal,
        store_field, usz,
    },
};

/// The number of frames in the chunk on the stack of the function containing the handle
const INLINE_FRAMES: u32 = 4;

/// The field of a frame holding its tag, after the union of what each kind of frame saves
pub(super) const TAG: u32 = 1;

/// A frame holding one of the given variants, followed by the tag telling which
pub(super) fn frame_type(variants: Vec<Type>) -> Type {
    Type::tuple(vec![Type::union(variants), Type::int(IntegerKind::U32)])
}

/// Bytes before the first frame of a heap chunk, holding its header. A multiple of
/// [MAX_ALIGNMENT] so frames are aligned.
const CHUNK_HEADER_SIZE: usize = 32;
const _: () = assert!(CHUNK_HEADER_SIZE % MAX_ALIGNMENT as usize == 0);

/// Fields of the state of a frame stack
pub(super) mod field {
    /// Where the next frame will be pushed
    pub(crate) const TOP: u32 = 0;
    /// The end of the current chunk's frames
    pub(crate) const END: u32 = 1;
    /// The first frame of the current chunk
    pub(crate) const BASE: u32 = 2;
    /// The current chunk if it's heap allocated, otherwise null
    pub(crate) const CHUNK: u32 = 3;
    /// The number of frames the current chunk holds
    pub(crate) const CAPACITY: u32 = 4;
    /// The size of each frame. Only used when the frame type isn't known statically.
    pub(crate) const STRIDE: u32 = 5;
    /// The offset of the tag within each frame. Only used when the frame type isn't known statically.
    pub(crate) const TAG_OFFSET: u32 = 6;
    pub(crate) const COUNT: u32 = 7;
}

/// The frame stack of a handle. Lives on the stack of the function containing it.
pub(super) fn state_type() -> Type {
    Type::tuple(mapvec(0..field::COUNT, field_type))
}

/// The pointer fields of the state come before its integer fields
pub(super) fn field_type(field: u32) -> Type {
    if field < field::CAPACITY { Type::POINTER } else { Type::USZ }
}

/// The start of each heap chunk. It holds the state's base, end, chunk and capacity fields from
/// before the chunk was pushed, which are restored once all of its frames are popped.
fn chunk_header_type() -> Type {
    Type::tuple(vec![Type::POINTER, Type::POINTER, Type::POINTER, Type::USZ])
}

type Bindings = Vec<Binding>;

fn offset(definition: &mut Definition, bindings: &mut Bindings, pointer: Value, offset: Value) -> Value {
    bind(definition, bindings, Type::POINTER, Prim::PointerOffset { pointer, offset })
}

/// The fields of a frame stack loaded from its pointer
#[derive(Clone, Copy)]
pub(super) struct State {
    state: Value,
    fields: Value,
}

impl State {
    pub(super) fn load(definition: &mut Definition, bindings: &mut Bindings, state: Value) -> Self {
        let fields = bind(definition, bindings, state_type(), Prim::Unary(UnaryOp::Deref, state));
        State { state, fields }
    }

    pub(super) fn get(self, definition: &mut Definition, bindings: &mut Bindings, field: u32) -> Value {
        bind(definition, bindings, field_type(field), Prim::IndexTuple { tuple: self.fields, index: field })
    }

    fn set(self, definition: &mut Definition, bindings: &mut Bindings, field: u32, value: Value) {
        store_field(definition, bindings, self.state, &state_type(), field, value);
    }
}

/// Builds an empty frame stack for frames of the given type, which ends with their tag. Its
/// first chunk is on the stack of the definition. Returns the pointer to its state and the size
/// of a frame.
pub(super) fn new_stack(definition: &mut Definition, bindings: &mut Bindings, frame_type: Type) -> (Value, Value) {
    let chunk_type = Type::array_with_length(Type::u32(INLINE_FRAMES), frame_type);
    let chunk = bind(definition, bindings, Type::POINTER, Prim::StackAllocUninit(chunk_type));
    let stride = bind(definition, bindings, Type::USZ, Prim::SizeOf(frame_type));
    let capacity = usz(INLINE_FRAMES as usize);
    let size = bind(definition, bindings, Type::USZ, Prim::Binary(BinaryOp::MulInt, stride, capacity));
    let end = offset(definition, bindings, chunk, size);

    let tag = field_pointer(definition, bindings, chunk, &frame_type, TAG);
    let tag = address(definition, bindings, tag);
    let first_frame = address(definition, bindings, chunk);
    let tag_offset = bind(definition, bindings, Type::USZ, Prim::Binary(BinaryOp::SubInt, tag, first_frame));

    let no_chunk = null_pointer(definition, bindings);
    let state = Prim::MakeTuple(vec![chunk, end, chunk, no_chunk, capacity, stride, tag_offset]);
    let state = bind(definition, bindings, state_type(), state);
    let state = bind(definition, bindings, Type::POINTER, Prim::StackAlloc { value: state, immutable: false });
    (state, stride)
}

/// The non-generic functions every frame stack shares
#[derive(Clone, Copy)]
pub(super) struct FrameStack {
    /// A `fn (state: Pointer) (stride: Usz) -> Pointer` which pushes a frame and returns it
    pub(super) push: DefinitionId,
    /// A `fn (state: Pointer) (stride: Usz) -> Pointer` which pops a frame and returns it, or
    /// null if there are none
    pub(super) pop: DefinitionId,
}

impl FrameStack {
    pub(super) fn new(program: &mut Program) -> Self {
        let push = build_push();
        let pop = build_pop();
        let ids = FrameStack { push: push.id, pop: pop.id };
        program.definitions.insert(push.id, push);
        program.definitions.insert(pop.id, pop);
        ids
    }
}

/// A new `fn (state: Pointer) (stride: Usz) -> Pointer`, returning its two parameters as well
fn new_helper(name: &str) -> (Definition, Value, Value) {
    let (definition, parameters) =
        new_definition(name, 0, vec![Type::POINTER, Type::USZ], Type::NO_CLOSURE_ENV, Type::POINTER);
    (definition, parameters[0], parameters[1])
}

fn build_push() -> Definition {
    let (mut definition, state_pointer, stride) = new_helper("handle_frame_push");
    let d = &mut definition;

    let mut entry = Vec::new();
    let state = State::load(d, &mut entry, state_pointer);
    let top = state.get(d, &mut entry, field::TOP);
    let end = state.get(d, &mut entry, field::END);
    let is_full = pointers_equal(d, &mut entry, top, end);

    // Pushing a frame bumps the top past it
    let frame = d.new_var(Type::POINTER);
    let push = d.new_cont(ContKind::Join, vec![frame]);
    let mut body = Vec::new();
    let new_top = offset(d, &mut body, Value::Var(frame), stride);
    state.set(d, &mut body, field::TOP, new_top);
    d.conts[push].body = Some(d.returning(body, Value::Var(frame)));

    // The chunk is full, so allocate a new one with twice its frames, starting with the old state.
    // Its remaining space is only the tail of the last frame, so the old chunk's frames needn't
    // be revisited until every frame of the new one is popped.
    let mut grow = Vec::new();
    let capacity = state.get(d, &mut grow, field::CAPACITY);
    let new_capacity = bind(d, &mut grow, Type::USZ, Prim::Binary(BinaryOp::MulInt, capacity, usz(2)));
    let frames_size = bind(d, &mut grow, Type::USZ, Prim::Binary(BinaryOp::MulInt, new_capacity, stride));
    let size = bind(d, &mut grow, Type::USZ, Prim::Binary(BinaryOp::AddInt, frames_size, usz(CHUNK_HEADER_SIZE)));
    let chunk = malloc(d, &mut grow, size);
    let base = state.get(d, &mut grow, field::BASE);
    let old_chunk = state.get(d, &mut grow, field::CHUNK);
    let header = bind(d, &mut grow, chunk_header_type(), Prim::MakeTuple(vec![base, end, old_chunk, capacity]));
    bind(d, &mut grow, Type::UNIT, Prim::Store { pointer: chunk, value: header });
    let new_base = offset(d, &mut grow, chunk, usz(CHUNK_HEADER_SIZE));
    let new_end = offset(d, &mut grow, new_base, frames_size);
    state.set(d, &mut grow, field::END, new_end);
    state.set(d, &mut grow, field::BASE, new_base);
    state.set(d, &mut grow, field::CHUNK, chunk);
    state.set(d, &mut grow, field::CAPACITY, new_capacity);
    let push_new = d.push(Expr::Jump { cont: push, arguments: vec![new_base] });
    let grow = d.prepend(grow, push_new);

    let push_top = d.push(Expr::Jump { cont: push, arguments: vec![top] });
    let branch = d.push(Expr::If { condition: is_full, then: grow, else_: push_top });
    let branch = d.push(Expr::LetCont { conts: vec![push], rest: branch });
    d.body = d.prepend(entry, branch);
    definition
}

fn build_pop() -> Definition {
    let (mut definition, state_pointer, stride) = new_helper("handle_frame_pop");
    let d = &mut definition;

    let mut entry = Vec::new();
    let state = State::load(d, &mut entry, state_pointer);
    let top = state.get(d, &mut entry, field::TOP);
    let base = state.get(d, &mut entry, field::BASE);
    let at_base = pointers_equal(d, &mut entry, top, base);

    // Popping makes the frame below the top the new top
    let popped_top = d.new_var(Type::POINTER);
    let pop = d.new_cont(ContKind::Join, vec![popped_top]);
    let mut body = Vec::new();
    let top_address = address(d, &mut body, Value::Var(popped_top));
    let frame_address = bind(d, &mut body, Type::USZ, Prim::Binary(BinaryOp::SubInt, top_address, stride));
    let frame = bind(d, &mut body, Type::POINTER, Prim::Unary(UnaryOp::Transmute, frame_address));
    state.set(d, &mut body, field::TOP, frame);
    d.conts[pop].body = Some(d.returning(body, frame));

    // The current chunk is empty. If it's the stack chunk there are no frames left.
    let mut chunk_empty = Vec::new();
    let chunk = state.get(d, &mut chunk_empty, field::CHUNK);
    let is_inline = is_null(d, &mut chunk_empty, chunk);

    let mut empty = Vec::new();
    let no_frame = null_pointer(d, &mut empty);
    let empty = d.returning(empty, no_frame);

    // Otherwise free it and return to the previous chunk, which was full when this one was pushed
    let mut free_chunk = Vec::new();
    let header = bind(d, &mut free_chunk, chunk_header_type(), Prim::Unary(UnaryOp::Deref, chunk));
    let [old_base, old_end, old_chunk, old_capacity] = [0, 1, 2, 3].map(|index| {
        let typ = if index == 3 { Type::USZ } else { Type::POINTER };
        bind(d, &mut free_chunk, typ, Prim::IndexTuple { tuple: header, index })
    });
    free(d, &mut free_chunk, chunk);
    state.set(d, &mut free_chunk, field::END, old_end);
    state.set(d, &mut free_chunk, field::BASE, old_base);
    state.set(d, &mut free_chunk, field::CHUNK, old_chunk);
    state.set(d, &mut free_chunk, field::CAPACITY, old_capacity);
    let pop_previous = d.push(Expr::Jump { cont: pop, arguments: vec![old_end] });
    let free_chunk = d.prepend(free_chunk, pop_previous);

    let chunk_branch = d.push(Expr::If { condition: is_inline, then: empty, else_: free_chunk });
    let chunk_empty = d.prepend(chunk_empty, chunk_branch);

    let pop_top = d.push(Expr::Jump { cont: pop, arguments: vec![top] });
    let branch = d.push(Expr::If { condition: at_base, then: chunk_empty, else_: pop_top });
    let branch = d.push(Expr::LetCont { conts: vec![pop], rest: branch });
    d.body = d.prepend(entry, branch);
    definition
}
