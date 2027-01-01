//! Features that heph and a plugin do not both have. Without such a feature a build gives the same bytes
//! under the same keys. The features that are a kind of component are tested in the engine's
//! `protocol_library/protocol_kinds_off.rs`.

use super::engine::{engine_with, engine_without, made, target};
use super::features::{loaded_without, saying};
use super::presenters::{Acts, OPS};
use super::runs::{attached_by, ran_by};
use super::sources::{Answers, Heph, source_of};
use super::*;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::RunnerCtx;
use hmodel::htmatcher::{CodegenKind, MatchResult};
use hplugin::credential::source::{Acquired, LoginRequest};
use hplugin::driver::ParseRequest;
use hplugin::provider::TargetSpec;
use plugin_abi::agree::Switches;
use plugin_abi::feature::{Class, Fallback, Feature, Side};
use plugin_abi::protocol::{features as f, heph_hello};
use serde_json::json;

/// What an engine makes of a target.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Built {
    def_hash: Vec<u8>,
    hashin: String,
    pub(super) text: String,
}

pub(super) async fn built(engine: Arc<Engine>, addr: &str) -> Built {
    let text = made(engine.clone(), addr).await.expect("a build");
    let addr = parse_addr(addr).expect("an address");
    let state = engine.new_state();
    let def = engine.clone().get_def(state.clone(), &addr).await;
    let meta = engine.meta(state, &addr).await.expect("its key");
    Built {
        def_hash: def.expect("its def").target_def.hash.clone(),
        hashin: meta.hashin,
        text,
    }
}

/// What the plugins wrote to `ran` since the last call: the runs, and how artifacts were read.
pub(super) fn noted(ran: &Path) -> (String, Vec<String>) {
    let notes = std::fs::read_to_string(ran).expect("a file");
    std::fs::write(ran, "").expect("a file");
    let words = notes.split_whitespace().map(str::to_owned);
    let (mut reads, runs): (Vec<_>, Vec<_>) = words.partition(|word| word.starts_with("by_"));
    // The provider may be asked more than once.
    reads.dedup();
    (runs.join(" "), reads)
}

/// Builds the target `addr` over one cache with the feature and then without it, and over another cache in
/// the other order. Each time the second build must find the result of the first under the same key.
/// Returns the output with the feature and the output without it, each from its own run.
///
/// `engine` gets its root, the file of the runs, and whether the feature is on. `reads` gives the
/// expected ways to read artifacts, with the feature on or off.
async fn same_key_either_way(
    addr: &str,
    engine: impl Fn(&Path, &Path, bool) -> Arc<Engine>,
    runs: &str,
    reads: fn(bool) -> &'static [&'static str],
) -> [String; 2] {
    let (mut with, mut without) = (String::new(), String::new());
    for first in [true, false] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let ran = dir.path().join("ran");
        std::fs::write(&ran, "").expect("a file");
        let mut before: Option<Built> = None;
        for on in [first, !first] {
            let built = built(engine(dir.path(), &ran, on), addr).await;
            let (ran, read) = noted(&ran);
            let at = format!("{addr}, first on: {first}, on: {on}");
            assert_eq!(read, reads(on), "{at}");
            match before.take() {
                None => {
                    assert_eq!(ran, runs, "{at}");
                    *(if on { &mut with } else { &mut without }) = built.text.clone();
                    before = Some(built);
                }
                Some(before) => {
                    assert_eq!(built, before, "{at}");
                    assert_eq!(ran, "", "{at}: it is a cache hit");
                }
            }
        }
    }
    [with, without]
}

