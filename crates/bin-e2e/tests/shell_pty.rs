//! `heph run --shell`, driven through a real PTY, with live keystrokes.
//!
//! `tui_pty.rs` proves that the progress TUI renders and restores the
//! terminal. It never types anything back in. Shell mode is a different code
//! path: it puts the child on its own PTY and relays bytes in both directions
//! at once, for the whole run. So it needs a harness that can hold a session
//! open, send keystrokes during the run, and read the reply before it decides
//! what to send next.
//!
//! These tests cover what only a real terminal can show: `--shell` stays
//! interactive and exits promptly, end to end.
//!
//! They do not cover the bounded drain channel of `proc_exec` or `pump_stdin`,
//! which serve a child without a PTY. In shell mode, stdin and stdout both run
//! over `pty::AsyncPty`, a true tokio `AsyncRead`/`AsyncWrite`, and not over
//! the pipe backend that uses `block_in_place`. The test for that path is
//! `test_run_slow_sink_does_not_deadlock_with_concurrent_stdin` in
//! `crates/plugin-exec/src/pluginexec/mod.rs`.
//! See https://github.com/hephbuild/heph/pull/245.

mod common;

use common::Dist;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Long, because a test starts a release binary and an interactive bash child
/// on a shared CI runner.
const DEADLINE: Duration = Duration::from_secs(60);

/// How often `wait_for` re-checks the accumulated output.
const POLL: Duration = Duration::from_millis(20);

/// The prompt [`ShellSession::ready`] installs, as `wait_for` looks for it.
const PROMPT: &str = "shellpty#";

/// The line that installs [`PROMPT`]. The typed line does not contain the prompt
/// itself: bash removes the `''`, the terminal's echo keeps it.
/// [`ShellSession::ready`] says why that is necessary.
const SET_PROMPT: &str = "PS1='shell''pty# '";

/// One poll's outcome in [`scan_once`].
#[derive(Debug, PartialEq, Eq)]
enum Scan {
    /// `needle` ends at this absolute offset; the cursor moves here.
    Found { end: usize },
    /// Not present yet. The next poll may start here, because everything before
    /// it has been searched.
    Resume { from: usize },
}

/// Search `buf[scan_from..]` for `needle`, and say where the next poll should
/// start.
///
/// It is separate from `wait_for` so that a test needs no pty, no child process
/// and no 900 KiB transfer.
///
/// On a miss, the next scan starts at the end of what was just searched, minus
/// `needle.len() - 1`, so a needle split across two polls is still found. To
/// search from `scan_from` on every poll would make the work O(bytes x polls)
/// with the capture lock held. The pty relay thread could then not append, and
/// the output that the test waits for would stall.
fn scan_once(buf: &[u8], needle: &[u8], scan_from: usize) -> Scan {
    let hay = buf.get(scan_from..).unwrap_or(&[]);
    if let Some(pos) = hay.windows(needle.len()).position(|w| w == needle) {
        return Scan::Found {
            end: scan_from + pos + needle.len(),
        };
    }
    Scan::Resume {
        from: buf
            .len()
            .saturating_sub(needle.len().saturating_sub(1))
            .max(scan_from),
    }
}

#[cfg(test)]
mod scan_tests {
    use super::{Scan, scan_once};

    /// The second poll finds a needle that is split across two polls.
    ///
    /// Without the `needle.len() - 1` rewind, `Resume { from }` would be past the
    /// first byte of the needle. The test would then wait until its deadline with
    /// the needle in the buffer.
    #[test]
    fn a_needle_split_across_two_polls_is_found() {
        let needle = b"done";
        let first = b"...do";
        let Scan::Resume { from } = scan_once(first, needle, 0) else {
            panic!("must not match on a partial needle");
        };
        let mut whole = first.to_vec();
        whole.extend_from_slice(b"ne...");
        assert_eq!(
            scan_once(&whole, needle, from),
            Scan::Found { end: 7 },
            "the second poll must find a needle that straddles the boundary"
        );
    }

    /// A miss advances the resume point, so the next poll reads only the overlap
    /// again and not the whole tail. Otherwise the work is O(bytes x polls). The
    /// test asserts an offset, because nothing else shows this.
    #[test]
    fn a_miss_does_not_rescan_from_the_start() {
        let needle = b"done";
        let buf = vec![b'x'; 100_000];
        let Scan::Resume { from } = scan_once(&buf, needle, 0) else {
            panic!("no match expected");
        };
        assert_eq!(
            from,
            buf.len() - (needle.len() - 1),
            "a miss must leave only the straddle overlap to re-read"
        );
    }

    /// The resume point never goes back before the start of this `wait_for` call.
    /// So a needle that an earlier call consumed cannot satisfy a later one,
    /// which is what `cursor` is for.
    #[test]
    fn the_resume_point_never_rewinds_behind_the_cursor() {
        let needle = b"shellpty#";
        let buf = b"shellpty# ".to_vec();
        let Scan::Resume { from } = scan_once(&buf, needle, 10) else {
            panic!("must not re-match output before the cursor");
        };
        assert!(from >= 10, "resumed at {from}, behind the cursor at 10");
    }
}

/// An `echo` command and the marker it prints, built so that the marker does
/// **not** appear in the command line itself. Returns `(command, marker)`.
///
/// A PTY echoes what the test types. `wait_for` searches only the bytes after
/// its cursor, so earlier output cannot match. But the echo of the next line
/// arrives after the cursor and matches like real output. So
/// `send_str("echo done\n")` followed by `wait_for("done")` returns on the echo,
/// before bash has run anything.
///
/// Such an early return also makes a test flaky. The whole runtime of the
/// command then counts against the next wait, for example a prompt wait whose
/// 10s limit is too short for 900 KiB of output on a loaded runner.
///
/// bash removes the empty quotes, so the command prints `head + tail` whole. The
/// echoed line has `''` in the middle and cannot satisfy `wait_for(marker)`.
fn echo_marker(head: &str, tail: &str) -> (String, String) {
    (format!("echo {head}''{tail}"), format!("{head}{tail}"))
}

