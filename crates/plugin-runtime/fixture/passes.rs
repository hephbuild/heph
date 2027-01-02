//! A plugin whose hosts pass on. Its guests are libraries too, `fixture/plugin.rs` in the tests, and it
//! has a connection of its own with each: what goes through has an id in two tables.

use anyhow::{Context as _, ensure};
use plugin_abi::agree::Hello;
use plugin_abi::link::{ConnectError, Connected, Connection};
use plugin_sdk::host::{GuestFiles, RequiresError};
use plugin_sdk::relay::{
    GuestEnd, HephEnd, Message, Object, Outcome, Peer, Ref, Refs, Refusal, Relay, RelayInfo,
    Request, Start, Started, encode_error, pass_guest_on, pass_heph_on,
};
use plugin_sdk::{CreateCx, Plugin, PluginDef, async_trait, heph};
use serde::Deserialize;
use std::any::Any;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

// What this plugin says of itself. What a guest says is changed in the guest's library.
mod says;

plugin_sdk::export!(PluginDef::new(build).says(says::edit));

fn build(_: CreateCx) -> anyhow::Result<Plugin> {
    let relay = |name, carries| {
        let lives = Mutex::default();
        Arc::new(Passes {
            name,
            carries,
            lives,
        })
    };
    let all = vec![
        heph::ARTIFACT_LOCAL_PATH.name(),
        heph::PLUGIN_ASSETS.name(),
        heph::RUN_ATTACHED.name(),
        // The plugin provides these, so `heph` has no constant for them.
        "driver.network_check",
        "run.ca_bundle",
    ];
    Ok(Plugin::new()
        .relay(relay("passes", all))
        .relay(relay("bare", Vec::new())))
}

struct Passes {
    name: &'static str,
    carries: Vec<&'static str>,
    /// Those of the guests that can die, by their names.
    lives: Mutex<BTreeMap<String, Arc<Life>>>,
}

/// What a test has the host do with a guest, in `requires`.
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Does {
    /// The edits of the guest's hello, as `fixture/says.rs` has them.
    says: String,
    /// The guest dies when `check_requires` is asked with [`Self::dies`].
    mortal: bool,
    /// Kills the guest of that name.
    dies: bool,
    /// How `open` goes wrong once the guest is there.
    wrong: Option<Wrong>,
    /// Where `open` stops for good, and the file in which it says so.
    waits: Option<(Stage, PathBuf)>,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Stage {
    BeforeTheGuest,
    WithTheGuest,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Wrong {
    Fails,
    Panics,
    /// The guest says no.
    Refuses,
    /// It has no root, and does not say no.
    HasNoRoot,
    /// Its hello is none.
    HasNoHello,
    /// The host changes one, where it may not.
    ChangesTheGuests,
    ChangesHephs,
}

impl Does {
    fn of(requires: &serde_json::Value) -> Result<Self, RequiresError> {
        let does = Option::deserialize(requires);
        let does = does.map_err(|why| RequiresError::Misshapen(why.to_string()))?;
        Ok(does.unwrap_or_default())
    }

    async fn waits_if(&self, stage: Stage) -> anyhow::Result<()> {
        match &self.waits {
            Some((at, file)) if *at == stage => {
                std::fs::write(file, "begun ")?;
                let _gone = Gone(file);
                std::future::pending().await
            }
            _ => Ok(()),
        }
    }
}

/// Says in the file that the call has ended.
struct Gone<'a>(&'a Path);

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        let _nobody_looks = std::fs::write(self.0, "begun gone");
    }
}

