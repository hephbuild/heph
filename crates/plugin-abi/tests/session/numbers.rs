//! Connections at an older number. Where both sides are sessions, both are builds of this source tree.
//! A peer that is really older is a raw object here: it writes and reads its bytes itself.

use super::create::request;
use super::features::NEWEST;
use super::handshake::{Sides, Toy};
use super::ops::executor::op::Files;
use super::ops::heph::op::Log;
use super::ops::hook::op::Settled;
use super::ops::plugin::op::Create;
use super::ops::runner::op::Exec;
use super::ops::{artifact, driver, executor, heph};
use super::session::{Answer, Arrived, Cx, Protocol, Refs, Remote, Schema, Session};
use super::setup::{Nothing, Objects, SCHEMA, block_on, connect};
use super::setup::{features_at, line_at, line_of, polled_again, without};
use super::{pb, wire};
use anyhow::{Context, ensure};
use buffa::Message as _;
use plugin_abi::link::{self, Connection, Failure, Message, Object, Ref, Started};
use plugin_abi::op::{Arrived as _, Encoded, Op, Remote as _, Starts as _};
use plugin_abi::positions::Refs as _;
use std::sync::{Arc, Mutex};

pub type Noted<T> = Arc<Mutex<Vec<T>>>;

fn note<T>(noted: &Noted<T>, what: T) {
    noted.lock().expect("unpoisoned").push(what);
}

pub fn all<T: Clone>(noted: &Noted<T>) -> Vec<T> {
    noted.lock().expect("unpoisoned").clone()
}

fn dep(name: &str) -> pb::AddrView<'_> {
    pb::AddrView {
        name: Some(name),
        ..Default::default()
    }
}

/// A plugin's driver that uses an executor of heph's.
struct Compile;
impl driver::Driver for Compile {
    type Abilities = ();

    async fn parse(
        &self,
        request: pb::ParseRequest,
        mut refs: Refs,
        _: Cx,
    ) -> anyhow::Result<pb::ParseReply> {
        polled_again().await;
        let deps = executor::Handle::new(refs.take(request.asker.executor)?);
        let (content, path, modified) = {
            let request = pb::FilesRequestView {
                addrs: vec![dep("dep")].into(),
                ..Default::default()
            };
            let (reply, mut refs) = deps.files(request)?;
            let artifact = reply.artifacts().first().context("an artifact")?;
            let path = artifact.file.path.map(str::to_owned);
            let modified = artifact.file.modified.map(str::to_owned);
            (refs.take(artifact.content)?, path, modified)
        };
        let content = artifact::Handle::new(content);
        let bytes = content.read(pb::ReadRequest::default()).await?;
        let terminal = pb::Terminal::default().with_pty(true);
        let mut def = pb::Def::default().with_hash(String::from_utf8(bytes.to_vec())?);
        def.labels.insert("path".into(), path.unwrap_or_default());
        let modified = modified.map(|modified| ("modified".into(), modified));
        def.labels.extend(modified);
        def.terminal = terminal.into();
        Ok(pb::ParseReply {
            def: def.into(),
            ..Default::default()
        })
    }

    async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
        Ok(pb::EventsReply::default())
    }
}

/// heph's executor. Its artifacts are at `path`, if there is one.
struct Deps {
    objects: Arc<Objects>,
    path: Option<&'static str>,
}

impl executor::Executor for Deps {
    fn note_dep(&self, _: pb::NoteDepRequestView<'_>, _: Cx) -> anyhow::Result<pb::NoteDepReply> {
        Ok(pb::NoteDepReply::default())
    }

    fn result(
        self: Arc<Self>,
        _: pb::ResultRequestView<'_>,
        _: Cx,
    ) -> impl Future<Output = anyhow::Result<(Encoded<pb::ResultReply>, Refs)>> + Send + 'static
    {
        std::future::ready(Err(anyhow::anyhow!("nobody asks")))
    }

