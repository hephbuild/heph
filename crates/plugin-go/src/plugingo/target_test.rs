use crate::plugingo::addr_util::{
    go_run_prelude, insert_go_link_config, insert_toolchain_config, lib_dep_groups, to_run_value,
    write_importcfg_script,
};
use crate::plugingo::driver_compile::{CompileParams, build_compile_spec};
use crate::plugingo::factors::Factors;
use crate::plugingo::listed;
use crate::plugingo::testify::{self, SuiteRunner};
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::{Annotations, TargetSpec};
use std::collections::{BTreeMap, HashMap};

/// Extra environment configuration plumbed onto the `test`/`xtest` run targets
/// from a package's `provider_state(provider="go", test={...})`. Mirrors the
/// exec driver's env knobs: `env`/`pass_env` are hashed (affect cache),
/// `runtime_env`/`runtime_pass_env` are runtime-only (not hashed).
#[derive(Debug, Default, Clone)]
pub struct TestEnv {
    pub env: BTreeMap<String, String>,
    pub runtime_env: BTreeMap<String, String>,
    pub pass_env: Vec<String>,
    pub runtime_pass_env: Vec<String>,
    /// Shell lines run before the test binary. When non-empty the `test`/`xtest`
    /// target switches from the `exec` driver to the `bash` driver.
    pub pre_run: Vec<String>,
    /// Exec runner the test runs under: a target address producing a
    /// `runner.json`, so a package's tests execute inside a described
    /// environment (a devenv shell, a container) rather than on the bare host.
    ///
    /// Reaches the generated target as the exec driver's own `runner` field —
    /// which is why `runner` lives on that driver rather than in a Go-specific
    /// mechanism. It is a hashed dependency there, so changing the environment
    /// re-keys the test.
    pub runner: Option<String>,
    /// What the run target reserves from the engine's pools, as the
    /// `resources` value of `target()`: the applicable states merged per pool,
    /// shallow to deep. Raw here; the provider checks its shape with
    /// [`hplugin::driver::Resources::from_value`] against the run target's
    /// addr before it reaches a spec, and exec's `parse` moves it onto the def,
    /// where no hash sees it. Only the run targets carry it: compiles, links and
    /// `build_test` keep the default.
    pub resources: Option<Value>,
}

/// Shared `go_compile` builder for the test/xtest/testmain lib compiles.
/// `golist_addr` is `Some` iff the variant embeds; the driver resolves the
/// embedcfg in-process (no separate `go_embed` target).
#[expect(clippy::too_many_arguments, reason = "all parameters are required")]
fn compile_lib(
    addr: Addr,
    p_flag: String,
    out_file: String,
    factors: &Factors,
    transitive_libs: &[(String, Addr)],
    src_addrs: Vec<String>,
    golist_addr: Option<&Addr>,
    embed_variant: &str,
    embed_file_addrs: &[String],
    embed_src_addrs: &[String],
    go_version: &str,
    go_module: &str,
) -> TargetSpec {
    build_compile_spec(CompileParams {
        addr,
        p_flag,
        out_file,
        factors,
        go_version,
        go_module,
        transitive_libs,
        src_addrs: &src_addrs,
        s_files: &[],
        s_file_addrs: &[],
        hdr_addrs: &[],
        golist_addr,
        embed_variant: if golist_addr.is_some() {
            embed_variant
        } else {
            ""
        },
        embed_file_addrs,
        embed_src_addrs,
    })
}

/// Compile the test package (GoFiles + TestGoFiles), test mode. Output:
/// `<pkgname>_test.a`.
#[expect(clippy::too_many_arguments, reason = "all parameters are required")]
pub fn build_test_lib_spec(
    addr: Addr,
    import_path: &str,
    package_name: &str,
    factors: &Factors,
    transitive_libs: &[(String, Addr)],
    src_addrs: &[String],
    test_src_addrs: &[String],
    golist_addr: Option<&Addr>,
    embed_file_addrs: &[String],
    embed_src_addrs: &[String],
    go_version: &str,
    go_module: &str,
) -> TargetSpec {
    let src: Vec<String> = src_addrs
        .iter()
        .chain(test_src_addrs.iter())
        .cloned()
        .collect();
    compile_lib(
        addr,
        import_path.to_string(),
        format!("{package_name}_test.a"),
        factors,
        transitive_libs,
        src,
        golist_addr,
        "test_embed",
        embed_file_addrs,
        embed_src_addrs,
        go_version,
        go_module,
    )
}

/// Compile the external test package (XTestGoFiles). Output: `<pkgname>_xtest.a`.
#[expect(clippy::too_many_arguments, reason = "all parameters are required")]
pub fn build_xtest_lib_spec(
    addr: Addr,
    import_path: &str,
    package_name: &str,
    factors: &Factors,
    transitive_libs: &[(String, Addr)],
    xtest_src_addrs: &[String],
    golist_addr: Option<&Addr>,
    embed_file_addrs: &[String],
    embed_src_addrs: &[String],
    go_version: &str,
    go_module: &str,
) -> TargetSpec {
    compile_lib(
        addr,
        format!("{import_path}_test"),
        format!("{package_name}_xtest.a"),
        factors,
        transitive_libs,
        xtest_src_addrs.to_vec(),
        golist_addr,
        "xtest_embed",
        embed_file_addrs,
        embed_src_addrs,
        go_version,
        go_module,
    )
}

/// Compile the generated testmain.go. Output: `testmain_main.a`.
pub fn build_testmain_lib_spec(
    addr: Addr,
    factors: &Factors,
    testmain_src_addr: &Addr,
    testmain_libs: &[(String, Addr)],
    go_version: &str,
    go_module: &str,
) -> TargetSpec {
    compile_lib(
        addr,
        "main".to_string(),
        "testmain_main.a".to_string(),
        factors,
        testmain_libs,
        vec![testmain_src_addr.format()],
        None,
        "",
        &[],
        &[],
        go_version,
        go_module,
    )
}

