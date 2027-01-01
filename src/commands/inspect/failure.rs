use crate::tui::session::SessionSlot;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap_complete::engine::ArgValueCompleter;
use hcore::diagnostic::{Hint, SourceLoc, Stage};
use hcore::events::{FixesData, JoinedFrames, NotWrittenCause};
use hcore::failure::{FailureRecord, LogRef};
use serde::Serialize;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::run_json::{
    ClientUnreachable, CredentialRefreshEntry, CredentialWalk, FailureNetwork, PluginFeatureAbsent,
};
use crate::commands::utils::{parse_addr_arg, require_target};
use crate::engine::Engine;
use crate::engine::failure_slot::{FIXES, FailureSlots, LOG, OUT, SlotFor, SlotManifest};
use crate::htaddr::Addr;
use crate::tui::LogSink;
use crate::tui::text::{Redact, WorkspaceRel};

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target address (e.g. //pkg:name)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    #[command(flatten)]
    pub out: output::JsonArgs<FailureView>,
}

/// A culprit's last recorded failure: what went wrong, at which stage and
/// where, and its slot with each part the failure left. Paths are absolute;
/// an absent part is `None` (`null` in `--json`). Only a culprit has one: a
/// target skipped because a dependency failed keeps no record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Record)]
pub struct FailureView {
    /// The target's address; null when the failure is a source file's
    /// (`file`).
    pub addr: Option<String>,
    /// The source file that did not evaluate, workspace-relative, as its
    /// provider reported it (e.g. `d/BUILD`); null when the failure is a
    /// target's.
    pub file: Option<String>,
    /// The failure slot's directory.
    #[serde(serialize_with = "output::ser::path")]
    pub slot: PathBuf,
    /// The stage of the build that raised it (eval, spec, parse, link, run,
    /// cache, config or cli).
    pub stage: Stage,
    /// What went wrong, on one line. Its wording is not contract.
    pub message: String,
    /// Where in a source file it was raised, the file
    /// workspace-relative; null when it names no place.
    pub location: Option<SourceLoc>,
    /// What the user can do about it, each with its kind. A hint's wording
    /// is not contract.
    pub hints: Vec<Hint>,
    /// What `message` rests on, each on one line, in order: an aggregate's
    /// members, or the frames under the failure's own diagnostic (a
    /// plugin's host-callback failure: what the host said), outermost
    /// first. A cause's wording is not contract.
    pub causes: Vec<String>,
    /// A cap cut something from the record (the message, its causes, a
    /// source line).
    pub truncated: bool,
    /// `message` says how the process ended and nothing else, as `run
    /// --json`'s `error_is_end`. Known from where the message was made,
    /// never from its words.
    pub message_is_end: bool,
    /// When `message` says how the process ended beside other words (what a
    /// wrapper said: a remedy, a refused write-back): those words without
    /// the end, on one line, as `run --json`'s `error_without_end`. Null
    /// otherwise. Its wording is not contract.
    pub message_without_end: Option<String>,
    /// The engine boundary the failure crossed innermost, as `run --json`'s
    /// `boundary`; null when it crossed none, or no record was kept.
    pub boundary: Option<String>,
    /// A credential none of whose sources applies here: its walk, as `run
    /// --json`'s `credential_walk`. Null otherwise.
    pub credential_walk: Option<CredentialWalk>,
    /// The run was refused before its command started because its runner
    /// has no route to an endpoint on this host a credential is presented
    /// through, as `run --json`'s `client_unreachable`. Null otherwise.
    pub client_unreachable: Option<ClientUnreachable>,
    /// What heph gave to the run of the CAs added to this machine, as
    /// `run --json`'s `network`. Null if the target did not get to run.
    pub network: Option<FailureNetwork>,
    /// The target needs a feature its plugin and this heph do not have
    /// between them, as `run --json`'s `plugin_feature_absent`. Null
    /// otherwise.
    pub plugin_feature_absent: Option<PluginFeatureAbsent>,
    /// What the run's refresh-ahead timer did before the run failed, oldest
    /// first, as `run --json`'s `credential_refresh` (less the `stopped` the
    /// run's teardown reports after the failure); the latest 32 when there
    /// were more. Empty for a run that armed no timer.
    pub credential_refresh: Vec<CredentialRefreshEntry>,
    /// The input hash of the run that failed. It may no longer be the
    /// target's: nothing is resolved to compare. Null for a failure before
    /// the run, which had no run to hash.
    pub hashin: Option<String>,
    /// When it failed, in milliseconds since the Unix epoch. Null for a
    /// failure before the run.
    pub failed_at: Option<u64>,
    /// The failed run's full process log; null when it kept none, or the run
    /// wrote nothing (a failure before the run keeps none).
    #[serde(serialize_with = "output::ser::opt_path")]
    pub log: Option<PathBuf>,
    /// How many lines `log` holds; null with no log.
    pub log_lines: Option<u64>,
    /// The slot was filled again by a newer failed run while it was read:
    /// `log` is that run's.
    pub log_replaced: bool,
    /// Its `failure_out` matches, laid out as in the workspace; null when
    /// none matched.
    #[serde(serialize_with = "output::ser::opt_path")]
    pub out: Option<PathBuf>,
    /// Why its `failure_out` matches were not kept: the keep's error chain,
    /// one line per error, outermost first; null when they were kept or
    /// there were none to keep. Its wording is not contract.
    pub not_kept: Option<Vec<String>>,
    /// The list of files an `in_place` write-back changed; null when none.
    #[serde(serialize_with = "output::ser::opt_path")]
    pub fixes: Option<PathBuf>,
    /// Why its `in_place` write-back wrote nothing; null when it wrote, or
    /// had nothing to write.
    pub fixes_not_written: Option<FixesNotWritten>,
}

