//! The vectors files: what a converter does, and what two hellos agree on,
//! recorded as text (frozen).
//!
//! A vectors file outlives the code it was made with, and code in another
//! language is checked against it too. So there is one way to write each file:
//! a reader here refuses everything else, and writing what was read gives the
//! same bytes.
//!
//! This module has the lines both kinds share, and the file of one converter:
//!
//! ```text
//! heph-vectors 1
//!
//! down TargetDef
//! in 0a04…
//! out 0a04…
//!
//! outbound 12
//! in -
//! call 3 0a02…
//! got -
//! refuse unrepresentable
//! ```
//!
//! `call` is the call that the converter of an op makes from a request, and
//! `got` is the answer to that call. [`record`] writes these files, and checks
//! that the converters still do what is in them. [`agreement`] has the file of
//! the handshake, `agree.vectors`.

pub mod agreement;
pub mod record;
#[cfg(test)]
mod tests;

use crate::agree::shown;
use std::collections::VecDeque;

/// The first line of every vectors file.
pub const HEADER: &str = "heph-vectors 1";

/// How much of a line an error shows.
const LINE_SHOWN_BYTES: usize = 80;

/// Why a file is not a vectors file, and where.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {problem}")]
pub struct Error {
    /// Counted from 1.
    pub line: usize,
    pub problem: Problem,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Problem {
    #[error("a vectors file starts with `{HEADER}`")]
    Header,
    #[error("the file does not end in a line feed")]
    NoLineFeed,
    /// For example a CR, a tab or another control byte, a byte order mark, or
    /// anything else that is not ASCII.
    #[error("a character that is not printable ASCII")]
    Character,
    #[error("a space at the end of the line")]
    TrailingSpace,
    #[error("a file without records")]
    NoRecords,
    #[error("expected {expected}, not \"{}\"", shown(found, LINE_SHOWN_BYTES))]
    Unexpected {
        expected: &'static str,
        found: String,
    },
    #[error("expected {expected}, and there is nothing")]
    Ends { expected: &'static str },
    #[error("\"{name}\" is in the table twice")]
    DoubleName { name: String },
    /// Only writing gives this: the value holds something that no file can hold.
    #[error("it would not be read back as it was written")]
    NotReadBack,
}

/// What a converter was given and what it did, for each of its functions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub records: Vec<Record>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub function: Function,
    /// The message given, or the request of the op.
    pub input: Vec<u8>,
    pub end: End,
}

/// A function of a converter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Function {
    /// Converts a message from older to newer. The name of the message leaves
    /// out the package, and the name of a nested message has dots.
    Up(String),
    /// Converts a message from newer to older.
    Down(String),
    /// An op that this side calls, and the calls that were made in its place.
    Outbound { op: u32, calls: Vec<Call> },
    /// An op that the other side calls, and the calls that were made in its
    /// place.
    Inbound { op: u32, calls: Vec<Call> },
}

/// One call that a converted op made, and the reply to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub op: u32,
    pub request: Vec<u8>,
    pub reply: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    Out(Vec<u8>),
    Refuse(Refuse),
}

/// Why a converter refuses. These words are frozen. The text of an error
/// message is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refuse {
    Malformed,
    Unrepresentable,
}

impl Refuse {
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Refuse::Malformed => "malformed",
            Refuse::Unrepresentable => "unrepresentable",
        }
    }
}

impl File {
    /// Reads the vectors of one converter.
    pub fn read(bytes: &[u8]) -> Result<Self, Error> {
        let records = blocks(bytes)?.into_iter().map(record);
        let records = records.collect::<Result<_, _>>()?;
        Ok(File { records })
    }

    /// The only text for these records. Fails on a value that no file can hold:
    /// no records, an invalid name, or op 0.
    pub fn write(&self) -> Result<String, Error> {
        let mut text = format!("{HEADER}\n");
        for record in &self.records {
            text.push('\n');
            let calls: &[Call] = match &record.function {
                Function::Up(message) => {
                    line(&mut text, &["up", message]);
                    &[]
                }
                Function::Down(message) => {
                    line(&mut text, &["down", message]);
                    &[]
                }
                Function::Outbound { op, calls } => {
                    line(&mut text, &["outbound", &op.to_string()]);
                    calls
                }
                Function::Inbound { op, calls } => {
                    line(&mut text, &["inbound", &op.to_string()]);
                    calls
                }
            };
            line(&mut text, &["in", &to_hex(&record.input)]);
            for call in calls {
                let request = to_hex(&call.request);
                line(&mut text, &["call", &call.op.to_string(), &request]);
                line(&mut text, &["got", &to_hex(&call.reply)]);
            }
            match &record.end {
                End::Out(bytes) => line(&mut text, &["out", &to_hex(bytes)]),
                End::Refuse(why) => line(&mut text, &["refuse", why.word()]),
            }
        }
        checked(text, |bytes| Ok(File::read(bytes)? == *self))
    }
}

