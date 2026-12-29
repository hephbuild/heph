//! What is the pipe's alone: threads, streams that fill up or end, frames that
//! cross or break the rules. One side is often a [`Raw`] peer, which speaks the
//! frames by hand.

use crate::kit::*;
use plugin_abi::link::*;
use plugin_link_pipe::frame::{self, Ask, Frame, GIVEN_BACK, Limits, ReadError, Reply};
use plugin_link_pipe::{Ended, Running, connect, serve};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Wake, Waker};
use std::thread::{self, JoinHandle};

const ROOM: usize = 64 << 10;
/// `HEPH_GONE`.
const GONE: i32 = 4;

struct Raw {
    from: In,
    to: Out,
}

impl Raw {
    fn send(&mut self, frame: Frame) {
        self.bytes(&frame.head());
        self.bytes(frame.data());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.to.write_all(bytes).expect("written");
    }

    #[track_caller]
    fn next(&mut self) -> Frame {
        frame::read(&mut self.from, &Limits::default()).expect("a frame")
    }

    #[track_caller]
    fn ends(&mut self) {
        let next = frame::read(&mut self.from, &Limits::default());
        assert!(matches!(next, Err(ReadError::End)), "{next:?}");
    }
}

fn ask(id: u64, op: u32, refs: &[u64]) -> Ask<Vec<u8>> {
    Ask {
        id,
        obj: 0,
        op,
        refs: refs.to_vec(),
        data: vec![],
    }
}

fn reply(id: u64, status: i32, refs: &[u64], data: &[u8]) -> Frame {
    Frame::Reply(Reply {
        id,
        status,
        refs: refs.to_vec(),
        data: data.to_vec(),
    })
}

fn raw_plugin(host: &Arc<State>) -> (Connection, Running, Raw) {
    let (to_plugin, from) = stream(ROOM);
    let (to, from_plugin) = stream(ROOM);
    let mut raw = Raw { from, to };
    raw.send(Frame::Accept(b"hi".to_vec()));
    let (connected, running) =
        connect(from_plugin, to_plugin, b"hello", Thing::new(host), error).expect("connected");
    assert_eq!(raw.next(), Frame::Hello(b"hello".to_vec()));
    assert_eq!(&connected.hello[..], b"hi");
    (connected.connection, running, raw)
}

fn raw_heph(plugin: &Arc<State>) -> (JoinHandle<Ended>, Raw) {
    let (to, from_heph) = stream(ROOM);
    let (to_heph, from) = stream(ROOM);
    let served = thread::spawn(move || serve::<ThingPlugin>(from_heph, to_heph));
    let mut raw = Raw { from, to };
    raw.send(Frame::Hello(hello(plugin).to_vec()));
    assert_eq!(raw.next(), Frame::Accept(b"Pipe".to_vec()));
    (served, raw)
}

// ---- Nobody waits for the other side to read.

/// Megabytes both ways at once, over streams that hold a kilobyte.
#[test]
fn both_sides_send_a_lot_at_once() {
    limit(|| {
        let pair = pair(1 << 10);
        pair.connection.peer().notify(LOG, b"");
        let sides = [
            (pair.connection.peer(), &pair.host),
            (pair.plugin.peer(), &pair.plugin),
        ];
        thread::scope(|s| {
            for (side, (peer, mine)) in sides.into_iter().enumerate() {
                for turn in 0..2_u8 {
                    s.spawn(move || {
                        let data = vec![side as u8 * 16 + turn; 1 << 20];
                        for _ in 0..3 {
                            let started = peer.start(ECHO, &data, mine.refs());
                            let called = peer.call(ECHO, &data, mine.refs()).expect("echo");
                            let started = block_on(started).expect("echo");
                            for reply in [called, started] {
                                assert!(reply.data[..] == data[..]);
                                assert_eq!(reply.refs.len(), 1);
                            }
                        }
                    });
                }
            }
        });
        pair.settle();
        pair.close();
    });
}

