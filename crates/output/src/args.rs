//! The `output` clap group: `--json`, `--fields`, `--jq`.

use crate::jq::Jq;
use crate::write::{Printer, Style};
use crate::{Cancelled, Field, FieldId, Record, Selection};
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use futures::Stream;
use serde::Serialize;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Stdout, Write};
use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;

/// The output flags of one command, whose result is an `R` (or a list of
/// them). Flatten it into the command's clap struct:
///
/// ```ignore
/// #[command(flatten)]
/// out: output::JsonArgs<Row<'static>>,
/// ```
///
/// The three flags form one clap group, `output`, so another flag can
/// `conflicts_with = "output"`.
///
/// Parsing refuses (exit 2) a `--fields` that mixes replacing and adding
/// names, across repeated flags too: `deps,+driver` has no reading a user
/// would guess.
pub struct JsonArgs<R: Record + 'static> {
    json: bool,
    fields: Vec<FieldSel>,
    jq: Option<Jq>,
    /// The file the document goes to instead of stdout, once the command
    /// opened it ([`JsonArgs::write_to`]).
    file: Option<JsonFile>,
    _record: PhantomData<fn() -> R>,
}

/// The file a command's own flag (`run --json-out`) named, opened: the
/// document is written there instead of stdout.
#[derive(Debug, Clone)]
struct JsonFile {
    path: Arc<Path>,
    file: Arc<File>,
}

// The derived half of `JsonArgs`: clap's parse, before the cross-value check
// in `JsonArgs::from_arg_matches` (a value parser sees one value at a time).
#[derive(clap::Args)]
#[group(id = "output", multiple = true)]
struct Flags<R: Record + 'static> {
    /// Print the result as JSON on stdout, and nothing else there: a list as one array, a record as an object or `null`
    ///
    /// A list cut short is left without its `]`, stderr says why, and the command exits non-zero. See docs/JSON_OUTPUT.md.
    #[arg(long, help_heading = "Output")]
    json: bool,

    /// The JSON fields to print (implies --json)
    ///
    /// `a,b` replaces the default set, `+a,+b` adds to it, `all` is every field; `help` prints the table and what each costs.
    #[arg(
        long,
        value_name = "FIELDS",
        value_delimiter = ',',
        value_parser = FieldsParser::<R>::new(),
        help_heading = "Output"
    )]
    fields: Vec<FieldSel>,

    /// Filter the JSON through a jq expression (implies --json)
    ///
    /// Each result is printed on its own line: a string raw, anything else
    /// as compact JSON. A filter that fails while it runs exits 1.
    #[arg(long, value_name = "EXPR", value_parser = parse_jq, help_heading = "Output")]
    jq: Option<Jq>,

    #[arg(skip)]
    _record: PhantomData<fn() -> R>,
}

impl<R: Record + 'static> clap::Args for JsonArgs<R> {
    fn group_id() -> Option<clap::Id> {
        Flags::<R>::group_id()
    }

    fn augment_args(cmd: clap::Command) -> clap::Command {
        Flags::<R>::augment_args(cmd)
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Flags::<R>::augment_args_for_update(cmd)
    }
}

impl<R: Record + 'static> clap::FromArgMatches for JsonArgs<R> {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let Flags {
            json, fields, jq, ..
        } = Flags::<R>::from_arg_matches(matches)?;
        refuse_mixed_fields(R::FIELDS, &fields)?;
        Ok(Self {
            json,
            fields,
            jq,
            file: None,
            _record: PhantomData,
        })
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Refuse a `--fields` whose names (over every repetition of the flag) are
/// partly bare, replacing the default set, and partly `+`, adding to it.
fn refuse_mixed_fields(fields: &[Field], sels: &[FieldSel]) -> Result<(), clap::Error> {
    // `(adds, name)` of each named field, in order.
    let named = || {
        sels.iter().filter_map(|sel| {
            let (add, i) = match *sel {
                FieldSel::Set(i) => (false, i),
                FieldSel::Add(i) => (true, i),
                FieldSel::All | FieldSel::Help(_) => return None,
            };
            fields.get(i).map(|f| (add, f.name))
        })
    };
    let first = |want_add: bool| named().find_map(|(add, name)| (add == want_add).then_some(name));
    let (Some(replacing), Some(adding)) = (first(false), first(true)) else {
        return Ok(());
    };
    let mut names: Vec<&str> = Vec::new();
    for (_, name) in named() {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let exactly = names.join(",");
    let added = names
        .iter()
        .map(|n| format!("+{n}"))
        .collect::<Vec<_>>()
        .join(",");
    Err(clap::Error::raw(
        clap::error::ErrorKind::ArgumentConflict,
        format!(
            "`--fields` mixes replacing (`{replacing}`) and adding (`+{adding}`) names; \
             write `--fields {exactly}` for exactly those fields, or `--fields {added}` \
             to add them to the default set\n"
        ),
    ))
}

impl<R: Record + 'static> Clone for JsonArgs<R> {
    fn clone(&self) -> Self {
        Self {
            json: self.json,
            fields: self.fields.clone(),
            jq: self.jq.clone(),
            file: self.file.clone(),
            _record: PhantomData,
        }
    }
}

