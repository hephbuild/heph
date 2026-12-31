//! A `heph` child on a real PTY, read through a terminal emulator.
//!
//! Assertions read [`vt100`] cells, which are what a person would have seen, and
//! never the raw byte stream. After each read the parser gets the bytes and the
//! screen is copied into [`Pty::seen`], so text that scrolled away or was painted
//! over still counts as seen. The one exception is [`Pty::output`], for a test
//! that counts every byte of a large transfer, which no screen can hold.
//!
//! What runs on the PTY is `heph` itself ([`Pty::spawn`]), or a shell that runs
//! it as a job. [`Pty::shell`] is the interactive shell that a person has.
//! [`Pty::script`] is a shell that only has job control: an interactive bash
//! restores its own termios whenever a job stops, which hides the state heph
//! left the terminal in.

use super::Dist;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::ffi::OsStr;
use std::io::{Read as _, Write as _};
use std::num::NonZeroU16;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ROWS: u16 = 40;
pub const COLS: u16 = 140;
const POLL: Duration = Duration::from_millis(20);

/// A terminal dimension as vt100 (0.18+) takes it.
pub fn dim(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("a terminal dimension is non-zero")
}

/// A vt100 emulator of `rows` × `cols`, with no scrollback.
pub fn parser(rows: u16, cols: u16) -> vt100::Parser {
    vt100::Parser::new(dim(rows), dim(cols), 0)
}

/// Each row of `s`, trailing blanks dropped.
pub fn screen_rows(s: &vt100::Screen) -> impl Iterator<Item = String> + '_ {
    s.rows(0, s.size().1.get())
}

/// How long the reader blocks before it checks whether the terminal was closed.
const READER_TICK_US: libc::suseconds_t = 50_000;

/// How the child ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Code(u32),
    /// The signal's name as the OS spells it (`portable_pty`'s rendering).
    Signal(String),
}

/// What `tcgetattr` reports of the terminal: the settings a shell would notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Termios {
    pub iflag: libc::tcflag_t,
    pub oflag: libc::tcflag_t,
    pub cflag: libc::tcflag_t,
    pub lflag: libc::tcflag_t,
    pub cc: Vec<u8>,
}

impl Termios {
    /// A line-editing terminal, as opposed to the raw one heph runs a tool under.
    pub fn is_cooked(&self) -> bool {
        self.lflag & libc::ICANON != 0 && self.lflag & libc::ECHO != 0
    }
}

/// The requests to the terminal that draw nothing, so only the emulator's
/// callbacks see them: audible bells, and the text of each desktop notification.
/// heph sends notifications as OSC 9 in the harness's environment.
#[derive(Default)]
struct Alerts {
    bells: usize,
    notifications: Vec<String>,
}

impl vt100::Callbacks for Alerts {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bells += 1;
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        if let [b"9", text @ ..] = params {
            let text: Vec<String> = text
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect();
            self.notifications.push(text.join(";"));
        }
    }
}

struct Shared {
    parser: vt100::Parser<Alerts>,
    /// Every screen, as rendered after each read, concatenated.
    seen: String,
    /// Every byte, in order.
    output: Vec<u8>,
    /// How many cursor-position queries were answered.
    dsr_queries: usize,
}

type Writer = Arc<Mutex<Option<Box<dyn std::io::Write + Send>>>>;

pub struct Pty {
    writer: Writer,
    shared: Arc<Mutex<Shared>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    reader: Option<std::thread::JoinHandle<()>>,
    closing: Arc<AtomicBool>,
    /// Offset into `seen` up to which [`Pty::wait_for`] has matched.
    cursor: usize,
    /// The number the next prompt of a [`Pty::shell`] will carry.
    prompt: u32,
    /// The child's `HOME`, made writable again on drop.
    home: tempfile::TempDir,
}

impl Pty {
    /// Spawn `heph <args>` in `cwd` on a new PTY, with the harness's isolated
    /// environment plus `env`. The harness answers cursor-position queries as a
    /// terminal would (see `common::take_dsr_queries`).
    pub fn spawn(dist: &Dist, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        Self::spawn_program(dist, dist.heph().as_os_str(), cwd, args, env, Dsr::Origin)
    }

