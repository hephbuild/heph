//! The recorded def hash and cache key of a fixed set of targets. They prove
//! that a change of the plugin interface moves no key.
//!
//! - `recorded_hashes/keys.json`: the def hash and the key of each target;
//! - `recorded_hashes/runner_*.json`: the bytes of the `runner.json` that the
//!   devenv and oci runner drivers write, which are in their consumers' keys.
//!
//! What each option of the plugins' drivers moves is in
//! `recorded_hashes/options.json`, recorded by
//! [`hashes_golden`](super::hashes_golden).
//!
//! What targets build is in `recorded_hashes/outputs.json`, recorded by
//! [`recorded_outputs`](super::recorded_outputs).
//!
//! The targets are:
//!
//! - every row of [`driver_dep_address`](super::driver_dep_address);
//! - one of each driver that takes no dep;
//! - each kind of reference;
//! - each way an input can be staged or selected;
//! - consumers of a runner.
//!
//! The drivers that ship in a cdylib are asked twice: linked in, and behind the
//! plugin interface. So is the fixture plugin (`crates/plugin-test-fixture`),
//! whose def says exactly which inputs to key. All answers are compared with one
//! recording, except for what the interface refuses ([`REFUSED`]).
//!
//! A recorded value is the same on every platform and in every checkout. A value
//! that would differ gets a stand-in: see [`pinned`] and [`runner_json`].
//!
//! `HEPH_RECORD_KEYS=1 cargo test -p e2e --test e2e recorded_hashes::` rewrites
//! the files. See [`RULE`] and [`runner_json_is_as_recorded`] for when that is
//! allowed. A change of what targets build (a driver's own format version,
//! `COREUTILS_VERSION`) rewrites them, and its commit says which targets moved
//! and why.

#![expect(
    clippy::indexing_slicing,
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::common::artifact_string;
use super::driver_dep_address::{Bench, Fixed, FixedTarget, MorePlugins, Seam, dep, fill, rows};
use anyhow::Context as _;
use hattach::{EndpointDecl, MetaDecl, TargetMeta};
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use heph::engine::driver_managed::ManagedDriver;
use heph::engine::{OutputMatcher, ResultOptions};
use hmodel::htaddr::parse_addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::TargetAddr;
use hplugin::driver::targetdef::{Entrypoint, Input, InputMode, TargetDef, Workdir};
use hplugin::function::{FunctionCaller, FunctionSlot};
use hplugin::provider::TargetSpec;
use plugin_test_fixture::plain::Plain as _;
use plugin_test_fixture::{Asset, HostSide};
use plugin_testkit::Plugin;
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Rewrites the recorded files instead of comparing with them.
const UPDATE: &str = "HEPH_RECORD_KEYS";

/// Written at the top of `keys.json`.
const RULE: &str = "Def hashes and cache keys. A changed value rebuilds every workspace, so undo \
    what changed it: a value is recorded again only when what its target builds changed. See 'A \
    recorded key never changes' in docs/CACHE_KEYS.md. Adding a target adds a line and changes \
    none. Rewrite with HEPH_RECORD_KEYS=1.";

/// The drivers with no recorded target, and why.
const UNRECORDED: &[(&str, &str)] = &[
    (
        "auth.credential",
        "a credential reaches no target's key; its own keys are recorded in \
         `engine/credential_keys_golden.rs`",
    ),
    (
        "oci.builder_platform",
        "its def hash holds this machine's `DOCKER_HOST` and the like, by design",
    ),
    (
        "plugin",
        "a file of a plugin loaded from its manifest, and the bench loads none",
    ),
];

pub(super) fn recorded(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/e2e/recorded_hashes")
        .join(name)
}

/// The driver as the plugin hands it over.
fn linked(_plugin: &str, driver: Box<dyn ManagedDriver>) -> anyhow::Result<Box<dyn ManagedDriver>> {
    Ok(driver)
}