/// Link the test binary with `go tool link`.
///
/// Depends on the testmain lib (as main package) plus a flat list of lib
/// archives — one per importpath needed by the link. Caller is responsible
/// for constructing `all_libs` so each importpath appears exactly once.
///
/// Internal vs xtest are linked as SEPARATE binaries (heph-legacy mirror) so
/// each importcfg is constraint-free:
/// - internal bin: P → build_test_lib, transitive(P.imports ∪ P.test_imports) → build_lib
/// - xtest bin:    P → build_lib (normal), P_test → build_xtest_lib, transitive(P.xtest_imports ∪ P.imports) → build_lib
///
/// Mixing both in one bin requires per-test recompile of every transitive
/// importer of P (Option X) — much higher cache pressure. The split avoids
/// it because Go itself rejects internal-test cycles (so internal bin can't
/// have a transitive importer of P), and xtest's compile uses P=normal (so
/// the xtest cycle stays fingerprint-consistent).
///
/// Output: `test_binary`
pub fn build_test_spec(
    addr: Addr,
    factors: &Factors,
    testmain_lib_addr: &Addr,
    all_libs: &[(String, Addr)],
    go_version: &str,
) -> TargetSpec {
    let mut script = go_run_prelude(go_version);
    script.extend(write_importcfg_script(all_libs, None));
    // Variant ldflags inserted verbatim before `-o`.
    let ldflags = if factors.ldflags.is_empty() {
        String::new()
    } else {
        format!(" {}", factors.ldflags.join(" "))
    };
    // Same coupling as the binary link (see `target_bin::generate_link_script`):
    // the mode here must match what the archives were compiled under. A race
    // build on linux already had it forced to `exe` at variant resolution
    // (`BuildMode::for_race`), so nothing race-specific is decided here.
    let mode = factors.buildmode.as_str();
    // `-race` links the TSan runtime out of `runtime/race.a`, which the caller
    // put in `all_libs`.
    let race = if factors.race { " -race" } else { "" };
    // `testing.Testing()` reads a string that `go test` sets at link time
    // (`cmd/go/internal/load/test.go`); without it the binary reports it is not
    // a test. Placed after the variant's ldflags, as `go test` does, so the
    // last `-X` for the symbol — this one — wins.
    script.push(format!(
        "\"$GO\" tool link -importcfg \"$importcfg\" -buildmode={mode}{race}{ldflags} -X testing.testBinary=1 -o test_binary \"$SRC_TESTMAIN\""
    ));

    // `lib_*` groups never collide with `testmain`.
    let mut deps = lib_dep_groups(all_libs, go_version);
    deps.insert(
        "testmain".to_string(),
        Value::List(vec![Value::String(testmain_lib_addr.format())]),
    );

    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("run".to_string(), to_run_value(script));
    config.insert("deps".to_string(), Value::Map(deps.into_iter().collect()));
    insert_toolchain_config(&mut config, go_version);
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([(
            "bin".to_string(),
            Value::List(vec![Value::String("test_binary".to_string())]),
        )])),
    );
    insert_go_link_config(&mut config, factors);

    TargetSpec {
        addr,
        driver: listed::DRIVER_BASH.to_string(),
        config,
        ..Default::default()
    }
}

/// The `test` target: runs the linked test binary.
///
/// `data_query_addr` is a `@heph/query` addr selecting sibling targets labeled
/// `go_test_data`. The engine expands the query lazily, so this provider does
/// not need to scan the package itself.
///
/// `test_env.pre_run` carries shell lines from the package's
/// `test = {"pre_run": [...]}` provider state. When empty, the target uses the
/// `exec` driver and runs the test binary as a literal argv. When non-empty, it
/// switches to the `bash` driver so the `pre_run` lines execute (as shell)
/// before the test binary.
pub fn test_spec(
    addr: Addr,
    build_test_addr: Addr,
    data_query_addr: &Addr,
    test_env: &TestEnv,
    race: bool,
) -> TargetSpec {
    // Both drivers run with cwd = the target's package dir, and the engine
    // stages dep outputs at <pkg>/<file> under ws_dir
    // (engine/driver_managed_os.rs:78). The `test` target is a sibling of
    // `build_test` in the same package, so its `test_binary` output lands next
    // to us and `./test_binary` resolves regardless of package depth.
    let (driver, run) = if test_env.pre_run.is_empty() {
        // exec driver passes argv literally — no shell expansion.
        let run = Value::List(vec![
            Value::String("./test_binary".to_string()),
            Value::String("-test.v".to_string()),
        ]);
        (listed::test_driver(false), run)
    } else {
        // bash driver: each list element is one shell line, joined with `\n`.
        // Run the user's `pre_run` lines first, then the test binary.
        let mut lines: Vec<String> = test_env.pre_run.clone();
        lines.push("./test_binary -test.v".to_string());
        (listed::test_driver(true), to_run_value(lines))
    };

    let deps_map: HashMap<String, Value> = HashMap::from([
        (
            "bin".to_string(),
            Value::List(vec![Value::String(build_test_addr.format())]),
        ),
        (
            "data".to_string(),
            Value::List(vec![Value::String(data_query_addr.format())]),
        ),
    ]);

    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("run".to_string(), run);
    config.insert("deps".to_string(), Value::Map(deps_map));
    config.insert("out".to_string(), Value::Map(HashMap::new()));

    // Plumb package-scoped test env from provider_state. Omitted keys keep the
    // spec minimal so cache fingerprints are unchanged for the common case.
    if !test_env.env.is_empty() {
        config.insert("env".to_string(), str_map_value(&test_env.env));
    }
    if !test_env.runtime_env.is_empty() {
        config.insert(
            "runtime_env".to_string(),
            str_map_value(&test_env.runtime_env),
        );
    }
    if !test_env.pass_env.is_empty() {
        config.insert("pass_env".to_string(), str_list_value(&test_env.pass_env));
    }
    if !test_env.runtime_pass_env.is_empty() {
        config.insert(
            "runtime_pass_env".to_string(),
            str_list_value(&test_env.runtime_pass_env),
        );
    }
    // Omitted when unset, like every other key here: an always-present field
    // would change the spec — and so the cache fingerprint — of every existing
    // test target in every workspace, for a feature nobody enabled.
    if let Some(runner) = &test_env.runner {
        config.insert("runner".to_string(), Value::String(runner.clone()));
    }
    if let Some(resources) = &test_env.resources {
        config.insert(
            hplugin::driver::Resources::CONFIG_KEY.to_string(),
            resources.clone(),
        );
    }

    // A race target deliberately does NOT carry the generic `test`/`go-test`
    // labels. A race build is several times slower to produce and to run, so
    // `heph run 'label(test)'` (and CI built on it) must keep meaning the
    // ordinary suite; opting in is `label(test-race)`. Both are still reachable
    // together as `label(test) || label(test-race)`.
    let labels = listed::owned(if race {
        listed::TEST_RACE
    } else {
        listed::TEST
    });

    TargetSpec {
        addr,
        driver: driver.to_string(),
        config,
        labels,
        ..Default::default()
    }
}

// ---- IDE companions ----

// The delve plugin-go builds for `test_debug`/`xtest_debug` (see
// `crate::plugingo::dlv`). Named through `${src://…}` only, so delve is built
// when someone debugs and never for a `test_run`.
use crate::plugingo::dlv::DLV_ADDR;

/// The line pattern a `_test.go` file's test functions match: the function
/// name is the first capture, `{symbol}` in a symbol button's args.
///
/// Only what `-test.run` runs by name: `Test*` taking `*testing.T` and `Fuzz*`
/// taking `*testing.F` (its seed corpus), the name after the prefix not
/// starting with a lowercase letter (`go test`'s rule, so `TestÉtat` is one
/// and `Testing` is not). `TestMain` takes `*testing.M`; a `Benchmark*` runs
/// only under `-test.bench`.
pub(crate) const TEST_FUNC_PATTERN: &str =
    r"^func ((?:Test|Fuzz)(?:[\w&&\P{Ll}]\w*)?)\(\w+ \*testing\.[TF]\)";