/// One-way ops return although nobody reads.
#[test]
fn notify_never_waits() {
    limit(|| {
        let host = Arc::default();
        let (connection, running, mut raw) = raw_plugin(&host);
        let data = vec![7; ROOM];
        for _ in 0..50 {
            connection.peer().notify(LOG, &data);
        }
        for _ in 0..50 {
            let (obj, op, data) = (0, LOG, data.clone());
            assert!(raw.next() == Frame::Notify { obj, op, data });
        }
        connection.close();
        assert_eq!(raw.next(), Frame::Close);
        drop(raw);
        assert_eq!(running.join(), Ended::Closed);
    });
}

// ---- Calls inside calls.

/// More futures than there are pollers, each of which waits right there for a
/// call back.
#[test]
fn a_poll_may_wait_for_a_call_back() {
    limit(|| {
        let pair = pair(ROOM);
        let peer = pair.connection.peer();
        let futures: Vec<_> = (0..40_u8)
            .map(|i| (i, peer.start(CALL_BACK, &[i], Refs::none())))
            .collect();
        for (i, future) in futures {
            let mut reply = block_on(future).expect("called back");
            assert_eq!(&reply.data[..], [i]);
            // The plugin's own object went to heph and back, and came here.
            reply.refs.take_remote(0).expect("a reference");
        }
        pair.settle();
        pair.close();
    });
}

/// A waker runs on the thread that reads. A call from there could never be
/// answered, so it fails, and what it carried is ended.
#[test]
fn a_call_from_a_waker_fails() {
    struct Calls(Peer, Arc<State>, Mutex<Option<Result<Message, Failure>>>);
    impl Wake for Calls {
        fn wake(self: Arc<Self>) {
            let got = self.0.call(ECHO, &[], self.1.refs());
            *self.2.lock().expect("whole") = Some(got);
        }
    }
    limit(|| {
        let pair = pair(ROOM);
        let peer = pair.connection.peer();
        let calls = Arc::new(Calls(peer, pair.host.clone(), Mutex::default()));
        let mut future = peer.start(GATE, &[], Refs::none());
        assert!(poll_once(&mut future, &Waker::from(calls.clone())).is_pending());
        pair.plugin.open_gate();
        eventually("the wake", || calls.2.lock().expect("whole").is_some());
        let got = calls.2.lock().expect("whole").take().expect("called");
        assert!(matches!(got, Err(Failure::Broken(_))), "{got:?}");
        block_on(future).expect("done");
        pair.settle();
        pair.close();
    });
}

// ---- Cancel and drop.

/// Dropped at once, a little later, or when the reply is there: whatever
/// crosses, every reference ends.
#[test]
fn a_drop_crosses_its_reply() {
    limit(|| {
        let pair = pair(ROOM);
        let peer = pair.connection.peer();
        for round in 0..400 {
            let mut future = peer.start([NEW, ECHO, BACK, HANG][round % 4], &[], pair.host.refs());
            if round % 3 == 0 {
                drop(poll_once(&mut future, Waker::noop()));
            }
            for _ in 0..round % 7 {
                thread::yield_now();
            }
            if round % 5 == 0 {
                future.cancel(b"");
            }
        }
        pair.settle();
        pair.close();
    });
}