/// The driver behind the plugin interface, in a plugin that is linked in.
pub(super) fn protocol(
    plugin: &str,
    driver: Box<dyn ManagedDriver>,
) -> anyhow::Result<Box<dyn ManagedDriver>> {
    // The plugin gets a directory in it, which nothing here uses.
    let home = hcore::fsutil::tempdir().context("tempdir")?;
    let mut loaded = plugin_testkit::loaded(plugin, Path::new("/"), home.path(), |_| {
        Ok(Plugin::new().driver(driver.into()))
    })?;
    // Dropping the hold is safe: the processes of a linked-in plugin are heph's own.
    let (_, driver) = loaded.drivers.pop().context("the plugin's driver")?;
    Ok(driver)
}

pub(super) const SEAMS: [(&str, Seam); 2] = [("linked", linked), ("protocol", protocol)];

/// The targets, in either file, that `protocol` refuses, each with the end of its error. Each has an
/// input that only the fixture here declares, and no plugin of heph does. `per file` is refused
/// linked in too, because no key expresses that staging. So it has no recorded value.
const REFUSED: [(&str, &str); 3] = [
    (
        "fixture: link",
        "the input //d:dep1: an input that is a link does not cross",
    ),
    (
        "fixture: per file",
        "are None and Some(\"true\"), which is no way to stage an input",
    ),
    (
        "reflector.keyed //o:received",
        "the input //o:files|dir: an input that is a link does not cross",
    ),
];

/// Whether `name` fails as [`REFUSED`] says. Such a target has no facts, which counts as a
/// difference over every interface that does not refuse it.
pub(super) fn refused(name: &str, why: &anyhow::Error) -> bool {
    let why = format!("{why:#}");
    let mut refused = REFUSED.iter();
    refused.any(|(refused, end)| *refused == name && why.ends_with(end))
}

/// The part of the recording `was` that must hold over `seam`.
pub(super) fn held(seam: &str, mut was: Keys) -> Keys {
    if seam == "protocol" {
        was.retain(|name, _| !REFUSED.iter().any(|(refused, _)| refused == name));
    }
    was
}

/// One recorded target.
pub(super) struct Case {
    pub(super) name: String,
    /// What the provider's `get` answers for it.
    pub(super) get: FixedTarget,
    /// What the fixture's driver answers for it; `None` for any other driver.
    pub(super) fixture: Option<TargetDef>,
    /// The steps of the fixture's run; `null` where nothing runs it.
    pub(super) run: Json,
}

impl Case {
    pub(super) fn new(
        name: impl Into<String>,
        driver: &str,
        config: &Json,
    ) -> anyhow::Result<Self> {
        let name = name.into();
        let Value::Map(config) = fill(config, &(Box::new(dep) as Box<_>)) else {
            anyhow::bail!("{name}: a config is a map");
        };
        let local: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let target_spec = TargetSpec {
            addr: parse_addr(&format!("//p:{local}"))?,
            driver: driver.to_owned(),
            config: config.into_iter().collect(),
            ..TargetSpec::default()
        };
        Ok(Self {
            name,
            get: FixedTarget {
                target_spec,
                meta: None,
            },
            fixture: None,
            run: Json::Null,
        })
    }

    /// A target of the fixture's driver with `inputs`, and `value` in an option
    /// that takes references. Its own part of the def hash never changes.
    pub(super) fn fixture(name: &str, inputs: Vec<Input>, value: &str) -> anyhow::Result<Self> {
        let mut case = Self::new(
            format!("fixture: {name}"),
            "reflector.keyed",
            &json!({"value": value}),
        )?;
        case.fixture = Some(TargetDef {
            addr: case.get.target_spec.addr.clone(),
            raw_def: Arc::new(json!({"value": value})),
            inputs,
            hash: b"fixture".to_vec(),
            ..TargetDef::default()
        });
        Ok(case)
    }