/// The plugin reads an artifact piece by piece where heph names no file.
#[tokio::test(flavor = "multi_thread")]
async fn without_artifact_local_path_the_build_is_the_same() {
    let at = (0..18).map(|nth| format!("a/d/{nth}")).collect::<Vec<_>>();
    let at = at.join(" ");
    let engine = |root: &Path, ran: &Path, on: bool| {
        let file = ran.to_str().expect("a path");
        // heph's cache keeps an archive as a separate file only if it is larger than 8 MiB, and stores it
        // unchanged only if its content is already compressed. The first bytes of a zip file make this
        // text look compressed.
        let says = format!("PK\x03\x04{}", "text ".repeat(100_000));
        let asked = [("says", &*says), ("at", &*at), ("file", file)];
        let without = if on { "" } else { "artifact.local_path" };
        let targets = vec![target("//a:asked", &asked)];
        engine_without(root, targets, &["makes", "fixture"], without)
    };
    let (addr, runs) = ("//a:reads_quietly", "asked reads_quietly");
    let reads = |on: bool| -> &[&str] { if on { &["by_path"] } else { &["by_pieces"] } };
    let [on, off] = same_key_either_way(addr, engine, runs, reads).await;
    assert_eq!(on, off);
    assert!(at.split(' ').all(|file| on.contains(file)), "{on}");
}

/// The protocol number is in no key. A plugin of the newest number finds what a plugin of number 1 has
/// built, and the other way round.
#[tokio::test(flavor = "multi_thread")]
async fn with_an_older_plugin_the_build_is_the_same() {
    let engine = |root: &Path, ran: &Path, newest: bool| {
        let file = ran.to_str().expect("a path");
        let user = [("says", "user: "), ("needs", "//a:dep"), ("file", file)];
        let targets = vec![
            target("//a:dep", &[("says", "from dep"), ("file", file)]),
            target("//a:user", &user),
        ];
        let engine = || engine_with(root, targets, &["makes"], Vec::new());
        saying(if newest { "" } else { "older" }, engine).expect("a library")
    };
    let texts = same_key_either_way("//a:user", engine, "dep user", |_| &[]).await;
    assert_eq!(texts, ["user: from dep"; 2]);
}

/// heph asks the runner for a route only for a target that gets a credential over a connection to heph.
/// Without the feature there is no route, and every other target runs in the same way.
#[tokio::test(flavor = "multi_thread")]
async fn without_runner_host_route_the_build_is_the_same() {
    const OFF: &str = "-runner.host_route";
    let runner = json!({"version": 1, "fingerprint": "f", "runner": "elsewhere",
                        "config": {"do": "wraps", "route": "direct"}});
    let engine = |root: &Path, ran: &Path, on: bool| {
        let file = ran.to_str().expect("a path");
        let json = runner.to_string();
        let user = [("runner", "//a:runner.json"), ("file", file)];
        let targets = vec![
            target("//a:runner.json", &[("says", &json), ("file", file)]),
            target("//a:user", &user),
        ];
        let plugins = ["makes", "runs_elsewhere"];
        let engine = || engine_with(root, targets, &plugins, Vec::new());
        saying(if on { "" } else { OFF }, engine).expect("a library")
    };
    let texts = same_key_either_way("//a:user", engine, "runner.json user", |_| &[]).await;
    // `ASKED` is left out: it holds the id of the run, which differs each time.
    let [on, off] = texts.map(|text| {
        let lines = text.lines().filter(|line| !line.starts_with("ASKED="));
        lines.map(str::to_owned).collect::<Vec<_>>()
    });
    assert_eq!(on, off);
    assert!(on.contains(&"MARK=f".to_owned()), "{on:?}");

    let (config, token) = (&runner["config"], StdCancellationToken::new());
    for (edits, wanted) in [
        ("", None),
        (
            OFF,
            Some("the runner does not say how a target that it runs reaches heph"),
        ),
    ] {
        let loaded = saying(edits, || loaded("runs_elsewhere")).expect("a library");
        let loaded = loaded.expect("a plugin");
        let runner = loaded.runners.first().expect("a runner");
        let ctx = RunnerCtx {
            addr: "//a:runner.json",
            fingerprint: "f",
            config,
            visible_dirs: &[],
            request_id: None,
            ctoken: &token,
            tty: false,
        };
        let endpoint = ClientEndpoint::HelperSocket {
            path: "/run/s".into(),
            command: "/bin/heph".into(),
        };
        let reason = match runner.route_to_client(&ctx, &endpoint).await {
            ClientRoute::Direct => None,
            ClientRoute::Unreachable { reason } => Some(reason),
            _ => panic!("another route"),
        };
        assert_eq!(reason.as_deref(), wanted, "{edits:?}");
    }
}