/// The same, one step at a time.
#[test]
fn a_reply_after_a_drop_has_its_references_ended() {
    limit(|| {
        let host = Arc::default();
        let (connection, running, mut raw) = raw_plugin(&host);
        let peer = connection.peer();
        drop(peer.start(NEW, &[], host.refs()));
        let Frame::Start(ask) = raw.next() else {
            panic!("no start")
        };
        assert_eq!((ask.id, ask.refs.len()), (1, 1));
        assert_eq!(raw.next(), Frame::Drop { id: 1 });
        assert_eq!(host.things(), 2);
        raw.send(reply(1, 0, &[77, ask.refs[0] | GIVEN_BACK], b"late"));
        assert_eq!(raw.next(), Frame::Release { obj: 77 });
        eventually("heph's own object back", || host.things() == 1);

        // And one that had its reply already, which nobody polled for.
        let (count, waker) = counter();
        let mut future = peer.start(NEW, &[], Refs::none());
        assert!(poll_once(&mut future, &waker).is_pending());
        assert!(matches!(raw.next(), Frame::Start(_)));
        raw.send(reply(2, 1, &[78], &[]));
        eventually("a wake", || count.get() == 1);
        future.cancel(b"too late");
        drop(future);
        assert!(matches!(raw.next(), Frame::Cancel { id: 2, .. }));
        assert_eq!(raw.next(), Frame::Release { obj: 78 });

        connection.close();
        assert_eq!(raw.next(), Frame::Close);
        drop(raw);
        assert_eq!(running.join(), Ended::Closed);
        assert_eq!(host.things(), 0);
    });
}

/// A plugin gets the frames in any state of its futures, and answers each start
/// exactly once.
#[test]
fn every_start_gets_one_reply() {
    limit(|| {
        let plugin = Arc::default();
        let (served, mut raw) = raw_heph(&plugin);
        // Dropped while it waits.
        raw.send(Frame::Start(ask(1, HANG, &[7])));
        raw.send(Frame::Drop { id: 1 });
        assert_eq!(raw.next(), Frame::Release { obj: 7 });
        assert_eq!(raw.next(), reply(1, GONE, &[], &[]));
        // Cancelled twice, then dropped after its reply.
        raw.send(Frame::Start(ask(2, HANG, &[])));
        for why in [b"one", b"two"] {
            let why = why.to_vec();
            raw.send(Frame::Cancel { id: 2, why });
        }
        let Frame::Reply(stopped) = raw.next() else {
            panic!("no reply")
        };
        assert_eq!((stopped.id, stopped.status), (2, 1));
        assert!([&b"one"[..], b"two"].contains(&&stopped.data[..]));
        raw.send(Frame::Drop { id: 2 });
        let why = vec![];
        raw.send(Frame::Cancel { id: 2, why });
        // An object that does not exist.
        let mut wrong = ask(3, ECHO, &[8]);
        wrong.obj = 4711;
        raw.send(Frame::Start(wrong));
        assert_eq!(raw.next(), Frame::Release { obj: 8 });
        assert_eq!(raw.next(), reply(3, 3, &[], &[]));
        // Nothing more came for any of them.
        raw.send(Frame::Call(ask(4, ECHO, &[])));
        assert_eq!(raw.next(), reply(4, 0, &[], &[]));
        raw.send(Frame::Close);
        raw.ends();
        assert_eq!(served.join().expect("served"), Ended::Closed);
        assert_eq!(plugin.things(), 0);
    });
}

/// Nobody gets the reply of a one-way op, so what is in it is ended.
#[test]
fn a_one_way_ops_reply_is_ended() {
    limit(|| {
        let pair = pair(ROOM);
        pair.connection.peer().notify(NEW, &[]);
        pair.connection
            .peer()
            .call(ECHO, &[], Refs::none())
            .expect("echo");
        // Before the reply, since a stream's frames keep their order.
        assert_eq!(pair.plugin.things(), 1);
        pair.close();
    });
}

// ---- The other side dies.