/// Why a failed `in_place` run wrote nothing back, as its record holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct FixesNotWritten {
    /// Why, typed: `signal` (a signal ended the run), `high_exit` (it
    /// exited 128 or above, read as a signal), `moved_source` (an
    /// `in_place` source changed while it ran), `built_file` (it would write
    /// a file that another target built), `frozen` (`--frozen`),
    /// `write_failed` (the write itself failed), or `unknown` (a cause this
    /// heph does not know, or a record that kept none).
    pub cause: NotWrittenCause,
    /// What the refusal or the failed write said: its error chain, one line
    /// per error, outermost first; null when it said nothing (nothing was
    /// attempted). Its wording is not contract.
    pub detail: Option<Vec<String>>,
}

impl FailureView {
    /// The failure happened before the target's process ran: no revision,
    /// no log.
    pub fn before_run(&self) -> bool {
        self.failed_at.is_none()
    }
}

/// What a view's message is scrubbed with, as `run --json`'s `error` is:
/// heph's home redacted, the workspace's paths made relative.
#[derive(Debug, Clone, Default)]
pub struct ViewText {
    redact: Redact,
    rel: WorkspaceRel,
}

impl ViewText {
    /// For `engine`'s home and workspace. Reads the filesystem once.
    pub fn for_engine(engine: &Engine) -> Self {
        Self {
            redact: Redact::heph_home(&engine.home),
            rel: WorkspaceRel::workspace(engine.root()),
        }
    }
}

/// The failure recorded in `addr`'s own slot in `slots`, read from the slot
/// alone: nothing is built or resolved. `None` when there is no complete
/// slot for it: the target never failed, or it passed or resolved from cache
/// since. Its text is not scrubbed: [`inspect_view`] is what the command
/// prints.
pub fn failure_view(slots: &FailureSlots, addr: &Addr) -> anyhow::Result<Option<FailureView>> {
    slots
        .read(addr)
        .map(|m| slot_view(&slots.slot_dir(addr), m, &ViewText::default()))
        .transpose()
}

/// What `heph inspect failure <addr>` reports: `addr`'s own slot, else the
/// newest slot of a source file whose failed evaluation covers its package.
/// `None` for a target with neither: it never failed, passed since, or was
/// skipped.
pub fn inspect_view(engine: &Engine, addr: &Addr) -> anyhow::Result<Option<FailureView>> {
    let slots = engine.failure_slots();
    let found = match slots.read(addr) {
        Some(m) => Some((slots.slot_dir(addr), m)),
        None => slots.read_file_of_package(addr.package.as_str()),
    };
    found
        .map(|(dir, m)| slot_view(&dir, m, &ViewText::for_engine(engine)))
        .transpose()
}

