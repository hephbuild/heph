//! The host's half of a presentation (D20): what a presenter renders is
//! checked against what it declared before a byte is written, and the helper
//! shims a presentation puts on `PATH` come after the target's own tools.
//!
//! The first test takes a run's steps (`Engine::presenter`, then `render`
//! against `Engine::presenter_reservations`, then `write_rendered`) with a
//! presenter the test registers under a plugin of its own, so it can render anything
//! at all — exactly what a third-party plugin could. The other two go through
//! a real run with the builtin Docker presenter, whose shim is the one name a
//! presentation puts on `PATH`.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use hplugin::credential::{
    CredentialPresenter, EnvName, Material, PresentRequest, PresenterDecl, Rendered,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The test's plugin, and its presenter's full component name.
const PLUGIN: &str = "presenter_e2e";
const COMPONENT: &str = "presenter_e2e.echo";

/// Renders whatever the request's config says, verbatim: `config` is a
/// [`Rendered`]. Its declaration is fixed, so every row is a presenter
/// rendering something it did or did not declare.
struct Echo;

impl CredentialPresenter for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: vec![EnvName::Exact("ECHO_TOKEN".to_string())],
            files: vec!["token".to_string()],
            config_keys: vec!["token_key".to_string()],
            ..PresenterDecl::default()
        }
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        // The config's fields over an empty render.
        let mut rendered = serde_json::to_value(Rendered::default())?;
        if let (Some(base), Some(over)) = (rendered.as_object_mut(), req.config.as_object()) {
            base.extend(over.clone());
        }
        Ok(serde_json::from_value(rendered)?)
    }
}

/// One presenter call as a run's presentation takes it: look the component
/// up, render (checked against every presenter's reservations), then write.
fn present(
    engine: &heph::engine::Engine,
    req: &PresentRequest,
) -> anyhow::Result<heph::engine::credential_presenter::PresentedCall> {
    let presenter = engine.presenter(COMPONENT)?;
    let rendered = presenter.render(engine.presenter_reservations(), req)?;
    presenter.write_rendered(req, rendered)
}

/// A presentation request for `dir`, rendering `rendered`.
fn request(dir: &Path, rendered: &serde_json::Value) -> PresentRequest {
    PresentRequest {
        credential: "//auth:t".to_string(),
        package: "auth".to_string(),
        material: Material {
            fields: BTreeMap::from([("token".to_string(), "s3cret".to_string())]),
            ..Material::default()
        },
        config: rendered.clone(),
        deferred: BTreeMap::new(),
        dir: dir.to_path_buf(),
        files: BTreeMap::new(),
        helper: None,
        listener: None,
    }
}

/// Every entry under `dir`, recursively, relative to it.
fn entries(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).expect("read_dir") {
            let p = e.expect("entry").path();
            out.push(
                p.strip_prefix(dir)
                    .expect("under dir")
                    .display()
                    .to_string(),
            );
            if p.is_dir() {
                stack.push(p);
            }
        }
    }
    out.sort();
    out
}

