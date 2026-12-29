use clap::{CommandFactory, FromArgMatches, Parser};
use heph::commands;
use heph::commands::GlobalOptions;
use heph::log;
use heph::tui::session::{SessionRoot, SessionSlot};
use std::process::ExitCode;
use std::sync::Arc;
use tracing::{error, warn};

use heph::diag;
mod pprof_dump;

/// Resolution is allocator-bound: a warm 85k-target `validate` spends ~15% of
/// its on-CPU samples inside the platform allocator, spread across every worker
/// thread. mimalloc's per-thread free lists take that traffic off the shared
/// arena locks that libmalloc/glibc-malloc serialize on.
///
/// This binary only. A plugin cdylib that sets it too, as the crate builds it by
/// default, crashes on macOS:
/// `docs/CONCURRENCY_MEASUREMENTS.md`, section 3.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// SIGPIPE as the caller gave it, read before `main`: std's runtime setup
/// ignores SIGPIPE before calling `main`, so `record_inherited` alone could
/// never tell an inherited ignore (`trap '' PIPE`) from heph's own. The
/// loader runs this entry (glibc's `.init_array`, dyld's `__mod_init_func`)
/// before std's `lang_start`. It only reads the disposition and stores an
/// atomic, which is sound before std is initialized.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static NOTE_INHERITED_SIGPIPE: extern "C" fn() = {
    extern "C" fn note() {
        hcore::process::note_inherited_sigpipe();
    }
    note
};

#[derive(Parser)]
#[command(name = "heph")]
#[command(about = "The runtime for your repo", long_about = None)]
struct Cli {
    #[command(flatten)]
    global: GlobalOptions,
    #[command(subcommand)]
    command: commands::Commands,
}

