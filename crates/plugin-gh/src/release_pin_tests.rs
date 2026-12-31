//! `release_pins.txt` records everything that `release_asset` declares. The
//! config of a declared target is hashed. So a config key that is added, removed
//! or renamed moves the cache key of every asset already cached.

use super::functions;
use hcore::htvalue::Value;
use hplugin::function::{DeclaredTarget, FnArgs, FnCallContext};

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn list(items: &[&str]) -> Value {
    Value::List(items.iter().map(|i| s(i)).collect())
}

fn map(pairs: &[(&str, Value)]) -> Value {
    Value::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    )
}

/// `v` as a BUILD file writes it, with the keys of a map sorted.
fn show(v: &Value) -> String {
    match v {
        Value::String(v) => format!("{v:?}"),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Int(v) => v.to_string(),
        Value::List(items) => {
            format!(
                "[{}]",
                items.iter().map(show).collect::<Vec<_>>().join(", ")
            )
        }
        Value::Map(m) => {
            let mut entries: Vec<_> = m.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            let entries: Vec<_> = entries
                .into_iter()
                .map(|(k, v)| format!("{k}: {}", show(v)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        // `Debug` shows the type, so the pins also catch a value that changes type.
        other => format!("{other:?}"),
    }
}

/// One call and the targets it declares, sorted by name as heph sorts them.
async fn record(extra: &[(&str, Value)]) -> String {
    let defs = functions("gh");
    let [def] = defs.as_slice() else {
        panic!("the plugin must have one function")
    };
    let base = [
        ("name", s("tool")),
        ("repo", s("o/r")),
        ("tag", s("v1")),
        ("asset", s("t.tar.gz")),
    ];
    let named = base
        .iter()
        .chain(extra)
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    let (positional, named) = def
        .signature
        .validate_args("heph.gh.release_asset", vec![], named)
        .expect("arguments");
    let ctx = FnCallContext::new("third_party", std::path::Path::new("/"));
    let out = def
        .func
        .call(&ctx, FnArgs { positional, named })
        .await
        .expect("release_asset");
    assert_eq!(out.value(), &s("//third_party:tool"));
    assert!(out.states().is_empty(), "{:?}", out.states());

    let call: Vec<_> = extra
        .iter()
        .map(|(k, v)| format!("{k} = {}", show(v)))
        .collect();
    let mut text = format!("release_asset({})\n", call.join(", "));
    let mut targets: Vec<_> = out.targets().iter().collect();
    targets.sort_by_key(|t| &t.name);
    for t in targets {
        // The pins do not show the other fields (labels, transitive, approval,
        // doc), so they must stay unset.
        let bare = DeclaredTarget {
            name: t.name.clone(),
            driver: t.driver.clone(),
            config: t.config.clone(),
            ..Default::default()
        };
        assert_eq!(t, &bare);
        let config = show(&Value::Map(t.config.clone()));
        text.push_str(&format!("  {} {} {config}\n", t.name, t.driver));
    }
    text
}

#[tokio::test]
async fn release_asset_declarations_are_pinned() {
    let yes = || Value::Bool(true);
    let extract = || ("extract", yes());
    let sha = || ("sha256", s("abc"));
    let creds = || ("credentials", list(&["//auth:gh"]));
    let cache = |pairs: &[(&str, Value)]| ("cache", map(pairs));
    let calls = [
        // A public repository.
        vec![],
        vec![sha(), ("executable", yes()), ("out", s("t"))],
        vec![sha(), extract()],
        vec![
            extract(),
            ("format", s("zip")),
            ("strip_components", Value::Int(1)),
            ("include", list(&["bin/*", "a"])),
            ("support_files", s("lib/**")),
            ("executable", list(&["bin/*"])),
            ("max_bytes", Value::Int(10)),
            ("max_entries", Value::Int(20)),
            ("out", s("dir")),
        ],
        vec![extract(), ("executable", yes())],
        vec![("server_url", s("https://ghe.example"))],
        // A private one.
        vec![creds()],
        vec![creds(), sha(), extract()],
        vec![creds(), ("api_url", s("https://api.ghe.example"))],
        // The release JSON goes to the remote cache only when the call writes
        // `remote`.
        vec![creds(), ("cache", Value::Bool(false))],
        vec![creds(), cache(&[("remote", yes())])],
        vec![creds(), extract(), cache(&[("key_on", s("inputs"))])],
    ];
    let mut got = String::new();
    for call in &calls {
        got.push_str(&record(call).await);
    }
    assert_eq!(
        got,
        include_str!("release_pins.txt"),
        "the declared targets changed, and are now:\n{got}"
    );
}
