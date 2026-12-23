//! Guard: no first-party driver keys a target on the address of a dep
//! (`docs/CACHE_KEYS.md`).
//!
//! The key's records bind which content fills which place, and nothing makes a
//! driver keep an address out of its own def hash: one that hashes its spec
//! works, passes its tests, and rebuilds whenever a producer is renamed. So
//! every registered driver has a row in [`rows`], a target of it with deps, or
//! one in [`NO_DEPS`]. The list of drivers is what the plugins register, so a
//! new driver without a row fails [`every_registered_driver_has_a_row`].
//!
//! Each row is parsed and keyed by a real engine over producers whose content
//! is known, never run:
//!
//! - every dep renamed and moved to another package keeps the def hash;
//! - every dep renamed in its package, making the same file, keeps the key;
//! - two deps trading places move the key, unless they share a place whose
//!   order the run cannot see, where it stays;
//! - another content in any one place moves the key.
//!
//! Three addresses a def hash does hold are not in the table:
//!
//! - `go.golist`'s `thirdparty_download_addr`: the run writes it to its output;
//! - `oci.load` without a `tag`: the loaded repository is named after the
//!   image, so the row sets one;
//! - the text of a `${read://…}` or `${src://…}` reference in an option.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use heph::commands::bootstrap;
use heph::engine::driver_managed::ManagedDriver;
use heph::engine::{Config, Engine, HomeDir, PluginParts, config_yaml};
use hmodel::htaddr::{Addr, parse_addr};
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    TargetSpec,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

/// A target of one driver, with a dep in every place the driver keys.
struct Row {
    driver: &'static str,
    /// The spec. `$0`, `$1`, … stand for the addresses of its deps.
    config: serde_json::Value,
    /// The deps that, trading places, make another build.
    swaps: &'static [(usize, usize)],
    /// The deps that share a place whose order the run cannot see.
    same_place: &'static [(usize, usize)],
    /// The deps whose content is in no key by design.
    unkeyed: &'static [usize],
    /// Why the run sees its deps' addresses, so that a rename moves the key.
    /// Even then they stay out of the def hash.
    shows_address: Option<&'static str>,
}

fn row(driver: &'static str, config: serde_json::Value) -> Row {
    Row {
        driver,
        config,
        swaps: &[],
        same_place: &[],
        unkeyed: &[],
        shows_address: None,
    }
}

impl Row {
    fn swaps(self, swaps: &'static [(usize, usize)]) -> Self {
        Self { swaps, ..self }
    }

    fn same_place(self, same_place: &'static [(usize, usize)]) -> Self {
        Self { same_place, ..self }
    }

    /// How many deps the row names: `$0` to the last one, no gap.
    fn deps(&self) -> usize {
        let text = self.config.to_string();
        (0..)
            .take_while(|i| text.contains(&format!("\"${i}\"")))
            .count()
    }
}

/// `exec` and `bash` read the same options.
fn exec_row(driver: &'static str) -> Row {
    Row {
        unkeyed: &[6],
        ..row(
            driver,
            json!({
                "run": ["true"],
                "out": "o",
                "deps": {"one": ["$0", "$1"], "two": ["$2"]},
                "hash_deps": ["$3"],
                "tools": {"t": ["$4"], "u": ["$5"]},
                "runtime_deps": ["$6"],
                "runner": "$7",
            }),
        )
        .swaps(&[(0, 2), (2, 3), (4, 5), (0, 4), (4, 7)])
        .same_place(&[(0, 1)])
    }
}