fn main() -> ExitCode {
    // The builtin coreutils, dispatched first because this is the hottest entry
    // point in the binary — a recipe may invoke `cp` thousands of times in one
    // build, and every one of those is a fresh `heph` process. Nothing above it
    // may allocate a runtime, install a subscriber, or parse with clap.
    if let Some(argv) = parse_coreutils_args() {
        coreutils_main(argv);
    }

    // Hidden re-exec for the process supervisor sidecar. Must run BEFORE any
    // logging, tokio runtime, or clap parsing so the supervisor stays small
    // and predictable. Format: `heph __supervisor --ipc-fd <N>`.
    if let Some(fd) = parse_supervisor_args() {
        heph::process_supervisor::run_supervisor_main(fd);
    }

    // What the caller gave this process — signal dispositions and the
    // open-file limit — before anything below changes them (the TTOU/TTIN
    // ignore, the INT/QUIT/USR handlers, the raised limit). An entrypoint gets
    // them back (N4, R8). The self-upgrade restores them before its `execv`,
    // so the pinned binary records the caller's too.
    hcore::process::record_inherited();
    hproc::descriptors::record_inherited();

    // Once, while this process is still single-threaded, so every later fork
    // from any thread — the runner agent's, telemetry's, a build's, an
    // entrypoint's — copies a settled libSystem state (`hproc::fork_safety`;
    // a no-op on Linux). The spawns that call it themselves keep doing so for
    // the processes that never run this `main` (tests, embedders).
    hproc::fork_safety::prime();

    // The two exec-runner subcommands, dispatched here for the same reason:
    // they must not pull in logging, a runtime, clap or the TUI. Unlike
    // `__supervisor` these are a pure prefix strip — `__runner-exec`'s argv IS
    // the target's argv, so parsing it as flags would misread the target's own
    // options — and they read `args_os`, because a non-UTF-8 filename would
    // panic `args()`.
    match parse_runner_args() {
        Some(RunnerInvocation::Client { argv }) => hexecrunner::agent::client_main(argv),
        Some(RunnerInvocation::Agent { socket }) => hexecrunner::agent::agent_main(socket),
        None => {}
    }

    // The credential helper, dispatched here for the same reason as the runner
    // subcommands: its argv and its stdin belong to the *calling tool* — a container
    // tool appends `get`, git appends `get`/`store`/`erase`, and both write a request
    // on stdin — so parsing it as flags would misread somebody else's protocol.
    // It also must not pull in logging or the TUI: it is a callback running
    // inside another tool, and anything it writes to stdout is that tool's
    // document.
    if let Some(inv) = commands::auth_helper::parse(std::env::args_os()) {
        commands::auth_helper::run(inv);
    }

    // The detached telemetry flusher (`heph __telemetry-flush [--opt-out]
    // [<root>]`), spawned by a command whose spool came due, or by an
    // opted-out command with a spool left over (`--opt-out`). Dispatched here
    // for the same reason: it is a background helper with no terminal, so it
    // must not parse a command line with clap, start logging, fork the
    // supervisor or self-upgrade. It re-checks the spawning workspace's config
    // opt-out (the optional `<root>`), sends the spool and exits; opted out, it
    // deletes the spool after that one send.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == heph::telemetry::FLUSH_SUBCOMMAND)
    {
        heph::telemetry::flush_main(|root| {
            heph::engine::config_yaml::load_from_root_lenient(root)
                .map(|f| f.telemetry_enabled())
                .unwrap_or(true)
        });
    }

    // Dynamic shell completion. A no-op unless the `COMPLETE` env var is set
    // (a tab press or `heph tool completions` registration), in which case it
    // emits candidates / the registration script and exits the process. Runs
    // before the supervisor fork and logging init so a tab press never forks
    // the sidecar or writes log noise; the address completers spin up their
    // own short-lived engine on demand. The shells are clap's, with zsh's
    // registration keeping the word open after a `//pkg:` candidate.
    clap_complete::CompleteEnv::with_factory(Cli::command)
        .shells(heph::commands::tool::completions::SHELLS)
        .complete();

    // Ignore SIGTTOU/SIGTTIN so terminal-control syscalls from a background
    // process group do not stop the process. With SIGTTOU ignored, `tcsetattr`
    // and `tcsetpgrp` from the background *succeed*, so whoever changes the
    // terminal's settings checks that it is the foreground first
    // (`hproc::pty::is_foreground`). With SIGTTIN ignored, a read of the
    // terminal fails with EIO. Test subprocesses can move the foreground process
    // group off heph3 (e.g. Go test runners that grab the terminal) and exit
    // without restoring; the next TUI raw-mode toggle in
    // `crossterm::terminal::enable_raw_mode` would otherwise freeze the entire
    // process (observed as a deadlock — every thread stopped, tokio runtime
    // appears hung).
    // SAFETY: signal(2) at process startup, before any thread spawns.
    unsafe {
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
    }
    // SAFETY: signal(2) at process startup, before any thread spawns.
    unsafe {
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
    }

    // Raise the open-file limit before any build work: heph holds an flock fd
    // per in-use cached artifact, and the default macOS soft limit (256) is
    // exhausted almost immediately on a wide build.
    heph::fdlimit::raise_open_file_limit();

    // Before the logger, which `run --raw` silences. A soft parse rather than a
    // look through argv: after `--`, `--raw` is the tool's.
    let soft_match = Cli::command().try_get_matches();
    // The process's session (`heph session …`): owned here and handed to what
    // records into it — the sink (which tees log lines into it), the command
    // (which hands it to `new_engine` and `run_app` as their own argument), the
    // diag sweeper, the error renderer — then finished below with the exit
    // code. Configured once the command line is parsed.
    let session = Arc::new(SessionSlot::new());
    // `run --raw` is a tool's own invocation: its stderr carries the tool's
    // bytes and heph's failures, nothing else. It sets up no session at all —
    // no directory, no recorder, no start line, no "records no session"
    // warning. The log's quiet filter is the same flag.
    let raw = raw_requested(&soft_match);
    let sink = log::init(raw, Arc::clone(&session));
    heph::tui::panic::install();

    // Self-upgrade BEFORE matching the command. A workspace can pin a newer heph
    // that defines subcommands this binary doesn't, and `get_matches()` below
    // hard-exits on an "unrecognized subcommand" — so if the upgrade ran after
    // matching, `heph <newcmd>` would die before the upgrade that adds <newcmd>
    // ever fired. Do a *soft* parse first (tolerates an unknown command), upgrade
    // (a successful upgrade re-execs into the pin and never returns), then act
    // on the parse below in whichever binary ends up running. The upgrade also runs
    // *before* the supervisor fork so a re-exec can't orphan a sidecar.
    //
    // A missing-workspace (`NoConfig`) result is fatal only when this binary
    // positively recognizes a real, non-`version` command: `version` must work
    // outside a workspace, and an unrecognized command (the forward-compat case)
    // falls through so the real parse can emit clap's canonical diagnostic.
    // A command in `NEVER_SELF_UPGRADE_COMMANDS` skips the upgrade entirely.
    let upgrade = if never_self_upgrades(&soft_match) {
        Ok(())
    } else {
        heph::selfupdate::maybe_self_upgrade()
    };
    match upgrade {
        Ok(()) => {}
        Err(heph::selfupdate::SelfUpgradeError::NoConfig) if no_config_tolerable(&soft_match) => {}
        Err(e) => {
            error!(error = %format!("{e:#}"), "Self-upgrade failed");
            return ExitCode::FAILURE;
        }
    }

    // Real parse — by here we've either re-exec'd into the pinned version (never
    // returns) or stayed on this binary, so the soft parse above is this
    // binary's parse of the same argv: its error is the one a fresh parse would
    // raise. Hard-exits with clap's canonical diagnostic on a genuinely unknown
    // command or bad flags. Keeping the matches also lets the telemetry
    // reporter enumerate the exact args/flags set — generically, for every
    // command, with no per-command list.
    // An output flag on a command without a JSON form gets a tip naming what
    // to use instead, and a mistyped subcommand is offered the nearest name,
    // never an alias; the exit code stays clap's 2. A `--jq` filter that does
    // not compile is heph's failure, not a usage error: exit 1.
    let matches = soft_match.unwrap_or_else(|e| {
        let cmd = Cli::command();
        let e = commands::cli_typo::with_subcommand_suggestion(e, &cmd, std::env::args_os());
        let e = commands::json_contract::with_no_json_hint(e, &cmd, std::env::args_os());
        if let Some(code) = output::parse_error_exit_code(&e) {
            // Best effort, as clap's own `exit`: with stderr gone the exit
            // code is all that is left to say it.
            if let Err(print_err) = e.print() {
                drop(print_err);
            }
            std::process::exit(code);
        }
        e.exit()
    });
    let mut cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    // A build flag on a command that builds nothing is accepted for one
    // release: named in a warning, then dropped, so `-j 4 --resource cpu=8`
    // or `--pprof-cpu` does nothing there (D7).
    if let Some((command, given)) = cli.command.ignored_build_flags() {
        // Once per flag: `given` holds each flag once, however often it
        // was repeated. stderr only, so a `--json` stdout stays a document.
        for flag in given {
            warn!(
                "`{flag}` has no effect on `heph {command}` and will be refused in a future release"
            );
        }
        cli.global = GlobalOptions::unset();
    }
    // `--fields help`: the command's field table on stdout, exit 0, before
    // anything starts. clap cannot print it from the value parser (its help
    // errors are rendered with an `error:` prefix).
    if let Some(table) = output::fields_help(&matches) {
        use std::io::Write as _;
        return match std::io::stdout().write_all(table.as_bytes()) {
            // A reader that closed the pipe (`| head -1`) took what it
            // wanted: exit 0, as every other output path does.
            Ok(()) => ExitCode::SUCCESS,
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(e) => {
                error!(error = %e, "printing the field table");
                ExitCode::FAILURE
            }
        };
    }

    // Set up the supervisor sidecar that will SIGKILL every tracked child
    // process group when this binary exits — including hard-kill scenarios.
    // Only its socketpair is made here, while still single-threaded; the
    // sidecar process itself is spawned before the first child (or cdylib
    // plugin load), so a command that spawns nothing never pays for it.
    if let Err(e) = heph::process_supervisor::init() {
        error!(error = %format!("{e:#}"), "Failed to start process supervisor");
        return ExitCode::FAILURE;
    }

    // Telemetry decision is taken up front (the env kill switch, then the
    // config read only when the switch is unset), but the event is
    // recorded at exit: spooled, and handed to a detached flusher when the
    // spool is due — never waited on. On CI the runner — and its spool — is
    // ephemeral and kills detached processes, so CI sends synchronously.
    let telemetry_on =
        heph::telemetry::is_enabled(commands::bootstrap::telemetry_enabled_from_config);
    // Warm the repo fingerprint off the hot path: the git root walk runs on a
    // detached thread now so the exit-time flush only reads the cached result.
    if telemetry_on {
        heph::telemetry::prewarm();
    }
    let started_at = std::time::Instant::now();

    // Always-on hang diagnostics. An opt-in dumper is useless for the hang you
    // did not anticipate — you would have to have passed a flag on the run that
    // is already stuck. Costs one `signal(2)` at startup; the file is opened
    // lazily inside the handler.
    // Applied before any engine is constructed, since it decides whether the
    // engine resolves scratch caches at all.
    diag::install(cli.global.diag_backtrace, Arc::clone(&session));

    // `-j` / `--resource`: each engine the command builds reads them from
    // `cli.global`. Checked here too, before any work, so `-j 4 --resource
    // cpu=8` fails like a bad flag rather than after the config is loaded.
    if let Err(e) = cli.global.resource_overrides() {
        error!(error = %format!("{e:#}"), "Invalid resource flags");
        return ExitCode::FAILURE;
    }

    // When `--pprof-cpu` is set, start the sampler + `SIGUSR2` dump watcher.
    let pprof_watcher = match cli.global.pprof_cpu.clone() {
        Some(path) => match pprof_dump::start(path) {
            Ok(watcher) => Some(watcher),
            Err(e) => {
                error!(error = %format!("{e:#}"), "Failed to start CPU profiler");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    // Where this process records its session: read from the environment once,
    // here, and handed to the slot — never by the engine. Outside every cache
    // key, and the session's id and directory are never exported to the
    // environment (a target's `pass_env` would see them).
    let home = std::env::var_os("HOME");
    session.configure(
        if raw {
            Ok(None)
        } else {
            SessionRoot::from_env(
                std::env::var_os("HEPH_NO_SESSION").as_deref(),
                home.as_deref(),
            )
        },
        std::env::args_os()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
    );
    // A lock-wait notice names the holder's session even when this run records
    // none: `HEPH_NO_SESSION` turns recording off, not looking.
    session.configure_lookup(SessionRoot::for_reading(home.as_deref()));

    let exec_result = cli.command.execute(sink, &session, &cli.global);
    // `heph run --raw` of an entrypoint whose tool a signal killed: heph dies
    // of the same signal, below, once everything else on the way out ran.
    let reraise = exec_result
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<commands::run::ToolExit>())
        .and_then(|t| match t.exit {
            hcore::process::Exit::Signal(sig) if t.transparent => Some(sig),
            _ => None,
        });
    // A `u8` rather than an `ExitCode`, which cannot be read back: the session
    // records the number.
    let code: u8 = match &exec_result {
        Ok(_) => 0,
        Err(e) => exit_code_for(e, &session, commands::bootstrap::cancel_requested()),
    };
    let result = ExitCode::from(code);
    // `End` and the lock release, before anything slow on the way out
    // (telemetry, the profiler). A process killed by a signal has no code.
    session.finish(match reraise {
        Some(_) => None,
        None => Some(i32::from(code)),
    });

    // Best-effort, opt-out usage telemetry: spool this invocation's event and,
    // when due, spawn the detached flusher (CI sends inline). Opted out, record
    // nothing; a spool left from before the opt-out is sent once by a detached
    // `__telemetry-flush --opt-out` (inline on CI) and then deleted, sent or
    // not. Never changes the exit code.
    if telemetry_on {
        heph::telemetry::record_invocation(
            &matches,
            &Cli::command(),
            exec_result.as_ref().err(),
            started_at.elapsed(),
            heph::engine::get_root().ok().as_deref(),
        );
    } else {
        heph::telemetry::flush_on_opt_out();
    }

    // Flush the final (filtered) report and stop the watcher.
    if let Some(watcher) = pprof_watcher {
        watcher.shutdown();
    }

    // Die of the signal that killed the tool rather than exit 128+N: a shell
    // treats "killed by SIGINT" and "exited 130" differently.
    if let Some(sig) = reraise {
        hexecrunner::foreground::reraise(sig);
    }

    // The exit handlers run after `main`, and a plugin's may hang.
    commands::bootstrap::end_at_a_signal(code);
    result
}

/// The exit code for a failed command, rendering the error on the way. The
/// first type in the chain that claims the failure decides, in this order.
/// `cancel_requested` is [`commands::bootstrap::cancel_requested`]: the user
/// stopped the command.
fn exit_code_for(e: &anyhow::Error, session: &SessionSlot, cancel_requested: bool) -> u8 {
    // An entrypoint's program ended without success, with a code or killed
    // by a signal: 1, or 130 when heph received the stop that ended it
    // (error-reporting U15, U19). Nothing to render: the program said what it
    // had to say, and its own status is on the `✗` line, its only carrier
    // (a stable format, docs/ENTRYPOINTS.md; `--json` of an entrypoint is
    // refused). Under `--raw` the exit is the program's own: its code, or
    // (re-raised by `main`) its signal, whoever stopped it.
    if let Some(tool) = e.downcast_ref::<commands::run::ToolExit>() {
        if tool.transparent {
            return match tool.exit {
                // A wait status carries 0–255, so this never falls back.
                hcore::process::Exit::Code(code) => u8::try_from(code).unwrap_or(1),
                // Re-raised by `main` once everything else on the way out ran;
                // the code is what is left if that ever returned.
                hcore::process::Exit::Signal(sig) => u8::try_from(128 + sig).unwrap_or(1),
            };
        }
        return if cancel_requested {
            commands::run::EXIT_CANCELLED
        } else {
            1
        };
    }
    // `--jq`: a filter that failed while it ran is 1, as every failure of
    // heph's own; a cancelled one is 130. An output
    // flag a command refused after parsing (`tool build-fmt -`) is 2, as
    // clap's refusals are.
    if let Some(code) = output::exit_code(e) {
        report(e, session);
        return code;
    }
    // `heph tool codegen` findings: the report is printed, exit 1, or 130
    // when the user stopped the check (I6). Its failures are ordinary
    // errors, below: 1, or 130 for a cancel (U15).
    if e.downcast_ref::<commands::tool::codegen::CodegenExit>()
        .is_some()
    {
        return if cancel_requested {
            commands::run::EXIT_CANCELLED
        } else {
            1
        };
    }
    // `heph session attach` mirroring the session it followed: 1 or 130,
    // nothing to render (`session::exit_code`, the mapping its tests pin).
    // The command's own failures are ordinary errors, below.
    if let Some(code) = commands::session::exit_code(e) {
        return code;
    }
    // `heph log` found no log: its status line already said so.
    if e.downcast_ref::<commands::log::NoLog>().is_some() {
        return 1;
    }
    // heph's own failure after the target resolved to an entrypoint (or a
    // Ctrl-C before its tool started): its box, and 1 (or 130).
    if let Some(failed) = e.downcast_ref::<commands::run::InvokeFailed>() {
        report(&failed.error, session);
        return failed.code;
    }
    report(e, session);
    // A cancel exits 130 (error-reporting I6), in every mode, and a failure
    // the user then stopped too: the stop is read from the trigger, since the
    // failure boxes carry no trace of it. Without the trigger, the error must
    // be nothing but cancels (inside a `MultiError` or a memoizer-shared
    // error included, a `.context(CancelledError)` too): a cancel beside a
    // genuine failure is a sibling `--fail-fast` stopped, and that run
    // failed, exit 1 (RUN-24). The engine records by the same rule (U39).
    let cancelled = cancel_requested || commands::errors::is_cancelled(e);
    if cancelled {
        commands::run::EXIT_CANCELLED
    } else {
        1
    }
}

/// Render a graphical diagnostic if the error chain carries one
/// (Starlark/Go diagnostics from single-error commands). The TUI is already
/// torn down here, so plain stderr output is safe. Falls back to the one-line
/// log when nothing renderable is found.
fn report(err: &anyhow::Error, session: &SessionSlot) {
    if !heph::commands::errors::render_anyhow(err, session) {
        error!(error = %format!("{err:#}"), "Failed");
    }
}

/// The hidden exec-runner invocations.
enum RunnerInvocation {
    /// `heph __runner-exec -- <program> <args…>` — the per-target client heph
    /// forks in the target's place.
    Client { argv: Vec<std::ffi::OsString> },
    /// `heph __runner-agent --socket <path>` — the long-lived helper that lives
    /// inside a held-open environment.
    Agent { socket: std::path::PathBuf },
}

/// Detect either exec-runner subcommand.
///
/// `args_os`, not `args`: the client's argv is the target's own, and a target
/// argument that is not valid UTF-8 is legal on every supported target — a
/// `String`-based scan would panic the client before it ever reached the agent.
fn parse_runner_args() -> Option<RunnerInvocation> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next()?;
    if first == hexecrunner::agent::CLIENT_SUBCOMMAND {
        // Everything after the `--` separator is the target's, verbatim.
        let sep = args.next()?;
        if sep != "--" {
            return None;
        }
        return Some(RunnerInvocation::Client {
            argv: args.collect(),
        });
    }
    if first == hexecrunner::agent::AGENT_SUBCOMMAND {
        let flag = args.next()?;
        if flag != "--socket" {
            return None;
        }
        return Some(RunnerInvocation::Agent {
            socket: std::path::PathBuf::from(args.next()?),
        });
    }
    None
}

/// Detect the hidden `__supervisor --ipc-fd <N>` invocation without dragging
/// clap into a hot path that runs at every startup.
/// The applet argv for `heph __coreutils <applet> …`, or for a shim symlink
/// whose `argv[0]` names one — the busybox-style path that
/// [`hcoreutils::shim_dir`] materializes and the exec driver puts on `PATH`.
///
/// Returns argv with the *applet* name at index 0, which is what every
/// `uumain` expects. Reads `args_os`, because a non-UTF-8 operand (a filename)
/// would panic `args()` — and filenames are exactly what these take.
fn parse_coreutils_args() -> Option<Vec<std::ffi::OsString>> {
    coreutils_argv(std::env::args_os())
}

/// The argv split, over any iterator so it can be tested against the other
/// fast paths `main` dispatches — this one runs first, so it must decline
/// `__supervisor` and `__runner-exec` cleanly or it would eat them.
fn coreutils_argv(
    mut argv: impl Iterator<Item = std::ffi::OsString>,
) -> Option<Vec<std::ffi::OsString>> {
    let arg0 = argv.next()?;

    // Shim symlink: `<shim dir>/cp` -> this binary, invoked as `cp`.
    if let Some(base) = std::path::Path::new(&arg0)
        .file_name()
        .and_then(|s| s.to_str())
        && hcoreutils::is_applet(base)
    {
        let mut out = vec![std::ffi::OsString::from(base)];
        out.extend(argv);
        return Some(out);
    }

    // Explicit form, for a caller that has the binary but not the shim dir.
    if argv.next()? != "__coreutils" {
        return None;
    }
    let name = argv.next()?;
    let mut out = vec![name];
    out.extend(argv);
    Some(out)
}

/// Run the applet named by `argv[0]` and exit. Never returns.
///
/// An applet owns stdout/stderr and may exit on its own; that is contained
/// because this is always a dedicated process, which is also why the engine
/// must never call into `hcoreutils` in-process.
fn coreutils_main(argv: Vec<std::ffi::OsString>) -> ! {
    let name = argv
        .first()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match hcoreutils::dispatch(&name, argv) {
        Some(code) => std::process::exit(code),
        // Only reachable through the explicit `__coreutils` form; the shim path
        // already checked the name. 127 is the shell's "command not found",
        // which is what this is. `eprintln!` because no subscriber exists yet —
        // this runs before logging is initialized, by design.
        None => {
            eprintln!(
                "heph __coreutils: no builtin utility named {name:?}. \
                 `heph tool coreutils list` shows the {} that exist.",
                hcoreutils::APPLETS.len()
            );
            std::process::exit(127)
        }
    }
}

fn parse_supervisor_args() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    if args.next()? != "__supervisor" {
        return None;
    }
    let flag = args.next()?;
    if flag != "--ipc-fd" {
        return None;
    }
    args.next()?.parse::<i32>().ok()
}

