//! What plugin-go attaches to a package's test files.
//!
//! - The cached `test` / `xtest` get a `doc` and the files.
//! - Each test binary gets four uncached entrypoint families, one per use case.
//!   An editor offers them on a test function, a test file or a benchmark.
//!
//! The families take their driver, deps and env from the same
//! [`TestRunBase`] as the cached runner of their binary. So what an editor runs
//! differs from what CI runs in two ways only: an entrypoint runs in the
//! caller's environment, and it is uncached. Its doc says so.
//!
//! The provider opens no source file here. The test name arrives in the
//! address (`@test=…`) and the files come from `go list`. The meta holds the
//! pattern that finds test functions, and heph runs it.

use crate::plugingo::delve::{self, DebugHost};
use crate::plugingo::listed;
use crate::plugingo::target_test::{TEST_BINARY, TestRunBase, Word};
use anyhow::Context;
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::{AttachDecl, EndpointDecl, MetaDecl, TargetMeta, TargetSpec};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// The Go test functions `-test.run` can select: `Test*` and `Fuzz*` taking a
/// `*testing.T` / `*testing.F`, the name captured. `TestMain(m *testing.M)`
/// does not match. Benchmarks do not match either, because `-test.run` does not
/// run them: they have [`GO_BENCH_PATTERN`] and their own family.
///
/// This approximates `gen_testmain`'s scanner. If the pattern finds a name that
/// the scanner does not, the generated testmain fails the run: a filter that
/// matches no test must not pass.
pub(crate) const GO_TEST_PATTERN: &str =
    r"^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.[TF]\)";

/// The Go benchmarks `-test.bench` selects: `Benchmark*` taking a
/// `*testing.B`, the name captured. The bench families use this pattern. If it
/// finds a name that the scanner does not, the testmain fails the run too.
pub(crate) const GO_BENCH_PATTERN: &str =
    r"^func (Benchmark(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.B\)";

/// The one param of the test families: the test name, or an alternation of
/// them.
pub(crate) const TEST_PARAM: &str = "test";

/// The one param of the bench families: the benchmark's name.
pub(crate) const BENCH_PARAM: &str = "bench";

/// The address args every Go run target is listed with: its variant, and the
/// package that declares it (`VariantRef::to_args`).
const LISTED_ARGS: &[&str] = &["v", "vp"];

/// The family names, in the order `list` pushes them.
pub(crate) const FAMILY_NAMES: &[&str] = &[
    "test_run",
    "test_file",
    "test_debug",
    "bench_run",
    "xtest_run",
    "xtest_file",
    "xtest_debug",
    "xbench_run",
];

/// The endpoint the debug families declare, where delve listens.
const DEBUG_ENDPOINT: &str = "debug";

/// The port a CLI user gets. An editor picks a free one and passes
/// `--endpoint debug=P`.
const DEFAULT_DEBUG_PORT: i64 = 2345;

/// The debug endpoint's protocol. The editor decides how to attach to it. heph
/// passes the name on and gives it no meaning.
const DEBUG_PROTOCOL: &str = "delve";

/// Which of a package's two test binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TestBinary {
    /// The package's own tests, `TestGoFiles`: `build_test`, run by `test`.
    Internal,
    /// The external test package, `XTestGoFiles`: `build_xtest`, run by
    /// `xtest`.
    External,
}

impl TestBinary {
    /// The cached runner of this binary: what CI runs.
    pub(crate) fn runner_name(self) -> &'static str {
        match self {
            Self::Internal => "test",
            Self::External => "xtest",
        }
    }

    /// The target that links this binary.
    pub(crate) fn build_name(self) -> &'static str {
        match self {
            Self::Internal => "build_test",
            Self::External => "build_xtest",
        }
    }
}

/// What an editor runs from a test file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UseCase {
    /// One test function: `{symbol}`.
    Run,
    /// Every test function in the file: `{symbols}`, as `a|b|c`.
    File,
    /// One test function under a headless delve: `{symbol}`, and the `debug`
    /// endpoint.
    Debug,
    /// One benchmark: `{symbol}` of the benchmark pattern. `-test.run`
    /// does not run benchmarks, so this is its own family.
    Bench,
}

impl UseCase {
    /// The one param the family declares: what its attach entry binds.
    pub(crate) fn param(self) -> &'static str {
        match self {
            Self::Run | Self::File | Self::Debug => TEST_PARAM,
            Self::Bench => BENCH_PARAM,
        }
    }

    /// The params the family declares, so the only args its address takes
    /// besides the listed ones.
    pub(crate) fn params(self) -> &'static [&'static str] {
        match self {
            Self::Run | Self::File | Self::Debug => &[TEST_PARAM],
            Self::Bench => &[BENCH_PARAM],
        }
    }

    /// The line pattern of the family's attach entry: the functions its
    /// param names.
    pub(crate) fn pattern(self) -> &'static str {
        match self {
            Self::Run | Self::File | Self::Debug => GO_TEST_PATTERN,
            Self::Bench => GO_BENCH_PATTERN,
        }
    }
}

/// The binary and use case of a family name, or `None` for any other name.
/// [`family_name`] is its inverse.
pub(crate) fn family(name: &str) -> Option<(TestBinary, UseCase)> {
    Some(match name {
        "test_run" => (TestBinary::Internal, UseCase::Run),
        "test_file" => (TestBinary::Internal, UseCase::File),
        "test_debug" => (TestBinary::Internal, UseCase::Debug),
        "bench_run" => (TestBinary::Internal, UseCase::Bench),
        "xtest_run" => (TestBinary::External, UseCase::Run),
        "xtest_file" => (TestBinary::External, UseCase::File),
        "xtest_debug" => (TestBinary::External, UseCase::Debug),
        "xbench_run" => (TestBinary::External, UseCase::Bench),
        _ => return None,
    })
}