    /// Runs in the foreground and declares the endpoint `debug`.
    fn with_endpoint(mut self) -> anyhow::Result<Self> {
        let declared = TargetMeta::check(&MetaDecl {
            endpoints: vec![EndpointDecl {
                name: "debug".to_owned(),
                protocol: "delve".to_owned(),
                port: 2345,
                program: None,
            }],
            ..MetaDecl::default()
        })?;
        self.get.meta = declared.meta.map(Arc::new);
        if let Some(def) = &mut self.fixture {
            def.entrypoint = Some(Entrypoint::new(true, Workdir::Caller));
        }
        Ok(self)
    }
}

/// Sets the options that make a driver's hash the same on every machine, for a
/// row that leaves them out. Each replaces what the driver would read from the
/// host.
pub(super) fn pinned(driver: &str, config: &mut Json) {
    match driver {
        // Without `launch_pass_env`, the values of `HOME`, `PATH` and `NIX_PATH`,
        // among others, and the devenv that this `PATH` finds.
        "devenv.runner" => {
            config["pass_env"] = json!(["HEPH_RECORDED_UNSET"]);
            config["launch_pass_env"] = json!(["HEPH_RECORDED_UNSET"]);
        }
        // Without it, Linux on this machine's architecture.
        "oci.load" => config["platform"] = json!("linux/amd64"),
        _ => {}
    }
}

pub(super) fn input(
    of: &str,
    mode: InputMode,
    id: &str,
    notes: &[(&str, &str)],
) -> anyhow::Result<Input> {
    Ok(Input::standard(
        TargetAddr::parse(of, &PkgBuf::from(""))?,
        mode,
        id.to_owned(),
        notes
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    ))
}

/// The drivers that take no dep.
pub(super) fn without_deps() -> Vec<(&'static str, Json)> {
    let lock = "github:NixOS/nixpkgs/0123456789abcdef0123456789abcdef01234567";
    let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    vec![
        ("textfile", json!({"text": "x", "out": "o"})),
        ("scratch", json!({"path": "c", "version": "1"})),
        ("fs", json!({"f": "w/a.txt"})),
        ("fs", json!({"p": "w/*.txt", "e": "w/b.txt"})),
        (
            "http_fetch",
            json!({"url": "https://example.com/a", "sha256": sha256, "out": "a"}),
        ),
        (
            "nix",
            json!({
                "nixpkgs": lock, "packages": ["jq"], "programs": ["jq"],
                "system": "x86_64-linux",
            }),
        ),
        (
            "go.toolchain",
            json!({"version": "1.26.4", "goos": "linux", "goarch": "amd64", "sha256": sha256}),
        ),
        (
            "oci.pull",
            json!({"ref": "r.example/a:b", "platforms": ["linux/amd64"]}),
        ),
        ("oci.exists", json!({"ref": "r.example/a:b"})),
        ("oci.tag", json!({"ref": "r.example/a:b", "tags": ["c"]})),
        ("hostbin", json!({})),
    ]
}

/// The targets the buildfile provider, which is asked first, makes for the
/// package `w`.
fn buildfile_checks() -> impl Iterator<Item = anyhow::Result<Case>> {
    [
        ("buildfile.format", "//w:build-format"),
        ("buildfile.format_check", "//w:build-format-check"),
        ("buildfile.lint_check", "//w:build-lint-check"),
    ]
    .into_iter()
    .map(|(driver, addr)| {
        let mut case = Case::new(addr, driver, &json!({}))?;
        case.get.target_spec.addr = parse_addr(addr)?;
        Ok(case)
    })
}

