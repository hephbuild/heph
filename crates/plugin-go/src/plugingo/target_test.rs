use crate::plugingo::addr_util::to_run_value;
use crate::plugingo::driver_compile::{CompileParams, build_compile_spec};
use crate::plugingo::driver_link::{LinkMain, LinkParams, build_link_spec};
use crate::plugingo::factors::Factors;
use crate::plugingo::listed;
use crate::plugingo::pkg_analysis::GoModule;
use crate::plugingo::test_gen::{GenRun, XTEST_BINARY_FILE};
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::TargetSpec;
use std::collections::{BTreeMap, BTreeSet, HashMap};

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
    /// It reaches the generated target as the exec driver's own `runner` field.
    /// It is a hashed dependency there, so changing the environment re-keys the
    /// test.
    pub runner: Option<String>,
    /// What the run target reserves from the engine's pools, as the
    /// `resources` value of `target()`: the applicable states merged per pool,
    /// shallow to deep. The value is raw here. The provider checks its shape
    /// with [`hplugin::driver::Resources::from_value`] against the run target's
    /// addr before it reaches a spec. Exec's `parse` then moves it onto the def,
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
    module: Option<&GoModule>,
) -> TargetSpec {
    build_compile_spec(CompileParams {
        addr,
        p_flag,
        out_file,
        factors,
        go_version,
        go_module,
        module,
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
    module: Option<&GoModule>,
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
        module,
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
    module: Option<&GoModule>,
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
        module,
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
    module: Option<&GoModule>,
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
        module,
    )
}

/// Link the test binary with `go tool link`.
///
/// Depends on the testmain lib (as main package) plus a flat list of lib
/// archives, one per importpath needed by the link. The caller must build
/// `all_libs` so that each importpath appears exactly once.
///
/// The internal tests and the xtests are linked as two separate binaries, so
/// that one importcfg never needs two archives of the same package:
/// - internal bin: P → build_test_lib, transitive(P.imports ∪ P.test_imports) → build_lib
/// - xtest bin:    P → build_test_lib when P has in-package tests and nothing
///   the xtest imports imports P, else build_lib; P_test → build_xtest_lib,
///   transitive(P.xtest_imports ∪ P.imports, ∪ P.test_imports with the test
///   lib) → build_lib
///
/// One binary for both would need every transitive importer of P compiled again
/// for each test, which fills the cache. Two binaries avoid that:
/// - Go itself rejects internal-test cycles, so the internal binary has no
///   transitive importer of P.
/// - An xtest that reaches an importer of P compiles against the normal P, so
///   the fingerprints of P agree. See `Provider::xtest_p_lib_name`.
///
/// Output: `test_binary`
pub fn build_test_spec(
    addr: Addr,
    factors: &Factors,
    testmain_lib_addr: &Addr,
    all_libs: &[(String, Addr)],
    go_version: &str,
) -> TargetSpec {
    // The buildmode must match what the archives were compiled under. For a
    // race build on linux, variant resolution already forced it to `exe`
    // (`BuildMode::for_race`). `-race` links the TSan runtime out of
    // `runtime/race.a`, which the caller put in `all_libs`.
    //
    // The test link takes only the variant's ldflags, unchanged: `link` state
    // is for a binary. In the debug tree they already end with
    // `-s=false -w=false` (`Factors::apply_debug_tree`, applied at variant
    // resolution), so the binary `test_debug` runs under delve keeps its DWARF.
    build_link_spec(LinkParams {
        addr,
        factors,
        go_version,
        main: LinkMain::Test {
            testmain_lib: testmain_lib_addr,
        },
        libs: all_libs,
        link_flags: &[],
        link_deps: &BTreeMap::new(),
    })
}

/// The `test` target: runs the linked test binary, over a [`TestRunBase`] the
/// caller shares with the binary's entrypoint families.
///
/// `test_env.pre_run` carries shell lines from the package's
/// `test = {"pre_run": [...]}` provider state. When empty, the target uses the
/// `exec` driver and runs the test binary as a literal argv. When non-empty, it
/// switches to the `bash` driver so the `pre_run` lines execute (as shell)
/// before the test binary.
pub fn test_spec_from(addr: Addr, base: &TestRunBase<'_>, race: bool) -> TargetSpec {
    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("run".to_string(), base.run(&["-test.v"], false));
    config.insert("deps".to_string(), base.deps());
    config.insert("out".to_string(), Value::Map(HashMap::new()));
    base.insert_env(&mut config);
    base.insert_runner_and_resources(&mut config);

    // A race target deliberately does not carry the generic `test`/`go-test`
    // labels. A race build is several times slower to produce and to run, so
    // `heph run 'label(test)'` (and CI built on it) must select only the
    // ordinary suite. `label(test-race)` selects the race tests, and
    // `label(test) || label(test-race)` selects both.
    let labels = listed::owned(if race {
        listed::TEST_RACE
    } else {
        listed::TEST
    });

    TargetSpec {
        addr,
        driver: base.driver().to_string(),
        config,
        labels,
        ..Default::default()
    }
}

/// The `test_gen` target: the run `base` describes with `gen` laid over it,
/// writing its files back into the tree.
///
/// `base` runs the package's internal test binary, or its external one when it
/// is the only one. `xtest_binary` is the external one of a package with both,
/// under its other name (see [`XTEST_BINARY_FILE`]).
pub(crate) fn test_gen_spec(
    addr: Addr,
    base: &TestRunBase<'_>,
    xtest_binary: Option<&Addr>,
    generated: &GenRun,
) -> TargetSpec {
    // In both maps: `env` puts it in the cache key, and `runtime_env` is laid
    // over what the host passes in, which could otherwise replace it unhashed.
    // The host's value would be replaced and still be in the key, so it is not
    // passed.
    let mut test_env = base.test_env.clone();
    test_env.env.extend(generated.env.clone());
    test_env.runtime_env.extend(generated.env.clone());
    test_env
        .pass_env
        .retain(|name| !generated.env.contains_key(name));
    let base = TestRunBase {
        build_test_addr: base.build_test_addr.clone(),
        data_query_addr: base.data_query_addr,
        test_env: &test_env,
    };

    let mut deps = base.dep_groups(xtest_binary);
    // The declared outputs as they are in the tree, so heph can refuse the
    // write-back when one changed while the tests ran.
    deps.insert(
        "gen".to_string(),
        Value::List(vec![Value::String(
            "//@heph/introspect:outputs".to_string(),
        )]),
    );
    let out = generated
        .out
        .iter()
        .map(|p| Value::String(p.output().to_string()))
        .collect();

    let mut config: HashMap<String, Value> = HashMap::from([
        (
            "run".to_string(),
            to_run_value(test_gen_script(
                &test_env.pre_run,
                &generated.dirs(),
                xtest_binary.is_some(),
            )),
        ),
        ("deps".to_string(), Value::Map(deps)),
        (
            "out".to_string(),
            Value::Map(HashMap::from([("gen".to_string(), Value::List(out))])),
        ),
        ("codegen".to_string(), Value::String("in_place".to_string())),
    ]);
    base.insert_env(&mut config);
    base.insert_runner_and_resources(&mut config);

    TargetSpec {
        addr,
        driver: listed::DRIVER_BASH.to_string(),
        config,
        labels: listed::owned(listed::TEST_GEN),
        ..Default::default()
    }
}

/// The bash lines of [`test_gen_spec`], under heph's `bash -u -e`.
///
/// `pre_run` first, in the sandbox `test` gives it, then the directories a
/// first file needs. With `both`, the second binary runs even if the first
/// failed, and a kill (128 and up) is the exit code whichever binary it hit:
/// heph writes nothing back then, as a file may be half-written.
fn test_gen_script(pre_run: &[String], dirs: &BTreeSet<String>, both: bool) -> Vec<String> {
    let mut lines = pre_run.to_vec();
    if !dirs.is_empty() {
        let mut mkdir = "mkdir -p".to_string();
        for dir in dirs {
            mkdir.push(' ');
            if dir.starts_with('-') {
                mkdir.push_str("./");
            }
            push_shell_word(&mut mkdir, dir);
        }
        lines.push(mkdir);
    }
    if !both {
        lines.push(format!("{TEST_BINARY} -test.v"));
        return lines;
    }
    lines.extend([
        "rc=0".to_string(),
        format!("{TEST_BINARY} -test.v || rc=$?"),
        "if [ $rc -ge 128 ]; then exit $rc; fi".to_string(),
        "xrc=0".to_string(),
        format!("./{XTEST_BINARY_FILE} -test.v || xrc=$?"),
        "if [ $xrc -ne 0 ]; then exit $xrc; fi".to_string(),
        "exit $rc".to_string(),
    ]);
    lines
}

/// The hidden target that re-exports `build_xtest`'s binary as
/// [`XTEST_BINARY_FILE`], copying nothing.
pub(crate) fn xtest_binary_spec(addr: Addr, build_xtest: &Addr) -> TargetSpec {
    let path = match addr.package.as_str() {
        "" => XTEST_BINARY_FILE.to_string(),
        pkg => format!("{pkg}/{XTEST_BINARY_FILE}"),
    };
    TargetSpec {
        addr,
        driver: hbuiltins::pluginrelocate::DRIVER_NAME.to_string(),
        config: HashMap::from([
            ("dep".to_string(), Value::String(build_xtest.format())),
            ("rename".to_string(), Value::String(path)),
        ]),
        ..Default::default()
    }
}

/// What every runner of one test binary is built from: the cached `test` /
/// `xtest` that CI runs, and the entrypoint families over the same binary
/// ([`crate::plugingo::target_attached`]). Both take their driver, deps and env from
/// here, so an entrypoint cannot drift from the target it stands in for.
#[derive(Debug)]
pub struct TestRunBase<'a> {
    /// `build_test` / `build_xtest`: its `test_binary` is staged next to the
    /// runner, as `./test_binary`.
    pub build_test_addr: Addr,
    /// A `@heph/query` addr selecting the sibling targets labeled
    /// `go_test_data`. The engine expands it lazily, so this provider does not
    /// scan the package itself.
    pub data_query_addr: &'a Addr,
    pub test_env: &'a TestEnv,
}

