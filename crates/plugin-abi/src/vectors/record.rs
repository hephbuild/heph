//! Writes what converters do into their vectors files, and checks that they still do it.
//!
//! The author of a converter gives example messages for each of its functions, and [`hold`] runs the
//! converter on them. Each example runs as on a connection at the number before, with every feature
//! that number has. `protogen` refuses a function without a record, and hashes the file into the
//! digest of its number.

use super::{Call, End, File, Function, HEADER, Record, Refuse as Word};
use crate::codec::Past;
use crate::feature::{Feature, Features, Why};
use crate::op::Terms;
use crate::reshape::{Hop, Refuse, Reshaped, Step};
use buffa::{DecodeOptions, Message, MessageName};
use std::collections::BTreeSet;
use std::path::Path;

/// If this environment variable is set, the tests that call [`hold`] write the files.
pub const UPDATE: &str = "HEPH_VECTORS_UPDATE";

/// A number with a converter, and the function that gives its examples.
pub type Converter = (u32, fn(&mut Recording));

/// What a converter's functions did with its examples, in the order they were given.
#[derive(Debug)]
pub struct Recording {
    number: u32,
    terms: Terms,
    records: Vec<Record>,
    /// Examples that no peer can send, and results that no peer may get.
    wrong: Vec<String>,
}

/// What an op's converter takes and gives: a message, or `()` where a one-way op has no reply.
pub trait Payload {
    fn written(&self, number: u32, features: &Features) -> Result<Vec<u8>, String>;
}

impl<M: Past + Message> Payload for M {
    fn written(&self, number: u32, features: &Features) -> Result<Vec<u8>, String> {
        let checked = self.check(number, features);
        checked.map_err(|bad| format!("no message of number {number}: {bad}"))?;
        Ok(self.encode_to_vec())
    }
}

impl Payload for () {
    fn written(&self, _: u32, _: &Features) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

impl Recording {
    fn of(number: u32, features: &'static [&'static Feature]) -> Self {
        let before = number.saturating_sub(1);
        let features = Features::new(features, |f| (f.since > before).then_some(Why::Predates));
        let terms = Terms {
            number: before,
            features,
            decode: DecodeOptions::new(),
            longest: u32::MAX,
            longest_raw: usize::MAX,
        };
        Self {
            number,
            terms,
            records: Vec::new(),
            wrong: Vec::new(),
        }
    }

    /// Records `up` and `down` of a message, with everything inside it converted too. `older` are
    /// messages of the number before, and `newer` are messages of this number.
    pub fn message<M>(&mut self, older: Vec<M>, newer: Vec<M>)
    where
        M: Reshaped + Message + MessageName,
    {
        let (before, name) = (self.terms.number, M::NAME.to_owned());
        let up = (Function::Up(name.clone()), before, self.number);
        self.step(up, older, M::up);
        let down = (Function::Down(name), self.number, before);
        self.step(down, newer, M::down);
    }

    fn step<M>(&mut self, (way, from, to): (Function, u32, u32), examples: Vec<M>, step: Step<M>)
    where
        M: Past + Message,
    {
        for mut message in examples {
            let input = self.written(&way, "the example", &message, from);
            let done = step(&mut message, self.number, &mut Hop::of(&self.terms));
            let end = self.end(&way, done.map(|()| message), to);
            self.push(way.clone(), input, end);
        }
    }

