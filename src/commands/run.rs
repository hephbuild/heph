use crate::tui::session::SessionSlot;
use std::ffi::OsString;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use async_trait::async_trait;
use clap::Args;
use clap_complete::engine::ArgValueCompleter;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::run_json::{self, RunEntry};
use crate::commands::terminal_tap;
use crate::commands::utils::{DANGEROUSLY_ALLOW_ALL_WARNING, resolve_matcher};
use crate::engine::{
    Discovery, Engine, Gaps, InteractiveWrapper, InvokeOutcome, InvokeRequest, OutputMatcher,
    ResultOptions, get_cwp,
};
use crate::htmatcher::Matcher;
use crate::tui::{self, App, AppContext, LogSink};

/// The text of [`QUERY_LANG_HELP`], as a literal so `run` can `concat!` it.
macro_rules! query_lang_help {
    () => {
        "\
Selecting targets:
  heph run //pkg:name                 a single target address
  heph run <label> //pkg/...          all targets with <label> under //pkg
  heph run -e '<expr>'                a query expression (see below)

  A label is [A-Za-z0-9_-]+ — the positional form takes one bare label, never
  an expression. For &&, ||, ! or grouping, use -e.

Query language (-e / --expr):
  Patterns:
    //pkg                package //pkg
    //pkg/...            every package under //pkg
    //pkg:name           one target address
    ./sub, ../x, .       relative to the current package
  Functions:
    label(x)             targets carrying label x   (e.g. label(go-lint))
    tree_output(pkg)     targets whose codegen tree writes into pkg
    driver(name)         targets run by that driver, whole name, case-sensitive
                         (e.g. driver(auth.credential))
    addr(//pkg:name)     an explicit target address
    package(//pkg)       an explicit package
    package_prefix(//pkg) every package under //pkg
  Any argument may be bare or quoted, with the same meaning: label(ci) is
  label(\"ci\"). A quoted argument takes escapes: \\\\ \\\" \\n \\r \\t \\u{..}
  Operators (precedence ! > && > ||, group with parentheses):
    a && b               both          a || b   either          !a   negate
  Evaluation follows grouping then left-to-right, bailing as early as possible.

  label(), driver() and tree_output() are decided from what providers list
  where they can, without resolving each target they rule out. `query` then
  resolves each match and prints only targets that exist; `query --candidates`
  skips that, which is faster but may print a listed target that does not. Set
  HEPH_NO_LISTED_FACTS to 1 to resolve every candidate instead; `heph validate`
  checks the listings.

  Examples:
    heph run -e '//some/... && label(foo)'
    heph run -e '//app/... && !label(slow)' --dangerously-allow-all
    heph run -e '//... && !//vendor/...' --dangerously-allow-all
    heph run -e '(//a/... || //b/...) && tree_output(gen)'

  `run` refuses an expression that takes whole packages unless
  --dangerously-allow-all is passed: one bounded only by package paths or a
  negation, like //pkg, //pkg/... or !label(slow). An address, label(),
  driver() or tree_output() joined with && bounds it. The flag is dangerous
  and should be used very carefully: it runs every target the expression
  matches, whatever each one does, which is probably not what was intended:
  //... runs every package's build-format, which rewrites its BUILD files.
  `query` never asks for the flag.

  `run` and `query` refuse an expression naming an exact address that does
  not exist: exit 1, with the nearest names. One under ! need not exist
  (!//p:gone excludes nothing).
"
    };
}

/// Long help shared by `run` and `query`, documenting the `-e` query language.
pub const QUERY_LANG_HELP: &str = query_lang_help!();

/// `run`'s long help: the query language, then the exit status.
const RUN_AFTER_HELP: &str = concat!(
    query_lang_help!(),
    "
Exit status:
  0    success (an entrypoint: its tool exited 0)
  1    any failure; an entrypoint's tool status is printed on stderr as
       `✗ //t · exit status: N` or `✗ //t · killed by signal N (NAME)`
  2    a usage error (an unknown flag, `--json` of an entrypoint, a
       `--json-out` path that cannot be opened)
  130  cancelled: Ctrl-C, TERM or HUP reached heph itself

  `--raw` of an entrypoint exits as its tool did: its code, or its signal.
  Every flag in depth, and the exit status's exceptions: docs/CLI.md.
"
);

#[derive(Args, Clone)]
#[command(
    override_usage = "heph run <TARGET_ADDRESS>\n       heph run <LABEL> <PACKAGE_MATCHER>\n       heph run -e <EXPR>",
    after_long_help = RUN_AFTER_HELP
)]
pub struct RunArgs {
    /// Target address (e.g., //pkg:name) OR Label
    #[arg(value_name = "TARGET_ADDRESS/LABEL", add = ArgValueCompleter::new(complete_target_addr))]
    pub arg1: Option<String>,
    /// Package matcher (only if first argument is a Label)
    #[arg(value_name = "PACKAGE_MATCHER")]
    pub arg2: Option<String>,
    /// Select targets with a query expression, e.g. -e '//pkg/... && !//vendor/...'
    ///
    /// &&, ||, !, parentheses, label(), driver(), tree_output(); not with a positional target. The language is below.
    #[arg(
        short = 'e',
        long = "expr",
        value_name = "EXPR",
        conflicts_with = "arg1"
    )]
    pub expr: Option<String>,
    /// Dangerous, use very carefully: run every target of whole packages (-e '//pkg', -e '//pkg/...', a negation, or `all <pkg>`), probably not what was intended
    ///
    /// Not needed once an address, label(), driver() or tree_output() is joined with `&&`; see below.
    #[arg(long)]
    pub dangerously_allow_all: bool,
    /// Bind a param of the one address being run (repeatable): `--param test=TestA //pkg:t`
    ///
    /// The same as `//pkg:t@test=TestA`, without quoting the address. Not with a selection; a key the address already binds to another value is refused.
    #[arg(long = "param", value_name = "KEY=VALUE")]
    pub param: Vec<String>,
    /// Run the one entrypoint in the sandbox `id-<ID>` instead of a random one: `[a-z0-9_-]{1,64}`
    ///
    /// A debugger's client names it to know the path before the run. An ID a live run holds is refused (exit 1; under `--json-out`, a `failed` record a client retries with a fresh ID on). See docs/ENTRYPOINTS.md.
    #[arg(long = "invocation", value_name = "ID")]
    pub invocation: Option<crate::engine::InvocationId>,
    /// Bind an endpoint of the one entrypoint being run to a port (repeatable): `--endpoint debug=41234`
    ///
    /// `${endpoint:<name>}` renders `127.0.0.1:<port>`. Unnamed ones keep their default: concurrent runs need distinct ports. See docs/ENTRYPOINTS.md.
    #[arg(long = "endpoint", value_name = "NAME=PORT")]
    pub endpoint: Vec<EndpointPort>,
    /// Build what the run needs, print where it will put things, run nothing
    ///
    /// Needs `--invocation`; `--json` (or `--json-out PATH`, beside the text) for the machine-readable record. See docs/ENTRYPOINTS.md.
    #[arg(
        long = "prepare",
        requires = "invocation",
        conflicts_with_all = ["copy_out", "shell", "cat_out", "list_out", "fields"]
    )]
    pub prepare: bool,
    /// Force execution, ignoring any cached result
    ///
    /// Every target the selector matches, wherever the run reaches it; other dependencies still come from cache.
    #[arg(long = "force")]
    pub force: bool,
    /// Drop into an interactive shell in the target's sandbox instead of running it
    ///
    /// `--shell=ADDRESS` enters a selected target, a group member or a dependency; see docs/CLI.md.
    #[arg(
        long = "shell",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        value_name = "ADDRESS",
        conflicts_with = "output"
    )]
    pub shell: Option<String>,
    /// Print output artifacts to stdout
    #[arg(long = "cat-out", conflicts_with_all = ["list_out", "output"])]
    pub cat_out: bool,
    /// Print output file list to stdout
    #[arg(long = "list-out", conflicts_with = "output")]
    pub list_out: bool,
    /// Copy output artifacts into DIR (created if needed).
    /// Relative paths resolve against the current directory.
    #[arg(long = "copy-out", value_name = "DIR")]
    pub copy_out: Option<String>,
    /// Restrict --cat-out/--list-out/--copy-out, and `--json`'s `outputs`, to these output names (repeatable)
    #[arg(long = "output", id = "output_names", value_name = "NAME")]
    pub output: Vec<String>,
    /// Fail if generated output differs from the tree (CI check)
    #[arg(long = "frozen")]
    pub frozen: bool,
    /// Trailing process-log lines in a failing target's box, at most 256 KiB; the full log is in `log.txt`
    #[arg(long = "log-lines", value_name = "N", default_value_t = Engine::DEFAULT_LOG_TAIL_LINES)]
    pub log_lines: usize,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    /// Print only what the target prints: no TUI, no progress, stderr only for failures
    ///
    /// An entrypoint gets your terminal's own fds, and heph exits as its tool did; a build target changes only its display. See docs/ENTRYPOINTS.md.
    #[arg(long = "raw", conflicts_with = "output")]
    pub raw: bool,
    #[command(flatten)]
    pub out: output::JsonArgs<crate::commands::run_json::RunEntry>,
    /// Write the machine-readable document (as --json prints it) to PATH; stdout, stderr and the TUI are unchanged
    ///
    /// For an entrypoint, the file holds its dependencies' failures and its own record, last. Created or truncated before anything builds, relative to the working directory (exit 2 when it cannot be). `--fields` and `--jq` shape it. A run that fails before its first record leaves it empty, or a `[` with no `]`. See docs/JSON_OUTPUT.md.
    #[arg(
        long = "json-out",
        value_name = "PATH",
        conflicts_with = "json",
        help_heading = "Output"
    )]
    pub json_out: Option<std::path::PathBuf>,
    /// Arguments for an entrypoint that declares `args = True`, after `--`: appended to its command, verbatim
    ///
    /// Exits 0, 1 for any failure (the program's status is printed), 130 when cancelled; under `--raw`, as the program did. See docs/ENTRYPOINTS.md.
    #[arg(last = true, value_name = "ARGS")]
    pub args: Vec<OsString>,
}

/// How an entrypoint run reaches the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalMode {
    /// On a PTY of heph's, which pumps it to and from the caller's terminal.
    Pty,
    /// On heph's own fds.
    Inherit,
}

impl TerminalMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pty => "pty",
            Self::Inherit => "inherit",
        }
    }
}

/// Why an entrypoint run took its [`TerminalMode`]: the `reason` on the
/// `entrypoint_mode` event, which is how "which mode am I in?" gets answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeReason {
    Default,
    Flag,
    Fd0NotTty,
    Fd1NotTty,
    Fd2NotTty,
    NotForeground,
    PluginNoPty,
    Shell,
}

impl ModeReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Flag => "flag",
            Self::Fd0NotTty => "fd0_not_tty",
            Self::Fd1NotTty => "fd1_not_tty",
            Self::Fd2NotTty => "fd2_not_tty",
            Self::NotForeground => "not_foreground",
            Self::PluginNoPty => "plugin_no_pty",
            Self::Shell => "shell",
        }
    }
}

/// What the mode of an entrypoint run depends on.
#[derive(Clone, Copy, Debug)]
struct ModeFacts {
    raw: bool,
    shell: bool,
    /// Whether fds 0, 1 and 2 are ttys.
    ttys: [bool; 3],
    /// Whether heph is the foreground job of the terminal on fd 0.
    foreground: bool,
    /// Whether the driver that spawns offered the PTY.
    offered: bool,
}

impl ModeFacts {
    /// Read off the process at the handover.
    fn probe(raw: bool, shell: bool, offered: bool) -> Self {
        use std::io::IsTerminal as _;
        Self {
            raw,
            shell,
            ttys: [
                io::stdin().is_terminal(),
                io::stdout().is_terminal(),
                io::stderr().is_terminal(),
            ],
            foreground: hproc::pty::is_foreground(libc::STDIN_FILENO),
            offered,
        }
    }
}

const RAW_WITH_SHELL: &str = "`--raw` and `--shell` cannot be combined: `--raw` keeps heph off the \
     terminal, and a shell needs heph's PTY; drop one of them";

/// `--raw` with `--shell`, refused before anything builds.
pub fn refuse_raw_with_shell(raw: bool, shell: bool) -> anyhow::Result<()> {
    anyhow::ensure!(!(raw && shell), RAW_WITH_SHELL);
    Ok(())
}

/// What `heph run` selects, from its arguments alone: the `--shell` flag and
/// the matcher, or the refusal of a selection it will not run. Nothing has
/// built when this fails.
pub(crate) fn selection(
    args: &RunArgs,
    base_pkg: &crate::htpkg::PkgBuf,
) -> anyhow::Result<(ShellFlag, Matcher)> {
    let shell = resolve_shell_target(args.shell.as_deref(), base_pkg)?;
    // `heph run --shell=//pkg:a` on its own is a complete request: it names the
    // target to enter, so there is nothing left to ask for. Falling through to
    // `resolve_matcher` would answer "missing TARGET_ADDRESS/LABEL" to a command
    // line that named one.
    let m = match (&shell, &args.expr, &args.arg1) {
        (ShellFlag::Target(addr), None, None) => Matcher::Addr(addr.clone()),
        _ => resolve_matcher(
            &args.expr,
            &args.arg1,
            &args.arg2,
            base_pkg,
            args.dangerously_allow_all,
        )?,
    };
    // The positional forms are an address, a label within packages, or `all
    // <pkg>`, which `resolve_matcher` refuses without `--dangerously-allow-all`:
    // only `-e` can take whole packages past it.
    if let Some(expr) = &args.expr {
        refuse_whole_packages(&m, expr, args.dangerously_allow_all)?;
    }
    if let Some(id) = &args.invocation
        && !matches!(m, Matcher::Addr(_))
    {
        anyhow::bail!(
            "--invocation {id} names the sandbox of the one entrypoint being run, and `{}` is a \
             selection; name one address",
            crate::htquery::format(&m)
        );
    }
    if let Some(first) = args.endpoint.first() {
        if !matches!(m, Matcher::Addr(_)) {
            anyhow::bail!(
                "--endpoint {} binds an endpoint of the one entrypoint being run, and `{}` is a \
                 selection; name one address",
                first.name,
                crate::htquery::format(&m)
            );
        }
        endpoint_overrides(&args.endpoint)?;
    }
    if args.param.is_empty() {
        return Ok((shell, m));
    }
    let Matcher::Addr(addr) = &m else {
        anyhow::bail!(
            "--param binds the one address being run, and `{}` is a selection; \
             name one address, or put the value in it (`//pkg:t@key=value`)",
            crate::htquery::format(&m)
        );
    };
    let bound = bind_params(addr, &args.param)?;
    // `--shell=ADDR` naming the selected address enters it as bound.
    let shell = match shell {
        ShellFlag::Target(s) if s == *addr => ShellFlag::Target(bound.clone()),
        other => other,
    };
    Ok((shell, Matcher::Addr(bound)))
}