impl TestRunBase<'_> {
    /// `bash` when the package has a `pre_run`, so its lines run as shell
    /// first; `exec` otherwise.
    pub fn driver(&self) -> &'static str {
        listed::test_driver(!self.test_env.pre_run.is_empty())
    }

    /// `./test_binary` with `args`, every one of them [`Word::Fixed`]: see
    /// [`Self::command`].
    ///
    /// Both drivers run with cwd = the target's package dir, and the engine
    /// stages dep outputs at `<pkg>/<file>` under the sandbox's workspace. A
    /// runner is a sibling of `build_test` in the same package, so its
    /// `test_binary` lands next to it and `./test_binary` resolves regardless
    /// of package depth.
    pub fn run(&self, args: &[&str], caller_args: bool) -> Value {
        let words: Vec<Word<'_>> = std::iter::once(TEST_BINARY)
            .chain(args.iter().copied())
            .map(Word::Fixed)
            .collect();
        self.command(&words, caller_args).0
    }

    /// The `run` of a command of `words`, and the `env` entries it needs.
    ///
    /// Under exec, a literal argv: no shell reads it, and exec appends the
    /// caller's args itself.
    ///
    /// Under bash, the package's `pre_run` lines, then one line that holds:
    /// - a [`Word::Fixed`], single-quoted when it is not a plain word;
    /// - a [`Word::Param`] as `"$<var>"`, with its text moved into `env` under
    ///   `var`;
    /// - `"$@"` last, when the caller's args are passed on.
    ///
    /// The engine substitutes a param's value after the spec is built. Quoting
    /// it here would quote the reference, not the value, and a value holding a
    /// `'` would close the quote in the caller's shell. Read from the
    /// environment, it is one word whatever it holds.
    pub(crate) fn command(
        &self,
        words: &[Word<'_>],
        caller_args: bool,
    ) -> (Value, Vec<(&'static str, String)>) {
        if self.test_env.pre_run.is_empty() {
            let argv = words
                .iter()
                .map(|w| match w {
                    Word::Fixed(text) | Word::Param { text, .. } => Value::String(text.to_string()),
                })
                .collect();
            return (Value::List(argv), Vec::new());
        }
        // bash: each list element is one shell line, joined with `\n`.
        let mut line = String::new();
        let mut env = Vec::new();
        for w in words {
            if !line.is_empty() {
                line.push(' ');
            }
            match w {
                Word::Fixed(text) => push_shell_word(&mut line, text),
                Word::Param { var, text } => {
                    line.push_str("\"$");
                    line.push_str(var);
                    line.push('"');
                    env.push((*var, text.to_string()));
                }
            }
        }
        if caller_args {
            line.push_str(" \"$@\"");
        }
        let mut lines: Vec<String> = self.test_env.pre_run.clone();
        lines.push(line);
        (to_run_value(lines), env)
    }

    /// `bin`, the test binary, and `data`, the package's `go_test_data`.
    pub fn deps(&self) -> Value {
        Value::Map(self.dep_groups(None))
    }

    /// The groups of [`Self::deps`], with `second` as another binary in `bin`.
    fn dep_groups(&self, second: Option<&Addr>) -> HashMap<String, Value> {
        let bin = std::iter::once(&self.build_test_addr).chain(second);
        HashMap::from([
            (
                "bin".to_string(),
                Value::List(bin.map(|a| Value::String(a.format())).collect()),
            ),
            (
                "data".to_string(),
                Value::List(vec![Value::String(self.data_query_addr.format())]),
            ),
        ])
    }

    /// The package-scoped test env from provider_state. An empty knob is
    /// omitted, so a package that sets none keeps its cache key.
    pub fn insert_env(&self, config: &mut HashMap<String, Value>) {
        let test_env = self.test_env;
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
    }

    /// Omitted when unset, like every other key here. A field that is always
    /// present would change the spec, and so the cache key, of every test target
    /// that has no runner.
    fn insert_runner_and_resources(&self, config: &mut HashMap<String, Value>) {
        if let Some(runner) = &self.test_env.runner {
            config.insert("runner".to_string(), Value::String(runner.clone()));
        }
        if let Some(resources) = &self.test_env.resources {
            config.insert(
                hplugin::driver::Resources::CONFIG_KEY.to_string(),
                resources.clone(),
            );
        }
    }

    /// The same env for an entrypoint, which runs in the caller's environment
    /// and is never hashed: `env` with `runtime_env` laid over it, in one
    /// `env`. `pass_env` and `runtime_pass_env` are dropped, since the caller's
    /// whole environment is already there. Exec refuses both on an entrypoint,
    /// as it does `runtime_env`, `runner` and `resources`.
    ///
    /// `command_env`, what [`Self::command`] moved out of a bash line, is laid
    /// over both, so a package's env cannot replace a param's value.
    pub fn insert_entrypoint_env(
        &self,
        config: &mut HashMap<String, Value>,
        command_env: Vec<(&'static str, String)>,
    ) {
        let test_env = self.test_env;
        if test_env.env.is_empty() && test_env.runtime_env.is_empty() && command_env.is_empty() {
            return;
        }
        let merged: HashMap<String, Value> = test_env
            .env
            .iter()
            .chain(&test_env.runtime_env)
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .chain(
                command_env
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), Value::String(v))),
            )
            .collect();
        config.insert("env".to_string(), Value::Map(merged));
    }
}

