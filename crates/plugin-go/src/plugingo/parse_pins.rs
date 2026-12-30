//! What each Go driver's `parse` hands the engine, pinned.
//!
//! The def hash reaches every cache key, the inputs decide what is staged and
//! hashed, and the raw def is what `run` reads. A refactor of `parse` must leave
//! all of them byte-identical, so each driver parses one spec exercising every
//! dep-group shape it treats specially, and the result is compared with a
//! golden:
//!
//! - `hash` is the def hash itself, readable.
//! - `inputs`, `outputs` and `raw_def` are an xxh3 of their JSON serialization.
//! - `ids` is each input's `origin_id`, in input order, readable: `inputs`
//!   covers them too.
//!
//! A moved `hash` invalidates every cached target of that driver: update it only
//! alongside a deliberate format-version bump.
//!
//! Every `inputs`, and the `raw_def` of each driver that keeps its dep groups on
//! it, moved when a dep's id became its group's (or its place in an ordered
//! group), and with them the `hash` of `golist`, `compile` and `testmain`, which
//! hold ids. No format version moved with it: the key format `k3` of the same
//! change moved every key.
//!
//! The `hash` of each driver that stages the toolchain, and of `lint`, moved
//! with its format version when the addresses of the toolchain and of the deps
//! left the def hashes; so did the `raw_def` of those that kept the toolchain's
//! address for the hash alone. [`pin`] checks that no address comes back.

use super::driver_compile::GoCompileDriver;
use super::driver_download::GoDownloadDriver;
use super::driver_format::GoFormatDriver;
use super::driver_golist::GoGolistDriver;
use super::driver_lint::{GoLintDriver, GoLintFixDriver, GoLintGateDriver};
use super::driver_lint_facts::GoLintFactsDriver;
use super::driver_lint_inspect::GoLintInspectDriver;
use super::driver_lint_std_facts::GoLintStdFactsDriver;
use super::driver_testmain::GoTestmainDriver;
use super::toolchain::{GoToolchainDriver, HostPlatform};
use hcore::htvalue::Value;
use hdriver_support::driver_managed::ManagedDriver;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::ParseRequest;
use hplugin::driver::targetdef::TargetDef;
use hplugin::provider::TargetSpec;
use std::collections::HashMap;
use std::sync::Arc;

const RUNNER: &str = "//tools/devenv:runner";

/// The platform the pinned SDK runs on. Its address, `os`/`arch` included,
/// is in the inputs of every driver that stages the toolchain, so a pin
/// computed on the host's would hold on one platform.
const HOST: HostPlatform = HostPlatform {
    goos: "linux",
    goarch: "amd64",
};

#[derive(Debug, PartialEq, Eq)]
struct Pin {
    hash: String,
    inputs: u64,
    outputs: u64,
    raw_def: u64,
    ids: Vec<String>,
}

fn golden(hash: &str, inputs: u64, outputs: u64, raw_def: u64, ids: &[&str]) -> Pin {
    Pin {
        hash: hash.to_string(),
        inputs,
        outputs,
        raw_def,
        ids: ids.iter().map(|id| id.to_string()).collect(),
    }
}

fn xxh3_json(v: &(impl serde::Serialize + ?Sized)) -> u64 {
    xxhash_rust::xxh3::xxh3_64(&serde_json::to_vec(v).expect("serialize"))
}

async fn parse(driver: &impl ManagedDriver, spec: TargetSpec) -> TargetDef {
    let ct = hcore::hasync::StdCancellationToken::new();
    driver
        .parse(
            ParseRequest {
                request_id: "t".to_string(),
                target_spec: Arc::new(spec),
            },
            &ct,
        )
        .await
        .expect("parse")
        .target_def
}

/// `spec` with every target its `deps` name moved to another package and
/// renamed, the output group it selects kept.
fn with_moved_deps(mut spec: TargetSpec) -> TargetSpec {
    if let Some(Value::Map(groups)) = spec.config.get_mut("deps") {
        for addrs in groups.values_mut() {
            let Value::List(addrs) = addrs else {
                panic!("a dep group is a list: {addrs:?}");
            };
            for addr in addrs {
                let Value::String(raw) = addr else {
                    panic!("a dep is a string: {addr:?}");
                };
                let (target, selected) = match raw.split_once('|') {
                    Some((target, group)) => (target, format!("|{group}")),
                    None => (raw.as_str(), String::new()),
                };
                let target = target.strip_prefix("//").expect("an absolute address");
                *raw = format!("//moved/{target}_renamed{selected}");
            }
        }
    }
    spec
}