/// The plugin's stream ends after any number of its bytes.
#[test]
fn the_stream_ends_in_the_middle_of_everything() {
    limit(|| {
        let frame = reply(1, 0, &[], b"payload");
        let whole = [&frame.head()[..], frame.data()].concat();
        for cut in 0..=whole.len() {
            let host = Arc::default();
            let (connection, running, mut raw) = raw_plugin(&host);
            let peer = connection.peer();
            let (count, waker) = counter();
            let mut first = peer.start(ECHO, &[], host.refs());
            assert!(poll_once(&mut first, &waker).is_pending());
            let second = peer.start(ECHO, &[], Refs::none());
            // The plugin has started something, too.
            assert!(matches!(raw.next(), Frame::Start(_)));
            raw.send(Frame::Start(ask(1, HANG, &[])));
            raw.bytes(&whole[..cut]);
            let caller = thread::spawn(move || peer.call(ECHO, &[], Refs::none()));
            assert!(matches!(raw.next(), Frame::Start(_)));
            assert!(matches!(raw.next(), Frame::Call(_)));
            drop(raw);

            assert!(is_gone(&caller.join().expect("called")), "cut at {cut}");
            assert!(is_gone(&block_on(second)));
            let first = block_on(first);
            match cut == whole.len() {
                // It came in time.
                true => assert_eq!(&first.expect("a reply").data[..], b"payload"),
                false => assert!(is_gone(&first), "cut at {cut}"),
            }
            assert_eq!(host.things(), 0, "every reference is void");
            assert!(is_gone(&peer.call(ECHO, &[], Refs::none())));
            assert!(is_gone(&block_on(peer.start(ECHO, &[], host.refs()))));
            peer.notify(LOG, b"nobody");
            let want = match cut {
                0 => Ended::Died,
                n if n == whole.len() => Ended::Died,
                _ => Ended::Broken("the stream ended inside a frame".to_string()),
            };
            assert_eq!(running.join(), want, "cut at {cut}");
            // Not before the link's threads are done: an answer can be read just
            // before the wake that tells of it.
            assert_eq!(count.get(), 1, "cut at {cut}");
            // Closing what is gone already is nothing.
            connection.close();
        }
    });
}

/// heph dies while the plugin serves it and calls it.
#[test]
fn the_plugin_ends_when_heph_dies() {
    limit(|| {
        let plugin = Arc::default();
        let (served, mut raw) = raw_heph(&plugin);
        raw.send(Frame::Start(ask(1, HANG, &[])));
        // Its poll waits for heph's reply, which never comes.
        raw.send(Frame::Start(ask(2, CALL_BACK, &[])));
        assert!(matches!(raw.next(), Frame::Call(_)));
        raw.send(Frame::Call(ask(3, NEW, &[])));
        assert!(matches!(raw.next(), Frame::Reply(_)));
        // Has an object of heph's, which it lets go of when it is dropped.
        raw.send(Frame::Start(ask(4, GATE, &[7])));
        eventually("a waiting poll", || plugin.at_gate() == 1);
        let own = plugin.peer().start(ECHO, &[], plugin.refs());
        assert!(matches!(raw.next(), Frame::Start(_)));
        drop(raw);
        assert_eq!(served.join().expect("served"), Ended::Died);
        assert!(is_gone(&block_on(own)));
        assert_eq!(plugin.things(), 0);
    });
}

/// A plugin that takes nothing any more may still have answered.
#[test]
fn a_reply_comes_through_although_the_plugin_stopped_reading() {
    limit(|| {
        let host = Arc::default();
        let (connection, running, mut raw) = raw_plugin(&host);
        let peer = connection.peer();
        let first = peer.start(ECHO, &[], Refs::none());
        assert!(matches!(raw.next(), Frame::Start(_)));
        let Raw { from, to } = raw;
        drop(from);
        let second = peer.start(ECHO, &vec![0; ROOM], Refs::none());
        let (_unused, from) = stream(1);
        raw = Raw { from, to };
        raw.send(reply(1, 0, &[], b"in time"));
        assert_eq!(&block_on(first).expect("a reply").data[..], b"in time");
        drop(raw);
        assert!(is_gone(&block_on(second)));
        assert_eq!(running.join(), Ended::Died);
        drop(connection);
    });
}

// ---- Close.

