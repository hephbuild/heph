//! Messages between protocol numbers: where their references go. The laws that converters keep are in
//! `chain.rs`, where a payload fails is in `failures.rs`, and that nothing happens to one which needs
//! no converter is in `session.rs`.

use super::ops::driver::op::Parse;
use super::references::{Objects, read_request, terms, write_request};
use super::session::Refs;
use super::{features, wire};
use buffa::Message as _;
use plugin_abi::feature::{Features, Why as Off};
use plugin_abi::op::Terms;
use plugin_abi::positions::Refs as _;

/// Of a connection at this number, with every feature that it has.
pub fn at(number: u32) -> Terms {
    let features = Features::new(features::ALL, |f| {
        (f.since > number).then_some(Off::Predates)
    });
    Terms {
        number,
        ..terms(features)
    }
}

/// The reference stays with the field that named it, wherever a converter put that, and the one
/// whose field is gone is ended.
#[test]
fn a_reference_follows_its_field() {
    let objects = Objects::default();
    let mut refs = objects.refs(2);
    let trace = refs.take(Some(0)).expect("two");
    let executor = refs.take(Some(1)).expect("two");
    let refs: Refs = [trace.clone(), executor.clone()].into_iter().collect();
    let old = wire::ParseRequest {
        trace: Some(0),
        executor: Some(1),
        ..Default::default()
    };
    let bytes = old.encode_to_vec();
    let read = read_request::<Parse>(&bytes, &mut (), refs, &at(11));
    let (request, mut refs) = read.expect("it is read");
    assert_eq!((request.asker.executor, refs.len()), (Some(0), 1));
    drop(trace);
    assert_eq!(objects.held(), 1);
    refs.take(Some(0)).expect("the executor").send_unknown(1);
    assert_eq!(executor.crossed(), 1);

    let sent = write_request::<Parse>((request, [executor].into_iter().collect()), &at(11));
    let (bytes, refs) = sent.expect("it is sent");
    let sent = wire::ParseRequest::decode_from_slice(&bytes).expect("a message");
    assert_eq!((sent.executor, sent.trace, refs.len()), (Some(0), None, 1));
    drop(refs);
    assert_eq!(objects.held(), 0);
}