/// A presenter may render only what it declared — an environment variable,
/// a file (one plain component, no path), a config key, a shim — and the
/// host refuses anything else before writing a byte (D20, E3). The declared
/// render is the control: it is written, at `0600`.
#[tokio::test]
async fn a_presenter_writing_an_undeclared_key_or_path_is_refused() -> anyhow::Result<()> {
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_plugin(PLUGIN, |_| {
            Ok(heph::engine::PluginParts::default().with_presenters(vec![Arc::new(Echo)]))
        })
        .build()?;
    let engine = &ws.engine;

    // The control: everything it declared, and only that.
    let dir = tempfile::tempdir()?;
    let declared = serde_json::json!({
        "env": {"ECHO_TOKEN": "s3cret"},
        "files": {"token": b"s3cret".to_vec()},
        "sections": [{"claims": ["p"], "entries": [["token_key", "v"]]}],
    });
    let call = present(engine, &request(dir.path(), &declared))?;
    assert_eq!(
        call.env.get("ECHO_TOKEN").map(String::as_str),
        Some("s3cret")
    );
    let token = dir.path().join("token");
    assert_eq!(std::fs::read(&token)?, b"s3cret");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&token)?.permissions().mode() & 0o777,
            0o600
        );
    }

    // Each row: what it rendered beside a declared file, and what the
    // refusal must name.
    let rows: &[(&str, serde_json::Value, &str)] = &[
        (
            "an undeclared env key",
            serde_json::json!({"env": {"OTHER_TOKEN": "x"}}),
            "OTHER_TOKEN",
        ),
        (
            "a reserved env key",
            serde_json::json!({"env": {"LD_PRELOAD": "/x.so"}}),
            "LD_PRELOAD",
        ),
        (
            "a declared env key by case",
            serde_json::json!({"env": {"echo_token": "x"}}),
            "echo_token",
        ),
        (
            "an undeclared file",
            serde_json::json!({"files": {"other": [120]}}),
            "other",
        ),
        (
            "the declared file by case",
            serde_json::json!({"files": {"Token": [120]}}),
            "Token",
        ),
        (
            "the declared file as a prefix",
            serde_json::json!({"files": {"token.d": [120]}}),
            "token.d",
        ),
        (
            "a relative path",
            serde_json::json!({"files": {"sub/token": [120]}}),
            "sub/token",
        ),
        (
            "a parent path",
            serde_json::json!({"files": {"../token": [120]}}),
            "../token",
        ),
        (
            "an absolute path",
            serde_json::json!({"files": {"/etc/token": [120]}}),
            "/etc/token",
        ),
        (
            "an undeclared config key",
            serde_json::json!({"sections": [{"claims": ["p"], "entries": [["other_key", "v"]]}]}),
            "other_key",
        ),
        (
            "an undeclared shim",
            serde_json::json!({"shims": ["docker-credential-heph"]}),
            "docker-credential-heph",
        ),
    ];
    for (row, rendered, names) in rows {
        let parent = tempfile::tempdir()?;
        let dir = parent.path().join("presentation");
        std::fs::create_dir(&dir)?;
        // Beside the offending name, a declared file: nothing is written
        // when any part of the render is refused.
        let mut rendered = rendered.clone();
        rendered
            .as_object_mut()
            .expect("a render is an object")
            .entry("files")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .expect("files is an object")
            .insert("token".to_string(), serde_json::json!([120]));
        let err = present(engine, &request(&dir, &rendered)).expect_err(row);
        let msg = format!("{err:#}");
        assert!(
            msg.contains(names),
            "{row}: the refusal names `{names}`: {msg}"
        );
        assert!(msg.contains(COMPONENT), "{row}: names the presenter: {msg}");
        assert_eq!(
            entries(&dir),
            Vec::<String>::new(),
            "{row}: nothing written"
        );
        assert_eq!(
            entries(parent.path()),
            vec!["presentation".to_string()],
            "{row}: nothing written beside the presentation"
        );
    }
    Ok(())
}

/// A credential presented through the builtin Docker presenter, whose
/// material comes from a command the test writes (no host variable).
const DOCKER_CREDENTIAL: &str = r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"reg-material\"}'"],
           fields = {"token": "token"})],
       present = heph.oci.docker(["ghcr.io"], username = "x-access-token"))
"#;

/// The target's tools lead `PATH`, the presentation's shim directory comes
/// right after them, and both come before anything else (D20).
#[tokio::test]
async fn presentation_shims_come_after_the_targets_tools() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("auth", DOCKER_CREDENTIAL);
    let shim = hplugin::credential::credential_shim("docker-credential-heph", "//auth:t");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "tool", driver = "bash", out = "mytool",
       run = ["printf '#!/bin/sh\necho tool\n' > mytool", "chmod +x mytool"])
target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"],
       tools = {{"t": ["//app:tool"]}},
       run = ["printf '%s\n%s\n%s\n' \"$PATH\" \"$TOOL_T\" \"$(command -v {shim})\" > o.txt"])
