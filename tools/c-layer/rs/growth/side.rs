//! Either side of a connection, as a library: a plugin, and a heph that drives
//! one through every step and writes down what it saw. `capi::growth_tests`
//! builds it with `rustc`, once as it is and once with `--cfg grown`, against
//! `heph_plugin_2.h`. All but the tables is the real `capi` and `link`.
//!
//! `../../c/growth/side.c` is the same in C and C++, and writes the same.

#[path = "../../../../crates/plugin-abi/src/link/mod.rs"]
pub mod link;

pub mod capi;
#[path = "../guard.rs"]
mod guard;

use capi::raw::*;
use link::*;
use std::ffi::{CStr, c_char};
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Wake, Waker};

const ECHO: u32 = 1;
const TWICE: u32 = 2; // pending once, then "done"
const READ: u32 = 3; // reads the descriptor it is given
const FD: u32 = 100; // never crosses

static VARIANT: OnceLock<String> = OnceLock::new();

/// Which odd side this is, or "".
fn variant() -> &'static str {
    VARIANT.get().expect("set first")
}

/// # Safety
/// `name` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn side_variant(name: *const c_char) {
    // SAFETY: the caller's promise.
    let name = unsafe { CStr::from_ptr(name) };
    VARIANT.set(name.to_str().unwrap().into()).expect("once");
}

/// The highest protocol number, and then the features this side provides. Only
/// "is the feature on" matters here; the real hello is the protocol's.
fn hello(end: wire::End) -> Vec<u8> {
    let provides = end == wire::End::Heph || matches!(variant(), "provides" | "hollow");
    match (cfg!(grown), provides) {
        (true, true) => b"\x02fd".to_vec(),
        (true, false) => b"\x02".to_vec(),
        (false, _) => b"\x01".to_vec(),
    }
}

/// The feature `fd` of the side that said `provider`. It came with number 2.
fn fd_is_on(provider: &[u8], other: &[u8]) -> bool {
    provider[0].min(other[0]) >= 2 && &provider[1..] == b"fd"
}

/// The check that is left to the layer above the links: a feature is on, and its
/// function is missing.
#[cfg(grown)]
fn broken(on: bool, functions: PortFns) -> bool {
    on && !functions.has(PortFn::Fd)
}
#[cfg(not(grown))]
fn broken(_: bool, _: PortFns) -> bool {
    false
}

/// The other side's port, for what the links do not use themselves.
static PEER: Mutex<Option<Port>> = Mutex::new(None);
#[derive(Clone, Copy)]
struct Port(HephPort);
// SAFETY: any port function may be called from any thread.
unsafe impl Send for Port {}

fn peer() -> HephPort {
    PEER.lock().unwrap().expect("connected").0
}

/// The function `fd` of a port, if it has one.
#[cfg(grown)]
fn fd_of(port: HephPort) -> Option<unsafe extern "C" fn(*mut std::ffi::c_void, u64) -> i32> {
    if variant() == "broken-port" {
        // The mistake that the rules forbid: no look at `size`.
        // SAFETY: none.
        return unsafe { (&raw const (*port.vt).fd).read() };
    }
    // SAFETY: a live table that starts with its size.
    unsafe { capi_member!(HephPortVt, port.vt, fd) }.flatten()
}

// ---- The plugin.

struct SidePlugin;
impl Plugin for SidePlugin {
    fn accept(heph: &[u8], _: Link, functions: PortFns) -> Answer {
        let hello = hello(wire::End::Plugin);
        let fd = fd_is_on(heph, &hello);
        if broken(fd, functions) {
            return Answer {
                hello: b"heph has no fd".to_vec(),
                root: None,
            };
        }
        Answer {
            hello,
            root: Some(Arc::new(Root { fd })),
        }
    }
    fn refuse(why: &str) -> Vec<u8> {
        why.into()
    }
    fn error(text: &str) -> Vec<u8> {
        text.into()
    }
}

struct Root {
    fd: bool,
}
impl Object for Root {
    fn call(&self, op: u32, request: Request<'_>, _: Peer) -> Outcome {
        match op {
            ECHO => Ok(request.data.to_vec().into()),
            READ if self.fd || variant() == "broken-port" => Ok(read(request.refs).into()),
            READ => {
                assert!(request.refs.is_empty());
                Ok(b"the older way".to_vec().into())
            }
            _ => Err(Refusal::NoSuchOp),
        }
    }

    fn start(self: Arc<Self>, op: u32, _: Request<'_>, _: &Start) -> Started {
        match op {
            TWICE => Started::future(Twice(false)),
            _ => Refusal::NoSuchOp.into(),
        }
    }
}

/// What heph's descriptor says.
#[cfg(grown)]
fn read(mut refs: Refs) -> Vec<u8> {
    let fd = fd_of(peer()).expect("the feature is on");
    let object = refs.take_remote(0).expect("a descriptor");
    // SAFETY: `fd` may be called wherever `release` may, and the object is still
    // held. The new descriptor is the caller's.
    let fd = unsafe { OwnedFd::from_raw_fd(fd(peer().ctx, object.id)) };
    let text = std::io::read_to_string(std::fs::File::from(fd));
    text.unwrap().into_bytes()
}
#[cfg(not(grown))]
fn read(_: Refs) -> Vec<u8> {
    unreachable!()
}

struct Twice(bool);
impl Future for Twice {
    type Output = Outcome;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Outcome> {
        if std::mem::replace(&mut self.0, true) {
            return Poll::Ready(Ok(b"done".to_vec().into()));
        }
        cx.waker().clone().wake();
        Poll::Pending
    }
}