/// One `--endpoint <name>=<port>`: a well-formed endpoint name and a port
/// in strict ASCII decimal, 1..=65535, with no sign, space, separator or
/// leading zero. Checked as the flag parses, so clap refuses a malformed one
/// before anything resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointPort {
    pub name: hmodel::endpoint::EndpointName,
    pub port: std::num::NonZeroU16,
}

impl std::str::FromStr for EndpointPort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((name, port)) = s.split_once('=') else {
            return Err(format!(
                "`{}` is not NAME=PORT (`--endpoint debug=41234`)",
                s.escape_debug()
            ));
        };
        let name = hmodel::endpoint::EndpointName::new(name).map_err(|e| e.to_string())?;
        let port = parse_port(port).ok_or_else(|| {
            format!(
                "`{}` is not a port: a port is ASCII decimal from 1 to 65535, with no sign, \
                 space, separator or leading zero",
                port.escape_debug()
            )
        })?;
        Ok(Self { name, port })
    }
}

/// `s` as a port, read strictly: `[1-9][0-9]{0,4}` and at most 65535. `u16`'s
/// own parse takes a leading `+` and zeros, which a port written by a client
/// never has.
fn parse_port(s: &str) -> Option<std::num::NonZeroU16> {
    let b = s.as_bytes();
    if !(1..=5).contains(&b.len()) || b.first() == Some(&b'0') || !b.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    s.parse::<u16>().ok().and_then(std::num::NonZeroU16::new)
}

/// The ports `--endpoint` names, refusing a name given twice: neither is
/// chosen over the other.
fn endpoint_overrides(flags: &[EndpointPort]) -> anyhow::Result<hplugin::driver::EndpointBinding> {
    let mut binding = hplugin::driver::EndpointBinding::default();
    for EndpointPort { name, port } in flags {
        if let Some(first) = binding.insert(name.clone(), *port) {
            anyhow::bail!(
                "--endpoint {name} is given twice ({first} and {port}): give each endpoint one \
                 port"
            );
        }
    }
    Ok(binding)
}

/// A `--param` whose key the address already binds to another value (D13):
/// neither is chosen over the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamConflict {
    pub name: crate::htaddr::ParamName,
    /// The value the address binds.
    pub in_address: String,
    /// The value `--param` gives.
    pub in_flag: crate::htaddr::ParamValue,
}

impl std::fmt::Display for ParamConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "param `{}` is `{}` in the address and `{}` in --param: drop one, or give both \
             the same value",
            self.name, self.in_address, self.in_flag
        )
    }
}

impl std::error::Error for ParamConflict {}

/// `addr` with each `--param KEY=VALUE` merged into its args (D13). Key and
/// value obey the same rules as an address's; a key given twice is refused,
/// and so is one the address binds to a different value ([`ParamConflict`]).
/// The same value twice, once in each place, is the same address.
pub fn bind_params(
    addr: &crate::htaddr::Addr,
    params: &[String],
) -> anyhow::Result<crate::htaddr::Addr> {
    use crate::htaddr::{ParamName, ParamValue};
    let mut args = addr.args.clone();
    let mut given = std::collections::BTreeSet::new();
    for p in params {
        let (k, v) = p
            .split_once('=')
            .with_context(|| format!("--param {p}: expected KEY=VALUE"))?;
        let name = ParamName::new(k).with_context(|| format!("--param {p}"))?;
        let value = ParamValue::new(v).with_context(|| format!("--param {p}"))?;
        anyhow::ensure!(
            given.insert(name.clone()),
            "--param {name} is given twice; give each param once"
        );
        match args.get(name.as_str()) {
            Some(bound) if bound != value.as_str() => {
                return Err(ParamConflict {
                    in_address: bound.clone(),
                    name,
                    in_flag: value,
                }
                .into());
            }
            Some(_) => {}
            None => {
                args.insert(name.as_str().to_owned(), value.as_str().to_owned());
            }
        }
    }
    Ok(crate::htaddr::Addr::new(
        addr.package.clone(),
        addr.name.clone(),
        args,
    ))
}

/// A `-e` selection that takes whole packages
/// ([`Matcher::selects_whole_packages`]) without `--dangerously-allow-all`:
/// `heph run -e //some/pkg` runs every target there, which is rarely what was
/// meant.
fn refuse_whole_packages(
    m: &Matcher,
    expr: &str,
    dangerously_allow_all: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        dangerously_allow_all || !m.selects_whole_packages(),
        "-e '{expr}' selects whole packages: no address, label(), driver() or tree_output() \
         bounds it with &&, so it would run every target it matches, whatever each one does, \
         which is probably not what was intended. Add such a bound to select fewer. \
         {DANGEROUSLY_ALLOW_ALL_WARNING}"
    );
    Ok(())
}

/// The mode of an entrypoint run, in the order the docs state it. `Err` is a
/// combination with no mode at all.
fn choose_mode(facts: &ModeFacts) -> anyhow::Result<(TerminalMode, ModeReason)> {
    refuse_raw_with_shell(facts.raw, facts.shell)?;
    if facts.raw {
        return Ok((TerminalMode::Inherit, ModeReason::Flag));
    }
    if facts.shell {
        // `Engine::invoke` refuses this first, with the driver's name; a slave
        // must still never reach a driver that did not offer to take it.
        anyhow::ensure!(
            facts.offered,
            "`--shell` runs on a PTY, and the driver that spawns does not offer one"
        );
        return Ok((TerminalMode::Pty, ModeReason::Shell));
    }
    let [fd0, fd1, fd2] = facts.ttys;
    let inherit = |reason| Ok((TerminalMode::Inherit, reason));
    if !fd0 {
        return inherit(ModeReason::Fd0NotTty);
    }
    if !fd1 {
        return inherit(ModeReason::Fd1NotTty);
    }
    if !fd2 {
        return inherit(ModeReason::Fd2NotTty);
    }
    if !facts.foreground {
        return inherit(ModeReason::NotForeground);
    }
    if !facts.offered {
        return inherit(ModeReason::PluginNoPty);
    }
    Ok((TerminalMode::Pty, ModeReason::Default))
}

/// Report the mode chosen: a `debug!` under its own target, so the default
/// filter renders nothing and `2>&1 | jq` stays clean, and a `warn!` only for a
/// run that wanted the PTY and could not have it.
fn announce_mode(mode: TerminalMode, reason: ModeReason) {
    tracing::debug!(
        target: "entrypoint_mode",
        mode = mode.as_str(),
        reason = reason.as_str(),
        "entrypoint_mode"
    );
    if reason == ModeReason::PluginNoPty {
        tracing::warn!(
            "the driver of this entrypoint offers no PTY; it runs on heph's own fds instead"
        );
    }
}

/// What an entrypoint's run bound, said as it starts: one line per endpoint
/// and, with `--invocation`, where the invocation's sandbox is. The lines are
/// for people and for checking a `--prepare` prediction, **not a parsing
/// contract** (EP8): a client knows the ports and the ID because it chose
/// them, and reads paths from `--prepare --json`.
fn announce_start(started: &crate::engine::InvocationStarted) {
    for e in &started.endpoints {
        tracing::info!(
            name = %e.name,
            protocol = %e.protocol,
            address = %e.address,
            "endpoint {} ({}) at {}",
            e.name,
            e.protocol,
            e.address,
        );
    }
    if let Some(id) = &started.invocation {
        let sandbox = started.sandbox.display();
        tracing::info!(invocation = %id, %sandbox, "invocation {id} in {sandbox}");
    }
}

/// What a build target's run does with the terminal. The rule for entrypoints
/// is [`choose_mode`]; none of this crosses the plugin seam for `--raw`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildDisplay {
    /// Output is captured, under the TUI or the plain progress lines.
    Captured,
    /// `--raw`: no TUI, the action's output printed plainly.
    Raw,
    /// `--shell`: a shell in the sandbox, on the driver's own PTY.
    Shell,
}

fn build_display(raw: bool, shell: bool) -> BuildDisplay {
    if raw {
        BuildDisplay::Raw
    } else if shell {
        BuildDisplay::Shell
    } else {
        BuildDisplay::Captured
    }
}

/// A build target's `--raw`: the action's output goes to `streams`, through the
/// driver's tee, so it is what `log.txt` holds, redaction included (heph's
/// own line break after a line left open on a terminal aside, D6.3). It never
/// passes stdin: the action reads /dev/null, or `printf A | heph run //x --raw`
/// and `printf B | …` would share a hashin and B would get A's outputs.
///
/// Whether the output streamed is read off the bytes written to `streams`
/// that are terminals ([`terminal_tap`]). A failed process's streamed line
/// words paths with `text` ([`streamed_line_text`]).
pub fn plain_output_wrapper<O, E>(
    text: tui::failure_report::RenderCtx,
    streams: impl Fn() -> (O, E) + Send + Sync + 'static,
) -> InteractiveWrapper
where
    O: tokio::io::AsyncWrite + std::os::fd::AsFd + Send + Sync + Unpin + 'static,
    E: tokio::io::AsyncWrite + std::os::fd::AsFd + Send + Sync + Unpin + 'static,
{
    let text = Arc::new(text);
    Arc::new(move |inner| {
        let (stdout, stderr) = streams();
        let text = Arc::clone(&text);
        Box::pin(async move {
            let tap = terminal_tap::TerminalTap::new();
            let mut stdout = terminal_tap::Tapped::new(stdout, &tap);
            let mut stderr = terminal_tap::Tapped::new(stderr, &tap);
            let result = inner(None, Some(&mut stdout), Some(&mut stderr), None).await;
            terminal_tap::finish_run(&tap, &mut stdout, &mut stderr, result, &text).await
        })
    })
}

/// What a streamed run's failure line is worded with: `engine`'s home
/// redacted and its workspace's paths relative, as the box words them (CQ
/// r2). Reads the filesystem, so it is built once, before the run.
pub fn streamed_line_text(engine: &crate::engine::Engine) -> tui::failure_report::RenderCtx {
    tui::failure_report::RenderCtx {
        redact: tui::text::Redact::heph_home(&engine.home),
        rel: tui::text::WorkspaceRel::workspace(engine.root()),
        ..tui::failure_report::RenderCtx::default()
    }
}

/// The caller's window size as it changes, for a build target's `--shell`, whose
/// PTY is the driver's. Stops with the wrapper that holds it.
struct WinsizeWatch {
    sizes: crate::engine::driver::WinSizeReceiver,
    task: tokio::task::JoinHandle<()>,
}

impl WinsizeWatch {
    /// `None` with no terminal to follow, or no way to hear from it: the shell
    /// then keeps the size it started with.
    fn start() -> Option<Self> {
        let initial = hproc::pty::caller_winsize()?;
        let mut winch =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()) {
                Ok(winch) => winch,
                Err(error) => {
                    tracing::warn!(%error, "not following window size changes");
                    return None;
                }
            };
        let (tx, sizes) = tokio::sync::watch::channel(initial);
        let task = tokio::spawn(async move {
            while winch.recv().await.is_some() {
                if let Some(size) = hproc::pty::caller_winsize() {
                    tx.send_replace(size);
                }
            }
        });
        Some(Self { sizes, task })
    }
}

impl Drop for WinsizeWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The program an entrypoint ran ended without success, with a code or killed
/// by a signal: heph exits 1, or 130 when it received the stop (U15, U19).
/// Under `--raw` (`transparent`) heph exits as the program did instead: its
/// code, or death by its signal. Carried out to `main` as an error so the
/// exit goes through its usual tail.
#[derive(Debug)]
pub struct ToolExit {
    pub exit: hcore::process::Exit,
    pub transparent: bool,
}

impl std::fmt::Display for ToolExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.exit {
            hcore::process::Exit::Code(c) => write!(f, "exited with {c}"),
            hcore::process::Exit::Signal(s) => write!(f, "killed by signal {s}"),
        }
    }
}

impl std::error::Error for ToolExit {}

/// heph failed after the target resolved to an entrypoint (R4): a dep build,
/// a refused arg, materializing the closure, credentials, the spawn itself —
/// exit 1, with `error`'s box — or the run was cancelled before the tool
/// ran (Ctrl-C while its deps built) — exit 130.
#[derive(Debug)]
pub struct InvokeFailed {
    pub code: u8,
    pub error: anyhow::Error,
}

/// Exit status for a cancelled run: Ctrl-C, TERM or HUP.
pub const EXIT_CANCELLED: u8 = 130;

impl std::fmt::Display for InvokeFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for InvokeFailed {}

/// The header label, shared with the TUI view so it can change once the run
/// learns it is invoking an entrypoint rather than building (R20).
#[derive(Clone)]
struct SharedLabel(Arc<std::sync::Mutex<String>>);

impl SharedLabel {
    fn new(label: String) -> Self {
        Self(Arc::new(std::sync::Mutex::new(label)))
    }