/// The staged test binary, next to its runner (see [`TestRunBase::run`]).
pub(crate) const TEST_BINARY: &str = "./test_binary";

/// One word of a test runner's command, as [`TestRunBase::command`] renders
/// it for the target's driver.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Word<'a> {
    /// Text plugin-go wrote, a `${src:…}` reference at most: safe to quote.
    Fixed(&'a str),
    /// Text holding a `${param:…}` reference, whose value the engine
    /// substitutes later. Under bash it travels in the environment variable
    /// `var`, never in the shell line.
    Param { var: &'static str, text: &'a str },
}

/// `word` as one bash word: as is when it holds only characters bash never
/// reads specially, single-quoted otherwise (a `'` inside closes the quote,
/// escapes itself and reopens it).
fn push_shell_word(out: &mut String, word: &str) {
    let plain = !word.is_empty()
        && word.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'=' | b':' | b',')
        });
    if plain {
        out.push_str(word);
        return;
    }
    out.push('\'');
    for c in word.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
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
            None,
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
            None,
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
            None,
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
            None,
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
            None,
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
            None,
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
            None,
        );
        assert_eq!(
            crate::plugingo::driver_compile::test_support::cfg_str(&spec, "p_flag"),
            "main"
        );
    }

    // ---- build_test_spec ----

    fn cfg_strs(spec: &TargetSpec, key: &str) -> Vec<String> {
        match spec.config.get(key) {
            Some(Value::List(v)) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("{key} entry not a string: {other:?}"),
                })
                .collect(),
            other => panic!("{key} not a list: {other:?}"),
        }
    }

    fn cfg_bool(spec: &TargetSpec, key: &str) -> bool {
        match spec.config.get(key) {
            None => false,
            Some(Value::Bool(b)) => *b,
            other => panic!("{key} not a bool: {other:?}"),
        }
    }

    /// The test link is a `go.link` whose spec the driver parses: the testmain
    /// archive in `testmain`, every lib an importcfg entry in its lib group.
    #[tokio::test]
    async fn test_build_test_spec_is_a_go_link_the_driver_parses() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let libs = vec![
            (
                "example.com/pkg".to_string(),
                mk_addr("pkg", "build_test_lib"),
            ),
            ("fmt".to_string(), mk_addr("@heph/go/std/fmt", "build_lib")),
        ];
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &libs,
            V,
        );
        assert_eq!(spec.driver, listed::DRIVER_LINK);
        assert_eq!(
            cfg_strs(&spec, "import_paths"),
            ["example.com/pkg", "fmt"],
            "a test link's main is the testmain, so every lib is an importcfg entry"
        );
        assert!(
            matches!(spec.config.get("main_import_path"), Some(Value::String(s)) if s.is_empty())
        );
        crate::plugingo::driver_link::parse_for_test(spec)
            .await
            .expect("the go.link driver parses the test link spec");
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
        assert_eq!(
            out.get("bin"),
            Some(&Value::List(vec![Value::String("test_binary".to_string())])),
            "build_test out must be `bin` = test_binary"
        );
    }

    // The test binary links from the same archives as the `build` binary, so its
    // buildmode must follow the variant too. A `pie` link over `exe`-compiled
    // archives, or the reverse, fails.
    #[test]
    fn test_build_test_spec_link_follows_the_variant_buildmode() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let mode = |f: &Factors| match build_test_spec(
            mk_addr("pkg", "build_test"),
            f,
            &testmain_lib,
            &[],
            V,
        )
        .config
        .get("buildmode")
        {
            Some(Value::String(s)) => s.clone(),
            other => panic!("buildmode: {other:?}"),
        };
        assert_eq!(mode(&test_factors()), "exe");
        assert_eq!(
            mode(&Factors {
                buildmode: crate::plugingo::factors::BuildMode::Pie,
                ..test_factors()
            }),
            "pie"
        );
    }

    // `testing.Testing()` is true only when the link sets `testing.testBinary`,
    // which `go test` does and a bare `go tool link` does not. The driver puts
    // it after the flags (`driver_link`'s argv tests); the spec marks the link
    // as a test and carries the variant's ldflags, and nothing else, as flags.
    #[test]
    fn test_build_test_spec_link_marks_the_binary_as_a_test() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &Factors {
                ldflags: vec!["-X".to_string(), "main.v=1".to_string()],
                ..test_factors()
            },
            &testmain_lib,
            &[],
            V,
        );
        assert!(cfg_bool(&spec, "test_binary"));
        assert_eq!(cfg_strs(&spec, "flags"), ["-X", "main.v=1"]);
    }

    // `:test`'s link takes a stripping variant's ldflags as they are.
    // Overriding `-s`/`-w` there would move the key of every ordinary test link
    // under such a variant. Only the debug tree keeps DWARF, at variant
    // resolution (`Factors::apply_debug_tree`).
    #[test]
    fn test_build_test_spec_link_keeps_a_stripping_variants_ldflags() {
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &Factors {
                ldflags: ["-s", "-w", "-X", "main.v=1"].map(str::to_string).to_vec(),
                ..test_factors()
            },
            &mk_addr("pkg", "build_testmain_lib"),
            &[],
            V,
        );
        assert_eq!(cfg_strs(&spec, "flags"), ["-s", "-w", "-X", "main.v=1"]);
    }

    // A binary's link strips as the variant says, since that binary is what
    // ships.
    #[test]
    fn test_binary_link_still_strips() {
        let spec = build_link_spec(LinkParams {
            addr: mk_addr("cmd", "build"),
            factors: &Factors {
                ldflags: vec!["-s".to_string(), "-w".to_string()],
                ..test_factors()
            },
            go_version: V,
            main: LinkMain::Binary {
                import_path: "example.com/cmd",
                binary_name: "cmd".to_string(),
            },
            libs: &[],
            link_flags: &["-X".to_string(), "main.v=1".to_string()],
            link_deps: &BTreeMap::new(),
        });
        assert_eq!(cfg_strs(&spec, "flags"), ["-s", "-w", "-X", "main.v=1"]);
    }

    #[test]
    fn test_build_test_lib_spec_carries_go_version() {
        // The go_compile driver pins CGO/GOTOOLCHAIN itself, so the go_version
        // hashed from the spec is what separates the cache entries.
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
            None,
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
        assert_eq!(
            deps.get("testmain"),
            Some(&Value::List(vec![Value::String(
                "//pkg:build_testmain_lib|a".to_string()
            )])),
            "deps must have the testmain group: {:?}",
            deps.keys().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn the_test_link_stages_its_toolchain_as_the_tool_go() {
        let testmain_lib = mk_addr("pkg", "build_testmain_lib");
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &test_factors(),
            &testmain_lib,
            &[],
            V,
        );
        assert!(
            matches!(spec.config.get("go_version"), Some(Value::String(s)) if s == V),
            "the link names its toolchain: {:?}",
            spec.config.get("go_version")
        );
        let def = crate::plugingo::driver_link::parse_for_test(spec)
            .await
            .expect("parse");
        crate::plugingo::toolchain::tests::assert_declares_toolchain_tool(
            &def,
            &crate::plugingo::toolchain::toolchain_addr(V).format(),
        );
    }

    // ---- test_spec ----

    fn query_addr(pkg: &str) -> Addr {
        hplugin_query::pluginquery::query_addr(&format!("//{pkg} && label(go_test_data)"), "", &[])
    }

    /// [`test_spec_from`] over a base built from its parts.
    fn test_spec(
        addr: Addr,
        build_test_addr: Addr,
        data_query_addr: &Addr,
        test_env: &TestEnv,
        race: bool,
    ) -> TargetSpec {
        let base = TestRunBase {
            build_test_addr,
            data_query_addr,
            test_env,
        };
        test_spec_from(addr, &base, race)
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
            None,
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
            None,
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
            None,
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
    /// `runner` field, and that driver hashes it.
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

    /// A key that is always present would change the spec, and so the cache key,
    /// of every test target that has no runner.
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
        assert!(cfg_bool(&link_spec(&race_factors("darwin")), "race"));
        assert!(!cfg_bool(&link_spec(&test_factors()), "race"));
    }

    fn buildmode(spec: &TargetSpec) -> String {
        match spec.config.get("buildmode") {
            Some(Value::String(s)) => s.clone(),
            other => panic!("buildmode: {other:?}"),
        }
    }

    // On linux a race binary cannot be PIE. Variant resolution applies that
    // override once, so this link takes the buildmode it is given. The tests of
    // `BuildMode::for_race` and `variant::resolve` cover the override.

    /// darwin supports pie+race, so a variant that asked for `pie` keeps it.
    /// The override to `exe` is for linux only.
    #[test]
    fn darwin_race_link_keeps_a_requested_pie() {
        let factors = Factors {
            buildmode: crate::plugingo::factors::BuildMode::Pie,
            ..race_factors("darwin")
        };
        let spec = link_spec(&factors);
        assert_eq!(buildmode(&spec), "pie");
        assert!(cfg_bool(&spec, "race"));
    }

    /// A race build keeps the default buildmode (`exe`), on darwin and on linux.
    #[test]
    fn race_link_honours_the_default_buildmode() {
        for goos in ["linux", "darwin"] {
            assert_eq!(buildmode(&link_spec(&race_factors(goos))), "exe", "{goos}");
        }
    }

    /// linux race enables cgo (for `runtime/race`). The driver derives
    /// `CGO_ENABLED` from goos and race and hashes it, so the race link's def
    /// hash moves with race on linux.
    #[tokio::test]
    async fn race_link_def_hash_tracks_race() {
        let hash = async |f: &Factors| {
            crate::plugingo::driver_link::parse_for_test(link_spec(f))
                .await
                .expect("parse")
                .hash
        };
        let plain = Factors {
            race: false,
            ..race_factors("linux")
        };
        assert_ne!(hash(&race_factors("linux")).await, hash(&plain).await);
    }

    /// A race run target does not carry the labels of the ordinary suite. A race
    /// build is several times slower to produce and to run, so `label(test)`
    /// must not select it.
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

    /// Runs a [`test_gen_script`] as the `bash` driver does, in `dir`.
    fn run_gen_script(dir: &std::path::Path, lines: &[String]) -> std::process::Output {
        std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-o", "pipefail", "-u", "-e", "-c"])
            .arg(lines.join("\n"))
            .current_dir(dir)
            .output()
            .expect("bash runs")
    }

    fn fake_binary(dir: &std::path::Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        let script = format!("#!/usr/bin/env bash\necho {name} \"$@\" >> ran\n{body}\n");
        std::fs::write(&path, script).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn test_gen_reports_a_kill_over_a_failure() {
        let kill = "kill -9 $$";
        for (first, second, code, runs) in [
            ("exit 0", "exit 0", 0, 2),
            ("exit 1", "exit 0", 1, 2),
            ("exit 0", "exit 2", 2, 2),
            ("exit 1", "exit 2", 2, 2),
            ("exit 1", kill, 137, 2),
            (kill, "exit 0", 137, 1),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            fake_binary(dir.path(), "test_binary", first);
            fake_binary(dir.path(), XTEST_BINARY_FILE, second);
            let out = run_gen_script(dir.path(), &test_gen_script(&[], &BTreeSet::new(), true));
            assert_eq!(out.status.code(), Some(code), "{first} / {second}: {out:?}");
            let ran = std::fs::read_to_string(dir.path().join("ran")).expect("ran");
            assert_eq!(ran.lines().count(), runs, "{first} / {second}: {ran}");
            assert!(ran.starts_with("test_binary -test.v"), "{ran}");
        }
    }

    #[test]
    fn test_gen_quotes_directories() {
        let names = ["a b", "it's", "$(touch pwned)", "-p", "né", "x/y;z", "`id`"];
        let dirs: BTreeSet<String> = names.iter().map(|n| (*n).to_string()).collect();
        let dir = tempfile::tempdir().expect("tempdir");
        fake_binary(dir.path(), "test_binary", "");
        let lines = test_gen_script(&["echo pre >> ran".to_string()], &dirs, false);
        let out = run_gen_script(dir.path(), &lines);
        assert!(out.status.success(), "{lines:?}: {out:?}");
        for name in names {
            assert!(dir.path().join(name).is_dir(), "{name}: {lines:?}");
        }
        assert!(!dir.path().join("pwned").exists(), "{lines:?}");
        let ran = std::fs::read_to_string(dir.path().join("ran")).expect("ran");
        assert_eq!(ran, "pre\ntest_binary -test.v\n");
    }
}
