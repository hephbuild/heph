use crate::plugingo::addr_util::to_run_value;
use crate::plugingo::driver_compile::{CompileParams, build_compile_spec};
use crate::plugingo::driver_link::{LinkMain, LinkParams, build_link_spec};
use crate::plugingo::factors::Factors;
use crate::plugingo::listed;
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::TargetSpec;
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
    // The buildmode must match what the archives were compiled under; a race
    // build on linux already had it forced to `exe` at variant resolution
    // (`BuildMode::for_race`). `-race` links the TSan runtime out of
    // `runtime/race.a`, which the caller put in `all_libs`. The test link
    // takes the variant's ldflags only: `link` state is a binary's. Less the
    // ones that remove DWARF ([`ldflags_keeping_dwarf`]): a test binary is
    // never shipped, and `test_debug` runs this same binary under delve.
    let keeping_dwarf;
    let factors = match ldflags_keeping_dwarf(&factors.ldflags) {
        Some(ldflags) => {
            keeping_dwarf = Factors {
                ldflags,
                ..factors.clone()
            };
            &keeping_dwarf
        }
        None => factors,
    };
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

/// `go tool link`'s flags that take no separate value argument: its bools, and
/// the `flag.Value`s that say they are bool (`-w`, `-v`, `-V`). Every other
/// flag written without `=` takes the next argument as its value, whatever
/// that argument looks like (`-X main.v=-s`, `-extldflags -w`).
/// From cmd/link/internal/ld/main.go.
const LINK_BOOL_FLAGS: &[&str] = &[
    "8",
    "a",
    "asan",
    "aslr",
    "bindnow",
    "c",
    "checklinkname",
    "compressdwarf",
    "d",
    "debugnosplit",
    "dumpdep",
    "e",
    "f",
    "g",
    "h",
    "linkshared",
    "msan",
    "n",
    "pruneweakmap",
    "race",
    "s",
    "v",
    "V",
    "w",
];

/// `ldflags` without the flags that remove DWARF from the binary, `-s` (which
/// implies `-w`) and `-w`, or `None` when it has none of them, so the caller
/// keeps the variant's list as it is.
///
/// Read as Go's `flag` package reads the linker's arguments: one or two
/// dashes, a name, an optional `=value`; a flag outside [`LINK_BOOL_FLAGS`]
/// without `=` takes the next argument as its value; parsing stops at `--` or
/// at the first argument that is not a flag. A `-s`/`-w` is dropped when it
/// turns the flag on: bare, or with a value `strconv.ParseBool` reads as true.
/// One that turns it off is kept; one whose value is not a bool is kept too,
/// and the linker refuses it as it would on any other link.
pub(crate) fn ldflags_keeping_dwarf(ldflags: &[String]) -> Option<Vec<String>> {
    let mut drop = Vec::new();
    let mut args = ldflags.iter().enumerate();
    while let Some((i, arg)) = args.next() {
        let Some(flag) = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .filter(|f| !f.is_empty() && !f.starts_with('-') && !f.starts_with('='))
        else {
            // `--`, `-`, or a non-flag: the flag package stops here.
            break;
        };
        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (flag, None),
        };
        if matches!(name, "s" | "w") {
            let on = match value {
                None => true,
                Some("1" | "t" | "T" | "true" | "TRUE" | "True") => true,
                Some(_) => false,
            };
            if on {
                drop.push(i);
            }
        } else if value.is_none() && !LINK_BOOL_FLAGS.contains(&name) {
            // Its value is the next argument.
            args.next();
        }
    }
    if drop.is_empty() {
        return None;
    }
    Some(
        ldflags
            .iter()
            .enumerate()
            .filter(|(i, _)| !drop.contains(i))
            .map(|(_, f)| f.clone())
            .collect(),
    )
}

/// The `test` target: runs the linked test binary, over a [`TestRunBase`] the
/// caller shares with the binary's IDE entrypoints.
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
    let test_env = base.test_env;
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
        driver: base.driver().to_string(),
        config,
        labels,
        ..Default::default()
    }
}