/// heph closes while calls of the plugin are open, and while its own ops were
/// just dropped.
#[test]
fn close_while_calls_are_open() {
    limit(|| {
        for round in 0..60 {
            let pair = pair(ROOM);
            let peer = pair.connection.peer();
            peer.notify(LOG, b"");
            let to_host = pair.plugin.peer();
            let dropped = peer.start(HANG, &[], pair.host.refs());
            let hangs = to_host.start(HANG, &[], pair.plugin.refs());
            let plugin = pair.plugin.clone();
            let calls = thread::spawn(move || {
                let mut done = 0;
                while to_host.call(ECHO, &[], plugin.refs()).is_ok() {
                    done += 1;
                }
                done
            });
            for _ in 0..round {
                thread::yield_now();
            }
            drop(dropped);
            pair.connection.close();
            pair.threads.join();
            assert!(is_gone(&block_on(hangs)));
            // Until it ends, it makes an object for each of its calls.
            calls.join().expect("it ends");
            assert_eq!((pair.host.things(), pair.plugin.things()), (0, 0));
        }
    });
}

/// The reply of the call that heph is serving goes before the close, which is
/// the last frame. What the plugin sends after it does not matter.
#[test]
fn close_goes_after_the_reply_of_a_served_call() {
    limit(|| {
        let host: Arc<State> = Arc::default();
        let (connection, running, mut raw) = raw_plugin(&host);
        connection.peer().notify(LOG, b"");
        assert!(matches!(raw.next(), Frame::Notify { .. }));
        *host.connection.lock().expect("whole") = Some(connection);
        raw.send(Frame::Start(ask(1, HANG, &[])));
        raw.send(Frame::Call(ask(2, CLOSE, &[])));
        // The one that hangs may have been told before.
        let mut frames = vec![raw.next(), raw.next()];
        if frames[1] != Frame::Close {
            frames.push(raw.next());
            assert_eq!(frames.remove(0), reply(1, GONE, &[], &[]));
        }
        assert_eq!(frames, [reply(2, 0, &[], &[]), Frame::Close]);
        raw.ends();
        assert_eq!(running.ended(), None, "the plugin has not ended its stream");
        raw.send(Frame::Call(ask(99, ECHO, &[1, 2, 3])));
        // More than the stream holds, so somebody has to read it.
        raw.bytes(&[b'?'; ROOM * 2]);
        drop(raw);
        assert_eq!(running.join(), Ended::Closed);
        assert_eq!(host.things(), 0);
    });
}

/// The plugin's own calls are over with the close, and then its stream.
#[test]
fn close_ends_the_plugins_calls() {
    limit(|| {
        let plugin = Arc::default();
        let (served, mut raw) = raw_heph(&plugin);
        raw.send(Frame::Notify {
            obj: 0,
            op: LOG,
            data: vec![],
        });
        let peer = plugin.peer();
        let started = peer.start(HANG, &[], plugin.refs());
        assert!(matches!(raw.next(), Frame::Start(_)));
        let called = thread::spawn(move || peer.call(ECHO, &[], Refs::none()));
        assert!(matches!(raw.next(), Frame::Call(_)));
        raw.send(Frame::Close);
        raw.ends();
        assert!(is_gone(&called.join().expect("called")));
        assert!(is_gone(&block_on(started)));
        assert_eq!(served.join().expect("served"), Ended::Closed);
        assert_eq!(plugin.things(), 0);
    });
}

// ---- Limits.

/// Whoever sends too much fails its own op. The connection goes on, and what the
/// message carried is ended.
#[test]
fn a_message_above_the_limit_is_not_sent() {
    limit(|| {
        let pair = pair(ROOM);
        let peer = pair.connection.peer();
        let limits = Limits::default();
        let large = vec![0; limits.data + 1];
        let what = "is larger than the frames";
        assert!(text(peer.call(ECHO, &large, pair.host.refs())).contains(what));
        assert!(text(block_on(peer.start(ECHO, &large, pair.host.refs()))).contains(what));
        assert_eq!(pair.connection.live_objects(), 0);
        peer.notify(LOG, &large);

        let mine = Thing::new(&pair.host);
        let many = (0..=limits.refs)
            .map(|_| Ref::Local(mine.clone()))
            .collect();
        assert!(text(peer.call(ECHO, &[], many)).contains(what));
        assert_eq!(Arc::strong_count(&mine), 1);
        drop(mine);

        let count = (limits.data + 1).to_le_bytes();
        assert!(text(peer.call(ZEROES, &count, Refs::none())).contains(what));
        assert!(text(block_on(peer.start(ZEROES, &count, Refs::none()))).contains(what));

        // The wish to stop arrives, without its reason.
        let mut hangs = peer.start(HANG, &[], Refs::none());
        hangs.cancel(&large);
        assert_eq!(text(block_on(hangs)), "");
        assert_eq!(pair.plugin.log.lock().expect("whole").len(), 0);
        pair.settle();
        pair.close();
    });
}