    /// A peer at the number before calls `op`, and this side has `new` in its place. Each example is
    /// a request that comes in, and the reply that `new` gives. `request` and `reply` are functions of
    /// the converter, and all their messages are at this number.
    pub fn inbound<Q: Payload, R: Payload, Request: Payload, Reply: Payload>(
        &mut self,
        (op, new): (u32, u32),
        examples: Vec<(Q, R)>,
        request: impl Fn(Q, &mut Hop<'_>) -> Result<Request, Refuse>,
        reply: impl Fn(R, &mut Hop<'_>) -> Result<Reply, Refuse>,
    ) {
        let way = |calls| Function::Inbound { op, calls };
        self.op(way, new, examples, request, reply);
    }

    /// This side calls `op`, and a peer at the number before has `old` in its place.
    pub fn outbound<Q: Payload, R: Payload, Request: Payload, Reply: Payload>(
        &mut self,
        (op, old): (u32, u32),
        examples: Vec<(Q, R)>,
        request: impl Fn(Q, &mut Hop<'_>) -> Result<Request, Refuse>,
        reply: impl Fn(R, &mut Hop<'_>) -> Result<Reply, Refuse>,
    ) {
        let way = |calls| Function::Outbound { op, calls };
        self.op(way, old, examples, request, reply);
    }

    fn op<Q: Payload, R: Payload, Request: Payload, Reply: Payload>(
        &mut self,
        way: impl Fn(Vec<Call>) -> Function,
        other: u32,
        examples: Vec<(Q, R)>,
        request: impl Fn(Q, &mut Hop<'_>) -> Result<Request, Refuse>,
        reply: impl Fn(R, &mut Hop<'_>) -> Result<Reply, Refuse>,
    ) {
        let (at, number) = (way(Vec::new()), self.number);
        for (asked, answered) in examples {
            let input = self.written(&at, "the request", &asked, number);
            let turned = request(asked, &mut Hop::of(&self.terms));
            let (calls, end) = match self.end(&at, turned, number) {
                End::Out(request) => {
                    let got = self.written(&at, "the reply", &answered, number);
                    let turned = reply(answered, &mut Hop::of(&self.terms));
                    let call = Call {
                        op: other,
                        request,
                        reply: got,
                    };
                    (vec![call], self.end(&at, turned, number))
                }
                refused @ End::Refuse(_) => (Vec::new(), refused),
            };
            self.push(way(calls), input, end);
        }
    }

    /// A peer at the number before calls `op`, which this number does not have.
    pub fn removed<Q: Payload, Reply: Payload>(
        &mut self,
        op: u32,
        requests: Vec<Q>,
        answer: impl Fn(Q, &mut Hop<'_>) -> Result<Reply, Refuse>,
    ) {
        let calls = Vec::new();
        let way = Function::Inbound { op, calls };
        for request in requests {
            let input = self.written(&way, "the request", &request, self.number);
            let answered = answer(request, &mut Hop::of(&self.terms));
            let end = self.end(&way, answered, self.number);
            self.push(way.clone(), input, end);
        }
    }

    fn end(&mut self, way: &Function, done: Result<impl Payload, Refuse>, number: u32) -> End {
        match done {
            Ok(message) => End::Out(self.written(way, "what it gives", &message, number)),
            Err(_) => End::Refuse(Word::Malformed),
        }
    }

    fn written(&mut self, way: &Function, what: &str, m: &impl Payload, number: u32) -> Vec<u8> {
        let written = m.written(number, &self.terms.features);
        written.unwrap_or_else(|why| {
            self.wrong.push(format!("{}: {what} is {why}", head(way)));
            Vec::new()
        })
    }

    fn push(&mut self, function: Function, input: Vec<u8>, end: End) {
        self.records.push(Record {
            function,
            input,
            end,
        });
    }

    fn text(self) -> Result<String, String> {
        if !self.wrong.is_empty() {
            return Err(self.wrong.join("; "));
        }
        let records = self.records;
        File { records }.write().map_err(|err| err.to_string())
    }
}

/// The first line of the records of a function.
fn head(function: &Function) -> String {
    match function {
        Function::Up(message) => format!("up {message}"),
        Function::Down(message) => format!("down {message}"),
        Function::Outbound { op, .. } => format!("outbound {op}"),
        Function::Inbound { op, .. } => format!("inbound {op}"),
    }
}

/// Checks that each of `converters` gives for its examples what its file in `dir` has. Every vectors
/// file in `dir` must belong to one of them. The error lists everything that differs. With `update`
/// the files are written instead. `features` is the generated list of the protocol.
pub fn hold(
    dir: &Path,
    features: &'static [&'static Feature],
    converters: &[Converter],
    update: bool,
) -> Result<(), String> {
    let mut wrong = Vec::new();
    let mut known = BTreeSet::new();
    for (number, examples) in converters {
        let file = format!("r{number:04}.vectors");
        let mut recording = Recording::of(*number, features);
        examples(&mut recording);
        let held = recording.text().and_then(|now| {
            let path = dir.join(&file);
            if update {
                return std::fs::write(path, now).map_err(|err| err.to_string());
            }
            let was = std::fs::read_to_string(path)
                .map_err(|err| format!("{err}; {UPDATE}=1 writes what a new converter gives"))?;
            same(&was, &now)
        });
        if let Err(why) = held {
            wrong.push(format!("{file}: {why}"));
        }
        known.insert(file);
    }
    for file in files(dir)?.difference(&known) {
        wrong.push(format!(
            "{file}: nothing holds a converter to it: list its number with its examples"
        ));
    }
    if wrong.is_empty() {
        return Ok(());
    }
    Err(wrong.join("\n"))
}

fn files(dir: &Path) -> Result<BTreeSet<String>, String> {
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        entries => entries.map_err(|err| format!("listing {}: {err}", dir.display()))?,
    };
    let names = entries.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
    let names: std::io::Result<BTreeSet<String>> = names.collect();
    let mut names = names.map_err(|err| format!("listing {}: {err}", dir.display()))?;
    names.retain(|name| name.ends_with(".vectors"));
    Ok(names)
}

fn same(was: &str, now: &str) -> Result<(), String> {
    if was == now {
        return Ok(());
    }
    let (mut old, mut new) = (was.lines(), now.lines());
    // The first line after an empty one names the record that the lines after it belong to.
    let (mut line, mut of, mut starts) = (0_usize, HEADER, false);
    let (was, now) = loop {
        line = line.saturating_add(1);
        let (was, now) = (old.next(), new.next());
        if starts {
            of = now.or(was).unwrap_or(of);
        }
        starts = now == Some("");
        // If no line differs, the difference is in how the last line ends.
        if was != now || was.is_none() {
            break (was.unwrap_or("nothing"), now.unwrap_or("nothing"));
        }
    };
    Err(format!(
        "line {line}, of `{of}`: recorded is `{was}`, and the converter gives `{now}`. A merged \
         number's converter never does anything else than it did: undo the change. If the number is \
         not merged yet and this is meant, record it with {UPDATE}=1, then run \
         `cargo run -p protogen -- seal`"
    ))
}
