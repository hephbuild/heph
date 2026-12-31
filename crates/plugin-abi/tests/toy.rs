//! The toy protocol, as `tools/protogen` generates it, in use.

#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/pb.rs"]
mod pb;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/wire.rs"]
mod wire;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/features.rs"]
mod features;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/codec.rs"]
mod checks;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/ops.rs"]
mod ops;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/reshapes.rs"]
mod reshapes;
#[path = "toy/abilities.rs"]
mod abilities;
#[path = "toy/calling.rs"]
mod calling;
#[path = "toy/chain.rs"]
mod chain;
#[path = "toy/crossing.rs"]
mod crossing;
#[path = "toy/error_message.rs"]
mod error_message;
#[path = "toy/errors.rs"]
mod errors;
#[path = "toy/failures.rs"]
mod failures;
#[path = "toy/forms.rs"]
mod forms;
#[path = "toy/numbers.rs"]
mod numbers;
#[path = "toy/references.rs"]
mod references;
#[path = "toy/retired.rs"]
mod retired;
#[path = "toy/revs/mod.rs"]
mod revs;
#[path = "toy/secrets.rs"]
mod secrets;
#[path = "toy/session.rs"]
mod session;
#[path = "toy/vectors.rs"]
mod vectors;
#[path = "toy/viewed.rs"]
mod viewed;

/// What the session relies on the generated types to do.
mod codec {
    use super::{pb, wire};
    use buffa::{EnumValue, Message, MessageView};

    fn addr() -> pb::Addr {
        let args = [("os", "linux"), ("arch", "arm64"), ("cgo", "0")];
        pb::Addr {
            args: args.map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
            ..pb::Addr::default().with_package("go/x").with_name("lib")
        }
    }

    #[test]
    fn maps_are_sorted() {
        let bytes = addr().encode_to_vec();
        let view = pb::AddrView::decode_view(&bytes).expect("a view");
        let keys: Vec<&str> = view.args.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, ["arch", "cgo", "os"]);
        let wire = wire::Addr::decode_from_slice(&bytes).expect("the other tree");
        assert_eq!(wire.encode_to_vec(), bytes);
    }

    #[test]
    fn views_borrow_from_the_payload() {
        let bytes = addr().encode_to_vec();
        let view = pb::AddrView::decode_view(&bytes).expect("a view");
        let range = bytes.as_ptr_range();
        assert!(range.contains(&view.package.expect("a package").as_ptr()));
        for (key, value) in view.args.iter_unique() {
            assert!(range.contains(&key.as_ptr()) && range.contains(&value.as_ptr()));
        }
    }

    /// The handler of a view reads a map with `iter_unique`, which gives the last value of a
    /// repeated key.
    #[test]
    fn a_view_keeps_a_repeated_key() {
        let mut bytes = addr().encode_to_vec();
        let again = pb::Addr {
            args: [("os".to_owned(), "darwin".to_owned())].into(),
            ..Default::default()
        };
        bytes.extend(again.encode_to_vec());
        let view = pb::AddrView::decode_view(&bytes).expect("a view");
        assert_eq!(view.args.iter().count(), 4);
        let unique: Vec<_> = view.args.iter_unique().collect();
        assert_eq!(unique.len(), 3);
        assert!(unique.iter().any(|(k, v)| (*k, *v) == ("os", "darwin")));
    }

    /// A field that a type lacks is kept as an unknown field, in owned types and in views.
    #[test]
    fn unknown_fields_are_kept() {
        let old = wire::Def {
            pty: Some(false),
            ..Default::default()
        };
        let new = pb::Def::decode_from_slice(&old.encode_to_vec()).expect("the newest tree");
        assert_eq!(new.__buffa_unknown_fields.iter().count(), 1);

        let def = pb::Def::default().with_note("n").encode_to_vec();
        let view = pb::NoteDepRequestView::decode_view(&def).expect("a view");
        assert!(!view.__buffa_unknown_fields.is_empty());
    }

    /// An enum is a bare integer in one tree and an `EnumValue` in the other. Both write the same
    /// bytes, and both keep a value that nobody knows.
    #[test]
    fn enums_are_open() {
        for number in [2, 77, -1] {
            let old = wire::LogRequest {
                colour: Some(number),
                ..Default::default()
            };
            let bytes = old.encode_to_vec();
            let new = pb::LogRequest::decode_from_slice(&bytes).expect("the newest tree");
            let colour = new.colour.expect("a colour");
            assert_eq!(colour.to_i32(), number);
            assert_eq!(
                colour == EnumValue::Known(pb::Colour::Blue),
                number == 2,
                "{colour:?}"
            );
            assert_eq!(new.encode_to_vec(), bytes);
        }
    }
}

/// Prints timings for a person to read, and asserts nothing. Run it with
/// `cargo test --release … -- --ignored --nocapture`.
#[test]
#[ignore = "prints timings"]
fn timings() {
    use buffa::{Message, MessageView, ViewEncode};
    use std::hint::black_box;
    fn time<T>(name: &str, mut f: impl FnMut() -> T) {
        let start = std::time::Instant::now();
        for _ in 0..1_000_000 {
            black_box(f());
        }
        println!("{name}: {} ns", start.elapsed().as_nanos() / 1_000_000);
    }
    let args = [("os", "linux"), ("arch", "arm64"), ("cgo", "0")];
    let owned = pb::Addr {
        args: args.map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
        ..pb::Addr::default()
            .with_package("go/some/package")
            .with_name("lib")
    };
    let bytes = owned.encode_to_vec();
    time("build owned", || owned.clone());
    time("encode owned", || owned.encode_to_vec());
    time("decode owned", || pb::Addr::decode_from_slice(&bytes));
    time("decode wire", || wire::Addr::decode_from_slice(&bytes));
    time("decode view", || {
        pb::AddrView::decode_view(&bytes).map(|view| view.args.len())
    });
    time("build and encode view", || {
        pb::AddrView {
            package: Some("go/some/package"),
            name: Some("lib"),
            args: owned
                .args
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect(),
            ..Default::default()
        }
        .encode_to_vec()
    });
}