impl<R: Record + 'static> std::fmt::Debug for JsonArgs<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonArgs")
            .field("json", &self.json)
            .field("fields", &self.fields)
            .field("jq", &self.jq)
            .field("file", &self.file.as_ref().map(|f| &f.path))
            .finish()
    }
}

impl<R: Record + 'static> Default for JsonArgs<R> {
    fn default() -> Self {
        Self {
            json: false,
            fields: Vec::new(),
            jq: None,
            file: None,
            _record: PhantomData,
        }
    }
}

impl<R: Record + 'static> JsonArgs<R> {
    /// Parse the output flags alone, as a command would see them. For tests:
    /// `JsonArgs::<Row>::try_parse_from(["--fields", "addr"])`.
    pub fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        use clap::{Args as _, FromArgMatches as _};
        let cmd = Self::augment_args(clap::Command::new("heph").no_binary_name(true));
        let matches = cmd.try_get_matches_from(args)?;
        Self::from_arg_matches(&matches)
    }

    /// Whether the command writes its JSON document: any of `--json`,
    /// `--fields`, `--jq` was given, or the command sent it to a file
    /// ([`JsonArgs::write_to`]).
    pub fn enabled(&self) -> bool {
        self.json || !self.fields.is_empty() || self.jq.is_some() || self.file.is_some()
    }

    /// Whether the document goes to stdout: the command prints it and
    /// nothing else there, and keeps the TUI off (I1). False when it goes to
    /// a file, where stdout and the display are as without the flags.
    pub fn on_stdout(&self) -> bool {
        self.enabled() && self.file.is_none()
    }

    /// Send the document to `path` instead of stdout: created, or truncated,
    /// now. `--fields` and `--jq` still shape it; stdout, stderr and the
    /// display are then the command's as without the flags. A path that
    /// cannot be opened is refused, exit 2, before the command does
    /// anything (`flag` names the flag in the message).
    pub fn write_to(&mut self, flag: &str, path: &Path) -> Result<(), crate::OutputError> {
        let file = File::create(path).map_err(|e| {
            crate::OutputError::Refused(format!("{flag} {}: cannot open it: {e}", path.display()))
        })?;
        self.file = Some(JsonFile {
            path: Arc::from(path),
            file: Arc::new(file),
        });
        Ok(())
    }

    /// The selected fields: the default set, unless `--fields` named some
    /// (`+name` adds to the defaults, a bare name replaces them; parsing
    /// refused a mix of the two).
    pub fn selection(&self) -> Selection {
        let fields = R::FIELDS;
        let replaces = self.fields.iter().any(|f| matches!(f, FieldSel::Set(_)));
        let mut selection = if replaces {
            Selection::default()
        } else {
            Selection::defaults(fields)
        };
        for sel in &self.fields {
            match *sel {
                FieldSel::Set(i) | FieldSel::Add(i) => selection.insert(i),
                FieldSel::All => return Selection::all(fields),
                FieldSel::Help(_) => {}
            }
        }
        selection
    }

    /// Whether the command must compute `field`: compute a non-default
    /// field only when this says so (I4).
    pub fn wants(&self, field: FieldId<R>) -> bool {
        self.selection().contains(field.index())
    }

    /// The compiled `--jq` filter, if one was given.
    pub fn jq(&self) -> Option<&Jq> {
        self.jq.as_ref()
    }

    /// A printer on the document's sink: stdout, laid out for whatever
    /// stdout is (D5), or the file [`JsonArgs::write_to`] opened, laid out
    /// as for a pipe.
    pub fn printer(&self) -> Printer<'_, R, Sink> {
        let (sink, style) = self.sink();
        self.printer_to(sink, style)
    }

    /// The document's sink, and its layout.
    fn sink(&self) -> (Sink, Style) {
        match &self.file {
            None => (
                Sink(SinkInner::Stdout(BufWriter::new(io::stdout()))),
                Style::for_stdout(),
            ),
            Some(f) => (
                Sink(SinkInner::File(BufWriter::new(FileSink(f.clone())))),
                Style::Compact,
            ),
        }
    }

    /// A printer on `w`, laid out as `style`. For tests.
    pub fn printer_to<W: Write>(&self, w: W, style: Style) -> Printer<'_, R, W> {
        Printer::new(w, style, self.selection(), self.jq.as_ref())
    }

    /// [`Printer::record`] on stdout.
    pub fn record<T>(&self, value: &T, cancelled: Cancelled<'_>) -> anyhow::Result<()>
    where
        T: Record<Static = R::Static> + Serialize,
    {
        self.printer().record(value, cancelled)
    }

    /// Print `value`, a record of another type than `R`, on the document's
    /// sink with every one of its fields, through `--jq`: the document of a
    /// mode of the command that does not print `R` (`run --prepare`).
    /// `--fields` indexes `R`'s table, so the command refuses it in that
    /// mode.
    pub fn record_of<P>(&self, value: &P, cancelled: Cancelled<'_>) -> anyhow::Result<()>
    where
        P: Record + Serialize,
    {
        let (sink, style) = self.sink();
        Printer::<P, _>::new(sink, style, Selection::all(P::FIELDS), self.jq.as_ref())
            .record(value, cancelled)
    }

    /// [`Printer::null`] on stdout.
    pub fn null(&self, cancelled: Cancelled<'_>) -> anyhow::Result<()> {
        self.printer().null(cancelled)
    }

    /// [`Printer::list`] on stdout.
    pub async fn list<T, S>(&self, rows: S, cancelled: Cancelled<'_>) -> anyhow::Result<()>
    where
        T: Record<Static = R::Static> + Serialize,
        S: Stream<Item = anyhow::Result<T>>,
    {
        self.printer().list(rows, cancelled).await
    }

    /// [`Printer::list_iter`] on stdout.
    pub fn list_iter<T, I>(&self, rows: I, cancelled: Cancelled<'_>) -> anyhow::Result<()>
    where
        T: Record<Static = R::Static> + Serialize,
        I: IntoIterator<Item = T>,
    {
        self.printer().list_iter(rows, cancelled)
    }
}

/// Where a [`JsonArgs`] printer writes: stdout, or the file the command
/// named.
pub struct Sink(SinkInner);

enum SinkInner {
    Stdout(BufWriter<Stdout>),
    File(BufWriter<FileSink>),
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            SinkInner::Stdout(w) => w.write(buf),
            SinkInner::File(w) => w.write(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match &mut self.0 {
            SinkInner::Stdout(w) => w.write_all(buf),
            SinkInner::File(w) => w.write_all(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            SinkInner::Stdout(w) => w.flush(),
            SinkInner::File(w) => w.flush(),
        }
    }
}

/// The opened file, written through a shared handle: every printer the
/// command makes writes where the last one stopped.
struct FileSink(JsonFile);

impl Write for FileSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0.file).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0.file).flush()
    }
}

