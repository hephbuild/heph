//! Ops that nobody waits for.

use super::ops::executor::op::NoteDep;
use super::ops::heph::op::Log;
use super::ops::{executor, heph};
use super::pb;
use super::session::{Answer, Arrived, Limits, Line};
use super::setup::{Nothing, allocations, connect, line, line_with};
use plugin_abi::link::Connection;
use plugin_abi::op::Arrived as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

fn text(text: &str) -> pb::LogRequestView<'_> {
    pb::LogRequestView {
        text: Some(text),
        ..Default::default()
    }
}

/// A connection to a root on `receiving` that serves `route`, and a handle on `sending` that logs to
/// it.
fn logger(
    sending: &Line,
    receiving: &Line,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> (Connection, heph::Handle) {
    let connection = connect(receiving.serve(route).into_object(), Arc::new(Nothing));
    let log = heph::Handle::new(sending.root(connection.peer()));
    (connection, log)
}

#[test]
fn a_one_way_op_is_served_on_the_senders_thread() {
    let seen = Arc::new(Mutex::new(Vec::<(String, ThreadId)>::new()));
    let served = seen.clone();
    let (_open, log) = logger(&line(), &line(), move |arrived| {
        arrived.notify::<Log>(|request, _| {
            let text = request.text.unwrap_or_default().to_owned();
            let mut served = served.lock().expect("unpoisoned");
            served.push((text, std::thread::current().id()));
        })
    });
    log.log(text("here")).expect("sent");
    let there = std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            log.log(text("there")).expect("sent");
            std::thread::current().id()
        });
        sender.join().expect("no panic")
    });
    let here = std::thread::current().id();
    let expected = [("here".to_owned(), here), ("there".to_owned(), there)];
    assert_eq!(*seen.lock().expect("unpoisoned"), expected);
}

#[test]
fn a_one_way_op_allocates_nothing() {
    let (_open, log) = logger(&line(), &line(), |arrived| arrived.notify::<Log>(|_, _| ()));
    // The first op makes the buffer, so it is not counted.
    log.log(text("a line")).expect("sent");
    let (count, sent) = allocations(|| log.log(text("a line")));
    sent.expect("sent");
    assert_eq!(count, 0);
}

/// heph searches each event that it sends to a hook for texts that can contain a secret. Nearly no
/// event has such a text, so the search must not allocate.
#[test]
fn an_event_without_words_has_no_text_to_blank() {
    use hcore::events::{BuildEvent, BuildEventKind as Kind};
    use plugin_abi::convert::event::{event_to_pb, texts_mut};
    let addr = || "//a:b".to_owned();
    let ends = |error| Kind::ExecuteEnd {
        addr: addr(),
        error,
    };
    for kind in [
        Kind::ResultStart { addr: addr() },
        ends(None),
        ends(Some("words that do not cross".to_owned())),
        Kind::LocalCacheHit { addr: addr() },
    ] {
        let event = BuildEvent {
            at_unix_ms: 1,
            kind,
            fetch: None,
        };
        let mut sent = event_to_pb(&event).expect("it is sent");
        let (count, texts) = allocations(|| texts_mut(&mut sent).len());
        assert_eq!((count, texts), (0, 0), "{event:?}");
    }
}

/// A handler of a call may not send a `call`, but it may send a one-way op. That op must not use the
/// buffer that still holds the request of the call.
#[test]
fn a_one_way_op_is_sent_from_inside_a_served_call() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let served = lines.clone();
    let heph = line().serve(move |arrived| {
        arrived.notify::<Log>(|request, _| {
            let mut served = served.lock().expect("unpoisoned");
            served.push(request.text.unwrap_or_default().to_owned());
        })
    });
    let plugin = line().serve(|arrived| {
        arrived.call::<NoteDep>(|request, cx| {
            let log = heph::Handle::new(cx.peer());
            log.log(text("a longer line than the name"))?;
            // The one-way op did not change the request.
            log.log(text(request.addr.name.unwrap_or_default()))?;
            Ok(pb::NoteDepReply::default())
        })
    });
    let connection = connect(plugin.into_object(), heph.into_object());
    let addr = pb::AddrView {
        name: Some("name"),
        ..Default::default()
    };
    let request = pb::NoteDepRequestView {
        addr: addr.into(),
        ..Default::default()
    };
    let deps = executor::Handle::new(line().root(connection.peer()));
    deps.note_dep(request).expect("a reply");
    let lines = lines.lock().expect("unpoisoned");
    assert_eq!(*lines, ["a longer line than the name", "name"]);
}

/// The sender gets an error for a one-way op that is too long. If it ignores the error, only that
/// message is lost.
#[test]
fn oversize_one_way_is_counted() {
    let strict = Limits {
        message: 16,
        ..Limits::default()
    };
    let sending = line_with(&[], &strict);
    let arrived = Arc::new(AtomicU32::new(0));
    let served = arrived.clone();
    let (_open, log) = logger(&sending, &line(), move |arrived| {
        served.fetch_add(1, Ordering::Relaxed);
        arrived.notify::<Log>(|_, _| ())
    });
    log.log(text("14 bytes long.")).expect("16 with its tag");
    assert_eq!(sending.unsent(), 0);
    let error = log.log(text("15 bytes long..")).expect_err("one too many");
    assert!(format!("{error:#}").starts_with("sending heph.log: "));
    assert_eq!((sending.unsent(), arrived.load(Ordering::Relaxed)), (1, 1));
    log.log(text("a line")).expect("the next one is sent");
    assert_eq!((sending.unsent(), arrived.load(Ordering::Relaxed)), (1, 2));
}

/// The receiving side counts the ops that it could not serve, because the sender cannot know.
#[test]
fn a_one_way_op_that_is_not_served_is_counted() {
    let receiving = line_with(
        &[],
        &Limits {
            message: 16,
            ..Limits::default()
        },
    );
    let sending = line();
    let (_open, log) = logger(&sending, &receiving, |arrived| {
        arrived.notify::<Log>(|request, _| {
            assert_ne!(request.text, Some("panic"), "a bug in the handler");
        })
    });
    log.log(text("a line")).expect("sent");
    assert_eq!(receiving.unserved(), 0);
    log.log(text("panic")).expect("the panic stays there");
    assert_eq!(receiving.unserved(), 1);
    log.log(text("a line that is too long")).expect("sent");
    assert_eq!(receiving.unserved(), 2);
    log.log(text("a line")).expect("sent");
    assert_eq!((receiving.unserved(), sending.unsent()), (2, 0));
}

/// A one-way op that is sent after the close is lost without an error, like one that is on its way when
/// the connection closes.
#[test]
fn a_one_way_op_after_the_close_is_lost() {
    let sending = line();
    let (open, log) = logger(&sending, &line(), |arrived| {
        arrived.notify::<Log>(|_, _| panic!("it was served"))
    });
    open.close();
    log.log(text("a line")).expect("no failure of the sender's");
    assert_eq!(sending.unsent(), 0);
}