/// The def hash holds no address of a dep, nor of the toolchain: what the run
/// sees of either is in the key through the input's record.
async fn assert_holds_no_dep_address(driver: &impl ManagedDriver, spec: &TargetSpec) {
    let name = &spec.driver;
    let base = parse(driver, spec.clone()).await;
    let moved = parse(driver, with_moved_deps(spec.clone())).await;
    assert_eq!(moved.hash, base.hash, "{name}: a dep moved the def hash");
    if spec.config.contains_key("go_version") {
        let on = async |toolchain: &str| {
            let mut spec = spec.clone();
            spec.config.insert("go_version".to_string(), s(toolchain));
            parse(driver, spec).await.hash
        };
        let target = on("//tools:go").await;
        assert_eq!(
            on("//sdk/new:golang").await,
            target,
            "{name}: the toolchain target moved the def hash"
        );
        // Which kind it is stays: a run reads `PATH` for all but a pinned one.
        assert_ne!(on("host").await, target, "{name}: host or a target");
        assert_ne!(base.hash, target, "{name}: pinned or a target");
        assert_ne!(on("1.20.0").await, base.hash, "{name}: the pinned version");
    }
}

/// What `driver` makes of `spec`, once [`assert_holds_no_dep_address`] holds.
async fn pin(driver: &impl ManagedDriver, spec: TargetSpec) -> Pin {
    assert_holds_no_dep_address(driver, &spec).await;
    let def = parse(driver, spec).await;
    Pin {
        hash: String::from_utf8(def.hash.clone()).expect("hash is hex"),
        inputs: xxh3_json(&def.inputs),
        outputs: xxh3_json(&def.outputs),
        raw_def: xxh3_json(&*def.raw_def),
        ids: def.inputs.iter().map(|i| i.origin_id.clone()).collect(),
    }
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn list(vs: &[&str]) -> Value {
    Value::List(vs.iter().map(|v| s(v)).collect())
}

fn groups(gs: &[(&str, &[&str])]) -> Value {
    Value::Map(gs.iter().map(|(g, vs)| (g.to_string(), list(vs))).collect())
}

/// One output group only: `out` is a `HashMap`, so two groups would come out in
/// iteration order and the pin would flake.
fn spec(driver: &str, config: &[(&str, Value)]) -> TargetSpec {
    TargetSpec {
        addr: Addr::new(PkgBuf::from("app/lib"), "t".to_string(), Default::default()),
        driver: driver.to_string(),
        config: config
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect::<HashMap<_, _>>(),
        ..Default::default()
    }
}

#[tokio::test]
async fn compile() {
    let spec = spec(
        "go_compile",
        &[
            ("p_flag", s("example.com/app/lib")),
            ("out_file", s("lib.a")),
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("go_version", s("1.26.4")),
            ("go_module", s("example.com/app")),
            ("module_go_version", s("1.21.3")),
            ("go_variant", s("v")),
            ("import_paths", list(&["fmt", "example.com/app/dep"])),
            ("s_files", list(&["a.s"])),
            ("embed_variant", list(&["embed"])),
            (
                "deps",
                groups(&[
                    ("", &["//app/lib:a.go", "//app/lib:b.go"]),
                    ("embed_src", &["//app/lib:assets", "//app/lib:more"]),
                    ("golist", &["//app/lib:_golist"]),
                    ("lib", &["//app/dep:build_lib"]),
                ]),
            ),
            ("out", groups(&[("a", &["lib.a"])])),
        ],
    );
    let driver = GoCompileDriver::new()
        .with_default_runner(Some(RUNNER.to_string()))
        .with_host(HOST);
    // Moved with `GO_COMPILE_FORMAT_VERSION` 5, when the toolchain became the
    // tool `go` (D4). `inputs` moved again when the toolchain input gained its
    // tool hint (D19), which is off every hash: `hash` did not. All but
    // `outputs` moved when the pin stopped taking the SDK's platform from the
    // machine running it (`HOST`); no production hash did. `hash` and
    // `raw_def` moved with 6, when `-lang` joined the def, and with 7, when
    // the export data split off (`export_file`; this spec declares no
    // `export` group, so it stays unsplit).
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "3876d2cd09d382e5",
            2139656455397443645,
            10521890657529364954,
            6929904116865912943,
            &[
                "ordered_dep|0|",
                "ordered_dep|1|",
                "dep|embed_src",
                "dep|embed_src",
                "dep|golist",
                "dep|lib",
                "tool|go",
                "runner",
                "scratch|0",
            ]
        )
    );
}