struct ShellSession {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    captured: Arc<Mutex<Vec<u8>>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    /// The byte offset in `captured` where the last successful `wait_for`
    /// match ended. `wait_for` says why this exists.
    cursor: usize,
}

impl ShellSession {
    /// Spawn `heph run --shell <target>` (or any other args) under a new PTY.
    ///
    /// A background thread copies the child's output into a shared buffer. It
    /// also answers cursor-position queries as a real terminal does: the inline
    /// TUI viewport blocks on one during its setup, before shell mode starts.
    fn spawn(dist: &Dist, cwd: &std::path::Path, args: &[&str]) -> Self {
        let home = tempfile::tempdir().expect("home tempdir");
        Self::spawn_with(dist, cwd, args, home.path(), None)
    }

    /// [`Self::spawn`] with extra variables set on heph's environment.
    fn spawn_env(
        dist: &Dist,
        cwd: &std::path::Path,
        args: &[&str],
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        let home = tempfile::tempdir().expect("home tempdir");
        Self::spawn_inner(dist, cwd, args, home.path(), None, env)
    }

    /// [`Self::spawn`] with the caller's `HOME` and `PROMPT_COMMAND` chosen.
    /// `None` removes `PROMPT_COMMAND`, so the test host's own cannot get in.
    fn spawn_with(
        dist: &Dist,
        cwd: &std::path::Path,
        args: &[&str],
        home: &std::path::Path,
        prompt_command: Option<&str>,
    ) -> Self {
        Self::spawn_inner(dist, cwd, args, home, prompt_command, &[])
    }

