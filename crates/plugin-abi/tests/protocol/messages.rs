//! Every message of the protocol with every field set. Each type that reads the bytes writes the
//! same bytes back, and no debug output shows a secret.

use super::everything;
use super::full::{Full, LEAK, LEAKED_NUMBER, Maker};
use buffa::Message as _;
use plugin_abi::agree::Hello;
use plugin_abi::codec::{Bad, Each, Newest, Past, What};
use plugin_abi::limits::decode_options;
use plugin_abi::op::Viewable;
use plugin_abi::protocol::checks::each_message;
use plugin_abi::protocol::{PluginProtocol, heph_hello};
use plugin_abi::session::cancel::Reason;
use plugin_abi::session::{Protocol as _, Schema, encode_error};
use protogen::model::{Label, Type};
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::Path;

fn maker() -> Maker {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    Maker::new(protogen::load(&root).expect("the schema").protocol)
}

struct RoundTrip {
    maker: Maker,
    seen: BTreeSet<&'static str>,
    views: usize,
}

impl Each for RoundTrip {
    fn message<M>(&mut self, name: &'static str)
    where
        M: Newest<Wire: Debug> + Debug,
    {
        let on = everything();
        self.seen.insert(name);
        for (i, full) in self.maker.all(name).into_iter().enumerate() {
            let Full {
                bytes, references, ..
            } = full;
            let at = format!("{name}, variant {i}");
            let mut newest: M = decode_options().decode_from_slice(&bytes).expect(&at);
            assert_eq!(newest.encode_to_vec(), bytes, "{at}");
            newest.incoming_with(references, &on).expect(&at);
            let wire: M::Wire = decode_options().decode_from_slice(&bytes).expect(&at);
            assert_eq!(wire.encode_to_vec(), bytes, "{at}, in the other tree");
            wire.check(self.maker.number(), &on).expect(&at);

            let there = M::Wire::from(newest.clone());
            assert!(there == wire, "{at}, on the way to the other tree");
            let back: M = wire.try_into().expect(&at);
            assert!(back == newest, "{at}, on the way back");

            newest.outgoing(&on).expect(&at);
            assert!(
                back == newest,
                "{at}: nothing is off, so nothing is left out"
            );
        }
    }

    fn view<M: Viewable>(&mut self, name: &'static str, _: fn(&M::View<'_>) -> String) {
        let on = everything();
        self.views += 1;
        for (i, full) in self.maker.all(name).into_iter().enumerate() {
            let at = format!("{name}, variant {i}, as a view");
            let view = M::decode_view_with_options(&full.bytes, &decode_options());
            let mut view = view.expect(&at);
            <M as Viewable>::incoming(&view, full.references, &on).expect(&at);
            drop(<M as Viewable>::outgoing(&mut view, &on).expect(&at));
            let (mut sizes, mut bytes) = (buffa::SizeCache::default(), Vec::new());
            let size = M::size(&view, &mut sizes);
            M::write(&view, &mut sizes, &mut bytes);
            assert_eq!(bytes, full.bytes, "{at}");
            assert_eq!(size as usize, bytes.len(), "{at}");
        }
    }
}

#[test]
fn full_messages_round_trip() {
    let mut trip = RoundTrip {
        maker: maker(),
        seen: BTreeSet::new(),
        views: 0,
    };
    each_message(&mut trip);
    assert_eq!(trip.seen, trip.maker.names());
    assert_eq!(trip.maker.never_set(), [""; 0]);
    assert!(trip.views > 0);
}

struct Unknown {
    maker: Maker,
    /// The messages of which an unknown field was refused.
    messages: BTreeSet<String>,
    /// The enum fields of which an unknown value was refused.
    enums: BTreeSet<String>,
}

impl Unknown {
    /// A valid message `name`, and the unknown things to append to it. Each has the place and the
    /// error that the reader must report, and the bytes to append.
    fn cases(&mut self, name: &str) -> (Full, Vec<(String, What, Vec<u8>)>) {
        let full = self.maker.all(name).into_iter().next().expect("a message");
        (full, self.maker.unknown(name))
    }
}

