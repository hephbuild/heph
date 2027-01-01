#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! `heph.<plugin>.<fn>` from a BUILD file, end to end: the error for a plugin
//! or function that does not exist, and that the values functions return keep
//! their consumers' cache keys.

use crate::common;

use common::Workspace;
use hcore::htvalue::Value;
use heph::engine::PluginParts;
use std::sync::Arc;

fn srcs(spec: &heph::engine::provider::TargetSpec, key: &str) -> Vec<String> {
    match spec.config.get(key) {
        Some(Value::List(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => panic!("expected a string, got {other:?}"),
            })
            .collect(),
        other => panic!("expected a list under {key:?}, got {other:?}"),
    }
}

/// An unknown plugin fails before evaluation. The error gives the BUILD file
/// and line, the closest plugin, the plugins that have functions, and where to
/// look. An agent can fix the call from that text alone.
#[tokio::test]
async fn unknown_plugin_in_build_file_is_actionable() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        "x = 1\ntarget(name = \"t\", driver = \"bash\", run = \"true\", deps = heph.fss.glob(\"*\"))",
    );
    let err = ws.get_spec("//p:t").await.err().expect("unknown plugin");
    let msg = format!("{err:#}");
    assert!(msg.contains("p/BUILD:2:"), "file and line: {msg}");
    assert!(
        msg.contains("heph.fss.glob: no plugin named \"fss\" (did you mean \"fs\"?)"),
        "{msg}"
    );
    // The harness configures the vendor plugins, whose functions are listed.
    assert!(
        msg.contains(
            "plugins with functions: auth, aws, azure, fs, gcp, gh, http_fetch, k8s, oci, relocate."
        ),
        "{msg}"
    );
    assert!(
        msg.contains("add its entry to `plugins:` in `.hephconfig`"),
        "{msg}"
    );
    assert!(msg.contains("See `heph inspect functions`"), "{msg}");

    // With no close match, the error has the list but no suggestion.
    ws.write_build_file("q", "y = heph.zzzzzz.rule()");
    let err = ws.get_spec("//q:t").await.err().expect("unknown plugin");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("heph.zzzzzz.rule: no plugin named \"zzzzzz\"; plugins with functions"),
        "{msg}"
    );
    Ok(())
}

/// The error for an unknown function of a known plugin names the plugin, lists
/// its functions, and suggests the closest one.
#[tokio::test]
async fn unknown_function_in_build_file_is_actionable() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", "srcs = heph.fs.glb(\"*.txt\")");
    let err = ws.get_spec("//p:t").await.err().expect("unknown function");
    let msg = format!("{err:#}");
    assert!(msg.contains("p/BUILD:1:"), "file and line: {msg}");
    assert!(
        msg.contains(
            "heph.fs.glb: plugin \"fs\" has no function \"glb\"; available: base, dir, glob, \
             join, parent. Did you mean \"glob\"?"
        ),
        "{msg}"
    );
    Ok(())
}

/// Pins the def hash of a target whose config comes from `heph.fs.glob` and
/// `heph.go.build_addr`, and the command those two give it. While both are
/// equal, the functions return the same values, so they move no consumer's
/// cache key.
#[tokio::test]
async fn def_hash_unchanged_for_glob_and_build_addr() -> anyhow::Result<()> {
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        // Only the `heph.go.*` functions, without the provider's discovery.
        .with_plugin("go", |init| {
            let go =
                hplugin_go::plugingo::Provider::new(init.root.to_path_buf(), init.runtime.clone())?;
            Ok(PluginParts::default().with_functions(go.functions()))
        })
        .build()?;
    ws.write_file("p/a.txt", "a");
    ws.write_file("p/b.txt", "b");
    ws.write_build_file(
        "p",
        r#"target(
    name = "t",
    driver = "bash",
    run = "echo " + " ".join(heph.fs.glob("*.txt")) + " " +
        heph.go.build_addr("./lib", "linux_amd64") + " > $OUT",
    out = "o.txt",
)"#,
    );
    // This text moves only with what the functions return. The hash below also
    // moves with the format of the exec def.
    let spec = ws.get_spec("//p:t").await?;
    assert_eq!(
        spec.config.get("run"),
        Some(&hcore::htvalue::Value::String(
            "echo a.txt b.txt //p/lib:build@v=linux_amd64 > $OUT".to_string()
        )),
        "the functions return other values"
    );
    let addr = heph::htaddr::parse_addr("//p:t")?;
    let def = Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &addr)
        .await?;
    let hash = String::from_utf8(def.target_def.hash.clone())?;
    assert_eq!(hash, RECORDED_DEF_HASH, "the def hash moved");
    Ok(())
}

/// Recorded with the key format `k4`. Update it only with a bump of
/// `EXEC_DEF_FORMAT_VERSION`, and only while the test's command assertion
/// holds.
const RECORDED_DEF_HASH: &str = "b4a9d58e2203cccc";

/// The value of a function that reads the tree is reused within one engine at
/// most. A file added between two engines is in the result of the next engine's
/// `heph.fs.glob`.
#[tokio::test]
async fn glob_reflects_a_changed_tree_across_engines() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("p/a.txt", "a");
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "true", srcs = heph.fs.glob("*.txt"))"#,
    );
    let before = ws.get_spec("//p:t").await?;
    assert_eq!(srcs(&before.spec, "srcs"), ["a.txt"]);

    ws.write_file("p/b.txt", "b");
    let next = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//p:t")?;
    let after = Arc::clone(&next).get_spec(next.new_state(), &addr).await?;
    assert_eq!(srcs(&after.spec, "srcs"), ["a.txt", "b.txt"]);
    Ok(())
}
