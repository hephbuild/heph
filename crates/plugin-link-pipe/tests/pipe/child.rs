//! heph's end against a plugin that is another process, over the pipes of its
//! stdin and stdout. What the program does is in `program/`.

#[path = "program/ops.rs"]
mod ops;

use crate::kit::{State, Thing, block_on, counter, error, eventually, is_gone, limit, poll_once};
use ops::*;
use plugin_abi::link::*;
use plugin_link_pipe::frame::{self, Frame, Limits};
use plugin_link_pipe::{Ended, Running, connect};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// The program, which is killed and reaped when the test lets go of it.
struct Program {
    child: Child,
    says: BufReader<ChildStderr>,
}

impl Program {
    fn start(what: &str) -> Self {
        // macOS makes a pipe first and keeps it from other children second. One
        // that starts in between would hold this one's streams open.
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock();
        let mut child = Command::new(env!("CARGO_BIN_EXE_plugin-link-pipe-program"))
            .arg(what)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the program starts");
        let says = BufReader::new(child.stderr.take().expect("piped"));
        Self { child, says }
    }

    fn connect(&mut self, host: &Arc<State>) -> Result<(Connected, Running), ConnectError> {
        let from = self.child.stdout.take().expect("piped");
        let to = self.child.stdin.take().expect("piped");
        connect(from, to, b"hello", Thing::new(host), error)
    }

    /// Waits until it is where it will never come back from.
    #[track_caller]
    fn is_here(&mut self) {
        let mut line = String::new();
        self.says.read_line(&mut line).expect("its stderr");
        assert_eq!(line.trim_end(), HERE);
    }

    fn kill(&mut self) {
        self.child.kill().expect("killed");
        self.child.wait().expect("reaped");
    }

