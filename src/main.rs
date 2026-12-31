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

/// The allocator limits how fast targets resolve: with the platform allocator, a
/// warm `validate` of 85k targets spends ~15% of its on-CPU samples in it, on
/// every worker thread. libmalloc and glibc malloc serialize threads on shared
/// arena locks. mimalloc has free lists per thread, which avoid those locks.
///
/// This binary only. A plugin cdylib that also uses mimalloc, in the crate's
/// default build, crashes on macOS: `docs/CONCURRENCY_MEASUREMENTS.md`, section 3.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// SIGPIPE as the caller gave it, read before `main`. std's runtime setup
/// ignores SIGPIPE before it calls `main`, so `record_inherited` alone cannot
/// tell an inherited ignore (`trap '' PIPE`) from the one std sets. The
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
    // The builtin coreutils, dispatched first because this entry point runs most
    // often: a recipe may invoke `cp` thousands of times in one build, and each
    // of those is a new `heph` process. Nothing above it may allocate a runtime,
    // install a subscriber, or parse with clap.
    if let Some(argv) = parse_coreutils_args() {
        coreutils_main(argv);
    }

    // Hidden re-exec for the process supervisor sidecar. Must run BEFORE any
    // logging, tokio runtime, or clap parsing so the supervisor stays small
    // and predictable. Format: `heph __supervisor --ipc-fd <N>`.
    if let Some(fd) = parse_supervisor_args() {
        heph::process_supervisor::run_supervisor_main(fd);
    }

    // Record the signal dispositions and the open-file limit that the caller gave
    // this process, before anything below changes them (the TTOU/TTIN ignore, the
    // INT/QUIT/USR handlers, the raised limit). An entrypoint gets them back. The
    // self-upgrade restores them before its `execv`, so the pinned binary also
    // records the caller's.
    hcore::process::record_inherited();
    hproc::descriptors::record_inherited();

    // Once, while this process is still single-threaded. Every later fork from
    // any thread (by the runner agent, telemetry, a build or an entrypoint) then
    // copies a settled libSystem state (`hproc::fork_safety`; a no-op on Linux).
    // Some spawns also call it themselves, for processes that never run this
    // `main` (tests, embedders).
    hproc::fork_safety::prime();

    // The two exec-runner subcommands. They must not start logging, a runtime,
    // clap or the TUI. The argv of `__runner-exec` *is* the argv of the target, so
    // only the prefix is removed: parsing it as flags would misread the target's
    // own options. They read `args_os`, because a non-UTF-8 filename would panic
    // `args()`.
    match parse_runner_args() {
        Some(RunnerInvocation::Client { argv }) => hexecrunner::agent::client_main(argv),
        Some(RunnerInvocation::Agent { socket, has_plan }) => {
            hexecrunner::agent::agent_main(socket, has_plan)
        }
        None => {}
    }

    // `heph inspect network --check` inside a runner. It connects with the
    // environment it is started with, so it comes before `restore` below, and
    // stdout is its report's alone.
    if let Some(host) = commands::net_check::parse(std::env::args_os()) {
        commands::net_check::main(&host);
    }

    // The credential helper. The *calling tool* defines its argv and its stdin: a
    // container tool appends `get`, git appends `get`/`store`/`erase`, and both
    // write a request on stdin. Parsing that as flags would misread the tool's
    // protocol. It also must not start logging or the TUI, because the calling
    // tool reads its stdout as a document.
    if let Some(inv) = commands::auth_helper::parse(std::env::args_os()) {
        commands::auth_helper::run(inv);
    }

    // The detached telemetry flusher (`heph __telemetry-flush [--opt-out]
    // [<root>]`), spawned by a command whose spool is due, or by an opted-out
    // command that finds a spool (`--opt-out`). It is a background helper with no
    // terminal, so it must not parse a command line with clap, start logging,
    // fork the supervisor or self-upgrade. It checks the config opt-out of the
    // workspace that spawned it again (the optional `<root>`), sends the spool
    // and exits. When opted out, it deletes the spool after that one send.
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

    // If another heph started this one, put back the CA variables that it pointed
    // at its bundle. The code below then sees the environment from outside that
    // heph. This comes after the coreutils and the runner subcommands, because
    // those run inside a target and need the bundle.
    // SAFETY: no other thread exists. Code above that starts one never gets here.
    let inherited = unsafe { hexecrunner::machine::inherit::restore() };

    // Dynamic shell completion. It does nothing unless the `COMPLETE` env var is
    // set (a tab press or `heph tool completions` registration). When it is set,
    // it prints the candidates or the registration script and exits the process.
    // It runs before the supervisor fork and the logger, so a tab press never
    // forks the sidecar or writes a log line. The address completers start their
    // own short-lived engine when they need one. The shells are clap's, except
    // that zsh's registration adds no space after a `//pkg:` candidate.
    clap_complete::CompleteEnv::with_factory(Cli::command)
        .shells(heph::commands::tool::completions::SHELLS)
        .complete();

    // Ignore SIGTTOU/SIGTTIN so terminal-control syscalls from a background
    // process group do not stop the process. With SIGTTOU ignored, `tcsetattr`
    // and `tcsetpgrp` from the background *succeed*, so code that changes the
    // terminal's settings must first check that it is in the foreground
    // (`hproc::pty::is_foreground`). With SIGTTIN ignored, a read of the
    // terminal fails with EIO.
    //
    // A subprocess (e.g. a Go test runner that takes the terminal) can move the
    // foreground process group away from heph and exit without restoring it.
    // Without this, the next `crossterm::terminal::enable_raw_mode` of the TUI
    // stops every thread of the process, which looks like a deadlock.
    // SAFETY: signal(2) at process startup, before any thread spawns.
    unsafe {
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
    }
    // SAFETY: signal(2) at process startup, before any thread spawns.
    unsafe {
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
    }

    // Raise the open-file limit before any build work: heph holds one flock fd
    // per cached artifact in use, and a wide build soon reaches the default macOS
    // soft limit (256).
    heph::fdlimit::raise_open_file_limit();

    // Before the logger, which `run --raw` silences. A soft parse rather than a
    // search through argv: after `--`, `--raw` is an argument of the tool.
    let soft_match = Cli::command().try_get_matches();
    // The session of this process (`heph session …`). `main` owns it and gives it
    // to everything that records into it: the sink (which copies log lines into
    // it), the command (which passes it to `new_engine` and `run_app`), the diag
    // sweeper and the error renderer. It is configured once the command line is
    // parsed, and finished below with the exit code.
    let session = Arc::new(SessionSlot::new());
    // With `run --raw`, stderr carries only the bytes of the tool and the failures
    // of heph. It sets up no session at all: no directory, no recorder, no start
    // line, no "records no session" warning. The same flag makes the log quiet.
    let raw = raw_requested(&soft_match);
    let sink = log::init(raw, Arc::clone(&session));
    heph::tui::panic::install();

    // Self-upgrade BEFORE acting on the parse. A workspace can pin a newer heph
    // that has subcommands this binary does not know. If the parse error came
    // first, `heph <newcmd>` would exit before the upgrade that adds <newcmd>.
    // So the parse above is *soft* (it tolerates an unknown command), then comes
    // the upgrade, which on success re-execs into the pin and never returns. The
    // upgrade also runs *before* the supervisor fork, so a re-exec cannot orphan
    // a sidecar.
    //
    // A missing workspace (`NoConfig`) is fatal only for a command that this
    // binary knows and that needs a workspace. An unknown command continues, so
    // that the parse below prints clap's own error.
    // A command in `NEVER_SELF_UPGRADE_COMMANDS` skips the upgrade.
    let upgrade = if never_self_upgrades(&soft_match) {
        Ok(())
    } else {
        heph::selfupdate::maybe_self_upgrade(inherited.handover())
    };
    match upgrade {
        Ok(()) => {}
        Err(heph::selfupdate::SelfUpgradeError::NoConfig) if no_config_tolerable(&soft_match) => {}
        Err(e) => {
            error!(error = %format!("{e:#}"), "Self-upgrade failed");
            return ExitCode::FAILURE;
        }
    }

    // This binary is the one that runs the command, so the soft parse above is the
    // real one. An unknown command or a bad flag exits here with clap's own
    // error. The matches are kept because telemetry reads from them which args
    // and flags are set, for every command, without a list per command.
    //
    // An output flag on a command without a JSON form gets a tip that names what
    // to use instead. A mistyped subcommand gets the nearest name, never an
    // alias. The exit code stays clap's 2. A `--jq` filter that does not compile
    // is a failure of heph, not a usage error: exit 1.
    let matches = soft_match.unwrap_or_else(|e| {
        let cmd = Cli::command();
        let e = commands::cli_typo::with_subcommand_suggestion(e, &cmd, std::env::args_os());
        let e = commands::json_contract::with_no_json_hint(e, &cmd, std::env::args_os());
        if let Some(code) = output::parse_error_exit_code(&e) {
            // Best effort, as in clap's own `exit`: when stderr is closed, only
            // the exit code can report the error.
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
    // release. A warning names it, and it is dropped, so `-j 4 --resource cpu=8`
    // or `--pprof-cpu` does nothing there.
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
    cli.global.inherited = Arc::new(inherited);
    // `--fields help`: the command's field table on stdout, exit 0, before
    // anything starts. clap cannot print it from the value parser (its help
    // errors are rendered with an `error:` prefix).
    if let Some(table) = output::fields_help(&matches) {
        use std::io::Write as _;
        return match std::io::stdout().write_all(table.as_bytes()) {
            // A reader that closed the pipe (`| head -1`) has what it needs:
            // exit 0, as every other output path does.
            Ok(()) => ExitCode::SUCCESS,
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(e) => {
                error!(error = %e, "printing the field table");
                ExitCode::FAILURE
            }
        };
    }

    // Set up the supervisor sidecar, which SIGKILLs every tracked child process
    // group when this binary exits, also when it is killed. Only its socketpair is
    // made here, while the process is still single-threaded. The sidecar itself is
    // spawned before the first child (or cdylib plugin load), so a command that
    // spawns nothing does not pay for it.
    if let Err(e) = heph::process_supervisor::init() {
        error!(error = %format!("{e:#}"), "Failed to start process supervisor");
        return ExitCode::FAILURE;
    }

    // Whether telemetry is on is decided here: by the env variable that turns it
    // off, then by the config, which is read only when the variable is unset. The
    // event is recorded at exit. It goes to a spool, and when the spool is due, a
    // detached flusher sends it, which heph never waits for. A CI runner loses its
    // spool and kills detached processes, so on CI heph sends synchronously.
    let telemetry_on =
        heph::telemetry::is_enabled(commands::bootstrap::telemetry_enabled_from_config);
    // Compute the repo fingerprint early: the walk to the git root runs on a
    // detached thread, so the flush at exit only reads the cached result.
    if telemetry_on {
        heph::telemetry::prewarm();
    }
    let started_at = std::time::Instant::now();

    // Hang diagnostics are always on: nobody passes a flag to a run they do not
    // expect to hang. This costs one `signal(2)` at startup. The dump file is only
    // opened when a dump is requested.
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

    // Where this process records its session. The environment is read once, here,
    // and never by the engine. Nothing about the session is in a cache key, and its
    // id and directory are never exported to the environment, where the `pass_env`
    // of a target would see them.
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
    // A lock-wait notice names the session of the lock holder, even when this run
    // is not listed itself: `HEPH_NO_SESSION` does not stop heph from reading the
    // sessions of others.
    session.configure_lookup(SessionRoot::for_reading(home.as_deref()));

    let exec_result = cli.command.execute(sink, &session, &cli.global);
    // When a signal kills the tool of `heph run --raw`, heph dies of the same
    // signal, below, after the rest of the exit work.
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
    // Record `End` and release the lock before the slow parts of the exit
    // (telemetry, the profiler). A process killed by a signal has no code.
    session.finish(match reraise {
        Some(_) => None,
        None => Some(i32::from(code)),
    });

    // Best-effort, opt-out usage telemetry: spool the event of this invocation
    // and, when the spool is due, spawn the detached flusher (CI sends inline).
    // When opted out, record nothing. A spool from before the opt-out is sent once
    // by a detached `__telemetry-flush --opt-out` (inline on CI), then deleted even
    // if the send failed. This never changes the exit code.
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
    // The program of an entrypoint failed, with a code or killed by a signal: 1,
    // or 130 when heph received the stop that ended it. There is nothing to
    // render: the program printed its own output, and its status is on the `✗`
    // line. That line is the only place with the status, so its format is stable
    // (docs/ENTRYPOINTS.md; `--json` of an entrypoint is refused). Under `--raw`,
    // heph exits as the program did, whoever stopped it: with its code, or by its
    // signal, which `main` raises again.
    if let Some(tool) = e.downcast_ref::<commands::run::ToolExit>() {
        if tool.transparent {
            return match tool.exit {
                // A wait status carries 0–255, so this never falls back.
                hcore::process::Exit::Code(code) => u8::try_from(code).unwrap_or(1),
                // `main` raises the signal again after the rest of the exit work.
                // The code only counts if that returns.
                hcore::process::Exit::Signal(sig) => u8::try_from(128 + sig).unwrap_or(1),
            };
        }
        return if cancel_requested {
            commands::run::EXIT_CANCELLED
        } else {
            1
        };
    }
    // `--jq`: a filter that failed while it ran exits 1, like every failure of
    // heph itself, and a cancelled one exits 130. An output flag that a command
    // refused after parsing (`tool build-fmt -`) exits 2, like a flag that clap
    // refuses.
    if let Some(code) = output::exit_code(e) {
        report(e, session);
        return code;
    }
    // `heph tool codegen` has findings, and its report is already printed: exit 1,
    // or 130 when the user stopped the check. Its failures are ordinary errors,
    // below: 1, or 130 for a cancel.
    if e.downcast_ref::<commands::tool::codegen::CodegenExit>()
        .is_some()
    {
        return if cancel_requested {
            commands::run::EXIT_CANCELLED
        } else {
            1
        };
    }
    // `heph inspect network --check` printed why the check did not succeed.
    if e.downcast_ref::<commands::net_check::CheckFailed>()
        .is_some()
    {
        return if cancel_requested {
            commands::run::EXIT_CANCELLED
        } else {
            1
        };
    }
    // `heph session attach` exits like the session it followed: 1 or 130, with
    // nothing to render (the mapping is in `session::exit_code`). The command's
    // own failures are ordinary errors, below.
    if let Some(code) = commands::session::exit_code(e) {
        return code;
    }
    // `heph log` found no log: its status line already said so.
    if e.downcast_ref::<commands::log::NoLog>().is_some() {
        return 1;
    }
    // heph itself failed after the target resolved to an entrypoint, or a Ctrl-C
    // came before its tool started: render the error, and exit 1 (or 130).
    if let Some(failed) = e.downcast_ref::<commands::run::InvokeFailed>() {
        report(&failed.error, session);
        return failed.code;
    }
    report(e, session);
    // A cancel exits 130 in every mode, and so does a failure after which the user
    // stopped the command. `cancel_requested` reports that stop, because the
    // failures do not show it. Without a stop, the error must hold only cancels.
    // They can be inside a `MultiError`, inside an error that the memoizer shares,
    // or a `.context(CancelledError)`. A cancel beside a real failure is a sibling
    // that `--fail-fast` stopped: that run failed, exit 1. The engine records the
    // outcome by the same rule.
    let cancelled = cancel_requested || commands::errors::is_cancelled(e);
    if cancelled {
        commands::run::EXIT_CANCELLED
    } else {
        1
    }
}

/// Render a graphical diagnostic if the error chain has one (Starlark/Go
/// diagnostics from single-error commands), or log one line if it has none. The
/// TUI has already ended here, so plain stderr output is safe.
fn report(err: &anyhow::Error, session: &SessionSlot) {
    if !heph::commands::errors::render_anyhow(err, session) {
        error!(error = %format!("{err:#}"), "Failed");
    }
}

/// The hidden exec-runner invocations.
enum RunnerInvocation {
    /// `heph __runner-exec -- <program> <args…>`: the client that heph forks for
    /// each target, in place of the target's program.
    Client { argv: Vec<std::ffi::OsString> },
    /// `heph __runner-agent --socket <path> [--plan]`: the long-lived helper that
    /// runs inside an environment that is kept open.
    Agent {
        socket: std::path::PathBuf,
        has_plan: bool,
    },
}

/// Detect either exec-runner subcommand.
///
/// `args_os`, not `args`: the client's argv is that of the target, and a target's
/// argument need not be valid UTF-8 on any supported platform. `args` would panic
/// the client before it reaches the agent.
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
            has_plan: args
                .next()
                .is_some_and(|a| a == hexecrunner::agent::PLAN_FLAG),
        });
    }
    None
}

