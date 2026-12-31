//! Real libraries, loaded for real.

mod entries;
mod fixtures;
mod number1;
#[path = "../../fixture/ops.rs"]
mod ops;
mod refused;
mod several;
#[path = "../../fixture/stamp.rs"]
mod stamp;

use super::*;
use fixtures::{Dir, loaded};
use futures::executor::block_on;
use ops::*;
use plugin_abi::link::*;

/// heph's root: answers [`ASK`] from a thread of its own, after the plugin saw
/// the future pending.
struct Heph;

impl Object for Heph {
    fn start(self: Arc<Self>, op: u32, request: Request<'_>, _: &Start) -> Started {
        if op != ASK {
            return Refusal::NoSuchOp.into();
        }
        let question = String::from_utf8_lossy(request.data).into_owned();
        Started::future(async move {
            let (answer, answered) = futures::channel::oneshot::channel();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                answer.send(format!("{question}!"))
            });
            let answer = answered.await.expect("the thread answers");
            Ok(answer.into_bytes().into())
        })
    }
}

fn connect(plugin: &NativePlugin) -> Connected {
    let connected = plugin.connect(b"heph", Arc::new(Heph), |text| text.into());
    connected.unwrap_or_else(|e| panic!("{e}"))
}

fn count(peer: Peer) -> u32 {
    let reply = peer.call(COUNT, &[], Refs::none()).expect("COUNT");
    u32::from_le_bytes(reply.data[..].try_into().expect("four bytes"))
}

fn ask(peer: Peer, question: &str) -> String {
    let reply = block_on(peer.start(ASK, question.as_bytes(), Refs::none())).expect("ASK");
    String::from_utf8(reply.data.to_vec()).expect("text")
}

/// Calls the entry of a library that has only `int heph_plugin_connect(void)`,
/// which is enough to see whose code runs.
fn answer(symbol: NonNull<c_void>) -> i32 {
    // SAFETY: every caller compiled the function with this type.
    let entry =
        unsafe { std::mem::transmute::<*mut c_void, extern "C" fn() -> i32>(symbol.as_ptr()) };
    entry()
}

/// Everything a connection can do, both ways, with the plugin called `name`.
fn works(plugin: &NativePlugin, name: &str) {
    let Connected { connection, hello } = connect(plugin);
    assert!(hello.starts_with(name.as_bytes()), "{hello:?}");
    let peer = connection.peer();
    assert!(count(peer) >= 1);
    assert_eq!(ask(peer, "who"), format!("{name} heard who!"));
    let mut reply = block_on(peer.start(GREETER, &[], Refs::none())).expect("GREETER");
    let greeter = reply.refs.take_remote(0).expect("a greeter");
    let greeting = block_on(greeter.start(GREET, b"you", Refs::none())).expect("GREET");
    assert_eq!(&greeting.data[..], b"hello you");
    // An op nobody has.
    let failure = peer.call(99, &[], Refs::none()).expect_err("no op 99");
    assert!(matches!(failure, Failure::NoSuchOp), "{failure:?}");
}

#[test]
fn rust_plugin_works_both_ways() {
    let dir = Dir::new();
    let plugin = loaded(&dir.rust("native_first"));
    assert_eq!(plugin.link(), Link::C { layer: 1 });
    works(&plugin, "rust 1");
}

#[test]
fn c_plugin_works_both_ways() {
    let dir = Dir::new();
    works(&loaded(&dir.plugin_c()), "c");
}

/// The plugin's panic hook, unwinder and allocator are not heph's.
#[test]
fn panic_in_a_loaded_plugin_is_an_error() {
    let dir = Dir::new();
    let Connected { connection, .. } = connect(&loaded(&dir.rust("native_first")));
    let failure = block_on(connection.peer().start(PANIC, &[], Refs::none()));
    let Err(Failure::Error(error)) = failure else {
        panic!("{failure:?}");
    };
    let text = String::from_utf8_lossy(&error.data).into_owned();
    assert!(text.contains("a fixture's panic"), "{text}");
    assert_eq!(count(connection.peer()), 1);
}

/// What the plugin gave us, and what it still runs, outlives every handle of ours.
/// The plugin is the one in C: macOS itself keeps a library with thread-local
/// variables, as every Rust one is, so that one would prove nothing there.
#[test]
fn a_library_is_never_unloaded() {
    let dir = Dir::new();
    let path = dir.plugin_c();
    let Connected { connection, hello } = connect(&loaded(&path));
    let reply = connection.peer().call(COUNT, &[], Refs::none());
    let reply = reply.expect("COUNT");
    drop(connection);
    // Both are freed by the library, after close.
    assert_eq!(&reply.data[..], 1_u32.to_le_bytes());
    drop((reply, hello));
    // Unloaded and loaded again, it would count from 1.
    assert_eq!(count(connect(&loaded(&path)).connection.peer()), 2);
}

/// `dlopen` alone would look for a bare name in the system's directories.
#[test]
fn relative_path_starts_at_the_current_directory() {
    let error = load(Path::new("no-such-plugin.so")).expect_err("there is none");
    let here = std::env::current_dir().expect("cwd");
    assert_eq!(error.path, here.join("no-such-plugin.so"));
    assert!(error.to_string().contains("no-such-plugin.so"), "{error}");
}

#[test]
fn every_known_layer_has_an_entry() {
    for known in KNOWN {
        let entry = entry(*known, NonNull::dangling()).expect("an entry");
        assert_eq!(entry.link(), Link::C { layer: known.layer });
    }
}