/// The reader refused what is unknown, and said where it is.
#[track_caller]
fn refuses(read: Result<(), Bad>, at: &str, what: &What, reader: &str) {
    let bad = read.map_err(|bad| (bad.at, bad.what));
    assert_eq!(bad, Err((at, what.clone())), "{reader}");
}

impl Each for Unknown {
    fn message<M>(&mut self, name: &'static str)
    where
        M: Newest<Wire: Debug> + Debug,
    {
        let on = everything();
        let (full, cases) = self.cases(name);
        for (at, what, more) in cases {
            let bytes = [&full.bytes[..], &more].concat();
            let newest: M = decode_options().decode_from_slice(&bytes).expect(name);
            let read = newest.incoming_with(full.references, &on);
            refuses(read, &at, &what, "newest");
            let wire: M::Wire = decode_options().decode_from_slice(&bytes).expect(name);
            refuses(wire.check(self.maker.number(), &on), &at, &what, "wire");
            match what {
                What::UnknownField(_) => self.messages.insert(at),
                _ => self.enums.insert(at),
            };
        }
    }

    fn view<M: Viewable>(&mut self, name: &'static str, _: fn(&M::View<'_>) -> String) {
        let on = everything();
        let (full, cases) = self.cases(name);
        for (at, what, more) in cases {
            let bytes = [&full.bytes[..], &more].concat();
            let view = M::decode_view_with_options(&bytes, &decode_options());
            let read = <M as Viewable>::incoming(&view.expect(name), full.references, &on);
            refuses(read, &at, &what, "view");
        }
    }
}

/// Two sides that agreed on a number send each other only what that number has. Anything unknown is
/// therefore a bug, and the reader refuses it with the name of the message or of the enum field. Three
/// messages are read before or without an agreement, and their reader ignores what is unknown.
#[test]
fn nothing_unknown_is_taken() {
    let mut unknown = Unknown {
        maker: maker(),
        messages: BTreeSet::new(),
        enums: BTreeSet::new(),
    };
    each_message(&mut unknown);
    let names = unknown.maker.names().into_iter().map(str::to_owned);
    assert_eq!(unknown.messages, names.collect());
    assert_eq!(unknown.enums, unknown.maker.enum_fields());
    // Both sides of that comparison come from the same model. This checks that the model finds enum
    // fields at all.
    for at in ["Entrypoint.workdir", "Input.mode", "RunInput.type"] {
        assert!(unknown.enums.contains(at), "{at}");
    }

    const SCHEMA: &Schema = PluginProtocol::SCHEMA;
    let more = |name: &str, bytes: Vec<u8>| {
        let unknown = unknown.maker.unknown(name).into_iter();
        let with = unknown.map(|(_, _, more)| [&bytes[..], &more].concat());
        with.collect::<Vec<_>>()
    };
    for bytes in more("Error", ONE.to_vec()) {
        let error = (SCHEMA.read_error)(&bytes, &everything());
        assert_eq!(texts(&error), ["one"]);
    }
    let stops = more("Cancel", (SCHEMA.write_stop)(Reason::Timeout));
    // An unknown field changes nothing, and an unknown reason is read as `Request`.
    let read = stops.iter().map(|bytes| (SCHEMA.read_stop)(bytes));
    assert_eq!(read.collect::<Vec<_>>(), [Reason::Timeout, Reason::Request]);
    // The hello belongs to no number, so it is not in the schema. The bytes of an unknown field are
    // the same for every message, so those for `Error` serve here.
    let hello = heph_hello("heph").expect("a hello");
    let field = more("Error", hello.encode()).swap_remove(0);
    assert_eq!(Hello::decode(&field), Ok(hello));
}

/// The bytes of an `Error` with one text.
const ONE: &[u8] = b"\x0a\x03one";

fn texts(error: &anyhow::Error) -> Vec<String> {
    error.chain().map(ToString::to_string).collect()
}