/// The name of the family of `binary` and `use_case`.
pub(crate) fn family_name(binary: TestBinary, use_case: UseCase) -> &'static str {
    match (binary, use_case) {
        (TestBinary::Internal, UseCase::Run) => "test_run",
        (TestBinary::Internal, UseCase::File) => "test_file",
        (TestBinary::Internal, UseCase::Debug) => "test_debug",
        (TestBinary::Internal, UseCase::Bench) => "bench_run",
        (TestBinary::External, UseCase::Run) => "xtest_run",
        (TestBinary::External, UseCase::File) => "xtest_file",
        (TestBinary::External, UseCase::Debug) => "xtest_debug",
        (TestBinary::External, UseCase::Bench) => "xbench_run",
    }
}

/// The `-test.run` value of the test families: the tests `${param:test}`
/// names, anchored, so the `{symbols}` alternation `a|b` works unchanged.
const TEST_FILTER: &str = "^(?:${param:test})$";

/// Under bash, the environment variable that holds the filter
/// ([`Word::Param`]).
pub(crate) const TEST_FILTER_VAR: &str = "HEPH_GO_TEST_RUN";

/// The `-test.bench` value of the bench families: the benchmark
/// `${param:bench}` names, anchored.
const BENCH_FILTER: &str = "^(?:${param:bench})$";

/// Under bash, the environment variable that holds [`BENCH_FILTER`].
pub(crate) const BENCH_FILTER_VAR: &str = "HEPH_GO_TEST_BENCH";

/// delve's listen flag: the `debug` endpoint, loopback on the client's port.
const DLV_LISTEN: &str = "--listen=${endpoint:debug}";

/// Under bash, the environment variable that holds [`DLV_LISTEN`].
pub(crate) const DLV_LISTEN_VAR: &str = "HEPH_GO_DLV_LISTEN";

/// The entrypoint over `base`'s binary. It runs the tests that `${param:test}`
/// names, under delve for [`UseCase::Debug`]. For [`UseCase::Bench`] it runs the
/// benchmark that `${param:bench}` names and no test.
///
/// `run` and `env` are deferrable, so the engine substitutes the params. The
/// provider never quotes a value for a shell. Under exec each param word is one
/// argv element, and under bash it is read from the environment
/// ([`Word::Param`]).
///
/// The debug run is `dlv exec --headless … --listen=${endpoint:debug}
/// ./test_binary -- -test.run <filter>`. The caller's args come after the
/// filter, so they reach the test binary.
///
/// `dlv` is the target that the go plugin's `dlv` option names, run as a
/// `${src:…}` path. That reference declares the edge inline. So delve is built
/// when a debug family runs, never by `:test`, a listing or a query
/// (`docs/DEFERRED_VALUES.md`). With the option unset the family still resolves,
/// with the same driver and labels. Its run then only prints
/// [`delve::UNSET_MESSAGE`] and exits 1, and it has no deps, so nothing is built
/// first (see [`delve`]).
///
/// On macOS delve debugs through Xcode's `debugserver`, a host tool that heph
/// does not pin. So on a [`DebugHost::MacOs`] delve starts under its
/// [`DebugHost::launcher`], which finds `debugserver` when the entrypoint runs.
/// Nothing of it reaches a hash, because the entrypoint is uncached.
pub(crate) fn entrypoint_spec(
    addr: Addr,
    base: &TestRunBase<'_>,
    use_case: UseCase,
    host: DebugHost,
    dlv: Option<&str>,
) -> TargetSpec {
    let filter = Word::Param {
        var: TEST_FILTER_VAR,
        text: TEST_FILTER,
    };
    let dlv_path = match (use_case, dlv) {
        (UseCase::Debug, None) => return dlv_unset_spec(addr, base),
        (_, Some(dlv)) => format!("${{src:{dlv}}}"),
        (_, None) => String::new(),
    };
    let words: Vec<Word<'_>> = match use_case {
        UseCase::Run | UseCase::File => {
            vec![Word::Fixed(TEST_BINARY), Word::Fixed("-test.run"), filter]
        }
        // `-test.run ^$` runs no test, so only the benchmark runs. The
        // generated testmain fails a run whose filter matches nothing. With
        // `^$` it checks `-test.bench` against the benchmarks instead of
        // `-test.run` against the tests, so a benchmark that does not exist
        // fails the run.
        UseCase::Bench => vec![
            Word::Fixed(TEST_BINARY),
            Word::Fixed("-test.run"),
            Word::Fixed("^$"),
            Word::Fixed("-test.bench"),
            Word::Param {
                var: BENCH_FILTER_VAR,
                text: BENCH_FILTER,
            },
            Word::Fixed("-test.benchmem"),
        ],
        UseCase::Debug => host
            .launcher()
            .iter()
            .copied()
            .map(Word::Fixed)
            .chain([
                Word::Fixed(&dlv_path),
                Word::Fixed("exec"),
                Word::Fixed("--headless"),
                Word::Fixed("--api-version=2"),
                Word::Fixed("--accept-multiclient"),
                Word::Param {
                    var: DLV_LISTEN_VAR,
                    text: DLV_LISTEN,
                },
                Word::Fixed(TEST_BINARY),
                Word::Fixed("--"),
                Word::Fixed("-test.run"),
                filter,
            ])
            .collect(),
    };
    let (run, command_env) = base.command(&words, true);
    let mut config: HashMap<String, Value> = HashMap::from([
        ("entrypoint".to_string(), Value::Bool(true)),
        ("args".to_string(), Value::Bool(true)),
        ("workdir".to_string(), Value::String("sandbox".to_string())),
        ("run".to_string(), run),
        ("deps".to_string(), base.deps()),
    ]);
    base.insert_entrypoint_env(&mut config, command_env);
    TargetSpec {
        addr,
        driver: base.driver().to_string(),
        config,
        labels: listed::owned(listed::TEST_ENTRYPOINT),
        ..Default::default()
    }
}

