//! Protocol number 1 over a real connection, within this process. `plugin-link-native` runs the same
//! tests with the plugin in a library.

#[path = "number1/heph.rs"]
mod heph;
#[path = "number1/needy.rs"]
mod needy;
#[path = "number1/plugin.rs"]
mod plugin;

use needy::Needy;
use plugin_abi::capi::Entry;
use plugin_abi::link::Plugin;
use std::sync::{Arc, Mutex, PoisonError};

fn side() -> heph::Side {
    side_of::<plugin::Fixture>()
}

/// The counters of the plugin are shared by all of its connections, so the tests that run in one
/// process take turns.
fn side_of<P: Plugin>() -> heph::Side {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = Entry::of::<P>();
    heph::Side {
        link: entry.link(),
        connect: Box::new(move |hello, root, error| entry.connect(hello, root, error)),
        alive: Box::new(plugin::alive),
        _held: Box::new(turn),
    }
}

/// Over a pipe each of these plugins is refused.
#[test]
fn a_plugin_may_need_what_the_link_carries() {
    fn connects<const FEATURE: usize>() {
        let side = side_of::<Needy<FEATURE>>();
        heph::shake(&side, &Arc::default()).expect("a handshake");
    }
    connects::<0>();
    connects::<1>();
    connects::<2>();
}