    fn files(
        &self,
        _: pb::FilesRequestView<'_>,
        cx: Cx,
    ) -> anyhow::Result<(Encoded<pb::FilesReply>, Refs)> {
        let content = self.objects.serving(cx.line(), |arrived| {
            arrived.start::<artifact::op::Read>(|_, _, reply| {
                reply.with(async { Ok(b"content"[..].into()) })
            })
        });
        let file = pb::LocalFileView {
            path: self.path,
            modified: self.path.map(|_| "noon"),
            ..Default::default()
        };
        let artifact = pb::ArtifactView {
            content: Some(0),
            file: file.into(),
            ..Default::default()
        };
        let reply = pb::FilesReplyView {
            artifacts: vec![artifact].into(),
            ..Default::default()
        };
        Ok((Encoded::of(reply, cx.terms())?, content.into()))
    }
}

/// `route`, and the ids of the ops that reach it.
fn noting(
    route: impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
) -> (
    impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static,
    Noted<u32>,
) {
    let ids = Noted::default();
    let seen = ids.clone();
    let route = move |arrived: Arrived<'_>| {
        note(&seen, arrived.op());
        route(arrived)
    };
    (route, ids)
}

/// heph calls the plugin with a message that number 12 changed. The plugin calls heph with an op that
/// number 12 replaced, and whose view it changed too. At every number, both sides get what the other
/// one meant.
#[test]
fn both_sides_call_at_every_number() {
    for number in 1..=NEWEST {
        let line = line_at(number);
        let served = driver::Entry::new("compile", Compile).serve(&features_at(number));
        let (route, to_plugin) = noting(served.route);
        let connection = connect(line.serve(route).into_object(), Arc::new(Nothing));
        let driver = driver::Handle::new(line.root(connection.peer()));

        let objects = Arc::new(Objects::default());
        let deps = Arc::new(Deps {
            objects: objects.clone(),
            path: Some("/a/path"),
        });
        let (route, to_heph) = noting(move |arrived| executor::route(&deps, arrived));
        let mut refs = Refs::default();
        let asker = pb::Asker::default().with_executor(refs.push(objects.serving(&line, route)));
        let request = pb::ParseRequest {
            asker: asker.into(),
            ..Default::default()
        };
        let parsed = block_on(driver.parse(request, refs));
        let def = parsed.unwrap_or_else(|e| panic!("at {number}: {e:#}")).def;
        assert_eq!(def.hash.as_deref(), Some("content"), "at {number}");
        assert_eq!(def.labels["path"], "/a/path", "at {number}");
        // Number 12 brought this field and the message that holds it. Below 12 the field's feature is
        // off, so the value is dropped before the converter of 12 runs.
        let modified = def.labels.get("modified").map(String::as_str);
        let expected = (number >= 12).then_some("noon");
        assert_eq!(modified, expected, "at {number}");
        assert_eq!(def.terminal.pty, Some(true), "at {number}");
        assert_eq!(all(&to_plugin), [2]);
        let files = if number < 12 { 24 } else { 25 };
        assert_eq!(all(&to_heph), [files], "at {number}");
        assert_eq!((objects.held(), connection.live_objects()), (0, 0));
    }
}

/// A one-way op that replaced another one. The toy has no such op, so the test makes one.
enum Said {}
impl Op<Session> for Said {
    const ID: u32 = 99;
    const NAME: &'static str = "heph.said";
    type Request = <Log as Op<Session>>::Request;
    type Reply = <Log as Op<Session>>::Reply;
    fn id(number: u32) -> u32 {
        if number < 12 { 98 } else { Self::ID }
    }
}

/// A function that sends an op, and the op's id at a number.
type Sent = (fn(&Remote), fn(u32) -> u32);

const REPLACED: [Sent; 4] = [
    (
        |to| drop(to.call::<Files>(pb::FilesRequestView::default())),
        |number| if number < 12 { 24 } else { 25 },
    ),
    (
        |to| drop(to.start::<Settled>(one_settled())),
        |number| match number {
            ..12 => 15,
            12..14 => 17,
            _ => 23,
        },
    ),
    (
        |to| drop(to.start::<Exec>(shell())),
        |number| if number < 12 { 26 } else { 27 },
    ),
    (
        |to| drop(to.notify::<Said>(pb::LogRequestView::default())),
        |number| if number < 12 { 98 } else { 99 },
    ),
];