/// Commands that run outside a workspace, each as its subcommand path. They
/// neither read `.hephconfig` nor touch the build graph, so a missing workspace
/// must not block them: `version` prints the build string, `gen-docs` emits the
/// CLI reference from clap, `tool config-schema` prints the config's JSON
/// Schema, `tool completions` prints a shell's registration script (sourced
/// from a shell rc, in whatever directory the shell starts in). Inside a
/// workspace the self-upgrade still runs first, which is what makes a pinned
/// workspace's schema its own version's.
const NO_CONFIG_COMMANDS: &[&[&str]] = &[
    &["version"],
    &["gen-docs"],
    &["tool", "config-schema"],
    &["tool", "completions"],
];

/// Commands that never self-upgrade, inside a workspace or out of one. They
/// answer for *this* binary, so handing over to a workspace's pin would answer
/// for another: `tool probe-native` loads a library into this binary and reports
/// what it requires, which `tools/pluginmanifest` writes into its manifest.
const NEVER_SELF_UPGRADE_COMMANDS: &[&[&str]] = &[&["tool", "probe-native"]];

/// Whether the soft pre-parse names a command in `NEVER_SELF_UPGRADE_COMMANDS`.
fn never_self_upgrades(soft_match: &Result<clap::ArgMatches, clap::Error>) -> bool {
    soft_match.as_ref().is_ok_and(|m| {
        NEVER_SELF_UPGRADE_COMMANDS
            .iter()
            .any(|path| names_command(m, path))
    })
}