/// # Safety
/// As the header has it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn heph_plugin_connect(
    hello: *const HephMsg,
    host: HephPort,
    reply: *mut HephMsg,
    plugin: *mut HephPort,
) -> i32 {
    *PEER.lock().unwrap() = Some(Port(host));
    // SAFETY: the same contract, passed on.
    unsafe { capi::accept::<SidePlugin>(hello, host, reply, plugin) }
}

// ---- heph.

struct Heph;
impl Object for Heph {}

/// The read end of a pipe.
struct File(OwnedFd);
impl Object for File {
    fn call(&self, op: u32, _: Request<'_>, _: Peer) -> Outcome {
        assert_eq!(op, FD);
        let copy = self.0.try_clone().unwrap().into_raw_fd();
        Ok(copy.to_ne_bytes().to_vec().into())
    }
}

#[derive(Default)]
struct Counter(AtomicU32);
impl Wake for Counter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, SeqCst);
    }
}

static ENTRY: OnceLock<HephPluginConnect> = OnceLock::new();

/// The plugin's entry, but that its port is written down.
unsafe extern "C" fn spy(
    hello: *const HephMsg,
    host: HephPort,
    reply: *mut HephMsg,
    plugin: *mut HephPort,
) -> i32 {
    let entry = ENTRY.get().expect("set first");
    // SAFETY: the same contract, passed on. The port is written with 0 only.
    unsafe {
        let status = entry(hello, host, reply, plugin);
        if status == 0 {
            *PEER.lock().unwrap() = Some(Port(*plugin));
        }
        status
    }
}

/// Runs every step against a plugin's entry. 0: all of them; 3: no connection.
///
/// # Safety
/// `entry` is one of these two headers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn side_host(entry: HephPluginConnect) -> i32 {
    ENTRY.set(entry).expect("once");
    // SAFETY: the caller's promise.
    let entry = unsafe { capi::Entry::new(spy) };
    let mine = hello(wire::End::Heph);
    let connected = entry.connect(&mine, Arc::new(Heph), |text| text.into());
    let Connected { connection, hello } = match connected {
        Ok(connected) => connected,
        Err(ConnectError::Refused { hello }) => {
            eprintln!("refused: {}", String::from_utf8_lossy(&hello));
            return 3;
        }
        Err(ConnectError::Broken(why)) => {
            eprintln!("broken: {why}");
            return 3;
        }
    };
    if broken(fd_is_on(&hello, &mine), connection.functions()) {
        eprintln!("broken: the plugin has no fd");
        return 3;
    }
    let plugin = connection.peer();
    eprintln!("connected");
    #[cfg(grown)]
    {
        let fd = fd_of(peer()).is_some();
        eprintln!("fd in the plugin's port: {fd}");
        assert_eq!(fd, connection.functions().has(PortFn::Fd));
    }

    let echo = plugin.call(ECHO, b"ping", Refs::none()).expect("echo");
    eprintln!("echo: {}", String::from_utf8_lossy(&echo.data));
    let unknown = plugin.call(99, &[], Refs::none());
    assert!(matches!(unknown, Err(Failure::NoSuchOp)), "{unknown:?}");
    eprintln!("no such op");

    let counter = Arc::new(Counter::default());
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    let mut twice = plugin.start(TWICE, &[], Refs::none());
    assert!(Pin::new(&mut twice).poll(&mut cx).is_pending());
    eprintln!("pending, woken {}", counter.0.load(SeqCst));
    #[cfg(grown)]
    eprintln!("wake_many: {}", capi::tables::MANY.load(SeqCst));
    let Poll::Ready(Ok(done)) = Pin::new(&mut twice).poll(&mut cx) else {
        panic!("not ready");
    };
    drop(twice);
    eprintln!("ready: {}", String::from_utf8_lossy(&done.data));
    #[cfg(grown)]
    eprintln!("progress: {:?}", progress(peer()));

    let (file, mut end) = std::io::pipe().unwrap();
    std::io::Write::write_all(&mut end, b"hello-fd").unwrap();
    drop(end);
    let file: Arc<dyn Object> = Arc::new(File(file.into()));
    let refs = match fd_is_on(&mine, &hello) {
        true => Refs::from([Ref::Local(file)]),
        false => Refs::none(),
    };
    let read = plugin.call(READ, &[], refs).expect("read");
    let read = String::from_utf8_lossy(&read.data).into_owned();
    eprintln!("read: {read}, held {}", connection.live_objects());

    drop(connection);
    let after = plugin.call(ECHO, &[], Refs::none());
    assert!(matches!(after, Err(Failure::Gone)), "{after:?}");
    eprintln!("closed");
    0
}

/// What the added function of a future says, by hand: the links do not use it.
#[cfg(grown)]
fn progress(port: HephPort) -> Option<i32> {
    // SAFETY: a call by the rules, whose future is dropped once.
    unsafe {
        let start = capi_member!(HephPortVt, port.vt, start).unwrap();
        let future = start(port.ctx, 0, TWICE, &HephMsg::EMPTY);
        let progress = if variant() == "broken-future" {
            (&raw const (*future.vt).progress).read()
        } else {
            capi_member!(HephFutureVt, future.vt, progress).flatten()
        };
        let answer = progress.map(|progress| progress(future.data));
        (capi_member!(HephFutureVt, future.vt, drop).unwrap())(future.data);
        answer
    }
}