    fn spawn_inner(
        dist: &Dist,
        cwd: &std::path::Path,
        args: &[&str],
        home: &std::path::Path,
        prompt_command: Option<&str>,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        const ROWS: u16 = 40;
        const COLS: u16 = 140;

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open pty");

        let mut cmd = CommandBuilder::new(dist.heph());
        for arg in args {
            cmd.arg(arg);
        }
        cmd.cwd(cwd);
        common::clear_pty_network_env(&mut cmd);
        cmd.env("HOME", home);
        match prompt_command {
            Some(value) => cmd.env("PROMPT_COMMAND", value),
            None => cmd.env_remove("PROMPT_COMMAND"),
        }
        cmd.env("HEPH_CWD", cwd);
        cmd.env("HEPH_NO_SELF_UPDATE", "1");
        cmd.env("HEPH_DISABLE_TELEMETRY", "1");
        cmd.env("RUST_BACKTRACE", "1");
        cmd.env("TERM", "xterm-256color");
        for (k, v) in env {
            cmd.env(k, v);
        }

        let child = pair.slave.spawn_command(cmd).expect("spawn under pty");
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
        let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(
            pair.master.take_writer().expect("take pty writer"),
        ));
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&captured);
        let dsr_writer = Arc::clone(&writer);
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut tail = Vec::<u8>::new();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let Some(chunk) = buf.get(..n) else { break };
                        tail.extend_from_slice(chunk);
                        for _ in 0..common::take_dsr_queries(&mut tail) {
                            let mut w = dsr_writer.lock().expect("writer lock");
                            if w.write_all(common::DSR_REPLY).is_err() || w.flush().is_err() {
                                break;
                            }
                        }
                        sink.lock().expect("capture lock").extend_from_slice(chunk);
                    }
                }
            }
        });

        Self {
            writer,
            captured,
            child,
            master: pair.master,
            cursor: 0,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let mut w = self.writer.lock().expect("writer lock");
        w.write_all(bytes).expect("write to pty");
        w.flush().expect("flush pty");
    }

    fn send_str(&mut self, s: &str) {
        self.send(s.as_bytes());
    }

    /// Resize the caller's window, as dragging a terminal's edge does.
    fn resize(&self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize the pty");
    }

    fn output_snapshot(&self) -> Vec<u8> {
        self.captured.lock().expect("capture lock").clone()
    }

    fn output_lossy(&self) -> String {
        String::from_utf8_lossy(&self.output_snapshot()).into_owned()
    }

    /// Block until `needle` shows up in output captured *since the last
    /// successful `wait_for`*, or panic with everything captured so far.
    ///
    /// It searches only the bytes after a cursor, so each call needs a new
    /// occurrence of `needle`. `captured` only grows. A search of all of it
    /// would match the first `shellpty#` prompt for every later
    /// `wait_for(PROMPT, ..)`, and the test would continue before bash is back
    /// at a prompt.
    ///
    /// The cursor does **not** protect against the terminal's echo of the next
    /// line that the test sends. That echo arrives after the cursor and matches
    /// like real output. Build such markers with [`echo_marker`], which keeps
    /// the marker out of the command line.
    fn wait_for(&mut self, needle: &str, timeout: Duration) {
        assert!(
            self.try_wait_for(needle, timeout),
            "never saw {needle:?} within {timeout:?}\n--- captured ---\n{}",
            self.output_lossy(),
        );
    }

    /// [`Self::wait_for`], reporting a timeout instead of panicking.
    fn try_wait_for(&mut self, needle: &str, timeout: Duration) -> bool {
        let started = Instant::now();
        let needle = needle.as_bytes();
        if needle.is_empty() {
            return true;
        }
        // Where the next poll starts to search. `cursor` moves only on a match;
        // this moves on every poll, past what does not contain the needle.
        //
        // The search holds the capture lock, and the relay thread cannot append
        // during it. So a poll must neither search the same bytes again nor
        // clone the buffer first. With 900 KiB of output and 50 polls a second,
        // either one handles ~45 MB/s under the lock. The pty then fills, the
        // child stalls, and the test can miss its 60s limit.
        let mut scan_from = self.cursor;
        loop {
            {
                let buf = self.captured.lock().expect("capture lock");
                match scan_once(&buf, needle, scan_from) {
                    Scan::Found { end } => {
                        self.cursor = end;
                        return true;
                    }
                    Scan::Resume { from } => scan_from = from,
                }
            }
            if started.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Ctrl-C [`FOLLOWING_TOOL`] until its shell shows a fresh prompt.
    ///
    /// One Ctrl-C is not enough: a bash in a `sleep` loop with an `INT` trap
    /// sometimes continues the loop, with `^C` the last thing on the terminal.
    /// That is bash, not heph. On a bare PTY without heph, with the Ctrl-C at a
    /// random time in one `sleep`, bash lost 19 of 800. With this resend, 1000 of
    /// 1000 runs pass.
    ///
    /// A heph that drops every Ctrl-C still fails here.
    /// `default_run_ctrl_c_reaches_the_tool` in `entrypoint_pty.rs` checks that a
    /// single Ctrl-C arrives.
    fn interrupt_to_prompt(&mut self) {
        let started = Instant::now();
        loop {
            self.send(b"\x03");
            if self.try_wait_for(PROMPT, Duration::from_secs(2)) {
                return;
            }
            assert!(
                started.elapsed() < DEADLINE,
                "no {PROMPT:?} after repeated Ctrl-C within {DEADLINE:?}\n--- captured ---\n{}",
                self.output_lossy(),
            );
        }
    }

    /// Wait for the child to exit, returning (exited, elapsed, success).
    fn wait_exit(&mut self, timeout: Duration) -> (bool, Duration, bool) {
        let started = Instant::now();
        loop {
            match self.child.try_wait().expect("wait on pty child") {
                Some(status) => return (true, started.elapsed(), status.success()),
                None => {
                    if started.elapsed() > timeout {
                        return (false, started.elapsed(), false);
                    }
                    std::thread::sleep(POLL);
                }
            }
        }
    }

    /// Wait for the banner of `init.sh`, replace its fixed `PS1='$ '` with a
    /// unique marker, and return once bash has **shown** that prompt. With the
    /// marker, a later `wait_for` cannot match command output that contains
    /// "$ ".
    ///
    /// `init.sh` prints the banner before bash's readline has prepared the
    /// terminal. So the `PS1` line usually arrives while the session's pty is
    /// still in canonical mode, and the kernel echoes it. That echo must not end
    /// this wait, so [`SET_PROMPT`] does not contain [`PROMPT`]. Otherwise the
    /// caller's next keystroke can reach bash before readline reads.
    ///
    /// For a Ctrl-D on Linux, that hangs the session. The line discipline stores
    /// a canonical-mode EOF as a NUL. When readline then switches the terminal to
    /// non-canonical mode, it reads `\0` (`set-mark`, silent) and not `\x04`.
    /// bash stays at its prompt, and heph never exits. This makes
    /// `ctrl_d_ends_the_session_like_exit` fail in ~1% of runs. macOS keeps the
    /// `\x04`.
    ///
    /// The prompt itself is safe to wait for. Readline prepares the terminal
    /// (non-canonical mode, and bracketed paste with `\x1b[?2004h`) *before* it
    /// draws the prompt.
    fn ready(&mut self) {
        self.wait_for("Shell mode, to exit", DEADLINE);
        self.send_str(&format!("{SET_PROMPT}\n"));
        self.wait_for(PROMPT, Duration::from_secs(10));
    }
}

/// Typed input reaches the child and its response comes back, over several
/// exchanges and not only the first. Then `exit` must end the session promptly.
#[test]
fn shell_echoes_typed_input_and_exits_promptly() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"sh\", driver = \"bash\", run = \"true\", cache = False)\n",
    )
    .expect("write BUILD");

    let mut session = ShellSession::spawn(&dist, ws.root(), &["run", "--shell", "//pkg:sh"]);
    session.ready();

    for i in 0..3 {
        // Split, so that the PTY's echo of this line cannot match the marker.
        // Otherwise the test would not see the child's response. See
        // `echo_marker`.
        let (cmd, marker) = echo_marker("marco-", &format!("{i}-polo"));
        session.send_str(&format!("{cmd}\n"));
        session.wait_for(&marker, Duration::from_secs(10));
        session.wait_for(PROMPT, Duration::from_secs(10));
    }

    let before_exit = Instant::now();
    session.send_str("exit\n");
    let (exited, elapsed, success) = session.wait_exit(DEADLINE);
    assert!(
        exited,
        "heph did not exit after `exit`\n{}",
        session.output_lossy()
    );
    assert!(
        success,
        "shell session exited non-zero\n{}",
        session.output_lossy()
    );
    assert!(
        // Long, because teardown (pty relay thread, child reaping, sandbox
        // cleanup) takes longer on a loaded CI runner. This limit finds a very
        // slow exit; it does not measure speed. A real hang fails above, where
        // `wait_exit` returns `exited: false` after the 60s `DEADLINE`.
        elapsed < Duration::from_secs(15),
        "exit took {elapsed:?} after `exit` was typed at {before_exit:?} ago — should be prompt",
    );
}