"#
        ),
    );
    let out = crate::common::artifact_string(&*ws.run("//app:a").await?);
    let mut lines = out.lines();
    let (path, tool, shim) = (
        lines.next().expect("PATH"),
        lines.next().expect("TOOL_T"),
        lines.next().expect("the shim"),
    );
    let parent = |p: &str| {
        Path::new(p)
            .parent()
            .expect("a parent")
            .display()
            .to_string()
    };
    let (tool_dir, shim_dir) = (parent(tool), parent(shim));
    assert_ne!(tool_dir, shim_dir, "{out}");
    let entries: Vec<&str> = path.split(':').collect();
    assert_eq!(
        entries.get(..2),
        Some(&[tool_dir.as_str(), shim_dir.as_str()][..]),
        "the tools first, the shims next: {out}"
    );
    Ok(())
}

/// A tool named like the presentation's helper shim is what the target
/// asked for: it runs, not the shim — asserted by what it prints.
#[tokio::test]
async fn a_shim_named_like_a_declared_tool_loses_to_the_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("auth", DOCKER_CREDENTIAL);
    let shim = hplugin::credential::credential_shim("docker-credential-heph", "//auth:t");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "helper", driver = "bash", out = "{shim}",
       run = ["printf '#!/bin/sh\ncat >/dev/null\necho from-the-tool\n' > {shim}",
              "chmod +x {shim}"])
target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"],
       tools = {{"h": ["//app:helper"]}},
       run = ["test -f \"$DOCKER_CONFIG/config.json\"",
              "echo ghcr.io | {shim} get > o.txt"])
"#
        ),
    );
    let out = crate::common::artifact_string(&*ws.run("//app:a").await?);
    assert_eq!(out.trim(), "from-the-tool");
    Ok(())
}

/// D7: a vendor presentation is its plugin's. A workspace that does not
/// configure that plugin is refused when the consumer's def is resolved,
/// before anything is acquired, naming the plugin and where its entry goes.
/// A helper names its presenter component, whose plugin is the one refused.
#[tokio::test]
async fn a_presentation_whose_plugin_is_not_configured_is_refused_naming_it() -> anyhow::Result<()>
{
    use heph::engine::credential_presenter::PresenterPluginMissing;
    // auth's presenters only: no aws, gcp, k8s or oci plugin.
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()?;
    let marker = ws.dir.path().join("acquired");
    // Each presentation is the dict its plugin's function returns
    // (`heph.aws.process()`, `heph.oci.docker([...])`): without the plugin
    // the function is unknown at evaluation, and the dict reaches the check.
    let rows = [
        ("aws", r#"{"helper": {"presenter": "aws"}}"#, "aws", "aws"),
        (
            "docker",
            r#"{"helper": {"presenter": "oci.docker", "registries": ["ghcr.io"]}}"#,
            "oci.docker",
            "oci",
        ),
        (
            "kube",
            r#"{"helper": "k8s.kubernetes",
                  "files": {"kubeconfig": "command: ${helper:command} ${helper:args}"}}"#,
            "k8s.kubernetes",
            "k8s",
        ),
    ];
    let (mut auth, mut app) = (String::new(), String::new());
    for (name, present, _, _) in rows {
        auth.push_str(&format!(
            r#"
target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "touch {marker}; printf '{{\"token\":\"t\"}}'"],
           fields = {{"token": "token"}})],
       present = {present})
"#,
            marker = marker.display(),
        ));
        app.push_str(&format!(
            r#"
target(name = "{name}", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:{name}"], run = ["true > o.txt"])
"#
        ));
    }
    ws.write_build_file("auth", &auth);
    ws.write_build_file("app", &app);
    for (name, present, component, plugin) in rows {
        let Err(e) = Arc::clone(&ws.engine)
            .get_def(
                ws.engine.new_state(),
                &heph::htaddr::parse_addr(&format!("//app:{name}"))?,
            )
            .await
        else {
            panic!("{present}: //app:{name}'s def must be refused");
        };
        let missing = hcore::hmemoizer::find::<PresenterPluginMissing>(&e)
            .unwrap_or_else(|| panic!("{present}: a typed PresenterPluginMissing: {e:?}"));
        assert_eq!(missing.credential, format!("//auth:{name}"), "{present}");
        assert_eq!(missing.component, component, "{present}");
        assert_eq!(missing.plugin, plugin, "{present}");
        let msg = format!("{e:#}");
        for want in [
            format!("`{component}`"),
            format!("the `{plugin}` plugin"),
            "`plugins:` in `.hephconfig`".to_string(),
        ] {
            assert!(msg.contains(&want), "{present}: {want:?} in {msg}");
        }
        assert!(!marker.exists(), "{present}: nothing acquired");
    }
    Ok(())
}