    /// Its status and the rest of what it said, once it has ended by itself.
    fn ends(mut self) -> (ExitStatus, String) {
        let mut said = String::new();
        self.says.read_to_string(&mut said).expect("its stderr");
        (self.child.wait().expect("reaped"), said)
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        // Both do nothing to one that was reaped already.
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

/// A program that serves, and heph's end of the connection to it.
fn served() -> (Program, Arc<State>, Connection, Running) {
    let host = Arc::default();
    let mut program = Program::start(SERVE);
    let (connected, running) = program.connect(&host).expect("connected");
    assert_eq!(&connected.hello[..], b"hello");
    (program, host, connected.connection, running)
}

#[track_caller]
fn count(peer: Peer) -> String {
    let reply = peer.call(COUNT, &[], Refs::none()).expect("a count");
    String::from_utf8(reply.data.to_vec()).expect("text")
}

#[test]
fn an_ordinary_conversation() {
    limit(|| {
        let (program, host, connection, running) = served();
        let peer = connection.peer();

        // More than a pipe holds, both ways, from a few threads at once.
        thread::scope(|s| {
            for turn in 0..4_u8 {
                let host = &host;
                s.spawn(move || {
                    let data = vec![turn; 1 << 20];
                    let started = peer.start(ECHO, &data, host.refs());
                    let called = peer.call(ECHO, &data, host.refs()).expect("echo");
                    let started = block_on(started).expect("echo");
                    for mut reply in [called, started] {
                        assert!(reply.data[..] == data[..]);
                        reply.refs.take_local(0).expect("heph's own object");
                    }
                });
            }
        });
        eventually("the end of heph's objects", || host.things() == 1);

        // An object over there lives as long as heph has it.
        let mut reply = peer.call(NEW, &[], Refs::none()).expect("an object");
        let object = reply.refs.take_remote(0).expect("a reference");
        let on = object.call(ECHO, b"on", Refs::none()).expect("echo");
        assert_eq!(&on.data[..], b"on");
        assert_eq!(count(peer), "2");
        drop(object);
        assert_eq!(count(peer), "1");

        // It calls heph while heph waits for it.
        let called = block_on(peer.start(CALL_BACK, b"back", Refs::none())).expect("called");
        assert_eq!(&called.data[..], b"back");
        drop(called);
        assert_eq!(count(peer), "1");

        connection.close();
        assert_eq!(running.join(), Ended::Closed);
        assert_eq!(host.things(), 0);
        let (status, said) = program.ends();
        assert!(status.success(), "{status}: {said}");
        assert_eq!(said.trim_end(), Ended::Closed.to_string());
    });
}

/// heph has a call and a future open, and references both ways, when the
/// program is gone: killed, or by its own exit.
#[test]
fn a_program_that_dies_during_a_call() {
    for op in [STUCK, HALF, EXIT] {
        limit(move || {
            let (mut program, host, connection, running) = served();
            let peer = connection.peer();
            let mut reply = peer.call(NEW, &[], Refs::none()).expect("an object");
            let object = reply.refs.take_remote(0).expect("a reference");
            let refs = host.refs();
            let called = thread::spawn(move || peer.call(op, &[], refs));
            if op == EXIT {
                assert_eq!(program.child.wait().expect("reaped").code(), Some(0));
            } else {
                program.is_here();
            }
            // Nobody reads this one any more.
            let mut open = peer.start(ECHO, &vec![0; 1 << 20], host.refs());
            let (count, waker) = counter();
            let polled = poll_once(&mut open, &waker);
            if op != EXIT {
                assert!(polled.is_pending());
                assert_eq!(running.ended(), None);
                program.kill();
            }
            assert!(is_gone(&called.join().expect("called")), "op {op}");
            let wakes = usize::from(polled.is_pending());
            if polled.is_pending() {
                assert!(is_gone(&block_on(open)));
            }
            assert!(is_gone(&object.call(ECHO, &[], Refs::none())));
            let want = match op {
                HALF => Ended::Broken("the stream ended inside a frame".to_string()),
                _ => Ended::Died,
            };
            assert_eq!(running.join(), want, "op {op}");
            // Not before the link's threads are done: an answer can be read just
            // before the wake that tells of it.
            assert_eq!(count.get(), wakes, "op {op}");
            assert_eq!(host.things(), 0, "every reference is void");
        });
    }
}

/// Text on stdout ends the connection, and heph can say what the text was.
#[test]
fn a_program_that_prints_to_its_stdout() {
    limit(|| {
        let host = Arc::default();
        let mut program = Program::start(GREET);
        let got = program.connect(&host).map(|_| ());
        let why = got.expect_err("not connected").to_string();
        assert!(why.contains("\"Welcome!"), "{why}");
        assert_eq!(host.things(), 0);

        let (_program, host, connection, running) = served();
        let peer = connection.peer();
        peer.call(ECHO, &[], Refs::none()).expect("echo");
        let got = peer.call(PRINT, b"debug: 42", Refs::none());
        assert!(is_gone(&got), "{got:?}");
        let ended = running.join();
        assert!(
            matches!(&ended, Ended::Broken(why) if why.contains("\"debug: ")),
            "{ended:?}"
        );
        assert_eq!(host.things(), 0);
    });
}

/// `connect` has no time limit. Whoever started the program has, and killing it
/// is enough.
#[test]
fn a_program_that_never_answers() {
    limit(|| {
        let host = Arc::default();
        let mut program = Program::start(SILENT);
        let (from, to) = (program.child.stdout.take(), program.child.stdin.take());
        let root = Thing::new(&host);
        let connects = thread::spawn(move || {
            let (from, to) = (from.expect("piped"), to.expect("piped"));
            connect(from, to, b"hello", root, error).map(|_| ())
        });
        thread::sleep(Duration::from_millis(100));
        assert!(!connects.is_finished());
        program.kill();
        let got = connects.join().expect("it came back");
        let why = got.expect_err("not connected").to_string();
        assert!(why.contains("ended before it answered"), "{why}");
        assert_eq!(host.things(), 0);
    });
}

/// heph dies without a close. The program is not left behind.
#[test]
fn a_program_ends_when_heph_is_gone() {
    limit(|| {
        let mut program = Program::start(SERVE);
        let mut from = program.child.stdout.take().expect("piped");
        let mut to = program.child.stdin.take().expect("piped");
        let hello = Frame::Hello(b"hi".to_vec());
        to.write_all(&hello.head()).expect("written");
        to.write_all(hello.data()).expect("written");
        let answer = frame::read(&mut from, &Limits::default()).expect("a frame");
        assert_eq!(answer, Frame::Accept(b"hi".to_vec()));
        drop((from, to));
        let (status, said) = program.ends();
        assert_eq!(status.code(), Some(1), "{said}");
        assert_eq!(said.trim_end(), Ended::Died.to_string());
    });
}
