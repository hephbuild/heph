//! What each option of the plugins' drivers does to a target's def hash and
//! key, recorded in `recorded_hashes/options.json`.
//!
//! [`recorded_hashes`](super::recorded_hashes) records one or two targets of
//! each driver. A plugin that stops hashing one option, or hashes it in another
//! place, can leave all of those as they are. Here a [`Table`] takes one such
//! target and gives it each option of the driver's schema in turn, and says
//! what that moves:
//!
//! - `def`: the def hash, and with it the key;
//! - `key`: the key alone. The option names a dep, whose content is hashed by
//!   the engine and not by the driver, or an output, whose path the engine
//!   writes into the key itself;
//! - `nothing`: the option is documented as unhashed.
//!
//! The drivers are those of [`PLUGINS`], each asked linked in and behind the
//! plugin interface. All of it is asked of a real engine, so the tables stay as
//! they are when the interface the plugins are written against changes.
//!
//! A value is the same on every platform and in every checkout: nothing runs,
//! and every option a driver would fill in from the host is given. Rewrite with
//! `HEPH_RECORD_KEYS=1`, under the rule in `recorded_hashes`.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::driver_dep_address::{OWN_PROBE, Row, Seam, dep, row, rows};
use super::recorded_hashes::{Case, Keys, SEAMS, bench, compare_or_record, pinned, without_deps};
use anyhow::Context as _;
use serde_json::{Value as Json, json};
use std::collections::BTreeSet;

/// The plugins whose drivers have tables: every one a cdylib ships, and `nix`.
const PLUGINS: &[&str] = &["devenv", "gh", "go", "nix", "oci"];

/// The drivers of [`PLUGINS`] with no table, and why.
const NO_TABLE: &[(&str, &str)] = &[(
    "oci.builder_platform",
    "its def hash holds this machine's `DOCKER_HOST` and the like, by design",
)];

/// A target of one driver, and what each option moves when it is given.
struct Table {
    driver: &'static str,
    /// Which of the driver's recorded targets this starts from, from 1.
    target: usize,
    /// Options over that target's.
    with: Json,
    /// Option to value. A name goes on after a space where one option has two
    /// values, or a value that needs a second option: then the value is a map
    /// of both, under `+`.
    def: Json,
    key: Json,
    nothing: Json,
}

fn table(driver: &'static str, def: Json, key: Json, nothing: Json) -> Table {
    Table {
        driver,
        target: 1,
        with: json!({}),
        def,
        key,
        nothing,
    }
}

