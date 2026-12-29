//! A large text as it is being written, in pieces. One buffer that grows is copied each time it has to be a bigger one, and for a
//! moment both are there: an answer of 16 MB took 48. The pieces stay where they are, and go one by one when the answer is sent.

use std::fmt;
use std::io;

const PIECE: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct Chunks {
    done: Vec<Vec<u8>>,
    last: Vec<u8>,
}

impl Chunks {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many bytes there are.
    pub fn len(&self) -> usize {
        self.done.iter().chain([&self.last]).map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Put all of `other` behind what is there.
    pub fn append(&mut self, mut other: Self) {
        if !other.done.is_empty() {
            self.done.push(std::mem::take(&mut self.last));
            self.done.append(&mut other.done);
        }
        self.push(&other.last);
    }

    fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.last.len() >= PIECE {
                let full = std::mem::replace(&mut self.last, Vec::with_capacity(PIECE));
                self.done.push(full);
            }
            let (now, later) = bytes.split_at(bytes.len().min(PIECE - self.last.len()));
            self.last.extend_from_slice(now);
            bytes = later;
        }
    }

    /// The pieces, none of them empty.
    pub fn into_pieces(self) -> impl Iterator<Item = Vec<u8>> {
        self.done.into_iter().chain([self.last]).filter(|piece| !piece.is_empty())
    }

    /// All of it as one.
    pub fn into_vec(self) -> Vec<u8> {
        let mut all = Vec::with_capacity(self.len());
        self.into_pieces().for_each(|piece| all.extend_from_slice(&piece));
        all
    }
}

impl io::Write for Chunks {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.push(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What is written to it goes on as the inside of a JSON string, without the quotes at its ends.
pub struct InJsonString<'a, W>(pub &'a mut W);

impl<W: io::Write> fmt::Write for InJsonString<'_, W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        // all but a few characters stay as they are, so it is written in the runs between the others
        for run in text.split_inclusive(|c: char| c < ' ' || c == '"' || c == '\\') {
            let special = run.chars().next_back().filter(|c| *c < ' ' || *c == '"' || *c == '\\');
            let plain = &run[..run.len() - special.map_or(0, char::len_utf8)];
            self.0.write_all(plain.as_bytes()).map_err(|_| fmt::Error)?;
            if let Some(special) = special {
                let quoted = serde_json::Value::String(special.into()).to_string();
                self.0.write_all(&quoted.as_bytes()[1..quoted.len() - 1]).map_err(|_| fmt::Error)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::Write as _;

    use super::*;

    #[test]
    fn pieces_are_the_text_they_were_written_from() {
        let text: Vec<u8> = (0..PIECE * 3 + 17).map(|i| (i % 251) as u8).collect();
        for step in [1000, PIECE - 1, PIECE, PIECE + 1, text.len()] {
            let mut chunks = Chunks::new();
            text.chunks(step).for_each(|part| chunks.write_all(part).unwrap());
            assert_eq!(chunks.len(), text.len());
            let mut twice = Chunks::new();
            twice.write_all(b"before").unwrap();
            twice.append(chunks);
            twice.write_all(b"after").unwrap();
            assert_eq!(twice.len(), text.len() + 11);
            let pieces: Vec<Vec<u8>> = twice.into_pieces().collect();
            assert!(pieces.iter().all(|p| !p.is_empty() && p.len() <= PIECE));
            assert_eq!(pieces.concat(), [b"before", &text[..], b"after"].concat());
        }
        assert!(Chunks::new().is_empty() && Chunks::new().into_pieces().next().is_none());
    }

    #[test]
    fn a_text_in_a_json_string_is_escaped_as_serde_does_it() {
        let every: String = (0..0x300_u32).chain([0x2028, 0x1F600]).filter_map(char::from_u32).collect();
        for text in ["", "plain", "\"", "\\\\n\n", "a\tb\r\n\u{0}\u{1f}é\"", &every] {
            let mut out = Vec::new();
            // in two parts, as a writer gets it
            let middle = text.char_indices().nth(text.chars().count() / 2).map_or(0, |(i, _)| i);
            let mut inside = InJsonString(&mut out);
            write!(inside, "{}{}", &text[..middle], &text[middle..]).unwrap();
            assert_eq!(format!("\"{}\"", String::from_utf8(out).unwrap()), serde_json::to_string(text).unwrap());
        }
    }
}
