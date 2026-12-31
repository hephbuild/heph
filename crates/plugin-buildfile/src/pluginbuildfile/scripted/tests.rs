//! What is known of a Starlark plugin from parsing it alone: its exports, their signatures, and what
//! is refused.

use super::*;
use std::collections::HashMap;

/// A plugin tree in memory: plugin path → text. Paths under an asset named in
/// `lazy` answer as not fetched at start-up.
#[derive(Default)]
pub(super) struct MemFiles {
    files: HashMap<String, String>,
    lazy: Vec<String>,
}

impl MemFiles {
    pub(super) fn new(files: &[(&str, &str)]) -> Self {
        Self {
            files: files
                .iter()
                .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
                .collect(),
            lazy: Vec::new(),
        }
    }
}

impl PluginFiles for MemFiles {
    fn read(&self, path: &str) -> Result<String, FileError> {
        let asset = path.split('/').next().unwrap_or_default();
        if self.lazy.iter().any(|a| a == asset) {
            return Err(FileError::NotStartup {
                asset: asset.to_owned(),
            });
        }
        self.files.get(path).cloned().ok_or(FileError::Missing)
    }
}

fn parse(files: &[(&str, &str)]) -> anyhow::Result<ScriptedPlugin> {
    ScriptedPlugin::parse("node", "0.1.0", "src/functions.star", &MemFiles::new(files))
}

fn export_names(files: &[(&str, &str)]) -> anyhow::Result<Vec<String>> {
    Ok(parse(files)?
        .exports()
        .iter()
        .map(|e| e.name.clone())
        .collect())
}

/// What an entry file exports, found by parsing alone: only a public `def`
/// directly at its top level.
#[test]
fn exports_from_parse() {
    const ENTRY: &str = "src/functions.star";
    let cases: &[(&str, &str, &[&str])] = &[
        ("public def", "def app():\n    pass\n", &["app"]),
        ("private def", "def _impl():\n    pass\n", &[]),
        ("alias", "def _impl():\n    pass\n\napp = _impl\n", &[]),
        (
            "def twice",
            "def app():\n    pass\n\ndef app():\n    pass\n",
            &["app"],
        ),
        (
            "def then assigned",
            "def app():\n    pass\n\napp = 1\n",
            &["app"],
        ),
        ("loaded", "load(\"./x.star\", \"app\")\n", &[]),
        (
            "def inside if",
            "if True:\n    def app():\n        pass\n",
            &[],
        ),
        (
            "aliased annotation, computed default, heph.types",
            "T = str\n\ndef app(a: T, b = glob([\"x\"]), c: heph.types.Deps = None):\n    pass\n",
            &["app"],
        ),
        ("builtin name", "def list():\n    pass\n", &["list"]),
    ];
    for (case, text, want) in cases {
        let files = [(ENTRY, *text), ("src/x.star", "def app():\n    pass\n")];
        let got = export_names(&files).unwrap_or_else(|e| panic!("{case}: {e:#}"));
        assert_eq!(&got, want, "{case}");
    }
    // The lexer takes no such name.
    let err = format!(
        "{:#}",
        export_names(&[(ENTRY, "def appé():\n    pass\n")]).unwrap_err()
    );
    assert!(err.contains("@node/src/functions.star:1:8"), "{err}");
}

/// A whole number of up to 64 bits is a literal default. No [`Value`] holds a
/// larger one, so the def evaluates it, as it does a computed default.
#[test]
fn large_whole_defaults_are_literal() {
    let p = parse(&[(
        "src/functions.star",
        "def app(a = 9007199254740993, b = 18446744073709551615, c = 18446744073709551616):\n    \
         return a\n",
    )])
    .unwrap();
    let defaults = p.exports()[0].signature.positional.iter();
    assert_eq!(
        defaults.map(|p| p.default.clone()).collect::<Vec<_>>(),
        vec![
            Some(Value::Int(9_007_199_254_740_993)),
            Some(Value::Uint(u64::MAX)),
            Some(Value::Null()),
        ]
    );
}

/// A `heph.types.*` parameter maps to `Any`. The other annotations map back to
/// the types that `param_type_to_ty` renders. The docstring is the doc.
#[test]
fn signature_from_annotations() {
    let p = parse(&[(
        "src/functions.star",
        "def app(name: str, srcs: heph.types.Deps = None, n: int | None = 3, *rest, \
         tags: list[str] = [\"a\"], env: dict[str, str] = {}, **kw) -> str:\n    \
         \"\"\"A node app.\"\"\"\n    return name\n",
    )])
    .unwrap();
    let e = &p.exports()[0];
    assert_eq!(e.doc, "A node app.");
    assert_eq!(e.line, 1);
    let s = &e.signature;
    let pos: Vec<_> = s
        .positional
        .iter()
        .map(|p| (&*p.name, p.ty.clone()))
        .collect();
    assert_eq!(
        pos,
        vec![
            ("name", ParamType::String),
            ("srcs", ParamType::Any),
            ("n", ParamType::Union(vec![ParamType::Int, ParamType::Null])),
        ]
    );
    assert_eq!(s.positional[0].default, None);
    assert_eq!(s.positional[2].default, Some(Value::Int(3)));
    assert_eq!(s.variadic.as_ref().map(|p| &*p.name), Some("rest"));
    let named: Vec<_> = s.named.iter().map(|p| (&*p.name, p.ty.clone())).collect();
    assert_eq!(
        named,
        vec![
            ("tags", ParamType::List(Box::new(ParamType::String))),
            ("env", ParamType::Map(Box::new(ParamType::String))),
        ]
    );
    assert_eq!(s.returns, ParamType::String);
}