/// Without the feature, heph does not know `has_copy`, so a query for copies resolves the target. The
/// other listed facts still arrive. `crates/e2e/tests/e2e/listed_facts.rs` tests that the answer and
/// the keys stay the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_listed_has_copy_is_known_where_both_have_it() {
    let heph = |max: Option<&str>, without: Option<&str>| {
        let own = heph_hello("heph").expect("its hello");
        let switches = Switches::parse(max.map(AsRef::as_ref), without.map(AsRef::as_ref), &own);
        switches.expect("switches")
    };
    for (switches, plugin, has_copy) in [
        (heph(None, None), "", Some(false)),
        // An older plugin, an older heph, and both.
        (heph(None, None), "older", None),
        (heph(Some("2"), None), "", None),
        (heph(Some("2"), None), "older", None),
        // Of one number, and without the feature.
        (heph(None, Some("listed.has_copy")), "", None),
    ] {
        let at = format!("{switches:?}, plugin: {plugin:?}");
        let home = tempfile::tempdir().expect("heph's home");
        let mut given = given("fixture", home.path());
        given.switches = switches;
        let loaded = saying(plugin, || load(&library(), &given, Handle::current()));
        let provider = only(loaded.expect("the library").expect(&at));
        let (hears, _heard) = channel();
        let token = StdCancellationToken::new();
        let listed = list(&provider, "no_copy_2", Arc::new(Hears(hears)), &token).await;
        let listed: Vec<_> = listed
            .expect(&at)
            .collect::<anyhow::Result<_>>()
            .expect(&at);
        assert_eq!(listed.len(), 2, "{at}");
        for ListResponse { addr, facts, .. } in listed {
            assert_eq!(facts.driver(), Some("d"), "{at}");
            assert_eq!(facts.has_copy(), has_copy, "{at}");
            let copies = Matcher::Codegen(CodegenKind::Copy).matches_listed(&addr, &facts);
            let expected = match has_copy {
                Some(_) => MatchResult::MatchNo,
                None => MatchResult::MatchShrug,
            };
            assert_eq!(copies, expected, "{at}");
        }
    }
}

/// The features whose use is refused where they are off. Each has the two parts of the sentence that the
/// user reads: what lacks the feature, and what helps.
pub(super) const REFUSED: [(&Feature, &str, &str); 7] = [
    // A plugin leaves out what heph lacks, so this plugin reports that heph does not have the feature.
    (&f::PROVIDER, "this heph does not have", "upgrade heph"),
    (&f::CREDENTIAL_PRESENTER_MERGE, OLD_PLUGIN, NEWER_PLUGIN),
    (&f::CREDENTIAL_PRESENTER_HELPER, OLD_PLUGIN, NEWER_PLUGIN),
    (&f::CREDENTIAL_PRESENTER_LISTENER, OLD_PLUGIN, NEWER_PLUGIN),
    (&f::CREDENTIAL_SOURCE_SIGN_IN, OLD_PLUGIN, NEWER_PLUGIN),
    // This sentence comes from the plugin. The feature is of protocol number 1, so every heph has it. The
    // plugin therefore blames the connection between the two, and then no upgrade helps.
    (
        &f::PLUGIN_ASSETS,
        "the plugin's connection cannot carry",
        NO_UPGRADE,
    ),
    (&f::RUN_ATTACHED, HELD_BACK, "unset it"),
];
/// The features without which a build is the same. Each has its own test in this file, except
/// `failure.log_id`, whose test is in `hooks.rs`.
const SAME: [&Feature; 4] = [
    &f::ARTIFACT_LOCAL_PATH,
    &f::FAILURE_LOG_ID,
    &f::LISTED_HAS_COPY,
    &f::RUNNER_HOST_ROUTE,
];
/// The features of protocol number 2 or later that have a test in which heph speaks only up to the number
/// before.
const WITH_AN_OLDER_HEPH: [&Feature; 2] = [&f::FAILURE_LOG_ID, &f::LISTED_HAS_COPY];

