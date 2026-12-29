//! What a plugin connection does whatever carries it: each scenario runs over
//! the pipe and over the native link of one process.
//!
//! They promise less than `capi/tests.rs` in `plugin-abi`, which knows that the
//! native link does everything before a function returns. Over a pipe the end of
//! a reference arrives later, and so does a wish to cancel. So a scenario waits
//! for what the other side does on its own time, and first makes sure that it has
//! begun: a call comes back after everything that was sent before it has arrived.

use crate::kit::*;
use plugin_abi::link::*;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::task::Waker;
use std::thread;

type Connect = fn() -> Pair;

/// A test per link and scenario. One that is missing here is dead code, which
/// `lint` refuses.
macro_rules! over_each_link {
    ($($scenario:ident,)*) => {
        mod pipe {
            $(#[test]
            fn $scenario() {
                crate::kit::limit(|| super::$scenario(|| crate::kit::pair(64 << 10)));
            })*
        }
        mod native {
            $(#[test]
            fn $scenario() {
                crate::kit::limit(|| super::$scenario(crate::kit::native));
            })*
        }
    };
}

over_each_link! {
    own_reference_given_back_is_the_very_object,
    own_ready_reply_never_polled_passes_nothing,
    own_object_is_freed_at_its_last_reference,
    own_reference_that_is_kept_outlives_its_call,
    own_reference_of_another_connection_is_refused,
    status_each_is_a_failure_of_its_own,
    order_is_that_of_the_sender,
    future_pending_then_woken,
    future_wakes_the_newest_waker,
    future_cancelled_before_the_first_poll_and_twice,
    future_pending_wakes_at_close,
    future_dropped_before_and_after_completion,
    future_wake_carries_what_was_written,
    connection_two_at_once_are_independent,
    connection_closed_before_any_call,
    connection_closes_after_the_last_future,
    connection_closed_inside_a_plugins_call,
    connection_close_races_with_both_sides,
    reentry_poll_may_call_back,
    reentry_call_may_only_notify,
    panic_in_an_op_or_a_poll_is_an_error,
    panic_in_a_release_stays_on_its_side,
    panic_in_a_waker_stays_on_its_side,
}

/// Everything sent to the plugin before this has arrived there.
#[track_caller]
fn sync(peer: Peer) {
    peer.call(ECHO, &[], Refs::none()).expect("an echo");
}

// ---- Ownership.

/// An echo of heph's own reference gives it back, and its owner finds the very
/// object again.
fn own_reference_given_back_is_the_very_object(connect: Connect) {
    let pair = connect();
    let mine = Thing::new(&pair.host);
    let refs = Refs::from([Ref::Local(mine.clone())]);
    let mut reply = pair.connection.peer().call(ECHO, &[], refs).expect("echo");
    let back: Arc<dyn Any + Send + Sync> = reply.refs.take_local(0).expect("mine");
    let back = back.downcast::<Thing>().expect("a thing");
    assert!(Arc::ptr_eq(&back, &mine));
    assert_eq!(pair.connection.live_objects(), 0);
    drop((back, mine));
    pair.close();
}

fn own_ready_reply_never_polled_passes_nothing(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    drop(peer.start(NEW, &[], pair.host.refs()));
    sync(peer);
    pair.settle();
    pair.close();
}

/// Objects live until the last reference ends or the connection closes.
fn own_object_is_freed_at_its_last_reference(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    let (thing, other) = (new_thing(peer), new_thing(peer));
    assert_eq!(pair.plugin.things(), 3);
    // A started future keeps it alive by itself.
    let future = thing.start(GATE, b"x", Refs::none());
    drop(thing);
    sync(peer);
    assert_eq!(pair.plugin.things(), 3);
    pair.plugin.open_gate();
    block_on(future).expect("done");
    eventually("its end", || pair.plugin.things() == 2);
    pair.close();
    assert!(is_gone(&other.call(ECHO, &[], Refs::none())));
}