/// Each kind of reference, over a built-in driver, loaded ones, and the
/// fixture's. An endpoint is for a target run in the foreground, which only
/// `exec`, `bash` and the fixture can be here.
fn references() -> anyhow::Result<Vec<Case>> {
    let mut cases = Vec::new();
    for (kind, text) in [
        ("read", "v=${read://d:dep1}"),
        ("runtime_read", "v=${runtime_read://d:dep1}"),
        ("src", "v=${src://d:dep1}"),
        ("resource", "v=${resource:cpu}"),
        (
            "all",
            "${read://d:dep1} ${runtime_read://d:dep2} ${src://d:dep3} ${resource:cpu}",
        ),
    ] {
        cases.push(Case::new(
            format!("exec: {kind} reference"),
            "exec",
            &json!({"run": ["true", text], "out": "o"}),
        )?);
        cases.push(Case::new(
            format!("go.link: {kind} reference"),
            "go.link",
            &json!({
                "goos": "linux", "goarch": "amd64", "go_version": "1.26.4",
                "main_import_path": "example.com/a", "import_paths": [],
                "deps": {"lib_example_com_a": ["$0"], "link_deps": ["$4"]},
                "flags": [text], "out": {"bin": ["a"]},
            }),
        )?);
        cases.push(Case::fixture(&format!("{kind} reference"), vec![], text)?);
    }
    let text = "v=${endpoint:debug}";
    cases.push(
        Case::new(
            "exec: endpoint reference",
            "exec",
            &json!({"run": ["true", text], "entrypoint": true}),
        )?
        .with_endpoint()?,
    );
    cases.push(Case::fixture("endpoint reference", vec![], text)?.with_endpoint()?);
    Ok(cases)
}

/// Each way an input is staged, selected or annotated. The fixture asks for one
/// at a time, and `exec` asks through its options.
fn inputs() -> anyhow::Result<Vec<Case>> {
    let mut cases = Vec::new();
    let exec = [
        ("tool", json!({"tools": ["//d:dep1"]})),
        ("tool in a group", json!({"tools": {"t": ["//d:dep1"]}})),
        ("dep", json!({"deps": ["//d:dep1"]})),
        (
            "deps in groups",
            json!({"deps": {"a": ["//d:dep1"], "b": ["//d:dep2"]}}),
        ),
        ("group selected", json!({"deps": ["//g:named|one"]})),
        ("whole group", json!({"deps": ["//g:named"]})),
        ("filtered", json!({"deps": ["//d:dep1[**/*.txt]"]})),
        (
            "read-only",
            json!({"deps": {"a": ["//d:dep1"]}, "read_only_deps": ["a"]}),
        ),
        ("hash dep", json!({"hash_deps": ["//d:dep1"]})),
        ("runtime dep", json!({"runtime_deps": ["//d:dep1"]})),
    ];
    for (name, mut config) in exec {
        config["run"] = json!(["true"]);
        config["out"] = json!("o");
        cases.push(Case::new(format!("exec: {name}"), "exec", &config)?);
    }

    let dep = "//d:dep1";
    let staged = |notes: &[(&str, &str)]| input(dep, InputMode::Standard, "dep", notes);
    let hash_only = Input {
        runtime: false,
        ..staged(&[])?
    };
    let unhashed = Input {
        hashed: false,
        ..staged(&[])?
    };
    let one = |i: Input| vec![i];
    for (name, inputs) in [
        ("no input", vec![]),
        ("dep", one(staged(&[])?)),
        ("tool", one(input(dep, InputMode::Tool, "dep", &[])?)),
        ("link", one(input(dep, InputMode::Link, "dep", &[])?)),
        ("hash only", one(hash_only)),
        ("unhashed", one(unhashed)),
        ("read-only", one(staged(&[("read_only", "true")])?)),
        ("per file", one(staged(&[("stage_per_file", "true")])?)),
        ("unpack root", one(staged(&[("unpack_root", "tools")])?)),
        ("source map", one(staged(&[("source_map", "true")])?)),
        ("own annotation", one(staged(&[("mine", "x")])?)),
        (
            "group selected",
            one(input("//g:named|one", InputMode::Standard, "dep", &[])?),
        ),
        (
            "whole group",
            one(input("//g:named", InputMode::Standard, "dep", &[])?),
        ),
        (
            "filtered",
            one(input(
                "//d:dep1[**/*.txt]",
                InputMode::Standard,
                "dep",
                &[],
            )?),
        ),
        (
            "two under one id",
            vec![
                staged(&[])?,
                input("//d:dep2", InputMode::Standard, "dep", &[])?,
            ],
        ),
        (
            "two under two ids",
            vec![
                staged(&[])?,
                input("//d:dep2", InputMode::Standard, "other", &[])?,
            ],
        ),
    ] {
        cases.push(Case::fixture(name, inputs, "")?);
    }
    Ok(cases)
}