    /// An interactive bash on the PTY, at its first prompt. `$HEPH` names the
    /// binary. The shell has no line editor, so typed text is echoed unchanged
    /// and the terminal stays cooked while the shell reads.
    pub fn shell(dist: &Dist, cwd: &Path, env: &[(&str, &str)]) -> Self {
        let mut env = env.to_vec();
        // `\#` numbers each prompt, so that no earlier screen can match it.
        env.push(("PS1", r"shpty-\#> "));
        let mut pty = Self::spawn_program(
            dist,
            OsStr::new("bash"),
            cwd,
            &["--norc", "--noprofile", "--noediting", "-i"],
            &env,
            Dsr::Origin,
        );
        pty.prompt = 1;
        pty.wait_prompt();
        pty
    }

    /// `script` under a bash that has job control and is not interactive. It
    /// reads nothing from the keyboard unless the script says so, and leaves the
    /// terminal as a stopped job left it. `$HEPH` names the binary.
    pub fn script(dist: &Dist, cwd: &Path, script: &str, env: &[(&str, &str)]) -> Self {
        Self::spawn_program(
            dist,
            OsStr::new("bash"),
            cwd,
            &["--norc", "--noprofile", "-c", script],
            env,
            Dsr::Origin,
        )
    }

    /// [`Pty::script`] on a terminal that answers a cursor-position query with
    /// the real position of its cursor. So an inline viewport starts below what
    /// the script printed before it, and does not draw over it.
    pub fn script_at_cursor(dist: &Dist, cwd: &Path, script: &str, env: &[(&str, &str)]) -> Self {
        Self::spawn_program(
            dist,
            OsStr::new("bash"),
            cwd,
            &["--norc", "--noprofile", "-c", script],
            env,
            Dsr::Cursor,
        )
    }

    fn spawn_program(
        dist: &Dist,
        program: &OsStr,
        cwd: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        dsr: Dsr,
    ) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open pty");
        let home = tempfile::tempdir().expect("home tempdir");
        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.cwd(cwd);
        cmd.env("HOME", home.path());
        cmd.env("HEPH_CWD", cwd);
        cmd.env("HEPH_NO_SELF_UPDATE", "1");
        cmd.env("HEPH_DISABLE_TELEMETRY", "1");
        cmd.env("RUST_BACKTRACE", "1");
        cmd.env("TERM", "xterm-256color");
        // heph picks its notification format from these variables, and uses
        // OSC 9 without them. They describe the terminal the tests run in, not
        // the emulator.
        for var in ["TERM_PROGRAM", "KITTY_WINDOW_ID", "TMUX"] {
            cmd.env_remove(var);
        }
        cmd.env("HEPH", dist.heph());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = pair.slave.spawn_command(cmd).expect("spawn under pty");
        drop(pair.slave);