/// One `--fields` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldSel {
    /// `name`: the field at this index, replacing the default set.
    Set(usize),
    /// `+name`: the field at this index, added to the default set.
    Add(usize),
    /// `all`: every field.
    All,
    /// `help`: print the field table and exit 0 ([`fields_help`]).
    Help(&'static [Field]),
}

/// `--jq`'s value parser: a filter that does not compile is a
/// [`JqCompileError`](crate::error::JqCompileError), exit 1.
pub(crate) fn parse_jq(code: &str) -> Result<Jq, crate::error::JqCompileError> {
    Jq::compile(code).map_err(crate::error::JqCompileError)
}

/// `--fields`'s value parser: clap's `PossibleValuesParser` over `R::FIELDS`
/// (so suggestions, `--help` and completion come from clap), plus the `+`
/// prefix, `all` and `help`.
struct FieldsParser<R> {
    inner: PossibleValuesParser,
    _record: PhantomData<fn() -> R>,
}

impl<R> Clone for FieldsParser<R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            _record: PhantomData,
        }
    }
}

impl<R: Record + 'static> FieldsParser<R> {
    fn new() -> Self {
        Self {
            inner: PossibleValuesParser::new(possible_values(R::FIELDS)),
            _record: PhantomData,
        }
    }
}