/// The runner targets, by the name of the file that holds their `runner.json`.
const RUNNERS: [&str; 3] = ["runner_devenv_wrap", "runner_devenv_session", "runner_oci"];

/// Consumers of each runner. They read the recorded `runner.json`, served as
/// text.
fn runner_consumers() -> anyhow::Result<Vec<Case>> {
    let mut cases = Vec::new();
    for name in RUNNERS {
        let runner = format!("//r:{name}");
        cases.push(Case::new(
            format!("exec: {name}"),
            "exec",
            &json!({"run": ["true"], "out": "o", "runner": runner}),
        )?);
        cases.push(Case::new(
            format!("go.golist: {name}"),
            "go.golist",
            &json!({
                "import_path": "example.com/a", "goos": "linux", "goarch": "amd64",
                "go_version": "1.26.4", "firstparty": true,
                "deps": {"srcfiles": ["$0"], "modfiles": ["$1"]},
                "runner": runner, "out": {"": ["golist.json"]},
            }),
        )?);
        let input = Input {
            runtime: false,
            ..input(&runner, InputMode::Standard, "runner", &[])?
        };
        cases.push(Case::fixture(name, vec![input], "")?);
    }
    Ok(cases)
}

fn cases() -> anyhow::Result<Vec<Case>> {
    let mut cases = Vec::new();
    let mut count = BTreeMap::new();
    let rows = rows().into_iter().map(|row| (row.driver, row.config));
    for (driver, mut config) in rows.chain(without_deps()) {
        let n = count.entry(driver).or_insert(0);
        *n += 1;
        pinned(driver, &mut config);
        cases.push(Case::new(format!("{driver} {n}"), driver, &config)?);
    }
    for case in buildfile_checks() {
        cases.push(case?);
    }
    cases.extend(references()?);
    cases.extend(inputs()?);
    cases.extend(runner_consumers()?);
    Ok(cases)
}

/// The fixture calls nothing back here.
struct NoHost;

#[async_trait::async_trait]
impl HostSide for NoHost {
    fn functions(&self) -> Arc<dyn FunctionCaller> {
        FunctionSlot::new()
    }

    async fn asset(
        &self,
        name: &str,
        _ctoken: Option<&(dyn Cancellable + Send + Sync)>,
    ) -> anyhow::Result<Asset> {
        anyhow::bail!("the fixture asked for its file {name}")
    }
}

/// The fixture's drivers, answering each of `cases` with its def.
fn fixture(dir: &Path, cases: &[Case]) -> anyhow::Result<Vec<Box<dyn ManagedDriver>>> {
    let parse: serde_json::Map<String, Json> = cases
        .iter()
        .filter_map(|c| {
            let def = c.fixture.as_ref()?.to_plain();
            Some((c.get.target_spec.addr.format(), json!([{"reply": def}])))
        })
        .collect();
    let run: serde_json::Map<String, Json> = cases
        .iter()
        .filter(|c| !c.run.is_null())
        .map(|c| (c.get.target_spec.addr.format(), c.run.clone()))
        .collect();
    let schema = json!({
        "fields": [{"name": "value", "ty": "String", "deferred": true}],
        "accepts_deferred": true,
    });
    let script = json!({"drivers": {"keyed": {"schema": schema, "parse": parse, "run": run}}});
    // A run gives the full path of the files it answers with. They are beside
    // the script.
    let script = script.to_string().replace("<dir>", &dir.to_string_lossy());
    let file = dir.join("script.json");
    std::fs::write(&file, script).context("the fixture's script")?;
    let created = plugin_test_fixture::Created {
        // Never change this name: it is in the recorded keys, through the names
        // of its drivers.
        name: "reflector".to_owned(),
        root: dir.to_owned(),
        home: Some(dir.to_owned()),
        options: [("script", file), ("journal", dir.join("journal"))]
            .map(|(k, v)| (k.to_owned(), json!(v)))
            .into(),
    };
    Ok(plugin_test_fixture::create(created, Arc::new(NoHost))?.drivers)
}