/// Ctrl-D at the prompt must end the session as cleanly as typing `exit`.
///
/// Ctrl-D is a byte, not a signal. Shell mode puts the outer terminal in raw mode
/// for the pty relay, so the `0x04` goes to the inner pty. There it means EOF for
/// bash, which exits, and heph exits with it. This needs a real terminal: without
/// one, `heph` never enters shell mode.
///
/// `shell_echoes_typed_input_and_exits_promptly` types the word `exit`, which is
/// an ordinary line of input. It stays green when only Ctrl-D breaks, for example
/// when the relay drops `0x04`, or when the outer tty is not in raw mode and
/// consumes it.
#[test]
fn ctrl_d_ends_the_session_like_exit() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"sh\", driver = \"bash\", run = \"true\", cache = False)\n",
    )
    .expect("write BUILD");

    let mut session = ShellSession::spawn(&dist, ws.root(), &["run", "--shell", "//pkg:sh"]);
    session.ready();

    // EOT. At a prompt with no partial line, bash reads it as end of input and
    // exits.
    session.send(&[0x04]);

    let (exited, elapsed, success) = session.wait_exit(DEADLINE);
    assert!(
        exited,
        "heph did not exit after ctrl-d\n{}",
        session.output_lossy()
    );
    assert!(
        success,
        "a session ended by ctrl-d must exit zero, like `exit` does\n{}",
        session.output_lossy()
    );
    // The same limit, for the same reason, as in the `exit` test above.
    assert!(
        elapsed < Duration::from_secs(15),
        "exit took {elapsed:?} after ctrl-d — should be prompt\n{}",
        session.output_lossy()
    );
}

/// Ctrl-C in an interactive shell must interrupt the foreground child, not the
/// `heph` process or the session, and bring back the bash prompt. A command typed
/// afterwards must still work, and `exit` must still be prompt.
#[test]
fn ctrl_c_interrupts_foreground_child_not_the_session() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"sh\", driver = \"bash\", run = \"true\", cache = False)\n",
    )
    .expect("write BUILD");

    let mut session = ShellSession::spawn(&dist, ws.root(), &["run", "--shell", "//pkg:sh"]);
    session.ready();

    // A long foreground sleep. If Ctrl-C does not reach the child, the prompt
    // takes the full 30s to come back.
    //
    // Do not use `sleep 30; echo done` and assert that `done` never appears.
    // After a Ctrl-C kills the `sleep`, bash 5.x drops the rest of the list, but
    // Apple's `/bin/bash` 3.2.57 runs it, also on a bare PTY without heph. heph
    // starts the `bash` on its own PATH, so either one can run here. How fast
    // the prompt comes back proves the interrupt on both.
    session.send_str("sleep 30\n");
    // Wait for the echo of the command first. A Ctrl-C sent at once would race
    // with bash's read of the line.
    session.wait_for("sleep 30", Duration::from_secs(10));
    // Give bash time to start `sleep` as the foreground child. Nothing on the
    // terminal shows that it runs, because `sleep` prints nothing.
    std::thread::sleep(Duration::from_millis(500));

    let interrupted_at = Instant::now();
    session.send(b"\x03"); // Ctrl-C

    // Back at the prompt well under the sleep's duration.
    session.wait_for(PROMPT, Duration::from_secs(10));
    let recovered = interrupted_at.elapsed();
    assert!(
        recovered < Duration::from_secs(10),
        "took {recovered:?} to get back to a prompt after Ctrl-C — the child was not interrupted\n{}",
        session.output_lossy(),
    );

    // The session must still work after the interrupt. The marker is split,
    // because a match on the echo would not prove that bash ran a command.
    let (alive_cmd, alive_marker) = echo_marker("still-", "alive");
    session.send_str(&format!("{alive_cmd}\n"));
    session.wait_for(&alive_marker, Duration::from_secs(10));

    let before_exit = Instant::now();
    session.send_str("exit\n");
    let (exited, elapsed, success) = session.wait_exit(DEADLINE);
    assert!(
        exited,
        "heph did not exit after `exit`\n{}",
        session.output_lossy()
    );
    assert!(
        success,
        "shell session exited non-zero\n{}",
        session.output_lossy()
    );
    assert!(
        // Long, because teardown (pty relay thread, child reaping, sandbox
        // cleanup) takes longer on a loaded CI runner. This limit finds a very
        // slow exit; it does not measure speed. A real hang fails above, where
        // `wait_exit` returns `exited: false` after the 60s `DEADLINE`.
        elapsed < Duration::from_secs(15),
        "exit took {elapsed:?} after `exit` was typed {before_exit:?} ago — should be prompt",
    );
}