/// D7's other half: a configured plugin that lacks the named component is
/// the registry's typed [`UnknownPresenter`], naming the component, refused
/// at the consumer's def before anything is acquired.
///
/// [`UnknownPresenter`]: heph::engine::credential_presenter::UnknownPresenter
#[tokio::test]
async fn a_presenter_its_configured_plugin_lacks_is_unknown() -> anyhow::Result<()> {
    use heph::engine::credential_presenter::{PresenterPluginMissing, UnknownPresenter};
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()?;
    let marker = ws.dir.path().join("acquired");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "touch {marker}; printf '{{\"token\":\"t\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"helper": {{"presenter": "auth.nope"}}}})
"#,
            marker = marker.display(),
        ),
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["true > o.txt"])
"#,
    );
    let Err(e) = Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &heph::htaddr::parse_addr("//app:a")?)
        .await
    else {
        panic!("//app:a's def must be refused");
    };
    assert!(
        hcore::hmemoizer::find::<PresenterPluginMissing>(&e).is_none(),
        "the auth plugin is configured: {e:?}"
    );
    let unknown = hcore::hmemoizer::find::<UnknownPresenter>(&e)
        .unwrap_or_else(|| panic!("a typed UnknownPresenter: {e:?}"));
    assert_eq!(unknown.component, "auth.nope");
    let msg = format!("{e:#}");
    assert!(msg.contains("`auth.nope`"), "{msg}");
    assert!(!marker.exists(), "nothing acquired");
    Ok(())
}

/// A presenter declaring a listener that fails to present, quoting the
/// listener's secret in its error, and keeps the secret for the test.
struct Leaky {
    secret: Arc<std::sync::OnceLock<String>>,
}

impl CredentialPresenter for Leaky {
    fn name(&self) -> &str {
        "leaky"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            listener: Some(hplugin::credential::ListenerDecl::default()),
            ..PresenterDecl::default()
        }
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let secret = req
            .listener
            .as_ref()
            .map(|l| l.secret.clone())
            .unwrap_or_default();
        // The first presentation's: a later one fails the same way.
        drop(self.secret.set(secret.clone()));
        anyhow::bail!("leaky cannot present with {secret}")
    }
}

/// The listener's secret is scrubbed out of the consumer's failure like the
/// material (I7), from the moment the listener is opened: a presenter that
/// fails quoting it leaves it in neither `run --json` nor `inspect failure
/// --json`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listeners_secret_is_scrubbed_from_the_consumers_failure() -> anyhow::Result<()> {
    let secret = Arc::new(std::sync::OnceLock::new());
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .with_plugin(PLUGIN, {
            let secret = Arc::clone(&secret);
            move |_| {
                Ok(
                    heph::engine::PluginParts::default().with_presenters(vec![Arc::new(Leaky {
                        secret: Arc::clone(&secret),
                    })]),
                )
            }
        })
        .build()?;
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"leaky-material\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"helper": {{"presenter": "{PLUGIN}.leaky"}}}})"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["true > o.txt"])"#,
    );
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let m = heph::htmatcher::Matcher::Addr(addr.clone());
    let run = crate::run_json::run_json(&ws.engine, &m, &["--json"], None).await;
    assert!(run.res.is_err(), "//app:a must fail");
    ws.engine.failure_slots().writes_drained().await;
    let secret = secret.get().cloned().expect("presented");
    assert!(secret.len() >= 32, "{secret}");
    let entries = serde_json::to_string(&run.entries)?;
    assert!(
        entries.contains("leaky cannot present with [redacted]"),
        "the failure, its secret scrubbed: {entries}"
    );
    for (what, text) in [
        ("run --json", entries.clone()),
        ("the report", run.report.clone()),
        (
            "inspect failure --json",
            crate::failure_secrets::inspect_json(&ws.engine, "//app:a")?,
        ),
    ] {
        assert!(!text.contains(&secret), "{what} holds the secret:\n{text}");
    }
    Ok(())
}