/// An engine serving `cases`, the group and the runners they name, and the
/// workspace files they read.
pub(super) fn bench(seam: Seam, cases: &[Case], dir: &Path) -> anyhow::Result<Bench> {
    let mut fixed: Fixed = cases
        .iter()
        .map(|c| (c.get.target_spec.addr.format(), c.get.clone()))
        .collect();
    let mut serve = |addr: &str, driver: &str, config: [(&str, Value); 2]| -> anyhow::Result<()> {
        let target_spec = TargetSpec {
            addr: parse_addr(addr)?,
            driver: driver.to_owned(),
            config: config.map(|(k, v)| (k.to_owned(), v)).into(),
            ..TargetSpec::default()
        };
        let target = FixedTarget {
            target_spec,
            meta: None,
        };
        fixed.insert(addr.to_owned(), target);
        Ok(())
    };
    let member = |i| Value::List(vec![Value::String(dep(i))]);
    let members = [("one", member(1)), ("two", member(2))].map(|(k, v)| (k.to_owned(), v));
    serve(
        "//g:named",
        "group",
        [
            ("deps", Value::Map(members.into())),
            ("resources", Value::Map(Default::default())),
        ],
    )?;
    // Where `oci.pull` keeps the blobs it downloads.
    let version = Value::String("1".to_owned());
    serve(
        "//@heph/oci:blobs",
        "scratch",
        [
            ("path", Value::String("b".to_owned())),
            ("version", version),
        ],
    )?;
    for name in RUNNERS {
        let text = std::fs::read_to_string(recorded(&format!("{name}.json")))
            .with_context(|| format!("{name}: run with {UPDATE}=1 to record it"))?;
        serve(
            &format!("//r:{name}"),
            "textfile",
            [
                ("text", Value::String(text)),
                ("out", Value::String("runner.json".to_owned())),
            ],
        )?;
    }
    let more: MorePlugins = vec![("reflector", fixture(dir, cases)?)];
    let bench = Bench::over(seam, fixed, more)?;
    let w = bench.dir.path().join("w");
    std::fs::create_dir(&w).context("the workspace's package")?;
    for (file, text) in [("a.txt", "a"), ("b.txt", "b"), ("BUILD", "x = 1\n")] {
        std::fs::write(w.join(file), text).context("a workspace file")?;
    }
    Ok(bench)
}

/// The recorded facts of each target, by its name.
pub(super) type Keys = BTreeMap<String, BTreeMap<String, String>>;

/// The keys of `cases`, by name; every one that cannot be keyed is an error.
async fn keys(seam: Seam, cases: &[Case]) -> anyhow::Result<Keys> {
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let bench = bench(seam, cases, dir.path())?;
    let mut keys = Keys::new();
    let mut failed = Vec::new();
    for case in cases {
        match bench.keys_of(&case.get.target_spec.addr).await {
            Ok((def, input)) => {
                let both = [("def", hex::encode(def)), ("input", input)];
                let entry = both.map(|(k, v)| (k.to_owned(), v)).into();
                anyhow::ensure!(
                    keys.insert(case.name.clone(), entry).is_none(),
                    "two targets are named {:?}",
                    case.name
                );
            }
            Err(e) if refused(&case.name, &e) => {}
            Err(e) => failed.push(format!("{}: {e:#}", case.name)),
        }
    }
    anyhow::ensure!(failed.is_empty(), "no key for:\n{}", failed.join("\n"));
    Ok(keys)
}