/// The view of the complete slot at `dir`, whose manifest is `manifest`.
fn slot_view(dir: &Path, manifest: SlotManifest, text: &ViewText) -> anyhow::Result<FailureView> {
    let slot = std::path::absolute(dir).context("making the failure slot's path absolute")?;
    let part = |name: &str, is: fn(&Path) -> bool| {
        let p = slot.join(name);
        is(&p).then_some(p)
    };
    let log = part(LOG, Path::is_file);
    let log_lines = log
        .as_deref()
        .map(|p| {
            std::fs::File::open(p)
                .and_then(|f| hcore::failure_log::count_lines(&f))
                .with_context(|| format!("counting the lines of {}", p.display()))
        })
        .transpose()?;
    let (addr, file) = match &manifest.slot_for {
        SlotFor::Target { .. } => (manifest.slot_for.addr().map(|a| a.format()), None),
        SlotFor::File { path } => (None, Some(path.clone())),
    };
    let record = hcore::failure_log::read_diagnostic(&slot).map(|mut rec| {
        // The record's log is the slot's, at the fill the manifest names:
        // `json_facts` tells, as `run --json` does, whether it was replaced.
        rec.log = log.as_ref().map(|p| LogRef {
            path: Some(p.to_string_lossy().into_owned()),
            fill_id: manifest.fill_id.clone(),
            ..LogRef::default()
        });
        rec
    });
    // The slot says whether the target ran, never the record: a cdylib's
    // failure after its run can be recorded `before_run`, and an older slot
    // has no record. A run leaves a revision or a log; a failure before it
    // leaves neither.
    let before_run = file.is_some() || (manifest.hashin.is_none() && log.is_none());
    let (stage, message, location, hints, causes, truncated, log_replaced) = match &record {
        Some(rec) => {
            let facts = crate::tui::failure_report::json_facts(rec);
            let hints = facts
                .hints
                .into_iter()
                .map(|h| Hint::new(h.kind, line(&h.text, text)))
                .collect();
            (
                facts.stage,
                line(&message_of(rec), text),
                facts.location,
                hints,
                rec.causes.iter().map(|c| line(c, text)).collect(),
                facts.truncated,
                facts.log_replaced,
            )
        }
        // A slot whose `diagnostic.json` is missing (its write never
        // landed), or not one this heph reads (another version or fill).
        None => (
            if before_run { Stage::Eval } else { Stage::Run },
            "no diagnostic kept (the slot's diagnostic.json is missing or unreadable)".to_owned(),
            None,
            Vec::new(),
            Vec::new(),
            false,
            false,
        ),
    };
    let message_is_end = record.as_ref().is_some_and(|r| r.message_is_end);
    let message_without_end = record
        .as_ref()
        .and_then(|r| r.message_without_end.as_deref())
        .map(|w| line(w, text));
    let boundary = record.as_ref().and_then(|r| r.boundary.clone());
    let credential_walk = record
        .as_ref()
        .and_then(|r| r.credential_walk.as_ref())
        .map(|w| CredentialWalk::of(w, |s| line(s, text)));
    let client_unreachable = record
        .as_ref()
        .and_then(|r| r.client_unreachable.as_ref())
        .map(|c| ClientUnreachable::of(c, |s| line(s, text)));
    let network = record
        .as_ref()
        .and_then(|r| r.network.as_ref())
        .map(FailureNetwork::of);
    let plugin_feature_absent = record
        .as_ref()
        .and_then(|r| r.plugin_feature_absent.as_ref())
        .map(|a| PluginFeatureAbsent::of(a, |s| line(s, text)));
    let credential_refresh = record.as_ref().map_or_else(Vec::new, |r| {
        r.credential_refresh
            .iter()
            .map(CredentialRefreshEntry::of)
            .collect()
    });
    let (not_kept, fixes_not_written) = record
        .as_ref()
        .map(|rec| after_exit(rec, |s| line(s, text)))
        .unwrap_or_default();
    Ok(FailureView {
        addr,
        file,
        stage,
        message,
        location,
        hints,
        causes,
        truncated,
        message_is_end,
        message_without_end,
        boundary,
        credential_walk,
        client_unreachable,
        network,
        plugin_feature_absent,
        credential_refresh,
        hashin: manifest.hashin.filter(|_| !before_run),
        failed_at: (!before_run).then_some(manifest.failed_at),
        log,
        log_lines,
        log_replaced,
        out: part(OUT, Path::is_dir),
        not_kept,
        fixes: part(FIXES, Path::is_file),
        fixes_not_written,
        slot,
    })
}