#[tokio::test]
async fn golist() {
    let spec = spec(
        "go_golist",
        &[
            ("import_path", s("example.com/app/lib")),
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("go_version", s("1.26.4")),
            ("go_module", s("example.com/app")),
            ("go_variant", s("v")),
            ("build_tags", list(&["tag"])),
            ("with_test", Value::Bool(true)),
            ("firstparty", Value::Bool(true)),
            (
                "deps",
                groups(&[
                    ("srcfiles", &["//app/lib:a.go", "//app/lib:b.go"]),
                    ("modfiles", &["//app:go.mod"]),
                ]),
            ),
            ("out", groups(&[("", &["golist.json"])])),
        ],
    );
    let driver = GoGolistDriver::new()
        .with_default_runner(Some(RUNNER.to_string()))
        .with_host(HOST);
    // `raw_def` moved when the def stopped carrying a copy of its dep inputs
    // (they are hashed, never read by `run`); `hash` and `inputs` did not.
    // `hash` moved with `GO_GOLIST_FORMAT_VERSION` 19 (portable `Dir`), then
    // with 20, when the toolchain became the tool `go` (D4); then again when
    // the runner input left the hashed dep inputs, since a runner's address is
    // in no def hash (D35). `inputs` moved when the toolchain input gained its
    // tool hint (D19), which is off every hash. `hash` and `inputs` moved when
    // the pin stopped taking the SDK's platform from the machine running it
    // (`HOST`); no production hash did. `hash` moved with 21 (`GoVersion`).
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "cd677965033ec114",
            13362641135854464002,
            14850982951679174278,
            10067372677690474052,
            &[
                "dep|modfiles",
                "dep|srcfiles",
                "dep|srcfiles",
                "runner",
                "tool|go",
                "scratch|0",
            ]
        )
    );
}

#[tokio::test]
async fn lint() {
    let spec = spec(
        "go_lint",
        &[
            ("import_path", s("example.com/app/lib")),
            ("module_path", s("example.com/app")),
            ("module_dir", s("app")),
            ("variant", s("test")),
            ("cgo_enabled", Value::Bool(true)),
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("go_version", s("1.26.4")),
            ("module_go_version", s("1.21.3")),
            ("import_paths", list(&["fmt"])),
            ("std_facts_imports", list(&["fmt"])),
            (
                "deps",
                groups(&[
                    ("", &["//app/lib:a.go"]),
                    ("govet_tool", &["//@heph/go/govet:govet"]),
                    ("lib", &["//app/dep:build_lib"]),
                    ("std_facts", &["//@heph/go/std:_lint-facts|facts"]),
                ]),
            ),
            ("out", groups(&[("", &["lint-report.json"])])),
        ],
    );
    let driver = GoLintDriver::new().with_default_runner(Some(RUNNER.to_string()));
    // Moved with `GO_LINT_FORMAT_VERSION` 6 (no toolchain address).
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "2eff07837368ea7b",
            1247890772536014872,
            1760905735178133697,
            11916531079875452250,
            &[
                "ordered_dep|0|",
                "dep|govet_tool",
                "dep|lib",
                "dep|std_facts",
                "runner",
            ]
        )
    );
}

/// A third-party package's facts: its sources, a third-party import's facts
/// and the std facts directory.
#[tokio::test]
async fn lint_facts() {
    let spec = spec(
        "go_lint_facts",
        &[
            ("import_path", s("example.com/dep")),
            ("module_path", s("example.com/dep")),
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("lang_version", s("1.22")),
            ("import_paths", list(&["example.com/other", "io"])),
            ("std_facts_imports", list(&["io"])),
            (
                "deps",
                groups(&[
                    ("", &["//@heph/go/thirdparty/dep:a.go"]),
                    ("govet_tool", &["//@heph/go/govet:govet"]),
                    ("lib_io", &["//@heph/go/std/io:build_lib"]),
                    (
                        "facts_example_com_other",
                        &["//@heph/go/thirdparty/other:_lint-facts|facts"],
                    ),
                    ("std_facts", &["//@heph/go/std:_lint-facts|facts"]),
                ]),
            ),
            ("out", groups(&[("facts", &["lint.facts"])])),
        ],
    );
    let driver = GoLintFactsDriver::new().with_default_runner(Some(RUNNER.to_string()));
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "29ff301c5f5c804c",
            17775197695660789327,
            13400901634279069699,
            6499587937982863148,
            &[
                "ordered_dep|0|",
                "dep|facts_example_com_other",
                "dep|govet_tool",
                "dep|lib_io",
                "dep|std_facts",
                "runner",
            ]
        )
    );
}