    fn set(&self, label: String) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = label;
    }

    fn get(&self) -> String {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// [`tui::BuildHeader`] with a label that can change mid-run.
struct RunHeader {
    counts: tui::BuildHeader,
    label: SharedLabel,
}

impl tui::ProgressHeader for RunHeader {
    fn label(&self) -> String {
        self.label.get()
    }

    fn last_render(&self, core: &tui::BuildState) -> String {
        self.counts.last_render(core)
    }
}

/// The caller's raw cwd and environment, captured before anything else ran:
/// what an entrypoint target runs with.
struct Caller {
    cwd: std::path::PathBuf,
    env: Vec<(OsString, OsString)>,
}

/// What `--shell` asked for. The flag has three states and no two of them mean
/// the same thing to the engine, so they get three variants rather than a
/// `bool` plus an `Option` the reader has to recombine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellFlag {
    /// No `--shell`.
    Absent,
    /// Bare `--shell` (`default_missing_value = ""`): the run infers its single
    /// target, and the engine refuses the request when there isn't one.
    Infer,
    /// `--shell=ADDRESS`.
    Target(crate::htaddr::Addr),
}

/// Parse the `--shell` flag. The address uses the same dialect as the positional
/// target, so `:name` and `./sub:name` mean the same thing in both places.
fn resolve_shell_target(
    shell: Option<&str>,
    base_pkg: &crate::htpkg::PkgBuf,
) -> anyhow::Result<ShellFlag> {
    let Some(value) = shell else {
        return Ok(ShellFlag::Absent);
    };
    if value.is_empty() {
        return Ok(ShellFlag::Infer);
    }
    let addr = crate::htaddr::parse_addr_with_base(value, base_pkg)
        .with_context(|| format!("parse --shell={value}"))?;
    Ok(ShellFlag::Target(addr))
}

/// `--shell=ADDRESS` naming the one address the run selects says nothing bare
/// `--shell` does not, so it takes the bare form's path: the terminal rides on
/// `ResultOptions` for a build, and an entrypoint is invoked with `run_shell`,
/// its terminal mode decided at the handover as for `heph run --shell <ep>`.
/// Only an address that is *not* the selection needs the request-scoped
/// `ShellTarget`.
fn shell_for_selection(shell: ShellFlag, matcher: &Matcher) -> ShellFlag {
    match shell {
        ShellFlag::Target(addr) if matches!(matcher, Matcher::Addr(m) if *m == addr) => {
            ShellFlag::Infer
        }
        other => other,
    }
}

/// How looking up a `--shell=ADDRESS` target before the run came out.
///
/// `heph run` owns both `--shell=` warnings because it owns the whole request:
/// it is the only place that sees the run start and end. Whether the target
/// was entered is observed on the terminal it hands the engine
/// ([`record_entry`]); everything said to the user is decided here, from that
/// and this lookup. The engine keeps no state about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellLookup {
    /// A target has the address. Whether the run reaches it is known only
    /// after the run.
    Found,
    /// No target has it: warned about before the run.
    NotFound,
    /// Resolving it failed some other way: warned about before the run. If
    /// the address is part of the run, the run hits the same error and reports
    /// it on its own terms.
    Failed,
}

impl ShellLookup {
    fn of<T>(lookup: &anyhow::Result<T>) -> Self {
        match lookup {
            Ok(_) => Self::Found,
            Err(e)
                if crate::hmemoizer::downcast_chain_ref::<hplugin::error::TargetNotFoundError>(
                    e,
                )
                .is_some() =>
            {
                Self::NotFound
            }
            Err(_) => Self::Failed,
        }
    }
}

/// Warn, before the run, about a `--shell=ADDRESS` the lookup did not find.
/// Nothing for one it found.
///
/// A typo is decidable in one memoized spec lookup, so the user hears about it
/// while the build is still running rather than after waiting one out. Neither
/// case fails the run: `--shell` is an interactive convenience, and a bad value
/// for it is no reason to throw away a build that is otherwise what was asked.
fn warn_shell_lookup(addr: &crate::htaddr::Addr, lookup: &anyhow::Result<impl Sized>) {
    let Err(e) = lookup else {
        return;
    };
    if ShellLookup::of(lookup) == ShellLookup::NotFound {
        tracing::warn!(
            shell = %addr.format(),
            "--shell names no known target, so no shell will be opened; \
             the build continues — check the address with `heph query //{}`",
            addr.package,
        );
        return;
    }
    tracing::warn!(
        shell = %addr.format(),
        error = %format!("{e:#}"),
        "could not resolve the --shell target, so no shell will be opened; \
         the build continues",
    );
}

/// Whether to warn, after the run, that `--shell=ADDRESS` was not part of it.
///
/// Only for an address the lookup found: one it did not was warned about
/// before the run, so each warning fires at most once by construction. Only
/// after a run that **succeeded**: an unreached shell target on a failed run is
/// a consequence of that failure, and a "not part of this run" on top of, say,
/// the refusal of `--shell=<group>` would talk over the message that names the
/// group's members.
fn warn_not_in_run(lookup: ShellLookup, run_succeeded: bool, entered: bool) -> bool {
    lookup == ShellLookup::Found && run_succeeded && !entered
}

/// The after-run warning. Loud on purpose: the failure mode a warning permits is
/// a typo quietly costing the user their shell, so it names the address, says
/// no shell was opened, and gives the command that lists what the run holds.
fn warn_shell_not_in_run(addr: &crate::htaddr::Addr, request: &str) {
    tracing::warn!(
        shell = %addr.format(),
        request = %request,
        "--shell target was not part of this run, so no shell was opened; \
         nothing in the run resolved that address — list what it does contain \
         with `heph query <selection>`",
    );
}

/// The `--shell=` terminal, recording into `entered` when the engine calls it.
///
/// The engine calls a [`ShellTarget`]'s terminal only from the one frame that
/// takes it for the shell, so a call is exactly "the shell was entered" — a
/// target that did not exist, or that the run never reached, never calls it.
///
/// [`ShellTarget`]: crate::engine::ShellTarget
fn record_entry(terminal: InteractiveWrapper, entered: Arc<AtomicBool>) -> InteractiveWrapper {
    Arc::new(move |inner| {
        // `Relaxed`: the flag publishes no data, and it is read only after the
        // request's futures have completed.
        entered.store(true, Ordering::Relaxed);
        terminal(inner)
    })
}

/// A `--shell=ADDRESS` checked before the run, to be judged after it.
#[derive(Debug)]
struct ShellCheck {
    addr: crate::htaddr::Addr,
    lookup: ShellLookup,
}

impl ShellCheck {
    /// Look the request's `--shell=` target up and warn now if no target has
    /// it. `None` when the request names none, or has no terminal for it: the
    /// engine refuses that request outright, and the refusal is the message.
    ///
    /// The lookup is not wasted work on the happy path: `mem_spec` is keyed by
    /// addr, so the run reuses this exact cell.
    async fn before(
        engine: &Arc<Engine>,
        rs: &Arc<crate::engine::request_state::RequestState>,
    ) -> Option<Self> {
        let target = rs.shell_target().filter(|t| t.terminal.is_some())?;
        let addr = target.addr.clone();
        let lookup = Arc::clone(engine).get_spec(Arc::clone(rs), &addr).await;
        warn_shell_lookup(&addr, &lookup);
        Some(Self {
            lookup: ShellLookup::of(&lookup),
            addr,
        })
    }

    /// Once the run is over: warn if the address exists, the run succeeded, and
    /// no frame entered it.
    fn after(&self, run_succeeded: bool, entered: bool, request: &str) {
        if warn_not_in_run(self.lookup, run_succeeded, entered) {
            warn_shell_not_in_run(&self.addr, request);
        }
    }
}

struct RunApp {
    args: RunArgs,
    engine: Arc<Engine>,
    matcher: Matcher,
    caller: Caller,
    shell: ShellFlag,
    fail_fast: bool,
    auto_approve: bool,
    /// `--no-scratch`: run with every declared scratch cache absent. Implies a
    /// forced rebuild — see where `force` is set.
    scratch_off: bool,
    /// Shared approval queue: attached to the TUI view (so prompts render) and to
    /// the TUI approval handler (so keypresses resolve them). Unused in non-TUI
    /// mode, which prompts on the terminal instead.
    approval: tui::ApprovalCenter,
    /// The TUI header's label: "Running …", or "Invoking …" once the target
    /// turns out to be an entrypoint.
    label: SharedLabel,
}

impl RunApp {
    fn progress_label(&self) -> String {
        format!("Running {}", self.selection())
    }

    fn selection(&self) -> String {
        match &self.matcher {
            Matcher::Addr(a) => a.format(),
            other => crate::htquery::format(other),
        }
    }
}

impl RunApp {
    /// `--prepare`: build the entrypoint's closure through the engine's
    /// [`prepare_invocation`](crate::engine::Engine::prepare_invocation),
    /// then print where the run with this `--invocation` will put things.
    /// A failed build is rendered and exits as a run's does.
    async fn prepare(
        self,
        ctx: &AppContext,
        rs: Arc<crate::engine::request_state::RequestState>,
        addr: crate::htaddr::Addr,
    ) -> anyhow::Result<Option<hcore::process::Exit>> {
        self.label.set(format!("Preparing {}", addr.format()));
        // `requires = "invocation"` at parse time.
        let id = self
            .args
            .invocation
            .clone()
            .context("--prepare requires --invocation")?;
        let req = crate::engine::PrepareRequest::new(
            addr.clone(),
            self.args.args.clone(),
            // Refused at `selection` when a name repeats, so this cannot fail.
            endpoint_overrides(&self.args.endpoint)?,
            id,
        );
        let res = Arc::clone(&self.engine)
            .prepare_invocation(Arc::clone(&rs), req)
            .await;
        let root = self.engine.root().to_path_buf();
        let out = &self.args.out;
        crate::commands::errors::finalize(ctx, &rs, res, None, |prepared| {
            let entry = run_json::PrepareEntry::new(addr, prepared, &root);
            if out.on_stdout() {
                entry.ensure_utf8()?;
                return out.record_of(&entry, &output::never_cancelled);
            }
            // The text block on stdout; under `--json-out`, the record in
            // the file as well.
            if out.enabled() {
                entry.ensure_utf8()?;
            }
            {
                use std::io::Write as _;
                let mut stdout = io::stdout().lock();
                stdout
                    .write_all(entry.text().as_bytes())
                    .and_then(|()| stdout.flush())
                    .context("printing --prepare's paths")?;
            }
            if out.enabled() {
                out.record_of(&entry, &output::never_cancelled)?;
            }
            Ok(())
        })
        .await
        .map(|()| None)
    }

    /// An entrypoint: run it through `Engine::invoke`, the TUI paused for it,
    /// and hand how it ended out of the app: the tool's status (which `main`
    /// turns into 0, 1 or 130), [`InvokeFailed`] for heph's own failure
    /// after resolution, and an ordinary error before it.
    ///
    /// Signals (R9): until the tool is about to be spawned — deps building,
    /// the closure materializing — heph is an ordinary run: Ctrl-C cancels,
    /// TERM and HUP end it, SIGQUIT dumps diagnostics. The handover makes it
    /// transparent while the tool runs (it cancels nothing, prints nothing,
    /// its diagnostic handlers stand down) and installs the relay's
    /// listeners, which forward every signal heph receives into the run; the
    /// driver delivers each to the tool. Once the tool exits (R27), signals
    /// are heph's again: Ctrl-C, TERM and HUP cancel what heph is still
    /// finishing (uploads), silently, and the exit status stays as the tool
    /// ended. An INT, TERM or HUP heph received while the tool ran is a
    /// cancel ([`bootstrap::cancel_requested`]).
    async fn invoke(
        self,
        ctx: AppContext,
        rs: Arc<crate::engine::request_state::RequestState>,
        addr: crate::htaddr::Addr,
    ) -> anyhow::Result<Option<hcore::process::Exit>> {
        let shown = addr.format();
        let invoked = self.invoke_tool(&ctx, &rs, addr).await?;
        end_invocation(&ctx, &rs, &shown, invoked).await
    }

    /// [`invoke`](Self::invoke) under `--json-out`: the request's `events`
    /// folded into the document as the run goes (a dependency that fails is
    /// a culprit record, `selected: false`), then the entrypoint's own
    /// record, last, read from how the invocation ended while the request's
    /// failures are still there. Only then is the end rendered, as
    /// [`invoke`](Self::invoke) does. The program's stdio is untouched.
    async fn invoke_json(
        self,
        ctx: AppContext,
        rs: Arc<crate::engine::request_state::RequestState>,
        addr: crate::htaddr::Addr,
        events: hcore::events::EventReceiver,
        opts: &ResultOptions,
    ) -> anyhow::Result<Option<hcore::process::Exit>> {
        let shown = addr.format();
        // `invoke_tool` takes `self`: the fold reads its own copies.
        let engine = Arc::clone(&self.engine);
        let out = self.args.out.clone();
        let outputs = self.args.output_matcher();
        let src = run_json::Sources {
            engine: &engine,
            rs: &rs,
            out: &out,
            outputs: &outputs,
            opts,
        };
        let mut list = out.printer().start_list()?;
        let run = {
            let (ctx, rs) = (&ctx, &rs);
            let addr = addr.clone();
            async move { Box::pin(self.invoke_tool(ctx, rs, addr)).await }
        };
        let collected =
            run_json::collect_invocation(run, &addr, events, ctx.event_sender(), &src, &mut list)
                .await;
        // Closed unless the invocation was cancelled or an entry is
        // missing: the list is whole once the entrypoint's record is in.
        let close = collected.invocation_may_close();
        let run_json::Collected {
            res,
            events: mut rest,
            mut write_error,
            field_error,
            ..
        } = collected;
        // Background work (cache uploads) still reports to the display.
        if let Some(tx) = ctx.event_sender() {
            tokio::spawn(async move {
                while let Some(ev) = rest.recv().await {
                    if tx.send(ev).is_err() {
                        break;
                    }
                }
            });
        }
        let invoked = res?;
        if close && let Err(e) = list.finish(&|| rs.ctoken().is_cancelled()) {
            write_error = Some(e);
        }
        let ended = end_invocation(&ctx, &rs, &shown, invoked).await;
        run_json::invocation_exit(run_json::doc_error(write_error, field_error), ended)
    }