/// `exit` ends the session quickly after two kinds of heavy output: many writes
/// to stderr with none to stdout, and 900 KB in one command. No drain and no wait
/// for a child may continue once the foreground command has finished.
#[test]
fn exit_is_prompt_after_chatty_and_large_output() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"sh\", driver = \"bash\", run = \"true\", cache = False)\n",
    )
    .expect("write BUILD");

    let mut session = ShellSession::spawn(&dist, ws.root(), &["run", "--shell", "//pkg:sh"]);
    session.ready();

    // Many writes to stderr, none to stdout. A reader that drains each stream
    // separately can starve on this. See
    // https://github.com/hephbuild/heph/pull/245.
    //
    // The two waits only synchronize. The test's claim is how fast `exit`
    // returns, and `wait_exit` below measures that. So they get the long
    // `DEADLINE`: a shorter limit would be flaky on a loaded runner, and a real
    // hang still fails the test.
    let (batch_cmd, batch_marker) = echo_marker("stderr-batch", "-done");
    session.send_str(&format!(
        "for i in $(seq 1 200); do echo err-$i >&2; done; {batch_cmd}\n"
    ));
    session.wait_for(&batch_marker, DEADLINE);
    session.wait_for(PROMPT, DEADLINE);

    // More than the 512 KiB drain bound plus the 64 KiB pipe.
    let (large_cmd, large_marker) = echo_marker("large-output", "-done");
    // `fold` splits the output into lines. The test needs the volume, not one
    // long line. A pty's line discipline is so slow with a single line of this
    // length that the transfer does not finish in 60s.
    session.send_str(&format!(
        "head -c 900000 /dev/zero | tr '\\0' 'x' | fold -w 256; {large_cmd}\n"
    ));
    session.wait_for(&large_marker, DEADLINE);
    session.wait_for(PROMPT, DEADLINE);

    let before_exit = Instant::now();
    session.send_str("exit\n");
    let (exited, elapsed, success) = session.wait_exit(DEADLINE);
    assert!(
        exited,
        "heph did not exit after `exit`\n{}",
        session.output_lossy()
    );
    assert!(
        success,
        "shell session exited non-zero\n{}",
        session.output_lossy()
    );
    assert!(
        // Long, because teardown (pty relay thread, child reaping, sandbox
        // cleanup) takes longer on a loaded CI runner. This limit finds a very
        // slow exit; it does not measure speed. A real hang fails above, where
        // `wait_exit` returns `exited: false` after the 60s `DEADLINE`.
        elapsed < Duration::from_secs(15),
        "exit took {elapsed:?} after `exit` was typed {before_exit:?} ago — should be prompt",
    );
}

/// Both halves of [`echo_marker`]'s contract: the command does not contain the
/// marker, and bash prints the marker whole.
///
/// The second half runs a real `bash`, because the helper depends on the shell
/// removing `''`, and the sessions can run on Apple's bash 3.2.57. This test
/// starts no heph binary. It is in this crate because it checks a helper that the
/// other tests here depend on.
#[test]
fn echo_marker_prints_the_marker_without_typing_it() {
    let (cmd, marker) = echo_marker("stderr-batch", "-done");
    assert_eq!(marker, "stderr-batch-done");
    assert!(
        !cmd.contains(&marker),
        "command {cmd:?} contains the marker it prints, so the terminal's echo \
         of it would satisfy wait_for({marker:?}) before the command had run"
    );

    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(&cmd)
        .output()
        .expect("run bash");
    assert!(out.status.success(), "bash rejected {cmd:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        marker,
        "bash must still print the marker whole"
    );
}

/// The invocation sandboxes of `//pkg:tool` under the workspace's home. A running
/// `--shell` session has one, which holds its `init.sh`.
fn entrypoint_shell_dirs(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(root.join(".heph/sandbox/pkg/__invoke/tool"))
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// `heph run --shell` on an entrypoint opens an interactive bash in the program's
/// environment.
///
/// - Its `run` helper executes the program's argv plus the caller's args, with
///   `a b` and the empty string intact. Args given to `run` replace the caller's.
/// - Ctrl-C at the prompt goes to the shell, not to heph.
/// - A non-zero exit of the shell is the tool's failure: heph exits 1 and names
///   the status.
/// - Afterwards the terminal is as it was, and the init file is gone.
#[test]
fn entrypoint_shell_pty() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"tool\", driver = \"exec\", entrypoint = True, args = True,\n\
         run = [\"/bin/sh\", \"-c\", \"printf '<%s>' \\\"$@\\\"; echo\", \"tool\"])\n",
    )
    .expect("write BUILD");

    let mut session = ShellSession::spawn(
        &dist,
        ws.root(),
        &["run", "--shell", "//pkg:tool", "--", "a b", ""],
    );
    session.ready();
    assert_eq!(
        entrypoint_shell_dirs(ws.root()).len(),
        1,
        "the init file lives in the invocation's sandbox while the shell runs"
    );

    // `run` with no args: the program's argv plus the caller's.
    session.send_str("run\n");
    session.wait_for("<a b><>", Duration::from_secs(10));
    session.wait_for(PROMPT, Duration::from_secs(10));

    // `run override`: its own args replace the caller's. The line ends right
    // after them.
    session.send_str("run override\n");
    session.wait_for("<override>\r\n", Duration::from_secs(10));
    session.wait_for(PROMPT, Duration::from_secs(10));

    // `show` prints what `run` would execute, with the args shell-quoted. The
    // typed `'q r'` differs from the printed `q\ r`, so the echo cannot match.
    session.send_str("show 'q r'\n");
    session.wait_for(r"q\ r", Duration::from_secs(10));
    session.wait_for(PROMPT, Duration::from_secs(10));

    // Ctrl-C at the prompt reaches the shell, not heph.
    session.send(b"\x03");
    session.wait_for(PROMPT, Duration::from_secs(10));
    let (alive_cmd, alive_marker) = echo_marker("still-", "here");
    session.send_str(&format!("{alive_cmd}\n"));
    session.wait_for(&alive_marker, Duration::from_secs(10));
    session.wait_for(PROMPT, Duration::from_secs(10));

    session.send_str("exit 3\n");
    let started = Instant::now();
    let code = loop {
        match session.child.try_wait().expect("wait on pty child") {
            Some(status) => break status.exit_code(),
            None => {
                assert!(
                    started.elapsed() < DEADLINE,
                    "heph did not exit after `exit 3`\n{}",
                    session.output_lossy()
                );
                std::thread::sleep(POLL);
            }
        }
    };
    // The shell's exit 3 counts as the tool's: heph exits 1 and names the 3.
    assert_eq!(
        code,
        1,
        "the shell's exit 3 is a failure\n{}",
        session.output_lossy()
    );
    assert!(
        session
            .output_lossy()
            .contains("✗ //pkg:tool · exit status: 3"),
        "the shell's status is named\n{}",
        session.output_lossy()
    );

    let mut screen = common::pty::parser(40, 140);
    screen.process(&session.output_snapshot());
    assert!(
        !screen.screen().alternate_screen(),
        "left the alternate screen on"
    );
    assert!(!screen.screen().hide_cursor(), "left the cursor hidden");
    assert!(
        entrypoint_shell_dirs(ws.root()).is_empty(),
        "the invocation's sandbox (and its init file) outlived the shell"
    );
}

