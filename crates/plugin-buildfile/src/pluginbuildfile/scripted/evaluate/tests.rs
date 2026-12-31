//! What a Starlark plugin's code can do and see when it runs, how often it is evaluated, and how it
//! fails.

use super::*;
use crate::pluginbuildfile::run_file::tests::registry_loader;
use crate::pluginbuildfile::scripted::tests::MemFiles;
use hcore::htvalue;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::provider::CallArgs;
use std::sync::atomic::{AtomicBool, AtomicUsize};

const ENTRY: &str = "src/functions.star";

fn plugin_named(name: &str, files: &[(&str, &str)]) -> Arc<ScriptedPlugin> {
    Arc::new(
        ScriptedPlugin::parse(name, "0.3.1", ENTRY, &MemFiles::new(files))
            .expect("the plugin parses"),
    )
}

fn plugin(entry: &str) -> Arc<ScriptedPlugin> {
    plugin_named("node", &[(ENTRY, entry)])
}

fn never() -> CancelCheck {
    Arc::new(|| false)
}

fn registry_of(plugins: &[&Arc<ScriptedPlugin>]) -> Arc<FunctionRegistry> {
    let mut reg = FunctionRegistry::default();
    for p in plugins {
        reg.insert(p.name(), p.function_defs())
            .expect("register the plugin's functions");
    }
    Arc::new(reg)
}

/// The message a plugin's evaluation fails with.
fn evaluation_error(p: &ScriptedPlugin, registry: &FunctionRegistry) -> String {
    p.evaluated(registry, &DriverKwargs::default(), &never())
        .expect_err("the evaluation fails")
        .to_string()
}

/// A plugin function that declares a target. The top level of a plugin must
/// never reach it.
struct Declares;

#[async_trait::async_trait]
impl PluginFn for Declares {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        panic!("a plugin function ran at a plugin's top level")
    }
}

/// A workspace under a tempdir: `files` are workspace paths.
fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, text) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }
    dir
}