/// What every runner of one test binary is built from: the cached `test` /
/// `xtest` that CI runs, and the IDE entrypoints over the same binary
/// ([`crate::plugingo::target_ide`]). Both take their driver, deps and env from
/// here, so an entrypoint cannot drift from the target it stands in for (E3).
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
    /// caller's args itself. Under bash, the package's `pre_run` lines, then
    /// one line: a [`Word::Fixed`] single-quoted when it is not a plain word,
    /// a [`Word::Param`] as `"$<var>"` with its text moved into `env` under
    /// `var`, and `"$@"` last when the caller's args are passed on. A param's
    /// value is substituted by the engine after the spec is built, so quoting
    /// it here would quote the reference, not the value: a value holding a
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
        Value::Map(HashMap::from([
            (
                "bin".to_string(),
                Value::List(vec![Value::String(self.build_test_addr.format())]),
            ),
            (
                "data".to_string(),
                Value::List(vec![Value::String(self.data_query_addr.format())]),
            ),
        ]))
    }

    /// The package-scoped test env from provider_state. An empty knob is
    /// omitted, keeping the spec minimal so cache fingerprints are unchanged
    /// for the common case.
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

    /// The same env for an entrypoint, which runs in the caller's environment
    /// and is never hashed: `env` with `runtime_env` laid over it, in one
    /// `env`. `pass_env` and `runtime_pass_env` are dropped, since the caller's
    /// whole environment is already there (E3); exec refuses both on an
    /// entrypoint, as it does `runtime_env`, `runner` and `resources`.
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
    // buildmode must track the variant too — a `pie` link over `exe`-compiled
    // archives (or the reverse) is a link failure, not a slower test.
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

    /// The flags a test link gets from a variant whose ldflags are `ldflags`.
    fn test_link_flags(ldflags: &[&str]) -> Vec<String> {
        let spec = build_test_spec(
            mk_addr("pkg", "build_test"),
            &Factors {
                ldflags: ldflags.iter().map(|f| f.to_string()).collect(),
                ..test_factors()
            },
            &mk_addr("pkg", "build_testmain_lib"),
            &[],
            V,
        );
        cfg_strs(&spec, "flags")
    }

    // A variant that strips its binaries (`ldflags = ["-s", "-w"]`) used to
    // strip the test binary too, so delve found no DWARF in it and printed "no
    // debug info found" under `test_debug`. A test binary is never shipped, so
    // its link drops the flags that remove DWARF and keeps every other one.
    // `-s=false` / `-w=false` remove nothing and are kept as written.
    #[test]
    fn test_build_test_spec_link_keeps_dwarf_under_a_stripping_variant() {
        #[rustfmt::skip]
        let cases: &[(&[&str], &[&str])] = &[
            // The user's variant.
            (&["-s", "-w"], &[]),
            (&["-s"], &[]),
            (&["-w"], &[]),
            (&["--s", "--w"], &[]),
            // Every spelling Go's flag package reads as true.
            (&["-s=true", "-w=1", "-s=t", "-w=T", "-s=TRUE", "-w=True"], &[]),
            // Off already: nothing to drop.
            (&["-s=false", "-w=0"], &["-s=false", "-w=0"]),
            // Not a bool the flag package reads: the linker refuses it, and
            // the test link says so as the cached link of a binary would.
            (&["-s=yes"], &["-s=yes"]),
            // The other flags stay, in order, around the dropped ones.
            (&["-X", "main.v=1", "-s", "-buildid=x", "-w"], &["-X", "main.v=1", "-buildid=x"]),
            // A value that only looks like the flag is the value of the flag
            // before it, whether it takes it as the next argument or after `=`.
            (&["-X", "main.v=-s"], &["-X", "main.v=-s"]),
            (&["-X", "-s"], &["-X", "-s"]),
            (&["-extldflags", "-w"], &["-extldflags", "-w"]),
            (&["-extldflags=-s", "-w"], &["-extldflags=-s"]),
            // A bool flag takes no next argument, so the `-s` after it is a flag.
            (&["-race", "-s"], &["-race"]),
            // Not the flags: a longer name, or a flag and its value written
            // as one entry, which the linker refuses as one unknown flag.
            (&["-strictdups=2", "-sw"], &["-strictdups=2", "-sw"]),
            (&["-s -w"], &["-s -w"]),
            // After a non-flag argument or `--` the flag package stops: the
            // rest are not flags, and the link fails on them either way.
            (&["--", "-s"], &["--", "-s"]),
            (&["x", "-s"], &["x", "-s"]),
            (&["-X", "main.v=${read://pkg:v}", "-w"], &["-X", "main.v=${read://pkg:v}"]),
        ];
        for (ldflags, want) in cases {
            assert_eq!(test_link_flags(ldflags), *want, "ldflags {ldflags:?}");
        }
    }

    // Only the test link keeps DWARF: a binary's link strips as the variant
    // says, since that binary is what ships.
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
        assert_eq!(
            deps.get("testmain"),
            Some(&Value::List(vec![Value::String(
                "//pkg:build_testmain_lib".to_string()
            )])),
            "deps must have the testmain group: {:?}",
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
            matches!(spec.config.get("go_version"), Some(Value::String(s)) if s == V),
            "the link names its toolchain: {:?}",
            spec.config.get("go_version")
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
        assert!(cfg_bool(&link_spec(&race_factors("darwin")), "race"));
        assert!(!cfg_bool(&link_spec(&test_factors()), "race"));
    }

    fn buildmode(spec: &TargetSpec) -> String {
        match spec.config.get("buildmode") {
            Some(Value::String(s)) => s.clone(),
            other => panic!("buildmode: {other:?}"),
        }
    }

    // The linux "race cannot be PIE" override is applied once, at variant
    // resolution, so this link just spells out whatever buildmode it is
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
        let spec = link_spec(&factors);
        assert_eq!(buildmode(&spec), "pie");
        assert!(cfg_bool(&spec, "race"));
    }

    /// And a race build still honours the default (`exe`) rather than forcing
    /// anything of its own — on darwin as much as on linux.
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
}
