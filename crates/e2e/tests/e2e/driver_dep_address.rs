//! Guard: no first-party driver keys a target on the address of a dep
//! (`docs/CACHE_KEYS.md`).
//!
//! The key's records bind which content fills which place. Nothing makes a
//! driver keep an address out of its own def hash: a driver that hashes its spec
//! works, passes its tests, and rebuilds whenever a producer is renamed. So
//! every registered driver has a row in [`rows`], a target of it with deps, or
//! one in [`NO_DEPS`]. The list of drivers is what the plugins register, so a
//! new driver without a row fails [`every_registered_driver_has_a_row`]. Each
//! option of a driver's schema has a dep in one of its rows, or is listed as
//! taking none ([`NEVER_DEPS`], [`NOT_DEPS`]), so a new option fails
//! [`every_option_has_a_dep_in_a_row_or_takes_none`].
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
//! A `${read://…}` or `${src://…}` in an option names a dep too, and
//! [`reference_rows`] holds each driver that takes one to the same rules.
//!
//! Three addresses a def hash does hold are not in the table:
//!
//! - `go.golist`'s `thirdparty_download_addr`: the run writes it to its output;
//! - `oci.load` without a `tag`: the loaded repository is named after the
//!   image, so the row sets one;
//! - the text of a `${runtime_read://…}`, whose content is in no key.
//!
//! `auth.credential` hashes its whole declaration, references included, and is
//! exempt: its def hash reaches no consumer's key.
//!
//! One driver has deps whose addresses are in the key on purpose, though not in
//! the def hash: `go.golist`, whose run writes them to its output. It annotates
//! those inputs `source_map=true`, and the host keys the address. Its row lists
//! those deps, and holds the rest of its inputs to the rules above.
//!
//! What this cannot see:
//!
//! - It never runs a driver. One whose result depends on a dep's address or
//!   package, while its input does not ask for the source map, passes here and
//!   serves the old address after a rename.
//! - `same_place` is asserted, not proven: the row says that the run cannot see
//!   the order of two deps, and nothing checks it. A driver that shows its run
//!   an unsorted list passes, and serves the old order after a swap.
//! - `credentials` and `scratch` name targets that no key holds. The options
//!   are listed as taking no dep, and nothing here checks that.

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
use hmodel::htpkg::PkgBuf;
use hplugin::driver::TargetAddr;
use hplugin::driver::sandbox::{Dep, Sandbox, Tool};
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    TargetSpec,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

/// A target of one driver, with a dep in every place the driver keys.
#[derive(Clone)]
pub(super) struct Row {
    pub(super) driver: &'static str,
    /// The spec. `$0`, `$1`, … stand for the addresses of its deps, and
    /// [`OWN_PROBE`] for the probe of its Go toolchain and runner.
    pub(super) config: serde_json::Value,
    /// The deps that, trading places, make another build.
    swaps: Vec<(usize, usize)>,
    /// The deps that share a place whose order the run cannot see.
    same_place: &'static [(usize, usize)],
    /// The deps whose content is in no key by design.
    unkeyed: Vec<usize>,
    /// The deps whose driver asks for the source map (`source_map=true`),
    /// because its result depends on their addresses: renaming one moves the
    /// key. Even then the address stays out of the def hash.
    source_mapped: &'static [usize],
}

pub(super) fn row(driver: &'static str, config: serde_json::Value) -> Row {
    Row {
        driver,
        config,
        swaps: Vec::new(),
        same_place: &[],
        unkeyed: Vec::new(),
        source_mapped: &[],
    }
}

impl Row {
    fn swaps(self, swaps: &[(usize, usize)]) -> Self {
        Self {
            swaps: swaps.to_vec(),
            ..self
        }
    }

    fn same_place(self, same_place: &'static [(usize, usize)]) -> Self {
        Self { same_place, ..self }
    }

    /// How many deps the row names: `$0` to the last one, no gap.
    fn deps(&self) -> usize {
        (0..)
            .take_while(|i| names_dep(&self.config, *i) || refers_to_dep(&self.config, *i))
            .count()
    }

    /// The options the row gives a dep, other than in a reference.
    fn dep_options(&self) -> impl Iterator<Item = &str> {
        self.config
            .as_object()
            .expect("a row's config is a map")
            .iter()
            .filter(|(_, value)| (0..self.deps()).any(|i| names_dep(value, i)))
            .map(|(option, _)| option.as_str())
    }