/// An entrypoint and a build target that passes `PROMPT_COMMAND` through.
const PROMPT_COMMAND_BUILD: &str = "target(name = \"tool\", driver = \"exec\", entrypoint = True, \
     args = True, run = [\"/bin/sh\", \"-c\", \"printf '<%s>' \\\"$@\\\"; echo\", \"tool\"])\n\
     target(name = \"built\", driver = \"bash\", run = \"true\", cache = False, \
     runtime_pass_env = [\"PROMPT_COMMAND\"])\n";

/// Once the session is up, the caller's `PROMPT_COMMAND` is set again and has run
/// on every prompt from the first. This holds in the shell of an entrypoint and of
/// a build target. heph's own `PROMPT_COMMAND` is gone, and its private variable
/// reaches neither the shell nor a child. The banner and `showl` print once each.
#[test]
fn shell_keeps_the_callers_prompt_command() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", PROMPT_COMMAND_BUILD)
        .expect("write BUILD");
    let home = tempfile::tempdir().expect("home tempdir");
    for (args, value, want) in [
        (
            &["run", "--shell", "//pkg:tool", "--", "a b"][..],
            Some("heph_pc=x${heph_pc-}"),
            // The first prompt, and the one after `ready`'s line.
            "pc=[heph_pc=x${heph_pc-}] ran=[xx] private=[gone] children=[0]",
        ),
        (
            &["run", "--shell", "//pkg:built"][..],
            Some("heph_pc=x${heph_pc-}"),
            "pc=[heph_pc=x${heph_pc-}] ran=[xx] private=[gone] children=[0]",
        ),
        (
            &["run", "--shell", "//pkg:tool"][..],
            None,
            "pc=[gone] ran=[] private=[gone] children=[0]",
        ),
    ] {
        let mut session = ShellSession::spawn_with(&dist, ws.root(), args, home.path(), value);
        session.ready();
        session.send_str(
            "echo \"pc=[${PROMPT_COMMAND-gone}] ran=[${heph_pc-}] \
             private=[${__HEPH_PROMPT_COMMAND-gone}] \
             children=[$(/usr/bin/env | /usr/bin/grep -c __HEPH_)]\"\n",
        );
        session.wait_for(want, DEADLINE);
        session.wait_for(PROMPT, DEADLINE);

        let out = session.output_lossy();
        assert_eq!(out.matches("Shell mode, to exit").count(), 1, "{out}");
        assert_eq!(out.matches("1 │ ").count(), 1, "{out}");
        assert!(!out.contains("heph: the shell's setup"), "{out}");
        // Apple's bash prints this at startup unless the variable that silences
        // it is already in its environment. `init.sh` runs too late to set it.
        assert!(!out.contains("default interactive shell"), "{out}");

        session.send_str("exit\n");
        let (exited, _, success) = session.wait_exit(DEADLINE);
        assert!(exited && success, "{}", session.output_lossy());
    }
}

/// The caller's `.bashrc` and profiles do not run: the shell stays where the tool
/// would run and sets nothing of theirs.
///
/// **This does not cover the *system* rc**, a path compiled into bash
/// (`/etc/bash.bashrc` on Debian), which `--norc` must also keep out. A test cannot
/// replace that file without writing to `/etc`. With `--rcfile` in place of
/// `--norc`, this test would pass although the system rc runs.
/// `shell_argv_reads_no_config` checks the flags.
#[test]
fn shell_reads_no_personal_bash_config() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", PROMPT_COMMAND_BUILD)
        .expect("write BUILD");
    let home = tempfile::tempdir().expect("home tempdir");
    for rc in [".bashrc", ".bash_profile", ".bash_login", ".profile"] {
        std::fs::write(home.path().join(rc), "cd /; export HEPH_RC_RAN=1\n").expect("write rc");
    }
    let mut session = ShellSession::spawn_with(
        &dist,
        ws.root(),
        &["run", "--shell", "//pkg:tool"],
        home.path(),
        None,
    );
    session.ready();
    session.send_str("echo \"rc=[${HEPH_RC_RAN-none}] pwd=[$(/bin/pwd)]\"\n");
    let root = std::fs::canonicalize(ws.root()).expect("canonicalize");
    session.wait_for(
        &format!("rc=[none] pwd=[{}]", root.display()),
        Duration::from_secs(10),
    );
    session.wait_for(PROMPT, DEADLINE);
    session.send_str("exit\n");
    let (exited, _, success) = session.wait_exit(DEADLINE);
    assert!(exited && success, "{}", session.output_lossy());
}