// ---- Frames that break the rules.

/// Each of them ends heph's end.
#[test]
fn heph_ends_at_a_broken_frame() {
    limit(|| {
        let early = Frame::Call(ask(1, ECHO, &[]));
        let cases: Vec<(&str, Vec<Frame>)> = vec![
            ("\"Hello, w\"", vec![]),
            ("ACCEPT frame came where", vec![Frame::Accept(vec![])]),
            ("HELLO frame came where", vec![Frame::Hello(vec![])]),
            ("CLOSE frame came where", vec![Frame::Close]),
            ("names the root", vec![Frame::Release { obj: 0 }]),
            ("has the id 2", vec![reply(2, 0, &[], &[])]),
            ("has the id 0", vec![reply(0, 0, &[], &[])]),
            (
                "has the id 1",
                vec![reply(1, 0, &[], &[]), reply(1, 0, &[], &[])],
            ),
            ("the id 2 came", vec![Frame::Start(ask(2, ECHO, &[]))]),
            ("the id 1 came", vec![early.clone(), early.clone()]),
        ];
        for (want, frames) in cases {
            let host = Arc::default();
            let (connection, running, mut raw) = raw_plugin(&host);
            let hangs = connection.peer().start(HANG, &[], host.refs());
            if frames.is_empty() {
                raw.bytes(b"Hello, world");
                drop(raw.to);
            } else {
                frames.into_iter().for_each(|frame| raw.send(frame));
            }
            let got = running.join();
            assert!(
                matches!(&got, Ended::Broken(why) if why.contains(want)),
                "{got:?} instead of {want}"
            );
            drop(hangs);
            assert_eq!(host.things(), 0);
            drop(connection);
        }

        let host = Arc::default();
        let (connection, running, mut raw) = raw_plugin(&host);
        raw.send(early);
        let Ended::Broken(why) = running.join() else {
            panic!("not broken")
        };
        assert_eq!(why, "a CALL frame came before heph's first call");
        raw.ends();
        drop(connection);
    });
}

/// And a plugin's.
#[test]
fn a_plugin_ends_at_a_broken_frame() {
    limit(|| {
        for (want, frame) in [
            ("HELLO frame came where", Frame::Hello(vec![])),
            ("REFUSE frame came where", Frame::Refuse(vec![])),
            ("has the id 1", reply(1, 0, &[], &[])),
            ("the id 9 came", Frame::Call(ask(9, ECHO, &[]))),
            ("names the root", Frame::Release { obj: 0 }),
        ] {
            let plugin = Arc::default();
            let (served, mut raw) = raw_heph(&plugin);
            raw.send(frame);
            raw.ends();
            let got = served.join().expect("served");
            assert!(
                matches!(&got, Ended::Broken(why) if why.contains(want)),
                "{got:?} instead of {want}"
            );
            assert_eq!(plugin.things(), 0);
        }
    });
}

// ---- The start.

/// What `connect` says to a plugin that sends `bytes` and ends.
fn connect_to(bytes: &[u8]) -> ConnectError {
    let host = Arc::default();
    let (to_plugin, _from) = stream(ROOM);
    let (mut to, from_plugin) = stream(ROOM);
    to.write_all(bytes).expect("written");
    drop(to);
    let got = connect(from_plugin, to_plugin, b"", Thing::new(&host), error);
    assert_eq!(host.things(), 0);
    got.expect_err("not connected")
}