/// The debug family with the `dlv` option unset. It is listed and resolves like
/// any other, with the driver and labels that `list` reports, but its run prints
/// [`delve::UNSET_MESSAGE`] to stderr and exits 1. It has no deps, so the run
/// builds nothing before it fails. The message is in the environment, so
/// neither driver needs to quote it.
fn dlv_unset_spec(addr: Addr, base: &TestRunBase<'_>) -> TargetSpec {
    let driver = base.driver();
    let run = if driver == listed::DRIVER_EXEC {
        Value::List(
            ["/bin/sh", "-c", delve::UNSET_SCRIPT]
                .into_iter()
                .map(|w| Value::String(w.to_string()))
                .collect(),
        )
    } else {
        Value::List(vec![Value::String(delve::UNSET_SCRIPT.to_string())])
    };
    let config: HashMap<String, Value> = HashMap::from([
        ("entrypoint".to_string(), Value::Bool(true)),
        ("args".to_string(), Value::Bool(true)),
        ("workdir".to_string(), Value::String("sandbox".to_string())),
        ("run".to_string(), run),
        (
            "env".to_string(),
            Value::Map(HashMap::from([(
                delve::UNSET_MESSAGE_VAR.to_string(),
                Value::String(delve::UNSET_MESSAGE.to_string()),
            )])),
        ),
    ]);
    TargetSpec {
        addr,
        driver: driver.to_string(),
        config,
        labels: listed::owned(listed::TEST_ENTRYPOINT),
        ..Default::default()
    }
}

/// The `doc` and file list the cached `test` / `xtest` carry: `files` as one
/// plain entry, so a test file gets the `▶ Test package` lens.
pub(crate) fn runner_meta(
    binary: TestBinary,
    pkg: &str,
    files: &[String],
) -> anyhow::Result<Option<Arc<TargetMeta>>> {
    let scope = match binary {
        TestBinary::Internal => format!("Every test in //{pkg}"),
        TestBinary::External => format!("Every test in //{pkg}'s external test package"),
    };
    let doc = format!(
        "Test package\n\n{scope}, cached. This is what CI runs; a click re-runs it with \
         --force so you always see a real run."
    );
    let attach = attach_entry(files, None)
        .into_iter()
        .collect::<Vec<AttachDecl>>();
    checked(
        MetaDecl {
            doc: Some(doc),
            params: Vec::new(),
            attach,
            endpoints: Vec::new(),
            listed_args: listed_args(),
        },
        pkg,
        binary.runner_name(),
    )
}

/// The meta of a family: its doc, its one required param (`test`, or `bench`
/// for a bench family), and the pattern entry over `files` that binds it.
///
/// A debug family declares the `debug` endpoint only when `dlv_set` (the go
/// plugin's `dlv` option names a delve). Without delve nothing listens, so an
/// endpoint would send a client to a dead port. The family is still offered, as
/// a plain run that fails and says how to set the option.
pub(crate) fn entrypoint_meta(
    binary: TestBinary,
    use_case: UseCase,
    pkg: &str,
    files: &[String],
    dlv_set: bool,
) -> anyhow::Result<Option<Arc<TargetMeta>>> {
    let ci = binary.runner_name();
    let params = vec![(use_case.param().to_string(), None)];
    let mut endpoints = Vec::new();
    let (doc, bind) = match use_case {
        UseCase::Run => (
            format!(
                "Run test\n\nOne test function of //{pkg}, uncached, in your terminal.\n\
                 Extra flags go after `--`: `-- -test.v -test.count=3`.\n\
                 Runs in your environment, uncached; CI runs `:{ci}`."
            ),
            "{symbol}",
        ),
        UseCase::File => (
            format!(
                "Run this file's tests\n\nEvery test function declared in the file, uncached, \
                 in your terminal.\nRuns in your environment, uncached; CI runs `:{ci}`."
            ),
            "{symbols}",
        ),
        UseCase::Debug => {
            if dlv_set {
                endpoints.push(EndpointDecl {
                    name: DEBUG_ENDPOINT.to_string(),
                    protocol: DEBUG_PROTOCOL.to_string(),
                    port: DEFAULT_DEBUG_PORT,
                    program: None,
                });
            }
            (
                format!(
                    "Debug test\n\nRuns one test of //{pkg} under delve, headless, listening on \
                     127.0.0.1:<port>\n({DEFAULT_DEBUG_PORT} by default; `--endpoint debug=P` \
                     picks another). Attach with your editor or \
                     `dlv connect 127.0.0.1:<port>`.\n\
                     delve is the target the go plugin's `dlv` option names; unset, \
                     running this fails saying how to set it.\n\
                     On macOS delve uses Xcode's debugserver: `xcode-select --install`.\n\
                     Runs in your environment, uncached; CI runs `:{ci}`."
                ),
                "{symbol}",
            )
        }
        // `:test` runs no benchmark, so there is no CI run to name.
        UseCase::Bench => (
            format!(
                "Run benchmark\n\nOne benchmark of //{pkg}, uncached, in your terminal.\n\
                 Extra flags go after `--`: `-- -test.benchtime=5s -test.count=10`.\n\
                 Runs in your environment, uncached."
            ),
            "{symbol}",
        ),
    };
    let attach = attach_entry(files, Some((use_case, bind)))
        .into_iter()
        .collect();
    checked(
        MetaDecl {
            doc: Some(doc),
            params,
            attach,
            endpoints,
            listed_args: listed_args(),
        },
        pkg,
        family_name(binary, use_case),
    )
}

/// One entry over the `files` that an attach entry accepts as a single file
/// name. With `bind`, the use case's pattern binds its param to the template.
///
/// The check refuses some names (`:` is reserved by the `wax` glob crate) and
/// reads others as a glob (`[`). Those are left out, so they do not fail the
/// target. `None` when no file is left, because an entry needs one.
fn attach_entry(files: &[String], bind: Option<(UseCase, &str)>) -> Option<AttachDecl> {
    let files: Vec<String> = files
        .iter()
        .filter_map(|f| hattach::AttachGlob::new(f).ok())
        .filter(hattach::AttachGlob::is_literal)
        .map(|g| g.as_str().to_owned())
        .collect();
    if files.is_empty() {
        return None;
    }
    Some(match bind {
        None => AttachDecl {
            files,
            ..AttachDecl::default()
        },
        Some((use_case, template)) => AttachDecl {
            files,
            line: None,
            pattern: Some(use_case.pattern().to_string()),
            bind: BTreeMap::from([(use_case.param().to_string(), template.to_string())]),
        },
    })
}