/// Code that fails a call without knowing the agreed number, such as a link, can still say why. The
/// texts are in the same field at every number.
#[test]
fn an_error_of_texts_is_read_at_every_number() {
    assert_eq!(encode_error::<PluginProtocol>("one"), ONE);
    let error = (PluginProtocol::SCHEMA.read_error)(ONE, &everything());
    assert_eq!(texts(&error), ["one"]);

    let maker = maker();
    let frames = maker.at_every_number("Error", 1);
    let frames = frames.expect("field 1 of `Error` is there at every number, without a feature");
    assert_eq!(frames.label, Label::Repeated);
    assert_eq!(frames.ty, Type::Scalar("string"));
}

struct Secrets {
    maker: Maker,
    /// How many secrets the debug output replaced with `[secret`.
    kept: usize,
    leaks: Vec<String>,
}

impl Secrets {
    fn look(&mut self, at: &str, shown: &str, secrets: usize) {
        // A `Vec<u8>` prints it as `104, 117, …`.
        let bytes = format!("{:?}", LEAK.as_bytes());
        let bytes = bytes.trim_matches(['[', ']']);
        let leaked = [LEAK, bytes, &LEAKED_NUMBER.to_string()].map(|leak| shown.contains(leak));
        let said = shown.matches("[secret").count();
        if leaked.contains(&true) || said != secrets {
            self.leaks.push(format!(
                "{at}: says `[secret` {said} times of {secrets}, and shows a string, bytes or a \
                 number of one: {leaked:?}"
            ));
        }
        self.kept += said;
    }
}

impl Each for Secrets {
    fn message<M>(&mut self, name: &'static str)
    where
        M: Newest<Wire: Debug> + Debug,
    {
        for (i, full) in self.maker.all(name).into_iter().enumerate() {
            let newest: M = decode_options()
                .decode_from_slice(&full.bytes)
                .expect("a message");
            self.look(
                &format!("{name}, variant {i}"),
                &format!("{newest:?}"),
                full.secrets,
            );
            let wire = M::Wire::from(newest);
            let at = format!("{name}, variant {i}, in the other tree");
            self.look(&at, &format!("{wire:?}"), full.secrets);
        }
    }

    fn view<M: Viewable>(&mut self, name: &'static str, show: fn(&M::View<'_>) -> String) {
        for (i, full) in self.maker.all(name).into_iter().enumerate() {
            let view = M::decode_view_with_options(&full.bytes, &decode_options());
            let shown = show(&view.expect("a view"));
            let at = format!("{name}, variant {i}, as a view");
            self.look(&at, &shown, full.secrets);
        }
    }
}

/// The paths in `assets` belong to this machine. They are neither in the debug output nor in the error
/// for a request that breaks a rule. A guest's options are not in the message at all.
#[test]
fn an_open_request_shows_no_secret() {
    use plugin_abi::codec::Message as _;
    use plugin_abi::protocol::pb;
    let path = "/Users/somebody/plugins/fmt.txt";
    let file = pb::asset_reply::File {
        path: Some(path.to_owned()),
        ..Default::default()
    };
    let asset = pb::AssetReply {
        asset: Some(file.into()),
        ..Default::default()
    };
    let request = pb::OpenRequest {
        plugin: Some("fmt".to_owned()),
        assets: [("main".to_owned(), asset)].into_iter().collect(),
        heph: Some(3),
        ..Default::default()
    };
    let shown = format!("{request:?}");
    assert!(shown.contains("fmt"), "{shown}");
    assert!(!shown.contains("somebody"), "{shown}");

    // The request names a reference that did not come with it.
    let wrong = request.incoming_with(0, &everything());
    let wrong = wrong.expect_err("no such reference").to_string();
    assert!(!wrong.contains("somebody"), "{wrong}");
}

/// The schema's model says what is secret, not the generated code. So this test fails if the generator
/// loses a secret mark, at any depth.
#[test]
fn no_secret_is_printed() {
    let mut secrets = Secrets {
        maker: maker(),
        kept: 0,
        leaks: Vec::new(),
    };
    each_message(&mut secrets);
    assert!(secrets.leaks.is_empty(), "{}", secrets.leaks.join("\n"));
    assert!(secrets.kept > 0, "no message has a secret");
}