/// What failed after `rec`'s process exited, from its typed fields alone.
/// `run --json` reads the event's record, `inspect failure` the slot's.
///
/// Returns the error chain of the `failure_out` keep, then why the write-back
/// wrote nothing. Each frame goes through `scrub`, as the caller's `causes`
/// do; the record already capped them. An older record does not name the
/// cause, which then reads as `unknown`. A chain with no frame is no fact:
/// `None`.
pub(crate) fn after_exit(
    rec: &FailureRecord,
    scrub: impl Fn(&str) -> String,
) -> (Option<Vec<String>>, Option<FixesNotWritten>) {
    let Some(left) = &rec.left_behind else {
        return (None, None);
    };
    let frames = |chain: &[String]| {
        (!chain.is_empty()).then(|| chain.iter().map(|f| scrub(f)).collect::<Vec<_>>())
    };
    let not_kept = frames(&left.outputs_not_kept);
    let not_written = match &left.fixes {
        Some(FixesData::NotWritten { cause, detail, .. }) => Some(FixesNotWritten {
            cause: cause.unwrap_or(NotWrittenCause::Unknown),
            detail: frames(detail),
        }),
        Some(FixesData::Written { .. }) | None => None,
    };
    (not_kept, not_written)
}

/// The record's message, else its first cause.
fn message_of(rec: &FailureRecord) -> String {
    match rec.diagnostic.message.trim() {
        "" => rec.causes.first().cloned().unwrap_or_default(),
        m => m.to_owned(),
    }
}

/// `s` on one line, scrubbed as `run --json`'s `error` is.
fn line(s: &str, text: &ViewText) -> String {
    let one = hcore::diagnostic::one_line(s);
    crate::tui::text::message(&one, &text.redact, &text.rel).into_owned()
}