    /// This row with its Go toolchain given as a target and the probe of it, in
    /// place of a version; `None` for a row that names no toolchain. `go.lint`
    /// takes it in two options, and stages the one in `gotool`.
    fn on_a_toolchain_target(&self) -> Option<Self> {
        let toolchain = self.deps();
        let mut row = self.clone();
        let config = row.config.as_object_mut()?;
        for option in ["go_version", "gotool"] {
            if let Some(value) = config.get_mut(option) {
                *value = json!(format!("${toolchain}"));
            }
        }
        if row.deps() == toolchain {
            return None;
        }
        row.config
            .as_object_mut()?
            .insert("toolchain_probe".to_string(), json!(OWN_PROBE));
        row.swaps.push((0, toolchain));
        Some(row)
    }
}

/// Whether `value` holds dep `i`, not as a reference to it.
fn names_dep(value: &serde_json::Value, i: usize) -> bool {
    value.to_string().contains(&format!("\"${i}\""))
}

/// Whether a string in `value` has a `${read:$<i>}` or a `${src:$<i>}`.
fn refers_to_dep(value: &serde_json::Value, i: usize) -> bool {
    value.to_string().contains(&format!(":${i}}}"))
}

/// As a row's `toolchain_probe`: a reference to the probe of the row's own
/// toolchain and runner, whatever those are named. It is no dep of the row's
/// own: a driver may refuse any other probe.
pub(super) const OWN_PROBE: &str = "${own_probe}";

/// Puts the probe of `config`'s toolchain and runner where [`OWN_PROBE`] is.
fn name_own_probe(config: &mut BTreeMap<String, Value>) {
    let text = |option: &str| match config.get(option) {
        Some(Value::String(v)) => Some(v.clone()),
        _ => None,
    };
    if text("toolchain_probe").as_deref() != Some(OWN_PROBE) {
        return;
    }
    let tool = text("gotool").or_else(|| text("go_version"));
    let runner = text("runner").unwrap_or_else(|| "local".to_owned());
    let args = [("tool", tool.expect("a toolchain")), ("runner", runner)];
    let probe = Addr::new(
        PkgBuf::from("@heph/go/probe"),
        "goroot".to_owned(),
        args.map(|(k, v)| (k.to_owned(), v)).into(),
    );
    let read = format!("${{runtime_read:{}}}", probe.format());
    config.insert("toolchain_probe".to_owned(), Value::String(read));
}