impl Passes {
    fn lives(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Life>>> {
        self.lives.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Relay for Passes {
    fn info(&self) -> RelayInfo {
        RelayInfo::new(self.name, "nothing", &self.carries)
    }

    fn check_requires(
        &self,
        plugin: &str,
        requires: &serde_json::Value,
    ) -> Result<(), RequiresError> {
        if !Does::of(requires)?.dies {
            return Ok(());
        }
        let life = self.lives().remove(plugin);
        let none = || RequiresError::Unmet("no such guest".to_owned());
        life.ok_or_else(none)?.end();
        Ok(())
    }

    #[expect(clippy::panic, reason = "a test is about it")]
    async fn open(&self, guest: GuestFiles, heph: HephEnd) -> anyhow::Result<GuestEnd> {
        let does = Does::of(guest.requires())?;
        does.waits_if(Stage::BeforeTheGuest).await?;
        let library = guest.assets().next().context("its library")?.root();
        let theirs = match does.wrong {
            Some(Wrong::ChangesHephs) => changed(&heph.hello)?,
            _ => heph.hello,
        };
        let root = pass_heph_on(heph.root);
        let native = plugin_link_native::load(library)?;
        let connected = saying(library, &does.says, || {
            native.connect(&theirs, root, encode_error)
        })?;
        let Connected { connection, hello } = match connected {
            Err(ConnectError::Refused { hello }) => return Ok(GuestEnd::new(hello.to_vec(), None)),
            connected => connected?,
        };
        does.waits_if(Stage::WithTheGuest).await?;
        let hello = hello.to_vec();
        let peer = connection.peer();
        Ok(match does.wrong {
            Some(Wrong::Fails) => anyhow::bail!("its host cannot start it"),
            Some(Wrong::Panics) => panic!("a panic in open"),
            Some(Wrong::Refuses) => {
                let hello = Hello {
                    refusal: "not this heph".to_owned(),
                    ..Hello::decode(&hello)?
                };
                GuestEnd::new(hello.encode(), None)
            }
            Some(Wrong::HasNoRoot) => GuestEnd::new(hello, None),
            Some(Wrong::HasNoHello) => {
                let root = pass_guest_on(peer, connection);
                GuestEnd::new(b"no hello".to_vec(), Some(root))
            }
            Some(Wrong::ChangesTheGuests) => {
                let root = pass_guest_on(peer, connection);
                GuestEnd::new(changed(&hello)?, Some(root))
            }
            Some(Wrong::ChangesHephs) | None if does.mortal => {
                let life = Arc::new(Life {
                    dead: watch::Sender::new(false),
                    open: Mutex::new(Some(connection)),
                });
                self.lives().insert(guest.name().to_owned(), life.clone());
                let root = pass_guest_on(peer, Ends(life.clone()));
                GuestEnd::new(hello, Some(Arc::new(Mortal { to: root, life })))
            }
            Some(Wrong::ChangesHephs) | None => {
                GuestEnd::new(hello, Some(pass_guest_on(peer, connection)))
            }
        })
    }
}

/// `hello` with one feature less than it had.
fn changed(hello: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut hello = Hello::decode(hello)?;
    let had = hello.provides.pop();
    ensure!(had.is_some(), "it provides nothing");
    Ok(hello.encode())
}

/// `connect`, whose guest says a hello that `edits` have changed.
fn saying<T>(library: &Path, edits: &str, connect: impl FnOnce() -> T) -> anyhow::Result<T> {
    if edits.is_empty() {
        return Ok(connect());
    }
    type Says = unsafe extern "C" fn(*const u8, usize);
    // SAFETY: it is the library that is loaded next, which does nothing as it is opened.
    let fixture = unsafe { libloading::Library::new(library) }?;
    // SAFETY: `fixture/says.rs` has it with this signature.
    let says = unsafe { fixture.get::<Says>(b"host_fixture_says") }?;
    // SAFETY: the bytes of a text, with their length.
    unsafe { says(edits.as_ptr(), edits.len()) };
    let done = connect();
    // SAFETY: no bytes, at a place that is not null.
    unsafe { says(edits.as_ptr(), 0) };
    Ok(done)
}

/// A guest that can die at any time, as a program can that has a process of its own. To close its
/// connection is not enough for that: a call that runs would go on to its answer.
struct Life {
    dead: watch::Sender<bool>,
    open: Mutex<Option<Connection>>,
}

impl Life {
    fn end(&self) {
        self.dead.send_replace(true);
        let open = self.open.lock();
        let open = open.unwrap_or_else(PoisonError::into_inner).take();
        drop(open);
    }
}

/// Ends the guest as heph lets go of it.
struct Ends(Arc<Life>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// An object of a guest that can die. What the guest sends is made one too, and is bare again when heph
/// gives it back.
struct Mortal {
    to: Arc<dyn Object>,
    life: Arc<Life>,
}

const DEAD: &str = "the plugin has ended by itself; run heph again to start it again";

fn dead() -> Outcome {
    Err(Refusal::Error(encode_error(DEAD).into()))
}

fn each(mut refs: Refs, make: impl Fn(Arc<dyn Object>) -> Arc<dyn Object>) -> Refs {
    let all = (0..).map_while(|at| refs.take(at));
    all.map(|entry| match entry {
        Ref::Local(object) => Ref::Local(make(object)),
        remote => remote,
    })
    .collect()
}

#[expect(clippy::expect_used, reason = "a panic is an error of the op")]
fn bare(object: Arc<dyn Object>) -> Arc<dyn Object> {
    let any: &dyn Any = &*object;
    if !any.is::<Mortal>() {
        return object;
    }
    let object: Arc<dyn Any + Send + Sync> = object;
    let mortal = object.downcast::<Mortal>().ok().and_then(Arc::into_inner);
    mortal.expect("nothing else has it").to
}

fn mortal(life: &Arc<Life>, outcome: Outcome) -> Outcome {
    let make = |to| -> Arc<dyn Object> {
        let life = life.clone();
        Arc::new(Mortal { to, life })
    };
    let all = |Message { data, refs }| Message::new(data, each(refs, make));
    match outcome {
        Ok(message) => Ok(all(message)),
        Err(Refusal::Error(message)) => Err(Refusal::Error(all(message))),
        Err(refusal) => Err(refusal),
    }
}

impl Object for Mortal {
    fn call(&self, op: u32, request: Request<'_>, peer: Peer) -> Outcome {
        if *self.life.dead.borrow() {
            return dead();
        }
        let refs = each(request.refs, bare);
        let request = Request { refs, ..request };
        mortal(&self.life, self.to.call(op, request, peer))
    }

    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        if *self.life.dead.borrow() {
            return Started::Ready(dead());
        }
        let refs = each(request.refs, bare);
        let started = self.to.clone().start(op, Request { refs, ..request }, cx);
        let life = self.life.clone();
        let answer = match started {
            Started::Ready(outcome) => return Started::Ready(mortal(&life, outcome)),
            Started::Future(answer) => answer,
        };
        Started::future(async move {
            let mut dies = life.dead.subscribe();
            // The answer goes with this future: that is what ends the op in the guest.
            tokio::select! {
                biased;
                _ = pin!(dies.wait_for(|dead| *dead)) => dead(),
                outcome = answer => mortal(&life, outcome),
            }
        })
    }
}
