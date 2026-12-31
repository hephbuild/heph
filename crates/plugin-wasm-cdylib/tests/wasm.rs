//! Loads the plugin from a real library and runs guests on its host, in the same way as heph.
//! `crates/bin-e2e/tests/wasm_plugin.rs` tests the shipped files.

use anyhow::Context as _;
use engine::engine::config_yaml::{PluginIdentifier, PluginSpec};
use engine::engine::{Config, Engine};
use hmodel::htaddr::parse_addr;
use hmodel::plugin_path::PluginPath;
use plugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use plugin_runtime::components::host::RemoteHost;
use plugin_runtime::host::HostedEntry;
use plugin_runtime::load::{Load, Loaded};
use plugin_sdk::BoxFuture;
use plugin_sdk::config::Options;
use plugin_sdk::function::{FnArgs, FnCallContext, PluginFnDef};
use plugin_sdk::host::{ComponentKind, RequiresError};
use plugin_sdk::value::Value;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::runtime::Handle;

const HELLO: &str = include_str!("../../../plugins/hello_wasm/hello.wat");

/// The exports that every module needs, except `describe`.
const BASICS: &str = r#"
    (memory (export "memory") 1)
    (func (export "alloc") (param i32) (result i32) (i32.const 0))"#;

/// The library that cargo built from `example/library.rs` together with this test.
fn library() -> PathBuf {
    plugin_runtime::built::example("plugin-wasm-cdylib", "wasm_plugin").expect("the library")
}

/// The only file of a guest.
struct File {
    dir: TempDir,
    name: &'static str,
}

impl HostAssets for File {
    fn asset(&self, _: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        let tree = HostAssetTree {
            root: self.dir.path().join(self.name),
            is_file: true,
            files: vec![HostAssetFile {
                relpath: self.name.to_owned(),
                sha256: String::new(),
                executable: false,
            }],
        };
        Box::pin(async move { Ok(tree) })
    }
}

fn named(name: &str, home: &Path) -> Load {
    let load = plugin_testkit::load(name, Path::new("/workspace"), home);
    let version = Some("1.2.3".to_owned());
    Load { version, ..load }
}

/// The host, and the rest of the plugin that provides it.
fn host() -> (RemoteHost, Loaded) {
    let home = tempfile::tempdir().expect("a home");
    let load = named("wasm", home.path());
    let mut loaded =
        plugin_runtime::load::load(&library(), &load, Handle::current()).expect("the plugin");
    assert_eq!(loaded.hosts.len(), 1);
    (loaded.hosts.remove(0), loaded)
}

/// Loads the guest `name` on `host`. Its module is `bytes`, in a file named `file`.
fn guest(
    host: &RemoteHost,
    name: &str,
    file: &'static str,
    bytes: impl AsRef<[u8]>,
) -> anyhow::Result<Loaded> {
    guest_with(host, name, file, bytes, Options::default())
}

fn guest_with(
    host: &RemoteHost,
    name: &str,
    file: &'static str,
    bytes: impl AsRef<[u8]>,
    options: Options,
) -> anyhow::Result<Loaded> {
    let dir = tempfile::tempdir().context("a directory")?;
    std::fs::write(dir.path().join(file), bytes).context("a module")?;
    let home = tempfile::tempdir().context("a home")?;
    let load = Load {
        assets: Some(Arc::new(File { dir, name: file })),
        options,
        ..named(name, home.path())
    };
    let entry = HostedEntry {
        kind: ComponentKind::Functions,
        path: PluginPath::parse(file).context("a path")?,
    };
    host.guest(&load, &json!(1), &[entry], Handle::current())
}

/// A module whose `describe` returns `described`, which is at byte 1024. `rest` is the rest of the
/// module.
fn describing(described: &str, rest: &str) -> String {
    let answer = (1024_u64 << 32) | described.len() as u64;
    let text = described.replace('"', "\\\"");
    format!(
        r#"(module {rest} (data (i32.const 1024) "{text}")
            (func (export "describe") (result i64) (i64.const {answer})))"#
    )
}

fn function<'a>(guest: &'a Loaded, name: &str) -> &'a PluginFnDef {
    let mut functions = guest.functions.iter();
    functions.find(|it| it.name == name).expect("the function")
}

async fn call(guest: &Loaded, name: &str, args: &[(&str, Value)]) -> anyhow::Result<Value> {
    let ctx = FnCallContext::new("a", Path::new("/workspace"));
    let args = args.iter().cloned().map(|(k, v)| (k.to_owned(), v));
    let args = FnArgs::default().with_named(args.collect());
    let outcome = function(guest, name).func.call(&ctx, args).await?;
    outcome.into_value_only()
}

fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

fn error<T>(result: anyhow::Result<T>) -> String {
    let why = result.err().expect("an error");
    format!("{why:#}")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_host_says_what_it_runs() {
    let (host, _plugin) = host();
    assert_eq!((host.name(), host.full_name()), ("module", "wasm.module"));
    assert_eq!(host.kinds(), [ComponentKind::Functions]);
    assert_eq!(
        host.requires_summary(),
        "version 1 of what a module exports"
    );

    host.check_requires("hello", &json!(1)).expect("it fits");
    let shape = "host.requires must be 1, the version of what a module exports";
    let shape = RequiresError::Misshapen(shape.to_owned());
    let newer = "requires version 2 of what a module exports; this host has 1";
    for (requires, expected) in [
        (json!(2), RequiresError::Unmet(newer.to_owned())),
        (json!(0), shape.clone()),
        (json!(-1), shape.clone()),
        (json!(1.5), shape.clone()),
        (json!("1"), shape.clone()),
        (json!(null), shape.clone()),
        (json!({"version": 1}), shape),
    ] {
        let why = host.check_requires("hello", &requires).expect_err("no");
        let why = why.downcast::<RequiresError>().expect("typed");
        assert_eq!(why, expected, "{requires}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_answers_as_text_and_as_binary() {
    let (host, _plugin) = host();
    let binary = wat::parse_str(HELLO).expect("compile the example");
    for (file, bytes) in [
        ("hello.wat", HELLO.as_bytes()),
        ("hello.wasm", binary.as_slice()),
    ] {
        let guest = guest(&host, "hello", file, bytes).expect("a guest");
        assert_eq!(guest.functions.len(), 1);
        let greet = function(&guest, "greet");
        let signature = greet.signature.render("greet");
        assert_eq!(signature, "greet(name: string) -> string");
        assert_eq!(greet.doc, "Greets someone.");
        let answer = call(&guest, "greet", &[("name", text("you"))]).await;
        assert_eq!(answer.expect("an answer"), text("hello, you"), "{file}");
    }
}

/// The configuration entry for the plugin of a manifest, the same as `path:` in `.hephconfig`.
fn from(manifest: &Path) -> PluginSpec {
    PluginSpec {
        identifier: PluginIdentifier::Path(manifest.display().to_string()),
        options: Options::default(),
        checksum: None,
        remote_cache_writes: false,
    }
}

/// What the function `greet` of the plugin `hello_wasm` returns to a BUILD file, in a workspace with
/// these plugins.
async fn greeting(plugins: &[PluginSpec]) -> anyhow::Result<Value> {
    let root = hcore::fsutil::tempdir().context("a workspace")?;
    let build =
        r#"target(name = "it", driver = "none", says = heph.hello_wasm.greet(name = "you"))"#;
    std::fs::create_dir(root.path().join("p")).context("a package")?;
    std::fs::write(root.path().join("p/BUILD"), build).context("a BUILD file")?;

    let mut engine = Engine::new(Config::for_tests(root.path()))?;
    engine.register_provider(|init| {
        Box::new(plugin_buildfile::pluginbuildfile::Provider::new(
            init.root.clone(),
            init.runtime.clone(),
            init.functions.clone(),
        ))
    })?;
    engine.register_plugins(plugins)?;
    let engine = Arc::new(engine);
    let target = parse_addr("//p:it")?;
    let target = engine.clone().get_spec(engine.new_state(), &target).await?;
    let says = target.spec.config.get("says");
    says.cloned().context("the target has no `says`")
}

/// The guest's manifest is the manifest of the example. For a binary module, only the name of the file
/// in it is different.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_from_two_manifests_answers() {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let at = |name: &str| dir.path().join(name);

    let library = library();
    std::fs::copy(&library, at("library")).expect("copy the library");
    let requires = plugin_runtime::load::required(&library).expect("a plugin's library");
    let host = json!({
        "manifest": 1,
        "name": "wasm",
        "version": "1.2.3",
        "host": {"name": "core.native", "requires": requires.to_json()},
        "entries": {"hosts": "library"},
        "assets": {"library": [{"local": "library"}]},
    });
    std::fs::write(at("wasm.json"), host.to_string()).expect("the host's manifest");

    let as_text =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/hello_wasm/plugin.json");
    let manifest = std::fs::read_to_string(&as_text).expect("the example's manifest");
    let manifest = manifest.replace("hello.wat", "hello.wasm");
    std::fs::write(at("hello.json"), manifest).expect("the guest's manifest");
    let binary = wat::parse_str(HELLO).expect("compile the example");
    std::fs::write(at("hello.wasm"), binary).expect("the guest's module");

    for guest in [as_text, at("hello.json")] {
        let mut plugins = [from(&guest), from(&at("wasm.json"))];
        for first in ["the guest", "the host"] {
            let says = greeting(&plugins).await.expect("a greeting");
            let from = guest.display();
            assert_eq!(says, text("hello, you"), "{from}, {first} first");
            plugins.reverse();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_module_is_the_guests_fault() {
    let (host, _plugin) = host();
    let no_memory = r#"(module (func (export "alloc") (param i32) (result i32) (i32.const 0)))"#;
    let no_alloc = r#"(module (memory (export "memory") 1))"#;
    let lacks = r#"{"f": {"params": {}, "returns": "any"}}"#;
    let cases = [
        (
            "no module",
            "\u{1}".to_owned(),
            "not a WebAssembly module: unexpected character '\\u{1}'\n     --> <anon>:1:1\n      \
             |\n    1 | \\x01\n      | ^",
        ),
        (
            "an import",
            r#"(module (import "env" "clock" (func)))"#.to_owned(),
            "imports \"clock\" from \"env\", and a module may import nothing",
        ),
        (
            "no memory",
            no_memory.to_owned(),
            "exports no memory `memory`",
        ),
        (
            "no alloc",
            no_alloc.to_owned(),
            "exports no function \"alloc\"",
        ),
        (
            "no describe",
            format!("(module {BASICS})"),
            "exports no function \"describe\"",
        ),
        (
            "a function it lacks",
            describing(lacks, BASICS),
            "`describe` lists \"f\": exports no function \"f\"",
        ),
    ];
    for (what, module, expected) in cases {
        let why = error(guest(&host, "broken", "broken.wat", module));
        let expected =
            format!("starting the plugin \"broken\": the module \"broken.wat\": {expected}");
        assert_eq!(why, expected, "{what}");
    }
    // The host still works after the broken guests.
    let guest = guest(&host, "hello", "hello.wat", HELLO).expect("a guest");
    let answer = call(&guest, "greet", &[("name", text("you"))]).await;
    assert_eq!(answer.expect("an answer"), text("hello, you"));
}

/// Each function fails in its own way. After each failure, the function `works` of the same guest still
/// works.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_call_is_the_guests_fault() {
    // Each answer is at the start of the memory. `alloc` puts the arguments behind the longest answer.
    let head = r#"(memory (export "memory") 17)
        (func (export "alloc") (param i32) (result i32) (i32.const 1100000))"#;
    let long = "(memory.fill (i32.const 0) (i32.const 48) (i32.const 1048577)) (i64.const 1048577)";
    let cases = [
        (
            "traps",
            "any",
            "unreachable",
            "wasm `unreachable` instruction executed",
        ),
        (
            "loops",
            "any",
            "(loop $l (br $l)) (i64.const 0)",
            "it took more than 50 million steps",
        ),
        (
            "grows",
            "any",
            "(drop (memory.grow (i32.const 1024))) (i64.const 0)",
            "it asked for more memory or tables than allowed (64 MiB of memory)",
        ),
        (
            "points",
            "any",
            "(i64.const -1)",
            "it answered 4294967295 bytes at 4294967295, outside its memory of \
             1114112 bytes",
        ),
        (
            "answers_much",
            "any",
            long,
            "it answered 1048577 bytes, more than allowed (1 MiB)",
        ),
        (
            "no_json",
            "any",
            "(i32.store8 (i32.const 0) (i32.const 120)) (i64.const 1)",
            "the answer is not JSON: expected value at line 1 column 1",
        ),
        (
            "no_string",
            "string",
            "(i32.store8 (i32.const 0) (i32.const 49)) (i64.const 1)",
            "the answer has the wrong type: declared string, is int",
        ),
    ];
    let works = "(i32.store8 (i32.const 0) (i32.const 55)) (i64.const 1)";
    let all = cases
        .iter()
        .map(|(name, returns, code, _)| (*name, *returns, *code));
    let all: Vec<_> = all.chain([("works", "int", works)]).collect();
    let described: serde_json::Map<_, _> = all
        .iter()
        .map(|(name, returns, _)| {
            (
                (*name).to_owned(),
                json!({"params": {}, "returns": returns}),
            )
        })
        .collect();
    let functions: String = all
        .iter()
        .map(|(name, _, code)| {
            format!(r#"(func (export "{name}") (param i32 i32) (result i64) {code})"#)
        })
        .collect();
    let described = serde_json::Value::Object(described).to_string();
    let module = describing(&described, &format!("{head} {functions}"));

    let (host, _plugin) = host();
    let guest = guest(&host, "fails", "fails.wat", module).expect("a guest");
    for (name, _, _, expected) in cases {
        let why = error(call(&guest, name, &[]).await);
        let expected = format!(
            "plugin \"fails\" 1.2.3 (on host \"wasm.module\" of plugin \"wasm\" 1.2.3): plugin \
             function {name:?}: {expected}"
        );
        assert_eq!(why, expected);
        let answer = call(&guest, "works", &[]).await;
        assert_eq!(answer.expect("an answer"), Value::Int(7), "after {name}");
    }
}

/// `echo` returns its argument, so each value is converted to JSON and back.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_is_the_same_in_a_module() {
    let described = r#"{"echo": {"params": {"it": "any"}, "returns": "any"}}"#;
    // The arguments are `{"it":…}`, at byte 2048. The answer starts at byte 2054, after `{"it":`, and
    // leaves out the last `}`.
    let rest = r#"(memory (export "memory") 1)
        (func (export "alloc") (param i32) (result i32) (i32.const 2048))
        (func (export "echo") (param i32 i32) (result i64)
            (i64.or (i64.const 8821862825984)
                (i64.extend_i32_u (i32.sub (local.get 1) (i32.const 7)))))"#;
    let (host, _plugin) = host();
    let guest = guest(&host, "echo", "echo.wat", describing(described, rest)).expect("a guest");
    let map = [
        ("a b".to_owned(), Value::Null()),
        ("é".to_owned(), text("\"\n")),
    ];
    let all = Value::List(vec![
        Value::Null(),
        Value::Bool(true),
        Value::Int(i64::MIN),
        Value::Int(7),
        Value::Uint(u64::MAX),
        Value::Float(-1.5),
        Value::Float(2.0),
        text(""),
        Value::List(Vec::new()),
        Value::Map(map.into()),
    ]);
    let answer = call(&guest, "echo", &[("it", all.clone())]).await;
    assert_eq!(answer.expect("an answer"), all);

    // JSON has only one type of whole number, so a `Uint` that fits into an `Int` comes back as an
    // `Int`.
    let answer = call(&guest, "echo", &[("it", Value::Uint(7))]).await;
    assert_eq!(answer.expect("an answer"), Value::Int(7));

    let nan = call(&guest, "echo", &[("it", Value::Float(f64::NAN))]).await;
    let says = "plugin \"echo\" 1.2.3 (on host \"wasm.module\" of plugin \"wasm\" 1.2.3): plugin \
                function \"echo\": argument \"it\": JSON has no number NaN";
    assert_eq!(error(nan), says);
}

/// The plugin and its guests have no options. An option that the user sets must be an error and not
/// silently ignored.
#[tokio::test(flavor = "multi_thread")]
async fn an_option_is_refused() {
    let options: Options = [("level".to_owned(), 1.into())].into();
    let home = tempfile::tempdir().expect("a home");
    let load = Load {
        options: options.clone(),
        ..named("wasm", home.path())
    };
    let why = error(plugin_runtime::load::load(
        &library(),
        &load,
        Handle::current(),
    ));
    let says = "starting the plugin \"wasm\": wasm: unknown option `level` (allowed: )";
    assert_eq!(why, says);

    let (host, _plugin) = host();
    let why = error(guest_with(&host, "hello", "hello.wat", HELLO, options));
    let says = "starting the plugin \"hello\": hello: unknown option `level` (allowed: )";
    assert_eq!(why, says);
}

/// Two guests are loaded at the same time and called at the same time. Each gives its own answers.
#[tokio::test(flavor = "multi_thread")]
async fn two_guests_at_once_are_kept_apart() {
    let (host, _plugin) = host();
    let on = Handle::current();
    let open = |name: &str, greeting: &str| {
        let _on = on.enter();
        guest(&host, name, "hello.wat", HELLO.replace("hello, ", greeting)).expect("a guest")
    };
    let (one, two) = tokio::task::block_in_place(|| {
        std::thread::scope(|scope| {
            let one = scope.spawn(|| open("one", "hello, "));
            let two = scope.spawn(|| open("two", "howdy, "));
            (one.join().expect("one"), two.join().expect("two"))
        })
    });
    let asks = async |guest: &Loaded, greeting: &str| {
        for n in 0..200 {
            let answer = call(guest, "greet", &[("name", text(&n.to_string()))]).await;
            assert_eq!(answer.expect("an answer"), text(&format!("{greeting}{n}")));
        }
    };
    tokio::join!(asks(&one, "hello, "), asks(&two, "howdy, "));

    // The second guest still works after the first one is dropped.
    drop(one);
    asks(&two, "howdy, ").await;
}
