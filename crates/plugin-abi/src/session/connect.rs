//! Opening a connection: both hellos, and what they agree on.
//!
//! Whoever finds that the two sides do not fit refuses. heph says it in its own words where it sees
//! the reason, and in the plugin's where only the plugin does.

use super::serve::{called, started};
use super::{Answer, Arrived, Connected, Connection, Limits, Line, OpenError, Remote, Schema};
use super::{Whole, create};
use crate::agree::{
    self, Hello, Malformed, NoConnection, OffReason, Offer, Over, PluginId, Refusal, Refused,
    Switches, shown,
};
use crate::feature::{Feature, Features, Side, Why};
use crate::link::{
    self, ConnectError, ErrorEncoder, Link, Object, Outcome, PortFns, Request, Start, Started,
};
use std::sync::{Arc, OnceLock, Weak};

/// A protocol, as a type: a link takes plain functions, which have no other way to its [`Schema`].
pub trait Protocol: 'static {
    const SCHEMA: &'static Schema;

    /// What an [`Offer`] says of the `link` that reaches the plugin.
    #[must_use]
    fn over(link: Link) -> Over<'static> {
        Over::new(link, Self::SCHEMA.crosses)
    }
}

/// A failure that is only a text, as the protocol's `Error`. For [`link::Plugin::error`].
pub fn encode_error<P: Protocol>(text: &str) -> Vec<u8> {
    let nothing = Features::new(P::SCHEMA.features, |_| Some(Why::Predates));
    (P::SCHEMA.write_error)(&anyhow::Error::msg(text.to_owned()), &nothing)
}

/// The longest reason that a plugin gives. Its hello has a limit, and a longer one would hide it.
const REASON_MAX_BYTES: usize = 4 << 10;

/// The hello of a plugin that refuses. For [`link::Plugin::refuse`], with the plugin's `own` hello.
///
/// It is the whole hello, since heph would take one with nothing but the reason for a wrong one.
pub fn refuse(own: &Hello, why: &str) -> Vec<u8> {
    let refusal = shown(why, REASON_MAX_BYTES);
    let own = own.clone();
    Hello { refusal, ..own }.encode()
}

/// A connection whose two sides found the same agreement, each for itself. Whether it *is* the same
/// one is what `create` tells.
#[derive(Debug)]
pub struct Handshake {
    pub(super) id: PluginId,
    pub(super) connection: Connection,
    pub(super) line: Line,
    pub(super) agreement: agree::Connection,
}

impl Handshake {
    /// What heph uses of the plugin, and why not the rest.
    pub fn agreement(&self) -> &agree::Connection {
        &self.agreement
    }
}

/// Why [`connect`] has no handshake.
#[derive(Debug)]
pub enum NotConnected {
    /// The plugin and heph do not fit, or one of them is broken.
    Refused(Refused),
    /// The plugin's host did not open it. The host's own error is in here, with its type and causes.
    Host(anyhow::Error),
}