    /// Run the entrypoint `addr` through `Engine::invoke`, the TUI paused
    /// for it: how it ended, not yet rendered ([`end_invocation`]).
    async fn invoke_tool(
        self,
        ctx: &AppContext,
        rs: &Arc<crate::engine::request_state::RequestState>,
        addr: crate::htaddr::Addr,
    ) -> anyhow::Result<run_json::Invoked> {
        let shown = addr.format();
        self.label.set(format!("Invoking {shown}"));
        let engine = Arc::downgrade(&self.engine);
        let (relay, signals) = bootstrap::signal_relay(move || {
            if let Some(e) = engine.upgrade() {
                e.cancel_all_requests();
            }
        });
        // This invocation's transparency: taken at the handover, handed to
        // `tool_exited` once the tool is done — by the driver that reaped it
        // (the exit hook below, which a cdylib's fires through its `exited`
        // frame), or here once the run returned when nothing fired it (a run
        // that failed before the tool, or whose wait was cancelled).
        let held: Arc<std::sync::Mutex<Option<hcore::shutdown::TransparencyGuard>>> =
            Arc::default();
        // Whether the request was cancelled when the tool was marked exited: a
        // TERM after that cancels what heph is finishing (R27), never the
        // run's own outcome.
        let cancelled_at_exit: Arc<std::sync::OnceLock<bool>> = Arc::default();
        let on_exit = crate::engine::driver::ToolExited::new({
            let held = Arc::clone(&held);
            let cancelled_at_exit = Arc::clone(&cancelled_at_exit);
            let rs = Arc::clone(rs);
            move || {
                _ = cancelled_at_exit.set(rs.ctoken().is_cancelled());
                if let Some(guard) = held.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    hcore::shutdown::tool_exited(guard);
                }
            }
        });
        // The pump, when the handover chose the PTY: started there, finished by
        // the wrapper below once the run returned.
        let session: Arc<std::sync::Mutex<Option<tui::PtySession>>> = Arc::default();
        let raw = self.args.raw;
        // Whether the entrypoint itself is entered. A `--shell=` naming the
        // entrypoint became bare `--shell` (`shell_for_selection`); one naming
        // something else is one of its deps, reached through the request's
        // `ShellTarget`, and the entrypoint then runs as asked.
        let shell = self.shell == ShellFlag::Infer;
        let mut req = InvokeRequest::new(addr, self.caller.cwd, self.caller.env);
        if let Some(id) = self.args.invocation {
            // What a refused second owner of the ID is told holds it: this
            // session, when another terminal could find it.
            req = req.with_invocation(id, ctx.session().public_id());
        }
        // Refused at `selection` when a name repeats, so this cannot fail.
        req = req.with_endpoints(endpoint_overrides(&self.args.endpoint)?);
        // What the run bound, handed over by the engine as the target starts
        // and printed by the wrapper below once the TUI is down, so the lines
        // never draw over it. Not under `--raw`, which promises the target's
        // output and nothing else.
        let started: Arc<std::sync::Mutex<Option<crate::engine::InvocationStarted>>> =
            Arc::default();
        if !raw {
            req = req.with_on_start(crate::engine::InvocationStartHook::new({
                let started = Arc::clone(&started);
                move |s: &crate::engine::InvocationStarted| {
                    *started.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
                }
            }));
        }
        let mut req = req
            .with_args(self.args.args)
            .with_shell(shell)
            .with_signals(signals)
            .with_dispositions(hcore::process::inherited_dispositions().to_vec())
            .with_nofile(hcore::process::inherited_nofile())
            .with_blocked(hcore::process::inherited_blocked().to_vec())
            .with_on_exit(on_exit)
            .with_handover(crate::engine::driver::Handover::deciding({
                let held = Arc::clone(&held);
                let session = Arc::clone(&session);
                move |offered| {
                    let (mode, reason) = choose_mode(&ModeFacts::probe(raw, shell, offered))?;
                    // First: `Direct` is a synchronous stderr write, so the line
                    // precedes raw mode with no flush.
                    announce_mode(mode, reason);
                    // Transparent first: a Ctrl-C between the two must not
                    // cancel a run whose tool is about to own the terminal.
                    let guard = hcore::shutdown::hold_transparent();
                    *held.lock().unwrap_or_else(|e| e.into_inner()) = Some(guard);
                    if let Err(error) = relay.install() {
                        // The tool still runs; only signals sent to heph's own
                        // pid stop reaching it (the terminal's reach it anyway).
                        tracing::error!(error = ?error, "signal relay not installed");
                    }
                    if mode != TerminalMode::Pty {
                        return Ok(None);
                    }
                    let (pump, ends) =
                        tui::PtySession::start().context("starting the PTY session")?;
                    *session.lock().unwrap_or_else(|e| e.into_inner()) = Some(pump);
                    Ok(Some(crate::engine::driver::PtyHandover {
                        slave: ends.slave,
                        stops: ends.stops,
                        continues: ends.continues,
                    }))
                }
            }));
        // Neither the TUI nor the stall notice may draw over the tool, with or
        // without a TUI: nothing progresses while it runs, which is what the
        // watchdog reads as wedged. `Output`, not `Input`: this wraps the
        // whole driver run, materializing included, and until the handover a
        // Ctrl-C there must still cancel. From the handover the transparency
        // hold owns Ctrl-C, for a `--shell` session as much as for a tool.
        //
        // A tool has heph's own fds or the PTY the handover picked, so no stream
        // is handed in, whichever it was.
        let pauser = ctx.interactive().then(|| ctx.pauser());
        let pause: InteractiveWrapper = Arc::new(move |inner| {
            let pauser = pauser.clone();
            let session = Arc::clone(&session);
            let started = Arc::clone(&started);
            Box::pin(async move {
                let guard = match &pauser {
                    Some(p) => Some(p.pause_for(tui::PauseFor::Output).await),
                    None => None,
                };
                let started = started.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(started) = started {
                    announce_start(&started);
                }
                let _quiet = hengine::engine::diag::global().suppress_stall();
                // The tool holds the fds itself and is never logged (R22):
                // there is no tail for a box to leave out.
                let result = inner(None, None, None, None)
                    .await
                    .map(|_| crate::engine::TerminalUse::default());
                // Before any error renders: this leaves the terminal cooked
                // again, whatever the run returned.
                let pump = session.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(pump) = pump {
                    pump.finish().await;
                }
                // The TUI does not come back once the tool has gone: what heph
                // still does (removing the sandbox, uploads) runs with it down.
                // A resume reads the terminal, and would take what the user
                // typed for their shell.
                if let Some(guard) = guard {
                    guard.keep_until_exit();
                }
                result
            })
        });
        req = req.with_wrapper(pause);
        let outcome = self.engine.clone().invoke(rs.clone(), req).await;
        // Read as of the tool's exit: a signal after that cancels only what
        // heph is finishing, never the run's own outcome.
        let cancelled = cancelled_at_exit
            .get()
            .copied()
            .unwrap_or_else(|| rs.ctoken().is_cancelled());
        let guard = held.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(guard) = guard {
            hcore::shutdown::tool_exited(guard);
        }
        Ok(run_json::Invoked { outcome, cancelled })
    }
}

/// How an entrypoint's run ended ([`RunApp::invoke_tool`]), rendered, and
/// handed out of the app: the tool's status (which `main` turns into 0, 1 or
/// 130), [`InvokeFailed`] for heph's own failure after resolution, and an
/// ordinary error before it.
async fn end_invocation(
    ctx: &AppContext,
    rs: &Arc<crate::engine::request_state::RequestState>,
    shown: &str,
    invoked: run_json::Invoked,
) -> anyhow::Result<Option<hcore::process::Exit>> {
    let run_json::Invoked { outcome, cancelled } = invoked;
    match outcome {
        Ok(InvokeOutcome::Exited(exit)) => {
            // heph exits 1 or 130 for any unsuccessful end (U15, U19), so
            // the tool's own status is said here, on stderr, once. The
            // line's format is documented (ENTRYPOINTS.md): it is the only
            // carrier of the tool's status.
            if exit != hcore::process::Exit::Code(0) {
                tracing::error!("✗ {shown} · {}", exit.tool_end());
            }
            Ok(Some(exit))
        }
        Ok(InvokeOutcome::Failed(e)) => {
            // A cancellation reaches here as the driver's bare
            // "cancelled", not a `CancelledError`: the request's token is
            // what says whether this was Ctrl-C.
            let code = if cancelled { EXIT_CANCELLED } else { 1 };
            let res: anyhow::Result<()> = Err(e);
            let finalized = crate::commands::errors::finalize(ctx, rs, res, None, |_| Ok(())).await;
            let error = match finalized {
                Err(error) => error,
                // `finalize` swallows only a `CancelledError`.
                Ok(()) => anyhow::anyhow!("cancelled"),
            };
            Err(InvokeFailed { code, error }.into())
        }
        Err(e) => {
            let res: anyhow::Result<()> = Err(e);
            crate::commands::errors::finalize(ctx, rs, res, None, |_| Ok(())).await?;
            Ok(None)
        }
        Ok(other) => Err(anyhow::anyhow!("unknown invocation outcome {other:?}")),
    }
}

#[async_trait]
impl App for RunApp {
    type Output = Option<hcore::process::Exit>;
    type TuiView = tui::TuiProgressView;
    type CiView = tui::CiProgressView;

    fn tui_view(&self) -> Self::TuiView {
        self.label.set(self.progress_label());
        tui::TuiProgressView::with_header(Box::new(RunHeader {
            counts: tui::BuildHeader::new(String::new()),
            label: self.label.clone(),
        }))
        .with_approval(self.approval.clone())
        .with_notices(
            hcore::approval_notice::NoticeRoots {
                home: self.engine.home.to_path_buf(),
                root: self.engine.root().to_path_buf(),
            },
            crate::engine::approval::read_notice_from_store,
        )
        .with_redact(tui::text::Redact::heph_home(&self.engine.home))
        .with_log_reader(Arc::new(crate::commands::log::EngineTails::new(
            Arc::clone(&self.engine),
            tokio::runtime::Handle::current(),
        )))
        .with_target_reader(Arc::new(crate::commands::log::EngineTargetReader::new(
            Arc::clone(&self.engine),
            tokio::runtime::Handle::current(),
        )))
    }

    fn ci_view(&self) -> Self::CiView {
        tui::CiProgressView::new(self.progress_label())
            .with_log_lines(self.args.log_lines)
            .with_redact(tui::text::Redact::heph_home(&self.engine.home))
            .with_workspace(self.engine.root())
    }