fn raw_requested(soft_match: &Result<clap::ArgMatches, clap::Error>) -> bool {
    soft_match.as_ref().is_ok_and(|m| {
        m.subcommand_matches("run")
            .is_some_and(|run| run.get_flag("raw"))
    })
}

/// Whether a `NoConfig` (not-in-a-workspace) self-upgrade result may be tolerated
/// for this invocation, decided from a soft pre-parse of the CLI args.
///
/// Tolerated unless the args name a real, workspace-requiring command. The
/// commands in `NO_CONFIG_COMMANDS` run anywhere, and an *unrecognized* command
/// (the `Err` case — a workspace pin may add it) falls through to the real parse,
/// which surfaces clap's canonical error. Any other recognized command
/// legitimately needs a workspace, so its `NoConfig` stays fatal.
fn no_config_tolerable(soft_match: &Result<clap::ArgMatches, clap::Error>) -> bool {
    match soft_match {
        Ok(m) => NO_CONFIG_COMMANDS.iter().any(|path| names_command(m, path)),
        Err(_) => true,
    }
}

/// Whether `m`'s subcommands, outermost first, are exactly `path`.
fn names_command(m: &clap::ArgMatches, path: &[&str]) -> bool {
    let mut at = m;
    for name in path {
        match at.subcommand() {
            Some((got, sub)) if got == *name => at = sub,
            _ => return false,
        }
    }
    at.subcommand().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cancel exits 130 (I6): an error that is only a cancel (in the
    /// chain, every member of a `MultiError`, behind a memoizer's shared
    /// error), and any failure the user then stopped (the trigger fired). An
    /// ordinary failure exits 1, and so does one `--fail-fast` then stopped
    /// the siblings of (RUN-24): the cancels beside it are its doing, not the
    /// user's.
    #[test]
    fn exit_code_for_maps_a_cancel_to_130() {
        use heph::engine::error::CancelledError;
        let session = SessionSlot::new();
        let code = |e: anyhow::Error, stopped: bool| exit_code_for(&e, &session, stopped);

        let cancel = || anyhow::Error::new(CancelledError).context("running //p:a");
        assert_eq!(code(cancel(), false), 130, "a cancel in the chain");
        let multi = anyhow::Error::new(hcore::hmemoizer::MultiError(vec![cancel(), cancel()]));
        assert_eq!(
            code(multi, false),
            130,
            "every member of a MultiError a cancel"
        );
        let fail_fast = || {
            anyhow::Error::new(hcore::hmemoizer::MultiError(vec![
                anyhow::anyhow!("boom"),
                cancel(),
            ]))
        };
        assert_eq!(
            code(fail_fast(), false),
            1,
            "a failure, then the siblings --fail-fast stopped"
        );
        assert_eq!(
            code(fail_fast(), true),
            130,
            "a failure, the fail-fast stop, then the user's stop"
        );
        // A second holder, so the memoizer cannot hand the error back whole.
        let shared = Arc::new(cancel());
        let behind = hcore::hmemoizer::unwrap_arc_err(Arc::clone(&shared));
        assert!(
            behind.downcast_ref::<CancelledError>().is_none(),
            "the shared wrapper hides the type from a plain downcast"
        );
        assert_eq!(code(behind, false), 130, "a cancel behind SharedAnyhow");
        // A run the stop ended, its own error kept under the cancel
        // (execute's `.context(CancelledError)`).
        let stopped_run = || anyhow::anyhow!("boom").context(CancelledError);
        assert_eq!(code(stopped_run(), false), 130, "a cancel as a context");
        let stopped_runs =
            anyhow::Error::new(hcore::hmemoizer::MultiError(vec![stopped_run(), cancel()]));
        assert_eq!(
            code(stopped_runs, false),
            130,
            "every member a cancel, one of them a context"
        );

        assert_eq!(
            code(anyhow::anyhow!("boom"), true),
            130,
            "a failure, then a stop"
        );
        assert_eq!(
            code(anyhow::anyhow!("boom"), false),
            1,
            "an ordinary failure"
        );
    }

    /// `heph tool codegen` exits 1 for findings or a failure (U15), and 130
    /// for a cancel (I6): a failure that is only a cancel, or any end the
    /// user stopped, findings included.
    #[test]
    fn exit_code_for_maps_a_codegen_cancel_to_130() {
        use heph::commands::tool::codegen::CodegenExit;
        use heph::engine::error::CancelledError;
        let session = SessionSlot::new();
        let code = |e: anyhow::Error, stopped: bool| exit_code_for(&e, &session, stopped);
        let cancel = || anyhow::Error::new(CancelledError).context("running //p:a");
        let boom = || anyhow::anyhow!("boom");
        let findings = || anyhow::Error::new(CodegenExit);

        assert_eq!(code(cancel(), false), 130, "a cancel");
        assert_eq!(code(boom(), true), 130, "a failure, then a stop");
        assert_eq!(code(findings(), true), 130, "findings of a stopped check");
        assert_eq!(code(boom(), false), 1, "a failure");
        assert_eq!(code(findings(), false), 1, "findings");
    }

    /// An entrypoint's tool that failed: 1, or 130 when the user stopped it
    /// (U15, U19); under `--raw` its own code whoever stopped it (a signal
    /// death is re-raised by `main`, 128+N only if that returned).
    #[test]
    fn exit_code_for_passes_a_raw_tool_exit_through() {
        use hcore::process::Exit;
        let session = SessionSlot::new();
        let code = |exit: Exit, transparent: bool, stopped: bool| {
            let e = anyhow::Error::new(heph::commands::run::ToolExit { exit, transparent });
            exit_code_for(&e, &session, stopped)
        };
        assert_eq!(code(Exit::Code(3), false, false), 1);
        assert_eq!(code(Exit::Code(3), false, true), 130);
        assert_eq!(code(Exit::Code(3), true, false), 3);
        assert_eq!(code(Exit::Code(3), true, true), 3, "a stop changes nothing");
        assert_eq!(code(Exit::Code(255), true, false), 255);
        assert_eq!(code(Exit::Signal(libc::SIGTERM), false, false), 1);
        assert_eq!(code(Exit::Signal(libc::SIGTERM), true, true), 143);
    }

    fn soft(args: &[&str]) -> Result<clap::ArgMatches, clap::Error> {
        Cli::command().try_get_matches_from(args)
    }

    fn osv(parts: &[&str]) -> Vec<std::ffi::OsString> {
        parts.iter().map(std::ffi::OsString::from).collect()
    }

    fn split(parts: &[&str]) -> Option<Vec<String>> {
        coreutils_argv(osv(parts).into_iter())
            .map(|v| v.iter().map(|s| s.to_string_lossy().into_owned()).collect())
    }

    #[test]
    fn coreutils_dispatch_declines_the_other_fast_paths() {
        // This runs *first* in `main`, ahead of the supervisor and runner
        // branches. Eating one of their invocations would kill the sidecar with
        // a broken pipe rather than an error anyone could read.
        assert_eq!(
            split(&["/usr/local/bin/heph", "__supervisor", "--ipc-fd", "3"]),
            None
        );
        assert_eq!(
            split(&["/usr/local/bin/heph", "__runner-exec", "cc", "-c", "a.c"]),
            None
        );
        assert_eq!(split(&["/usr/local/bin/heph", "run", "//pkg:target"]), None);
        assert_eq!(split(&["/usr/local/bin/heph"]), None);
    }

    #[test]
    fn coreutils_dispatch_reads_the_explicit_form() {
        // The applet name leads the argv it is handed, which is what every
        // `uumain` expects.
        assert_eq!(
            split(&["/usr/local/bin/heph", "__coreutils", "cp", "-r", "a", "b"]),
            Some(vec!["cp".into(), "-r".into(), "a".into(), "b".into()])
        );
        // Named, but not one of ours: still parsed here, and rejected with a
        // "command not found" by the caller rather than falling into clap.
        assert_eq!(
            split(&["/usr/local/bin/heph", "__coreutils", "awk"]),
            Some(vec!["awk".to_string()])
        );
        assert_eq!(split(&["/usr/local/bin/heph", "__coreutils"]), None);
    }

    #[test]
    fn coreutils_dispatch_reads_a_shim_symlink() {
        // `<shim dir>/cp -r a b`: argv[0] is the applet, and the rest is the
        // recipe's own arguments untouched.
        assert_eq!(
            split(&["/heph-home/coreutils/v1-abc/bin/cp", "-r", "a", "b"]),
            Some(vec!["cp".into(), "-r".into(), "a".into(), "b".into()])
        );
        // A binary that merely *contains* an applet name is not one.
        assert_eq!(split(&["/usr/local/bin/cp-helper", "x"]), None);
        assert_eq!(split(&["/usr/local/bin/heph", "cp", "x"]), None);
    }

    #[test]
    fn raw_after_the_separator_is_the_tools() {
        // What follows `--` is the tool's argument: it must not quiet heph's log.
        assert!(raw_requested(&soft(&["heph", "run", "//x", "--raw"])));
        assert!(!raw_requested(&soft(&[
            "heph", "run", "//x", "--", "--raw"
        ])));
    }

    #[test]
    fn version_tolerates_missing_workspace() {
        // `heph version` must keep working outside a workspace.
        assert!(no_config_tolerable(&soft(&["heph", "version"])));
    }

    #[test]
    fn gen_docs_tolerates_missing_workspace() {
        // `heph gen-docs` only renders clap's CLI reference — no workspace needed.
        assert!(no_config_tolerable(&soft(&["heph", "gen-docs"])));
    }

    #[test]
    fn config_schema_tolerates_missing_workspace() {
        // The schema is the binary's own; an editor setup may ask for it from
        // anywhere.
        assert!(no_config_tolerable(&soft(&[
            "heph",
            "tool",
            "config-schema"
        ])));
        // Only that tool command: its siblings read the workspace.
        assert!(!no_config_tolerable(&soft(&["heph", "tool", "gc"])));
        assert!(!no_config_tolerable(&soft(&["heph", "tool"])));
    }

    #[test]
    fn completions_tolerate_missing_workspace() {
        // `source <(heph tool completions zsh)` runs from a shell rc, in
        // whatever directory the shell starts in. The script is the binary's
        // own; candidates are resolved later, per tab press.
        for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
            assert!(
                no_config_tolerable(&soft(&["heph", "tool", "completions", shell])),
                "{shell}"
            );
        }
    }

    #[test]
    fn probe_native_never_self_upgrades() {
        // Release tooling runs it outside any workspace (no `.hephconfig`),
        // and inside one it must still answer for this binary, not the pin.
        assert!(never_self_upgrades(&soft(&[
            "heph",
            "tool",
            "probe-native",
            "--options",
            r#"{"gotool":"host"}"#,
            "lib.so",
        ])));
        // Only that command: the rest keep the upgrade.
        assert!(!never_self_upgrades(&soft(&["heph", "tool", "gc"])));
        assert!(!never_self_upgrades(&soft(&["heph", "version"])));
        assert!(!never_self_upgrades(&soft(&["heph", "totally-new-cmd"])));
    }

    #[test]
    fn unknown_command_tolerates_missing_workspace() {
        // Forward-compat: a workspace pin may add this command. Upgrading is the
        // whole point, so a NoConfig here must not be fatal — the real parse
        // afterward surfaces clap's "unrecognized subcommand" diagnostic.
        assert!(no_config_tolerable(&soft(&["heph", "totally-new-cmd"])));
    }

    #[test]
    fn real_command_requires_workspace() {
        // A recognized, non-`version` command run outside a workspace is a genuine
        // error — keep NoConfig fatal so it isn't silently tolerated.
        assert!(!no_config_tolerable(&soft(&["heph", "validate"])));
    }
}