// -- a listener under a runner ------------------------------------------------

/// The remedy [`Listening`] declares, which the warning ends with.
const HINT: &str = "present it without the listener";

/// A presenter that declares a listener, with a remedy, and renders nothing.
struct Listening;

impl CredentialPresenter for Listening {
    fn name(&self) -> &str {
        "listening"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            listener: Some(hplugin::credential::ListenerDecl {
                unreachable_hint: HINT.to_string(),
                ..hplugin::credential::ListenerDecl::default()
            }),
            ..PresenterDecl::default()
        }
    }

    fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }
}

/// An exec runner that runs the target here and says whether it isolates
/// the network: the only thing the warning asks of a runner.
struct Here {
    name: &'static str,
    isolates: bool,
}

#[async_trait::async_trait]
impl hexecrunner::registry::ExecRunner for Here {
    fn name(&self) -> &str {
        self.name
    }

    async fn prepare(
        &self,
        _ctx: &hexecrunner::registry::RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }

    fn isolates_network(&self) -> bool {
        self.isolates
    }
}

/// [`Here`] as the host holds a cdylib's runner: exported through the SDK
/// and wrapped by the host, so its answer crosses the seam a plugin's does.
fn exported(name: &'static str, isolates: bool) -> Arc<dyn hexecrunner::registry::ExecRunner> {
    Arc::new(hplugin_stabby::runner::PluginRunner::new(
        name.to_string(),
        hplugin_sdk::stabby::make_dyn_runner(Arc::new(Here { name, isolates })),
    ))
}

/// A workspace with a credential presented through [`Listening`], two runner
/// targets naming a runner that isolates the network (`//xr:isolated`) and
/// one that does not (`//xr:shared`), and a consumer per runner and one
/// with none (`//app:none`).
fn listener_workspace() -> anyhow::Result<htestkit::Workspace> {
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .with_plugin(PLUGIN, |_| {
            let mut parts =
                heph::engine::PluginParts::default().with_presenters(vec![Arc::new(Listening)]);
            parts.runners.push(exported("isolated", true));
            parts.runners.push(exported("shared", false));
            Ok(parts)
        })
        .build()?;
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"listened\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"helper": {{"presenter": "{PLUGIN}.listening"}}}})"#
        ),
    );
    let runner = |name: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", out = "runner.json", run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-{name}", "runner": "{name}", "config": {{}}}}
JSON""")
"#
        )
    };
    ws.write_build_file("xr", &(runner("isolated") + &runner("shared")));
    let consumer = |name: &str, runner: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], {runner} run = ["true > o.txt"])
"#
        )
    };
    ws.write_build_file(
        "app",
        &[
            consumer("isolated", r#"runner = "//xr:isolated","#),
            consumer("shared", r#"runner = "//xr:shared","#),
            consumer("none", ""),
        ]
        .concat(),
    );
    Ok(ws)
}

/// G2: a run through a runner that says it isolates the network is warned
/// that it cannot reach the credential's listener, naming the credential,
/// the runner and the presenter's remedy. A run through a runner that shares
/// the host's network (devenv's `session`, `wrap`, `local`) is not, nor is a
/// run with no runner.
#[tokio::test]
async fn a_listener_is_warned_about_only_under_a_runner_that_isolates_the_network()
-> anyhow::Result<()> {
    let ws = listener_workspace()?;
    let (res, warnings) =
        crate::codegen_index_write::capture_warnings(ws.run("//app:isolated")).await;
    res?;
    let line = warnings
        .lines()
        .find(|l| l.contains("on this host's loopback"))
        .unwrap_or_else(|| panic!("the isolated run is warned about:\n{warnings}"));
    for needle in [
        "credential //auth:t",
        "the runner //xr:isolated, which isolates the network",
        HINT,
    ] {
        assert!(line.contains(needle), "{needle:?} in {line}");
    }

    for quiet in ["//app:shared", "//app:none"] {
        let (res, warnings) = crate::codegen_index_write::capture_warnings(ws.run(quiet)).await;
        res?;
        assert!(
            !warnings.contains("on this host's loopback"),
            "{quiet} is not warned about:\n{warnings}"
        );
    }
    Ok(())
}
