//! Protocol number 1 with a plugin in a library: the tests of `plugin-abi`, over
//! this link.

#[path = "../../../plugin-abi/tests/number1/heph.rs"]
mod heph;

use super::fixtures::{Dir, loaded};

/// Each test has a copy of the library, and so a count of its own.
fn side() -> heph::Side {
    let dir = Dir::new();
    let path = dir.rust("native_number1");
    let plugin = loaded(&path);
    // SAFETY: `loaded` has run its initializers, which do nothing.
    let library = unsafe { libloading::Library::new(&path) }.expect("loading it again");
    // SAFETY: the type it has in `fixture/`.
    let alive = unsafe { library.get::<extern "C" fn() -> u32>("fixture_alive") };
    // It stays valid: a library that `load` has loaded is never unloaded.
    let alive = *alive.expect("its count");
    heph::Side {
        link: plugin.link(),
        connect: Box::new(move |hello, root, error| plugin.connect(hello, root, error)),
        alive: Box::new(move || alive()),
        _held: Box::new(dir),
    }
}