/// The applet argv for `heph __coreutils <applet> …`, or for a shim symlink
/// whose `argv[0]` names an applet, as in busybox. [`hcoreutils::shim_dir`]
/// creates the symlinks, and the exec driver puts them on `PATH`.
///
/// Returns argv with the *applet* name at index 0, which is what every
/// `uumain` expects. Reads `args_os`, because the operands are filenames, and
/// one that is not UTF-8 would panic `args()`.
fn parse_coreutils_args() -> Option<Vec<std::ffi::OsString>> {
    coreutils_argv(std::env::args_os())
}

/// The argv split, over any iterator so that a test can call it. It runs before
/// the other hidden subcommands that `main` dispatches, so it must return `None`
/// for `__supervisor` and `__runner-exec`.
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
/// An applet writes to stdout/stderr and may exit the process. That is safe here,
/// because this process runs only the applet. For the same reason, the engine must
/// never call `hcoreutils` in its own process.
fn coreutils_main(argv: Vec<std::ffi::OsString>) -> ! {
    let name = argv
        .first()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match hcoreutils::dispatch(&name, argv) {
        Some(code) => std::process::exit(code),
        // Only the explicit `__coreutils` form gets here: the shim path already
        // checked the name. 127 is the shell's "command not found". `eprintln!`
        // because this runs before the logger, so no subscriber exists.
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

/// Detect the hidden `__supervisor --ipc-fd <N>` invocation without clap, because
/// this runs at every startup.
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
/// must not block them: `version` prints the build string, `gen-docs` prints the
/// CLI reference from clap, `tool config-schema` prints the config's JSON
/// Schema, `tool completions` prints a shell's registration script (sourced
/// from a shell rc, in whatever directory the shell starts in). Inside a
/// workspace the self-upgrade still runs first, so a workspace that pins a
/// version gets the schema of that version.
const NO_CONFIG_COMMANDS: &[&[&str]] = &[
    &["version"],
    &["gen-docs"],
    &["tool", "config-schema"],
    &["tool", "completions"],
];

/// Commands that never self-upgrade, inside a workspace or out of one. They
/// report on *this* binary, and the version that a workspace pins is another one.
/// `tool probe-native` loads a library into this binary and reports what the
/// library requires, which its author writes into its manifest.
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

/// Whether this invocation may continue when the self-upgrade returns `NoConfig`
/// (no workspace), decided from a soft pre-parse of the CLI args.
///
/// The commands in `NO_CONFIG_COMMANDS` run anywhere. An *unknown* command (the
/// `Err` case) also continues, so that `main` prints clap's own error. Every
/// other command needs a workspace, so its `NoConfig` is fatal.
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

    /// An error that is only a cancel exits 130: in the chain, as every member of a
    /// `MultiError`, or behind an error that the memoizer shares. So does any
    /// failure after which the user stopped the command. An ordinary failure
    /// exits 1, also when `--fail-fast` then stopped its siblings: the user did
    /// not cause the cancels beside it.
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
        // A second reference, so `unwrap_arc_err` cannot return the error itself.
        let shared = Arc::new(cancel());
        let behind = hcore::hmemoizer::unwrap_arc_err(Arc::clone(&shared));
        assert!(
            behind.downcast_ref::<CancelledError>().is_none(),
            "the shared wrapper hides the type from a plain downcast"
        );
        assert_eq!(code(behind, false), 130, "a cancel behind SharedAnyhow");
        // A run that the stop ended keeps its own error under the cancel:
        // `execute` adds `.context(CancelledError)`.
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

    /// `heph tool codegen` exits 1 for findings or a failure. It exits 130 for a
    /// failure that is only a cancel, and whenever the user stopped it, also with
    /// findings.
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

    /// When the tool of an entrypoint fails, heph exits 1, or 130 when the user
    /// stopped it. Under `--raw` it exits with the code of the tool, whoever
    /// stopped it. When a signal killed the tool, `main` raises that signal again,
    /// and 128+N only counts if that returns.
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
        // This runs *first* in `main`, before the supervisor and runner
        // branches. If it took one of their invocations, the sidecar would die
        // with a broken pipe and no readable error.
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
        // The applet name comes first in the argv, which is what every `uumain`
        // expects.
        assert_eq!(
            split(&["/usr/local/bin/heph", "__coreutils", "cp", "-r", "a", "b"]),
            Some(vec!["cp".into(), "-r".into(), "a".into(), "b".into()])
        );
        // An applet that heph does not have is still parsed here, so the caller
        // rejects it with "command not found" and clap never sees it.
        assert_eq!(
            split(&["/usr/local/bin/heph", "__coreutils", "awk"]),
            Some(vec!["awk".to_string()])
        );
        assert_eq!(split(&["/usr/local/bin/heph", "__coreutils"]), None);
    }

    #[test]
    fn coreutils_dispatch_reads_a_shim_symlink() {
        // `<shim dir>/cp -r a b`: argv[0] is the applet, and the rest is the
        // recipe's own arguments, unchanged.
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
        // What follows `--` is an argument of the tool, so it must not make the log
        // of heph quiet.
        assert!(raw_requested(&soft(&["heph", "run", "//x", "--raw"])));
        assert!(!raw_requested(&soft(&[
            "heph", "run", "//x", "--", "--raw"
        ])));
    }

    #[test]
    fn version_tolerates_missing_workspace() {
        assert!(no_config_tolerable(&soft(&["heph", "version"])));
    }

    #[test]
    fn gen_docs_tolerates_missing_workspace() {
        // `heph gen-docs` only renders clap's CLI reference.
        assert!(no_config_tolerable(&soft(&["heph", "gen-docs"])));
    }

    #[test]
    fn config_schema_tolerates_missing_workspace() {
        // The schema comes from the binary, and an editor setup may ask for it
        // from any directory.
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
        // whatever directory the shell starts in. The script comes from the
        // binary, and candidates are resolved later, at each tab press.
        for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
            assert!(
                no_config_tolerable(&soft(&["heph", "tool", "completions", shell])),
                "{shell}"
            );
        }
    }

    #[test]
    fn probe_native_never_self_upgrades() {
        // `heph-bench` runs it outside any workspace (no `.hephconfig`). Inside
        // one, it must report on this binary, not on the version pinned there.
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
        // A newer heph may have this command. `NoConfig` must not be fatal here, so
        // that the user gets clap's "unrecognized subcommand" error.
        assert!(no_config_tolerable(&soft(&["heph", "totally-new-cmd"])));
    }

    #[test]
    fn real_command_requires_workspace() {
        assert!(!no_config_tolerable(&soft(&["heph", "validate"])));
    }
}