/// One row per driver, or one per shape of a driver that has two. A Go row
/// swaps two deps of one group as well: the key binds which dep of its group
/// each one is.
fn rows() -> Vec<Row> {
    let platforms = json!(["linux/amd64", "linux/arm64"]);
    vec![
        exec_row("exec"),
        exec_row("bash"),
        row("template", json!({"src": "$0", "out": "o"})),
        row("group", json!({"deps": {"one": ["$0"], "two": ["$1"]}})).swaps(&[(0, 1)]),
        row("group", json!({"deps": ["$0", "$1"], "prefix": "x"})).swaps(&[(0, 1)]),
        row(
            "archive.create",
            json!({"deps": ["$0", "$1"], "format": "tar", "out": "o.tar"}),
        )
        .same_place(&[(0, 1)]),
        row(
            "archive.extract",
            json!({"src": "$0", "format": "tar", "out": "o"}),
        ),
        row(
            "gh.asset_url",
            json!({"src": "$0", "asset": "a", "api": "https://api.github.com"}),
        ),
        row("devenv.runner", json!({"deps": ["$0", "$1"]})).same_place(&[(0, 1)]),
        row(
            "oci.image",
            json!({
                "base": "$0",
                "layers": ["$1", "$2"],
                "layers_by_platform": {"linux/amd64": ["$3"], "linux/arm64": ["$4"]},
                "platforms": platforms,
            }),
        )
        .swaps(&[(0, 1), (1, 2), (2, 3), (3, 4)]),
        row("oci.layer", json!({"srcs": ["$0", "$1"], "prefix": "/etc"})).same_place(&[(0, 1)]),
        row("oci.layer", json!({"tar": "$0"})),
        row("oci.index", json!({"images": ["$0", "$1"]})).swaps(&[(0, 1)]),
        row(
            "oci.docker_build",
            json!({
                "dockerfile": "$0",
                "context": {"one": ["$1", "$2"], "two": ["$3"]},
                "context_by_platform": {
                    "linux/amd64": {"bin": ["$4"]},
                    "linux/arm64": {"bin": ["$5"]},
                },
                "bases": {"build": "$6", "run": "$7"},
                "platforms": platforms,
            }),
        )
        .swaps(&[(0, 1), (1, 3), (3, 4), (4, 5), (5, 6), (6, 7)])
        .same_place(&[(1, 2)]),
        row("oci.push", json!({"image": "$0", "ref": "r.example/a:b"})),
        row("oci.load", json!({"image": "$0", "tag": "a:b"})),
        row("oci.runner", json!({"image": "$0"})),
        Row {
            shows_address: Some("the run writes the address of each file's target"),
            ..row(
                "go.golist",
                json!({
                    "import_path": "example.com/a",
                    "goos": "linux",
                    "goarch": "amd64",
                    "go_version": "1.26.4",
                    "firstparty": true,
                    "deps": {"srcfiles": ["$0", "$1"], "modfiles": ["$2"]},
                    "runner": "$3",
                    "out": {"": ["golist.json"]},
                }),
            )
            .swaps(&[(0, 1), (0, 2), (2, 3)])
        },
        row(
            "go.host_toolchain",
            json!({"goos": "linux", "goarch": "amd64", "runner": "$0"}),
        ),
        row("go.toolchain_probe", json!({"tool": "$0", "runner": "$1"})).swaps(&[(0, 1)]),
        row(
            "go.compile",
            json!({
                "p_flag": "example.com/a",
                "out_file": "a.a",
                "goos": "linux",
                "goarch": "amd64",
                "go_version": "1.26.4",
                "import_paths": ["example.com/b"],
                "deps": {
                    "": ["$0", "$1"],
                    "embed_src": ["$2"],
                    "golist": ["$3"],
                    "lib": ["$4"],
                },
                "runner": "$5",
                "out": {"a": ["a.a"]},
            }),
        )
        .swaps(&[(0, 1), (0, 2), (2, 3), (3, 4), (4, 5)]),
        row(
            "go.link",
            json!({
                "goos": "linux",
                "goarch": "amd64",
                "go_version": "1.26.4",
                "main_import_path": "example.com/a",
                "import_paths": ["fmt", "example.com/b"],
                "deps": {
                    "lib_example_com_a": ["$0"],
                    "lib_fmt": ["$1"],
                    "lib_example_com_b": ["$2"],
                    "link_deps": ["$3"],
                },
                "runner": "$4",
                "out": {"bin": ["a"]},
            }),
        )
        .swaps(&[(0, 1), (1, 2), (2, 3), (3, 4)]),
        row(
            "go.download",
            json!({
                "module": "example.com/b",
                "version": "v1.0.0",
                "go_version": "1.26.4",
                "deps": {"modfiles": ["$0"], "sumfiles": ["$1"]},
                "runner": "$2",
            }),
        )
        .swaps(&[(0, 1), (1, 2)]),
        row(
            "go.testmain",
            json!({
                "deps": {"golist": ["$0"], "test": ["$1"], "xtest": ["$2", "$3"]},
                "out": {"": ["testmain.go"]},
            }),
        )
        .swaps(&[(0, 1), (1, 2), (2, 3)]),
        row(
            "go.lint",
            json!({
                "import_path": "example.com/a",
                "module_path": "example.com/a",
                "goos": "linux",
                "goarch": "amd64",
                "go_version": "1.26.4",
                "import_paths": ["fmt"],
                "deps": {
                    "": ["$0", "$1"],
                    "govet_tool": ["$2"],
                    "lib": ["$3"],
                    "std_facts": ["$4"],
                },
                "runner": "$5",
                "out": {"": ["report.json"]},
            }),
        )
        .swaps(&[(0, 1), (0, 2), (2, 3), (3, 4), (4, 5)]),
        row(
            "go.lint_facts",
            json!({
                "import_path": "example.com/a",
                "module_path": "example.com/a",
                "goos": "linux",
                "goarch": "amd64",
                "import_paths": ["example.com/b", "io"],
                "deps": {
                    "": ["$0", "$1"],
                    "govet_tool": ["$2"],
                    "lib_io": ["$3"],
                    "facts_example_com_b": ["$4"],
                },
                "runner": "$5",
                "out": {"facts": ["lint.facts"]},
            }),
        )
        .swaps(&[(0, 1), (0, 2), (2, 3), (3, 4), (4, 5)]),
        row(
            "go.lint_std_facts",
            json!({
                "goos": "linux",
                "goarch": "amd64",
                "go_version": "1.26.4",
                "deps": {"govet_tool": ["$0"]},
                "runner": "$1",
            }),
        )
        .swaps(&[(0, 1)]),
        // `report_builds` names the build of each report, by position.
        row(
            "go.lint_gate",
            json!({
                "deps": {"report": ["$0", "$1"], "config": ["$2"], "": ["$3"]},
                "report_builds": ["v=a", "v=b"],
            }),
        )
        .swaps(&[(0, 1), (1, 2), (2, 3)]),
        row(
            "go.lint_fix",
            json!({
                "deps": {"report": ["$0", "$1"], "config": ["$2"], "": ["$3"]},
                "report_builds": ["v=a", "v=b"],
                "out": {"": ["a.go"]},
            }),
        )
        .swaps(&[(0, 1), (1, 2), (2, 3)]),
        row(
            "go.lint_inspect",
            json!({
                "deps": {"report": ["$0", "$1"], "govet_tool": ["$2"], "config": ["$3"]},
                "report_builds": ["v=a", "v=b"],
                "module_path": "example.com/a",
                "run_go": "go1.22",
                "runner": "$4",
            }),
        )
        .swaps(&[(0, 1), (1, 2), (2, 3), (3, 4)]),
        format_row("go.format"),
        format_row("go.format_check"),
    ]
}