/// What the `run` helper executes in the tests that call
/// [`tool_follows_the_terminal`]. It reports the runner's env, echoes a typed line,
/// then reports each window size from its WINCH trap until a Ctrl-C ends it.
///
/// This loop can lose a Ctrl-C, so [`ShellSession::interrupt_to_prompt`] sends it
/// again. Do not replace the loop with `sleep & wait`: that hangs too, and the
/// macOS `/bin/bash` 3.2 then uses a full CPU.
const FOLLOWING_TOOL: &str = r#"driver = "bash", cache = False, run = """
echo "runner-mark-[${XR_MARK:-none}]"
echo "read-""ready"
read -r line
echo "typed-[$line]"
trap 'echo "resized-to-$(/bin/stty size)-end"' WINCH
trap 'exit 0' INT
echo "size-""ready"
while true; do sleep 0.05 || true; done
""""#;

/// Run [`FOLLOWING_TOOL`] in a `--shell` session. Typed stdin and a live resize
/// both reach it: its WINCH trap prints a marker with the new size, which the test
/// waits for. The shell then exits cleanly.
fn tool_follows_the_terminal(session: &mut ShellSession, mark: &str) {
    session.ready();
    session.send_str("run\n");
    session.wait_for(&format!("runner-mark-[{mark}]"), DEADLINE);
    session.wait_for("read-ready", DEADLINE);
    session.send_str("hello-tool\n");
    session.wait_for("typed-[hello-tool]", DEADLINE);
    session.wait_for("size-ready", DEADLINE);
    session.resize(30, 100);
    session.wait_for("resized-to-30 100-end", DEADLINE);
    session.interrupt_to_prompt();
    session.send_str("exit\n");
    let (exited, _, success) = session.wait_exit(DEADLINE);
    assert!(
        exited && success,
        "exited={exited} success={success}\n{}",
        session.output_lossy()
    );
}

/// `--shell` on a build target under a wrap runner, which runs a local process. It
/// needs only `/usr/bin/env`, so the test never has to skip.
///
/// The runner's env in the tool proves that the wrap happened. That env sets
/// `PATH` because a runner supplies the environment its targets run in. The shell
/// is found on that `PATH`, not on heph's own.
#[test]
fn local_runner_shell_keeps_working() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        &format!(
            r#"
target(
    name = "runner",
    driver = "bash",
    run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-1", "runner": "wrap",
 "config": {{"prefix": ["/usr/bin/env"],
             "env": {{"XR_MARK": "wrapped", "PATH": "/usr/local/bin:/usr/bin:/bin"}}}}}}
JSON""",
    out = "runner.json",
)
target(name = "tool", runner = "//pkg:runner", {FOLLOWING_TOOL})
"#
        ),
    )
    .expect("write BUILD");

    let mut session = ShellSession::spawn(&dist, ws.root(), &["run", "--shell", "//pkg:tool"]);
    tool_follows_the_terminal(&mut session, "wrapped");
}

/// With no runner, a resize while the shell runs reaches the tool through the
/// driver's PTY.
#[test]
fn build_target_shell_forwards_resize() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        &format!("target(name = \"tool\", {FOLLOWING_TOOL})\n"),
    )
    .expect("write BUILD");

    let mut session = ShellSession::spawn(&dist, ws.root(), &["run", "--shell", "//pkg:tool"]);
    tool_follows_the_terminal(&mut session, "none");
}

/// The image the oci `--shell` test runs in, untagged when the test ends.
///
/// The test builds it on a real base, because the tool is bash and needs `stty`.
/// The image's environment holds the marker, which a `docker exec` inherits.
///
/// The tag contains the process id, because two runs of this suite can share one
/// daemon. A build that moves a shared tag can remove the image id that the other
/// run's runner resolved, before that run starts its container. The image is
/// removed by tag, never by id, so an image that also has another name stays.
struct OciShellImage {
    tag: String,
}

impl Drop for OciShellImage {
    fn drop(&mut self) {
        drop(
            std::process::Command::new("docker")
                .args(["rmi", "-f", &self.tag])
                .output(),
        );
    }
}

/// Whether a docker daemon answers. A `docker` on PATH is not enough. The oci
/// tests of `crates/e2e` make the same check before they run.
fn docker_ready() -> bool {
    std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|o| o.status.success() && !o.stdout.trim_ascii().is_empty())
        .unwrap_or(false)
}

/// Build [`OciShellImage`]. The error is the build's stderr.
///
/// Once a daemon answers, a failed build (a registry rate limit, a network
/// error) must fail the test and not skip it. Otherwise the only test of
/// `--shell` against real docker would look like a pass.
fn build_oci_shell_image() -> Result<OciShellImage, String> {
    let dir = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    std::fs::write(
        dir.path().join("Dockerfile"),
        "FROM debian:stable-slim\nENV XR_MARK=container\n",
    )
    .map_err(|e| format!("write Dockerfile: {e}"))?;
    // Created before the build, so that its drop also cleans up a build that
    // tagged the image and then failed.
    let image = OciShellImage {
        tag: format!("heph-bin-e2e-oci-shell:{}", std::process::id()),
    };
    let out = std::process::Command::new("docker")
        .args(["build", "-t", &image.tag, "."])
        .current_dir(dir.path())
        .output()
        .map_err(|e| format!("run docker build: {e}"))?;
    if out.status.success() {
        Ok(image)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// A workspace that loads the shipped oci cdylib, with `pkg/BUILD` holding an
/// `oci.runner` for `image`, [`FOLLOWING_TOOL`] under it as `tool`, and `extra`.
fn oci_workspace(dist: &Dist, image: &str, extra: &str) -> common::Workspace {
    let dylib = dist.plugin("oci");
    assert!(dylib.is_file(), "missing {}", dylib.display());
    let ws = common::Workspace::new().expect("workspace");
    let manifest = ws.root().join("plugin-oci.json");
    let sum = common::sha256_file(&dylib).expect("hash oci cdylib");
    common::write_manifest(&manifest, "oci", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!(
        "{}  - path: {}\n",
        common::BASE_CONFIG,
        manifest.display()
    ))
    .expect("write config");
    ws.write(
        "pkg/BUILD",
        &format!(
            r#"
target(name = "runner", driver = "oci.runner", image = "{image}")
target(name = "tool", runner = "//pkg:runner", {FOLLOWING_TOOL})
{extra}
"#
        ),
    )
    .expect("write BUILD");
    ws
}

/// Under the oci runner the tool runs in a container, entered with `docker exec`.
/// It is the one runner whose target never gets the slave side of heph's PTY. The
/// tool must still have a terminal: typed input reaches it, and a live resize of
/// heph's PTY reaches the tool's own. `XR_MARK` comes from the image, so the marker
/// proves that the tool ran in the container.
///
/// This needs the shipped oci cdylib and a docker daemon. With no daemon it skips,
/// as the oci tests of `crates/e2e` do.
/// [`oci_runner_shell_asks_docker_for_a_terminal`] covers the same path on every
/// host, against a fake `docker`. See https://github.com/hephbuild/heph/issues/526.
#[test]
fn oci_runner_shell_follows_the_terminal() {
    if !docker_ready() {
        eprintln!("skipping: no docker daemon is answering on this host");
        return;
    }
    let dist = Dist::locate();
    let image = build_oci_shell_image().unwrap_or_else(|stderr| {
        panic!("a docker daemon answers, but the fixture image did not build:\n{stderr}")
    });
    let ws = oci_workspace(&dist, &image.tag, "");

    let mut session = ShellSession::spawn(&dist, ws.root(), &["run", "--shell", "//pkg:tool"]);
    tool_follows_the_terminal(&mut session, "container");
}

/// A fake `docker` that answers what the oci driver and runner ask. It logs every
/// `exec` argv to `log`, then runs the target **on the host** with the `-w`/`-e` it
/// was given. So the tool gets heph's PTY, as it would with no runner.
///
/// Any `sha256:` id is good enough as the digest. The image's `PATH` is
/// `/usr/bin:/bin`, where Linux and macOS both have `bash` and `stty`.
fn fake_docker(dir: &std::path::Path, log: &std::path::Path) {
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  image) echo sha256:{digest}; exit 0 ;;
  run) echo fakecontainer; exit 0 ;;
  inspect) echo PATH=/usr/bin:/bin; exit 0 ;;
  rm) exit 0 ;;
  exec) ;;
  *) echo "fake docker: unexpected: $*" >&2; exit 1 ;;