    async fn run(self, ctx: AppContext) -> anyhow::Result<Option<hcore::process::Exit>> {
        let display = build_display(self.args.raw, self.args.shell.is_some());
        let text = streamed_line_text(&self.engine);
        let interactive: Option<InteractiveWrapper> = if display == BuildDisplay::Raw {
            Some(plain_output_wrapper(text, || {
                (tokio::io::stdout(), tokio::io::stderr())
            }))
        } else if ctx.interactive() {
            let pauser = ctx.pauser();
            let text = Arc::new(text);
            // Who owns Ctrl-C while the target holds the terminal. `--shell` puts
            // the user at a live shell inside the sandbox, and its keystrokes —
            // Ctrl-C first among them — are for that session, so the trigger stays
            // suppressed for its duration. A plain run is the opposite: nothing is
            // reading the keyboard, the terminal is merely on loan for the target's
            // output, and Ctrl-C must still cancel the run.
            let pause_for = if display == BuildDisplay::Shell {
                tui::PauseFor::Input
            } else {
                tui::PauseFor::Output
            };
            Some(Arc::new(move |inner| {
                let pauser = pauser.clone();
                let text = Arc::clone(&text);
                Box::pin(async move {
                    let _guard = pauser.pause_for(pause_for).await;
                    // A `--shell` target parks a person at a prompt: nothing
                    // opens, closes or moves bytes for as long as they think,
                    // which is exactly what the stall watchdog reads as wedged.
                    // Without this it prints a stall paragraph over the shell
                    // they are typing into, and again every threshold after.
                    // `PauseFor::Output` is not suppressed: nobody is typing,
                    // the terminal is only on loan for the target's output, and
                    // a target that really is stuck there still deserves the
                    // notice.
                    let _quiet = (pause_for == tui::PauseFor::Input)
                        .then(|| hengine::engine::diag::global().suppress_stall());
                    // Source stdin from the client's /dev/tty via a TtyReader
                    // rather than tokio::io::stdin(): tokio's stdin spawns a
                    // global blocking thread parked on read(0, …) that cannot
                    // be cancelled, keeping the runtime alive past target exit
                    // until the user produces another keystroke. TtyReader
                    // also works on macOS PTY-slave fds where mio's AsyncFd
                    // rejects the registration with EINVAL.
                    //
                    // Only a `--shell` gets stdin; a plain build's action reads
                    // /dev/null, as it does under `--raw`. Stdin is no input of
                    // the cache key, so bytes reaching the action — piped, from
                    // a file, or typed at the terminal — would end up in the
                    // artifact the next run, with other bytes, gets from the
                    // cache. An action that prompts during a plain build loses
                    // its keyboard, and such an action was never hermetic.
                    let mut stdin = (pause_for == tui::PauseFor::Input)
                        .then(tui::tty::TtyReader::from_stdin)
                        .and_then(Result::ok);
                    // Tapped: what reaches a terminal is what makes the
                    // target's output count as streamed (D6.1), and a last
                    // line left open is ended before the TUI comes back (D6.3).
                    let tap = terminal_tap::TerminalTap::new();
                    let mut stdout = terminal_tap::Tapped::new(tokio::io::stdout(), &tap);
                    let mut stderr = terminal_tap::Tapped::new(tokio::io::stderr(), &tap);
                    // A `--shell`'s PTY is the driver's, so the size travels to it.
                    let winsize = (pause_for == tui::PauseFor::Input)
                        .then(WinsizeWatch::start)
                        .flatten();
                    let result = inner(
                        stdin
                            .as_mut()
                            .map(|s| s as &mut (dyn tokio::io::AsyncRead + Send + Sync + Unpin)),
                        Some(&mut stdout),
                        Some(&mut stderr),
                        winsize.as_ref().map(|w| w.sizes.clone()),
                    )
                    .await;
                    // The failure's one line, if its process failed, lands
                    // here, before the TUI comes back over it (D6.1c).
                    terminal_tap::finish_run(&tap, &mut stdout, &mut stderr, result, &text).await
                })
            }))
        } else {
            None
        };

        // What the selector walk could not resolve. The run builds what it did
        // resolve, then reports the rest and exits non-zero; `--fail-fast` keeps
        // today's all-or-nothing walk instead.
        let gaps = Gaps::new(crate::htquery::format(&self.matcher));
        // `--shell=ADDRESS` names its target on the *request* instead of in
        // `ResultOptions` (see `ShellTarget`), because `ResultOptions` does not
        // reach a target resolved as a dependency — and because the engine's
        // bare-`--shell` gates exist precisely to refuse the ambiguity that an
        // address resolves. So the wrapper moves out of `opts` entirely: with a
        // shell target named, every frame that is not it resolves with no
        // terminal, and leaving a wrapper in `opts` would only tell
        // `classify_failure` those targets had streamed their output — which
        // suppresses the process-log tail of a failing one, the exact regression
        // #225 fixed for group members.
        let shell_target = match &self.shell {
            ShellFlag::Target(addr) => Some(addr.clone()),
            ShellFlag::Absent | ShellFlag::Infer => None,
        };
        // Whether the `--shell=` target was entered is observed here, on the
        // terminal this command hands over: the engine calls it exactly when a
        // frame takes the terminal for the shell, and for nothing else.
        let shell_entered = Arc::new(AtomicBool::new(false));
        let (shell_terminal, interactive) = match &shell_target {
            Some(_) => (
                interactive.map(|terminal| record_entry(terminal, Arc::clone(&shell_entered))),
                None,
            ),
            None => (None, interactive),
        };
        let opts = ResultOptions {
            // `--no-scratch` implies `--force`; the engine applies that from
            // `no_scratch` below, so it is not repeated here.
            force: self.args.force,
            shell: self.shell == ShellFlag::Infer,
            interactive,
            frozen: self.args.frozen,
            no_scratch: self.scratch_off,
            discovery: Discovery::keep_going_unless(self.fail_fast, &gaps),
        };
        // In the interactive TUI the prompt renders on the live view and `y`/`n`
        // resolve it; otherwise the notice prints to stderr and the decision is
        // read from the terminal (or auto-approved).
        let approval: Arc<dyn crate::engine::approval::ApprovalHandler> = if ctx.interactive() {
            // Decision lines straight to the TUI's sink, so they keep their
            // colour and carry no log level.
            self.approval.set_log_sink(ctx.sink().clone());
            Arc::new(crate::commands::approval::TuiApprovalHandler::new(
                self.approval.clone(),
                self.auto_approve,
            ))
        } else {
            Arc::new(crate::commands::approval::CliApprovalHandler::new(
                self.auto_approve,
            ))
        };
        let json = self.args.out.enabled();
        // `--prepare`'s document is one record printed once the build is
        // done, not a fold of the events: they go to the display (stderr).
        let (events, json_events) = request_events(json && !self.args.prepare, ctx.event_sender());
        // The shell target is fixed when the request is built: no frame may
        // resolve before it is known (see `ShellTarget`).
        let rs = self.engine.new_state_with_shell(
            self.fail_fast,
            events,
            ctx.bg_pending(),
            self.args.log_lines,
            Some(approval),
            shell_target.map(|addr| crate::engine::ShellTarget {
                addr,
                terminal: shell_terminal,
            }),
        );
        // This command binds params with `--param`: a family it requested is
        // told so, before anything resolves.
        rs.offer_run_param();
        // The request's first event, before anything resolves: the clock
        // counts from it, and the lookups below can take as long as a
        // provider does to evaluate its source (STAGE-18).
        self.engine.announce_request(&rs, self.scratch_off);
        // Both `--shell=` warnings are this command's: the one before the run
        // here, the one after it below, on the entrypoint path and the build
        // path alike.
        let shell_check = ShellCheck::before(&self.engine, &rs).await;
        let request = self.selection();

        // An entrypoint is invoked, not built: it takes its own path from here.
        // An unresolvable address falls through, so the build path reports it
        // the way it reports any other. With args nothing will build, and it
        // is not known to be anything but unresolved: report that error here,
        // rather than saying a target nobody could read is not an entrypoint.
        if let Matcher::Addr(addr) = &self.matcher {
            match self.engine.is_entrypoint(&rs, addr).await {
                // Builds the closure and prints where the run will put
                // things; invokes nothing. Its own `--json` record, so before
                // the refusal below.
                Ok(true) if self.args.prepare => {
                    let addr = addr.clone();
                    return self.prepare(&ctx, rs, addr).await;
                }
                // Only known once the matcher resolved, but before anything
                // executes: an entrypoint runs a program on the terminal, and
                // owns stdout. A usage error (exit 2), as clap's refusals of
                // the flags are. Its record goes to a file (`--json-out`).
                Ok(true) if self.args.out.on_stdout() => {
                    return Err(output::OutputError::Refused(format!(
                        "{} is an entrypoint (`entrypoint = True`): it runs a program on \
                         stdout, so its JSON record cannot go there; pass `--json-out PATH` \
                         instead of `--json` to have it written to a file",
                        addr.format()
                    ))
                    .into());
                }
                Ok(true) => {
                    let addr = addr.clone();
                    let outcome = match json_events {
                        None => self.invoke(ctx, Arc::clone(&rs), addr).await,
                        Some(events) => {
                            Box::pin(self.invoke_json(ctx, Arc::clone(&rs), addr, events, &opts))
                                .await
                        }
                    };
                    if let Some(check) = &shell_check {
                        // `Some(exit)` is a tool that ran: everything it
                        // depends on resolved, whatever its own status.
                        check.after(
                            matches!(outcome, Ok(Some(_))),
                            shell_entered.load(Ordering::Relaxed),
                            &request,
                        );
                    }
                    return outcome;
                }
                // With args or an entrypoint-only flag (`--prepare`,
                // `--invocation`, `--endpoint`) nothing builds below: report
                // why the address did not resolve (an unbound family's
                // params, a BUILD file that fails to evaluate) rather than
                // that it is not an entrypoint.
                Err(e)
                    if !self.args.args.is_empty()
                        || self.args.prepare
                        || self.args.invocation.is_some()
                        || !self.args.endpoint.is_empty() =>
                {
                    let res: anyhow::Result<()> = Err(e);
                    crate::commands::errors::finalize(&ctx, &rs, res, None, |_| Ok(())).await?;
                    return Ok(None);
                }
                Ok(false) | Err(_) => {}
            }
        }
        if !self.args.args.is_empty() {
            anyhow::bail!(
                "arguments after `--` are taken only by a single entrypoint target \
                 (`entrypoint = True`) that declares `args = True`; {} is not one",
                self.selection(),
            );
        }
        if self.args.prepare {
            anyhow::bail!(
                "--prepare prepares an entrypoint's run (`entrypoint = True`), and {} is not \
                 one: drop --prepare",
                self.selection(),
            );
        }
        if let Some(id) = &self.args.invocation {
            anyhow::bail!(
                "--invocation {id} names the sandbox of an entrypoint's run (`entrypoint = \
                 True`), and {} is not one: drop --invocation",
                self.selection(),
            );
        }
        if let Some(first) = self.args.endpoint.first() {
            anyhow::bail!(
                "--endpoint {} binds an endpoint of an entrypoint's run (`entrypoint = True`), \
                 and {} is not one: drop --endpoint",
                first.name,
                self.selection(),
            );
        }

        // Fold both matcher paths into a single `res: Result<Vec<_>>` so the
        // `finalize` paved road handles rendering and exit uniformly. The engine
        // already returns `Err` for cancellation and genuine top-level failures;
        // per-addr failures (default, fail-fast off) live in the request's failure registry.
        let outputs = self.args.output_matcher();
        // An address a composite `-e` names that does not exist fails the
        // run before anything builds (D7, GRAPH-12); `--json` prints `[]`,
        // since nothing matched. A lone address fails on its own path.
        if !matches!(self.matcher, crate::htmatcher::Matcher::Addr(_))
            && let Err(missing) =
                crate::commands::utils::require_named_targets(&self.engine, &rs, &self.matcher)
                    .await
        {
            if json_events.is_some() {
                self.args
                    .out
                    .printer()
                    .start_list()?
                    .finish(&|| rs.ctoken().is_cancelled())?;
            }
            return Err(missing);
        }
        let run = build(
            Arc::clone(&self.engine),
            Arc::clone(&rs),
            self.matcher,
            outputs.clone(),
            &opts,
            &gaps,
        );
        // The document's own end, under `--json`: whether stdout was closed,
        // and its write or field error. The build's failures are rendered by
        // `finalize` below first, whatever happened to the document.
        let mut doc = None;
        let res = match json_events {
            None => run.await,
            Some(events) => {
                let src = run_json::Sources {
                    engine: &self.engine,
                    rs: &rs,
                    out: &self.args.out,
                    outputs: &outputs,
                    opts: &opts,
                };
                let mut list = self.args.out.printer().start_list()?;
                let collected =
                    run_json::collect(run, events, ctx.event_sender(), &src, &mut list).await;
                // Closed only when whole (D10): fail-fast, a skip, Ctrl-C, a
                // closed stdout or an entry left unwritten leaves it without
                // its `]`, and the exit below says why.
                let close = collected.may_close(&gaps);
                let run_json::Collected {
                    res,
                    events: mut rest,
                    stopped,
                    mut write_error,
                    field_error,
                    ..
                } = collected;
                // Background work (cache uploads) still reports to the display.
                if let Some(tx) = ctx.event_sender() {
                    tokio::spawn(async move {
                        while let Some(ev) = rest.recv().await {
                            if tx.send(ev).is_err() {
                                break;
                            }
                        }
                    });
                }
                if close && let Err(e) = list.finish(&|| rs.ctoken().is_cancelled()) {
                    write_error = Some(e);
                }
                doc = Some((stopped, write_error, field_error));
                res
            }
        };

        // A run with gaps skipped part of the graph, so it did not succeed:
        // the shell target may be in what it skipped.
        if let Some(check) = &shell_check {
            check.after(
                res.is_ok() && gaps.is_empty(),
                shell_entered.load(Ordering::Relaxed),
                &request,
            );
        }

        // On success print `--cat-out` / `--list-out`; failures/cancellation are
        // rendered and turned into the right exit by `finalize`.
        let finalized = crate::commands::errors::finalize(&ctx, &rs, res, Some(&gaps), |result| {
            // Outputs are handed over only for a complete selection, exactly
            // as for one where a target failed: `--copy-out` into a directory
            // holding an earlier complete run would otherwise leave the
            // skipped targets' old outputs next to the new ones. `finalize`
            // still turns the skips into the exit.
            let result = if gaps.is_empty() { result } else { Vec::new() };
            if self.args.cat_out {
                for r in &result {
                    for a in &r.artifacts {
                        for e in a.walk()? {
                            let e = e?;
                            if let crate::hartifactcontent::WalkEntryKind::File {
                                mut data, ..
                            } = e.kind
                            {
                                io::copy(&mut data, &mut io::stdout())?;
                            }
                        }
                    }
                }
            } else if self.args.list_out {
                use std::io::Write as _;
                let mut stdout = io::stdout().lock();
                for r in &result {
                    for a in &r.artifacts {
                        for e in a.walk()? {
                            writeln!(stdout, "{}", e?.path.display())
                                .context("printing the output list")?;
                        }
                    }
                }
            }
            if let Some(dir) = &self.args.copy_out {
                let dst = std::path::Path::new(dir);
                let dst = if dst.is_absolute() {
                    dst.to_path_buf()
                } else {
                    std::env::current_dir()
                        .context("resolve current directory for --copy-out")?
                        .join(dst)
                };
                std::fs::create_dir_all(&dst)
                    .with_context(|| format!("create --copy-out dir {:?}", dst))?;
                for r in &result {
                    for a in &r.artifacts {
                        crate::hartifactcontent::unpack::unpack(a.as_ref(), &dst, None, None)
                            .with_context(|| format!("copy output into {:?}", dst))?;
                    }
                }
            }
            Ok(())
        })
        .await;
        match doc {
            None => finalized,
            Some((stopped, write_error, field_error)) => {
                run_json::exit(stopped, write_error, field_error, finalized)
            }
        }
        .map(|()| None)
    }
}

/// Where a request's events go. Under `--json` (`json`), a channel of the
/// command's own: the entry fold reads it first and forwards each event to
/// the display. Otherwise the display's own sender (`display`) and no
/// receiver, so nothing changes: no fold, no per-target state (I4).
pub fn request_events(
    json: bool,
    display: Option<hcore::events::EventSender>,
) -> (
    Option<hcore::events::EventSender>,
    Option<hcore::events::EventReceiver>,
) {
    if json {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Some(tx), Some(rx))
    } else {
        (display, None)
    }
}

/// The build `heph run` runs: one address resolved, or a matcher's batch
/// folded into one result, `outputs` asked of each selected target.
pub async fn build(
    engine: Arc<Engine>,
    rs: Arc<crate::engine::request_state::RequestState>,
    matcher: Matcher,
    outputs: OutputMatcher,
    opts: &ResultOptions,
    gaps: &Gaps,
) -> anyhow::Result<Vec<Arc<crate::engine::EResult>>> {
    match matcher {
        Matcher::Addr(addr) => {
            // A credential named on its own: acquired for its consumers,
            // never run. A selection of packages still passes over it inertly.
            engine.refuse_credential_run(&rs, &addr).await?;
            engine
                .result_addr(rs, &addr, outputs, opts)
                .await
                .map(|r| vec![r])
        }
        m => {
            let batch = Arc::clone(&engine)
                .result(Arc::clone(&rs), &m, outputs, opts)
                .await?;
            let (families, first_family) = (batch.families_skipped, batch.first_family.clone());
            // NOT `batch.ok`: keep-going failures ride inside the Ok and
            // must fold into `res`, or an error the registry didn't record
            // exits 0 in silence. See `fold_batch`.
            let results = crate::commands::errors::fold_batch(batch)?;
            // A selection that matched only families ran nothing, and says
            // how to run one (I2), not "check your selector".
            if results.is_empty()
                && gaps.is_empty()
                && let Some(family) = first_family
            {
                return Err(
                    crate::commands::errors::only_families(&engine, rs, family, families)
                        .await
                        .into(),
                );
            }
            // A selector that chose nothing is a failed run, not a
            // successful empty one — see `require_non_empty`. Unless the
            // walk skipped something: then the skips are the answer, not
            // "check your selector".
            crate::commands::errors::require_non_empty_unless_incomplete(results, gaps)
        }
    }
}