fn possible_values(fields: &'static [Field]) -> Vec<PossibleValue> {
    fields
        .iter()
        .map(|f| {
            let default = if f.default { ", default" } else { "" };
            PossibleValue::new(f.name).help(format!("[{}{default}] {}", f.tier.as_str(), f.doc))
        })
        .chain([
            PossibleValue::new("all").help("every field, built ones included"),
            PossibleValue::new("help").help("print the field table and exit"),
        ])
        .collect()
}

impl<R: Record + 'static> TypedValueParser for FieldsParser<R> {
    type Value = FieldSel;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<FieldSel, clap::Error> {
        let (add, name) = match value.to_str().and_then(|v| v.strip_prefix('+')) {
            Some(rest) => (true, OsStr::new(rest)),
            None => (false, value),
        };
        // Validates (suggesting the nearest name on a typo) and refuses a
        // non-UTF-8 value.
        let name = self.inner.parse_ref(cmd, arg, name)?;
        Ok(match name.as_str() {
            "all" => FieldSel::All,
            "help" => FieldSel::Help(R::FIELDS),
            name => {
                let index = R::FIELDS
                    .iter()
                    .position(|f| f.name == name)
                    .ok_or_else(|| clap::Error::new(clap::error::ErrorKind::InvalidValue))?;
                if add {
                    FieldSel::Add(index)
                } else {
                    FieldSel::Set(index)
                }
            }
        })
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        self.inner.possible_values()
    }
}

/// When the parsed command line asked for `--fields help`, the field table to
/// print on stdout before exiting 0. `main` calls this right after parsing,
/// before any engine work.
///
/// clap cannot print it itself: a value parser's `DisplayHelp` error is
/// rendered with an `error:` prefix.
pub fn fields_help(matches: &clap::ArgMatches) -> Option<String> {
    let mut leaf = matches;
    let mut path = Vec::new();
    while let Some((name, sub)) = leaf.subcommand() {
        path.push(name);
        leaf = sub;
    }
    let fields = leaf
        .try_get_many::<FieldSel>("fields")
        .ok()
        .flatten()?
        .find_map(|sel| match sel {
            FieldSel::Help(fields) => Some(*fields),
            _ => None,
        })?;
    Some(field_table(&path.join(" "), fields))
}

/// The table `--fields help` prints.
fn field_table(command: &str, fields: &[Field]) -> String {
    let name_width = fields
        .iter()
        .map(|f| f.name.len())
        .chain([5])
        .max()
        .unwrap_or(5);
    let mut out = format!("Fields of `heph {command} --json` (* = printed by default):\n\n");
    out.push_str(&format!(
        "  {:<name_width$}  {:<8}  DESCRIPTION\n",
        "FIELD", "TIER"
    ));
    for f in fields {
        let mark = if f.default { "*" } else { " " };
        out.push_str(&format!(
            "{mark} {:<name_width$}  {:<8}  {}\n",
            f.name,
            f.tier.as_str(),
            f.doc
        ));
    }
    out.push_str(
        "\n`--fields a,b` prints exactly those, `--fields +a` adds to the default set, \
         `--fields all` prints every field.\n\
         Tiers: free (already computed), resolved (fetches a spec or def), \
         built (builds dependencies).\n",
    );
    out
}

#[cfg(test)]
mod tests;