/// `exec` and `bash` read the same options.
fn exec_row(driver: &'static str) -> Row {
    Row {
        unkeyed: vec![6],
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
///
/// `recorded_hashes` records the hashes of each row, under its driver and its
/// place among that driver's rows: put a new row after the driver's others.
pub(super) fn rows() -> Vec<Row> {
    let platforms = json!(["linux/amd64", "linux/arm64"]);
    let mut rows = vec![
        exec_row("exec"),
        exec_row("bash"),
        row("template", json!({"src": "$0", "out": "o"})),
        row("group", json!({"deps": {"one": ["$0"], "two": ["$1"]}})).swaps(&[(0, 1)]),
        row("group", json!({"deps": ["$0", "$1"]})).same_place(&[(0, 1)]),
        row("relocate", json!({"dep": "$0", "prefix": "x"})),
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
            source_mapped: &[0, 1, 2],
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
            .swaps(&[(0, 2), (2, 3)])
            .same_place(&[(0, 1)])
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
        .swaps(&[(0, 1), (1, 2)])
        .same_place(&[(2, 3)]),
        row(
            "go.lint",
            json!({
                "import_path": "example.com/a",
                "module_path": "example.com/a",
                "goos": "linux",
                "goarch": "amd64",
                "go_version": "1.26.4",
                "gotool": "1.26.4",
                "import_paths": ["fmt"],
                "deps": {
                    "": ["$0", "$1"],
                    "govet_tool": ["$2"],
                    "lib": ["$3"],
                    "std_facts": ["$4"],
                    "go_mod": ["$5"],
                },
                "runner": "$6",
                "out": {"": ["report.json"]},
            }),
        )
        .swaps(&[(0, 1), (0, 2), (2, 3), (3, 4), (4, 5), (5, 6)]),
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
    ];
    let on_targets: Vec<_> = rows.iter().filter_map(Row::on_a_toolchain_target).collect();
    rows.extend(on_targets);
    rows
}

/// One row per driver that takes a `${read://…}` or a `${src://…}`, with one in
/// each option that takes it. Not among [`rows`]: `recorded_hashes` numbers
/// those, and records references by themselves.
fn reference_rows() -> Vec<Row> {
    let exec = |driver| {
        row(
            driver,
            json!({
                "run": ["a", "${read:$0}", "v${src:$1}w"],
                "env": {"A": "${read:$2}", "B": "x${read:$3}y${read:$4}"},
                "out": "o",
            }),
        )
        .swaps(&[(0, 1), (0, 2), (2, 3), (3, 4)])
    };
    let mut go_link = rows()
        .into_iter()
        .find(|row| row.driver == "go.link")
        .expect("a row of go.link");
    let libs = go_link.deps();
    let flags = [libs, libs + 1].map(|i| format!("-X=main.v{i}=${{read:${i}}}"));
    let config = go_link.config.as_object_mut().expect("a config is a map");
    config.insert("flags".to_owned(), json!(flags));
    go_link.swaps.push((libs, libs + 1));
    vec![
        exec("exec"),
        exec("bash"),
        row(
            "template",
            json!({"src": "$0", "out": "o", "vars": {"a": "${read:$1}", "b": "x${read:$2}"}}),
        )
        .swaps(&[(0, 1), (1, 2)]),
        row(
            "http_fetch",
            json!({
                "url": "https://example.com/${read:$0}/${read:$1}",
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "out": "a",
            }),
        )
        .swaps(&[(0, 1)]),
        go_link,
        row(
            "oci.push",
            json!({"image": "$0", "ref": "${read:$1}/a:${read:$2}"}),
        )
        .swaps(&[(0, 1), (1, 2)]),
        row(
            "oci.tag",
            json!({"ref": "${read:$0}/a:b", "tags": ["${read:$1}", "${read:$2}"]}),
        )
        .swaps(&[(0, 1), (1, 2)]),
        row("oci.exists", json!({"ref": "${read:$0}/a:${read:$1}"})).swaps(&[(0, 1)]),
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
    .swaps(&[(0, 2), (2, 3), (3, 4)])
    .same_place(&[(0, 1)])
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
    ("http_fetch", "only in a reference: see `reference_rows`"),
    ("nix", "names nixpkgs packages"),
    ("oci.builder_platform", "asks the builder"),
    (
        "oci.exists",
        "only in a reference (`reference_rows`), and unhashed credentials",
    ),
    ("oci.pull", "only unhashed credentials"),
    ("oci.tag", "as `oci.exists`"),
    ("plugin", "names a file of a loaded plugin"),
    ("scratch", "declares a directory"),
    ("textfile", "its text is in its spec"),
];

/// The plugins shipped as a cdylib that export drivers. [`Bench::new`]
/// registers each one's `managed_drivers`, the list its cdylib exports.
const CDYLIBS: &[&str] = &[
    "plugin-devenv-cdylib",
    "plugin-gh-cdylib",
    "plugin-go-cdylib",
    "plugin-oci-cdylib",
];

/// The options that take no dep in any driver that has them. A `${read://…}`
/// in one does not count: the host makes that edge, not the driver.
/// `credentials` names targets, and no key holds which (`docs/CREDENTIALS.md`).
const NEVER_DEPS: &[&str] = &[
    "ambient_credentials",
    "build_tags",
    "cache",
    "credentials",
    "entrypoint",
    "env",
    "executable",
    "format",
    "goarch",
    "goexperiment",
    "goos",
    "import_path",
    "import_paths",
    "insecure",
    "layout",
    "module_path",
    "out",
    "pass_env",
    "platforms",
    "prefix",
    "ref",
    "resources",
    "run_go",
    "support_files",
    "toolchain_probe",
    "workdir",
];

/// The other options that take no dep, by driver.
const NOT_DEPS: &[(&[&str], &[&str])] = &[
    (&["archive.create"], &["strip_prefix"]),
    (
        &["archive.extract"],
        &["include", "max_bytes", "max_entries", "strip_components"],
    ),
    // The tools in `sources` are the credential's inputs: see NO_DEPS.
    (
        &["auth.credential"],
        &["persist", "present", "sources", "ttl"],
    ),
    // `read_only_deps` names groups of `deps`. `scratch` names targets that
    // declare a directory, and no key holds which.
    (
        &["bash", "exec"],
        &[
            "args",
            "codegen",
            "failure_out",
            "read_only_deps",
            "run",
            "runtime_env",
            "runtime_pass_env",
            "scratch",
            "timeout",
        ],
    ),
    (
        &["buildfile.format", "buildfile.format_check"],
        &["files", "indent"],
    ),
    (
        &["buildfile.lint_check"],
        &[
            "driverKwargsDigest",
            "patterns",
            "pluginFnsDigest",
            "requireTypeAnnotations",
            "walk",
        ],
    ),
    (
        &["devenv.runner"],
        &[
            "launch_pass_env",
            "mode",
            "profile",
            "root",
            "runtime_pass_env",
        ],
    ),
    (&["fs"], &["e", "f", "p"]),
    (&["gh.asset_url"], &["api", "asset"]),
    (
        &["go.compile"],
        &[
            "buildmode",
            "embed_variant",
            "gcflags",
            "go_module",
            "go_variant",
            "module_go_version",
            "out_file",
            "p_flag",
            "race",
            "s_files",
        ],
    ),
    (&["go.download"], &["module", "version"]),
    // `thirdparty_download_addr` is an address the run writes to its output.
    (
        &["go.golist"],
        &[
            "firstparty",
            "go_module",
            "go_variant",
            "race",
            "thirdparty_download_addr",
            "with_test",
        ],
    ),
    (
        &["go.link"],
        &[
            "buildmode",
            "flags",
            "main_import_path",
            "race",
            "test_binary",
        ],
    ),
    (
        &["go.lint"],
        &[
            "cgo_enabled",
            "module_dir",
            "module_go_version",
            "std_facts_imports",
            "variant",
        ],
    ),
    (
        &["go.lint_facts"],
        &["cgo_enabled", "lang_version", "std_facts_imports"],
    ),
    (
        &["go.lint_fix", "go.lint_gate", "go.lint_inspect"],
        &["report_builds"],
    ),
    (&["go.testmain"], &["mode"]),
    (&["go.toolchain"], &["sha256", "version"]),
    (
        &["http_fetch"],
        &["headers", "refresh", "sha256", "unpinned", "url"],
    ),
    (
        &["nix"],
        &[
            "allow_import_from_derivation",
            "nixpkgs",
            "packages",
            "programs",
            "system",
        ],
    ),
    (
        &["oci.docker_build"],
        &[
            "build_args",
            "builder",
            "cache_from",
            "cache_to",
            "secrets",
            "ssh",
            "stage",
        ],
    ),
    (&["oci.image"], &["cmd", "exposed_ports", "labels", "user"]),
    (&["oci.layer"], &["compress", "mode", "strip"]),
    (&["oci.load"], &["platform", "tag"]),
    (&["oci.pull"], &["all_platforms"]),
    (&["oci.runner"], &["run_args"]),
    (&["oci.tag"], &["tags"]),
    (
        &["relocate"],
        &["exclude", "include", "rename", "strip_prefix"],
    ),
    (
        &["scratch"],
        &["access", "max_size", "path", "remote", "version"],
    ),
    (&["template"], &["vars"]),
    (&["textfile"], &["text"]),
];

/// The target under test.
pub(super) const USE: &str = "//p:use";

/// Which address stands for dep `i` of a row.
pub(super) type Naming = Box<dyn Fn(usize) -> String + Send + Sync>;

/// The producer of file `d/f<i>.txt`.
pub(super) fn dep(i: usize) -> String {
    format!("//d:dep{i}")
}

/// `value` with each `$<i>` in a string, the whole of it or the address of a
/// reference, replaced by `naming(i)`.
pub(super) fn fill(value: &serde_json::Value, naming: &Naming) -> Value {
    match value {
        serde_json::Value::Null => Value::Null(),
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => Value::Int(n.as_i64().expect("an integer")),
        serde_json::Value::String(s) => {
            let mut pieces = s.split('$');
            let mut filled = pieces.next().unwrap_or_default().to_owned();
            for piece in pieces {
                let rest = piece.trim_start_matches(|c: char| c.is_ascii_digit());
                let digits = piece.strip_suffix(rest).unwrap_or_default();
                match digits.parse() {
                    Ok(i) => filled.push_str(&naming(i)),
                    Err(_) => filled.push('$'),
                }
                filled.push_str(rest);
            }
            Value::String(filled)
        }
        serde_json::Value::Array(items) => {
            Value::List(items.iter().map(|v| fill(v, naming)).collect())
        }
        serde_json::Value::Object(map) => {
            let filled = map.iter().map(|(k, v)| (k.clone(), fill(v, naming)));
            let mut filled = filled.collect();
            name_own_probe(&mut filled);
            Value::Map(filled.into_iter().collect())
        }
    }
}

/// Serves `//p:use`, the target under test, and a `textfile` for every other
/// address. The content and the file name of one follow the number its name
/// ends with, so `//d:dep3`, `//d:renamed3` and `//elsewhere:moved3` all make
/// the same file, each in its package, and hand down the same [`transitive`].
/// The rest (a toolchain, what a dep hands down) say `0` and hand down nothing.
#[derive(Default)]
struct Producers {
    under_test: Arc<Mutex<TargetSpec>>,
    fixed: Fixed,
}

/// Targets served as they are, by address, ahead of the rest.
pub(super) type Fixed = BTreeMap<String, FixedTarget>;

#[derive(Clone)]
pub(super) struct FixedTarget {
    pub(super) target_spec: TargetSpec,
    pub(super) meta: Option<Arc<hattach::TargetMeta>>,
}

impl Producers {
    fn spec(&self, addr: &Addr) -> TargetSpec {
        let under_test = self.under_test.lock().expect("lock").clone();
        if *addr == under_test.addr {
            return under_test;
        }
        let scratch = addr.package.as_str() == "@heph/go/gocache";
        if scratch || addr.format() == "//@heph/oci:blobs" {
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
            transitive: if digits.is_empty() {
                Sandbox::default()
            } else {
                transitive()
            },
            ..TargetSpec::default()
        }
    }
}

/// What every dep of a row hands its consumer: a tool and a dep, the same ones
/// whatever the dep. The engine merges them under ids made of the address of
/// the dep that handed them down, so a def hash that holds such an id moves
/// when that dep is renamed.
fn transitive() -> Sandbox {
    let target = |addr| TargetAddr::parse(addr, &PkgBuf::from("")).expect("an address");
    let mut sandbox = Sandbox::default();
    sandbox.push_tool(Tool {
        r#ref: target("//t:tool"),
        group: "handed_tool".to_owned(),
        hash: true,
        id: "tool".to_owned(),
    });
    sandbox.push_dep(Dep {
        r#ref: target("//t:dep"),
        group: "handed_dep".to_owned(),
        runtime: true,
        hash: true,
        id: "dep".to_owned(),
        ..Dep::default()
    });
    sandbox
}

impl Provider for Producers {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "producers".to_owned(),
        })
    }

    /// Those of a Go toolchain's address, of its probe's and of a Go cache's.
    fn address_args(&self) -> Vec<String> {
        [
            "arch", "go", "goarch", "goos", "mod", "os", "runner", "tool", "var",
        ]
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
            if let Some(fixed) = self.fixed.get(&req.addr.format()) {
                let FixedTarget { target_spec, meta } = fixed.clone();
                return Ok(GetResponse::with_meta(target_spec, meta));
            }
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
pub(super) struct Bench {
    pub(super) dir: hcore::fsutil::TempDir,
    pub(super) engine: Arc<Engine>,
    under_test: Arc<Mutex<TargetSpec>>,
}

/// Turns a driver of the named plugin into the one the engine gets.
pub(super) type Seam = fn(&str, Box<dyn ManagedDriver>) -> anyhow::Result<Box<dyn ManagedDriver>>;

/// More plugins, by name, with their drivers.
pub(super) type MorePlugins = Vec<(&'static str, Vec<Box<dyn ManagedDriver>>)>;

impl Bench {
    fn new() -> anyhow::Result<Self> {
        Self::over(|_, driver| Ok(driver), Fixed::new(), Vec::new())
    }

    /// The bench with the drivers of the cdylib plugins, and those of `more`,
    /// behind `seam`, and `fixed` beside the producers.
    pub(super) fn over(seam: Seam, fixed: Fixed, more: MorePlugins) -> anyhow::Result<Self> {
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
                remote_cache_writes: false,
            }])?;
        }
        // Each from the list its cdylib exports. A fifth one goes in CDYLIBS too.
        let options = Default::default();
        let plugins = [
            ("go", hplugin_go::plugingo::managed_drivers(None)),
            ("oci", hplugin_oci::pluginoci::managed_drivers()),
            ("gh", hplugin_gh::managed_drivers()),
            (
                "devenv",
                hplugin_devenv::plugindevenv::managed_drivers(&options, &home, true)?,
            ),
        ];
        for (name, drivers) in plugins.into_iter().chain(more) {
            e.register_plugin(name, |_| {
                drivers
                    .into_iter()
                    .try_fold(PluginParts::default(), |parts, driver| {
                        Ok(parts.with_managed_driver(seam(name, driver)?))
                    })
            })?;
        }
        let producers = Producers {
            fixed,
            ..Producers::default()
        };
        let under_test = Arc::clone(&producers.under_test);
        e.register_plugin("producers", |_| {
            Ok(PluginParts::default().with_provider(Box::new(producers)))
        })?;
        let engine = Arc::new(e);
        engine.install_exec_runner_host();
        Ok(Self {
            dir,
            engine,
            under_test,
        })
    }

    /// The def hash and the key of `row` with its deps named by `naming`.
    pub(super) async fn keys(
        &self,
        row: &Row,
        naming: Naming,
    ) -> anyhow::Result<(Vec<u8>, String)> {
        self.keys_at(USE, row, naming).await
    }

    /// [`keys`](Self::keys), for a target of `row` at the address `at`.
    async fn keys_at(
        &self,
        at: &str,
        row: &Row,
        naming: Naming,
    ) -> anyhow::Result<(Vec<u8>, String)> {
        let Value::Map(config) = fill(&row.config, &naming) else {
            anyhow::bail!("a row's config is a map");
        };
        let addr = parse_addr(at)?;
        *self.under_test.lock().expect("lock") = TargetSpec {
            addr: addr.clone(),
            driver: row.driver.to_owned(),
            config: config.into_iter().collect(),
            ..TargetSpec::default()
        };
        self.keys_of(&addr).await
    }

    /// The def hash and the key of the target at `addr`.
    pub(super) async fn keys_of(&self, addr: &Addr) -> anyhow::Result<(Vec<u8>, String)> {
        let rs = self.engine.new_state();
        let def = Arc::clone(&self.engine)
            .get_def(Arc::clone(&rs), addr)
            .await?;
        let hashin = Arc::clone(&self.engine).meta(rs, addr).await?.hashin;
        Ok((def.target_def.hash.clone(), hashin))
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
        let source_mapped = row.source_mapped;
        let others = move |i| {
            if source_mapped.contains(&i) {
                dep(i)
            } else {
                renamed(i)
            }
        };
        if self.keys(row, Box::new(others)).await?.1 != key {
            wrong.push("renaming the deps moves the key".to_owned());
        }
        for &i in source_mapped {
            let only = move |j| if j == i { renamed(j) } else { dep(j) };
            if self.keys(row, Box::new(only)).await?.1 == key {
                wrong.push(format!(
                    "renaming ${i} keeps the key, so drop it from `source_mapped`"
                ));
            }
        }

        let swapped = |(a, b): (usize, usize)| -> Naming {
            Box::new(move |i| match i {
                i if i == a => dep(b),
                i if i == b => dep(a),
                i => dep(i),
            })
        };
        for &(a, b) in &row.swaps {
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
    for row in rows().into_iter().chain(reference_rows()) {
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

/// `A` and `B` read two producers, and `C` one of the two. Which one is in no
/// def hash, so the key has it from the records, one for each place.
#[tokio::test]
async fn one_reference_in_two_places_is_keyed_in_both() -> anyhow::Result<()> {
    let bench = Bench::new()?;
    for driver in ["exec", "bash"] {
        let reads = |c: &str| {
            let env = json!({"A": "${read:$0}", "B": "${read:$1}", "C": c});
            row(driver, json!({"run": ["true"], "out": "o", "env": env}))
        };
        let (first, second) = (reads("${read:$0}"), reads("${read:$1}"));
        let of_first = bench.keys(&first, Box::new(dep)).await?;
        let of_second = bench.keys(&second, Box::new(dep)).await?;
        assert_eq!(of_first.0, of_second.0, "{driver}: the def hashes");
        assert_ne!(of_first.1, of_second.1, "{driver}: the keys");

        // These names sort in the opposite order.
        let renamed = |i| format!("//d:{}{i}", if i == 0 { "z" } else { "a" });
        let after = bench.keys(&first, Box::new(renamed)).await?;
        assert_eq!(after, of_first, "{driver}: renamed");
    }
    Ok(())
}

/// The run of a `${src://…}` is given a path, which has the producer's package
/// in it. The def hash does not, so the key has to move without it.
#[tokio::test]
async fn a_src_moved_to_another_package_moves_the_key() -> anyhow::Result<()> {
    let bench = Bench::new()?;
    for driver in ["exec", "bash"] {
        let row = row(driver, json!({"run": ["cat", "${src:$0}"], "out": "o"}));
        let (def, key) = bench.keys(&row, Box::new(dep)).await?;
        let moved = |i| format!("//elsewhere:moved{i}");
        let (moved_def, moved_key) = bench.keys(&row, Box::new(moved)).await?;
        assert_eq!(def, moved_def, "{driver}: the def hash");
        assert_ne!(key, moved_key, "{driver}: the path is another");
    }
    Ok(())
}

/// The drivers whose def hash moves with the target's own name, and what of the
/// output the name is in. Everywhere else, a target renamed is not built again
/// for a consumer.
const NAMED_AFTER_THEMSELVES: &[(&str, &str)] = &[
    ("hostbin", "the name is the binary it finds"),
    (
        "nix",
        "its scripts name the target, and the store path of an environment named after it",
    ),
    ("oci.docker_build", "writes `<name>.digest`"),
    ("oci.image", "writes `<name>.digest`"),
    ("oci.index", "writes `<name>.digest`"),
    ("oci.layer", "writes its descriptor, a file named after it"),
    ("oci.load", "writes `<name>.ref`"),
];

/// The drivers without a target that can be renamed here: each target is made
/// under a fixed name.
const FIXED_NAMES: &[&str] = &[
    "buildfile.format",
    "buildfile.format_check",
    "buildfile.lint_check",
    "oci.builder_platform",
    "plugin",
];

/// A target's name reaches its def hash only as part of its output. Each row
/// names its output file where the driver takes one, so the default, which is
/// the target's name in many drivers, does not count.
#[tokio::test]
async fn a_targets_own_name_is_in_no_def_hash() -> anyhow::Result<()> {
    let bench = Bench::new()?;
    let without_deps = super::recorded_hashes::without_deps();
    let credential = json!({
        "sources": [{"kind": "env", "names": "TOKEN"}],
        "present": {"env": {"T": "${token}"}},
    });
    let rows = rows()
        .into_iter()
        .chain(without_deps.into_iter().map(|(d, config)| row(d, config)))
        .chain([row("auth.credential", credential)]);
    let mut covered: BTreeSet<String> = FIXED_NAMES.iter().map(|d| (*d).to_owned()).collect();
    let mut moved = BTreeSet::new();
    for mut row in rows {
        let schema = bench.engine.driver_schema(row.driver).expect("registered");
        let config = row.config.as_object_mut().expect("a config is a map");
        if schema.fields.iter().any(|f| f.name == "out") {
            config.entry("out").or_insert(json!("o"));
        }
        if row.driver == "scratch" {
            // The variable is `SCRATCH_<NAME>` by default.
            config.insert("env".to_owned(), json!("C"));
        }
        let (def, _) = bench.keys_at("//p:use", &row, Box::new(dep)).await?;
        let (renamed, _) = bench.keys_at("//p:renamed", &row, Box::new(dep)).await?;
        if def != renamed {
            moved.insert(row.driver);
        }
        covered.insert(row.driver.to_owned());
    }
    let named: BTreeSet<&str> = NAMED_AFTER_THEMSELVES.iter().map(|(d, _)| *d).collect();
    assert_eq!(moved, named, "the def hashes that hold their target's name");
    let registered: BTreeSet<String> = bench.engine.driver_names().into_iter().collect();
    assert_eq!(covered, registered, "each driver has a target here");
    Ok(())
}

/// What a toolchain's probe says is in no key: the toolchain and the runner it
/// is of are.
#[tokio::test]
async fn no_key_holds_what_a_probe_says() -> anyhow::Result<()> {
    let probed: Vec<Row> = rows()
        .into_iter()
        .filter(|row| row.config.get("toolchain_probe").is_some())
        .collect();
    assert!(!probed.is_empty(), "no row reads a probe");
    let mut others = Fixed::new();
    for row in &probed {
        let naming: Naming = Box::new(dep);
        let Value::Map(config) = fill(&row.config, &naming) else {
            anyhow::bail!("a row's config is a map");
        };
        let Some(Value::String(read)) = config.get("toolchain_probe") else {
            anyhow::bail!("{}: a probe is a text", row.driver);
        };
        let addr = read.strip_prefix("${runtime_read:");
        let addr = addr.and_then(|a| a.strip_suffix('}')).expect("a reference");
        let target_spec = TargetSpec {
            addr: parse_addr(addr)?,
            driver: "textfile".to_owned(),
            config: [("text", "another GOROOT"), ("out", "f0.txt")]
                .map(|(k, v)| (k.to_owned(), Value::String(v.to_owned())))
                .into(),
            ..TargetSpec::default()
        };
        let target = FixedTarget {
            target_spec,
            meta: None,
        };
        others.insert(addr.to_owned(), target);
    }
    let bench = Bench::new()?;
    let other = Bench::over(|_, driver| Ok(driver), others, Vec::new())?;
    for row in &probed {
        let key = bench.keys(row, Box::new(dep)).await?;
        assert_eq!(key, other.keys(row, Box::new(dep)).await?, "{}", row.driver);
    }
    Ok(())
}

/// A cdylib cannot be linked here, so its source says whether it exports
/// drivers: all of them from its plugin's `managed_drivers`, or none.
#[test]
fn the_bench_registers_every_cdylib_with_drivers() -> anyhow::Result<()> {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut exporting = Vec::new();
    for entry in std::fs::read_dir(crates)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // The test cdylibs ship with nothing.
        let fixture = [
            "plugin-entrypoint-test-cdylib",
            "plugin-test-fixture-cdylib",
        ];
        if !name.ends_with("-cdylib") || fixture.contains(&name.as_str()) {
            continue;
        }
        let mut code = String::new();
        let mut dirs = vec![entry.path().join("src")];
        while let Some(dir) = dirs.pop() {
            for file in std::fs::read_dir(dir)? {
                let path = file?.path();
                match path.is_dir() {
                    true => dirs.push(path),
                    false => code += &std::fs::read_to_string(path)?,
                }
            }
        }
        // Each `driver` of a loop over that list.
        let of_the_list = code.matches(".driver(driver.into())").count();
        let all = code.matches(".driver(").count();
        assert!(
            all == of_the_list,
            "{name} exports a driver of its own: move it to its plugin's `managed_drivers`, which \
             `Bench::new` registers"
        );
        if code.contains("::managed_drivers(") {
            exporting.push(name);
        }
    }
    exporting.sort();
    assert_eq!(
        exporting, CDYLIBS,
        "the cdylibs that export drivers: register a new one's `managed_drivers` in `Bench::new`, \
         give each driver a row, and update CDYLIBS"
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

/// A schema does not say which options take deps, so each option is either
/// given one in a row or listed as taking none: a new option is in neither.
#[tokio::test]
async fn every_option_has_a_dep_in_a_row_or_takes_none() -> anyhow::Result<()> {
    let mut in_rows = BTreeSet::new();
    for row in rows() {
        in_rows.extend(row.dep_options().map(|o| format!("{}: {o}", row.driver)));
    }
    let mut listed = BTreeSet::new();
    for (drivers, options) in NOT_DEPS {
        for driver in *drivers {
            listed.extend(options.iter().map(|o| format!("{driver}: {o}")));
        }
    }

    let mut never: BTreeSet<&str> = NEVER_DEPS.iter().copied().collect();

    let engine = Bench::new()?.engine;
    let mut wrong = Vec::new();
    for driver in engine.driver_names() {
        let schema = engine.driver_schema(&driver).expect("a registered driver");
        for field in schema.fields {
            let name = field.name.as_str();
            let option = format!("{driver}: {name}");
            never.remove(name);
            let takes_none = listed.remove(&option) || NEVER_DEPS.contains(&name);
            match (in_rows.contains(&option), takes_none) {
                (false, false) => wrong.push(format!(
                    "{option}: if it takes a dep, give it one in a row of the driver; if not, add \
                     it to NOT_DEPS"
                )),
                (true, true) => wrong.push(format!(
                    "{option}: a row gives it a dep, so drop it from NOT_DEPS or NEVER_DEPS"
                )),
                _ => {}
            }
        }
    }
    wrong.extend(listed.iter().map(|option| {
        format!("{option}: the driver has no such option, so drop it from NOT_DEPS")
    }));
    wrong.extend(
        never.iter().map(|name| {
            format!("{name}: no driver has such an option, so drop it from NEVER_DEPS")
        }),
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}