impl RunArgs {
    /// Parse `heph run`'s arguments alone, as the command would see them.
    /// For tests.
    pub fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        use clap::FromArgMatches as _;
        let cmd = Self::augment_args(clap::Command::new("run").no_binary_name(true));
        Self::from_arg_matches(&cmd.try_get_matches_from(args)?)
    }

    /// The matcher `heph run` selects with these arguments from `base_pkg`,
    /// `--param` bound into its address: what [`execute`] runs, refused
    /// before anything builds.
    pub fn matcher(&self, base_pkg: &crate::htpkg::PkgBuf) -> anyhow::Result<Matcher> {
        selection(self, base_pkg).map(|(_, m)| m)
    }

    /// Whether the run reads the selected targets' outputs.
    ///
    /// Outputs are read only by `--cat-out`, `--list-out`, `--copy-out` and
    /// `--json`'s `outputs` field (which reads the same set, through the same
    /// memoized result). Without one, the selected targets are resolved for
    /// their hashouts alone, as dependencies are, so a remote hit transfers no
    /// blob. Asking for every output instead downloaded each selected
    /// target's bytes into the local cache for nobody: a fully cached CI run
    /// over 91 OCI images, each archive carrying its base's layers, spent
    /// minutes pulling them. Execution and the codegen write-back do not
    /// depend on this: a miss still runs and caches the full output set, and
    /// a codegen target still writes its tree.
    pub fn reads_outputs(&self) -> bool {
        self.cat_out
            || self.list_out
            || self.copy_out.is_some()
            || (self.out.enabled() && self.out.wants(RunEntry::OUTPUTS))
    }

    /// The outputs the run asks of each selected target. `--output` keeps
    /// naming groups even without a reader, so a group the target lacks stays
    /// an error.
    pub fn output_matcher(&self) -> OutputMatcher {
        if !self.output.is_empty() {
            OutputMatcher::Exact(self.output.clone())
        } else if self.reads_outputs() {
            OutputMatcher::All
        } else {
            OutputMatcher::None
        }
    }
}

/// The two ways tool args end up where heph cannot use them (R18), refused
/// with what to type instead:
///
/// - `--` with no target before it (`heph run -- a b`): with `last = true`
///   everything after `--` is the tool's, so nothing names a target.
/// - a target address followed by a bare word (`heph run //t:go build`): the
///   positional pair is `<LABEL> <PACKAGE_MATCHER>`, and an address is no
///   label, so the word was meant for the tool. (A bare `--flag` after the
///   address is clap's to refuse, and its error already says `-- --flag`.)
fn refuse_misplaced_tool_args(
    args: &RunArgs,
    base_pkg: &crate::htpkg::PkgBuf,
) -> anyhow::Result<()> {
    if args.expr.is_none() && args.arg1.is_none() && !args.args.is_empty() {
        anyhow::bail!(
            "arguments after `--` need a target before it: `heph run //pkg:tool -- {}`",
            quote_args(&args.args)
        );
    }
    if args.expr.is_none()
        && let (Some(arg1), Some(arg2)) = (&args.arg1, &args.arg2)
        && crate::htaddr::parse_addr_with_base(arg1, base_pkg).is_ok()
    {
        anyhow::bail!(
            "`{arg1}` is a target address, so `{arg2}` is not a package matcher; to pass \
             arguments to an entrypoint, put them after `--`: `heph run {arg1} -- {arg2}`"
        );
    }
    Ok(())
}