esac
printf '%s\n' "$*" >> '{log}'
shift
while [ $# -gt 0 ]; do
  case "$1" in
    -i|-t) shift ;;
    -w) cd "$2" || exit 1; shift 2 ;;
    -e) export "$2"; shift 2 ;;
    *) break ;;
  esac
done
shift
export XR_MARK=fake-container
exec "$@"
"#,
        digest = "0".repeat(64),
        log = log.display(),
    );
    let path = dir.join("docker");
    std::fs::write(&path, script).expect("write fake docker");
    let mut perms = std::fs::metadata(&path)
        .expect("stat fake docker")
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&path, perms).expect("chmod fake docker");
}

/// Every `exec` that the fake `docker` logged since the last call. Empties the log.
fn take_execs(log: &std::path::Path) -> Vec<String> {
    let lines = std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    std::fs::write(log, "").expect("truncate the exec log");
    lines
}

/// A `--shell` asks docker for a terminal (`-i -t` before everything else), and a
/// captured run of the same runner does not.
///
/// This goes through the shipped oci cdylib and needs no daemon, so it also runs
/// where the test above skips. It covers each step that carries the flag: the
/// driver's spawn, the runner interface and the plugin's `RunnerCtx`.
#[test]
fn oci_runner_shell_asks_docker_for_a_terminal() {
    let dist = Dist::locate();
    let fake = tempfile::tempdir().expect("fake docker dir");
    let log = fake.path().join("execs.log");
    fake_docker(fake.path(), &log);
    let path = std::env::join_paths(std::iter::once(fake.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("join PATH");

    let ws = oci_workspace(
        &dist,
        "fake:latest",
        r#"target(name = "plain", runner = "//pkg:runner", driver = "bash", cache = False, run = "echo plain-ran")"#,
    );

    let mut session = ShellSession::spawn_env(
        &dist,
        ws.root(),
        &["run", "--shell", "//pkg:tool"],
        &[("PATH", path.as_os_str())],
    );
    tool_follows_the_terminal(&mut session, "fake-container");
    let shell = take_execs(&log);
    assert!(!shell.is_empty(), "the shell never entered the container");
    for line in &shell {
        assert!(
            line.starts_with("exec -i -t "),
            "a --shell must enter with a terminal, got `{line}`"
        );
    }

    let out = ws
        .cmd(&dist, &["run", "//pkg:plain"])
        .env("PATH", &path)
        .output()
        .expect("run heph");
    assert!(
        out.status.success(),
        "captured run failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let captured = take_execs(&log);
    assert!(
        !captured.is_empty(),
        "the captured run never entered the container"
    );
    for line in &captured {
        assert!(
            line.starts_with("exec -w "),
            "a captured run must enter without a terminal, got `{line}`"
        );
    }
}

/// Both halves of [`SET_PROMPT`]'s contract: the typed line does not contain the
/// prompt, and bash installs the prompt whole.
///
/// If the typed line contained the prompt, `ready` would return on the terminal's
/// echo of it. A Ctrl-D sent next could then hang the session on Linux, as
/// [`ShellSession::ready`] explains. In a pty run that happens only ~1% of the
/// time, so this test checks the cause directly.
#[test]
fn set_prompt_installs_the_prompt_without_typing_it() {
    assert!(
        !SET_PROMPT.contains(PROMPT),
        "{SET_PROMPT:?} contains the prompt it installs, so the terminal's echo \
         of it would satisfy wait_for({PROMPT:?}) before bash has shown a prompt"
    );

    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!("{SET_PROMPT}; printf %s \"$PS1\""))
        .output()
        .expect("run bash");
    assert!(out.status.success(), "bash rejected {SET_PROMPT:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with(PROMPT),
        "bash must still install the prompt whole, got {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}