fn one_settled() -> pb::SettledRequest {
    pb::SettledRequest {
        targets: vec!["//a:b".into()],
        ..Default::default()
    }
}

fn shell() -> pb::ExecRequest {
    pb::ExecRequest {
        argv: ["sh", "-c", "ls"].map(Into::into).into(),
        ..Default::default()
    }
}

/// This fails if any code sends `Op::ID`, which is only right at the newest number.
#[test]
fn an_op_is_sent_under_the_id_of_its_number() {
    for number in 1..=NEWEST {
        let line = line_at(number);
        let (route, ids) = noting(|arrived| arrived.unknown());
        let route = Arc::new(route);
        let root = line.serve(move |arrived| {
            if arrived.op() != Create::ID {
                return route(arrived);
            }
            let route = route.clone();
            arrived.start::<Create>(|_, cx, reply| {
                let own = cx.line().serve(move |arrived| route(arrived));
                let mut component = pb::Component::default().with_object(0);
                component.kind = Some(pb::HookDecl::default().into());
                let components = vec![component];
                let created = pb::CreateReply {
                    components,
                    ..Default::default()
                };
                reply.with(async move { Ok((created, own.into())) })
            })
        });
        let connection = connect(root.into_object(), Arc::new(Nothing));
        let root = line.root(connection.peer());
        let created = block_on(root.start::<Create>(pb::CreateRequest::default()));
        let (_, mut refs) = created.expect("a reply");
        let object = refs.take(Some(0)).expect("an object");
        for (send, id) in REPLACED {
            for to in [&root, &object] {
                ids.lock().expect("unpoisoned").clear();
                send(to);
                assert_eq!(all(&ids), [id(number)], "at {number}");
            }
        }
    }
}

/// The toy, but the op that opens the connection is one that replaced another op.
struct Reopened;
impl Protocol for Reopened {
    const SCHEMA: &'static Schema = &Schema {
        create: 26,
        ..SCHEMA
    };
}

/// The session also recognizes `create` by the id that is sent, not by `Op::ID`. Before number 12, the id
/// 26 is `runner.exec`.
#[test]
fn create_is_known_by_the_id_that_is_sent() {
    let sent = |number| {
        let line = line_of(Reopened::SCHEMA, number);
        let connection = connect(Arc::new(Nothing), Arc::new(Nothing));
        let root = line.root(connection.peer());
        let sent = block_on(root.start::<Exec>(shell()));
        format!("{:#}", sent.expect_err("nothing serves it"))
    };
    let only = "`runner.exec` is only sent to open a connection";
    assert_eq!(sent(11), only);
    assert_ne!(sent(12), only);

    let opened = |number| {
        let sides = Sides::new(1..=number, 1..=number);
        let accept = sides.serving::<Reopened>(|arrived| arrived.unknown());
        let handshake = sides.open::<Reopened>(accept).expect("a handshake");
        let created = handshake.create::<Exec, _>(|_| shell(), |_| Ok(()));
        block_on(created)
            .map(drop)
            .expect_err("no digest")
            .to_string()
    };
    assert_ne!(opened(11), "`runner.exec` is not `create`");
    assert_eq!(opened(12), "`runner.exec` is not `create`");
    // The toy's real `create` is accepted at an older number too.
    let sides = Sides::new(1..=11, 1..=11);
    let accept = sides.serving::<Toy>(|arrived| arrived.unknown());
    let handshake = sides.open::<Toy>(accept).expect("a handshake");
    let created = handshake.create::<Create, _>(request, |_| Ok(()));
    let error = block_on(created).map(drop).expect_err("nothing serves it");
    assert!(error.to_string().starts_with("calling plugin.create"));
}

/// An older peer. It records what it is sent, and answers with fixed bytes.
pub struct Older {
    pub objects: Arc<Objects>,
    pub answer: Vec<u8>,
    pub refs: usize,
    pub got: Noted<(u32, Vec<u8>)>,
}

impl Object for Older {
    fn call(&self, op: u32, request: link::Request<'_>, _: link::Peer) -> link::Outcome {
        note(&self.got, (op, request.data.to_vec()));
        Ok(Message::new(
            self.answer.clone(),
            raw(&self.objects, self.refs),
        ))
    }