/// What differs between the recording and `now`, one line each: a changed
/// value, a target nobody recorded, a recorded one that is gone.
pub(super) fn differences(recorded: &Keys, now: &Keys) -> Vec<String> {
    let names: BTreeSet<&String> = recorded.keys().chain(now.keys()).collect();
    names
        .into_iter()
        .filter_map(|name| match (recorded.get(name), now.get(name)) {
            (Some(a), Some(b)) if a == b => None,
            (Some(a), Some(b)) => {
                let only = |a: &BTreeMap<String, String>, b: &BTreeMap<String, String>| {
                    let differs = |(k, v): &(&String, &String)| b.get(*k) != Some(*v);
                    format!("{:?}", a.iter().filter(differs).collect::<BTreeMap<_, _>>())
                };
                Some(format!(
                    "{name}: recorded {}, now {}",
                    only(a, b),
                    only(b, a)
                ))
            }
            (None, _) => Some(format!("{name}: not recorded")),
            (_, None) => Some(format!("{name}: recorded, and no target has that name")),
        })
        .collect()
}

#[test]
fn a_changed_a_new_and_a_missing_target_each_differ() {
    let keys = |targets: &[(&str, &str)]| -> Keys {
        targets
            .iter()
            .map(|(name, v)| {
                (
                    (*name).to_owned(),
                    [("def".to_owned(), (*v).to_owned())].into(),
                )
            })
            .collect()
    };
    let was = keys(&[("same", "1"), ("changed", "1"), ("gone", "1")]);
    let now = keys(&[("same", "1"), ("changed", "2"), ("new", "1")]);
    let names: Vec<String> = differences(&was, &now)
        .iter()
        .filter_map(|line| Some(line.split_once(':')?.0.to_owned()))
        .collect();
    assert_eq!(names, ["changed", "gone", "new"]);
}

/// Compares what each seam `found` with the recording in `file`. With
/// [`UPDATE`], records what the first seam found instead.
pub(super) fn compare_or_record(file: &str, found: Vec<(&str, Keys)>) -> anyhow::Result<()> {
    let file = recorded(file);
    if std::env::var_os(UPDATE).is_some() {
        let (_, now) = found.first().context("a seam")?;
        let mut text = serde_json::to_string_pretty(&json!({"rule": RULE, "targets": now}))?;
        text.push('\n');
        std::fs::write(&file, text).context("writing the recording")?;
    }
    let mut was: Json = serde_json::from_slice(
        &std::fs::read(&file).with_context(|| format!("run with {UPDATE}=1 to record it"))?,
    )
    .context("reading the recording")?;
    let was: Keys = serde_json::from_value(was["targets"].take()).context("its targets")?;
    let mut wrong = Vec::new();
    for (seam, now) in found {
        wrong.extend(
            differences(&held(seam, was.clone()), &now)
                .iter()
                .map(|line| format!("{seam}: {line}")),
        );
    }
    assert!(
        wrong.is_empty(),
        "{} does not hold. {RULE}\n{}",
        file.display(),
        wrong.join("\n")
    );
    Ok(())
}

#[tokio::test]
async fn keys_are_as_recorded() -> anyhow::Result<()> {
    let cases = cases()?;
    let mut found = Vec::new();
    for (seam, wrap) in SEAMS {
        found.push((seam, keys(wrap, &cases).await.context(seam)?));
    }
    compare_or_record("keys.json", found)
}

/// Every driver the plugins register has a target in the recording.
#[tokio::test]
async fn every_registered_driver_is_recorded() -> anyhow::Result<()> {
    let cases = cases()?;
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let engine = bench(linked, &cases, dir.path())?.engine;
    let mut covered: BTreeSet<&str> = cases
        .iter()
        .map(|c| c.get.target_spec.driver.as_str())
        .collect();
    for (driver, _) in UNRECORDED {
        assert!(
            covered.insert(driver),
            "{driver} has a target: drop it from UNRECORDED"
        );
    }
    let registered = engine.driver_names();
    let registered: BTreeSet<&str> = registered.iter().map(|d| d.as_ref()).collect();
    assert_eq!(
        covered, registered,
        "the drivers with a target, and all of them"
    );
    Ok(())
}