/// The standard library's facts: the toolchain and heph-govet only.
#[tokio::test]
async fn lint_std_facts() {
    let spec = spec(
        "go_lint_std_facts",
        &[
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("go_version", s("1.26.4")),
            (
                "deps",
                groups(&[("govet_tool", &["//@heph/go/govet:govet"])]),
            ),
        ],
    );
    let driver = GoLintStdFactsDriver::new()
        .with_default_runner(Some(RUNNER.to_string()))
        .with_host(HOST);
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "4b6d670d3cc4d53f",
            6324673030186227949,
            14731874694752946588,
            18085822331990674869,
            &["dep|govet_tool", "tool|go", "runner"]
        )
    );
}

fn report_deps() -> Value {
    groups(&[
        ("report", &["//app/lib:analyze_a", "//app/lib:analyze_b"]),
        ("config", &["//:.golangci.yml"]),
        ("", &["//app/lib:a.go"]),
    ])
}

/// The ids of [`report_deps`].
const REPORT_IDS: &[&str] = &[
    "dep|",
    "dep|config",
    "ordered_dep|0|report",
    "ordered_dep|1|report",
];

#[tokio::test]
async fn lint_gate() {
    let spec = spec(
        "go_lint_gate",
        &[
            ("deps", report_deps()),
            ("report_builds", list(&["v=a", "v=b"])),
        ],
    );
    assert_eq!(
        pin(&GoLintGateDriver::new(), spec).await,
        golden(
            "8b1a0743a988b02a",
            13753831968713311870,
            9444422325801888874,
            2119275398982815444,
            REPORT_IDS
        )
    );
}

#[tokio::test]
async fn lint_fix() {
    let spec = spec(
        "go_lint_fix",
        &[
            ("deps", report_deps()),
            ("report_builds", list(&["v=a", "v=b"])),
            ("out", groups(&[("", &["a.go"])])),
        ],
    );
    assert_eq!(
        pin(&GoLintFixDriver::new(), spec).await,
        golden(
            "8b1a0743a988b02a",
            13753831968713311870,
            7464485803555944410,
            2119275398982815444,
            REPORT_IDS
        )
    );
}

#[tokio::test]
async fn lint_inspect() {
    let spec = spec(
        "go_lint_inspect",
        &[
            (
                "deps",
                groups(&[
                    ("report", &["//app/lib:analyze_a", "//app/lib:analyze_b"]),
                    ("govet_tool", &["//@heph/go/govet:govet"]),
                    ("config", &["//:.golangci.yml"]),
                ]),
            ),
            ("report_builds", list(&["v=a", "v=b"])),
            ("module_path", s("example.com/app")),
            ("run_go", s("go1.22")),
        ],
    );
    let driver = GoLintInspectDriver::new().with_default_runner(Some(RUNNER.to_string()));
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "a9dfc29a36c2e8a2",
            8245645976752040948,
            8416522964742841179,
            1815768191593274430,
            &[
                "dep|config",
                "dep|govet_tool",
                "ordered_dep|0|report",
                "ordered_dep|1|report",
                "runner",
            ]
        )
    );
}

fn format_spec(driver: &str) -> TargetSpec {
    spec(
        driver,
        &[(
            "deps",
            groups(&[
                ("", &["//app/lib:a.go", "//app/lib:b.go"]),
                ("govet_tool", &["//@heph/go/govet:govet"]),
                ("config", &["//:.golangci.yml"]),
            ]),
        )],
    )
}

/// The ids of [`format_spec`].
const FORMAT_IDS: &[&str] = &["dep|", "dep|", "dep|config", "dep|govet_tool", "runner"];

#[tokio::test]
async fn format() {
    let driver = GoFormatDriver::fix().with_default_runner(Some(RUNNER.to_string()));
    assert_eq!(
        pin(&driver, format_spec("go_format")).await,
        golden(
            "6f840dba3c8960a2",
            17387409079030362943,
            9887955642903338788,
            12625720049536090569,
            FORMAT_IDS
        )
    );
}

#[tokio::test]
async fn format_check() {
    let driver = GoFormatDriver::check().with_default_runner(Some(RUNNER.to_string()));
    assert_eq!(
        pin(&driver, format_spec("go_format_check")).await,
        golden(
            "b826610abe9904c0",
            17387409079030362943,
            9444422325801888874,
            7776065526241545597,
            FORMAT_IDS
        )
    );
}