/// `load()` never leaves the plugin's tree. It refuses `../..` above the root,
/// an absolute path, and a path of another plugin or of the workspace. It also
/// refuses a path that differs only in case from a recorded file.
#[test]
fn plugin_load_stays_inside() {
    let entry = |load: &str| {
        let text = format!("load({load:?}, \"_x\")\n");
        parse(&[
            ("src/functions.star", text.as_str()),
            ("src/lib/x.star", "def _x():\n    pass\n"),
        ])
    };
    for (load, want) in [
        ("../../x.star", "leaves the plugin's tree"),
        ("//../x.star", "leaves the plugin's tree"),
        ("/etc/x.star", "starts with `//`"),
        ("@other//x.star", "starts with `//`"),
        ("lib/x.star", "starts with `//`"),
        ("///etc/x.star", "must not start with `/`"),
        ("./lib/", "names a directory"),
        ("./lib/X.star", "has no file src/lib/X.star"),
    ] {
        let err = format!("{:#}", entry(load).unwrap_err());
        assert!(err.contains(want), "{load}: {err:?} lacks {want:?}");
        assert!(
            err.contains("@node/src/functions.star:1"),
            "{load}: {err:?}"
        );
    }
    for ok in ["./lib/x.star", "//src/lib/x.star", "./lib/../lib/x.star"] {
        let p = entry(ok).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
        assert_eq!(
            p.module_paths().collect::<Vec<_>>(),
            ["src/functions.star", "src/lib/x.star"]
        );
    }
}

/// A syntax error, a `load()` target missing from the tree and a load cycle
/// fail at instantiate, naming the plugin module.
#[test]
fn instantiate_catches_parse_errors() {
    let err = format!(
        "{:#}",
        parse(&[("src/functions.star", "def app(:\n")]).unwrap_err()
    );
    assert!(err.contains("@node/src/functions.star:1"), "{err}");

    let err = format!(
        "{:#}",
        parse(&[("src/functions.star", "load(\"./lib/gone.star\", \"_x\")\n")]).unwrap_err()
    );
    assert!(
        err.contains("@node/src/functions.star:1: load(\"./lib/gone.star\")")
            && err.contains("has no file src/lib/gone.star"),
        "{err}"
    );

    let err = format!(
        "{:#}",
        parse(&[
            ("src/functions.star", "load(\"./a.star\", \"_a\")\n"),
            ("src/a.star", "load(\"./functions.star\", \"_f\")\n"),
        ])
        .unwrap_err()
    );
    assert!(
        err.contains(
            "load cycle in plugin \"node\": src/functions.star -> src/a.star -> src/functions.star"
        ),
        "{err}"
    );

    let err = format!("{:#}", parse(&[]).unwrap_err());
    assert!(
        err.contains("entries.functions \"src/functions.star\": plugin \"node\" has no file"),
        "{err}"
    );

    // A nested module's syntax error names that module.
    let err = format!(
        "{:#}",
        parse(&[
            ("src/functions.star", "load(\"./a.star\", \"_a\")\n"),
            ("src/a.star", "x = = 1\n"),
        ])
        .unwrap_err()
    );
    assert!(err.contains("@node/src/a.star:1"), "{err}");
}

/// A `load()` into an asset not fetched at start-up is refused at
/// instantiate, naming the asset.
#[test]
fn load_into_lazy_asset_names_it() {
    let mut files = MemFiles::new(&[
        ("src/functions.star", "load(\"//docs/x.star\", \"_x\")\n"),
        ("docs/x.star", "def _x():\n    pass\n"),
    ]);
    files.lazy.push("docs".to_owned());
    let err = format!(
        "{:#}",
        ScriptedPlugin::parse("node", "0.1.0", "src/functions.star", &files).unwrap_err()
    );
    assert!(
        err.contains("reaches asset \"docs\", which no entry of plugin \"node\" on host"),
        "{err}"
    );
}

#[test]
fn requires_is_an_api_level() {
    check_requires("node", &serde_json::json!(1)).unwrap();
    let err = format!(
        "{:#}",
        check_requires("node", &serde_json::json!(2)).unwrap_err()
    );
    assert_eq!(
        err,
        "requires buildfile.starlark API level 2; this heph provides 1. Upgrade heph, or use a \
         release of \"node\" made for level 1"
    );
    for (v, got) in [
        (serde_json::json!("1"), "\"1\""),
        (serde_json::json!(0), "0"),
        (serde_json::json!(1.5), "1.5"),
        (serde_json::json!({"level": 1}), "{\"level\":1}"),
    ] {
        // The manifest is wrong, so another version of the plugin does not help.
        assert_eq!(
            check_requires("node", &v),
            Err(RequiresError::Misshapen(format!(
                "host.requires for buildfile.starlark must be an API level, a positive integer \
                 like 1; got {got}. A manifest made for a newer heph may use a form this heph \
                 does not know; if so, upgrade heph"
            )))
        );
    }
    assert_eq!(requires_summary(), "API level 1");
}

/// Another plugin that calls a Starlark function through the registry
/// (`FunctionCaller`) gets an error.
#[test]
fn function_caller_refused() {
    let p = Arc::new(parse(&[("src/functions.star", "def app():\n    pass\n")]).unwrap());
    let defs = p.function_defs();
    assert_eq!(defs.len(), 1);
    let ctx = FnCallContext {
        pkg: "web",
        root: std::path::Path::new("/"),
    };
    let err = futures::executor::block_on(defs[0].func.call(&ctx, FnArgs::default()))
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "heph.node.app: starlark function; callable from BUILD files only"
    );
    assert!(defs[0].func.as_any().is_some());
}