    fn start(self: Arc<Self>, op: u32, request: link::Request<'_>, cx: &link::Start) -> Started {
        Started::Ready(self.call(op, request, cx.peer()))
    }
}

/// Serves nothing, and counts as one of `Objects`.
struct Held(#[expect(dead_code, reason = "it is held")] Arc<()>);
impl Object for Held {}

pub fn raw(objects: &Objects, count: usize) -> link::Refs {
    let object = |_| Ref::Local(Arc::new(Held(objects.hold())) as Arc<dyn Object>);
    (0..count).map(object).collect()
}

/// The text of the error, if it is one.
pub fn told(answer: Result<Message, Failure>) -> Result<Message, String> {
    answer.map_err(|failure| match failure {
        Failure::Error(message) => {
            let error = (SCHEMA.read_error)(&message.data, &without(&[]));
            format!("{error:#}")
        }
        failure => format!("{failure:?}"),
    })
}

/// This build calls an older peer. The request and the reply have the form that the peer knows.
#[test]
fn an_older_peer_is_called_in_its_own_messages() {
    let objects = Arc::new(Objects::default());
    let answer = |artifact| {
        let reply = wire::LocalReply {
            artifact: Some(artifact).into(),
            ..Default::default()
        };
        reply.encode_to_vec()
    };
    let old = wire::Artifact {
        content: Some(0),
        path: Some("/old".into()),
        ..Default::default()
    };
    let newer = wire::Artifact {
        path: None,
        file: wire::LocalFile::default().into(),
        ..old.clone()
    };
    for (artifact, path) in [(old, Some("/old")), (newer, None)] {
        let got = Noted::default();
        let older = Older {
            objects: objects.clone(),
            answer: answer(artifact),
            refs: 1,
            got: got.clone(),
        };
        let connection = connect(Arc::new(older), Arc::new(Nothing));
        let deps = executor::Handle::new(line_at(11).root(connection.peer()));
        let request = pb::FilesRequestView {
            addrs: vec![dep("dep")].into(),
            ..Default::default()
        };
        let reply = deps.files(request);
        let sent = wire::LocalRequest {
            addr: wire::Addr {
                name: Some("dep".into()),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        assert_eq!(all(&got), [(24, sent.encode_to_vec())]);
        if let Some(path) = path {
            let (reply, refs) = reply.expect("a reply");
            let artifact = reply.artifacts().first().expect("one");
            assert_eq!((artifact.file.path, refs.len()), (Some(path), 1));
            assert_eq!(objects.held(), 1);
        } else {
            // The reply has a field that number 11 does not have. It is refused before any converter
            // runs, and its reference is ended.
            let error = format!("{:#}", reply.map(drop).expect_err("it is newer"));
            assert!(
                error.starts_with("the reply of executor.files: "),
                "{error}"
            );
        }
        assert_eq!(objects.held(), 0);
    }
}

/// An older peer calls this build with a message that number 12 changed. The change removed one
/// reference, which is ended. The handler finds the other one.
#[test]
fn an_older_peer_calls_in_its_own_messages() {
    let objects = Objects::default();
    let left = Noted::default();
    let refs_left = left.clone();
    let root = line_at(11).serve(move |arrived| {
        let left = refs_left.clone();
        arrived.start::<driver::op::Parse>(|(request, mut refs), _, reply| {
            reply.with(async move {
                ensure!(refs.take(request.asker.executor).is_ok(), "no executor");
                note(&left, refs.len());
                let def = pb::Def {
                    terminal: pb::Terminal::default().with_pty(true).into(),
                    ..Default::default()
                };
                Ok(pb::ParseReply {
                    def: def.into(),
                    ..Default::default()
                })
            })
        })
    });
    let connection = connect(root.into_object(), Arc::new(Nothing));
    let request = wire::ParseRequest {
        trace: Some(0),
        executor: Some(1),
        ..Default::default()
    };
    let refs = raw(&objects, 2);
    let reply = block_on(connection.peer().start(2, &request.encode_to_vec(), refs));
    let reply = told(reply).expect("a reply");
    let reply = wire::ParseReply::decode_from_slice(&reply.data).expect("a message");
    let terminal = &reply.def.terminal;
    let pty = Some(wire::TERMINAL_KIND_PTY);
    assert_eq!((terminal.kind, terminal.pty), (pty, None));
    assert_eq!((all(&left), objects.held()), (vec![1], 0));
}

struct Host;
impl heph::Heph for Host {
    fn log(&self, _: pb::LogRequestView<'_>, _: Cx) {}

    async fn asset(&self, _: pb::AssetRequest, _: Cx) -> anyhow::Result<pb::AssetReply> {
        Ok(pb::AssetReply::default())
    }

    fn uptime(&self, _: pb::UptimeRequest, _: Cx) -> anyhow::Result<pb::UptimeReply> {
        Ok(pb::UptimeReply::default())
    }
}

fn palette(kind: Option<i32>) -> Vec<u8> {
    let terminal = wire::Terminal {
        kind,
        ..Default::default()
    };
    let request = wire::PaletteRequest {
        terminal: terminal.into(),
        sample: Some(0),
        ..Default::default()
    };
    request.encode_to_vec()
}

/// A removed op is still answered for an older peer, whether it is called, started or one-way. From the
/// number that removed it on, it is unknown. Its references end in both cases.
#[test]
fn a_removed_op_is_answered_over_the_session() {
    let objects = Objects::default();
    for number in 1..=NEWEST {
        let line = line_at(number);
        let host = Arc::new(Host);
        let root = line.serve(move |arrived| heph::route(&host, arrived));
        let connection = connect(root.into_object(), Arc::new(Nothing));
        let peer = connection.peer();
        let call = |request: &[u8]| told(peer.call(18, request, raw(&objects, 1)));

        let answer = call(&palette(Some(wire::TERMINAL_KIND_NONE)));
        let refused = call(&palette(None));
        if number < 12 {
            let reply = wire::PaletteReply::decode_from_slice(&answer.expect("a reply").data);
            let kind = reply.expect("a message").terminal.kind;
            assert_eq!(kind, Some(wire::TERMINAL_KIND_NONE));
            assert_eq!(
                refused.map(drop).expect_err("no terminal"),
                "the request of heph.palette: heph.palette: from protocol 11 to 12: \
                 PaletteRequest cannot be said: a palette of no terminal"
            );
        } else {
            assert_eq!(answer.map(drop).expect_err("it is gone"), "NoSuchOp");
            assert_eq!(refused.map(drop).expect_err("it is gone"), "NoSuchOp");
        }
        assert_eq!((objects.held(), connection.live_objects()), (0, 0));

        // A started op, and a one-way op. The one-way op is served, not lost: only the broken one
        // counts as unserved.
        let banner = told(block_on(peer.start(20, &[], link::Refs::none())));
        assert_eq!(banner.is_ok(), number < 13, "at {number}");
        if number < 12 {
            peer.notify(19, &wire::BeepRequest::default().encode_to_vec());
            assert_eq!(line.unserved(), 0);
            peer.notify(19, &[0xff]);
            assert_eq!(line.unserved(), 1);
        }
    }
}

/// If an older number cannot express a reply, the call fails, and the references of the reply end.
#[test]
fn a_reply_that_is_refused_ends_its_references() {
    let objects = Arc::new(Objects::default());
    for number in [11, 12] {
        let line = line_at(number);
        let deps = Arc::new(Deps {
            objects: objects.clone(),
            path: None,
        });
        let root = line.serve(move |arrived| executor::route(&deps, arrived));
        let connection: Connection = connect(root.into_object(), Arc::new(Nothing));
        let deps = executor::Handle::new(line.root(connection.peer()));
        let request = pb::FilesRequestView {
            addrs: vec![dep("dep")].into(),
            ..Default::default()
        };
        let reply = deps.files(request);
        if number == 12 {
            reply.expect("a reply");
        } else {
            let error = format!("{:#}", reply.map(drop).expect_err("no path"));
            assert!(error.contains("a file without a path"), "{error}");
        }
        assert_eq!((objects.held(), connection.live_objects()), (0, 0));
    }
}