#[test]
fn a_plugin_that_does_not_connect() {
    limit(|| {
        let bytes = |frame: Frame| [&frame.head()[..], frame.data()].concat();
        let refused = connect_to(&bytes(Frame::Refuse(b"no".to_vec())));
        assert!(matches!(refused, ConnectError::Refused { hello } if &hello[..] == b"no"));
        for (want, sent) in [
            ("ended before it answered", vec![]),
            ("\"Usage: p\"", b"Usage: plugin".to_vec()),
            ("is a CLOSE frame", bytes(Frame::Close)),
            ("ended inside a frame", vec![0xff, b'h', 1]),
        ] {
            let got = connect_to(&sent).to_string();
            assert!(got.contains(want), "{got} instead of {want}");
        }
        let (to, from) = stream(ROOM);
        let host = Arc::default();
        let large = vec![0; Limits::default().hello + 1];
        let got = connect(from, to, &large, Thing::new(&host), error);
        assert!(matches!(got, Err(ConnectError::Broken(_))));
    });
}

/// A program that prints more than the stream holds before it reads.
#[test]
fn a_program_that_prints_first_is_noticed() {
    limit(|| {
        let (to_plugin, _never_read) = stream(16);
        let (mut to, from_plugin) = stream(16);
        let prints = thread::spawn(move || drop(to.write_all(&[b'.'; 5000])));
        let host = Arc::default();
        let got = connect(from_plugin, to_plugin, &[0; 5000], Thing::new(&host), error);
        assert!(got.expect_err("broken").to_string().contains("........"));
        prints.join().expect("it was let go");
    });
}

#[test]
fn a_heph_that_does_not_connect() {
    limit(|| {
        struct Wordy;
        impl Plugin for Wordy {
            fn accept(_: &[u8], _: Link, _: PortFns) -> Answer {
                Answer {
                    hello: vec![0; Limits::default().hello + 1],
                    root: Some(Thing::new(&Arc::default())),
                }
            }
            fn refuse(why: &str) -> Vec<u8> {
                why.into()
            }
            fn error(text: &str) -> Vec<u8> {
                text.into()
            }
        }
        let refused = |serve: fn(In, Out) -> Ended| {
            let ((mut to, from), (out, mut answer)) = (stream(ROOM), stream(ROOM));
            to.write_all(&Frame::Hello(vec![]).head()).expect("written");
            assert_eq!(serve(from, out), Ended::Refused);
            let limits = Limits::default();
            let Frame::Refuse(why) = frame::read(&mut answer, &limits).expect("a frame") else {
                panic!("not refused")
            };
            String::from_utf8(why).expect("text")
        };
        assert!(refused(serve::<ThingPlugin>).contains("panicked while it was connecting"));
        assert!(refused(serve::<Wordy>).contains("hello is longer"));

        for (want, sent) in [
            (Ended::Died, vec![]),
            (
                Ended::Broken("its first frame is a CLOSE frame".to_string()),
                Frame::<Vec<u8>>::Close.head(),
            ),
        ] {
            let ((mut to, from), (out, _answer)) = (stream(ROOM), stream(ROOM));
            to.write_all(&sent).expect("written");
            drop(to);
            assert_eq!(serve::<ThingPlugin>(from, out), want);
        }
    });
}

/// A `Poll` that is over stays over.
#[test]
fn a_future_polled_after_its_answer_is_gone() {
    limit(|| {
        let pair = pair(ROOM);
        let mut future = pair.connection.peer().start(ECHO, &[], Refs::none());
        let (count, waker) = counter();
        if poll_once(&mut future, &waker).is_pending() {
            eventually("a wake", || count.get() == 1);
            assert!(poll_once(&mut future, &waker).is_ready());
        }
        let again = poll_once(&mut future, &waker);
        assert!(matches!(again, Poll::Ready(Err(Failure::Gone))));
        future.cancel(b"");
        drop(future);
        pair.close();
    });
}