fn format_row(driver: &'static str) -> Row {
    row(
        driver,
        json!({
            "deps": {"": ["$0", "$1"], "govet_tool": ["$2"], "config": ["$3"]},
            "runner": "$4",
        }),
    )
    .swaps(&[(0, 1), (0, 2), (2, 3), (3, 4)])
}

/// The drivers that take no dep, and why.
const NO_DEPS: &[(&str, &str)] = &[
    (
        "auth.credential",
        "its tools are inputs of the credential, which reaches no key",
    ),
    (
        "buildfile.format",
        "its inputs are workspace files, named by path; the run sees the path",
    ),
    ("buildfile.format_check", "as `buildfile.format`"),
    ("buildfile.lint_check", "as `buildfile.format`"),
    ("fs", "reads the workspace"),
    ("go.toolchain", "downloads an SDK by version"),
    ("hostbin", "names a host binary"),
    ("http_fetch", "only through `${read://…}`"),
    ("nix", "names nixpkgs packages"),
    ("oci.builder_platform", "asks the builder"),
    (
        "oci.exists",
        "only through `${read://…}`, and unhashed credentials",
    ),
    ("oci.pull", "only unhashed credentials"),
    ("oci.tag", "as `oci.exists`"),
    ("scratch", "declares a directory"),
    ("textfile", "its text is in its spec"),
];