        // The reader gets its own descriptor instead of `try_clone_reader`, so
        // that it can notice `closing` and close its copy of the master. The
        // terminal closes only when the last copy does.
        let raw = pair.master.as_raw_fd().expect("the master's fd");
        // SAFETY: a live fd; the duplicate is owned below.
        let dup = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3) };
        assert!(dup >= 0, "dup master: {}", std::io::Error::last_os_error());
        // SAFETY: just duplicated, and owned by nothing else.
        let read_fd = unsafe { OwnedFd::from_raw_fd(dup) };
        let writer: Writer = Arc::new(Mutex::new(Some(
            pair.master.take_writer().expect("take pty writer"),
        )));
        let shared = Arc::new(Mutex::new(Shared {
            parser: vt100::Parser::new_with_callbacks(dim(ROWS), dim(COLS), 0, Alerts::default()),
            seen: String::new(),
            output: Vec::new(),
            dsr_queries: 0,
        }));
        let closing = Arc::new(AtomicBool::new(false));
        let dsr_mode = dsr;
        let reader = std::thread::spawn({
            let sink = Arc::clone(&shared);
            let dsr = Arc::clone(&writer);
            let closing = Arc::clone(&closing);
            move || read_terminal(read_fd, &sink, &dsr, &closing, dsr_mode)
        });
        Self {
            writer,
            shared,
            child,
            master: Some(pair.master),
            reader: Some(reader),
            closing,
            cursor: 0,
            prompt: 0,
            home,
        }
    }

    /// The child's `HOME`, unless the test's own `env` set another.
    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// The pid of what runs directly on the PTY: heph, or the shell above it.
    pub fn pid(&self) -> i32 {
        let pid = self.child.process_id().expect("pty child pid");
        i32::try_from(pid).expect("pid fits")
    }

    pub fn send(&self, bytes: &[u8]) {
        let mut guard = self.writer.lock().expect("writer lock");
        let w = guard.as_mut().expect("the terminal was closed");
        w.write_all(bytes).expect("write to pty");
        w.flush().expect("flush pty");
    }

    /// Everything that was on screen at some point.
    pub fn seen(&self) -> String {
        self.shared.lock().expect("screen lock").seen.clone()
    }

    /// The screen as it is now.
    pub fn screen(&self) -> String {
        self.shared
            .lock()
            .expect("screen lock")
            .parser
            .screen()
            .contents()
    }

    /// Every byte the terminal received. Only for a test that has to count them.
    /// For what a person would see, use [`Pty::screen`].
    pub fn output(&self) -> Vec<u8> {
        self.shared.lock().expect("screen lock").output.clone()
    }

    /// How many cursor-position queries the terminal received. The TUI's inline
    /// viewport sends them. A run that does not use the terminal must send none.
    pub fn dsr_queries(&self) -> usize {
        self.shared.lock().expect("screen lock").dsr_queries
    }

    /// How many times the terminal rang its bell (`BEL`) so far.
    pub fn bells(&self) -> usize {
        self.shared
            .lock()
            .expect("screen lock")
            .parser
            .callbacks()
            .bells
    }

    /// The text of each desktop notification (OSC 9) so far, in order.
    pub fn notifications(&self) -> Vec<String> {
        self.shared
            .lock()
            .expect("screen lock")
            .parser
            .callbacks()
            .notifications
            .clone()
    }

    /// Whether the terminal's cursor is visible now.
    pub fn cursor_visible(&self) -> bool {
        !self
            .shared
            .lock()
            .expect("screen lock")
            .parser
            .screen()
            .hide_cursor()
    }

    /// Read the emulator's screen as it is now.
    pub fn with_screen<T>(&self, f: impl FnOnce(&vt100::Screen) -> T) -> T {
        f(self.shared.lock().expect("screen lock").parser.screen())
    }

    /// Each row of the screen as it is now, trailing blanks dropped.
    pub fn rows(&self) -> Vec<String> {
        self.with_screen(|s| screen_rows(s).collect())
    }

    /// Block until the current screen satisfies `ok`, or panic with `what` and
    /// the screen. Unlike [`Pty::wait_for`], this waits for a state, so an
    /// earlier screen never satisfies it.
    pub fn wait_screen(
        &self,
        what: &str,
        timeout: Duration,
        mut ok: impl FnMut(&vt100::Screen) -> bool,
    ) {
        let started = Instant::now();
        while !self.with_screen(&mut ok) {
            assert!(
                started.elapsed() < timeout,
                "the screen never showed {what} within {timeout:?}\n--- screen ---\n{}",
                self.screen()
            );
            std::thread::sleep(POLL);
        }
    }

    /// Whether the terminal is on its alternate screen now.
    pub fn alternate_screen(&self) -> bool {
        self.shared
            .lock()
            .expect("screen lock")
            .parser
            .screen()
            .alternate_screen()
    }

    /// The device of the PTY's slave side: what `tty` prints for a process that
    /// inherited this terminal.
    pub fn tty_name(&self) -> PathBuf {
        self.master
            .as_ref()
            .expect("the terminal was closed")
            .tty_name()
            .expect("the terminal has a name")
    }

    /// The terminal's settings now.
    pub fn termios(&self) -> Termios {
        let master = self.master.as_ref().expect("the terminal was closed");
        let fd = master.as_raw_fd().expect("the master's fd");
        // SAFETY: termios is POD; tcgetattr only writes into it.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: a live fd and a live out-parameter.
        let rc = unsafe { libc::tcgetattr(fd, &mut t) };
        assert_eq!(rc, 0, "tcgetattr: {}", std::io::Error::last_os_error());
        Termios {
            iflag: t.c_iflag,
            oflag: t.c_oflag,
            cflag: t.c_cflag,
            // PENDIN is internal state of the line discipline, not a setting:
            // BSD sets it when ICANON is turned on again.
            lflag: t.c_lflag & !libc::PENDIN,
            cc: t.c_cc.to_vec(),
        }
    }

    /// Resize the window, as a terminal emulator would.
    pub fn resize(&self, rows: u16, cols: u16) {
        self.master
            .as_ref()
            .expect("the terminal was closed")
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize the pty");
        self.shared
            .lock()
            .expect("screen lock")
            .parser
            .screen_mut()
            .set_size(dim(rows), dim(cols));
    }

    /// Close the terminal, as closing its window does. Every descriptor of the
    /// master is closed, and what still runs in the session gets a hangup.
    pub fn close_terminal(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            drop(reader.join());
        }
        drop(self.writer.lock().expect("writer lock").take());
        drop(self.master.take());
    }

    /// Block until `needle` is on screen after everything that earlier
    /// `wait_for` calls matched, or panic with what was seen.
    ///
    /// A PTY echoes what is typed, so `needle` must not appear in a command line
    /// sent before it. `echo_marker` in `shell_pty.rs` shows how to build one.
    ///
    /// Each read copies the whole screen, so text that is still on screen
    /// matches again. `needle` must appear only from the moment the test waits
    /// for.
    pub fn wait_for(&mut self, needle: &str, timeout: Duration) {
        let started = Instant::now();
        loop {
            {
                let s = self.shared.lock().expect("screen lock");
                if let Some(pos) = s.seen.get(self.cursor..).and_then(|t| t.find(needle)) {
                    self.cursor += pos + needle.len();
                    return;
                }
            }
            assert!(
                started.elapsed() < timeout,
                "never saw {needle:?} within {timeout:?}\n--- screen ---\n{}",
                self.screen()
            );
            std::thread::sleep(POLL);
        }
    }

    /// Type a line into a [`Pty::shell`]: a command for its current prompt.
    pub fn type_line(&self, line: &str) {
        self.send(line.as_bytes());
        self.send(b"\n");
    }

    /// Block until a [`Pty::shell`] shows its next prompt, which proves that it
    /// has the terminal back. The prompt's number goes up by one for each command
    /// line typed.
    pub fn wait_prompt(&mut self) {
        let prompt = format!("shpty-{}> ", self.prompt);
        // A rendered row has no trailing spaces.
        self.wait_for(prompt.trim_end(), Duration::from_secs(60));
        self.prompt += 1;
    }

    /// Ask a [`Pty::shell`] for the status of the last command, and return it.
    pub fn last_status(&mut self) -> i32 {
        // Without the quotes, the search below would match the typed line.
        let number = self.prompt;
        self.type_line(&format!("echo st''atus-{number}=$?="));
        self.wait_prompt();
        self.number_after(&format!("status-{number}="))
    }

    /// The number printed right after the first `prefix` on screen so far.
    pub fn number_after(&self, prefix: &str) -> i32 {
        let seen = self.seen();
        let number = seen
            .split(prefix)
            .nth(1)
            .map(|rest| {
                rest.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .and_then(|digits| digits.parse().ok());
        assert!(number.is_some(), "no number after {prefix:?}\n{seen}");
        number.unwrap_or_default()
    }

    /// Wait for heph to exit, then for the reader to read the rest, and return
    /// how heph ended. If heph runs past `timeout`, kill it and panic.
    pub fn wait_exit(&mut self, timeout: Duration) -> Ended {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("wait on pty child") {
                break status;
            }
            let late = started.elapsed() > timeout;
            if late {
                drop(self.child.kill());
            }
            assert!(
                !late,
                "heph did not exit within {timeout:?}\n--- screen ---\n{}",
                self.screen()
            );
            std::thread::sleep(POLL);
        };
        // The slave side closed with the child, so let the reader read the last
        // bytes. A tool that still runs would keep it open: the caller checks
        // for that.
        let drained = Instant::now();
        while self.reader.as_ref().is_some_and(|r| !r.is_finished())
            && drained.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(POLL);
        }
        if self
            .reader
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
            && let Some(r) = self.reader.take()
        {
            drop(r.join());
        }
        drop(self.master.take());
        match status.signal() {
            Some(sig) => Ended::Signal(sig.to_string()),
            None => Ended::Code(status.exit_code()),
        }
    }
}