/// Args for a hint, lossily and space-joined: only ever shown, never run.
fn quote_args(args: &[OsString]) -> String {
    args.iter()
        .map(|a| a.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn execute(
    args: &RunArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    mut args: RunArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    refuse_raw_with_shell(args.raw, args.shell.is_some())?;
    // Raw, before anything else reads either: what an entrypoint runs with.
    // Not the engine's memoized cwd — the caller's cwd may be outside the
    // workspace, and an entrypoint runs there.
    let caller = Caller {
        cwd: std::env::current_dir().context("read the current directory")?,
        env: std::env::vars_os().collect(),
    };
    let base_pkg = get_cwp()?;
    refuse_misplaced_tool_args(&args, &base_pkg)?;
    let (shell, m) = selection(&args, &base_pkg)?;
    let shell = shell_for_selection(shell, &m);
    // Opened (created, truncated) before anything builds: a path it cannot
    // be is a usage error, exit 2. Relative to the process's cwd, as
    // `--copy-out` is, not `HEPH_CWD`. On a blocking thread: opening a FIFO
    // waits for its reader, which must not park a runtime worker.
    if let Some(path) = args.json_out.clone() {
        let mut out = std::mem::take(&mut args.out);
        args.out = tokio::task::spawn_blocking(move || {
            out.write_to("--json-out", &path)?;
            anyhow::Ok(out)
        })
        .await
        .context("opening --json-out")??;
    }
    let (engine, shutdown) = bootstrap::new_engine(&global, session)?;
    bootstrap::cancel_on_term_and_hup(&shutdown);
    let raw = args.raw;
    // The document on stdout keeps it to itself (I1); one sent to a file
    // leaves the display as it was.
    let json = args.out.on_stdout();
    let dashboard = args.dashboard.dashboard;
    let app = RunApp {
        args,
        engine: std::sync::Arc::clone(&engine),
        matcher: m,
        caller,
        shell,
        fail_fast: global.fail_fast,
        auto_approve: global.auto_approve,
        scratch_off: global.no_scratch,
        approval: tui::ApprovalCenter::new(),
        label: SharedLabel::new(String::new()),
    };
    // Under `--json` stdout is the document's alone (I1): no TUI. Under
    // `--json-out` the document is in a file, and the TUI stays.
    let interactive = tui::should_use_tui(global.no_tui || raw) && !json;

    // Stall watchdog. Registered before the run so it observes the whole stream.
    //
    // The paragraph goes to `<home>/diag/stall-<pid>.log` and the terminal gets
    // one `warn!` naming it. Inline, the table repeated on every escalation
    // buries the build output it is meant to annotate — and it grows exactly when
    // the terminal is least readable. The `warn!` goes through `tracing`, hence
    // the same `LogSink` as every other log, so while the TUI owns the terminal
    // it lands as a proper line instead of interleaving mid-frame.
    //
    // It runs in both TUI and `--no-tui` mode: the CI backend creates the same
    // event channel, so the fold is already paid for, and a hung CI build is
    // precisely where nobody is watching a progress bar.
    let watchdog = (!global.stall_notice.is_zero()).then(|| {
        let threshold = global.stall_notice;
        let diag_sink = sink.clone();
        let log = hengine::engine::diag::StallLog::new(&engine.home);
        let inflight = hengine::engine::diag::InflightLog::new(&engine.home);
        hengine::engine::diag::Watchdog::spawn(
            std::sync::Arc::clone(hengine::engine::diag::global()),
            threshold,
            move |report, snapshot| {
                // Best-effort and first: the paragraph points at this file, and
                // a hang that ends with the process being killed takes every
                // byte of in-flight state with it unless it was already on disk.
                // A failure here must not cost us the paragraph itself.
                if let Err(e) =
                    inflight.write(&hengine::engine::diag::InflightLog::render(snapshot))
                {
                    tracing::warn!(
                        path = %inflight.path().display(),
                        error = %e,
                        "Cannot write the in-flight report"
                    );
                }
                let text = hengine::engine::diag::render_stall(report);
                if let Err(e) = log.append(&text) {
                    // Read-only fs, full disk, gc'd home. The paragraph is the
                    // whole point of the watchdog, so print it rather than lose
                    // it to the failure of its own delivery mechanism.
                    tracing::warn!(
                        path = %log.path().display(),
                        error = %e,
                        "Cannot write the stall diagnostic; printing it instead"
                    );
                    diag_sink.write_diagnostic(&text);
                    return;
                }
                tracing::warn!(
                    path = %log.path().display(),
                    quiet_for_s = report.quiet_for.as_secs(),
                    open = report.open.iter().map(|(_, n, _)| n).sum::<u64>(),
                    "No progress; wrote a stall diagnostic"
                );
            },
        )
    });

    let result = tui::run_app_with(app, sink, session, interactive, dashboard, shutdown).await;
    // Stop before teardown so no paragraph races the final summary.
    if let Some(w) = &watchdog {
        w.stop();
    }
    // Hooks' final writes are awaited by `bootstrap::block_on`, as for every
    // command. An entrypoint's tool ended: heph exits as it did, now that the
    // TUI has torn down.
    match result? {
        None | Some(hcore::process::Exit::Code(0)) => Ok(()),
        Some(exit) => Err(ToolExit {
            exit,
            transparent: raw,
        }
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::htpkg::PkgBuf;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        run: RunArgs,
    }

    fn parse(argv: &[&str]) -> RunArgs {
        Cli::try_parse_from(std::iter::once("run").chain(argv.iter().copied()))
            .expect("parse")
            .run
    }

    /// `--invocation`'s ID is `[a-z0-9_-]{1,64}` (ED13), checked as the flag
    /// parses: what could leave the parent (`..`, `/`), an empty or 65-char
    /// ID, upper case (one directory on a case-insensitive volume would be
    /// two IDs), non-ASCII and NUL are refused, and `-x` as a separate
    /// argument is a flag, never eaten as the ID. After `--` it is the
    /// target's argument, not heph's.
    #[test]
    fn invocation_id_charset() {
        let try_parse = |argv: &[&str]| {
            Cli::try_parse_from(std::iter::once("run").chain(argv.iter().copied())).map(|c| c.run)
        };
        let max = "a".repeat(64);
        for ok in ["x", "vsc-7f3a", "a_b-c", "0", "-", "_", max.as_str()] {
            let args = try_parse(&["//p:t", &format!("--invocation={ok}")])
                .unwrap_or_else(|e| panic!("{ok:?} refused: {e}"));
            assert_eq!(args.invocation.map(|i| i.to_string()).as_deref(), Some(ok));
        }
        let long = "a".repeat(65);
        for bad in [
            "..",
            "a/b",
            "/",
            "",
            long.as_str(),
            "Vsc",
            "X",
            "é",
            "a\0b",
            "a.b",
            "a b",
        ] {
            assert!(
                crate::engine::InvocationId::new(bad).is_err(),
                "{bad:?} accepted by the type"
            );
            assert!(
                try_parse(&["//p:t", "--invocation", bad]).is_err(),
                "{bad:?} accepted by the flag"
            );
        }
        // `-x` as its own argument is a flag, not the ID.
        let err = try_parse(&["//p:t", "--invocation", "-x"]).err();
        assert!(err.is_some(), "`-x` was taken as the ID");
        // After `--`, the target's.
        let args = try_parse(&["//p:t", "--", "--invocation", "x"]).expect("parse");
        assert!(args.invocation.is_none());
        assert_eq!(args.args, ["--invocation", "x"]);
    }

    /// `--endpoint NAME=PORT` parses strictly (EP8): the port is ASCII
    /// decimal 1..=65535 with no sign, space, separator or leading zero, the
    /// name an endpoint name, and exactly one `=` between them. A name given
    /// twice, or the flag with a selection, is refused before anything
    /// resolves.
    #[test]
    fn run_endpoint_flag() {
        let try_parse = |argv: &[&str]| {
            Cli::try_parse_from(std::iter::once("run").chain(argv.iter().copied())).map(|c| c.run)
        };
        for (ok, port) in [("debug=1", 1), ("debug=65535", 65535), ("a_1=41234", 41234)] {
            let args = try_parse(&["//p:t", "--endpoint", ok])
                .unwrap_or_else(|e| panic!("{ok:?} refused: {e}"));
            let [EndpointPort { port: got, .. }] = &args.endpoint[..] else {
                panic!("{ok:?}: {:?}", args.endpoint);
            };
            assert_eq!(got.get(), port, "{ok:?}");
        }
        for bad in [
            "debug=0",
            "debug=65536",
            "debug=99999999999999999999",
            "debug=+1",
            "debug=-1",
            "debug=01",
            "debug= 1",
            "debug=1 ",
            "debug=0x10",
            "debug=1_000",
            "debug=1,000",
            "debug=١٢٣",
            "debug=",
            "=1",
            "debug=1=2",
            "debug",
            "Debug=1",
            "1debug=1",
            "",
        ] {
            assert!(
                try_parse(&["//p:t", "--endpoint", bad]).is_err(),
                "{bad:?} accepted by the flag"
            );
        }
        let base = PkgBuf::from("");
        let twice = try_parse(&["//p:t", "--endpoint", "a=1", "--endpoint", "a=2"]).expect("parse");
        let err = format!("{:#}", selection(&twice, &base).expect_err("twice"));
        assert!(
            err.contains("--endpoint a is given twice (1 and 2)"),
            "{err}"
        );
        let two = try_parse(&["//p:t", "--endpoint", "a=1", "--endpoint", "b=2"]).expect("parse");
        selection(&two, &base).expect("two names");
        for sel in [["-e", "//p:a || //p:b"], ["-e", "//p/..."]] {
            let mut argv = sel.to_vec();
            argv.extend(["--endpoint", "a=1", "--dangerously-allow-all"]);
            let args = try_parse(&argv).expect("parse");
            let err = format!("{:#}", selection(&args, &base).expect_err("selection"));
            assert!(err.contains("--endpoint a binds an endpoint"), "{err}");
            assert!(err.contains("is a selection; name one address"), "{err}");
        }
    }

    /// `--shell`, `--cat-out`, `--list-out` and `--raw` want stdout or the
    /// terminal, which `--json`, `--fields` and `--jq` give the document:
    /// each pair is a parse error, exit 2, before anything resolves. `--output`
    /// (output names) is not the output group, and parses with `--json`.
    #[test]
    fn run_json_refusals() {
        let mut checked = 0;
        for mode in [
            &["--shell"][..],
            &["--shell=//p:t"],
            &["--cat-out"],
            &["--list-out"],
            &["--raw"],
        ] {
            for flags in [&["--json"][..], &["--fields", "addr"], &["--jq", "."]] {
                let argv: Vec<&str> = std::iter::once("run")
                    .chain(["//p:t"])
                    .chain(mode.iter().copied())
                    .chain(flags.iter().copied())
                    .collect();
                let err = match Cli::try_parse_from(&argv) {
                    Ok(_) => panic!("{argv:?} parsed"),
                    Err(e) => e,
                };
                assert_eq!(
                    err.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{argv:?}: {err}"
                );
                assert_eq!(err.exit_code(), 2, "{argv:?}");
                checked += 1;
            }
        }
        assert_eq!(checked, 15);
        let args = parse(&["//p:t", "--json", "--output", "bin", "--copy-out", "d"]);
        assert!(args.out.enabled());
        assert_eq!(args.output, ["bin"]);
        assert!(!parse(&["//p:t", "--output", "bin"]).out.enabled());

        // `--json-out` sends the document to a file: not with `--json`,
        // which sends it to stdout, but with every flag that wants stdout or
        // the terminal, and with `--fields`/`--jq`, which shape the file.
        let argv = ["run", "//p:t", "--json", "--json-out", "x"];
        let err = Cli::try_parse_from(argv)
            .err()
            .expect("--json --json-out parsed");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{err}"
        );
        assert_eq!(err.exit_code(), 2);
        for mode in [
            &["--shell"][..],
            &["--cat-out"],
            &["--list-out"],
            &["--raw"],
            &["--fields", "addr"],
            &["--jq", "."],
            &["--invocation", "i", "--prepare"],
        ] {
            let mut argv = vec!["//p:t", "--json-out", "x"];
            argv.extend(mode);
            let args = parse(&argv);
            assert_eq!(
                args.json_out.as_deref(),
                Some(std::path::Path::new("x")),
                "{argv:?}"
            );
        }
    }

    /// Which flags read the selected targets' outputs, and so fetch a remote
    /// hit's blobs: not `--json`'s default fields, but its `outputs` field,
    /// and the readers without `--json`.
    #[test]
    fn reads_outputs_table() {
        let rows: [(&[&str], bool); 8] = [
            (&["//p:t"], false),
            (&["//p:t", "--json"], false),
            (&["//p:t", "--fields", "addr,hashin"], false),
            (&["//p:t", "--json", "--fields", "+outputs"], true),
            (&["//p:t", "--fields", "addr,outputs"], true),
            (&["//p:t", "--list-out"], true),
            (&["//p:t", "--cat-out"], true),
            (&["//p:t", "--copy-out", "d"], true),
        ];
        for (argv, want) in rows {
            let args = parse(argv);
            assert_eq!(args.reads_outputs(), want, "{argv:?}");
            let all = matches!(args.output_matcher(), OutputMatcher::All);
            assert_eq!(all, want, "{argv:?}");
            assert_eq!(
                RunArgs::try_parse_from(argv)
                    .expect("parse")
                    .reads_outputs(),
                want,
                "{argv:?}"
            );
        }
        // `--output` names the groups whatever reads them.
        let args = parse(&["//p:t", "--json", "--output", "bin"]);
        assert!(matches!(args.output_matcher(), OutputMatcher::Exact(g) if g == ["bin"]));
    }

    /// Without an output flag the request reports to the display's own
    /// sender and nothing folds; under one it gets a channel of its own.
    #[tokio::test]
    async fn request_events_table() {
        let ev = || hcore::events::BuildEvent {
            at_unix_ms: 1,
            kind: hcore::events::BuildEventKind::RemoteCacheMiss {
                addr: "//p:t".into(),
            },
        };
        let (display, mut shown) = tokio::sync::mpsc::unbounded_channel();

        let (tx, rx) = request_events(false, Some(display.clone()));
        assert!(rx.is_none(), "no fold");
        tx.expect("the display's sender").send(ev()).expect("send");
        assert!(shown.try_recv().is_ok(), "straight to the display");
        let (tx, rx) = request_events(false, None);
        assert!(tx.is_none() && rx.is_none(), "no display, no events");

        let (tx, rx) = request_events(true, Some(display));
        tx.expect("the fold's sender").send(ev()).expect("send");
        assert!(rx.expect("the fold's receiver").try_recv().is_ok());
        assert!(
            shown.try_recv().is_err(),
            "the fold forwards, not the request"
        );
    }

    /// `-D` is the run's own flag, in either place on the label form
    /// (`r build -D //...`) and the address form; off unless given.
    #[test]
    fn dashboard_flag_parses_on_run() {
        for argv in [
            &["build", "-D", "//..."][..],
            &["build", "//...", "-D"],
            &["-D", "//p:t"],
            &["--dashboard", "//p:t"],
        ] {
            assert!(parse(argv).dashboard.dashboard, "{argv:?}");
        }
        let args = parse(&["build", "-D", "//..."]);
        assert_eq!(args.arg1.as_deref(), Some("build"));
        assert_eq!(args.arg2.as_deref(), Some("//..."));
        assert!(!parse(&["//p:t"]).dashboard.dashboard);
        assert!(
            parse(&["//t:go", "--", "-D"]).args == [OsString::from("-D")],
            "after `--`, -D is the program's"
        );
    }

    /// Everything after `--` is the program's, in order and verbatim — heph's
    /// own flag names included, so `-- --quiet` reaches the tool (D18).
    #[test]
    fn args_after_double_dash_are_the_programs() {
        let args = parse(&["//t:go", "--", "--quiet", "", "-e", "--force", "x y"]);
        assert_eq!(args.arg1.as_deref(), Some("//t:go"));
        assert!(!args.force, "a flag after `--` is not heph's");
        assert_eq!(
            args.args,
            ["--quiet", "", "-e", "--force", "x y"].map(OsString::from)
        );
        assert!(
            parse(&["//t:go", "--"]).args.is_empty(),
            "a bare `--` is fine"
        );
        assert!(parse(&["//t:go"]).args.is_empty());
    }

    fn misplaced(argv: &[&str]) -> Option<String> {
        refuse_misplaced_tool_args(&parse(argv), &crate::htpkg::PkgBuf::from("app"))
            .err()
            .map(|e| format!("{e:#}"))
    }

    /// The selection parser rows (R18): what parses, what is refused with a
    /// hint before anything resolves, and what reaches the run (where the
    /// selection decides).
    #[test]
    fn selection_parser_rows() {
        // `-e` with args: parses; refused at run time unless the expression is
        // a single entrypoint address.
        let args = parse(&["-e", "//app:x", "--", "a"]);
        assert_eq!(args.expr.as_deref(), Some("//app:x"));
        assert_eq!(args.args, [OsString::from("a")]);
        assert_eq!(misplaced(&["-e", "//app:x", "--", "a"]), None);

        // A label and a package with args: parses as the label form; the run
        // refuses the args, since a selection is never an invocation.
        let args = parse(&["lint", "//app/...", "--", "a"]);
        assert_eq!(
            (args.arg1.as_deref(), args.arg2.as_deref()),
            (Some("lint"), Some("//app/..."))
        );
        assert_eq!(misplaced(&["lint", "//app/...", "--", "a"]), None);

        // `--` with no target before it: everything after is the tool's, so
        // nothing names a target.
        let args = parse(&["--", "//app:x", "a"]);
        assert_eq!(args.arg1, None, "`last = true`: `-- //x` names no target");
        let msg = misplaced(&["--", "//app:x", "a"]).expect("refused");
        assert!(msg.contains("need a target before it"), "{msg}");
        assert!(msg.contains("heph run //pkg:tool -- //app:x a"), "{msg}");

        // A bare word after an address was meant for the tool.
        let msg = misplaced(&["//app:x", "build"]).expect("refused");
        assert!(msg.contains("heph run //app:x -- build"), "{msg}");
        let msg = misplaced(&[":x", "build"]).expect("relative address too");
        assert!(msg.contains("put them after `--`"), "{msg}");

        // A bare flag after an address is clap's to refuse, and it says how.
        let err = Cli::try_parse_from(["run", "//app:x", "--verbose-tool"])
            .err()
            .expect("an unknown flag");
        let rendered = err.render().to_string();
        assert!(rendered.contains("-- --verbose-tool"), "{rendered}");
    }

    fn facts(
        raw: bool,
        shell: bool,
        ttys: [bool; 3],
        foreground: bool,
        offered: bool,
    ) -> ModeFacts {
        ModeFacts {
            raw,
            shell,
            ttys,
            foreground,
            offered,
        }
    }

    /// The rule of the mode, written out independently of `choose_mode`'s order
    /// of early returns: `None` is a refusal.
    fn expected(f: &ModeFacts) -> Option<(TerminalMode, ModeReason)> {
        use ModeReason as R;
        use TerminalMode::{Inherit, Pty};
        Some(match f {
            ModeFacts {
                raw: true,
                shell: true,
                ..
            } => return None,
            ModeFacts { raw: true, .. } => (Inherit, R::Flag),
            ModeFacts {
                shell: true,
                offered: false,
                ..
            } => return None,
            ModeFacts { shell: true, .. } => (Pty, R::Shell),
            ModeFacts {
                ttys: [false, _, _],
                ..
            } => (Inherit, R::Fd0NotTty),
            ModeFacts {
                ttys: [_, false, _],
                ..
            } => (Inherit, R::Fd1NotTty),
            ModeFacts {
                ttys: [_, _, false],
                ..
            } => (Inherit, R::Fd2NotTty),
            ModeFacts {
                foreground: false, ..
            } => (Inherit, R::NotForeground),
            ModeFacts { offered: false, .. } => (Inherit, R::PluginNoPty),
            _ => (Pty, R::Default),
        })
    }

    const BOOLS: [bool; 2] = [false, true];

    /// {`--raw`, `--shell`, neither} (and both, refused) × tty or not on each of
    /// fds 0, 1, 2 × foreground or not × offered or not, for an entrypoint and
    /// for a build target.
    #[test]
    fn mode_choice_table() {
        let mut rows = 0;
        for raw in BOOLS {
            for shell in BOOLS {
                for fd0 in BOOLS {
                    for fd1 in BOOLS {
                        for fd2 in BOOLS {
                            for foreground in BOOLS {
                                for offered in BOOLS {
                                    let f = facts(raw, shell, [fd0, fd1, fd2], foreground, offered);
                                    assert_eq!(choose_mode(&f).ok(), expected(&f), "{f:?}");
                                    rows += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(rows, 4 * 8 * 2 * 2);

        // The named rows: each inherits, on any partial redirect.
        for (name, ttys, reason) in [
            (
                "stdin tty, stdout a file",
                [true, false, true],
                ModeReason::Fd1NotTty,
            ),
            (
                "stdout tty, stdin a file",
                [false, true, true],
                ModeReason::Fd0NotTty,
            ),
            (
                "only stderr redirected",
                [true, true, false],
                ModeReason::Fd2NotTty,
            ),
        ] {
            assert_eq!(
                choose_mode(&facts(false, false, ttys, true, true)).ok(),
                Some((TerminalMode::Inherit, reason)),
                "{name}",
            );
        }

        // A build target has no mode: only its display moves, on the flags alone.
        // `--raw --shell` never reaches it (`refuse_raw_with_shell`).
        assert_eq!(build_display(false, false), BuildDisplay::Captured);
        assert_eq!(build_display(true, false), BuildDisplay::Raw);
        assert_eq!(build_display(false, true), BuildDisplay::Shell);
    }

    /// Everything [`announce_mode`] logs at debug level and above, targets shown.
    fn captured_log(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl io::Write for Buf {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        hcore::blocking::with_default(&tracing::Dispatch::new(subscriber), f);
        String::from_utf8(buf.0.lock().expect("log buffer").clone()).expect("utf-8 log")
    }

    #[test]
    fn entrypoint_mode_event_reasons() {
        let on_a_terminal = [true, true, true];
        for (f, mode, reason) in [
            (
                facts(false, false, on_a_terminal, true, true),
                "pty",
                "default",
            ),
            (
                facts(true, false, on_a_terminal, true, true),
                "inherit",
                "flag",
            ),
            (
                facts(false, false, [false, true, true], true, true),
                "inherit",
                "fd0_not_tty",
            ),
            (
                facts(false, false, [true, false, true], true, true),
                "inherit",
                "fd1_not_tty",
            ),
            (
                facts(false, false, [true, true, false], true, true),
                "inherit",
                "fd2_not_tty",
            ),
            (
                facts(false, false, on_a_terminal, false, true),
                "inherit",
                "not_foreground",
            ),
            (
                facts(false, false, on_a_terminal, true, false),
                "inherit",
                "plugin_no_pty",
            ),
            (
                facts(false, true, [false, false, false], false, true),
                "pty",
                "shell",
            ),
        ] {
            let (m, r) = choose_mode(&f).expect("a mode");
            let log = captured_log(|| announce_mode(m, r));
            assert!(
                log.contains("DEBUG entrypoint_mode:")
                    && log.contains(&format!("mode=\"{mode}\""))
                    && log.contains(&format!("reason=\"{reason}\"")),
                "{f:?}: {log}"
            );
        }
    }

    /// The host's half; the engine's, that `offered` reflects the driver that
    /// spawns, is the test of this name in `crates/e2e/tests/entrypoint.rs`.
    #[test]
    fn pty_fallback_warns_when_plugin_offers_none() {
        let on_a_terminal = [true, true, true];
        let (mode, reason) =
            choose_mode(&facts(false, false, on_a_terminal, true, false)).expect("falls back");
        assert_eq!(mode, TerminalMode::Inherit);
        let log = captured_log(|| announce_mode(mode, reason));
        assert!(
            log.contains("WARN") && log.contains("offers no PTY"),
            "{log}"
        );

        // Nothing to warn of when the PTY was never in question.
        let (mode, reason) = choose_mode(&facts(false, false, [false, true, true], true, false))
            .expect("a redirected run inherits");
        let log = captured_log(|| announce_mode(mode, reason));
        assert!(!log.contains("WARN"), "{log}");

        // `--shell` has no inherited form.
        let err = choose_mode(&facts(false, true, on_a_terminal, true, false))
            .expect_err("nothing to fall back to");
        assert!(format!("{err:#}").contains("does not offer"), "{err:#}");
    }

    /// Non-UTF-8 args reach the tool byte for byte.
    #[test]
    fn non_utf8_args_are_kept() {
        use std::os::unix::ffi::OsStringExt as _;
        let raw = OsString::from_vec(vec![b'a', 0xff, b'b']);
        let args = Cli::try_parse_from([
            OsString::from("run"),
            OsString::from("//app:x"),
            OsString::from("--"),
            raw.clone(),
        ])
        .expect("parse")
        .run;
        assert_eq!(args.args, [raw]);
    }

    /// `--shell=ADDRESS` must reach the command as a value. The whole feature
    /// rests on clap keeping it: strip `num_args`/`require_equals` and this
    /// invocation stops parsing altogether.
    #[test]
    fn shell_captures_its_value() {
        let args = parse(&["--shell=//pkg:a", "//pkg:g"]);
        assert_eq!(args.shell.as_deref(), Some("//pkg:a"));
        assert_eq!(args.arg1.as_deref(), Some("//pkg:g"));
    }

    /// `--shell=X` naming the run's one selected address takes the bare form's
    /// path (so an entrypoint `X` is invoked with `run_shell`); naming anything
    /// else, or with a selection, stays a request-scoped shell target.
    #[test]
    fn shell_target_naming_the_selection_is_the_bare_form() -> anyhow::Result<()> {
        let a = crate::htaddr::parse_addr("//pkg:a")?;
        let b = crate::htaddr::parse_addr("//pkg:b")?;
        assert_eq!(
            shell_for_selection(ShellFlag::Target(a.clone()), &Matcher::Addr(a.clone())),
            ShellFlag::Infer,
        );
        assert_eq!(
            shell_for_selection(ShellFlag::Target(b.clone()), &Matcher::Addr(a.clone())),
            ShellFlag::Target(b),
        );
        assert_eq!(
            shell_for_selection(
                ShellFlag::Target(a.clone()),
                &Matcher::Package(PkgBuf::from("pkg"))
            ),
            ShellFlag::Target(a),
        );
        assert_eq!(
            shell_for_selection(ShellFlag::Absent, &Matcher::Package(PkgBuf::from("pkg"))),
            ShellFlag::Absent,
        );
        Ok(())
    }

    /// Bare `--shell` stays a mode: present, naming no target. `require_equals`
    /// is what keeps the following word a positional rather than the value.
    #[test]
    fn bare_shell_names_no_target() {
        let args = parse(&["--shell", "//pkg:a"]);
        assert_eq!(args.shell.as_deref(), Some(""));
        assert_eq!(args.arg1.as_deref(), Some("//pkg:a"));
        assert!(
            parse(&["//pkg:a"]).shell.is_none(),
            "no --shell at all is distinct from the bare flag",
        );
    }

    /// The three states are distinct, and only the addressed one names a target
    /// on the request. Collapsing `Absent` and `Infer` would make a plain
    /// `heph run` try to open a shell; collapsing `Infer` and `Target` would put
    /// the run back to discarding the value.
    #[test]
    fn resolve_shell_target_distinguishes_the_three_forms() -> anyhow::Result<()> {
        let pkg = PkgBuf::from("cmd/server");
        assert_eq!(resolve_shell_target(None, &pkg)?, ShellFlag::Absent);
        assert_eq!(resolve_shell_target(Some(""), &pkg)?, ShellFlag::Infer);
        assert_eq!(
            resolve_shell_target(Some("//lib:core"), &pkg)?,
            ShellFlag::Target(crate::htaddr::parse_addr("//lib:core")?),
        );
        Ok(())
    }

    /// The value is an address in the same dialect as the positional target, so
    /// `:name` means the same thing in both places.
    #[test]
    fn shell_target_resolves_relative_to_the_current_package() -> anyhow::Result<()> {
        let pkg = PkgBuf::from("cmd/server");
        assert_eq!(
            resolve_shell_target(Some(":bin"), &pkg)?,
            ShellFlag::Target(crate::htaddr::parse_addr("//cmd/server:bin")?),
        );
        Ok(())
    }

    /// The after-run warning fires only for an address that exists, on a run
    /// that succeeded, when no frame entered it. Each other row is a case where
    /// it would be wrong: the address was entered; the run failed (an unreached
    /// target is then a consequence, and a `--shell=<group>` refusal must not
    /// be talked over); the address was already warned about before the run.
    /// The engine calling the handed-over terminal is the only signal that the
    /// `--shell=` target was entered, so the wrapper must record the call and
    /// still hand the target the real terminal: a wrapper that records but does
    /// not pass through would open no shell, and one that passes through
    /// without recording would warn "not part of this run" over a shell the
    /// user just used.
    #[tokio::test]
    async fn record_entry_records_the_call_and_passes_it_through() -> anyhow::Result<()> {
        let reached = Arc::new(AtomicBool::new(false));
        let terminal: InteractiveWrapper = Arc::new(|inner: crate::engine::InteractiveInner| {
            Box::pin(async move {
                inner(None, None, None, None).await?;
                Ok(crate::engine::TerminalUse::default())
            })
        });
        let entered = Arc::new(AtomicBool::new(false));
        let wrapped = record_entry(terminal, Arc::clone(&entered));
        assert!(
            !entered.load(Ordering::Relaxed),
            "building the wrapper enters nothing"
        );

        let target = Arc::clone(&reached);
        wrapped(Box::new(move |_, _, _, _| {
            Box::pin(async move {
                target.store(true, Ordering::Relaxed);
                Ok(crate::engine::RunEnd::default())
            })
        }))
        .await?;

        assert!(entered.load(Ordering::Relaxed), "a call is an entry");
        assert!(
            reached.load(Ordering::Relaxed),
            "…and the target got the terminal"
        );
        Ok(())
    }

    #[test]
    fn warn_not_in_run_only_for_a_found_target_a_successful_run_never_entered() {
        use ShellLookup::{Failed, Found, NotFound};
        for (lookup, succeeded, entered, warns) in [
            (Found, true, false, true),
            (Found, true, true, false),
            (Found, false, false, false),
            (Found, false, true, false),
            (NotFound, true, false, false),
            (NotFound, false, false, false),
            (Failed, true, false, false),
            (Failed, false, false, false),
        ] {
            assert_eq!(
                warn_not_in_run(lookup, succeeded, entered),
                warns,
                "lookup={lookup:?} succeeded={succeeded} entered={entered}",
            );
        }
    }

    /// The lookup tells a missing target from one that failed to resolve: only
    /// the first is "names no known target", and only `Found` is judged after.
    #[test]
    fn shell_lookup_classifies_the_spec_lookup() {
        let addr = crate::htaddr::parse_addr("//pkg:typo").expect("addr");
        let found: anyhow::Result<()> = Ok(());
        assert_eq!(ShellLookup::of(&found), ShellLookup::Found);
        let missing: anyhow::Result<()> = Err(anyhow::Error::new(
            hplugin::error::TargetNotFoundError { addr },
        )
        .context("resolve spec"));
        assert_eq!(ShellLookup::of(&missing), ShellLookup::NotFound);
        let broken: anyhow::Result<()> = Err(anyhow::anyhow!("BUILD file does not parse"));
        assert_eq!(ShellLookup::of(&broken), ShellLookup::Failed);
    }

    /// The warnings are really emitted, with the address, the consequence and
    /// the command that finds the right address — and the before/after pair
    /// says each thing once: a target the lookup did not find is warned about
    /// before the run, and never again after it.
    #[test]
    fn shell_warnings_are_emitted_once_each() {
        let typo = crate::htaddr::parse_addr("//pkg:typo").expect("addr");
        let missing: anyhow::Result<()> =
            Err(anyhow::Error::new(hplugin::error::TargetNotFoundError {
                addr: typo.clone(),
            }));
        let log = captured_log(|| {
            warn_shell_lookup(&typo, &missing);
            ShellCheck {
                addr: typo.clone(),
                lookup: ShellLookup::of(&missing),
            }
            .after(true, false, "//pkg:a");
        });
        assert_eq!(log.matches("//pkg:typo").count(), 1, "log: {log}");
        assert!(log.contains("names no known target"), "log: {log}");
        assert!(log.contains("no shell will be opened"), "log: {log}");
        assert!(log.contains("heph query //pkg"), "log: {log}");

        let outside = crate::htaddr::parse_addr("//pkg:b").expect("addr");
        let found: anyhow::Result<()> = Ok(());
        let log = captured_log(|| {
            warn_shell_lookup(&outside, &found);
            let check = ShellCheck {
                addr: outside.clone(),
                lookup: ShellLookup::of(&found),
            };
            check.after(true, false, "//pkg:a");
        });
        assert_eq!(log.matches("shell=//pkg:b").count(), 1, "log: {log}");
        assert!(log.contains("was not part of this run"), "log: {log}");
        assert!(log.contains("no shell was opened"), "log: {log}");
        assert!(log.contains("request=//pkg:a"), "log: {log}");

        let log = captured_log(|| {
            ShellCheck {
                addr: outside.clone(),
                lookup: ShellLookup::Found,
            }
            .after(true, true, "//pkg:a");
        });
        assert!(
            log.is_empty(),
            "an entered target is not warned about: {log}"
        );
    }

    /// An unparseable value fails, with the value in the message — never a
    /// silently ignored flag, which is the defect this feature fixes.
    #[test]
    fn unparseable_shell_target_is_rejected() {
        let err = resolve_shell_target(Some("not an address"), &PkgBuf::from(""))
            .err()
            .expect("must reject");
        assert!(
            format!("{err:#}").contains("parse --shell=not an address"),
            "{err:#}",
        );
    }

    /// `selection`, which `execute` calls before anything builds, from the
    /// command line as typed: whole packages, through `-e` or the positional
    /// `all <pkg>`, are refused with a pointer at `--dangerously-allow-all`
    /// that says why it is dangerous, and selected with it; addresses, labels,
    /// `<label> <pkg>` and `--shell=ADDR` alone never need it.
    #[test]
    fn whole_packages_need_dangerously_allow_all() {
        let select = |argv: &[&str]| selection(&parse(argv), &PkgBuf::from(""));
        for argv in [
            &["-e", "//some/pkg"][..],
            &["-e", "//some/..."],
            &["-e", "//... && !//vendor/..."],
            &["-e", "!label(slow)"],
            &["--shell=//some/pkg:t", "-e", "//some/pkg"],
            &["all", "//some/..."],
        ] {
            let err = select(argv).expect_err("refused without --dangerously-allow-all");
            let msg = format!("{err:#}");
            assert!(msg.contains("--dangerously-allow-all"), "{argv:?}: {msg}");
            for why in [
                "every target",
                "probably not what was intended",
                "dangerous and should be used very carefully",
            ] {
                assert!(msg.contains(why), "{argv:?} says {why:?}: {msg}");
            }
            let named = argv.last().expect("an argument");
            assert!(msg.contains(named), "{argv:?} names the selection: {msg}");
            let mut with_flag = argv.to_vec();
            with_flag.push("--dangerously-allow-all");
            let (_, m) = select(&with_flag).unwrap_or_else(|e| panic!("{with_flag:?}: {e:#}"));
            assert!(m.selects_whole_packages(), "{with_flag:?}");
        }
        for argv in [
            &["//some/pkg:t"][..],
            &["test", "//some/..."],
            &["--shell=//some/pkg:t"],
            &["-e", "//some/pkg:t"],
            &["-e", "//some/... && label(test)"],
            &["-e", "//p:fast || //p:slow"],
        ] {
            select(argv).unwrap_or_else(|e| panic!("{argv:?}: {e:#}"));
        }
    }

    /// `--shell=ADDR` naming the address `--param` binds enters it bound:
    /// the shell's target and the selection stay one address.
    #[test]
    fn param_binds_the_shell_target_it_names() {
        let bound = crate::htaddr::parse_addr("//p:t@test=A").expect("addr");
        for argv in [
            &["--shell=//p:t", "--param", "test=A"][..],
            &["--shell=//p:t", "--param", "test=A", "//p:t"],
        ] {
            let (shell, m) = selection(&parse(argv), &PkgBuf::from(""))
                .unwrap_or_else(|e| panic!("{argv:?}: {e:#}"));
            assert_eq!(shell, ShellFlag::Target(bound.clone()), "{argv:?}");
            assert_eq!(m, Matcher::Addr(bound.clone()), "{argv:?}");
        }
    }

    /// A lone package matcher on `run` points at the form that runs it, flag
    /// included, rather than at a `-e` that is refused in turn.
    #[test]
    fn lone_package_matcher_hint_carries_dangerously_allow_all() {
        let err = selection(&parse(&["//some/..."]), &PkgBuf::from(""))
            .expect_err("a package is not an address");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("-e '//some/...' --dangerously-allow-all"),
            "{msg}"
        );
    }

    /// `run --help` and `-h` both name the flag and say it is dangerous, and
    /// why, on its first line, which is all `-h` shows.
    #[test]
    fn help_says_dangerously_allow_all_is_dangerous() {
        use clap::CommandFactory as _;
        for help in [
            Cli::command().render_help().to_string(),
            Cli::command().render_long_help().to_string(),
        ] {
            // Unwrapped: clap wraps the help to the terminal's width.
            let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
            let at = help
                .find("--dangerously-allow-all")
                .unwrap_or_else(|| panic!("help names the flag: {help}"));
            // The flag's own entry, not the query-language text after it.
            let line: String = help
                .get(at..)
                .expect("at a char")
                .chars()
                .take(300)
                .collect();
            for why in [
                "Dangerous, use very carefully",
                "every target",
                "probably not what was intended",
            ] {
                assert!(line.contains(why), "help says {why:?}: {line}");
            }
        }
    }

    /// The old spelling is gone, with no alias: clap refuses it as an
    /// unknown argument before anything resolves.
    #[test]
    fn allow_all_is_no_longer_accepted() {
        let err = Cli::try_parse_from(["run", "-e", "//some/...", "--allow-all"])
            .err()
            .expect("--allow-all is not a flag");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument, "{err}");
    }
}