/// Fails for a new feature until somebody writes down what a build does without it.
#[test]
fn every_feature_has_a_row() {
    // The engine's test covers every kind, and fails on a kind that it does not know.
    let kinds = f::ALL.iter().copied();
    let kinds = kinds.filter(|f| f.class == Class::Kind && f.fallback == Fallback::Drop);
    let refused = REFUSED.iter().map(|(feature, ..)| *feature);
    let rows = refused.chain(SAME).chain(kinds);
    let mut rows: Vec<_> = rows.map(|f| f.name).collect();
    rows.sort_unstable();
    let mut all: Vec<_> = f::ALL.iter().map(|f| f.name).collect();
    all.sort_unstable();
    let without_a_row: Vec<_> = all.iter().filter(|name| !rows.contains(name)).collect();
    assert!(
        without_a_row.is_empty(),
        "{without_a_row:?}: say in `REFUSED` how its use is refused, or in `SAME`, with a test, that a \
         build is the same without it"
    );
    assert_eq!(rows, all, "each has one row");
    assert_eq!(all.len(), 19);
    for feature in f::ALL {
        let Feature { name, since, .. } = feature;
        assert_eq!(
            *since > 1,
            WITH_AN_OLDER_HEPH.contains(feature),
            "`{name}` is of number {since}: a side that is older does not know its name, which no row \
             here has. It needs a test in which heph speaks up to {} only (`HEPH_PROTOCOL_MAX`, the \
             first argument of `Switches::parse`), and is then in `WITH_AN_OLDER_HEPH`",
            since - 1
        );
    }
}

const NO_UPGRADE: &str = "an upgrade of heph or of the plugin does not help";
/// How these tests take a feature from heph.
const HELD_BACK: &str = "the environment variable HEPH_PROTOCOL_WITHOUT turns off";
/// The plugin speaks the newest protocol number, and says that it does not have the feature.
const OLD_PLUGIN: &str = "the plugin was built without";
const NEWER_PLUGIN: &str = "install a newer release of the plugin";

/// Runs `f`, which loads plugins, without the features `off`. The side that provides a feature lacks it: the
/// plugin leaves it out of its hello, or heph holds it back. `f` gets the names that heph has to hold back.
pub(super) fn lacking<T>(off: &[&Feature], f: impl FnOnce(&str) -> T) -> T {
    let names = |side: Side, before: &str| {
        let names = off.iter().filter(|off| off.side == side);
        let names = names.map(|off| format!("{before}{}", off.name));
        names.collect::<Vec<_>>().join(",")
    };
    let held_back = names(Side::Heph, "");
    saying(&names(Side::Plugin, "-"), || f(&held_back)).expect("a library")
}

/// Every use of `feature` and how it ended, with the features `off` missing.
pub(super) async fn uses(
    feature: &Feature,
    off: &[&Feature],
) -> Vec<(&'static str, anyhow::Result<()>)> {
    let of_presenter = async |ops: &[&'static str]| {
        let (acts, mut ends) = (lacking(off, |_| Acts::new()), Vec::new());
        for op in ops {
            let asked = tokio::time::timeout(LONG, acts.ask(op, &json!({}))).await;
            ends.push((*op, asked.expect("it ends").map(drop)));
        }
        ends
    };
    match feature.name {
        "provider" => {
            let loaded = lacking(off, |without| loaded_without("fixture", without));
            vec![("its targets", loaded.map(drop))]
        }
        "credential_presenter.merge" => of_presenter(&["merge"]).await,
        "credential_presenter.helper" => of_presenter(&["respond"]).await,
        "credential_presenter.listener" => of_presenter(&["admit", "serve"]).await,
        "credential_source.sign_in" => {
            let (source, heph) = (
                lacking(off, |_| source_of("signs_in")),
                Heph::new(Answers::Well),
            );
            let told = json!({"state": ["the portal"], "asks": [["state_dir"]]});
            let signs_in = source.sign_in().expect("somebody who answers");
            let login = signs_in.login(&heph, &told, LoginRequest::default());
            let (decl, login, status) = (
                signs_in.decl(&told).await,
                login.await,
                signs_in.status(&heph, &told).await,
            );
            vec![
                ("decl", decl.map(drop)),
                ("login", login.map(drop)),
                ("status", status.map(drop)),
            ]
        }
        "plugin.assets" => {
            let loaded = lacking(off, |without| loaded_without("reads_an_asset", without));
            vec![("its files", loaded.map(drop))]
        }
        "run.attached" => {
            let loaded = lacking(off, |without| loaded_without("drives", without));
            let ran = attached_by(loaded.expect("a plugin")).await;
            // The same driver still builds a target, in a run whose output heph captures.
            let loaded = lacking(off, |without| loaded_without("drives", without));
            let loaded = loaded.expect("a plugin");
            let (_, driver) = loaded.drivers.first().expect("one driver");
            ran_by(&**driver).await.expect("a run that is captured");
            vec![("a run in heph's place", ran)]
        }
        // Fails the test both with the feature and without it.
        _ => vec![("?", Err(anyhow::anyhow!("say here how it is used")))],
    }
}