fn listed_args() -> Vec<String> {
    LISTED_ARGS.iter().map(|a| (*a).to_string()).collect()
}

/// The meta of `test_gen`: `description` alone. It is attached to no file.
pub(crate) fn test_gen_meta(
    description: String,
    pkg: &str,
) -> anyhow::Result<Option<Arc<TargetMeta>>> {
    checked(
        MetaDecl {
            doc: Some(description),
            params: Vec::new(),
            attach: Vec::new(),
            endpoints: Vec::new(),
            listed_args: listed_args(),
        },
        pkg,
        crate::plugingo::test_gen::TEST_GEN,
    )
}

/// Runs `decl` through [`TargetMeta::check`], the one check for the meta of
/// every provider.
fn checked(decl: MetaDecl, pkg: &str, name: &str) -> anyhow::Result<Option<Arc<TargetMeta>>> {
    let checked = TargetMeta::check(&decl)
        .with_context(|| format!("go provider: the meta of //{pkg}:{name}"))?;
    Ok(checked.meta.map(Arc::new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugingo::target_test::{TestEnv, test_spec_from};
    use hplugin::provider::EntryKind;

    fn addr(name: &str, args: &[(&str, &str)]) -> Addr {
        Addr::new(
            hmodel::htpkg::PkgBuf::from("go/payments"),
            name.to_string(),
            args.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        )
    }

    fn files() -> Vec<String> {
        vec!["charge_test.go".to_string(), "refund_test.go".to_string()]
    }

    fn env_with_every_knob() -> TestEnv {
        TestEnv {
            env: BTreeMap::from([
                ("A".to_string(), "env".to_string()),
                ("B".to_string(), "env".to_string()),
            ]),
            runtime_env: BTreeMap::from([
                ("B".to_string(), "runtime".to_string()),
                ("C".to_string(), "runtime".to_string()),
            ]),
            pass_env: vec!["HOME".to_string()],
            runtime_pass_env: vec!["PATH".to_string()],
            pre_run: Vec::new(),
            runner: None,
            resources: Some(Value::Map(HashMap::from([(
                "cpu".to_string(),
                Value::Int(2),
            )]))),
        }
    }

    fn str_map(pairs: &[(&str, &str)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
                .collect(),
        )
    }

    /// The entrypoint runs the same binary with the same data deps as `:test`,
    /// in the caller's environment. Its env is `env`, overridden by
    /// `runtime_env`. The spec holds no field that exec refuses on an
    /// entrypoint.
    #[test]
    fn entrypoint_matches_test_but_its_environment() {
        let query = addr("_data", &[]);
        let test_env = env_with_every_knob();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let cached = test_spec_from(addr("test", &[("v", "host")]), &base, false);
        let spec = entrypoint_spec(
            addr("test_run", &[("v", "host")]),
            &base,
            UseCase::Run,
            DebugHost::Linux,
            None,
        );

        assert_eq!(spec.driver, "exec");
        assert_eq!(spec.driver, cached.driver);
        assert_eq!(spec.config.get("deps"), cached.config.get("deps"));
        assert_eq!(
            spec.config.get("env"),
            Some(&str_map(&[
                ("A", "env"),
                ("B", "runtime"),
                ("C", "runtime")
            ])),
        );
        for refused in [
            "pass_env",
            "runtime_pass_env",
            "runtime_env",
            "runner",
            "resources",
            "out",
            "cache",
        ] {
            assert!(
                !spec.config.contains_key(refused),
                "{refused} on an entrypoint"
            );
        }
        assert_eq!(spec.config.get("entrypoint"), Some(&Value::Bool(true)));
        assert_eq!(spec.config.get("args"), Some(&Value::Bool(true)));
        assert_eq!(
            spec.config.get("workdir"),
            Some(&Value::String("sandbox".to_string()))
        );
        assert_eq!(
            spec.config.get("run"),
            Some(&Value::List(
                ["./test_binary", "-test.run", "^(?:${param:test})$"]
                    .into_iter()
                    .map(|s| Value::String(s.to_string()))
                    .collect()
            )),
        );
        assert_eq!(spec.labels, ["test-entrypoint", "go-test-entrypoint"]);
    }

    #[test]
    fn entrypoint_without_env_has_no_env() {
        let query = addr("_data", &[]);
        let test_env = TestEnv::default();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let spec = entrypoint_spec(
            addr("test_run", &[("v", "host")]),
            &base,
            UseCase::Run,
            DebugHost::Linux,
            None,
        );
        assert!(!spec.config.contains_key("env"));
    }

    fn run_lines(spec: &TargetSpec) -> Vec<String> {
        let Some(Value::List(lines)) = spec.config.get("run") else {
            panic!("run is a list: {:?}", spec.config.get("run"));
        };
        lines
            .iter()
            .map(|l| match l {
                Value::String(s) => s.clone(),
                other => panic!("run line {other:?}"),
            })
            .collect()
    }

    fn env_strings(spec: &TargetSpec) -> BTreeMap<String, String> {
        match spec.config.get("env") {
            Some(Value::Map(m)) => m
                .iter()
                .map(|(k, v)| match v {
                    Value::String(s) => (k.clone(), s.clone()),
                    other => panic!("env value {other:?}"),
                })
                .collect(),
            other => panic!("env is a map: {other:?}"),
        }
    }

    fn pre_run_env() -> TestEnv {
        TestEnv {
            pre_run: vec!["export X=1".to_string()],
            env: BTreeMap::from([(TEST_FILTER_VAR.to_string(), "package's".to_string())]),
            ..TestEnv::default()
        }
    }

    /// With a `pre_run`, the entrypoint is bash like `:test`: the package's
    /// lines, then the binary with the filter read from the environment and
    /// the caller's args. The filter variable holds the reference itself, and
    /// overrides a package env of the same name.
    #[test]
    fn entrypoint_with_pre_run_is_bash() {
        let query = addr("_data", &[]);
        let test_env = pre_run_env();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let cached = test_spec_from(addr("test", &[("v", "host")]), &base, false);
        let spec = entrypoint_spec(
            addr("test_run", &[("v", "host")]),
            &base,
            UseCase::Run,
            DebugHost::Linux,
            None,
        );
        assert_eq!(spec.driver, "bash");
        assert_eq!(spec.driver, cached.driver);
        assert_eq!(
            run_lines(&spec),
            [
                "export X=1",
                r#"./test_binary -test.run "$HEPH_GO_TEST_RUN" "$@""#
            ]
        );
        assert_eq!(
            env_strings(&spec).get(TEST_FILTER_VAR).map(String::as_str),
            Some("^(?:${param:test})$")
        );
        assert!(TEST_FILTER.contains(&format!("${{param:{TEST_PARAM}}}")));
    }

    /// A bench family runs the same binary with the same deps and env as
    /// `:test`. It passes `-test.run ^$` (no test), the one benchmark that
    /// `${param:bench}` names, anchored, and `-test.benchmem`. With a `pre_run`
    /// the filter is in the environment, like the test filter.
    #[test]
    fn bench_entrypoint_runs_one_benchmark_and_no_test() {
        let query = addr("_data", &[]);
        let test_env = env_with_every_knob();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let run = entrypoint_spec(
            addr("test_run", &[("v", "host")]),
            &base,
            UseCase::Run,
            DebugHost::Linux,
            None,
        );
        let spec = entrypoint_spec(
            addr("bench_run", &[("v", "host")]),
            &base,
            UseCase::Bench,
            DebugHost::Linux,
            None,
        );
        assert_eq!(spec.driver, "exec");
        assert_eq!(spec.labels, run.labels);
        let mut rest = spec.config.clone();
        let mut run_rest = run.config.clone();
        rest.remove("run");
        run_rest.remove("run");
        assert_eq!(rest, run_rest, "only `run` differs from test_run");
        assert_eq!(
            run_lines(&spec),
            [
                "./test_binary",
                "-test.run",
                "^$",
                "-test.bench",
                "^(?:${param:bench})$",
                "-test.benchmem"
            ]
        );
        assert!(BENCH_FILTER.contains(&format!("${{param:{BENCH_PARAM}}}")));

        let test_env = pre_run_env();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let spec = entrypoint_spec(
            addr("bench_run", &[("v", "host")]),
            &base,
            UseCase::Bench,
            DebugHost::Linux,
            None,
        );
        assert_eq!(spec.driver, "bash");
        assert_eq!(
            run_lines(&spec),
            [
                "export X=1",
                r#"./test_binary -test.run '^$' -test.bench "$HEPH_GO_TEST_BENCH" -test.benchmem "$@""#
            ]
        );
        assert_eq!(
            env_strings(&spec).get(BENCH_FILTER_VAR).map(String::as_str),
            Some("^(?:${param:bench})$")
        );
    }

    /// A `ParamValue` can hold text that a shell would interpret. Under bash, the
    /// test binary must get each value as exactly the filter it names, and the
    /// shell must run nothing of it. The engine's substitution is a plain
    /// replacement of the reference, and this test does the same.
    #[test]
    fn bash_entrypoint_never_lets_a_shell_read_the_value() {
        let query = addr("_data", &[]);
        let test_env = pre_run_env();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let spec = entrypoint_spec(
            addr("test_run", &[("v", "host")]),
            &base,
            UseCase::Run,
            DebugHost::Linux,
            None,
        );
        let script = run_lines(&spec).join("\n");
        let env = env_strings(&spec);
        let reference = format!("${{param:{TEST_PARAM}}}");

        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("test_binary");
        std::fs::write(
            &bin,
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done\n",
        )
        .expect("write the fake binary");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        for value in [
            "a'b",
            "'; touch pwned; '",
            "$(touch pwned)",
            "`touch pwned`",
            "x;touch pwned",
            "$HOME",
            "a b|c\\d",
            "*",
        ] {
            hmodel::htaddr::ParamValue::new(value).expect("a value the engine accepts");
            let substituted: BTreeMap<String, String> = env
                .iter()
                .map(|(k, v)| (k.clone(), v.replace(&reference, value)))
                .collect();
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(&script)
                .arg("bash")
                .arg("-test.v")
                .current_dir(dir.path())
                .env_clear()
                .envs(&substituted)
                .output()
                .expect("run bash");
            assert!(out.status.success(), "{value}: {out:?}");
            let args = String::from_utf8(out.stdout).expect("utf-8");
            assert_eq!(
                args.lines().collect::<Vec<_>>(),
                ["-test.run", &format!("^(?:{value})$"), "-test.v"],
                "{value}"
            );
            assert!(!dir.path().join("pwned").exists(), "{value} ran");
        }
    }

    fn entry_bind(meta: &TargetMeta) -> Vec<(String, String)> {
        meta.attach[0]
            .bind()
            .iter()
            .map(|(k, t)| (k.to_string(), t.source().to_string()))
            .collect()
    }

    /// Each family has one required param, `test` or `bench`. Its pattern
    /// attaches it to the binary's files. Its doc names what CI runs instead,
    /// except for a bench family.
    #[test]
    fn entrypoint_meta_per_use_case() {
        for (binary, use_case, bind, title, ci) in [
            (
                TestBinary::Internal,
                UseCase::Run,
                "{symbol}",
                "Run test",
                ":test",
            ),
            (
                TestBinary::Internal,
                UseCase::File,
                "{symbols}",
                "Run this file's tests",
                ":test",
            ),
            (
                TestBinary::External,
                UseCase::Run,
                "{symbol}",
                "Run test",
                ":xtest",
            ),
            (
                TestBinary::External,
                UseCase::File,
                "{symbols}",
                "Run this file's tests",
                ":xtest",
            ),
            (
                TestBinary::Internal,
                UseCase::Debug,
                "{symbol}",
                "Debug test",
                ":test",
            ),
            (
                TestBinary::External,
                UseCase::Debug,
                "{symbol}",
                "Debug test",
                ":xtest",
            ),
            // `:test` runs no benchmark: the doc names no CI run.
            (
                TestBinary::Internal,
                UseCase::Bench,
                "{symbol}",
                "Run benchmark",
                "",
            ),
            (
                TestBinary::External,
                UseCase::Bench,
                "{symbol}",
                "Run benchmark",
                "",
            ),
        ] {
            let meta = entrypoint_meta(binary, use_case, "go/payments", &files(), true)
                .expect("checks")
                .expect("declares");
            assert!(meta.is_family(), "{binary:?} {use_case:?}");
            let mut params: Vec<&str> = meta.params.keys().map(|p| p.as_str()).collect();
            params.sort_unstable();
            let mut want = use_case.params().to_vec();
            want.sort_unstable();
            assert_eq!(params, want);
            // A param without a default makes the target a family.
            let param = if use_case == UseCase::Bench {
                "bench"
            } else {
                "test"
            };
            let unbound = meta.unbound_params(&addr(&format!("{}_x", binary.runner_name()), &[]));
            assert_eq!(
                unbound.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
                [param]
            );
            assert_eq!(
                meta.listed_args.iter().map(|a| &**a).collect::<Vec<_>>(),
                ["v", "vp"]
            );
            let doc = meta.doc.as_ref().expect("doc");
            assert_eq!(&**doc.title(), title);
            let last = if ci.is_empty() {
                "Runs in your environment, uncached.".to_string()
            } else {
                format!("Runs in your environment, uncached; CI runs `{ci}`.")
            };
            assert!(doc.body().ends_with(&last), "{:?}", doc.body());
            assert_eq!(meta.attach.len(), 1);
            assert!(matches!(meta.attach[0].kind(), EntryKind::Pattern(_)));
            let pattern = if use_case == UseCase::Bench {
                GO_BENCH_PATTERN
            } else {
                GO_TEST_PATTERN
            };
            assert_eq!(
                meta.attach[0].pattern().map(|p| &**p.source()),
                Some(pattern)
            );
            assert_eq!(entry_bind(&meta), [(param.to_string(), bind.to_string())]);
            assert_eq!(meta.attach_hint(), files());
            // What `list` reports for the name must cover what `get` attaches.
            // Otherwise `heph validate` reports the target.
            let name = family_name(binary, use_case);
            let listed = listed::facts(
                name,
                false,
                listed::ListContext {
                    stdlib: false,
                    test_driver: Some("exec"),
                    entrypoint_families: true,
                },
            );
            assert_eq!(listed.family(), Some(true));
            assert!(hattach::hint_covers(
                listed.attach_hint().expect("hint"),
                &meta.attach
            ));
        }
    }

    /// The check must not have to cut or strip the docs.
    #[test]
    fn docs_need_no_normalizing() {
        let pkg = "go/a/rather/deep/package/path/under/the/workspace/root";
        for (binary, use_case) in [
            (TestBinary::Internal, UseCase::Run),
            (TestBinary::External, UseCase::File),
            (TestBinary::External, UseCase::Debug),
            (TestBinary::External, UseCase::Bench),
        ] {
            let decl = |meta: Arc<TargetMeta>| meta.to_decl();
            let meta = entrypoint_meta(binary, use_case, pkg, &files(), true)
                .expect("checks")
                .expect("declares");
            let checked = TargetMeta::check(&decl(meta)).expect("checks");
            assert!(checked.warnings.is_empty(), "{:?}", checked.warnings);
        }
        let meta = runner_meta(TestBinary::External, pkg, &files())
            .expect("checks")
            .expect("declares");
        assert!(
            TargetMeta::check(&meta.to_decl())
                .expect("checks")
                .warnings
                .is_empty()
        );
    }

    /// `:test` and `:xtest` have a doc and their files as one plain entry. They
    /// have no param, so they are ordinary targets and not families.
    #[test]
    fn runner_meta_attaches_the_files() {
        for (binary, scope) in [
            (TestBinary::Internal, "Every test in //go/payments, cached."),
            (
                TestBinary::External,
                "Every test in //go/payments's external test package, cached.",
            ),
        ] {
            let meta = runner_meta(binary, "go/payments", &files())
                .expect("checks")
                .expect("declares");
            assert!(!meta.is_family());
            assert!(meta.params.is_empty());
            let doc = meta.doc.as_ref().expect("doc");
            assert_eq!(&**doc.title(), "Test package");
            assert!(doc.body().starts_with(scope), "{:?}", doc.body());
            assert_eq!(meta.attach.len(), 1);
            assert!(matches!(meta.attach[0].kind(), EntryKind::File));
            assert!(meta.attach[0].bind().is_empty());
            assert_eq!(meta.attach_hint(), files());
        }
    }

    /// A file name that the attach check refuses, or reads as a glob, is left
    /// out. With no name left there is no entry, because the check refuses an
    /// entry without files.
    #[test]
    fn attach_keeps_only_literal_file_names() {
        let mixed = vec![
            "a_test.go".to_string(),
            "b[1]_test.go".to_string(),
            "c:d_test.go".to_string(),
            "e*_test.go".to_string(),
        ];
        let meta = entrypoint_meta(TestBinary::Internal, UseCase::Run, "p", &mixed, true)
            .expect("checks")
            .expect("declares");
        assert_eq!(meta.attach_hint(), ["a_test.go"]);

        let none = vec!["b[1]_test.go".to_string()];
        let meta = entrypoint_meta(TestBinary::Internal, UseCase::Run, "p", &none, true)
            .expect("checks")
            .expect("declares");
        assert!(meta.attach.is_empty());
        assert!(meta.is_family(), "still a family without an entry");
        let meta = runner_meta(TestBinary::Internal, "p", &none)
            .expect("checks")
            .expect("declares: the doc");
        assert!(meta.attach.is_empty());
    }

    #[test]
    fn family_names_round_trip() {
        let mut seen = Vec::new();
        for name in FAMILY_NAMES {
            let (binary, use_case) = family(name).expect("a family name");
            assert_eq!(*name, family_name(binary, use_case));
            seen.push((binary, use_case));
        }
        for binary in [TestBinary::Internal, TestBinary::External] {
            for use_case in [UseCase::Run, UseCase::File, UseCase::Debug, UseCase::Bench] {
                assert!(
                    seen.contains(&(binary, use_case)),
                    "{binary:?} {use_case:?}"
                );
            }
        }
        assert_eq!(seen.len(), FAMILY_NAMES.len(), "no name twice");
        assert_eq!(
            family_name(TestBinary::External, UseCase::Bench),
            "xbench_run"
        );
        assert_eq!(family("test"), None);
        assert_eq!(family("test_race"), None);
    }

    /// The debug family runs the same binary with the same deps and env as
    /// `:test`, under the delve that the `dlv` option names, as a `${src:…}`
    /// path. delve is headless and listens at `${endpoint:debug}`. The filter
    /// and then the caller's args come after `--`, so they reach the test
    /// binary.
    #[test]
    fn debug_entrypoint_runs_the_binary_under_the_configured_delve() {
        let query = addr("_data", &[]);
        let test_env = env_with_every_knob();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let run = entrypoint_spec(
            addr("test_run", &[("v", "host")]),
            &base,
            UseCase::Run,
            DebugHost::Linux,
            None,
        );
        let spec = debug_spec(&base, DebugHost::Linux);
        assert_eq!(spec.driver, "exec");
        assert_eq!(spec.config.get("deps"), run.config.get("deps"));
        assert_eq!(spec.config.get("env"), run.config.get("env"));
        for key in ["entrypoint", "args", "workdir"] {
            assert_eq!(spec.config.get(key), run.config.get(key), "{key}");
        }
        assert_eq!(spec.labels, run.labels);
        assert_eq!(
            run_lines(&spec),
            [
                // `${src:` takes the whole address, with its `//`.
                "${src://tools:dlv}",
                "exec",
                "--headless",
                "--api-version=2",
                "--accept-multiclient",
                "--listen=${endpoint:debug}",
                "./test_binary",
                "--",
                "-test.run",
                "^(?:${param:test})$",
            ]
        );
    }

    /// With a `pre_run` the debug family is bash. The filter and the listen flag
    /// are in the environment, never in the shell line.
    #[test]
    fn debug_entrypoint_with_pre_run_reads_params_from_the_environment() {
        let query = addr("_data", &[]);
        let test_env = pre_run_env();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let spec = debug_spec(&base, DebugHost::Linux);
        assert_eq!(spec.driver, "bash");
        assert_eq!(run_lines(&spec), ["export X=1", PRE_RUN_DLV_LINE]);
        let env = env_strings(&spec);
        assert_eq!(
            env.get(DLV_LISTEN_VAR).map(String::as_str),
            Some("--listen=${endpoint:debug}")
        );
        assert_eq!(
            env.get(TEST_FILTER_VAR).map(String::as_str),
            Some("^(?:${param:test})$")
        );
    }

    /// The delve line of [`debug_entrypoint_with_pre_run_reads_params_from_the_environment`].
    const PRE_RUN_DLV_LINE: &str = "'${src://tools:dlv}' exec --headless \
        --api-version=2 --accept-multiclient \"$HEPH_GO_DLV_LISTEN\" ./test_binary -- \
        -test.run \"$HEPH_GO_TEST_RUN\" \"$@\"";

    /// The `dlv` option the debug specs of these tests are built with.
    const DLV: &str = "//tools:dlv";

    /// With the `dlv` option unset the debug family still resolves, with the
    /// driver and labels that `list` reports for it. Its run prints the message
    /// that names the option and exits 1. It has no deps to build first.
    #[test]
    fn debug_entrypoint_without_dlv_fails_saying_how_to_set_it() {
        let query = addr("_data", &[]);
        for (test_env, driver) in [(env_with_every_knob(), "exec"), (pre_run_env(), "bash")] {
            let base = TestRunBase {
                build_test_addr: addr("build_test", &[("v", "host")]),
                data_query_addr: &query,
                test_env: &test_env,
            };
            let configured = debug_spec(&base, DebugHost::MacOs);
            let spec = entrypoint_spec(
                addr("test_debug", &[("v", "host")]),
                &base,
                UseCase::Debug,
                DebugHost::MacOs,
                None,
            );
            assert_eq!(spec.driver, driver);
            assert_eq!(spec.driver, configured.driver);
            assert_eq!(spec.labels, configured.labels);
            for key in ["entrypoint", "args", "workdir"] {
                assert_eq!(spec.config.get(key), configured.config.get(key), "{key}");
            }
            assert!(!spec.config.contains_key("deps"), "{:?}", spec.config);
            let run = run_lines(&spec);
            let expected: &[&str] = if driver == "exec" {
                &["/bin/sh", "-c", delve::UNSET_SCRIPT]
            } else {
                &[delve::UNSET_SCRIPT]
            };
            assert_eq!(run, expected, "{driver}");
            assert!(!run.iter().any(|w| w.contains("${src:")), "{run:?}");
            let env = env_strings(&spec);
            assert_eq!(
                env.get(delve::UNSET_MESSAGE_VAR).map(String::as_str),
                Some(delve::UNSET_MESSAGE)
            );
            // With the option unset no endpoint is declared (see
            // `entrypoint_meta`), so the run must not refer to one.
            assert!(!env.contains_key(DLV_LISTEN_VAR), "{env:?}");
        }
    }

    fn debug_spec(base: &TestRunBase<'_>, host: DebugHost) -> TargetSpec {
        entrypoint_spec(
            addr("test_debug", &[("v", "host")]),
            base,
            UseCase::Debug,
            host,
            Some(DLV),
        )
    }

    /// On macOS delve starts under the launcher that finds Apple's
    /// `debugserver` when the run starts. Linux gets no launcher. Nothing else
    /// differs: the driver, the deps, the env and the delve argv after the
    /// launcher are the same. The env has no `DEVELOPER_DIR` and no
    /// `DELVE_DEBUGSERVER_PATH`, because neither is decided at parse time.
    #[test]
    fn macos_debug_entrypoint_starts_delve_under_the_debugserver_launcher() {
        let query = addr("_data", &[]);
        let test_env = env_with_every_knob();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let linux = debug_spec(&base, DebugHost::Linux);
        let mac = debug_spec(&base, DebugHost::MacOs);
        assert_eq!(mac.driver, linux.driver);
        assert_eq!(mac.labels, linux.labels);
        let mut mac_rest = mac.config.clone();
        let mut linux_rest = linux.config.clone();
        mac_rest.remove("run");
        linux_rest.remove("run");
        assert_eq!(mac_rest, linux_rest, "only `run` differs");
        let env = env_strings(&mac);
        assert!(!env.contains_key("DEVELOPER_DIR"), "{env:?}");
        assert!(!env.contains_key("DELVE_DEBUGSERVER_PATH"), "{env:?}");

        let linux_argv = run_lines(&linux);
        assert!(
            !linux_argv
                .iter()
                .any(|w| w.contains("debugserver") || w == "/bin/sh"),
            "{linux_argv:?}"
        );
        let mac_argv = run_lines(&mac);
        assert_eq!(
            mac_argv[..4],
            ["/bin/sh", "-c", delve::DEBUGSERVER_LAUNCHER, "sh"]
        );
        assert_eq!(mac_argv[4..], linux_argv[..]);
    }

    /// With a `pre_run`, the delve line starts with the macOS launcher, quoted.
    /// The filter and the listen flag are still in the environment.
    #[test]
    fn macos_debug_entrypoint_with_pre_run_quotes_the_launcher() {
        let query = addr("_data", &[]);
        let test_env = pre_run_env();
        let base = TestRunBase {
            build_test_addr: addr("build_test", &[("v", "host")]),
            data_query_addr: &query,
            test_env: &test_env,
        };
        let mac = debug_spec(&base, DebugHost::MacOs);
        assert_eq!(mac.driver, "bash");
        let quoted = delve::DEBUGSERVER_LAUNCHER.replace('\'', "'\\''");
        assert_eq!(
            run_lines(&mac),
            [
                "export X=1".to_string(),
                format!("/bin/sh -c '{quoted}' sh {PRE_RUN_DLV_LINE}")
            ]
        );
        assert_eq!(
            mac.config.get("env"),
            debug_spec(&base, DebugHost::Linux).config.get("env")
        );
    }

    /// The run, file and bench families never start delve, so the host
    /// changes nothing about them.
    #[test]
    fn macos_run_entrypoints_are_the_linux_ones() {
        let query = addr("_data", &[]);
        for test_env in [env_with_every_knob(), pre_run_env()] {
            let base = TestRunBase {
                build_test_addr: addr("build_test", &[("v", "host")]),
                data_query_addr: &query,
                test_env: &test_env,
            };
            for use_case in [UseCase::Run, UseCase::File, UseCase::Bench] {
                let spec = |host| {
                    entrypoint_spec(
                        addr("test_run", &[("v", "host")]),
                        &base,
                        use_case,
                        host,
                        Some(DLV),
                    )
                };
                let (mac, linux) = (spec(DebugHost::MacOs), spec(DebugHost::Linux));
                assert_eq!(mac.driver, linux.driver);
                assert_eq!(mac.config, linux.config, "{use_case:?}");
            }
        }
    }

    /// The debug families declare one endpoint, `debug`: delve on port 2345,
    /// which listens at `${endpoint:debug}`. They have no `port` param: `test`
    /// is the only param, and it is required.
    /// `macos_debug_entrypoint_starts_delve_under_the_debugserver_launcher`
    /// tests the macOS launcher.
    #[test]
    fn plugin_go_debug_declares_delve_endpoint() {
        for binary in [TestBinary::Internal, TestBinary::External] {
            let meta = entrypoint_meta(binary, UseCase::Debug, "go/payments", &files(), true)
                .expect("checks")
                .expect("declares");
            let [debug] = &meta.endpoints[..] else {
                panic!("one endpoint: {:?}", meta.endpoints)
            };
            assert_eq!(debug.name.as_str(), "debug");
            assert_eq!(&*debug.protocol, "delve");
            assert_eq!(debug.port.get(), 2345);
            assert_eq!(debug.program, None);
            let params: Vec<&str> = meta.params.keys().map(|p| p.as_str()).collect();
            assert_eq!(params, [TEST_PARAM], "no port param");
            assert_eq!(UseCase::Debug.params(), [TEST_PARAM]);
            assert_eq!(DLV_LISTEN, "--listen=${endpoint:debug}");
            let doc = meta.doc.as_ref().expect("doc");
            assert!(
                doc.body().contains("--endpoint debug=P"),
                "{:?}",
                doc.body()
            );
            assert!(doc.body().contains("dlv connect"), "{:?}", doc.body());
            assert!(
                doc.body().contains("xcode-select --install"),
                "{:?}",
                doc.body()
            );
            // With the `dlv` option unset nothing serves a debugger, so no
            // endpoint is declared. The family keeps its attach entry and its
            // param.
            let unset = entrypoint_meta(binary, UseCase::Debug, "go/payments", &files(), false)
                .expect("checks")
                .expect("declares");
            assert!(unset.endpoints.is_empty(), "{:?}", unset.endpoints);
            assert_eq!(unset.params.len(), 1);
            assert!(!unset.attach.is_empty());
        }
        for use_case in [UseCase::Run, UseCase::File, UseCase::Bench] {
            let meta = entrypoint_meta(
                TestBinary::Internal,
                use_case,
                "go/payments",
                &files(),
                true,
            )
            .expect("checks")
            .expect("declares");
            assert!(meta.endpoints.is_empty(), "{use_case:?}");
        }
    }
}