#[tokio::test]
async fn download() {
    let spec = spec(
        "go.download",
        &[
            ("module", s("gopkg.in/yaml.v2")),
            ("version", s("v2.4.0")),
            ("go_version", s("1.26.4")),
        ],
    );
    let driver = GoDownloadDriver::new()
        .with_default_runner(Some(RUNNER.to_string()))
        .with_host(HOST);
    // Moved when the toolchain became the tool `go`, its address in the hash (D4).
    // `inputs` moved again when the toolchain input gained its tool hint (D19),
    // which is off every hash: `hash` did not. All but `outputs` moved when the
    // pin stopped taking the SDK's platform from the machine running it
    // (`HOST`); no production hash did. `hash` moved with
    // GO_DOWNLOAD_FORMAT_VERSION 2, which makes the toolchain change explicit.
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "8d213ece60624dc7",
            14776155187340786240,
            15567405449820001154,
            6734500839979433228,
            &["tool|go", "runner", "scratch|0"]
        )
    );
}

#[tokio::test]
async fn link() {
    let spec = spec(
        "go.link",
        &[
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("go_version", s("1.26.4")),
            ("goexperiment", list(&["b", "a"])),
            ("buildmode", s("pie")),
            ("race", Value::Bool(true)),
            ("test_binary", Value::Bool(true)),
            ("main_import_path", s("")),
            ("import_paths", list(&["fmt", "example.com/app/dep"])),
            ("flags", list(&["-X", "main.v=${read://app:version}", "-s"])),
            (
                "deps",
                groups(&[
                    ("testmain", &["//app/lib:testmain_lib"]),
                    ("lib_fmt", &["//@heph/go/std:fmt"]),
                    ("lib_example_com_app_dep", &["//app/dep:build_lib"]),
                    ("link_deps", &["//app/lib:stamp.txt"]),
                ]),
            ),
            ("out", groups(&[("bin", &["test_binary"])])),
        ],
    );
    let driver = super::driver_link::GoLinkDriver::new()
        .with_default_runner(Some(RUNNER.to_string()))
        .with_host(HOST);
    // Moved with `GO_LINK_FORMAT_VERSION` 2, when the toolchain became the
    // tool `go` (D4). `inputs` moved again when the toolchain input gained its
    // tool hint (D19), which is off every hash: `hash` did not. All but
    // `outputs` moved when the pin stopped taking the SDK's platform from the
    // machine running it (`HOST`); no production hash did. `hash` moved with
    // the key format `k4`, when an option's text became hashed by its parts,
    // without the address of a `${read://…}`.
    assert_eq!(
        pin(&driver, spec).await,
        golden(
            "125ac56f41221097",
            5716814595557719309,
            6768305426914331700,
            17831427871649063360,
            &[
                "dep|lib_example_com_app_dep",
                "dep|lib_fmt",
                "dep|link_deps",
                "dep|testmain",
                "tool|go",
                "runner",
            ]
        )
    );
}

#[tokio::test]
async fn testmain() {
    let spec = spec(
        "go_testmain",
        &[
            (
                "deps",
                groups(&[
                    ("golist", &["//app/lib:_golist", "//app/lib:_golist_x"]),
                    ("test", &["//app/lib:a_test.go"]),
                    ("xtest", &["//app/lib:b_test.go", "//app/lib:c_test.go"]),
                    ("ignored", &["//app/lib:not_an_input"]),
                ]),
            ),
            ("out", groups(&[("", &["testmain.go"])])),
        ],
    );
    assert_eq!(
        pin(&GoTestmainDriver, spec).await,
        golden(
            // Moved by GO_TESTMAIN_FORMAT_VERSION 4 (D16's check after the run).
            "1e26741c47d062a4",
            10405318663693461409,
            15317576171529450432,
            14639456915884861670,
            &[
                "dep|golist",
                "dep|golist",
                "dep|test",
                "dep|xtest",
                "dep|xtest",
            ]
        )
    );
}

#[tokio::test]
async fn toolchain() {
    let spec = spec(
        "go_toolchain",
        &[
            ("version", s("1.26.4")),
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("sha256", s("abc")),
            ("out", groups(&[("", &["go/"])])),
        ],
    );
    assert_eq!(
        pin(&GoToolchainDriver, spec).await,
        // Moved when the pinned SDK became tools plus support_files (D7, D4).
        golden(
            "11c569d9ea4b4a56",
            9444422325801888874,
            11215949886407070152,
            3845124157220098524,
            &[]
        )
    );
}