/// The driver a plugin's cdylib exports, or the function listing them, by
/// crate: what [`Bench::new`] registers in-process.
const CDYLIBS: &[(&str, &str)] = &[
    (
        "plugin-devenv-cdylib",
        "plugindevenv::Driver::from_options(",
    ),
    ("plugin-gh-cdylib", "asset_url::Driver)"),
    ("plugin-go-cdylib", "in plugingo::managed_drivers("),
    ("plugin-oci-cdylib", "in pluginoci::managed_drivers("),
];

const USE: &str = "//p:use";

/// Which address stands for dep `i` of a row.
type Naming = Box<dyn Fn(usize) -> String + Send + Sync>;

/// The producer of file `d/f<i>.txt`.
fn dep(i: usize) -> String {
    format!("//d:dep{i}")
}

/// `value` with each string `$<i>` replaced by `naming(i)`.
fn fill(value: &serde_json::Value, naming: &Naming) -> Value {
    match value {
        serde_json::Value::Null => Value::Null(),
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => Value::Int(n.as_i64().expect("an integer")),
        serde_json::Value::String(s) => Value::String(
            match s.strip_prefix('$').and_then(|i| i.parse::<usize>().ok()) {
                Some(i) => naming(i),
                None => s.clone(),
            },
        ),
        serde_json::Value::Array(items) => {
            Value::List(items.iter().map(|v| fill(v, naming)).collect())
        }
        serde_json::Value::Object(map) => Value::Map(
            map.iter()
                .map(|(k, v)| (k.clone(), fill(v, naming)))
                .collect(),
        ),
    }
}

/// Serves `//p:use`, the target under test, and a `textfile` for every other
/// address. The content and the file name of one follow the number its name
/// ends with, so `//d:dep3`, `//d:renamed3` and `//elsewhere:moved3` all make
/// the same file, each in its package. The rest (a toolchain) say `0`.
#[derive(Default)]
struct Producers {
    under_test: Arc<Mutex<TargetSpec>>,
}

impl Producers {
    fn spec(&self, addr: &Addr) -> TargetSpec {
        if addr.format() == USE {
            return self.under_test.lock().expect("lock").clone();
        }
        if addr.package.as_str() == "@heph/go/gocache" {
            return TargetSpec {
                addr: addr.clone(),
                driver: "scratch".to_owned(),
                config: HashMap::from([("path".to_owned(), Value::String("c".to_owned()))]),
                ..TargetSpec::default()
            };
        }
        let digits = addr.name.trim_start_matches(|c: char| !c.is_ascii_digit());
        let i = digits.parse::<usize>().unwrap_or(0);
        TargetSpec {
            addr: addr.clone(),
            driver: "textfile".to_owned(),
            config: HashMap::from([
                ("text".to_owned(), Value::String(format!("content {i}"))),
                ("out".to_owned(), Value::String(format!("f{i}.txt"))),
            ]),
            ..TargetSpec::default()
        }
    }
}

impl Provider for Producers {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "producers".to_owned(),
        })
    }

    /// Those of a Go toolchain's address and of a Go cache's.
    fn address_args(&self) -> Vec<String> {
        ["arch", "go", "goarch", "goos", "os"]
            .map(str::to_owned)
            .to_vec()
    }

    fn list<'a>(
        &'a self,
        _req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
    }

    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            Ok(GetResponse {
                meta: None,
                target_spec: self.spec(&req.addr),
            })
        })
    }

    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
    }
}