/// The text form: what failed and where, then the slot and each part
/// present, then what failed after the exit, one labelled line each.
fn render_text(view: &FailureView) -> String {
    let mut out = String::new();
    let name = view.addr.as_deref().or(view.file.as_deref()).unwrap_or("");
    out.push_str(&format!(
        "failure: {name} ({} stage): {}\n",
        view.stage.as_str(),
        view.message
    ));
    if let Some(loc) = &view.location {
        out.push_str(&format!("location: {loc}\n"));
    }
    for hint in &view.hints {
        out.push_str(&format!("hint: {}\n", hint.text));
    }
    if view.before_run() {
        out.push_str("run: never (it failed before running)\n");
    }
    if let (Some(addr), Some(network)) = (&view.addr, &view.network)
        && let Some(row) = crate::tui::failure_rows::network_row(addr, network.state.as_str())
    {
        out.push_str(&row);
        out.push('\n');
    }
    out.push_str(&format!("slot: {}\n", view.slot.display()));
    for (label, part) in [
        ("log", &view.log),
        ("out", &view.out),
        ("fixes", &view.fixes),
    ] {
        if let Some(p) = part {
            out.push_str(&format!("{label}: {}\n", p.display()));
        }
    }
    // What failed after the exit, from the record's typed facts. A chain's
    // frames are joined only here, to print.
    if let Some(why) = &view.not_kept {
        out.push_str(&format!("failure_out not kept: {}\n", JoinedFrames(why)));
    }
    if let Some(fixes) = &view.fixes_not_written {
        out.push_str("fixes not written: ");
        out.push_str(fixes.cause.as_str());
        if let Some(detail) = &fixes.detail {
            out.push_str(&format!(": {}", JoinedFrames(detail)));
        }
        out.push('\n');
    }
    out
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    _sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let addr = parse_addr_arg(&args.addr)?;
    // Reads local failure slots only: a missing cache backend is no reason to
    // fail.
    let (engine, _shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    // The slot first: a recorded failure prints without resolving anything,
    // a stale slot of a since-deleted target included.
    let view = inspect_view(&engine, &addr)?;
    if view.is_none() {
        // No record: a target that does not exist reads as in every other
        // `inspect`, and under `--json` prints `null` first, as `inspect
        // spec` does. Cancelled by the first ctrl-c.
        let rs = engine.new_state();
        if let Err(missing) = require_target(&engine, &rs, &addr).await {
            if args.out.enabled() {
                args.out.null(&|| rs.ctoken().is_cancelled())?;
            }
            return Err(missing);
        }
    }
    let mut stdout = std::io::BufWriter::new(std::io::stdout());
    print_to(
        &args.out,
        &addr,
        view.as_ref(),
        &mut stdout,
        output::Style::for_stdout(),
    )?;
    stdout.flush().context("printing the failure")
}

/// The text-mode error for a target with no recorded failure. It does not
/// read as "never failed": a skipped target has no record either.
pub fn no_record_message(addr: &Addr) -> String {
    format!(
        "no failure recorded for {} (skipped targets keep no record; the run's --json carries root and path)",
        addr.format()
    )
}

/// Print what the command prints on stdout for `view` on `w`, or return the
/// error it exits 1 with. With no recorded failure, text mode is an error
/// ([`no_record_message`] on stderr, exit 1), while `--json` prints `null`
/// and succeeds: a script tells "no failure" from "the command broke" by the
/// exit code alone.
pub fn print_to(
    out: &output::JsonArgs<FailureView>,
    addr: &Addr,
    view: Option<&FailureView>,
    w: &mut impl Write,
    style: output::Style,
) -> anyhow::Result<()> {
    if out.enabled() {
        // No request: SIGINT ends the process as is.
        let printer = out.printer_to(w, style);
        return match view {
            Some(view) => printer.record(view, &output::never_cancelled),
            None => printer.null(&output::never_cancelled),
        };
    }
    match view {
        Some(view) => w
            .write_all(render_text(view).as_bytes())
            .context("printing the failure"),
        None => anyhow::bail!("{}", no_record_message(addr)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::htaddr;

    /// A slot for `addr` under a fresh home, holding a log, an `out/` and,
    /// when `fixes`, a `fixes.txt`.
    fn slot(addr: &Addr, fixes: bool) -> (tempfile::TempDir, FailureSlots) {
        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        let dir = slots.slot_dir(addr);
        std::fs::create_dir_all(dir.join(OUT)).expect("mkdir out");
        std::fs::write(dir.join(LOG), "boom\n").expect("write log");
        if fixes {
            std::fs::write(dir.join(FIXES), "web/a.ts\n").expect("write fixes");
        }
        let manifest = serde_json::json!({
            "version": 2, "slot_for": SlotFor::target(addr), "hashin": "h1", "failed_at": 42,
        });
        std::fs::write(dir.join("manifest.json"), manifest.to_string()).expect("write manifest");
        (home, slots)
    }

    /// The view names a target or a file by the manifest's typed field, never
    /// by its text: the target `//file:d` is a target, and the file at
    /// `//p:t` (a path that reads like an address) is a file.
    #[test]
    fn view_names_the_slot_by_its_manifest() {
        let target = htaddr::parse_addr("//file:d").expect("addr");
        let (_home, slots) = slot(&target, false);
        let view = failure_view(&slots, &target)
            .expect("read")
            .expect("a slot");
        assert_eq!(
            (view.addr.as_deref(), view.file.as_deref()),
            (Some("//file:d"), None)
        );
        assert!(!view.before_run(), "{view:?}");

        let dir = slots.file_slot_dir("//p:t");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join(LOG), "boom\n").expect("write log");
        let manifest = serde_json::json!({
            "version": 2, "slot_for": SlotFor::file("//p:t"), "failed_at": 42,
            "packages": ["p"],
        });
        std::fs::write(dir.join("manifest.json"), manifest.to_string()).expect("write manifest");
        let (dir, m) = slots.read_file_of_package("p").expect("the file's slot");
        let view = slot_view(&dir, m, &ViewText::default()).expect("view");
        assert_eq!(
            (view.addr.as_deref(), view.file.as_deref()),
            (None, Some("//p:t"))
        );
        assert!(view.before_run(), "a file's failure is before any run");
    }

    /// The slot says whether the target ran, not the record: a slot with a
    /// revision and a log ran, though its record (a cdylib's after-run
    /// failure) says `before_run`. Its revision and time are kept.
    #[test]
    fn before_run_comes_from_the_slot() {
        let addr = htaddr::parse_addr("//web:lint").expect("addr");
        let (_home, slots) = slot(&addr, false);
        let dir = slots.slot_dir(&addr);
        std::fs::write(
            dir.join("diagnostic.json"),
            r#"{"version":1,"diagnostic":{"stage":"run","message":"boom"},"addr":"//web:lint"}"#,
        )
        .expect("write diagnostic");
        let view = failure_view(&slots, &addr).expect("read").expect("a slot");
        assert_eq!(view.message, "boom", "the record was read");
        assert!(!view.before_run(), "{view:?}");
        assert_eq!(view.hashin.as_deref(), Some("h1"));
        assert_eq!(view.failed_at, Some(42));
    }

    /// The record's causes (the frames under its diagnostic) are the
    /// view's, in order, each on one line.
    #[test]
    fn causes_come_from_the_record() {
        let addr = htaddr::parse_addr("//b:x").expect("addr");
        let (_home, slots) = slot(&addr, false);
        let rec = serde_json::json!({
            "version": 1,
            "diagnostic": {"stage": "spec", "message": "plugin `cb`: host callback `note_dep` failed"},
            "addr": "//b:x",
            "causes": ["host resolving //dep:x", "io:\nrefused"],
        });
        std::fs::write(
            slots.slot_dir(&addr).join("diagnostic.json"),
            rec.to_string(),
        )
        .expect("write diagnostic");
        let view = failure_view(&slots, &addr).expect("read").expect("a slot");
        assert_eq!(view.causes, ["host resolving //dep:x", "io: refused"]);
    }

    #[test]
    fn failure_prints_slot_paths() {
        let addr = htaddr::parse_addr("//web:lint").expect("addr");
        let (_home, slots) = slot(&addr, false);
        let view = failure_view(&slots, &addr).expect("read").expect("a slot");
        let dir = slots.slot_dir(&addr);
        assert_eq!(
            render_text(&view),
            format!(
                "failure: //web:lint (run stage): no diagnostic kept (the slot's diagnostic.json is missing or unreadable)\n\
                 slot: {}\nlog: {}\nout: {}\n",
                dir.display(),
                dir.join(LOG).display(),
                dir.join(OUT).display()
            )
        );

        // Another address has no slot: nothing to print, and no slot made.
        let other = htaddr::parse_addr("//web:other").expect("addr");
        assert_eq!(failure_view(&slots, &other).expect("read"), None);
        assert!(!slots.slot_dir(&other).exists());
    }

    /// No recorded failure: text mode is an error naming the target (exit 1)
    /// that does not read as "never failed", `--json` is `null` on stdout
    /// and a success.
    #[test]
    fn no_recorded_failure_text_errors_json_is_null() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: Args,
        }

        let home = tempfile::tempdir().expect("tempdir");
        let slots = FailureSlots::new(home.path());
        for (argv, want) in [
            (&["failure", "//web:lint"][..], None),
            (&["failure", "//web:lint", "--json"][..], Some("null\n")),
            (&["failure", "//web:lint", "--jq", "."][..], Some("null\n")),
            (
                &["failure", "//web:lint", "--fields", "log"][..],
                Some("null\n"),
            ),
        ] {
            let args = Cli::try_parse_from(argv).expect("parse").args;
            let addr = htaddr::parse_addr(&args.addr).expect("addr");
            let view = failure_view(&slots, &addr).expect("read");
            assert_eq!(view, None, "{argv:?}");
            let (got, printed) = print(&args, &addr, view.as_ref());
            match want {
                Some(want) => {
                    got.expect("json succeeds");
                    assert_eq!(printed, want, "{argv:?}");
                }
                None => assert_eq!(
                    got.expect_err("text mode exits 1").to_string(),
                    "no failure recorded for //web:lint (skipped targets keep no record; \
                     the run's --json carries root and path)"
                ),
            }
        }
    }

    /// `print_to` on a buffer, piped: the result, and what it printed.
    fn print(args: &Args, addr: &Addr, view: Option<&FailureView>) -> (anyhow::Result<()>, String) {
        let mut out = Vec::new();
        let got = print_to(&args.out, addr, view, &mut out, output::Style::Compact);
        (got, String::from_utf8(out).expect("utf-8"))
    }

    fn args(flags: &[&str]) -> Args {
        Args {
            addr: "//web:lint".into(),
            out: output::JsonArgs::try_parse_from(flags).expect("flags"),
        }
    }

    /// A recorded failure prints the text form, or the view as one compact
    /// JSON line when piped.
    #[test]
    fn print_prints_the_view() {
        let addr = htaddr::parse_addr("//web:lint").expect("addr");
        let (_home, slots) = slot(&addr, true);
        let view = failure_view(&slots, &addr).expect("read").expect("a slot");
        let (got, text) = print(&args(&[]), &addr, Some(&view));
        got.expect("text");
        assert_eq!(text, render_text(&view));

        let (got, json) = print(&args(&["--json"]), &addr, Some(&view));
        got.expect("json");
        assert_eq!(json.lines().count(), 1, "{json}");
        let json: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(json, serde_json::to_value(&view).expect("serialize"));

        // `--jq` reads the log's path straight out, unquoted.
        let (got, log) = print(&args(&["--jq", ".log"]), &addr, Some(&view));
        got.expect("jq");
        assert_eq!(
            log,
            format!("{}\n", view.log.as_ref().expect("log").display())
        );
    }

    #[test]
    fn record_keys_subset_of_fields() {
        let addr = htaddr::parse_addr("//web:lint").expect("addr");
        let (_home, slots) = slot(&addr, true);
        let view = failure_view(&slots, &addr).expect("read").expect("a slot");
        output::check_keys(&view).unwrap();
    }

    /// A slot under a non-UTF-8 directory fails naming the path, instead of
    /// printing a lossy one a script would act on.
    #[test]
    fn non_utf8_path_is_an_error() {
        use std::os::unix::ffi::OsStrExt as _;
        let addr = htaddr::parse_addr("//web:lint").expect("addr");
        let view = FailureView {
            addr: Some(addr.format()),
            file: None,
            slot: PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\xff")),
            stage: Stage::Run,
            message: "boom".into(),
            location: None,
            hints: Vec::new(),
            causes: Vec::new(),
            truncated: false,
            message_is_end: false,
            message_without_end: None,
            boundary: None,
            credential_walk: None,
            client_unreachable: None,
            network: None,
            plugin_feature_absent: None,
            credential_refresh: Vec::new(),
            hashin: Some("h".into()),
            failed_at: Some(1),
            log: None,
            log_lines: None,
            log_replaced: false,
            out: None,
            not_kept: None,
            fixes: None,
            fixes_not_written: None,
        };
        let (got, printed) = print(&args(&["--json"]), &addr, Some(&view));
        let err = format!("{:#}", got.expect_err("a lossy path is refused"));
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert_eq!(printed, "");
    }

    #[test]
    fn failure_json_shape() {
        let addr = htaddr::parse_addr("//web:lint").expect("addr");
        let (_home, slots) = slot(&addr, true);
        // A slot whose run kept no `out/`: that part is `null`.
        std::fs::remove_dir(slots.slot_dir(&addr).join(OUT)).expect("rm out");
        let view = failure_view(&slots, &addr).expect("read").expect("a slot");
        let dir = slots.slot_dir(&addr);
        assert!(dir.is_absolute());
        let json = serde_json::to_value(&view).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({
                "addr": "//web:lint",
                "file": null,
                "slot": dir,
                "stage": "run",
                "message": "no diagnostic kept (the slot's diagnostic.json is missing or unreadable)",
                "location": null,
                "hints": [],
                "causes": [],
                "truncated": false,
                "message_is_end": false,
                "message_without_end": null,
                "boundary": null,
                "credential_walk": null,
                "client_unreachable": null,
                "network": null,
                "plugin_feature_absent": null,
                "credential_refresh": [],
                "hashin": "h1",
                "failed_at": 42,
                "log": dir.join(LOG),
                "log_lines": 1,
                "log_replaced": false,
                "out": null,
                "not_kept": null,
                "fixes": dir.join(FIXES),
                "fixes_not_written": null,
            })
        );
    }

    /// What failed after the exit comes from the record's typed fields,
    /// each frame scrubbed and on one line as its causes are: the
    /// `failure_out` keep's error chain, the write-back's cause by its
    /// snake_case name and its detail's chain.
    /// A record that kept no cause reads `unknown`; a write-back that wrote,
    /// and a record with neither fact, give `null`.
    #[test]
    fn after_exit_facts_come_from_the_record() {
        let addr = htaddr::parse_addr("//b:x").expect("addr");
        let (home, slots) = slot(&addr, false);
        let dir = slots.slot_dir(&addr);
        let at_home = home.path().join("sandbox/b");
        let text = ViewText {
            redact: Redact::heph_home(home.path()),
            rel: WorkspaceRel::default(),
        };
        let view_of = |left: serde_json::Value| {
            let rec = serde_json::json!({
                "version": 1,
                "diagnostic": {"stage": "run", "message": "exit status 1"},
                "addr": "//b:x",
                "left_behind": left,
            });
            std::fs::write(dir.join("diagnostic.json"), rec.to_string()).expect("write diagnostic");
            let manifest = slots.read(&addr).expect("a slot");
            let view = slot_view(&dir, manifest, &text).expect("read");
            assert_eq!(view.message, "exit status 1", "the record was read");
            let json = serde_json::to_value(&view).expect("serialize");
            let shown = render_text(&view);
            // Text mode says the same facts, one line each, after the
            // slot's parts: a chain's frames joined as `{e:#}` joins them.
            let after: Vec<&str> = shown
                .lines()
                .skip_while(|l| !l.starts_with("slot: "))
                .filter(|l| {
                    l.starts_with("failure_out not kept: ") || l.starts_with("fixes not written: ")
                })
                .collect();
            let joined = |v: &serde_json::Value| {
                v.as_array().map(|frames| {
                    frames
                        .iter()
                        .map(|f| f.as_str().expect("a frame is a string"))
                        .collect::<Vec<_>>()
                        .join(": ")
                })
            };
            let want: Vec<String> = [
                joined(&json["not_kept"]).map(|w| format!("failure_out not kept: {w}")),
                json["fixes_not_written"]["cause"].as_str().map(|c| {
                    match joined(&json["fixes_not_written"]["detail"]) {
                        Some(d) => format!("fixes not written: {c}: {d}"),
                        None => format!("fixes not written: {c}"),
                    }
                }),
            ]
            .into_iter()
            .flatten()
            .collect();
            assert_eq!(after, want, "{shown}");
            (
                json["not_kept"].clone(),
                json["fixes_not_written"].clone(),
                shown,
            )
        };

        // Each fact a chain of several frames: JSON keeps them apart, each
        // scrubbed and on one line; text joins them on the fact's line.
        let (not_kept, not_written, shown) = view_of(serde_json::json!({
            "outputs_not_kept": [
                format!("create output tar in {}", at_home.display()),
                "Not a directory",
            ],
            "fixes": {
                "kind": "not_written",
                "reason": "an in_place source changed while the target ran",
                "detail": ["guarding b/src.txt", "it changed\nwhile //b:x ran"],
                "cause": "moved_source",
            },
        }));
        assert_eq!(
            not_kept,
            serde_json::json!([
                "create output tar in <heph home>/sandbox/b",
                "Not a directory"
            ])
        );
        assert_eq!(
            not_written,
            serde_json::json!({
                "cause": "moved_source",
                "detail": ["guarding b/src.txt", "it changed while //b:x ran"],
            })
        );
        assert!(
            shown.ends_with(
                "failure_out not kept: create output tar in <heph home>/sandbox/b: Not a directory\n\
                 fixes not written: moved_source: guarding b/src.txt: it changed while //b:x ran\n"
            ),
            "{shown}"
        );

        // Nothing attempted: a cause and no detail.
        let (not_kept, not_written, shown) = view_of(serde_json::json!({
            "fixes": {"kind": "not_written", "reason": "--frozen", "cause": "frozen"},
        }));
        assert!(not_kept.is_null(), "{not_kept}");
        assert_eq!(
            not_written,
            serde_json::json!({"cause": "frozen", "detail": null})
        );
        assert!(shown.ends_with("\nfixes not written: frozen\n"), "{shown}");

        // An older record has no typed cause: it reads as unknown.
        let (_, not_written, _) = view_of(serde_json::json!({
            "fixes": {"kind": "not_written", "reason": "the write failed", "detail": ["quota"]},
        }));
        assert_eq!(
            not_written,
            serde_json::json!({"cause": "unknown", "detail": ["quota"]})
        );

        // Fixes written, a chain with no frame, and nothing after the exit
        // at all.
        for left in [
            serde_json::json!({"fixes": {"kind": "written", "root": "/w", "paths": ["b/a"]}}),
            serde_json::json!({"outputs_not_kept": []}),
            serde_json::json!({}),
        ] {
            let (not_kept, not_written, _) = view_of(left.clone());
            assert!(not_kept.is_null() && not_written.is_null(), "{left}");
        }
    }
}
