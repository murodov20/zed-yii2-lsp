//! Text position helpers: conversion between byte offsets and LSP positions.

use serde::Serialize;

/// How the client counts columns (negotiated at `initialize`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
}

/// A position that remembers its column both in UTF-8 bytes and UTF-16 units,
/// so it can be reported in whichever encoding the client negotiated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Pos {
    pub line: u32,
    pub col8: u32,
    pub col16: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Span {
    pub start: Pos,
    pub end: Pos,
}

impl Pos {
    pub fn to_lsp(self, enc: Encoding) -> lsp_types::Position {
        lsp_types::Position {
            line: self.line,
            character: match enc {
                Encoding::Utf8 => self.col8,
                Encoding::Utf16 => self.col16,
            },
        }
    }
}

impl Span {
    pub fn to_lsp(self, enc: Encoding) -> lsp_types::Range {
        lsp_types::Range { start: self.start.to_lsp(enc), end: self.end.to_lsp(enc) }
    }
}

/// Byte offset -> position (line/columns). Offsets past the end clamp to the end.
pub fn pos_at(text: &str, offset: usize) -> Pos {
    let offset = offset.min(text.len());
    let line_start = text[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line = text[..line_start].bytes().filter(|b| *b == b'\n').count() as u32;
    let slice = &text[line_start..floor_char_boundary(text, offset)];
    Pos { line, col8: slice.len() as u32, col16: slice.encode_utf16().count() as u32 }
}

pub fn span_at(text: &str, start: usize, end: usize) -> Span {
    Span { start: pos_at(text, start), end: pos_at(text, end) }
}

/// LSP position -> byte offset. Returns `None` if the line does not exist.
pub fn offset_at(text: &str, pos: lsp_types::Position, enc: Encoding) -> Option<usize> {
    let mut line_start = 0usize;
    for _ in 0..pos.line {
        line_start += text[line_start..].find('\n')? + 1;
    }
    let line_end = text[line_start..].find('\n').map(|i| line_start + i).unwrap_or(text.len());
    let line = &text[line_start..line_end];
    let want = pos.character as usize;
    match enc {
        Encoding::Utf8 => Some(line_start + floor_char_boundary(line, want.min(line.len()))),
        Encoding::Utf16 => {
            let mut units = 0usize;
            for (i, ch) in line.char_indices() {
                if units >= want {
                    return Some(line_start + i);
                }
                units += ch.len_utf16();
            }
            Some(line_end)
        }
    }
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_utf16() {
        let text = "<?php\n$a = 'ўзбек'; Yii::$app->db;\n";
        let off = text.find("db").unwrap();
        let p = pos_at(text, off);
        assert_eq!(p.line, 1);
        assert!(p.col8 > p.col16);
        let back = offset_at(text, p.to_lsp(Encoding::Utf16), Encoding::Utf16).unwrap();
        assert_eq!(back, off);
        let back8 = offset_at(text, p.to_lsp(Encoding::Utf8), Encoding::Utf8).unwrap();
        assert_eq!(back8, off);
    }
}
