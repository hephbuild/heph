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

/// The spec's table of what an entry file exports (D11, I11).
#[test]
fn exports_from_parse() {
    const ENTRY: &str = "src/functions.star";
    let x = ("src/x.star", "def app():\n    pass\n");
    /// Ok(exports) or Err(substrings of the message).
    type Want = Result<&'static [&'static str], &'static [&'static str]>;
    type Files = Vec<(&'static str, &'static str)>;
    let cases: &[(&str, Files, Want)] = &[
        (
            "public def",
            vec![(ENTRY, "def app():\n    pass\n")],
            Ok(&["app"]),
        ),
        (
            "private def",
            vec![(ENTRY, "def _impl():\n    pass\n")],
            Ok(&[]),
        ),
        (
            "alias",
            vec![(ENTRY, "def _impl():\n    pass\n\napp = _impl\n")],
            Err(&[
                "@node/src/functions.star:4",
                "\"app\" is an alias of \"_impl\"",
            ]),
        ),
        (
            "def twice",
            vec![(ENTRY, "def app():\n    pass\n\ndef app():\n    pass\n")],
            Err(&[
                "@node/src/functions.star:4",
                "bound twice (first at line 1)",
            ]),
        ),
        (
            "def then assigned",
            vec![(ENTRY, "def app():\n    pass\n\napp = 1\n")],
            Err(&["@node/src/functions.star:4", "bound twice"]),
        ),
        (
            "re-export",
            vec![(ENTRY, "load(\"./x.star\", \"app\")\n"), x],
            Err(&["@node/src/functions.star:1", "\"app\" is loaded"]),
        ),
        (
            "def inside if",
            vec![(ENTRY, "if True:\n    def app():\n        pass\n")],
            Ok(&[]),
        ),
        (
            "aliased annotation, computed default, heph.types",
            vec![(
                ENTRY,
                "T = str\n\ndef app(a: T, b = glob([\"x\"]), c: heph.types.Deps = None):\n    \
                 pass\n",
            )],
            Ok(&["app"]),
        ),
        (
            "builtin name",
            vec![(ENTRY, "def glob():\n    pass\n")],
            Err(&[
                "@node/src/functions.star:1",
                "\"glob\" takes the name of a builtin",
            ]),
        ),
        (
            // The lexer refuses it first, pointing at it.
            "non-ASCII name",
            vec![(ENTRY, "def appé():\n    pass\n")],
            Err(&["@node/src/functions.star:1:8", "def appé()"]),
        ),
    ];
    for (case, files, want) in cases {
        let got = export_names(files);
        match (want, got) {
            (Ok(want), Ok(got)) => assert_eq!(&got, want, "{case}"),
            (Err(want), Err(e)) => {
                let msg = format!("{e:#}");
                for w in *want {
                    assert!(msg.contains(w), "{case}: {msg:?} lacks {w:?}");
                }
            }
            (want, got) => panic!("{case}: want {want:?}, got {got:?}"),
        }
    }
}

/// An unannotated or `heph.types.*` parameter maps to `Any`, which the ABI
/// refuses; the annotated ones map back to the types `param_type_to_ty`
/// renders; the docstring is the doc.
/// A whole number is a literal default up to 64 bits. A larger one, which no
/// value holds, is the def's to evaluate, as a computed one is.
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
        .map(|p| (p.name, p.ty.clone()))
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
    assert_eq!(s.variadic.as_ref().map(|p| p.name), Some("rest"));
    let named: Vec<_> = s.named.iter().map(|p| (p.name, p.ty.clone())).collect();
    assert_eq!(
        named,
        vec![
            ("tags", ParamType::List(Box::new(ParamType::String))),
            ("env", ParamType::Map(Box::new(ParamType::String))),
        ]
    );
    assert_eq!(s.returns, ParamType::String);
}

/// `load()` never leaves the plugin's tree: `../..` above the root, an
/// absolute path, another plugin's or a workspace path, and a near-miss case
/// that names no recorded file are refused (I9).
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
        err.contains("reaches asset \"docs\", which plugin \"node\" does not fetch at start-up"),
        "{err}"
    );
}

/// A call of the plugin's own def at a module's top level, its own or a
/// loaded one, is refused statically, naming the line; one inside a def, a
/// lambda body or a builtin call is not.
#[test]
fn own_def_call_at_top_level_refused() {
    for (text, line) in [
        ("def _f():\n    pass\n\n_X = _f()\n", 4),
        ("load(\"./a.star\", \"_a\")\n_X = [_a() for _ in []]\n", 2),
        ("def _f():\n    pass\n\ndef app(x = _f()):\n    pass\n", 4),
        ("def _f():\n    pass\n\nif True:\n    _f()\n", 5),
    ] {
        let err = format!(
            "{:#}",
            parse(&[
                ("src/functions.star", text),
                ("src/a.star", "def _a():\n    pass\n")
            ])
            .unwrap_err()
        );
        assert!(
            err.contains(&format!("@node/src/functions.star:{line}"))
                && err.contains("call this inside a def"),
            "{text:?}: {err}"
        );
    }
    for text in [
        "def _f():\n    pass\n\ndef app():\n    _f()\n",
        "def _f():\n    pass\n\n_L = lambda: _f()\n",
        "_N = len([1, 2])\n",
    ] {
        parse(&[("src/functions.star", text)]).unwrap_or_else(|e| panic!("{text:?}: {e:#}"));
    }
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
        (serde_json::json!("1"), "the string \"1\""),
        (serde_json::json!(0), "the number 0"),
        (serde_json::json!(1.5), "the number 1.5"),
        (serde_json::json!({"level": 1}), "an object"),
    ] {
        assert_eq!(
            format!("{:#}", check_requires("node", &v).unwrap_err()),
            format!(
                "requires an API level of buildfile.starlark, a positive integer like 1; got \
                 {got}. A manifest made for a newer heph may use a form this heph does not know; \
                 if so, upgrade heph"
            )
        );
    }
    assert_eq!(requires_summary(), "API level 1");
}

/// A Starlark function reached through the registry by another plugin
/// (`FunctionCaller`) is an error in v1 (D12).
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