/// The reader thread. It gives every byte to the emulator and answers every
/// query. It ends when the terminal does, or when `closing` tells it to close
/// its copy of the master.
fn read_terminal(
    fd: OwnedFd,
    shared: &Mutex<Shared>,
    writer: &Mutex<Option<Box<dyn std::io::Write + Send>>>,
    closing: &AtomicBool,
    dsr: Dsr,
) {
    let mut reader = std::fs::File::from(fd);
    let mut buf = [0u8; 8192];
    let mut tail = Vec::new();
    while !closing.load(Ordering::SeqCst) {
        if !readable_soon(reader.as_raw_fd()) {
            continue;
        }
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Some(chunk) = buf.get(..n) else { break };
        tail.extend_from_slice(chunk);
        let queries = super::take_dsr_queries(&mut tail);
        // The emulator gets the chunk first, so that the reply has the cursor
        // position that the bytes before the query led to.
        let reply = {
            let mut s = shared.lock().expect("screen lock");
            s.dsr_queries += queries;
            s.output.extend_from_slice(chunk);
            s.parser.process(chunk);
            let screen = s.parser.screen().contents();
            s.seen.push_str(&screen);
            s.seen.push('\n');
            match dsr {
                Dsr::Origin => super::DSR_REPLY.to_vec(),
                Dsr::Cursor => {
                    let (row, col) = s.parser.screen().cursor_position();
                    format!("\x1b[{};{}R", row + 1, col + 1).into_bytes()
                }
            }
        };
        for _ in 0..queries {
            let mut guard = writer.lock().expect("writer lock");
            let Some(w) = guard.as_mut() else { break };
            if w.write_all(&reply).is_err() || w.flush().is_err() {
                break;
            }
        }
    }
}