/// An engine with every first-party driver: the builtins as the binary
/// registers them, and each plugin that ships as a cdylib in-process, with the
/// drivers its `heph_plugin_create` exports.
struct Bench {
    _dir: hcore::fsutil::TempDir,
    engine: Arc<Engine>,
    under_test: Arc<Mutex<TargetSpec>>,
}

impl Bench {
    fn new() -> anyhow::Result<Self> {
        let dir = hcore::fsutil::tempdir()?;
        let root = dir.path().to_path_buf();
        let home_dir = HomeDir::resolve(&root, None)?;
        let home = home_dir.to_path_buf();
        let mut e = Engine::new(Config {
            user_home: Some(home.join("user-home")),
            ..Config::new(root, home_dir)
        })?;
        bootstrap::register_builtin_plugins(&mut e, &home)?;
        bootstrap::register_builtin_factories(&mut e, &home)?;
        for name in ["buildfile", "exec", "bash"] {
            e.register_plugins(&[config_yaml::PluginSpec {
                identifier: config_yaml::PluginIdentifier::Builtin(name.to_owned()),
                options: Default::default(),
                checksum: None,
            }])?;
        }
        let managed = |drivers: Vec<Box<dyn ManagedDriver>>| {
            drivers
                .into_iter()
                .fold(PluginParts::default(), PluginParts::with_managed_driver)
        };
        // `the_bench_registers_what_the_cdylibs_export` holds the four below
        // to what ships.
        e.register_plugin("go", |_| {
            Ok(managed(hplugin_go::plugingo::managed_drivers(None)))
        })?;
        e.register_plugin("oci", |_| {
            Ok(managed(hplugin_oci::pluginoci::managed_drivers(Ok(
                home.clone()
            ))))
        })?;
        e.register_plugin("gh", |_| {
            Ok(PluginParts::default().with_managed_driver(Box::new(hplugin_gh::asset_url::Driver)))
        })?;
        e.register_plugin("devenv", |_| {
            Ok(PluginParts::default()
                .with_managed_driver(Box::new(hplugin_devenv::plugindevenv::Driver::new(&home))))
        })?;
        let producers = Producers::default();
        let under_test = Arc::clone(&producers.under_test);
        e.register_plugin("producers", |_| {
            Ok(PluginParts::default().with_provider(Box::new(producers)))
        })?;
        let engine = Arc::new(e);
        engine.install_exec_runner_host();
        Ok(Self {
            _dir: dir,
            engine,
            under_test,
        })
    }

    /// The def hash and the key of `row` with its deps named by `naming`.
    async fn keys(&self, row: &Row, naming: Naming) -> anyhow::Result<(String, String)> {
        let Value::Map(config) = fill(&row.config, &naming) else {
            anyhow::bail!("a row's config is a map");
        };
        let addr = parse_addr(USE)?;
        *self.under_test.lock().expect("lock") = TargetSpec {
            addr: addr.clone(),
            driver: row.driver.to_owned(),
            config: config.into_iter().collect(),
            ..TargetSpec::default()
        };
        let rs = self.engine.new_state();
        let def = Arc::clone(&self.engine)
            .get_def(Arc::clone(&rs), &addr)
            .await?;
        let hashin = Arc::clone(&self.engine).meta(rs, &addr).await?.hashin;
        Ok((format!("{:?}", def.target_def.hash), hashin))
    }