/// At the top level of a plugin, every host builtin fails, and so does a plugin
/// function that declares a target.
#[test]
fn plugin_top_level_declares_nothing() {
    let mut reg = FunctionRegistry::default();
    reg.insert(
        "decl",
        vec![PluginFnDef {
            name: "mk".to_owned(),
            signature: hcore::htvalue::signature::FnSignature {
                positional: vec![],
                named: vec![],
                variadic: None,
                returns: hcore::htvalue::signature::ParamType::Null,
            },
            doc: String::new(),
            func: Arc::new(Declares),
        }],
    )
    .expect("register");
    let cases = [
        ("target()", r#"X = target(name = "a", driver = "exec")"#),
        ("provider_state()", r#"provider_state(provider = "p")"#),
        ("glob()", r#"X = glob("*.ts")"#),
        ("glob()", r#"X = glob("//*.ts", abs = True)"#),
        ("file()", r#"X = file("a.txt")"#),
        ("heph.core.pkg()", "X = heph.core.pkg()"),
        ("heph.core.os()", "X = heph.core.os()"),
        ("heph.core.json_encode()", "X = heph.core.json_encode(1)"),
        ("heph.decl.mk()", "X = heph.decl.mk()"),
        // The default of a parameter is evaluated at the top level too.
        ("heph.core.pkg()", "def f(x = heph.core.pkg()):\n    pass\n"),
    ];
    for (builtin, entry) in cases {
        let err = evaluation_error(&plugin(entry), &reg);
        assert!(
            err.contains(&format!(
                "{builtin} at the top level of plugin \"node\", which has no package; \
                 call this inside a def"
            )),
            "{entry}: {err}"
        );
        assert!(
            err.starts_with(
                "plugin \"node\" 0.3.1 failed to evaluate at @node/src/functions.star:"
            ),
            "{entry}: {err}"
        );
        assert!(
            err.ends_with("(this is the plugin, not your BUILD file)"),
            "{err}"
        );
    }
    // A pure builtin and `heph.plugin.file` stay allowed.
    plugin("X = len([1]) + 1\nY = heph.plugin.file(\"bin/x\")\ndef app():\n    pass\n")
        .evaluated(&reg, &DriverKwargs::default(), &never())
        .expect("pure calls at top level");
}

/// The top level may call the plugin's own defs. A def that computes a value
/// works. A def that declares a target fails there as the builtin itself does,
/// wherever the call is written and whichever module holds the def.
#[test]
fn own_def_at_the_top_level() {
    let reg = FunctionRegistry::default();
    let of = |entry: &str| {
        let lib = "def make():\n    x = 1\n    target(name = \"a\", driver = \"exec\")\n";
        plugin_named("node", &[(ENTRY, entry), ("src/lib.star", lib)])
    };
    let own = "def _f():\n    target(name = \"a\", driver = \"exec\")\n";
    for (entry, at) in [
        (format!("{own}X = _f()\n"), "functions.star:2"),
        (
            format!("{own}def app(x = _f()):\n    pass\n"),
            "functions.star:2",
        ),
        (format!("{own}if True:\n    _f()\n"), "functions.star:2"),
        (
            format!("{own}_g = _f\nX = [_g() for _ in [1]]\n"),
            "functions.star:2",
        ),
        (
            "load(\"./lib.star\", \"make\")\nmake()\n".to_owned(),
            "lib.star:3",
        ),
    ] {
        assert_eq!(
            evaluation_error(&of(&entry), &reg),
            format!(
                "plugin \"node\" 0.3.1 failed to evaluate at @node/src/{at}: target() at the top \
                 level of plugin \"node\", which has no package; call this inside a def (this is \
                 the plugin, not your BUILD file)"
            ),
            "{entry}"
        );
    }

    let p = of(
        "def _tag(v):\n    return \"node:\" + v\nTAGS = [_tag(v) for v in [\"20\", \"22\"]]\n\
                def app():\n    return TAGS[1]\n",
    );
    let ws = workspace(&[("web/BUILD", "X = heph.node.app()\n")]);
    let web = registry_loader(ws.path().to_path_buf(), registry_of(&[&p]))
        .load_pkg("web")
        .expect("a value computed at the top level");
    let x = web.module.get("X").expect("X");
    assert_eq!(x.value().unpack_str(), Some("node:22"));
}

/// An export runs what its name holds after the file ran. That is the last of
/// two defs (the one that is listed), or a function assigned or loaded over the
/// def. If the name then holds no function, the call fails with an error that
/// names the plugin's file.
#[test]
fn export_bound_again() {
    let first = "def app():\n    return \"first\"\n";
    let run = |entry: String| {
        let lib = ("src/lib.star", "def x():\n    return \"x\"\n");
        let p = plugin_named("node", &[(ENTRY, &entry), lib]);
        let ws = workspace(&[("web/BUILD", "X = heph.node.app()\n")]);
        let web = registry_loader(ws.path().to_path_buf(), registry_of(&[&p])).load_pkg("web")?;
        let x = web.module.get("X").expect("X");
        Ok::<_, anyhow::Error>((p.exports()[0].line, x.value().to_str()))
    };
    let twice = run(format!("{first}def app():\n    return \"last\"\n")).expect("twice");
    assert_eq!(twice, (3, "last".to_owned()));
    let assigned =
        run(format!("def _b():\n    return \"b\"\n{first}app = _b\n")).expect("assigned");
    assert_eq!(assigned, (3, "b".to_owned()));
    let loaded = run(format!("{first}load(\"./lib.star\", app = \"x\")\n")).expect("loaded");
    assert_eq!(loaded, (1, "x".to_owned()));

    let err = format!(
        "{:#}",
        run(format!("{first}app = 3\n")).expect_err("a number")
    );
    assert!(
        err.contains(
            "heph.node.app: \"app\" is a value of type int once @node/src/functions.star ran, \
             not a function (this is the plugin, not your BUILD file)"
        ),
        "{err}"
    );
}

/// `heph.core.num_cpu` and `heph.core.resource` are undefined in a plugin,
/// even inside a def.
#[test]
fn plugin_globals_omit_host_numbers() {
    let reg = FunctionRegistry::default();
    for (name, entry) in [
        ("num_cpu", "X = heph.core.num_cpu"),
        ("resource", "X = heph.core.resource"),
    ] {
        let err = evaluation_error(&plugin(entry), &reg);
        assert!(err.contains(name), "{entry}: {err}");
    }
    // Inside a def, called from a BUILD file: still undefined.
    let p = plugin("def f():\n    return heph.core.num_cpu()\n");
    let ws = workspace(&[
        ("p/BUILD", "N = heph.core.num_cpu()\n"),
        ("q/BUILD", "N = heph.node.f()\n"),
    ]);
    let loader = registry_loader(ws.path().to_path_buf(), registry_of(&[&p]));
    let err = loader.load_pkg("q").expect_err("num_cpu is undefined");
    assert!(format!("{err:#}").contains("num_cpu"), "{err:#}");
    // A BUILD file keeps them.
    loader.load_pkg("p").expect("a BUILD file reads num_cpu");
}

/// A plugin has no builtin that reads files.
#[test]
fn plugin_reads_no_files() {
    for name in ["open", "read_file", "read", "load_file", "readfile"] {
        let err = evaluation_error(
            &plugin(&format!("X = {name}(\"/etc/passwd\")\n")),
            &FunctionRegistry::default(),
        );
        assert!(
            err.contains(name) && err.contains("not found"),
            "{name}: {err}"
        );
    }
}

const APP: &str = r#"def app(name, extra = []):
    target(name = name, driver = "exec", run = ["echo", heph.core.pkg()] + extra, deps = [file("a.txt")])
    return ":" + name
"#;

/// A plugin def declares exactly what the same `target()` call written in
/// the BUILD file declares, into the caller's package.
#[test]
fn plugin_def_target_parity() {
    let p = plugin(APP);
    let direct = workspace(&[(
        "web/BUILD",
        r#"X = target(name = "web", driver = "exec", run = ["echo", heph.core.pkg()] + ["x"], deps = [file("a.txt")])"#,
    )]);
    let hosted = workspace(&[(
        "web/BUILD",
        r#"X = heph.node.app(name = "web", extra = ["x"])"#,
    )]);
    let reg = registry_of(&[&p]);
    let direct = registry_loader(direct.path().to_path_buf(), Arc::clone(&reg))
        .load_pkg("web")
        .expect("direct");
    let hosted = registry_loader(hosted.path().to_path_buf(), reg)
        .load_pkg("web")
        .expect("hosted");
    let (d, h) = (&direct.targets()[0], &hosted.targets()[0]);
    assert_eq!(
        (&d.name, &d.driver, &d.labels),
        (&h.name, &h.driver, &h.labels)
    );
    assert_eq!(d.config, h.config);
    assert_eq!(hosted.targets().len(), 1);
    // The def's return value reaches the caller.
    let x = hosted.module.get("X").expect("X");
    assert_eq!(x.value().unpack_str(), Some(":web"));
}

/// A plugin def works as a matrix cell: what it declares carries the cell.
#[test]
fn plugin_def_carries_the_matrix_cell() {
    let p = plugin(APP);
    let ws = workspace(&[(
        "web/BUILD",
        r#"heph.core.matrix(axes = {"v": ["1", "2"]}, cell = lambda v: heph.node.app(name = "web_" + v))"#,
    )]);
    let res = registry_loader(ws.path().to_path_buf(), registry_of(&[&p]))
        .load_pkg("web")
        .expect("load");
    let cells: Vec<_> = res
        .targets()
        .iter()
        .map(|t| t.site.cell.as_deref().map(str::to_owned))
        .collect();
    assert_eq!(
        cells,
        [Some("v=\"1\"".to_owned()), Some("v=\"2\"".to_owned())]
    );
}

/// Parsing evaluates nothing; the first call evaluates the plugin's modules,
/// and every later call, from any package, reuses them.
#[test]
fn plugin_evaluated_once_on_first_call() {
    let p = plugin_named(
        "node",
        &[
            (ENTRY, &format!("load(\"./lib.star\", _V = \"V\")\n{APP}")),
            ("src/lib.star", "V = 1\n"),
        ],
    );
    assert_eq!(p.evaluations(), 0);
    let ws = workspace(&[
        ("a/BUILD", r#"heph.node.app(name = "a")"#),
        (
            "b/BUILD",
            "heph.node.app(name = \"b\")\nheph.node.app(name = \"c\")\n",
        ),
        ("c/BUILD", r#"target(name = "c", driver = "exec")"#),
    ]);
    let loader = registry_loader(ws.path().to_path_buf(), registry_of(&[&p]));
    loader.load_pkg("c").expect("c");
    assert_eq!(
        p.evaluations(),
        0,
        "a package calling nothing evaluates nothing"
    );
    loader.load_pkg("a").expect("a");
    loader.load_pkg("b").expect("b");
    assert_eq!(p.evaluations(), 1);
}

/// A failed evaluation is not kept: the next caller evaluates again, and a
/// transient failure (here a cancellation) succeeds on the retry.
#[test]
fn failed_evaluation_retried() {
    let reg = FunctionRegistry::default();
    let kwargs = DriverKwargs::default();
    let broken = plugin("def app():\n    pass\nX = 1 // 0\n");
    for _ in 0..2 {
        let err = evaluation_error(&broken, &reg);
        assert!(
            err.starts_with(
                "plugin \"node\" 0.3.1 failed to evaluate at @node/src/functions.star:3: "
            ),
            "{err}"
        );
    }
    assert_eq!(broken.evaluations(), 2);

    let p = plugin(APP);
    let cancelled: CancelCheck = Arc::new(|| true);
    assert!(matches!(
        p.evaluated(&reg, &kwargs, &cancelled),
        Err(PluginEvalFailed {
            failure: EvalFailure::Cancelled,
            ..
        })
    ));
    p.evaluated(&reg, &kwargs, &never())
        .expect("the retry evaluates");
    p.evaluated(&reg, &kwargs, &never()).expect("kept");
    assert_eq!(p.evaluations(), 2);
}

/// An error inside a plugin's def names the plugin's frame as
/// `@node/src/functions.star:<line>`, never a path on disk. A target that a def
/// declares has the user's call of the def as its place of declaration.
#[test]
fn plugin_traceback_and_decl_site() {
    let p = plugin(
        "def app(name):\n    target(name = name, driver = \"exec\")\n\ndef broken():\n    fail(\"boom\")\n",
    );
    let ws = workspace(&[
        ("web/BUILD", "X = 1\nheph.node.app(name = \"web\")\n"),
        ("bad/BUILD", "heph.node.broken()\n"),
    ]);
    let loader = registry_loader(ws.path().to_path_buf(), registry_of(&[&p]));
    let res = loader.load_pkg("web").expect("web");
    let site = &res.targets()[0].site;
    let source = site
        .source
        .as_ref()
        .unwrap_or_else(|| panic!("a site in the workspace: {:?}", site.span));
    assert_eq!(source.file(), "web/BUILD");
    assert_eq!(source.call().start_line, 2);
    assert_eq!(source.evaluated().map(|e| e.args), Some(CallArgs::Other));
    assert_eq!(site.render(ws.path()), "web/BUILD:2");

    let err = loader.load_pkg("bad").expect_err("the def fails");
    let text = format!("{err:#}");
    assert!(text.contains("@node/src/functions.star:5"), "{text}");
    assert!(text.contains("bad/BUILD:1"), "{text}");
    let at = hplugin::diagnostic::find_diagnostic(&err)
        .and_then(|d| d.location.as_ref())
        .map(ToString::to_string);
    assert_eq!(at.as_deref(), Some("bad/BUILD:1:1"), "{text}");
    let root = ws.path().to_str().expect("utf-8");
    assert!(!text.contains(root), "{text}");
}

/// Every package that calls a plugin that does not evaluate fails with the same
/// error. It blames the plugin's module and never the calling BUILD file. The
/// engine's culprit registry keeps one record per culprit file, so the run
/// reports the plugin once, however many packages called it.
#[test]
fn failed_plugin_is_one_culprit() {
    use hplugin::diagnostic::find_diagnostic;
    use hplugin::error::FileEvalFailed;
    let broken = plugin_named(
        "node",
        &[
            (
                ENTRY,
                "load(\"./lib.star\", _V = \"V\")\ndef app():\n    pass\n",
            ),
            ("src/lib.star", "V = 1\nW = V // 0\n"),
        ],
    );
    let ws = workspace(&[
        ("a/BUILD", "heph.node.app()\n"),
        ("b/BUILD", "X = 1\n\nheph.node.app()\n"),
    ]);
    let loader = registry_loader(ws.path().to_path_buf(), registry_of(&[&broken]));
    let seen: Vec<(String, String)> = ["a", "b"]
        .into_iter()
        .map(|pkg| {
            let err = loader.load_pkg(pkg).expect_err("the plugin fails");
            let file = hcore::hmemoizer::downcast_chain_ref::<FileEvalFailed>(&err)
                .expect("a culprit file")
                .file
                .to_string();
            let message = find_diagnostic(&err).expect("a diagnostic").message.clone();
            (file, message)
        })
        .collect();
    assert_eq!(seen[0], seen[1], "one culprit, one message");
    let (file, message) = &seen[0];
    assert_eq!(file, "@node/src/lib.star");
    assert!(
        message.starts_with("plugin \"node\" 0.3.1 failed to evaluate at @node/src/lib.star:2: "),
        "{message}"
    );
    assert!(
        message.ends_with("(this is the plugin, not your BUILD file)"),
        "{message}"
    );
    assert!(!message.contains("BUILD:"), "{message}");
}

/// Cancellation stops an evaluation that would otherwise run for a long
/// time, between two statements.
#[test]
fn plugin_evaluation_cancelled() {
    let p = plugin("def app():\n    pass\n_N = 0\nfor i in range(100000000):\n    _N = i\n");
    let steps = Arc::new(AtomicUsize::new(0));
    let cancel: CancelCheck = {
        let steps = Arc::clone(&steps);
        Arc::new(move || steps.fetch_add(1, Ordering::Relaxed) > 1000)
    };
    let started = std::time::Instant::now();
    let err = p
        .evaluated(
            &FunctionRegistry::default(),
            &DriverKwargs::default(),
            &cancel,
        )
        .expect_err("cancelled");
    assert!(matches!(err.failure, EvalFailure::Cancelled), "{err}");
    assert_eq!(
        err.to_string(),
        "evaluating plugin \"node\" 0.3.1: cancelled"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));

    // From a BUILD file: the loader's check stops it, and the package fails.
    let flag = Arc::new(AtomicBool::new(true));
    let ws = workspace(&[("a/BUILD", "heph.node.app()")]);
    let err = registry_loader(ws.path().to_path_buf(), registry_of(&[&p]))
        .with_cancel({
            let flag = Arc::clone(&flag);
            Arc::new(move || flag.load(Ordering::Relaxed))
        })
        .load_pkg("a")
        .expect_err("cancelled");
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
}

/// Packages that evaluate at the same time and all call one plugin, whose
/// modules load one another, all finish. The evaluation of the plugin never
/// waits for a package.
#[test]
fn plugin_evaluation_no_deadlock() {
    let p = plugin_named(
        "node",
        &[
            (ENTRY, &format!("load(\"//lib/a.star\", _A = \"A\")\n{APP}")),
            ("lib/a.star", "load(\"./b.star\", \"B\")\nA = B\n"),
            ("lib/b.star", "B = [i for i in range(10000)]\n"),
        ],
    );
    let pkgs: Vec<String> = (0..8).map(|i| format!("p{i}")).collect();
    let files: Vec<(String, String)> = pkgs
        .iter()
        .map(|p| {
            (
                format!("{p}/BUILD"),
                format!("heph.node.app(name = \"{p}\")"),
            )
        })
        .collect();
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let ws = workspace(&files);
    let loader = Arc::new(registry_loader(ws.path().to_path_buf(), registry_of(&[&p])));
    let (tx, rx) = std::sync::mpsc::channel();
    for pkg in pkgs.clone() {
        let (loader, tx) = (Arc::clone(&loader), tx.clone());
        std::thread::spawn(move || {
            let res = loader.load_pkg(&pkg).map(|r| r.targets().len());
            tx.send((pkg, res.map_err(|e| format!("{e:#}"))))
                .expect("send");
        });
    }
    for _ in &pkgs {
        let (pkg, res) = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("every package finishes");
        assert_eq!(res, Ok(1), "{pkg}");
    }
    assert_eq!(p.evaluations(), 1);
}

/// Two plugins with a module at the same plugin path each evaluate their
/// own.
#[test]
fn two_plugins_same_relpath_do_not_share_modules() {
    let def = "load(\"./lib.star\", _V = \"V\")\ndef get():\n    return _V\n";
    let a = plugin_named("a", &[(ENTRY, def), ("src/lib.star", "V = \"A\"\n")]);
    let b = plugin_named("b", &[(ENTRY, def), ("src/lib.star", "V = \"B\"\n")]);
    let ws = workspace(&[(
        "p/BUILD",
        r#"target(name = "t", driver = "exec", a = heph.a.get(), b = heph.b.get())"#,
    )]);
    let res = registry_loader(ws.path().to_path_buf(), registry_of(&[&a, &b]))
        .load_pkg("p")
        .expect("load");
    let config = &res.targets()[0].config;
    assert_eq!(
        config.get("a"),
        Some(&htvalue::Value::String("A".to_owned()))
    );
    assert_eq!(
        config.get("b"),
        Some(&htvalue::Value::String("B".to_owned()))
    );
}

/// A plugin does not see the namespace of any Starlark plugin, not even its
/// own. Its `heph.plugin.file` names its own plugin.
#[test]
fn plugin_sees_no_starlark_namespace() {
    let other = plugin_named("other", &[(ENTRY, "def f():\n    pass\n")]);
    let p = plugin("X = heph.other\ndef app():\n    pass\n");
    let err = evaluation_error(&p, &registry_of(&[&other, &plugin(APP)]));
    assert!(err.contains("other"), "{err}");
    let p = plugin("X = heph.plugin.file(\"bin/node\")\ndef app():\n    pass\n");
    let m = p
        .evaluated(
            &FunctionRegistry::default(),
            &DriverKwargs::default(),
            &never(),
        )
        .expect("evaluates");
    assert_eq!(
        m.get("X").expect("X").value().unpack_str(),
        // `htaddr::Addr::format`'s canonical form, which quotes a value only
        // when it needs it.
        Some("//@heph/plugin/node:file@path=bin/node")
    );
}

/// `heph.plugin` exists only in the modules of a plugin. A user BUILD file that
/// names it, with any member, fails before it evaluates.
#[test]
fn heph_plugin_refused_in_build() {
    let ws = workspace(&[
        ("a/BUILD", "X = heph.plugin.file(\"bin/node\")\n"),
        ("b/BUILD", "X = heph.plugin\n"),
    ]);
    let loader = registry_loader(ws.path().to_path_buf(), registry_of(&[&plugin(APP)]));
    for (pkg, at) in [("a", "a/BUILD:1:5-21"), ("b", "b/BUILD:1:5-16")] {
        let err = format!("{:#}", loader.load_pkg(pkg).expect_err("refused"));
        assert!(
            err.contains(&format!(
                "{at}: heph.plugin is only defined inside a plugin module"
            )),
            "{err}"
        );
    }
}

/// `heph.plugin.file(path)` in a plugin module is the address of the
/// plugin's file `path`, as the asset target is named; it fetches nothing.
#[test]
fn heph_plugin_file_address() {
    let p = plugin(
        "S = heph.plugin.file(\"src/scripts/build.sh\")\nQ = heph.plugin.file(\"a b.sh\")\ndef app():\n    pass\n",
    );
    let m = p
        .evaluated(
            &FunctionRegistry::default(),
            &DriverKwargs::default(),
            &never(),
        )
        .expect("evaluates");
    let get = |n: &str| m.get(n).expect(n).value().unpack_str().map(str::to_owned);
    assert_eq!(
        get("S").as_deref(),
        Some("//@heph/plugin/node:file@path=src/scripts/build.sh")
    );
    assert_eq!(
        get("S"),
        Some(hmodel::htaddr::plugin_file_addr("node", "src/scripts/build.sh").format())
    );
    assert_eq!(
        get("Q").as_deref(),
        Some("//@heph/plugin/node:file@path=\"a b.sh\"")
    );
}

/// `heph validate` forces the evaluation of every plugin. A plugin that
/// evaluates gives no error, and each broken one gives the error that its first
/// call would raise. A plugin already evaluated is not evaluated again. A
/// cancellation stops the walk at the plugin it reached.
#[test]
fn evaluate_plugins_reports_each_broken_plugin() {
    let schemas = hplugin::driver::DriverSchemas::default();
    let ok = plugin_named("ok", &[(ENTRY, APP)]);
    let broken = plugin_named("bad", &[(ENTRY, "def app():\n    pass\nX = 1 // 0\n")]);

    let reg = registry_of(&[&ok]);
    assert!(evaluate_plugins(&reg, &schemas, never()).is_empty());
    assert_eq!(ok.evaluations(), 1);
    assert!(evaluate_plugins(&reg, &schemas, never()).is_empty());
    assert_eq!(ok.evaluations(), 1, "an evaluated plugin is kept");

    let reg = registry_of(&[&ok, &broken]);
    let errors: Vec<String> = evaluate_plugins(&reg, &schemas, never())
        .iter()
        .map(|e| format!("{e:#}"))
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0]
            .starts_with("plugin \"bad\" 0.3.1 failed to evaluate at @bad/src/functions.star:3: "),
        "{errors:?}"
    );

    let other = plugin_named("other", &[(ENTRY, "def app():\n    pass\nY = 1 // 0\n")]);
    let reg = registry_of(&[&broken, &other]);
    let cancelled: CancelCheck = Arc::new(|| true);
    let before = (broken.evaluations(), other.evaluations());
    let errors = evaluate_plugins(&reg, &schemas, cancelled);
    assert_eq!(errors.len(), 1, "stops at the first cancelled plugin");
    assert!(hplugin::error::is_cancelled(&errors[0]), "{:#}", errors[0]);
    assert_eq!(
        before.0 + before.1 + 1,
        broken.evaluations() + other.evaluations(),
        "only the plugin it reached started"
    );
}
