use ante::incremental::Db;
use ante::type_inference::dependency_graph::TypeCheckResult;
use ante::type_inference::types::{PrimitiveType, Type};
use dashmap::DashMap;
use lsp_types::*;
use ropey::Rope;

pub fn position_to_index(position: Position, rope: &Rope) -> Result<usize, ropey::Error> {
    let line_start = rope.try_line_to_char(position.line as usize)?;
    let base_u16 = rope.char_to_utf16_cu(line_start);
    // utf16_cu_to_char panics out of bounds; a character past EOL falls back to rope end.
    let target_u16 = (base_u16 + position.character as usize).min(rope.len_utf16_cu());
    Ok(rope.utf16_cu_to_char(target_u16))
}

pub fn index_to_position(index: usize, rope: &Rope) -> Result<Position, ropey::Error> {
    let line = rope.try_char_to_line(index)?;
    let line_start = rope.line_to_char(line);
    let char = rope.char_to_utf16_cu(index) - rope.char_to_utf16_cu(line_start);
    Ok(Position { line: line as u32, character: char as u32 })
}

pub fn lsp_range_to_rope_range(range: Range, rope: &Rope) -> Result<std::ops::Range<usize>, ropey::Error> {
    let start = position_to_index(range.start, rope)?;
    let end = position_to_index(range.end, rope)?;
    Ok(start..end)
}

pub fn rope_range_to_lsp_range(range: std::ops::Range<usize>, rope: &Rope) -> Result<Range, ropey::Error> {
    let start = index_to_position(range.start, rope)?;
    let end = index_to_position(range.end, rope)?;
    Ok(Range { start, end })
}

/// Convert an LSP `Position` (line + UTF-16 code-unit offset) to a byte offset
/// in the underlying file, as used by the Ante compiler's `Position::byte_index`.
pub fn position_to_byte_offset(position: Position, rope: &Rope) -> Option<usize> {
    let char_idx = position_to_index(position, rope).ok()?;
    Some(rope.char_to_byte(char_idx))
}

/// Convert a byte-indexed span (as produced by the Ante compiler's `Position::byte_index`)
/// to an LSP `Range`. Clamps indices to the rope length to avoid panics.
pub fn byte_range_to_lsp_range(start_byte: usize, end_byte: usize, rope: &Rope) -> Result<Range, ropey::Error> {
    let len = rope.len_bytes();
    let start_char = rope.byte_to_char(start_byte.min(len));
    let end_char = rope.byte_to_char(end_byte.min(len));
    rope_range_to_lsp_range(start_char..end_char, rope)
}

/// The live rope of an open file, else one built from its stored contents
pub fn rope_for_file(uri: &Url, disk_contents: &str, document_map: &DashMap<Url, Rope>) -> Rope {
    document_map.get(uri).map(|r| r.clone()).unwrap_or_else(|| Rope::from_str(disk_contents))
}

/// Tracks the tightest span seen so far that contains `byte_offset`
pub struct SpanSearcher {
    byte_offset: usize,
    best_span_len: usize,
}

impl SpanSearcher {
    pub fn new(byte_offset: usize) -> Self {
        Self { byte_offset, best_span_len: usize::MAX }
    }

    /// Returns `true` if `[start, end)` contains `byte_offset` and is strictly
    /// tighter than every previous accepted span. The caller is expected to record
    /// the matched candidate when this returns `true`.
    pub fn try_offer(&mut self, start: usize, end: usize) -> bool {
        if start <= self.byte_offset && self.byte_offset < end {
            let span_len = end - start;
            if span_len < self.best_span_len {
                self.best_span_len = span_len;
                return true;
            }
        }
        false
    }
}

/// Types to avoid showing to users
pub fn is_internal_only_type(typ: &Type) -> bool {
    matches!(typ, Type::Primitive(PrimitiveType::Error | PrimitiveType::NoClosureEnv))
}

pub fn typed_name(tc: &TypeCheckResult, compiler: &Db, name: &str, typ: &Type) -> Option<String> {
    let typ = typ.follow(&tc.bindings);
    if is_internal_only_type(typ) {
        return None;
    }
    let type_str = typ.display(&tc.bindings, &tc.result.context, compiler).hiding_unshared_environments();
    Some(format!("{name} : {type_str}"))
}

/// Walk backward from `byte_offset` through any identifier characters and return that prefix.
/// Empty if the cursor isn't adjacent to an identifier.
pub fn identifier_prefix_before(rope: &Rope, byte_offset: usize) -> String {
    identifier_before(&mut chars_before(rope, byte_offset))
}

/// The dotted path before the identifier at the cursor, which is `["Std", "IO"]` for `Std.IO.re|`.
/// This is None if no dot precedes that identifier, and empty when the dot follows
/// something other than a plain path as in `xs.[0].|`.
pub fn qualifier_before(rope: &Rope, byte_offset: usize) -> Option<Vec<String>> {
    let mut chars = chars_before(rope, byte_offset);
    identifier_before(&mut chars);

    let mut path = Vec::new();
    while chars.prev() == Some('.') {
        let name = identifier_before(&mut chars);
        if name.is_empty() {
            // `..` is a range rather than a member access
            if chars.prev() != Some('.') {
                return Some(Vec::new());
            }
            break;
        }
        path.push(name);
    }
    path.reverse();
    (!path.is_empty()).then_some(path)
}

fn chars_before(rope: &Rope, byte_offset: usize) -> ropey::iter::Chars<'_> {
    rope.chars_at(rope.byte_to_char(byte_offset.min(rope.len_bytes())))
}

/// Walk backward through any identifier characters, stopping in front of the first other character
fn identifier_before(chars: &mut ropey::iter::Chars) -> String {
    let mut collected: Vec<char> = Vec::new();
    while let Some(c) = chars.prev() {
        if c.is_alphanumeric() || c == '_' {
            collected.push(c);
        } else {
            chars.next();
            break;
        }
    }
    collected.iter().rev().collect()
}

/// Join doc-comment lines into a single [Documentation] separated by newlines.
pub fn format_doc_comments(comments: &[String]) -> Option<Documentation> {
    if comments.is_empty() {
        return None;
    }
    Some(Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value: comments.join("\n") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qualifier(text: &str) -> Option<Vec<String>> {
        qualifier_before(&Rope::from_str(text), text.len())
    }

    #[test]
    fn qualifier_before_reads_the_path_in_front_of_a_dot() {
        let path = |names: &[&str]| Some(names.iter().map(|name| name.to_string()).collect::<Vec<_>>());

        assert_eq!(qualifier("x = Std.IO."), path(&["Std", "IO"]));
        assert_eq!(qualifier("x = Std.IO.re"), path(&["Std", "IO"]));
        assert_eq!(qualifier("p."), path(&["p"]));
        assert_eq!(qualifier("0..Vec.le"), path(&["Vec"]));

        assert_eq!(qualifier("xs.[0]."), path(&[]));
        assert_eq!(qualifier("(f x).na"), path(&[]));

        assert_eq!(qualifier("x = pri"), None);
        assert_eq!(qualifier("1..n"), None);
        assert_eq!(qualifier(""), None);
    }
}
