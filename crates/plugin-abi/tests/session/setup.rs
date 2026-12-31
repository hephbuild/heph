//! Two sides in one process, over the native link.

use super::session::{Answer, Arrived, Limits, Line, Own, Refs, Schema, cancel, error};
use super::{features, pb};
use plugin_abi::capi::Entry;
use plugin_abi::feature::{Feature, Features, Why};
use plugin_abi::link::{self, Connected, Connection, Object};
use plugin_abi::op::Arrived as _;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

/// Counts what each thread allocates.
struct Counting;

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
    static ROOT: RefCell<Option<Arc<dyn Object>>> = const { RefCell::new(None) };
}

// SAFETY: every call goes to `System` as it came; the counter is a `const` thread local without a
// destructor, so it never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.set(ALLOCATED.get() + 1);
        // SAFETY: the caller's promise about `layout` is `System`'s, too.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: `at` came from `alloc` above, so from `System`, with this layout.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

pub fn allocations<R>(f: impl FnOnce() -> R) -> (usize, R) {
    let before = ALLOCATED.get();
    let result = f();
    (ALLOCATED.get() - before, result)
}

pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

/// Is ready on the second poll, so the code after it runs outside the caller's `start`. Inside
/// `start`, a served op may not call the other side.
pub async fn polled_again() {
    let mut first = true;
    std::future::poll_fn(|_| match std::mem::take(&mut first) {
        true => Poll::Pending,
        false => Poll::Ready(()),
    })
    .await;
}

/// Names no op as `create`, so that a line without a handshake may use `create` like any other op.
pub static SCHEMA: Schema = Schema {
    create: 0,
    features: features::ALL,
    carries: |_, _| true,
    crosses: |_, _| true,
    write_error: error::write::<pb::Error>,
    write_heph_error: error::write::<pb::Error>,
    read_error: error::read::<pb::Error>,
    write_stop: cancel::write::<pb::Stop>,
    read_stop: cancel::read::<pb::Stop>,
};

pub fn without(off: &[&Feature]) -> Features {
    Features::new(features::ALL, |f| off.contains(&f).then_some(Why::Predates))
}

pub fn line_with(off: &[&Feature], limits: &Limits) -> Line {
    let number = features::NEWEST;
    Line::new(&SCHEMA, number, without(off), without(off), limits)
}

/// The line of two current builds that agreed on this number, with every feature that it has.
pub fn line_at(number: u32) -> Line {
    line_of(&SCHEMA, number)
}

pub fn line_of(schema: &'static Schema, number: u32) -> Line {
    let [sending, receiving] = [(); 2].map(|()| features_at(number));
    Line::new(schema, number, sending, receiving, &Limits::default())
}

pub fn features_at(number: u32) -> Features {
    Features::new(features::ALL, |f| {
        (f.since > number).then_some(Why::Predates)
    })
}

pub fn line() -> Line {
    line_with(&[], &Limits::default())
}

/// A plugin whose root is whatever [`connect`] was given on this thread.
struct Any;

impl link::Plugin for Any {
    fn accept(_: &[u8], _: link::Link, _: link::PortFns) -> link::Answer {
        let root = ROOT.take();
        let hello = Vec::new();
        link::Answer { hello, root }
    }
    fn refuse(why: &str) -> Vec<u8> {
        why.into()
    }
    fn error(text: &str) -> Vec<u8> {
        error::write_text::<pb::Error>(text)
    }
}

/// An open connection with these root objects.
pub fn connect(plugin: Arc<dyn Object>, heph: Arc<dyn Object>) -> Connection {
    ROOT.set(Some(plugin));
    let connected = Entry::of::<Any>().connect(&[], heph, error::write_text::<pb::Error>);
    let Connected { connection, .. } = connected.expect("a connection");
    connection
}

/// A root that serves nothing.
pub struct Nothing;
impl Object for Nothing {}

/// Makes objects, and counts how many of them are still held.
#[derive(Default)]
pub struct Objects(Arc<()>);

impl Objects {
    /// Serves nothing.
    pub fn own(&self, line: &Line) -> Own {
        self.serving(line, |arrived| arrived.unknown())
    }

    pub fn serving(
        &self,
        line: &Line,
        route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    ) -> Own {
        let held = self.0.clone();
        line.serve(move |arrived| {
            let _held = &held;
            route(arrived)
        })
    }

    pub fn refs(&self, line: &Line, count: usize) -> Refs {
        (0..count).map(|_| self.own(line)).collect()
    }

    /// Whatever holds the result is counted, too.
    pub fn hold(&self) -> Arc<()> {
        self.0.clone()
    }

    pub fn held(&self) -> usize {
        Arc::strong_count(&self.0) - 1
    }
}