/// The plugin keeps heph's object and uses it after the call that brought it.
fn own_reference_that_is_kept_outlives_its_call(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    peer.call(KEEP, &[], pair.host.refs()).expect("kept");
    assert_eq!(pair.connection.live_objects(), 1);
    let kept = pair.plugin.kept.lock().expect("whole").pop();
    let kept = kept.expect("heph's object");
    let reply = kept.call(ECHO, b"still here", Refs::none()).expect("alive");
    assert_eq!(&reply.data[..], b"still here");
    drop(kept);
    pair.settle();

    // One that it still has at the close is void then.
    peer.call(KEEP, &[], pair.host.refs()).expect("kept");
    let plugin = pair.plugin.clone();
    pair.close();
    let kept = plugin.kept.lock().expect("whole").pop();
    let kept = kept.expect("heph's object");
    assert!(is_gone(&kept.call(ECHO, &[], Refs::none())));
}

/// A reference of another connection is refused before anything passes.
fn own_reference_of_another_connection_is_refused(connect: Connect) {
    let (one, two) = (connect(), connect());
    let foreign = new_thing(one.connection.peer());
    let refs = Refs::from([Ref::Local(Thing::new(&two.host)), Ref::Remote(foreign)]);
    let got = two.connection.peer().call(KEEP, &[], refs);
    assert!(matches!(got, Err(Failure::BadRef)), "{got:?}");
    // Both are ended.
    one.settle();
    two.settle();
    one.close();
    two.close();
}

// ---- Statuses.

fn status_each_is_a_failure_of_its_own(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    let both = |op: u32| {
        let refs = || pair.host.refs();
        [
            peer.call(op, b"data", refs()),
            block_on(peer.start(op, b"data", refs())),
        ]
    };
    for got in both(ECHO) {
        assert_eq!(&got.expect("ok").data[..], b"data");
    }
    for got in both(999) {
        assert!(matches!(got, Err(Failure::NoSuchOp)), "{got:?}");
    }
    let mut hangs = peer.start(HANG, &[], pair.host.refs());
    hangs.cancel(b"why");
    assert_eq!(text(block_on(hangs)), "why");
    pair.settle();
    pair.close();
    for got in [
        peer.call(ECHO, &[], Refs::none()),
        block_on(peer.start(ECHO, &[], Refs::none())),
    ] {
        assert!(is_gone(&got), "{got:?}");
    }
}

/// One-way ops arrive in their order, and before a call that follows them.
fn order_is_that_of_the_sender(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    let lines: Vec<String> = (0..300).map(|line| line.to_string()).collect();
    for line in &lines {
        peer.notify(LOG, line.as_bytes());
    }
    sync(peer);
    assert_eq!(*pair.plugin.log.lock().expect("whole"), lines);
    pair.close();
}

// ---- Futures and wakers.

fn future_pending_then_woken(connect: Connect) {
    let pair = connect();
    let future = pair.connection.peer().start(GATE, b"late", Refs::none());
    let plugin = pair.plugin.clone();
    let opens = thread::spawn(move || {
        eventually("a waiting poll", || plugin.at_gate() == 1);
        plugin.open_gate();
    });
    assert_eq!(&block_on(future).expect("done").data[..], b"late");
    opens.join().expect("opened");
    pair.close();
}

/// A poll without a wake, and a newer waker in place of an older one.
fn future_wakes_the_newest_waker(connect: Connect) {
    let pair = connect();
    let mut future = pair.connection.peer().start(GATE, &[], Refs::none());
    let ((old, old_waker), (new, new_waker)) = (counter(), counter());
    assert!(poll_once(&mut future, &old_waker).is_pending());
    assert!(poll_once(&mut future, &new_waker).is_pending(), "no wake");
    drop(old_waker);
    assert_eq!(Arc::strong_count(&old), 1, "the old clones are ended");
    pair.plugin.open_gate();
    eventually("a wake", || new.get() == 1);
    assert_eq!(old.get(), 0);
    assert!(poll_once(&mut future, &new_waker).is_ready());
    drop((future, new_waker));
    eventually("the end of every clone", || Arc::strong_count(&new) == 1);
    assert_eq!(new.get(), 1);
    pair.close();
}