fn record(mut block: Block<'_>) -> Result<Record, Error> {
    const HEAD: &str = "`up` or `down` and a message, or `outbound` or `inbound` and an op id";
    const END: &str =
        "`out` and a message in hex, or `refuse malformed` or `refuse unrepresentable`";
    const CALL_OR_END: &str = "`call`, an op id and a message in hex, or `out`, or `refuse`";

    let mut function = block.take(HEAD, |words| match *words {
        ["up", name] => is_message(name).then(|| Function::Up(name.to_owned())),
        ["down", name] => is_message(name).then(|| Function::Down(name.to_owned())),
        ["outbound", op] => Some(Function::Outbound {
            op: number(op)?,
            calls: Vec::new(),
        }),
        ["inbound", op] => Some(Function::Inbound {
            op: number(op)?,
            calls: Vec::new(),
        }),
        _ => None,
    })?;
    let input = block.message("in", "`in` and a message in hex")?;
    if let Function::Outbound { calls, .. } | Function::Inbound { calls, .. } = &mut function {
        while block.starts_with("call ") {
            let (op, request) = block.take(CALL_OR_END, |words| match *words {
                ["call", op, request] => Some((number(op)?, from_hex(request)?)),
                _ => None,
            })?;
            let reply = block.message("got", "`got` and a message in hex")?;
            calls.push(Call { op, request, reply });
        }
    }
    let end = block.take(END, |words| match *words {
        ["out", bytes] => from_hex(bytes).map(End::Out),
        ["refuse", why] => [Refuse::Malformed, Refuse::Unrepresentable]
            .into_iter()
            .find(|w| w.word() == why)
            .map(End::Refuse),
        _ => None,
    })?;
    block.finish()?;
    Ok(Record {
        function,
        input,
        end,
    })
}

/// The lines between two empty ones, with their numbers.
struct Block<'a> {
    lines: VecDeque<&'a str>,
    /// The number of the next line.
    next: usize,
}

impl<'a> Block<'a> {
    /// The next line, split at each space and read by `read`, which gives
    /// `None` where it is not `expected`.
    fn take<T>(
        &mut self,
        expected: &'static str,
        read: impl FnOnce(&[&'a str]) -> Option<T>,
    ) -> Result<T, Error> {
        let line = self.next;
        let problem = match self.lines.pop_front() {
            None => Problem::Ends { expected },
            Some(text) => {
                self.next += 1;
                let words: Vec<&str> = text.split(' ').collect();
                if let Some(value) = read(&words) {
                    return Ok(value);
                }
                let found = text.to_owned();
                Problem::Unexpected { expected, found }
            }
        };
        Err(Error { line, problem })
    }

    /// A line of `word` and a message.
    fn message(&mut self, word: &str, expected: &'static str) -> Result<Vec<u8>, Error> {
        self.take(expected, |words| match *words {
            [first, bytes] if first == word => from_hex(bytes),
            _ => None,
        })
    }

    fn starts_with(&self, prefix: &str) -> bool {
        self.lines.front().is_some_and(|l| l.starts_with(prefix))
    }

    /// Nothing may follow the end of a record.
    fn finish(mut self) -> Result<(), Error> {
        if self.lines.is_empty() {
            return Ok(());
        }
        self.take("an empty line or the end of the file", |_| None)
    }
}

/// Everything below the header, cut at each empty line. No block is empty, and
/// there is at least one block.
fn blocks(bytes: &[u8]) -> Result<Vec<Block<'_>>, Error> {
    const RECORD: &str = "a record after an empty line";

    let fail = |line, problem| Err(Error { line, problem });
    let mut blocks: Vec<Block<'_>> = Vec::new();
    let mut lines = 0;
    for (index, raw) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        let line = index + 1;
        lines = line;
        let (raw, ended) = match raw.strip_suffix(b"\n") {
            Some(raw) => (raw, true),
            None => (raw, false),
        };
        let printable = raw.iter().all(|b| matches!(b, b' '..=b'~'));
        // ASCII is UTF-8, so the second test only turns the bytes into text.
        let Some(text) = str::from_utf8(raw).ok().filter(|_| printable) else {
            return fail(line, Problem::Character);
        };
        if text.ends_with(' ') {
            return fail(line, Problem::TrailingSpace);
        }
        if line == 1 && text != HEADER {
            return fail(line, Problem::Header);
        }
        if !ended {
            return fail(line, Problem::NoLineFeed);
        }
        if line == 1 {
            continue;
        }
        let unexpected = |expected| {
            let found = text.to_owned();
            fail(line, Problem::Unexpected { expected, found })
        };
        match (text.is_empty(), blocks.last_mut()) {
            (false, None) => return unexpected("an empty line after the first"),
            (false, Some(block)) => block.lines.push_back(text),
            (true, Some(block)) if block.lines.is_empty() => return unexpected(RECORD),
            (true, _) => blocks.push(Block {
                lines: VecDeque::new(),
                next: line + 1,
            }),
        }
    }
    match blocks.last() {
        _ if lines == 0 => fail(1, Problem::Header),
        None => fail(lines + 1, Problem::NoRecords),
        Some(last) if last.lines.is_empty() => fail(lines + 1, Problem::Ends { expected: RECORD }),
        Some(_) => Ok(blocks),
    }
}

/// Appends one line of words.
fn line(text: &mut String, words: &[&str]) {
    text.push_str(&words.join(" "));
    text.push('\n');
}

/// `text`, if reading it gives the value it was written from.
fn checked(
    text: String,
    is_same: impl FnOnce(&[u8]) -> Result<bool, Error>,
) -> Result<String, Error> {
    if is_same(text.as_bytes())? {
        return Ok(text);
    }
    let problem = Problem::NotReadBack;
    Err(Error { line: 1, problem })
}

/// An encoded message in lower-case hex, an empty one as `-`.
fn to_hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".to_owned();
    }
    hex::encode(bytes)
}

fn from_hex(word: &str) -> Option<Vec<u8>> {
    if word == "-" {
        return Some(Vec::new());
    }
    let one_way = !word.is_empty() && !word.bytes().any(|b| b.is_ascii_uppercase());
    hex::decode(word).ok().filter(|_| one_way)
}

/// A number from 1 on, in decimal, without a sign or a leading zero.
fn number(word: &str) -> Option<u32> {
    let one_way = !word.starts_with(['0', '+']);
    word.parse().ok().filter(|_| one_way)
}

/// Whether `name` is the name of a message: identifiers joined with dots.
fn is_message(name: &str) -> bool {
    name.split('.').all(|part| {
        let mut bytes = part.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}