    /// What is wrong with `row`, one line each.
    async fn check(&self, row: &Row) -> anyhow::Result<Vec<String>> {
        let mut wrong = Vec::new();
        let (def, key) = self.keys(row, Box::new(dep)).await?;

        let moved = |i| format!("//elsewhere:moved{i}");
        if self.keys(row, Box::new(moved)).await?.0 != def {
            wrong.push("the def hash holds the address of a dep".to_owned());
        }

        let renamed = |i| format!("//d:renamed{i}");
        let stays = self.keys(row, Box::new(renamed)).await?.1 == key;
        match row.shows_address {
            None if !stays => wrong.push("renaming the deps moves the key".to_owned()),
            Some(why) if stays => wrong.push(format!(
                "renaming the deps keeps the key, so drop `shows_address` ({why})"
            )),
            _ => {}
        }

        let swapped = |(a, b): (usize, usize)| -> Naming {
            Box::new(move |i| match i {
                i if i == a => dep(b),
                i if i == b => dep(a),
                i => dep(i),
            })
        };
        for &(a, b) in row.swaps {
            if self.keys(row, swapped((a, b))).await?.1 == key {
                wrong.push(format!("${a} and ${b} trading places keep the key"));
            }
        }
        for &(a, b) in row.same_place {
            if self.keys(row, swapped((a, b))).await?.1 != key {
                wrong.push(format!("the order of ${a} and ${b} moves the key"));
            }
        }

        for i in 0..row.deps() {
            let other = move |j| dep(if j == i { 99 } else { j });
            let moves = self.keys(row, Box::new(other)).await?.1 != key;
            if moves == row.unkeyed.contains(&i) {
                wrong.push(format!("another content for ${i}: the key moves: {moves}"));
            }
        }
        Ok(wrong)
    }
}

#[tokio::test]
async fn no_driver_keys_a_target_on_a_deps_address() -> anyhow::Result<()> {
    let bench = Bench::new()?;
    let mut wrong = Vec::new();
    for row in rows() {
        assert!(row.deps() > 0, "{}: a row names a dep", row.driver);
        match bench.check(&row).await {
            Ok(found) => wrong.extend(found.iter().map(|w| format!("{}: {w}", row.driver))),
            Err(e) => wrong.push(format!("{}: {e:#}", row.driver)),
        }
    }
    assert!(
        wrong.is_empty(),
        "a key holds which content fills which place, never a dep's address \
         (docs/CACHE_KEYS.md):\n{}",
        wrong.join("\n")
    );
    Ok(())
}

/// A cdylib cannot be linked here, so its source is read: a plugin that starts
/// to export a driver, or exports one more, must reach [`Bench::new`].
#[test]
fn the_bench_registers_what_the_cdylibs_export() -> anyhow::Result<()> {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut exporting = Vec::new();
    for entry in std::fs::read_dir(crates)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // The test cdylib ships with nothing.
        if !name.ends_with("-cdylib") || name == "plugin-entrypoint-test-cdylib" {
            continue;
        }
        let code = std::fs::read_to_string(entry.path().join("src/lib.rs"))?;
        let pushes = code.matches("drivers.push(").count();
        if pushes == 0 {
            assert!(
                !code.contains("managed_driver"),
                "{name} exports drivers in a way this test does not read"
            );
            continue;
        }
        let from = CDYLIBS.iter().find(|(krate, _)| *krate == name);
        assert!(
            pushes == 1 && from.is_some_and(|(_, from)| code.contains(from)),
            "{name} exports other drivers than `Bench::new` registers: add them there, a row for \
             each, and update CDYLIBS"
        );
        exporting.push(name);
    }
    assert_eq!(
        exporting.len(),
        CDYLIBS.len(),
        "exporting drivers: {exporting:?}"
    );
    Ok(())
}

// The engine wants a runtime.
#[tokio::test]
async fn every_registered_driver_has_a_row() -> anyhow::Result<()> {
    let registered: BTreeSet<String> = Bench::new()?.engine.driver_names().into_iter().collect();
    let rows = rows();
    let mut covered: BTreeMap<&str, usize> = BTreeMap::new();
    for row in &rows {
        *covered.entry(row.driver).or_default() += 1;
    }
    for (driver, _) in NO_DEPS {
        assert!(
            covered.insert(driver, 1).is_none(),
            "{driver} has a row, so it takes deps: drop it from NO_DEPS"
        );
    }
    let missing: Vec<_> = registered
        .iter()
        .filter(|d| !covered.contains_key(d.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "drivers without a row: {missing:?}. Add one to `rows` naming a dep in every place the \
         driver takes one, or, if it takes none, a line to NO_DEPS saying so"
    );
    let gone: Vec<_> = covered
        .keys()
        .filter(|d| !registered.contains(**d))
        .collect();
    assert!(gone.is_empty(), "rows of no registered driver: {gone:?}");
    Ok(())
}