/// The `runner.json` of each runner driver. A script replaces the tool of each
/// driver, and answers what `devenv` or `docker` would. The directories of this
/// checkout and of the scripts are written as `<root>`, `<home>` and `<bin>`.
async fn runner_json(seam: Seam) -> anyhow::Result<[(&'static str, String); 3]> {
    let bin = hcore::fsutil::tempdir().context("tempdir")?;
    let tool = |name: &str, body: &str| -> anyhow::Result<String> {
        let path = bin.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).context("a stand-in tool")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path.to_string_lossy().into_owned())
    };
    // The marks are what the driver's own command prints around the environment.
    let printed = r"printf '\0heph-env\0CHANNEL=stable\0PATH=/tools/bin\0\0heph-env-end\0'";
    let devenv = tool("devenv", printed)?;
    let image = "0123456789abcdef".repeat(4);
    let docker = tool("docker", &format!("echo sha256:{image}"))?;

    let home = PathBuf::from("/recorded/home");
    let options = [("bin".to_owned(), serde_yaml::Value::String(devenv))].into();
    let more: MorePlugins = vec![
        (
            "stand_in_devenv",
            hplugin_devenv::plugindevenv::managed_drivers(&options, &home, true)?,
        ),
        (
            "stand_in_oci",
            vec![Box::new(
                hplugin_oci::pluginoci::runner::Driver::new().with_docker_bin(docker),
            )],
        ),
    ];
    let unset = "HEPH_RECORDED_UNSET";
    let configs = [
        ("stand_in_devenv.runner", json!({"pass_env": [unset]})),
        (
            "stand_in_devenv.runner",
            json!({"pass_env": [unset], "mode": "session", "profile": "ci"}),
        ),
        (
            "stand_in_oci.runner",
            json!({"image": "r.example/a:b", "run_args": ["--network=none"]}),
        ),
    ];
    let mut cases = Vec::new();
    for (name, (driver, config)) in RUNNERS.into_iter().zip(configs) {
        cases.push((name, Case::new(name, driver, &config)?));
    }
    let fixed = cases
        .iter()
        .map(|(_, c)| (c.get.target_spec.addr.format(), c.get.clone()))
        .collect();
    let bench = Bench::over(seam, fixed, more)?;

    let mut found = RUNNERS.map(|name| (name, String::new()));
    for ((name, case), (_, text)) in cases.iter().zip(&mut found) {
        let ran = Arc::clone(&bench.engine)
            .result_addr(
                bench.engine.new_state(),
                &case.get.target_spec.addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .with_context(|| format!("running {name}"))?;
        *text = artifact_string(&ran);
        for (dir, reads) in [
            (bin.path(), "<bin>"),
            (home.as_path(), "<home>"),
            (bench.dir.path(), "<root>"),
        ] {
            let real = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
            for dir in [real.as_path(), dir] {
                *text = text.replace(&*dir.to_string_lossy(), reads);
            }
        }
    }
    Ok(found)
}

/// The bytes are in every consumer's key, and they are build outputs, so the
/// rule of [`recorded_outputs`](super::recorded_outputs) holds for them. They
/// name no path of the machine: `runner_oci.json` has no `mounts`, and the `cwd`
/// of `runner_devenv_session.json` is in the workspace. So neither may ever hold
/// `<root>` or `<home>`.
#[tokio::test]
async fn runner_json_is_as_recorded() -> anyhow::Result<()> {
    for (seam, wrap) in SEAMS {
        for (name, now) in runner_json(wrap).await.context(seam)? {
            let file = recorded(&format!("{name}.json"));
            if seam == "linked" && std::env::var_os(UPDATE).is_some() {
                std::fs::write(&file, &now).context("writing the recording")?;
            }
            let was = std::fs::read_to_string(&file)
                .with_context(|| format!("{name}: run with {UPDATE}=1 to record it"))?;
            assert_eq!(was, now, "{seam}: {} does not hold", file.display());
        }
    }
    Ok(())
}