/// What an IDE companion does with the test binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompanionAction {
    /// `test_run`/`xtest_run`: run it, with the caller's args.
    Run,
    /// `test_debug`/`xtest_debug`: run it under a headless delve.
    Debug,
}

/// An IDE companion name: which test binary it runs, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Companion {
    pub(crate) action: CompanionAction,
    /// The external test binary (`xtest`'s), else the internal one (`test`'s).
    pub(crate) xtest: bool,
}

/// Every IDE companion name, in listing order.
pub(crate) const COMPANION_NAMES: &[&str] = &["test_run", "test_debug", "xtest_run", "xtest_debug"];

impl Companion {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        let (action, xtest) = match name {
            "test_run" => (CompanionAction::Run, false),
            "test_debug" => (CompanionAction::Debug, false),
            "xtest_run" => (CompanionAction::Run, true),
            "xtest_debug" => (CompanionAction::Debug, true),
            _ => return None,
        };
        Some(Self { action, xtest })
    }

    /// The link target whose `test_binary` this companion runs.
    pub(crate) fn build_name(self) -> &'static str {
        if self.xtest {
            "build_xtest"
        } else {
            "build_test"
        }
    }
}

/// An IDE companion: the test binary `:test` runs, as an entrypoint a click
/// invokes with arguments (`-test.run '^TestA$'`), uncached.
///
/// It copies the test's data deps and `env`, with `runtime_env` laid over
/// `env` (an entrypoint is never hashed, so its `env` is runtime-only
/// already). It drops what an entrypoint refuses: `pass_env` and
/// `runtime_pass_env` (it runs in the caller's whole environment), `out`,
/// `resources` and `runner` (the caller never asks for a companion under a
/// runner: the provider declares none). A `pre_run` puts it on the bash
/// driver, as it does the test.
pub(crate) fn companion_spec(
    addr: Addr,
    companion: Companion,
    build_test_addr: Addr,
    data_query_addr: &Addr,
    test_env: &TestEnv,
) -> TargetSpec {
    // The command up to the caller's args. Under bash the args reach the
    // script only through a literal `"$@"`.
    let (program, flags): (String, &[&str]) = match companion.action {
        CompanionAction::Run => ("./test_binary".to_string(), &["-test.v"]),
        CompanionAction::Debug => (
            format!("${{src:{DLV_ADDR}}}"),
            &[
                "exec",
                "--headless",
                "--api-version=2",
                "--accept-multiclient",
                "./test_binary",
            ],
        ),
    };
    let (driver, run) = if test_env.pre_run.is_empty() {
        let run = std::iter::once(program)
            .chain(flags.iter().map(|f| (*f).to_string()))
            .map(Value::String)
            .collect();
        (listed::test_driver(false), Value::List(run))
    } else {
        // The program is quoted: delve's resolved path is a host path.
        let mut lines: Vec<String> = test_env.pre_run.clone();
        lines.push(format!("\"{program}\" {} \"$@\"", flags.join(" ")));
        (listed::test_driver(true), to_run_value(lines))
    };

    let deps_map: HashMap<String, Value> = HashMap::from([
        (
            "bin".to_string(),
            Value::List(vec![Value::String(build_test_addr.format())]),
        ),
        (
            "data".to_string(),
            Value::List(vec![Value::String(data_query_addr.format())]),
        ),
    ]);

    let mut config: HashMap<String, Value> = HashMap::from([
        ("run".to_string(), run),
        ("deps".to_string(), Value::Map(deps_map)),
        ("entrypoint".to_string(), Value::Bool(true)),
        ("args".to_string(), Value::Bool(true)),
        ("workdir".to_string(), Value::String("sandbox".to_string())),
    ]);
    let mut env = test_env.env.clone();
    env.extend(
        test_env
            .runtime_env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    if !env.is_empty() {
        config.insert("env".to_string(), str_map_value(&env));
    }

    TargetSpec {
        addr,
        driver: driver.to_string(),
        config,
        labels: listed::owned(listed::IDE),
        ..Default::default()
    }
}

/// `test`'s and `xtest`'s annotations: one `▶ test package` per test file.
/// `files` are the `_test.go` names `go list` reported, relative to the
/// package dir.
pub(crate) fn test_annotations(files: &[String]) -> Annotations {
    source_annotation(vec![
        ("action", Value::String("test".to_string())),
        ("label", Value::String("test package".to_string())),
        ("files", files_value(files)),
    ])
}

fn strs(items: &[&str]) -> Value {
    Value::List(
        items
            .iter()
            .map(|s| Value::String((*s).to_string()))
            .collect(),
    )
}

fn symbols_value(label: &str, pattern: &str, args: &[&str]) -> Value {
    Value::Map(HashMap::from([
        ("label".to_string(), Value::String(label.to_string())),
        ("pattern".to_string(), Value::String(pattern.to_string())),
        ("args".to_string(), strs(args)),
    ]))
}

fn delve_value() -> Value {
    Value::Map(HashMap::from([(
        "protocol".to_string(),
        Value::String("delve".to_string()),
    )]))
}

/// A companion's annotations: a file button and a button per test function,
/// and, for each testify suite with one runner (`suites`, sorted), a button
/// per suite method. With no suite, `heph.source` is the one entry, as a
/// dict; with suites, a list of them, the companion's own first.
pub(crate) fn companion_annotations(
    companion: Companion,
    files: &[String],
    suites: &[SuiteRunner],
) -> Annotations {
    let own = companion_entry(companion, files);
    if suites.is_empty() {
        return Annotations::from([(hannotations::SOURCE_KEY.to_string(), own)]);
    }
    let entries = std::iter::once(own)
        .chain(suites.iter().map(|s| suite_entry(companion, files, s)))
        .collect();
    Annotations::from([(hannotations::SOURCE_KEY.to_string(), Value::List(entries))])
}

/// A suite's entry: symbol buttons only, one per method on
/// [`testify::method_pattern`], running the runner with testify's own method
/// filter, `-testify.m`. The label names the suite: a file can hold several.
fn suite_entry(companion: Companion, files: &[String], s: &SuiteRunner) -> Value {
    let pattern = testify::method_pattern(&s.suite);
    let run = format!("^{}$", hannotations::escape_symbol_re(&s.runner));
    let filter = ["-test.run", run.as_str(), "-testify.m", "^{symbol_re}$"];
    let fields = match companion.action {
        CompanionAction::Run => vec![
            ("action", Value::String("test".to_string())),
            ("files", files_value(files)),
            ("scope", Value::String("symbols".to_string())),
            (
                "symbols",
                symbols_value(&format!("run ({})", s.suite), &pattern, &filter),
            ),
        ],
        CompanionAction::Debug => {
            let args: Vec<&str> = ["--listen=127.0.0.1:{port}", "--"]
                .into_iter()
                .chain(filter)
                .collect();
            vec![
                ("action", Value::String("debug".to_string())),
                ("files", files_value(files)),
                ("scope", Value::String("symbols".to_string())),
                (
                    "symbols",
                    symbols_value(&format!("debug ({})", s.suite), &pattern, &args),
                ),
                ("debug", delve_value()),
            ]
        }
    };
    entry_value(fields)
}

fn companion_entry(companion: Companion, files: &[String]) -> Value {
    let symbols =
        |label: &str, args: &[&str]| -> Value { symbols_value(label, TEST_FUNC_PATTERN, args) };
    let fields = match companion.action {
        CompanionAction::Run => vec![
            ("action", Value::String("test".to_string())),
            ("label", Value::String("test file".to_string())),
            ("files", files_value(files)),
            ("args", strs(&["-test.run", "^(?:{file_symbols_re})$"])),
            ("symbols", symbols("run test", &["-test.run", "^{symbol}$"])),
        ],
        CompanionAction::Debug => vec![
            ("action", Value::String("debug".to_string())),
            ("label", Value::String("debug file".to_string())),
            ("files", files_value(files)),
            (
                "args",
                strs(&["--listen=127.0.0.1:{port}", "--", "-test.v"]),
            ),
            (
                "symbols",
                symbols(
                    "debug test",
                    &["--listen=127.0.0.1:{port}", "--", "-test.run", "^{symbol}$"],
                ),
            ),
            ("debug", delve_value()),
        ],
    };
    entry_value(fields)
}

fn source_annotation(fields: Vec<(&str, Value)>) -> Annotations {
    Annotations::from([(hannotations::SOURCE_KEY.to_string(), entry_value(fields))])
}

fn entry_value(fields: Vec<(&str, Value)>) -> Value {
    Value::Map(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// `files` holds globs: a file name with a glob metacharacter is escaped so
/// it names only itself.
fn files_value(files: &[String]) -> Value {
    Value::List(
        files
            .iter()
            .map(|f| Value::String(wax::escape(f).into_owned()))
            .collect(),
    )
}

// ---- helpers ----

fn str_map_value(m: &BTreeMap<String, String>) -> Value {
    Value::Map(
        m.iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect(),
    )
}

fn str_list_value(v: &[String]) -> Value {
    Value::List(v.iter().cloned().map(Value::String).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbuiltins::pluginfs;
    use hmodel::htpkg::PkgBuf;

    /// Go version under test.
    const V: &str = crate::plugingo::toolchain::DEFAULT_GO_VERSION;

    fn run_str(spec: &TargetSpec) -> String {
        match spec.config.get("run").unwrap() {
            Value::String(s) => s.clone(),
            Value::List(v) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.as_str(),
                    _ => panic!("run entry not a string"),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => panic!("run not string or list"),
        }
    }

    fn mk_addr(pkg: &str, name: &str) -> Addr {
        Addr::new(PkgBuf::from(pkg), name.to_string(), Default::default())
    }

    fn test_factors() -> Factors {
        Factors {
            goos: "linux".into(),
            goarch: "amd64".into(),
            build_tags: vec![],
            ..Default::default()
        }
    }

    fn src_addrs(pkg: &str) -> Vec<String> {
        vec![pluginfs::file_addr(&format!("{}/foo.go", pkg)).format()]
    }

    // ---- build_test_lib_spec ----

    #[test]
    fn test_build_test_lib_spec_driver_is_bash() {
        let spec = build_test_lib_spec(
            mk_addr("pkg", "build_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            &[],
            None,
            &[],
            &[],
            V,
            "",
        );
        assert_eq!(spec.driver, "go.compile");
    }

    #[test]
    fn test_build_test_lib_spec_out_is_test_a() {
        let spec = build_test_lib_spec(
            mk_addr("pkg", "build_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            &[],
            None,
            &[],
            &[],
            V,
            "",
        );
        let out = match spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        let files = match out.get("a").unwrap() {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        let fname = match &files[0] {
            Value::String(s) => s,
            _ => panic!("expected string"),
        };
        assert!(
            fname.ends_with("_test.a"),
            "test lib output must end with _test.a: {}",
            fname
        );
    }

    #[test]
    fn test_build_test_lib_spec_run_uses_compile() {
        let spec = build_test_lib_spec(
            mk_addr("pkg", "build_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            &[],
            None,
            &[],
            &[],
            V,
            "",
        );
        assert_eq!(spec.driver, "go.compile");
        assert_eq!(
            crate::plugingo::driver_compile::test_support::cfg_str(&spec, "p_flag"),
            "example.com/pkg"
        );
    }

    // ---- build_xtest_lib_spec ----

    #[test]
    fn test_build_xtest_lib_spec_out_is_xtest_a() {
        let spec = build_xtest_lib_spec(
            mk_addr("pkg", "build_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            None,
            &[],
            &[],
            V,
            "",
        );
        let out = match spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        let files = match out.get("a").unwrap() {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        let fname = match &files[0] {
            Value::String(s) => s,
            _ => panic!("expected string"),
        };
        assert!(
            fname.ends_with("_xtest.a"),
            "xtest lib output must end with _xtest.a: {}",
            fname
        );
    }

    #[test]
    fn test_build_xtest_lib_spec_uses_xtest_import_path() {
        let spec = build_xtest_lib_spec(
            mk_addr("pkg", "build_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            None,
            &[],
            &[],
            V,
            "",
        );
        assert_eq!(
            crate::plugingo::driver_compile::test_support::cfg_str(&spec, "p_flag"),
            "example.com/pkg_test"
        );
    }

    // ---- build_testmain_lib_spec ----

    #[test]
    fn test_build_testmain_lib_spec_out_is_testmain_main_a() {
        let testmain_src = pluginfs::file_addr("pkg/testmain.go");
        let spec = build_testmain_lib_spec(
            mk_addr("pkg", "build_testmain_lib"),
            &test_factors(),
            &testmain_src,
            &[],
            V,
            "",
        );
        let out = match spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        let files = match out.get("a").unwrap() {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        let fname = match &files[0] {
            Value::String(s) => s,
            _ => panic!("expected string"),
        };
        assert_eq!(fname, "testmain_main.a");
    }

    #[test]
    fn test_build_testmain_lib_spec_uses_p_main() {
        let testmain_src = pluginfs::file_addr("pkg/testmain.go");
        let spec = build_testmain_lib_spec(
            mk_addr("pkg", "build_testmain_lib"),
            &test_factors(),
            &testmain_src,
            &[],
            V,
            "",
        );
        assert_eq!(
            crate::plugingo::driver_compile::test_support::cfg_str(&spec, "p_flag"),
            "main"
        );
    }

    // ---- build_test_spec ----

    #[test]
    fn test_build_test_spec_driver_is_bash() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        );
        assert_eq!(spec.driver, "bash");
    }

    #[test]
    fn test_build_test_spec_out_has_bin_group() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        );
        let out = match spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        assert!(
            out.contains_key("bin"),
            "build_test out must have 'bin' group"
        );
    }

    #[test]
    fn test_build_test_spec_run_uses_tool_link() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        );
        let run = run_str(&spec);
        assert!(
            run.contains("tool link"),
            "build_test run must use go tool link: {run}"
        );
        assert!(
            !run.contains("test -c"),
            "build_test run must NOT use go test -c: {run}"
        );
    }

    // The test binary links from the same archives as the `build` binary, so its
    // buildmode must track the variant too — a `pie` link over `exe`-compiled
    // archives (or the reverse) is a link failure, not a slower test.
    #[test]
    fn test_build_test_spec_link_follows_the_variant_buildmode() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let exe = run_str(&build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        ));
        assert!(exe.contains("-buildmode=exe"), "{exe}");

        let pie = run_str(&build_test_spec(
            mk_addr("pkg", "build_test"),
            &Factors {
                buildmode: crate::plugingo::factors::BuildMode::Pie,
                ..test_factors()
            },
            &testmain_lib,
            &[],
            V,
        ));
        assert!(pie.contains("-buildmode=pie"), "{pie}");
    }

    // `testing.Testing()` is true only when the link sets `testing.testBinary`,
    // which `go test` does and a bare `go tool link` does not. It must come after
    // the variant's ldflags so a variant cannot switch it off.
    #[test]
    fn test_build_test_spec_link_marks_the_binary_as_a_test() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let run = run_str(&build_test_spec(
            mk_addr("pkg", "build_test"),
            &Factors {
                ldflags: vec!["-X".to_string(), "main.v=1".to_string()],
                ..test_factors()
            },
            &testmain_lib,
            &[],
            V,
        ));
        assert!(
            run.contains("-X main.v=1 -X testing.testBinary=1 -o test_binary"),
            "{run}"
        );
    }

    #[test]
    fn test_build_test_spec_env_pins_cgo_disabled() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        );
        let env = match spec.config.get("env").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        assert!(
            matches!(env.get("CGO_ENABLED"), Some(Value::String(s)) if s == "0"),
            "link env must pin CGO_ENABLED=0 in the hashed map: {:?}",
            env.get("CGO_ENABLED")
        );
    }

    #[test]
    fn test_build_test_lib_spec_carries_go_version() {
        // CGO/GOTOOLCHAIN are pinned inside the go_compile driver now; cache
        // correctness rides on the hashed go_version in the spec.
        let spec = build_test_lib_spec(
            mk_addr("pkg", "build_test_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            &[],
            None,
            &[],
            &[],
            V,
            "",
        );
        assert_eq!(spec.driver, "go.compile");
        assert_eq!(
            crate::plugingo::driver_compile::test_support::cfg_str(&spec, "go_version"),
            V
        );
    }

    #[test]
    fn test_build_test_spec_deps_has_testmain() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        assert!(
            deps.contains_key("testmain"),
            "deps must have testmain group: {:?}",
            deps.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_build_test_spec_uses_hermetic_sdk() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        assert!(
            deps.contains_key(crate::plugingo::addr_util::GO_SDK_DEP_GROUP),
            "test link must dep on the hermetic SDK: {:?}",
            deps.keys().collect::<Vec<_>>()
        );
        assert!(
            !spec.config.contains_key("tools"),
            "no host go tool should be referenced"
        );
        let run = run_str(&spec);
        assert!(
            run.contains("\"$GO\""),
            "must link with hermetic $GO: {run}"
        );
    }

    // ---- test_spec ----

    fn query_addr(pkg: &str) -> Addr {
        hplugin_query::pluginquery::query_addr(&format!("//{pkg} && label(go_test_data)"), "", &[])
    }

    #[test]
    fn test_test_spec_deps_on_build_test() {
        let build_addr = mk_addr("mypkg", "build_test");
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            build_addr.clone(),
            &query_addr("mypkg"),
            &TestEnv::default(),
            false,
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m.clone(),
            _ => panic!(),
        };
        assert!(deps.contains_key("bin"));
        let bin_dep = match deps.get("bin").unwrap() {
            Value::List(v) => v.clone(),
            _ => panic!(),
        };
        assert!(matches!(&bin_dep[0], Value::String(s) if s.contains("build_test")));
    }

    #[test]
    fn test_test_spec_driver_is_exec() {
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &TestEnv::default(),
            false,
        );
        assert_eq!(spec.driver, "exec");
        let run = match spec.config.get("run").expect("run present") {
            Value::List(v) => v.clone(),
            other => panic!("run must be a list for exec driver: {other:?}"),
        };
        let argv: Vec<String> = run
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                other => panic!("argv element must be string: {other:?}"),
            })
            .collect();
        assert_eq!(
            argv,
            vec!["./test_binary".to_string(), "-test.v".to_string()]
        );
    }

    #[test]
    fn test_test_spec_omits_env_keys_when_test_env_empty() {
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &TestEnv::default(),
            false,
        );
        assert!(!spec.config.contains_key("env"));
        assert!(!spec.config.contains_key("runtime_env"));
        assert!(!spec.config.contains_key("pass_env"));
        assert!(!spec.config.contains_key("runtime_pass_env"));
    }

    #[test]
    fn test_test_spec_plumbs_all_env_knobs() {
        let test_env = TestEnv {
            runner: None,
            env: BTreeMap::from([("FOO".to_string(), "1".to_string())]),
            runtime_env: BTreeMap::from([("BAR".to_string(), "2".to_string())]),
            pass_env: vec!["HOME".to_string()],
            runtime_pass_env: vec!["PATH".to_string()],
            pre_run: Vec::new(),
            resources: None,
        };
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &test_env,
            false,
        );

        let env = match spec.config.get("env").expect("env present") {
            Value::Map(m) => m.clone(),
            _ => panic!("env must be a map"),
        };
        assert!(matches!(env.get("FOO"), Some(Value::String(s)) if s == "1"));

        let renv = match spec.config.get("runtime_env").expect("runtime_env present") {
            Value::Map(m) => m.clone(),
            _ => panic!("runtime_env must be a map"),
        };
        assert!(matches!(renv.get("BAR"), Some(Value::String(s)) if s == "2"));

        let pass = match spec.config.get("pass_env").expect("pass_env present") {
            Value::List(v) => v.clone(),
            _ => panic!("pass_env must be a list"),
        };
        assert!(matches!(&pass[0], Value::String(s) if s == "HOME"));

        let rpass = match spec
            .config
            .get("runtime_pass_env")
            .expect("runtime_pass_env present")
        {
            Value::List(v) => v.clone(),
            _ => panic!("runtime_pass_env must be a list"),
        };
        assert!(matches!(&rpass[0], Value::String(s) if s == "PATH"));
    }

    #[test]
    fn test_build_test_lib_spec_has_go_build_label() {
        let spec = build_test_lib_spec(
            mk_addr("pkg", "build_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            &[],
            None,
            &[],
            &[],
            V,
            "",
        );
        assert!(
            spec.labels.contains(&"go-build".to_string()),
            "build_test_lib spec must carry go-build label: {:?}",
            spec.labels
        );
    }

    #[test]
    fn test_build_xtest_lib_spec_has_go_build_label() {
        let spec = build_xtest_lib_spec(
            mk_addr("pkg", "build_xtest_lib"),
            "example.com/pkg",
            "mypkg",
            &test_factors(),
            &[],
            &src_addrs("pkg"),
            None,
            &[],
            &[],
            V,
            "",
        );
        assert!(
            spec.labels.contains(&"go-build".to_string()),
            "build_xtest_lib spec must carry go-build label: {:?}",
            spec.labels
        );
    }

    #[test]
    fn test_build_testmain_lib_spec_has_go_build_label() {
        let spec = build_testmain_lib_spec(
            mk_addr("pkg", "build_testmain_lib"),
            &test_factors(),
            &mk_addr("pkg", "_testmain_src"),
            &[],
            V,
            "",
        );
        assert!(
            spec.labels.contains(&"go-build".to_string()),
            "build_testmain_lib spec must carry go-build label: {:?}",
            spec.labels
        );
    }

    #[test]
    fn test_test_spec_has_test_labels() {
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &TestEnv::default(),
            false,
        );
        assert!(spec.labels.contains(&"test".to_string()));
        assert!(spec.labels.contains(&"go-test".to_string()));
    }

    #[test]
    fn test_test_spec_data_group_is_query_addr() {
        let qa = query_addr("mypkg");
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &qa,
            &TestEnv::default(),
            false,
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m.clone(),
            _ => panic!(),
        };
        let data_dep = match deps.get("data").expect("data group present") {
            Value::List(v) => v.clone(),
            _ => panic!("data group must be a list"),
        };
        assert_eq!(data_dep.len(), 1);
        let s = match &data_dep[0] {
            Value::String(s) => s.clone(),
            _ => panic!("expected string"),
        };
        assert!(
            s.contains("@heph/query"),
            "data dep must be query addr: {s}"
        );
        assert!(
            s.contains("label(go_test_data)"),
            "must filter by label: {s}"
        );
        assert!(s.contains("//mypkg"), "must filter by package: {s}");
        assert_eq!(s, qa.format());
    }

    /// The runner reaches the generated target as the exec driver's own
    /// `runner` field. That is the whole reason `runner` lives on that driver:
    /// the Go side is a pass-through, and gets the hashing for free.
    #[test]
    fn test_test_spec_passes_the_runner_through() {
        let test_env = TestEnv {
            runner: Some("//tools/devenv:runner".to_string()),
            ..TestEnv::default()
        };
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &test_env,
            false,
        );
        assert_eq!(
            spec.config.get("runner"),
            Some(&Value::String("//tools/devenv:runner".to_string()))
        );
    }

    /// Omitted when unset. An always-present key would change the spec — and so
    /// the cache fingerprint — of every existing test target in every
    /// workspace, for a feature nobody enabled.
    #[test]
    fn test_test_spec_omits_the_runner_when_unset() {
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &TestEnv::default(),
            false,
        );
        assert!(!spec.config.contains_key("runner"));
    }

    #[test]
    fn test_test_spec_pre_run_switches_to_bash() {
        let test_env = TestEnv {
            pre_run: vec![
                "export FOO=bar".to_string(),
                "mkdir -p ./scratch".to_string(),
            ],
            ..TestEnv::default()
        };
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &test_env,
            false,
        );
        assert_eq!(spec.driver, "bash");
        let lines: Vec<String> = match spec.config.get("run").expect("run present") {
            Value::List(v) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("run line must be string: {other:?}"),
                })
                .collect(),
            other => panic!("run must be a list: {other:?}"),
        };
        // pre_run lines come first, in order, then the test binary invocation.
        assert_eq!(
            lines,
            vec![
                "export FOO=bar".to_string(),
                "mkdir -p ./scratch".to_string(),
                "./test_binary -test.v".to_string(),
            ]
        );
    }

    // ---- race ----

    fn race_factors(goos: &str) -> Factors {
        Factors {
            goos: goos.into(),
            goarch: "arm64".into(),
            race: true,
            ..Default::default()
        }
    }

    fn link_spec(factors: &Factors) -> TargetSpec {
        build_test_spec(
            mk_addr("pkg", "build_test"),
            factors,
            &mk_addr("pkg", "build_testmain_lib"),
            &[],
            V,
        )
    }

    /// The linker needs `-race` to pull the TSan runtime in and lay the binary
    /// out for it.
    #[test]
    fn race_link_passes_race_flag() {
        assert!(run_str(&link_spec(&race_factors("darwin"))).contains(" -race"));
        assert!(!run_str(&link_spec(&test_factors())).contains("-race"));
    }

    // The linux "race cannot be PIE" override is applied once, at variant
    // resolution, so this link script just spells out whatever buildmode it is
    // handed. It is tested where the decision is made — `BuildMode::for_race`,
    // and `variant::resolve` for the integration.

    /// darwin supports pie+race, so a variant that asked for `pie` keeps it —
    /// the override is linux-only, not "race means exe".
    #[test]
    fn darwin_race_link_keeps_a_requested_pie() {
        let factors = Factors {
            buildmode: crate::plugingo::factors::BuildMode::Pie,
            ..race_factors("darwin")
        };
        let run = run_str(&link_spec(&factors));
        assert!(run.contains("-buildmode=pie"), "{run}");
        assert!(run.contains(" -race"), "{run}");
    }

    /// And a race build still honours the default (`exe`) rather than forcing
    /// anything of its own — on darwin as much as on linux.
    #[test]
    fn race_link_honours_the_default_buildmode() {
        for goos in ["linux", "darwin"] {
            let run = run_str(&link_spec(&race_factors(goos)));
            assert!(run.contains("-buildmode=exe"), "{goos}: {run}");
        }
    }

    /// linux race enables cgo (for `runtime/race`), and the value lives in the
    /// hashed `env` so a stale non-cgo link can't be served from cache.
    #[test]
    fn race_link_env_tracks_cgo() {
        let cgo = |f: &Factors| match link_spec(f).config.get("env").unwrap() {
            Value::Map(m) => match m.get("CGO_ENABLED") {
                Some(Value::String(s)) => s.clone(),
                other => panic!("expected CGO_ENABLED string: {other:?}"),
            },
            other => panic!("expected env map: {other:?}"),
        };
        assert_eq!(cgo(&race_factors("linux")), "1");
        assert_eq!(cgo(&race_factors("darwin")), "0");
        assert_eq!(cgo(&test_factors()), "0");
    }

    /// A race run target is labelled apart from the ordinary suite. `label(test)`
    /// must keep meaning "the fast tests" — a race build is several times slower
    /// to produce and to run, so `//...` must not silently double every test.
    #[test]
    fn race_test_spec_is_labelled_separately() {
        let racy = test_spec(
            mk_addr("mypkg", "test_race"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &TestEnv::default(),
            true,
        );
        assert!(racy.labels.contains(&"test-race".to_string()));
        assert!(racy.labels.contains(&"go-test-race".to_string()));
        assert!(
            !racy.labels.contains(&"test".to_string()),
            "a race target must not join the ordinary test suite: {:?}",
            racy.labels
        );
    }

    #[test]
    fn test_test_spec_empty_pre_run_stays_exec() {
        let spec = test_spec(
            mk_addr("mypkg", "test"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &TestEnv::default(),
            false,
        );
        assert_eq!(spec.driver, "exec");
    }

    // ---- IDE companions ----

    fn companion(name: &str) -> Companion {
        Companion::from_name(name).expect("a companion name")
    }

    fn run_list(spec: &TargetSpec) -> Vec<String> {
        match spec.config.get("run") {
            Some(Value::List(v)) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("run entry not a string: {other:?}"),
                })
                .collect(),
            other => panic!("run is not a list: {other:?}"),
        }
    }

    fn full_env() -> TestEnv {
        TestEnv {
            env: BTreeMap::from([
                ("A".to_string(), "env".to_string()),
                ("B".to_string(), "env".to_string()),
            ]),
            runtime_env: BTreeMap::from([("B".to_string(), "runtime".to_string())]),
            pass_env: vec!["HOME".to_string()],
            runtime_pass_env: vec!["TERM".to_string()],
            runner: Some("//tools:runner".to_string()),
            resources: Some(Value::Map(HashMap::from([(
                "cpu".to_string(),
                Value::Int(2),
            )]))),
            pre_run: vec![],
        }
    }

    #[test]
    fn companion_names_map_to_their_binary() {
        for (name, action, build) in [
            ("test_run", CompanionAction::Run, "build_test"),
            ("test_debug", CompanionAction::Debug, "build_test"),
            ("xtest_run", CompanionAction::Run, "build_xtest"),
            ("xtest_debug", CompanionAction::Debug, "build_xtest"),
        ] {
            let c = companion(name);
            assert_eq!(c.action, action, "{name}");
            assert_eq!(c.build_name(), build, "{name}");
        }
        assert_eq!(
            COMPANION_NAMES
                .iter()
                .filter(|n| Companion::from_name(n).is_some())
                .count(),
            4
        );
        for name in ["test", "xtest", "test_race", "test_run_x", ""] {
            assert_eq!(Companion::from_name(name), None, "{name}");
        }
    }

    /// An entrypoint refuses `out`, `pass_env`, `runtime_pass_env`,
    /// `runtime_env`, `resources` and `runner`: a companion carries none of
    /// them, `runtime_env` laid over `env` instead, and the test's data deps.
    #[test]
    fn companion_spec_copies_env_and_deps_and_drops_what_entrypoints_refuse() {
        let spec = companion_spec(
            mk_addr("mypkg", "test_run"),
            companion("test_run"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &full_env(),
        );
        assert_eq!(spec.driver, "exec");
        assert_eq!(spec.labels, vec!["ide".to_string()]);
        for refused in [
            "out",
            "pass_env",
            "runtime_pass_env",
            "runtime_env",
            "resources",
            "runner",
            "cache",
        ] {
            assert!(
                !spec.config.contains_key(refused),
                "`{refused}` reached a companion: {:?}",
                spec.config.get(refused)
            );
        }
        assert_eq!(spec.config.get("entrypoint"), Some(&Value::Bool(true)));
        assert_eq!(spec.config.get("args"), Some(&Value::Bool(true)));
        assert_eq!(
            spec.config.get("workdir"),
            Some(&Value::String("sandbox".to_string()))
        );
        let Some(Value::Map(env)) = spec.config.get("env") else {
            panic!("env: {:?}", spec.config.get("env"));
        };
        assert_eq!(env.get("A"), Some(&Value::String("env".to_string())));
        assert_eq!(
            env.get("B"),
            Some(&Value::String("runtime".to_string())),
            "runtime_env wins over env"
        );
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("deps: {:?}", spec.config.get("deps"));
        };
        assert_eq!(
            deps.get("bin"),
            Some(&Value::List(vec![Value::String(
                mk_addr("mypkg", "build_test").format()
            )]))
        );
        assert_eq!(
            deps.get("data"),
            Some(&Value::List(vec![Value::String(
                query_addr("mypkg").format()
            )]))
        );
        assert_eq!(run_list(&spec), ["./test_binary", "-test.v"]);
    }

    #[test]
    fn companion_spec_without_env_has_no_env_key() {
        let spec = companion_spec(
            mk_addr("mypkg", "xtest_run"),
            companion("xtest_run"),
            mk_addr("mypkg", "build_xtest"),
            &query_addr("mypkg"),
            &TestEnv::default(),
        );
        assert!(!spec.config.contains_key("env"));
    }

    /// delve is named through `${src://…}` only: no `deps` entry, so a
    /// `test_run` never builds it.
    #[test]
    fn debug_companion_runs_the_binary_under_delve() {
        let spec = companion_spec(
            mk_addr("mypkg", "test_debug"),
            companion("test_debug"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &TestEnv::default(),
        );
        assert_eq!(spec.driver, "exec");
        assert_eq!(
            run_list(&spec),
            [
                // A literal: the argument of `${src:…}` is the whole address,
                // its `//` included, and a `format!` mirroring the code once
                // let `${src:////@heph…}` through.
                "${src://@heph/go/dlv/v1.27.2:dlv}",
                "exec",
                "--headless",
                "--api-version=2",
                "--accept-multiclient",
                "./test_binary",
            ]
        );
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("deps: {:?}", spec.config.get("deps"));
        };
        let mut groups: Vec<&String> = deps.keys().collect();
        groups.sort();
        assert_eq!(groups, ["bin", "data"]);
    }

    /// Under `pre_run` a companion is a bash script, and the caller's args
    /// reach it only through a literal `"$@"`.
    #[test]
    fn pre_run_puts_companions_on_bash_with_the_callers_args() {
        let env = TestEnv {
            pre_run: vec!["export X=1".to_string()],
            ..TestEnv::default()
        };
        let run = companion_spec(
            mk_addr("mypkg", "test_run"),
            companion("test_run"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &env,
        );
        assert_eq!(run.driver, "bash");
        assert_eq!(
            run_str(&run),
            "export X=1\n\"./test_binary\" -test.v \"$@\""
        );
        let debug = companion_spec(
            mk_addr("mypkg", "test_debug"),
            companion("test_debug"),
            mk_addr("mypkg", "build_test"),
            &query_addr("mypkg"),
            &env,
        );
        assert_eq!(debug.driver, "bash");
        assert_eq!(
            run_str(&debug),
            "export X=1\n\"${src://@heph/go/dlv/v1.27.2:dlv}\" exec --headless \
             --api-version=2 --accept-multiclient ./test_binary \"$@\""
        );
    }

    fn source_entry(a: &Annotations) -> Vec<hannotations::SourceEntry> {
        assert_eq!(
            a.keys().collect::<Vec<_>>(),
            [hannotations::SOURCE_KEY],
            "only heph.source"
        );
        hannotations::check_annotations(a, hannotations::Mode::Strict)
            .expect("plugin-go's annotations pass the strict schema");
        let mut warnings = Vec::new();
        let entries = hannotations::parse_source(
            a.get(hannotations::SOURCE_KEY).expect("heph.source"),
            hannotations::Mode::Strict,
            &mut warnings,
        )
        .expect("parses");
        assert!(warnings.is_empty(), "{warnings:?}");
        entries
    }

    #[test]
    fn test_annotations_name_the_test_files_escaped() {
        let files = vec!["a_test.go".to_string(), "b[1]_test.go".to_string()];
        let a = test_annotations(&files);
        let entries = source_entry(&a);
        assert_eq!(entries.len(), 1);
        let Some(Value::Map(m)) = a.get(hannotations::SOURCE_KEY) else {
            panic!("{a:?}");
        };
        assert_eq!(m.get("action"), Some(&Value::String("test".to_string())));
        assert_eq!(
            m.get("label"),
            Some(&Value::String("test package".to_string()))
        );
        assert_eq!(
            m.get("files"),
            Some(&Value::List(vec![
                Value::String("a_test.go".to_string()),
                Value::String(wax::escape("b[1]_test.go").into_owned()),
            ]))
        );
        assert!(!m.contains_key("symbols") && !m.contains_key("args"));
    }

    #[test]
    fn companion_annotations_pass_the_strict_schema() {
        let files = vec!["a_test.go".to_string()];
        for name in COMPANION_NAMES {
            let a = companion_annotations(companion(name), &files, &[]);
            let entries = source_entry(&a);
            assert_eq!(entries.len(), 1, "{name}");
            let Some(Value::Map(m)) = a.get(hannotations::SOURCE_KEY) else {
                panic!("{a:?}");
            };
            let Some(Value::Map(symbols)) = m.get("symbols") else {
                panic!("{name}: symbols: {m:?}");
            };
            assert_eq!(
                symbols.get("pattern"),
                Some(&Value::String(TEST_FUNC_PATTERN.to_string())),
                "{name}"
            );
            let debug =
                Companion::from_name(name).map(|c| c.action) == Some(CompanionAction::Debug);
            assert_eq!(m.contains_key("debug"), debug, "{name}");
            assert_eq!(
                m.get("action"),
                Some(&Value::String(
                    if debug { "debug" } else { "test" }.to_string()
                )),
                "{name}"
            );
        }
    }

    /// Each suite with a runner adds a symbols-only entry after the
    /// companion's own, in the order given, over the same files: its methods'
    /// pattern, a label naming the suite, and the runner filtered by
    /// `-testify.m`; under `debug`, delve's `--listen` first, as the
    /// companion's own symbol row has it.
    #[test]
    fn suite_entries_follow_the_companions_own() {
        let files = vec!["a_test.go".to_string(), "b[1]_test.go".to_string()];
        let suites = [
            SuiteRunner {
                suite: "ASuite".to_string(),
                runner: "TestA".to_string(),
            },
            SuiteRunner {
                suite: "BSuite".to_string(),
                runner: "TestB".to_string(),
            },
        ];
        let s = |v: &[&str]| -> Vec<Value> {
            v.iter().map(|s| Value::String((*s).to_string())).collect()
        };
        for name in COMPANION_NAMES {
            let a = companion_annotations(companion(name), &files, &suites);
            let entries = source_entry(&a);
            assert_eq!(entries.len(), 3, "{name}");
            let Some(Value::List(raw)) = a.get(hannotations::SOURCE_KEY) else {
                panic!("{name}: {a:?}");
            };
            let mut it = entries.iter().zip(raw);
            let Some((own, _)) = it.next() else {
                panic!("{name}: no entry");
            };
            assert_eq!(own.scope, hannotations::Scope::Both, "{name}");
            let debug =
                Companion::from_name(name).map(|c| c.action) == Some(CompanionAction::Debug);
            let verb = if debug { "debug" } else { "run" };
            for ((entry, raw), suite) in it.zip(&suites) {
                assert_eq!(entry.scope, hannotations::Scope::Symbols, "{name}");
                assert_eq!(entry.action, own.action, "{name}");
                assert_eq!(entry.files, own.files, "{name}");
                assert_eq!(entry.debug.is_some(), debug, "{name}");
                assert_eq!(
                    entry.symbol_label(),
                    format!("{verb} ({})", suite.suite),
                    "{name}"
                );
                let Some(symbols) = &entry.symbols else {
                    panic!("{name}: no symbols");
                };
                assert_eq!(
                    symbols.pattern_source,
                    testify::method_pattern(&suite.suite),
                    "{name}"
                );
                let Value::Map(raw) = raw else {
                    panic!("{name}: {raw:?}");
                };
                let Some(Value::Map(raw_symbols)) = raw.get("symbols") else {
                    panic!("{name}: {raw:?}");
                };
                let run = format!("^{}$", suite.runner);
                let filter = ["-test.run", &run, "-testify.m", "^{symbol_re}$"];
                let want: Vec<&str> = if debug {
                    ["--listen=127.0.0.1:{port}", "--"]
                        .into_iter()
                        .chain(filter)
                        .collect()
                } else {
                    filter.to_vec()
                };
                assert_eq!(
                    raw_symbols.get("args"),
                    Some(&Value::List(s(&want))),
                    "{name}"
                );
                assert!(!raw.contains_key("args"), "{name}: no file row args");
            }
        }
    }

    /// The symbol pattern finds what `go test -run` can name, and nothing
    /// that merely starts with `Test`.
    #[test]
    fn test_func_pattern_matches_test_functions_only() {
        // The resolver's own compile, so the pattern holds under its limits.
        let re = hannotations::compile_pattern(TEST_FUNC_PATTERN).expect("compiles");
        let name = |line: &str| {
            re.captures(line)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
        };
        let cases: &[(&str, Option<&str>)] = &[
            ("func TestAdd(t *testing.T) {", Some("TestAdd")),
            ("func Test(t *testing.T) {", Some("Test")),
            ("func Test_x(t *testing.T) {", Some("Test_x")),
            ("func Test1(t *testing.T) {", Some("Test1")),
            // `go test`'s rule is "not lowercase", so a non-ASCII capital is one.
            ("func TestÉtat(t *testing.T) {", Some("TestÉtat")),
            ("func Test_(_ *testing.T) {", Some("Test_")),
            ("func FuzzParse(f *testing.F) {", Some("FuzzParse")),
            ("func Fuzz(f *testing.F) {", Some("Fuzz")),
            // `-test.run` runs neither of these.
            ("func TestMain(m *testing.M) {", None),
            ("func BenchmarkX(b *testing.B) {", None),
            // Lowercase after the prefix: not a test to `go test`.
            ("func Testing(t *testing.T) {", None),
            ("func Testify(t *testing.T) {", None),
            ("func Testétat(t *testing.T) {", None),
            ("func Fuzzy(f *testing.F) {", None),
            // Helpers: no `*testing.T` alone, a generic, more parameters.
            ("func TestHelper(t testing.TB) {", None),
            ("func TestGen[T any](t *testing.T) {", None),
            ("func TestTwo(t *testing.T, n int) {", None),
            ("func TestNone() {", None),
            ("func helperTest(t *testing.T) {", None),
            ("\tfunc TestIndented(t *testing.T) {", None),
            ("func (s *S) TestMethod(t *testing.T) {", None),
            ("// func TestCommented(t *testing.T) {", None),
            ("", None),
        ];
        for (line, want) in cases {
            assert_eq!(name(line).as_deref(), *want, "{line:?}");
        }
    }
}
