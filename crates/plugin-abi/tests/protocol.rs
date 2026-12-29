//! The plugin protocol itself, as `tools/protogen` generates it. What the generated code does in
//! general is tested with the toy (`toy.rs`); here is what only the real messages can show.

use plugin_abi::feature::Features;
use plugin_abi::limits;
use plugin_abi::op::Terms;
use plugin_abi::protocol::{features, ops};

#[expect(
    clippy::indexing_slicing,
    clippy::panic,
    reason = "a test that meets what it does not know has to fail"
)]
#[path = "protocol/full.rs"]
mod full;
#[path = "protocol/messages.rs"]
mod messages;

fn everything() -> Features {
    Features::new(features::ALL, |_| None)
}

#[test]
fn stated_replies_can_be_read() {
    let terms = Terms {
        number: features::NEWEST,
        features: everything(),
        decode: limits::decode_options(),
        longest: u32::MAX,
        longest_raw: limits::RAW_MAX_BYTES,
    };
    ops::read_stated(&terms).expect("each is a reply of its op");
}