/// `config` with every entry of `more` over it.
fn over(config: &Json, more: &Json) -> anyhow::Result<Json> {
    let mut config = config.clone();
    let all = config.as_object_mut().context("a config is a map")?;
    all.extend(more.as_object().context("a config is a map")?.clone());
    Ok(config)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Moves {
    Def,
    Key,
    Nothing,
}

impl Table {
    /// The target the options are given to.
    fn base(&self) -> anyhow::Result<Json> {
        let rows = rows().into_iter().map(|row| (row.driver, row.config));
        let (_, mut config) = rows
            .chain(without_deps())
            .filter(|(driver, _)| *driver == self.driver)
            .nth(self.target - 1)
            .context("a recorded target of the driver")?;
        pinned(self.driver, &mut config);
        over(&config, &self.with)
    }

    /// Each option's name, the config that gives it, and what it moves.
    fn options(&self) -> anyhow::Result<Vec<(String, Json, Moves)>> {
        let base = self.base()?;
        let mut all = Vec::new();
        for (options, moves) in [
            (&self.def, Moves::Def),
            (&self.key, Moves::Key),
            (&self.nothing, Moves::Nothing),
        ] {
            for (name, value) in options.as_object().context("options are a map")? {
                let given = match value.get("+") {
                    Some(several) => several.clone(),
                    None => json!({ (option(name)): value }),
                };
                all.push((name.clone(), over(&base, &given)?, moves));
            }
        }
        Ok(all)
    }

    /// The name of the target in the recording.
    fn name(&self) -> String {
        format!("{} {}", self.driver, self.target)
    }
}

/// The option a name in a table is of.
fn option(name: &str) -> &str {
    name.split(' ').next().unwrap_or(name)
}

/// The options that say how a target is run or kept, in every driver.
fn unhashed(more: Json) -> anyhow::Result<Json> {
    over(&json!({"resources": {"cpu": 2}}), &more)
}

fn go() -> anyhow::Result<Vec<Table>> {
    // The tables' own deps: `$90` and up, which no recorded target has.
    let probed = |option: &str| json!({"+": {option: "$90", "toolchain_probe": OWN_PROBE}});
    let deps = |group: &str| json!({group: ["$90"]});
    // Those of `go.link`'s target, with the main package's archive in the group
    // `main` and `fmt`'s from the dep `fmt`.
    let link_deps = |main: &str, fmt: &str| {
        json!({
            main: ["$0"], "lib_fmt": [fmt], "lib_example_com_b": ["$2"], "link_deps": ["$3"],
        })
    };
    // `out` of `go.golist`, `go.testmain`, `go.lint`, `go.lint_facts` and
    // `go.lint_fix` is under `key`: those drivers do not hash it, and the
    // engine writes the declared outputs into every key.
    let cpu = || unhashed(json!({}));
    Ok(vec![
        table(
            "go.golist",
            json!({
                "import_path": "example.com/b", "goos": "darwin", "goarch": "arm64",
                "go_version": "1.26.5", "build_tags": ["a"], "goexperiment": ["a"],
                "race": true, "with_test": true, "firstparty": false,
                "thirdparty_download_addr": "//d:dep90", "toolchain_probe": probed("go_version"),
            }),
            json!({"deps": deps("srcfiles"), "runner": "$90", "out": {"": ["other.json"]}}),
            unhashed(json!({"go_module": "m", "go_variant": "v"}))?,
        ),
        table(
            "go.compile",
            json!({
                "p_flag": "main", "out_file": "b.a", "goos": "darwin", "goarch": "arm64",
                "go_version": "1.26.5", "toolchain_probe": probed("go_version"),
                "goexperiment": ["a"], "gcflags": ["-N"], "module_go_version": "1.21.3",
                "buildmode": "pie", "race": true, "import_paths": ["example.com/c"],
                "s_files": ["a.s"], "embed_variant": ["embed"],
                "out": {"a": ["a.a"], "export": ["a.x"]},
            }),
            json!({
                "deps": {"": ["$0", "$90"], "embed_src": ["$2"], "golist": ["$3"], "lib": ["$4"]},
                "runner": "$90",
            }),
            unhashed(json!({"go_module": "m", "go_variant": "v"}))?,
        ),
        Table {
            with: json!({"module_go_version": "1.21.3"}),
            ..table(
                "go.compile",
                json!({"module_go_version": "1.22.3"}),
                json!({}),
                json!({"module_go_version (a patch release)": "1.21.5"}),
            )
        },
        table(
            "go.link",
            json!({
                "goos": "darwin", "goarch": "arm64", "go_version": "1.26.5",
                "toolchain_probe": probed("go_version"), "goexperiment": ["a"],
                "buildmode": "pie", "race": true, "test_binary": true, "flags": ["-s"],
                "main_import_path": {"+": {
                    "main_import_path": "example.com/c",
                    "deps": link_deps("lib_example_com_c", "$1"),
                }},
                "import_paths": ["fmt"], "out": {"bin": ["b"]},
            }),
            json!({"deps": link_deps("lib_example_com_a", "$90"), "runner": "$90"}),
            cpu()?,
        ),
        table(
            "go.download",
            json!({
                "module": "example.com/c", "version": "v1.0.1", "go_version": "1.26.5",
                "toolchain_probe": probed("go_version"),
            }),
            json!({"deps": deps("modfiles"), "runner": "$90"}),
            cpu()?,
        ),
        table(
            "go.testmain",
            json!({"mode": "xtest"}),
            json!({"deps": deps("golist"), "out": {"": ["other.go"]}}),
            cpu()?,
        ),
        table(
            "go.lint",
            json!({
                "import_path": "example.com/b", "module_path": "example.com/b",
                "goos": "darwin", "goarch": "arm64", "go_version": "1.26.5", "gotool": "1.26.5",
                "toolchain_probe": probed("gotool"), "module_go_version": "1.21.3",
                "run_go": "go1.22", "build_tags": ["a"], "goexperiment": ["a"],
                "cgo_enabled": true, "module_dir": "m", "variant": "test",
                "import_paths": ["io"], "std_facts_imports": ["fmt"],
            }),
            json!({
                "deps": {"": ["$90"], "go_mod": ["$5"]}, "runner": "$90",
                "out": {"": ["other.json"]},
            }),
            cpu()?,
        ),
        table(
            "go.lint_facts",
            json!({
                "import_path": "example.com/c", "module_path": "example.com/c",
                "goos": "darwin", "goarch": "arm64", "lang_version": "1.21", "run_go": "go1.22",
                "build_tags": ["a"], "goexperiment": ["a"], "cgo_enabled": true,
                "import_paths": ["io"], "std_facts_imports": ["io"],
            }),
            json!({"deps": deps(""), "runner": "$90", "out": {"facts": ["other.facts"]}}),
            cpu()?,
        ),
        table(
            "go.lint_std_facts",
            json!({
                "goos": "darwin", "goarch": "arm64", "go_version": "1.26.5",
                "toolchain_probe": probed("go_version"), "goexperiment": ["a"],
            }),
            json!({"deps": deps("govet_tool"), "runner": "$90"}),
            cpu()?,
        ),
        table(
            "go.lint_gate",
            json!({"report_builds": ["v=a", "v=c"]}),
            json!({"deps": {"report": ["$90", "$1"]}}),
            cpu()?,
        ),
        table(
            "go.lint_fix",
            json!({"report_builds": ["v=a", "v=c"]}),
            json!({"deps": {"report": ["$90", "$1"]}, "out": {"": ["b.go"]}}),
            cpu()?,
        ),
        table(
            "go.lint_inspect",
            json!({
                "report_builds": ["v=a", "v=c"], "module_path": "example.com/b",
                "run_go": "go1.23",
            }),
            json!({
                "deps": {"report": ["$0", "$1"], "govet_tool": ["$90"], "config": ["$3"]},
                "runner": "$90",
            }),
            cpu()?,
        ),
        table(
            "go.format",
            json!({"module_path": "example.com/a", "run_go": "go1.22"}),
            json!({"deps": {"": ["$90"], "govet_tool": ["$2"]}, "runner": "$90"}),
            cpu()?,
        ),
        table(
            "go.format_check",
            json!({"module_path": "example.com/a", "run_go": "go1.22"}),
            json!({"deps": {"": ["$90"], "govet_tool": ["$2"]}, "runner": "$90"}),
            cpu()?,
        ),
        table(
            "go.toolchain",
            json!({
                "version": "1.26.5", "goos": "darwin", "goarch": "arm64",
                "sha256": "f".repeat(64), "support_files": ["go/VERSION"],
                "out": {"go": ["go/bin/go"], "gofmt": ["go/bin/gofmt"], "a": ["a"], "z": ["z"]},
            }),
            json!({}),
            cpu()?,
        ),
        table(
            "go.host_toolchain",
            json!({"goos": "darwin", "goarch": "arm64"}),
            json!({"runner": "$90"}),
            cpu()?,
        ),
        table(
            "go.toolchain_probe",
            json!({}),
            json!({"tool": "$90", "runner": "$90"}),
            cpu()?,
        ),
    ])
}

fn oci() -> anyhow::Result<Vec<Table>> {
    let registry = || {
        json!({
            "credentials": ["//p:credential"],"ambient_credentials": true, "resources": {"cpu": 2},
        })
    };
    let uncached = || unhashed(json!({"cache": false}));
    Ok(vec![
        table(
            "oci.pull",
            json!({
                "ref": "r.example/a:c", "layout": true, "platforms": ["linux/arm64"],
                "all_platforms": {"+": {"platforms": [], "all_platforms": true}},
                "out": "b.tar", "insecure": true,
            }),
            json!({}),
            over(&registry(), &json!({"cache": false}))?,
        ),
        table(
            "oci.exists",
            json!({"ref": "r.example/a:c", "insecure": true}),
            json!({}),
            registry(),
        ),
        table(
            "oci.tag",
            json!({"ref": "r.example/a:c", "tags": ["d"], "insecure": true}),
            json!({}),
            registry(),
        ),
        table(
            "oci.push",
            json!({"ref": "r.example/a:c", "insecure": true}),
            json!({"image": "$90"}),
            registry(),
        ),
        table(
            "oci.load",
            json!({"tag": "a:c", "platform": "linux/arm64"}),
            json!({"image": "$90"}),
            unhashed(json!({}))?,
        ),
        table(
            "oci.runner",
            json!({"image (a reference)": "r.example/a:b", "run_args": ["--network=none"]}),
            json!({"image": "$90"}),
            unhashed(json!({}))?,
        ),
        table(
            "oci.layer",
            json!({
                "prefix": "/usr", "strip": "d", "mode": "0600", "compress": false,
                "srcs (one more)": ["$0", "$1", "$90"], "tar": {"+": {"tar": "$0", "srcs": [], "prefix": null}},
            }),
            json!({"srcs": ["$0", "$90"]}),
            uncached()?,
        ),
        table(
            "oci.image",
            json!({
                "base (none)": null, "layers (one more)": ["$1", "$2", "$90"],
                "layers_by_platform (one more)":
                    {"linux/amd64": ["$3", "$90"], "linux/arm64": ["$4"]},
                "platforms": ["linux/arm64", "linux/amd64"], "entrypoint": ["e"], "cmd": ["c"],
                "env": {"a": "1", "b": "2", "c": "3"}, "user": "1", "workdir": "/w",
                "labels": {"a": "1", "b": "2", "c": "3"}, "exposed_ports": ["80/tcp"],
                "format": {"+": {
                    "format": "docker", "platforms": ["linux/amd64"],
                    "layers_by_platform": {"linux/amd64": ["$3"]},
                }},
                "layout": true, "out": "b.tar",
            }),
            json!({
                "base": "$90", "layers": ["$1", "$90"],
                "layers_by_platform": {"linux/amd64": ["$90"], "linux/arm64": ["$4"]},
            }),
            uncached()?,
        ),
        table(
            "oci.index",
            json!({"images (one more)": ["$0", "$1", "$90"], "layout": true, "out": "b.tar"}),
            json!({"images": ["$0", "$90"]}),
            unhashed(json!({"cache": false, "format": "oci"}))?,
        ),
        table(
            "oci.docker_build",
            json!({
                "dockerfile (a path)": "Dockerfile",
                "context (another group)": {"one": ["$1", "$2"], "three": ["$3"]},
                "context_by_platform (another group)": {
                    "linux/amd64": {"exe": ["$4"]}, "linux/arm64": {"exe": ["$5"]},
                },
                "bases (another name)": {"build": "$6", "ran": "$7"},
                "build_args": {"a": "1", "b": "2", "c": "3"}, "stage": "s", "out": "b.tar",
                "platforms": ["linux/arm64", "linux/amd64"], "builder": "b",
                "secrets": ["id=a,env=A"], "ssh": ["default"],
                "format": {"+": {
                    "format": "docker", "platforms": ["linux/amd64"],
                    "context_by_platform": {"linux/amd64": {"bin": ["$4"]}},
                }},
            }),
            json!({
                "dockerfile": "$90",
                "context": {"one": ["$1", "$90"], "two": ["$3"]},
                "context_by_platform": {
                    "linux/amd64": {"bin": ["$90"]}, "linux/arm64": {"bin": ["$5"]},
                },
                "bases": {"build": "$6", "run": "$90"},
            }),
            unhashed(json!({
                "cache": false, "cache_from": ["type=registry,ref=r.example/c"],
                "cache_to": ["type=inline"],
            }))?,
        ),
    ])
}

fn tables() -> anyhow::Result<Vec<Table>> {
    let mut tables = go()?;
    tables.extend(oci()?);
    tables.extend([
        table(
            "gh.asset_url",
            json!({"asset": "b", "api": "https://ghe.example/api/v3"}),
            json!({"src": "$90"}),
            unhashed(json!({}))?,
        ),
        table(
            "devenv.runner",
            json!({
                "mode": "session", "root": "sub", "profile": "ci",
                // Cargo sets it for a test: a variable that is the same everywhere.
                "pass_env": ["CARGO_PKG_NAME"],
                "launch_pass_env": ["AT_LAUNCH"], "runtime_pass_env": ["AT_RUN"],
            }),
            json!({"deps": ["$0", "$90"]}),
            unhashed(json!({}))?,
        ),
        table(
            "nix",
            json!({
                "nixpkgs": "github:NixOS/nixpkgs/89abcdef0123456789abcdef0123456789abcdef",
                "packages": ["yq"], "programs": ["yq"], "system": "aarch64-darwin",
                "allow_import_from_derivation": false,
            }),
            json!({}),
            unhashed(json!({"cache": {"key_on": "inputs"}}))?,
        ),
    ]);
    Ok(tables)
}

/// The recorded facts of every target, and what does not move as its table
/// says, one line each.
async fn keys(seam: Seam) -> anyhow::Result<(Keys, Vec<String>)> {
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    // What the option `credentials` names: `//p:credential`.
    let credential = Case::new(
        "credential",
        "auth.credential",
        &json!({
            "sources": [{"kind": "env", "names": ["HEPH_RECORDED_UNSET"]}],
            "present": {"env": {"A": "a"}},
        }),
    )?;
    let bench = bench(seam, &[credential], dir.path())?;
    let ask = async |driver, config| -> anyhow::Result<(String, String)> {
        let row: Row = row(driver, config);
        let (def, key) = bench.keys(&row, Box::new(dep)).await?;
        Ok((hex::encode(def), key))
    };
    let mut found = Keys::new();
    let mut wrong = Vec::new();
    for table in tables()? {
        let name = table.name();
        let mut record = |name: String, (def, key): &(String, String)| {
            let facts = [("def", def), ("input", key)].map(|(k, v)| (k.to_owned(), v.clone()));
            found.insert(name, facts.into());
        };
        let base = match ask(table.driver, table.base()?).await {
            Ok(base) => base,
            Err(e) => {
                wrong.push(format!("{name}: {e:#}"));
                continue;
            }
        };
        if table.with == json!({}) {
            record(name.clone(), &base);
        } else {
            record(format!("{name}, with {}", table.with), &base);
        }
        for (option, config, expected) in table.options()? {
            let now = match ask(table.driver, config).await {
                Ok(now) => now,
                Err(e) => {
                    wrong.push(format!("{name}: {option}: {e:#}"));
                    continue;
                }
            };
            let moves = match (now.0 != base.0, now.1 != base.1) {
                (false, false) => Moves::Nothing,
                (false, true) => Moves::Key,
                (true, true) => Moves::Def,
                (true, false) => anyhow::bail!("{name}: {option}: the key leaves out the def hash"),
            };
            if moves != expected {
                wrong.push(format!(
                    "{name}: {option}: moves {moves:?}, not {expected:?}"
                ));
            }
            // What moves nothing has the values of the base.
            if expected != Moves::Nothing {
                record(format!("{name}: {option}"), &now);
            }
        }
    }
    Ok((found, wrong))
}

/// Each option moves what its table says, and to the recorded value.
#[tokio::test]
async fn each_option_moves_what_it_should() -> anyhow::Result<()> {
    let mut found = Vec::new();
    for (seam, wrap) in SEAMS {
        let (keys, wrong) = keys(wrap).await.context(seam)?;
        assert!(wrong.is_empty(), "{seam}:\n{}", wrong.join("\n"));
        found.push((seam, keys));
    }
    compare_or_record("options.json", found)
}

/// Every driver of the plugins has a table, and every option of its schema is
/// in one.
#[tokio::test]
async fn every_option_of_every_driver_is_in_a_table() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let engine = bench(SEAMS[0].1, &[], dir.path())?.engine;
    let mut listed = BTreeSet::new();
    for table in tables()? {
        for (name, _, _) in table.options()? {
            listed.insert(format!("{}: {}", table.driver, option(&name)));
        }
    }
    let mut all = BTreeSet::new();
    for driver in engine.driver_names() {
        let plugin = driver.split('.').next().unwrap_or(&driver);
        if !PLUGINS.contains(&plugin) || NO_TABLE.iter().any(|(d, _)| *d == driver) {
            continue;
        }
        let schema = engine
            .driver_schema(&driver)
            .context("a registered driver")?;
        all.extend(
            schema
                .fields
                .iter()
                .map(|f| format!("{driver}: {}", f.name)),
        );
    }
    assert_eq!(listed, all, "the options in a table, and all of them");
    Ok(())
}
