//! No debug output shows what a field marked `(heph.secret)` holds: not in either tree, not in a
//! view, at no depth.

use super::{pb, wire};
use buffa::{Message, MessageView, OwnedView, UnknownField, UnknownFieldData};
use std::fmt::Debug;

/// In every secret value below, and nowhere else. No type or field has it in its name.
const LEAK: &str = "hunter2";

fn addr() -> pb::Addr {
    pb::Addr {
        args: [(LEAK.to_owned(), LEAK.to_owned())].into(),
        ..pb::Addr::default().with_package(LEAK).with_name(LEAK)
    }
}

fn chest(kind: pb::__buffa::oneof::chest::Kind, inner: Vec<pb::Chest>) -> pb::Chest {
    pb::Chest {
        lines: vec![LEAK.to_owned(), format!("{LEAK}{LEAK}")],
        files: [("a/file".to_owned(), LEAK.as_bytes().to_vec())].into(),
        owner: Some(addr()).into(),
        owners: [("an-owner".to_owned(), addr())].into(),
        colours: vec![pb::Colour::Red.into()],
        kind: Some(kind),
        inner,
        ..pb::Chest::default()
            .with_token(LEAK)
            .with_key(LEAK.as_bytes().to_vec())
            .with_pin(48_151_623)
            .with_type("not hidden")
    }
}

fn sealed(
    kind: pb::viewed::__buffa::oneof::sealed::Kind,
    inner: Vec<pb::Sealed>,
) -> pb::LogRequest {
    let sealed = pb::Sealed {
        lines: vec![LEAK.to_owned()],
        env: [("A_KEY".to_owned(), LEAK.to_owned())].into(),
        owner: Some(addr()).into(),
        kind: Some(kind),
        inner,
        ..pb::Sealed::default()
            .with_token(LEAK)
            .with_pin(48_151_623)
            .with_type("not hidden")
    };
    pb::LogRequest {
        sealed: Some(sealed).into(),
        ..Default::default()
    }
}

/// Both ways to print, for the caller to look for what has to be there.
fn printed(message: &impl Debug) -> String {
    let out = format!("{message:?}\n{message:#?}");
    // `68, 75, …` is how a `Vec<u8>` would print it.
    let bytes = format!("{:?}", LEAK.as_bytes());
    let bytes = bytes.trim_matches(['[', ']']);
    for leak in [LEAK, bytes, "48151623", "Red", "COLOUR_RED"] {
        assert!(!out.contains(leak), "`{leak}` is in {out}");
    }
    out
}

fn holds(out: &str, wanted: &[&str]) {
    for wanted in wanted {
        assert!(out.contains(wanted), "`{wanted}` is not in {out}");
    }
}

#[test]
fn a_message_never_prints_a_secret() {
    use pb::__buffa::oneof::chest::Kind;
    let deepest = chest(Kind::Password(LEAK.to_owned()), Vec::new());
    let middle = chest(Kind::Place(Box::new(addr())), vec![deepest]);
    let request = pb::CreateRequest {
        chest: Some(chest(Kind::Open("a door".to_owned()), vec![middle])).into(),
        ..Default::default()
    };
    let wanted = [
        "token: Some([secret, 7 bytes])",
        "key: Some([secret, 7 bytes])",
        "lines: [[secret, 7 bytes], [secret, 14 bytes]]",
        r#"files: {"a/file": [secret, 7 bytes]}"#,
        "owner: Some([secret])",
        r#"owners: {"an-owner": [secret]}"#,
        "pin: Some([secret])",
        "colours: [[secret]]",
        r#"type: Some("not hidden")"#,
        "Password([secret, 7 bytes])",
        "Place([secret])",
        r#"Open("a door")"#,
    ];
    let out = printed(&request);
    holds(&out, &wanted);
    // Three deep, and each time it is printed.
    assert_eq!(out.matches("token: Some(").count(), 6);

    let wire = wire::CreateRequest::decode_from_slice(&request.encode_to_vec()).expect("wire");
    holds(&printed(&wire), &wanted);
}

/// The views that a handler is given, and the owned view of a reply.
#[test]
fn a_view_never_prints_a_secret() {
    use pb::viewed::__buffa::oneof::sealed::Kind;
    let place = sealed(Kind::Place(Box::new(addr())), Vec::new());
    let inner = place.sealed.into_option().expect("it is set");
    let request = sealed(Kind::Password(LEAK.to_owned()), vec![inner]);
    let wanted = [
        "token: Some([secret, 7 bytes])",
        "lines: [[secret, 7 bytes]]",
        r#"env: {"A_KEY": [secret, 7 bytes]}"#,
        "owner: Some([secret])",
        "pin: Some([secret])",
        r#"type: Some("not hidden")"#,
        "Password([secret, 7 bytes])",
        "Place([secret])",
    ];
    holds(&printed(&request), &wanted);

    let bytes = request.encode_to_vec();
    let view = pb::LogRequestView::decode_view(&bytes).expect("a view");
    holds(&printed(&view), &wanted);
    let owned = OwnedView::<pb::LogRequestView<'static>>::decode(bytes.clone().into());
    holds(&printed(&owned.expect("an owned view")), &wanted);
    let wire = wire::LogRequest::decode_from_slice(&bytes).expect("wire");
    holds(&printed(&wire), &wanted);
}

/// A newer peer's secret arrives as a field that is not known here. The check refuses the message;
/// whoever prints it before that must not show it.
#[test]
fn an_unknown_field_is_not_printed() {
    let mut addr = pb::Addr::default().with_name("lib");
    addr.__buffa_unknown_fields.push(UnknownField {
        number: 99,
        data: UnknownFieldData::LengthDelimited(LEAK.as_bytes().to_vec()),
    });
    let part = pb::LogPart {
        __buffa_unknown_fields: addr.__buffa_unknown_fields.clone(),
        ..Default::default()
    };
    let request = pb::LogRequest {
        parts: vec![part],
        ..Default::default()
    };
    let (addr_bytes, request_bytes) = (addr.encode_to_vec(), request.encode_to_vec());
    let view = pb::AddrView::decode_view(&addr_bytes).expect("a view");
    assert!(!view.__buffa_unknown_fields.is_empty());
    holds(
        &printed(&view),
        &[r#"AddrView { package: None, name: Some("lib"), args:"#],
    );
    let view = pb::LogRequestView::decode_view(&request_bytes).expect("a view");
    printed(&view);
    for message in [&addr as &dyn Debug, &request] {
        printed(&message);
    }
}