impl From<Refused> for NotConnected {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

/// Either is found in it by a downcast.
impl From<NotConnected> for anyhow::Error {
    fn from(why: NotConnected) -> Self {
        match why {
            NotConnected::Refused(refused) => refused.into(),
            NotConnected::Host(error) => error,
        }
    }
}

/// heph opens a connection, with `open` of whichever link it is, or of a host ([`Connected::guest`]).
///
/// `route` is the generated function of heph's root object. It serves nothing yet.
pub fn connect<P: Protocol, C: Into<Connected>, E: Into<OpenError>>(
    id: &PluginId,
    offer: &Offer<'_>,
    limits: &Limits,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    open: impl FnOnce(&[u8], Arc<dyn Object>, ErrorEncoder) -> Result<C, E>,
) -> Result<Handshake, NotConnected> {
    let schema = P::SCHEMA;
    let root = Arc::new(Root {
        line: OnceLock::new(),
        error: encode_error::<P>,
        route,
    });
    let undecodable = |wrong| {
        let refusal = Refusal::Malformed {
            heph: None,
            plugin: Some(wrong),
        };
        id.no_connection(&NoConnection {
            refusal,
            reasons: agree::Off::new(),
            speaks: offer.full.max,
            host: None,
        })
    };
    let hello = offer.hello().encode();
    let opened = open(&hello, root.clone(), encode_error::<P>);
    let Connected { connection, hello } = match opened.map_err(Into::into) {
        Ok(connected) => connected.into(),
        Err(OpenError::Link(ConnectError::Refused { hello })) => {
            let hello = Hello::decode(&hello).map_err(undecodable)?;
            let no = offer.settle(&hello).err();
            return Err(id.entry_refused(no.as_deref(), &hello.refusal).into());
        }
        Err(OpenError::Link(ConnectError::Broken(why))) => return Err(id.broken(&why).into()),
        Err(OpenError::Host { host, error }) => {
            return Err(NotConnected::Host(error.context(id.not_opened(&host))));
        }
    };
    let hello = Hello::decode(&hello).map_err(undecodable)?;
    let agreement = offer.settle(&hello).map_err(|no| id.no_connection(&no))?;
    // Not of all that they agreed on: the plugin's port lacks what the link does not carry, and that
    // is no fault of the plugin's.
    let used = |feature: &Feature| agreement.usable(feature.side, feature.name);
    let functions = connection.functions();
    if let Some(what) = lacks_function(schema, Side::Plugin, functions, used) {
        return Err(id.broken(&what).into());
    }
    let line = line(
        schema,
        Side::Heph,
        limits,
        &agreement,
        used,
        connection.guest(),
    );
    root.line.get_or_init(|| line.clone());
    Ok(Handshake {
        id: id.clone(),
        connection,
        line,
        agreement,
    })
}

/// The plugin answers heph's hello, for [`link::Plugin::accept`]. `own` is its own.
///
/// `route` is the generated function of the plugin's root object, for this one connection.
pub fn accept<P: Protocol>(
    own: &Hello,
    id: &PluginId,
    limits: &Limits,
    hello: &[u8],
    functions: PortFns,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> link::Answer {
    accepted::<P>(own, id, limits, hello, functions, None, route)
}

/// [`accept`] for a guest whose host is in this process and answers for it. `heph` is heph's root for
/// the guest, as it came with the request to open it. It ends with the root that is in the answer.
pub fn accept_guest<P: Protocol>(
    own: &Hello,
    id: &PluginId,
    limits: &Limits,
    hello: &[u8],
    heph: Remote,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> anyhow::Result<link::Answer> {
    let heph = heph.into_link()?;
    let functions = heph.functions();
    let heph = Some(Arc::new(heph));
    Ok(accepted::<P>(
        own, id, limits, hello, functions, heph, route,
    ))
}

fn accepted<P: Protocol>(
    own: &Hello,
    id: &PluginId,
    limits: &Limits,
    hello: &[u8],
    functions: PortFns,
    heph: Option<Arc<link::Remote>>,
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> link::Answer {
    match settle(P::SCHEMA, own, id, hello, functions) {
        Ok(agreement) => {
            let used = agreed(&agreement);
            let guest = heph.as_ref().map(Arc::downgrade);
            let line = line(P::SCHEMA, Side::Plugin, limits, &agreement, used, guest);
            let _heph = heph;
            let root = Arc::new(create::Root { line, route, _heph });
            link::Answer {
                hello: own.encode(),
                root: Some(root),
            }
        }
        Err(why) => link::Answer {
            hello: refuse(own, &why),
            root: None,
        },
    }
}

/// The plugin's half of the agreement, or its words for heph.
fn settle(
    schema: &'static Schema,
    own: &Hello,
    id: &PluginId,
    hello: &[u8],
    functions: PortFns,
) -> Result<agree::Connection, String> {
    // Only these two may be the plugin's alone to see. heph finds every other reason itself.
    let broken = |what: &str| format!("this heph is broken: {what}");
    let wrong = |wrong: Malformed| broken(&format!("its hello is wrong: {wrong}"));
    let heph = Hello::decode(hello).map_err(wrong)?;
    // heph's own code with both hellos as they are: no variables. What the link lacks heph has left
    // out of its own already.
    let offer = Offer {
        full: &heph,
        features: schema.features,
        switches: &Switches::default(),
        over: Over::ANYTHING,
    };
    let agreement = offer
        .settle(own)
        .map_err(|no| id.no_connection(&no).message)?;
    match lacks_function(schema, Side::Heph, functions, agreed(&agreement)) {
        Some(what) => Err(broken(&what)),
        None => Ok(agreement),
    }
}

fn agreed(agreement: &agree::Connection) -> impl Fn(&Feature) -> bool {
    |feature| {
        let agreed = agreement.agreed();
        agreed.is_on(feature.side, feature.name)
    }
}

/// A line that neither serves nor sends yet, for the `side` that sends what it `used`.
fn line(
    schema: &'static Schema,
    side: Side,
    limits: &Limits,
    agreement: &agree::Connection,
    used: impl Fn(&Feature) -> bool,
    guest: Option<Weak<link::Remote>>,
) -> Line {
    let both = agreement.agreed();
    let state = create::State::new();
    let whole = Whole::new(schema, side, limits, state, both.digest(), guest);
    let sending = features(schema, agreement, used);
    let receiving = features(schema, agreement, agreed(agreement));
    Line::of(whole, both.number(), (sending, receiving), limits)
}

/// Those for which `on` holds, and why not the others.
fn features(
    schema: &Schema,
    agreement: &agree::Connection,
    on: impl Fn(&Feature) -> bool,
) -> Features {
    Features::new(schema.features, |feature| {
        let why = || {
            let name = (feature.side, feature.name.to_owned());
            match agreement.off().get(&name) {
                Some(&OffReason::Predates(side)) if side == feature.side => Why::Predates,
                Some(OffReason::Predates(_)) => Why::OtherPredates,
                Some(OffReason::Differs { .. }) => Why::Differs,
                Some(&OffReason::Switch(switch)) => Why::Switch(switch),
                Some(OffReason::LeftOut) if feature.side == Side::Plugin => Why::LeftOut,
                // `LeftOut` is the plugin's view of `Host`: heph's own builds have every feature of
                // their number, so one that heph leaves out is not too new for it. An upgrade would
                // not help.
                Some(OffReason::LeftOut | OffReason::Host)
                // Neither is ever there for a feature of the schema. This blames nobody's age.
                | Some(OffReason::Undefined)
                | None => Why::HostCannotCarry,
            }
        };
        (!on(feature)).then(why)
    })
}

/// What is wrong with a port that has no function for a feature of its `side` that is on.
fn lacks_function(
    schema: &Schema,
    side: Side,
    functions: PortFns,
    on: impl Fn(&Feature) -> bool,
) -> Option<String> {
    let mut of_side = schema.features.iter().filter(|f| f.side == side && on(f));
    let feature = of_side.find(|feature| !(schema.carries)(feature, functions))?;
    let name = feature.name;
    Some(format!(
        "`{name}` is on, and its port has no function for it"
    ))
}

/// heph's root object. The link wants it before there is an agreement to serve by.
struct Root<Route> {
    line: OnceLock<Line>,
    error: ErrorEncoder,
    route: Route,
}

impl<Route> Root<Route> {
    fn line(&self) -> Result<&Line, link::Refusal> {
        let early = || (self.error)("the connection is not open yet");
        let line = self.line.get();
        line.ok_or_else(|| link::Refusal::Error(early().into()))
    }
}

impl<Route: Fn(Arrived<'_>) -> Answer + Send + Sync + 'static> Object for Root<Route> {
    fn call(&self, op: u32, request: Request<'_>, peer: link::Peer) -> Outcome {
        called(self.line()?, &self.route, op, request, peer)
    }

    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        match self.line() {
            Ok(line) => started(line, &self.route, op, request, cx),
            Err(early) => early.into(),
        }
    }
}