fn future_cancelled_before_the_first_poll_and_twice(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    let mut early = peer.start(HANG, &[], Refs::none());
    early.cancel(b"early");
    assert_eq!(text(block_on(early)), "early");

    let mut twice = peer.start(HANG, &[], Refs::none());
    let (count, waker) = counter();
    assert!(poll_once(&mut twice, &waker).is_pending());
    // Nothing but the wish to stop makes the plugin poll it again.
    eventually("its first poll", || pair.plugin.hangs.load(SeqCst) == 2);
    twice.cancel(b"one");
    eventually("the wake of a stop", || count.get() == 1);
    twice.cancel(b"two");
    // Over the pipe the answer to the first may be here already.
    let why = text(block_on(&mut twice));
    assert!(["one", "two"].contains(&why.as_str()), "{why}");
    assert!(is_gone(&block_on(&mut twice)), "polled after its answer");
    pair.close();
}

/// A future of heph that the plugin still holds is woken by the close and says
/// `GONE`; so does one that is polled for the first time after it.
fn future_pending_wakes_at_close(connect: Connect) {
    let pair = connect();
    pair.connection.peer().notify(LOG, b"");
    let to_host = pair.plugin.peer();
    let mut pending = to_host.start(HANG, &[], pair.plugin.refs());
    let unpolled = to_host.start(HANG, &[], pair.plugin.refs());
    let (count, waker) = counter();
    assert!(poll_once(&mut pending, &waker).is_pending());
    pair.close();
    assert_eq!(count.get(), 1);
    assert!(is_gone(&block_on(pending)));
    assert!(is_gone(&block_on(unpolled)));
    drop(waker);
    assert_eq!(Arc::strong_count(&count), 1, "every clone is ended");
}

fn future_dropped_before_and_after_completion(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    let (count, waker) = counter();
    let mut abandoned = peer.start(GATE, &[], pair.host.refs());
    assert!(poll_once(&mut abandoned, &waker).is_pending());
    eventually("a waiting poll", || pair.plugin.at_gate() == 1);
    drop(abandoned);
    // The object kept a waker, as an op's own thread would. It still works.
    pair.plugin.open_gate();
    let mut done = peer.start(NEW, &[], pair.host.refs());
    eventually("a reply", || poll_once(&mut done, &waker).is_ready());
    drop((done, waker));
    eventually("the end of every waker", || Arc::strong_count(&count) == 1);
    pair.settle();
    pair.close();
}

/// What the waking thread wrote is seen by the poll that follows. Only the wake
/// can carry it, which the thread checker sees better than this does.
fn future_wake_carries_what_was_written(connect: Connect) {
    let pair = connect();
    for _ in 0..200 {
        let future = pair.connection.peer().start(WRITTEN, &[], Refs::none());
        assert_eq!(&block_on(future).expect("written").data[..], b"written");
    }
    pair.close();
}

// ---- Connections and re-entry.

fn connection_two_at_once_are_independent(connect: Connect) {
    let (one, two) = (connect(), connect());
    let (a, b) = (
        new_thing(one.connection.peer()),
        new_thing(two.connection.peer()),
    );
    one.close();
    assert_eq!(two.plugin.things(), 2);
    assert!(is_gone(&a.call(ECHO, &[], Refs::none())));
    let on = b.call(ECHO, b"on", Refs::none()).expect("on");
    assert_eq!(&on.data[..], b"on");
    drop(b);
    two.settle();
    two.close();
}

fn connection_closed_before_any_call(connect: Connect) {
    connect().close();
}

/// The close waits for the last future, which still gets its answer.
fn connection_closes_after_the_last_future(connect: Connect) {
    let Pair {
        connection,
        host,
        plugin,
        threads,
    } = connect();
    let peer = connection.peer();
    let held = new_thing(peer);
    let future = peer.start(GATE, b"last", host.refs());
    sync(peer);
    connection.close();
    assert!(is_gone(&peer.call(ECHO, &[], Refs::none())));
    // Nothing has ended, but for what heph gives up itself.
    assert_eq!(plugin.things(), 2);
    drop(held);
    eventually("the end of a reference", || plugin.things() == 1);
    plugin.open_gate();
    assert_eq!(&block_on(future).expect("in time").data[..], b"last");
    threads.join();
    assert_eq!((host.things(), plugin.things()), (0, 0));
}