/// Only what needs the feature is refused, before anything crosses. The text names the feature, and says who
/// has to upgrade if that helps. A plugin that does not need the feature is loaded, and its targets have the
/// same keys.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_feature_that_is_refused_only_its_use_is() {
    // Collected over all rows, so that one wrong row does not hide another.
    let mut wrong = Vec::new();
    for (feature, lacks, upgrade) in REFUSED {
        let name = feature.name;
        let sentence = format!("{lacks} `{name}`: {}; {upgrade}", feature.effect);
        for (used, end) in uses(feature, &[feature]).await {
            let why = end.err().map(|why| format!("{why:#}"));
            let says = |text: &str| why.as_ref().is_some_and(|why| why.contains(text));
            // `run.attached` is used by a target, so its error names the target, once. The type that
            // wraps a failed run adds no text.
            let of_a_target = format!(": //a:script_attached: {sentence}.");
            let is_said =
                |why: &String| without_name("drives", "plugin \"drives\": ", why) == of_a_target;
            let said = name != "run.attached" || why.as_ref().is_some_and(is_said);
            if !says(&sentence) || says("its author") || !said {
                wrong.push(format!("{name}, {used}: {why:?}"));
            }
        }
        for (used, end) in uses(feature, &[]).await {
            // `plugin.assets` fails even with the feature, because this test has no engine to give assets.
            let why = end.err().map(|why| format!("{why:#}"));
            let refused = why.as_ref().is_some_and(|why| why.contains(name));
            assert!(!refused, "{name}, {used}: {why:?}");
            assert_eq!(why.is_some(), name == "plugin.assets", "{used}: {why:?}");
        }

        let other = lacking(&[feature], |without| loaded_without("makes", without));
        let other = other.expect("a plugin that does not need it");
        let of_kinds = other.off.iter().map(|(kind, _)| kind.name);
        let is_kind = feature.class == Class::Kind;
        assert_eq!(
            of_kinds.collect::<Vec<_>>(),
            &[name][..usize::from(is_kind)]
        );

        let engine = |root: &Path, ran: &Path, on: bool| {
            let file = ran.to_str().expect("a path");
            let user = [("says", "user: "), ("needs", "//a:dep"), ("file", file)];
            let targets = vec![
                target("//a:dep", &[("says", "from dep"), ("file", file)]),
                target("//a:user", &user),
            ];
            let off = [feature];
            lacking(if on { &[] } else { &off }, |without| {
                engine_without(root, targets, &["makes"], without)
            })
        };
        let texts = same_key_either_way("//a:user", engine, "dep user", |_| &[]).await;
        assert_eq!(texts, ["user: from dep"; 2], "{name}");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// heph refuses the def as soon as the driver returns it. Otherwise heph would take the target for one that
/// is no entrypoint. A driver whose defs have no entrypoint does not need the feature.
#[tokio::test(flavor = "multi_thread")]
async fn without_run_attached_only_a_def_with_an_entrypoint_is_refused() {
    let off = &f::RUN_ATTACHED;
    let refused = format!("{HELD_BACK} `{}`: {}; unset it", off.name, off.effect);
    for (plugin, has_one) in [("defines", true), ("drives", false)] {
        for without in ["", off.name] {
            let at = format!("{plugin}, without {without:?}");
            let loaded = loaded_without(plugin, without).expect(&at);
            let (name, driver) = loaded.drivers.first().expect("one driver");
            let request = ParseRequest {
                request_id: "a request".to_owned(),
                target_spec: Arc::new(TargetSpec {
                    addr: parse_addr("//a:t").expect("an address"),
                    driver: name.clone(),
                    ..Default::default()
                }),
            };
            let parsed = driver.parse(request, &StdCancellationToken::new()).await;
            match parsed {
                Ok(parsed) => {
                    assert!(!has_one || without.is_empty(), "{at}: it is parsed");
                    assert_eq!(parsed.target_def.entrypoint.is_some(), has_one, "{at}");
                }
                Err(why) => {
                    let why = format!("{why:#}");
                    assert!(has_one && !without.is_empty(), "{at}: {why}");
                    assert!(why.contains(&refused), "{at}: {why}");
                }
            }
        }
    }
}

/// Without an ability, a presenter still answers every op that does not need it, and a source still gives
/// what it has.
#[tokio::test(flavor = "multi_thread")]
async fn without_an_ability_every_other_op_answers() {
    for (ability, gone) in [
        (&f::CREDENTIAL_PRESENTER_MERGE, &["merge"][..]),
        (&f::CREDENTIAL_PRESENTER_HELPER, &["respond"]),
        (&f::CREDENTIAL_PRESENTER_LISTENER, &["admit", "serve"]),
    ] {
        let without = lacking(&[ability], |_| Acts::new());
        let with = Acts::new();
        let told = json!({});
        for op in OPS.iter().filter(|op| !gone.contains(op)) {
            let [without, with] = [&without, &with].map(|acts| acts.ask(op, &told));
            let without = tokio::time::timeout(LONG, without).await;
            let without = without.expect("it ends").expect(op);
            assert_eq!(without, with.await.expect(op), "{}, {op}", ability.name);
        }
    }

    let off: &[&Feature] = &[&f::CREDENTIAL_SOURCE_SIGN_IN];
    let (heph, told) = (Heph::new(Answers::Well), json!({}));
    let mut said = Vec::new();
    for off in [&[], off] {
        let source = lacking(off, |_| source_of("signs_in"));
        // A credential can be declared and used without a sign-in, so this is no reason to upgrade.
        let decl = source.sign_in_decl(&told).await;
        assert_eq!(decl.expect("an answer"), None, "{off:?}");
        let probed = source.probe(&heph, &told).await.expect("an answer");
        let acquired = source.acquire(&heph, &told).await.expect("a credential");
        let Acquired::Material(acquired) = acquired else {
            panic!("{off:?}: it wants a login");
        };
        said.push(format!("{probed:?} {:?}", acquired.fields));
    }
    assert_eq!(said.first(), said.last());
}

/// Without an ability the plugin is loaded, and its presenter declares what it can still do. The files that
/// it merges stay in the declaration. Without them heph would refuse the presenter's config keys as
/// undeclared, and would not tell the user to upgrade.
#[tokio::test(flavor = "multi_thread")]
async fn a_presenter_without_an_ability_is_still_there() {
    let declares = |edits: &str| {
        let loaded = saying(edits, || loaded("acts")).expect("a library");
        let loaded = loaded.unwrap_or_else(|why| panic!("{edits}: {why:#}"));
        let decl = loaded
            .presenters
            .first()
            .expect("a presenter")
            .declaration();
        let keys = !decl.config_keys.is_empty() && !decl.merged_files.is_empty();
        [decl.responds, decl.listener.is_some(), keys]
    };
    assert_eq!(declares(""), [true; 3]);
    for (ability, left) in [
        ("helper", [false, true, true]),
        ("listener", [true, false, true]),
        ("merge", [true; 3]),
    ] {
        let off = format!("-credential_presenter.{ability}");
        assert_eq!(declares(&off), left, "{off}");
    }
}