/// How the terminal answers a cursor-position query.
#[derive(Debug, Clone, Copy)]
enum Dsr {
    /// Always row 1, column 1 ([`super::DSR_REPLY`]).
    Origin,
    /// Where the emulator's cursor is.
    Cursor,
}

/// `select`, not `poll`: macOS documents `poll` as not supporting devices.
fn readable_soon(fd: i32) -> bool {
    // SAFETY: fd_set is POD and zero is its empty value.
    let mut set: libc::fd_set = unsafe { std::mem::zeroed() };
    // SAFETY: a live set, and the master is a low-numbered fd in a test process.
    unsafe { libc::FD_SET(fd, &mut set) };
    let mut tick = libc::timeval {
        tv_sec: 0,
        tv_usec: READER_TICK_US,
    };
    // SAFETY: every pointer is live for the call.
    let ready = unsafe {
        libc::select(
            fd + 1,
            &mut set,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut tick,
        )
    };
    // On an error this returns true, and the read that follows reports it.
    ready != 0
}

impl Drop for Pty {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            drop(self.child.kill());
            // Reap it. Otherwise a heph that still unpacks into the store could
            // create a read-only tree after the chmod below.
            drop(self.child.wait());
        }
        self.closing.store(true, Ordering::SeqCst);
        // This HOME is the PTY's own, not a `Workspace`'s: its plugin store
        // is read-only too (see `Workspace`'s Drop).
        super::make_writable(self.home.path());
    }
}