/// The close comes from inside a call that the plugin is making.
fn connection_closed_inside_a_plugins_call(connect: Connect) {
    let Pair {
        connection,
        host,
        plugin,
        threads,
    } = connect();
    connection.peer().notify(LOG, b"");
    *host.connection.lock().expect("whole") = Some(connection);
    let to_host = plugin.peer();
    to_host
        .call(CLOSE, &[], plugin.refs())
        .expect("it finishes");
    threads.join();
    assert_eq!((host.things(), plugin.things()), (0, 0));
    assert!(is_gone(&to_host.call(ECHO, &[], Refs::none())));
}

/// The plugin's threads and heph's use the connection while it closes.
fn connection_close_races_with_both_sides(connect: Connect) {
    for round in 0..60 {
        let Pair {
            connection,
            host,
            plugin,
            threads,
        } = connect();
        connection.peer().notify(LOG, b"");
        let (to_host, to_plugin) = (plugin.peer(), connection.peer());
        let sides = [(to_host, &plugin), (to_plugin, &host)];
        thread::scope(|s| {
            for (peer, mine) in sides.into_iter().chain(sides) {
                s.spawn(move || {
                    let mut held = Vec::new();
                    for turn in 0..40 {
                        let refs = mine.refs();
                        match turn % 4 {
                            0 => held.extend(peer.call(NEW, &[], refs).map(|r| r.refs).ok()),
                            1 => drop(peer.call(ECHO, &[], refs)),
                            2 => {
                                let mut future = peer.start(HANG, &[], refs);
                                drop(poll_once(&mut future, Waker::noop()));
                            }
                            _ => drop(held.pop()),
                        }
                    }
                });
            }
            for _ in 0..round % 20 {
                thread::yield_now();
            }
            connection.close();
        });
        threads.join();
        assert_eq!((host.things(), plugin.things()), (0, 0), "round {round}");
    }
}

/// A plugin's future may use everything on heph's side, heph's reply included.
fn reentry_poll_may_call_back(connect: Connect) {
    let pair = connect();
    let future = pair.connection.peer().start(BACK, b"round", Refs::none());
    let reply = block_on(future).expect("back");
    assert_eq!((&reply.data[..], reply.refs.len()), (&b"round"[..], 1));
    drop(reply);
    pair.settle();
    pair.close();
}

/// A one-way op may be sent from inside a `call`; an op with a reply may not,
/// and debug builds say so.
fn reentry_call_may_only_notify(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    peer.call(NOTIFY_BACK, b"line", Refs::none()).expect("ok");
    assert_eq!(*pair.host.log.lock().expect("whole"), ["line"]);
    if cfg!(debug_assertions) {
        let error = text(peer.call(CALL_INSIDE, &[], Refs::none()));
        assert!(error.contains("only one-way ops"), "{error}");
        sync(peer);
    }
    pair.close();
}

// ---- Panics.

fn panic_in_an_op_or_a_poll_is_an_error(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    let refs = || pair.host.refs();
    assert_eq!(text(peer.call(PANIC, &[], refs())), "error: in a call");
    let started = |op| text(block_on(peer.start(op, &[], refs())));
    assert_eq!(started(PANIC), "error: in a call");
    assert_eq!(started(PANIC_LATER), "error: in a poll");
    pair.settle();
    pair.close();
}

fn panic_in_a_release_stays_on_its_side(connect: Connect) {
    let pair = connect();
    let peer = pair.connection.peer();
    let make = || peer.call(PANICKY, &[], Refs::none()).expect("made");
    let kept = make();
    drop(make());
    eventually("a panic", || pair.plugin.panics.load(SeqCst) == 1);
    sync(peer);
    let plugin = pair.plugin.clone();
    pair.close();
    assert_eq!(plugin.panics.load(SeqCst), 2, "one more at the close");
    drop(kept);
}

fn panic_in_a_waker_stays_on_its_side(connect: Connect) {
    struct Bad;
    impl std::task::Wake for Bad {
        #[expect(clippy::panic, reason = "what the test is about")]
        fn wake(self: Arc<Self>) {
            panic!("in a waker");
        }
    }
    let pair = connect();
    let mut future = pair.connection.peer().start(GATE, &[], Refs::none());
    assert!(poll_once(&mut future, &Waker::from(Arc::new(Bad))).is_pending());
    pair.plugin.open_gate();
    block_on(future).expect("done");
    pair.close();
}
