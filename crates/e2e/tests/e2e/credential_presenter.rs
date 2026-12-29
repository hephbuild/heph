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
use anyhow::Context as _;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::fault_provider::{FaultProvider, Faults, Heard};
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

#[async_trait::async_trait]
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

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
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
    let rendered =
        hcore::blocking::block_on(presenter.render(engine.presenter_reservations(), req))?;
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
        credential_shims: BTreeMap::new(),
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

#[async_trait::async_trait]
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

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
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

/// The variable that [`Handing`] renders.
const HANDED: &str = "HEPH_E2E_HANDED";

/// Hands the target the secret of its listener in [`HANDED`].
struct Handing;

#[async_trait::async_trait]
impl CredentialPresenter for Handing {
    fn name(&self) -> &str {
        "handing"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: vec![EnvName::Exact(HANDED.to_owned())],
            listener: Some(hplugin::credential::ListenerDecl::default()),
            ..PresenterDecl::default()
        }
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let listener = req.listener.as_ref().context("no listener")?;
        let mut out = Rendered::default();
        out.env.insert(HANDED.to_owned(), listener.secret.clone());
        Ok(out)
    }
}

/// `secret` in base64, alone and behind a user as in a `Basic` header, where it begins elsewhere in a
/// group of three bytes.
fn in_base64(secret: &str) -> [String; 2] {
    use base64::Engine as _;
    [secret.to_owned(), format!("user:{secret}")]
        .map(|text| base64::engine::general_purpose::STANDARD.encode(text))
}

/// The bash driver, which fails after the command and quotes [`HANDED`] in its error and in how the
/// process ended: as it is, in a URL and in base64. It keeps the value for the test.
struct Quoting {
    bash: heph::pluginexec::Driver,
    secret: Arc<std::sync::OnceLock<String>>,
}

#[async_trait::async_trait]
impl ManagedDriver for Quoting {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "quoting".to_owned(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }

    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }

    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let mut mounts = req.request.credentials.iter();
        let secret = mounts.find_map(|mount| mount.env.get(HANDED).cloned());
        let secret = secret.context("the presenter rendered nothing")?;
        drop(self.secret.set(secret.clone()));
        ManagedDriver::run(&self.bash, req, ctoken).await?;
        let [alone, basic] = in_base64(&secret);
        let status = format!("ended with token={secret}, id {alone} and Basic {basic}");
        let ended = hplugin::error::ProcessFailed::new(status, None);
        Err(anyhow::Error::from(ended).context(format!(
            "asked http://user:{secret}@127.0.0.1/?t={secret} with id {alone} and Basic {basic}"
        )))
    }
}

/// What a driver quotes of the listener's secret, which its presenter handed the target, is nowhere that a
/// failed run is told of: not as it is, and not in base64.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_run_says_its_listeners_secret_in_no_form() -> anyhow::Result<()> {
    let secret = Arc::new(std::sync::OnceLock::new());
    let app = heph::htaddr::parse_addr("//app:a")?;
    let made = heph::htaddr::parse_addr("//gen:made")?;
    // A provider that builds the target to answer.
    let heard = Heard::default();
    let provider = FaultProvider::new(
        vec![heph::pluginstatictarget::Target {
            addr: made.format(),
            driver: "quoting".to_owned(),
            ..Default::default()
        }],
        Faults {
            builds: vec![(made.clone(), app.clone())],
            heard: Some(heard.clone()),
            ..Faults::default()
        },
    )?;
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(Quoting {
            bash: heph::pluginexec::Driver::new_bash(),
            secret: Arc::clone(&secret),
        }))
        .with_plugin(PLUGIN, |_| {
            Ok(heph::engine::PluginParts::default().with_presenters(vec![Arc::new(Handing)]))
        })
        .build()?;
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"handing-material\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"helper": {{"presenter": "{PLUGIN}.handing"}}}})"#
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "a", driver = "quoting", cache = False,
       credentials = ["//auth:t"], run = ["echo printed ${HANDED}"])"#
        ),
    );
    let both = [&app, &made].map(|addr| heph::htmatcher::Matcher::Addr(addr.clone()));
    let both = heph::htmatcher::Matcher::Or(both.to_vec());
    let run = crate::run_json::run_json(&ws.engine, &both, &["--json"], None).await;
    assert!(run.res.is_err(), "//app:a must fail");
    ws.engine.failure_slots().writes_drained().await;
    let secret = secret.get().cloned().expect("the driver ran");
    assert!(secret.len() >= 32, "{secret}");

    let slot = ws.engine.failure_slots().slot_dir(&app);
    let read = |name: &str| {
        std::fs::read_to_string(slot.join(name)).with_context(|| format!("the slot's {name}"))
    };
    let heard = std::mem::take(&mut *heard.lock());
    assert_eq!(heard.len(), 1, "the provider built //app:a once");
    let entries = serde_json::to_string(&run.entries)?;
    let events = serde_json::to_string(&run.events)?;
    let inspected = crate::failure_secrets::inspect_json(&ws.engine, "//app:a")?;
    let log = read("log.txt")?;
    let texts = [
        ("an event", events.clone()),
        ("run --json", entries.clone()),
        ("a box", run.boxes.clone()),
        ("the report", run.report.clone()),
        ("inspect failure --json", inspected.clone()),
        ("the kept log", log.clone()),
        ("the kept record", read("diagnostic.json")?),
        ("what the provider hears", format!("{heard:?}")),
    ];
    // Of base64 the last characters may stay, which have a bit or two of the secret: a piece is 16.
    let encoded = in_base64(&secret);
    let pieces = encoded.iter().flat_map(|e| {
        let ends = 16..=e.len();
        ends.filter_map(|end| e.get(end - 16..end))
    });
    let pieces: Vec<&str> = pieces.collect();
    let mut leaks = Vec::new();
    for (what, text) in &texts {
        if text.contains(&secret) {
            leaks.push(format!("{what}, as it is"));
        }
        if pieces.iter().any(|piece| text.contains(piece)) {
            leaks.push(format!("{what}, in base64"));
        }
    }
    assert!(leaks.is_empty(), "the secret is in: {leaks:#?}");

    // The texts are there, and say the rest.
    for text in [&events, &entries, &inspected] {
        assert!(
            text.contains(
                "asked http://user:[redacted]@127.0.0.1/?t=[redacted] with id [redacted]"
            ),
            "{text}"
        );
    }
    assert!(
        events.contains("ended with token=[redacted], id"),
        "{events}"
    );
    assert!(log.contains("printed [redacted]"), "{log}");
    Ok(())
}

// -- a listener under a runner ------------------------------------------------

/// The remedy [`Listening`] declares, which the refusal ends with.
const HINT: &str = "present it without the listener";

/// A presenter that declares a listener, with a remedy, and renders nothing.
struct Listening;

#[async_trait::async_trait]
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

    async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }
}

/// A helper presenter: it answers on the helper socket, and hands the target
/// the helper's argv in `HEPH_E2E_HELPER` when its config says `"hand":
/// true` — as a kubeconfig's `exec` does — and nothing otherwise, as an AWS
/// web identity registers a helper it never names.
struct Calling;

#[async_trait::async_trait]
impl CredentialPresenter for Calling {
    fn name(&self) -> &str {
        "calling"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: vec![EnvName::Exact("HEPH_E2E_HELPER".to_string())],
            responds: true,
            ..PresenterDecl::default()
        }
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let mut out = Rendered::default();
        if req.config.get("hand").and_then(serde_json::Value::as_bool) == Some(true)
            && let Some(helper) = &req.helper
        {
            out.env.insert(
                "HEPH_E2E_HELPER".to_string(),
                format!("{} {}", helper.command.display(), helper.args.join(" ")),
            );
        }
        Ok(out)
    }

    async fn respond(&self, _req: &hplugin::credential::RespondRequest) -> anyhow::Result<Vec<u8>> {
        Ok(b"{}".to_vec())
    }
}

/// An exec runner that runs the target here and answers the route question
/// from a switch the test flips: [`ClientRoute::Direct`] when it is on.
///
/// [`ClientRoute::Direct`]: hexecrunner::client::ClientRoute::Direct
struct Switched(Arc<std::sync::atomic::AtomicBool>);

#[async_trait::async_trait]
impl hexecrunner::registry::ExecRunner for Switched {
    fn name(&self) -> &str {
        "switched"
    }

    async fn prepare(
        &self,
        _ctx: &hexecrunner::registry::RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }

    fn host_route(&self) -> Option<&dyn hexecrunner::registry::HostRoute> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl hexecrunner::registry::HostRoute for Switched {
    async fn route_to_client(
        &self,
        _ctx: &hexecrunner::registry::RunnerCtx<'_>,
        _endpoint: &hexecrunner::client::ClientEndpoint,
    ) -> hexecrunner::client::ClientRoute {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            hexecrunner::client::ClientRoute::Direct
        } else {
            hexecrunner::client::ClientRoute::unreachable("switched off")
        }
    }
}

/// A `docker` stub for the oci runner: `info` reports a daemon named
/// `daemon` (`$(uname -n)` is this host's), `exec` runs the target's command
/// here with its `-w`/`-e`, and anything else (`image inspect`, `run -d`,
/// `inspect`) prints a digest.
fn docker_stub(dir: &Path, daemon: &str) -> anyhow::Result<std::path::PathBuf> {
    let docker = dir.join("docker");
    let script = format!(
        r#"#!/bin/sh
case "$1" in
info) echo "{{\"Name\":\"{daemon}\",\"SecurityOptions\":[\"name=seccomp,profile=builtin\"]}}" ;;
exec)
  shift
  cwd=.
  while [ $# -gt 0 ]; do
    case "$1" in
      -i|-t) shift ;;
      -w) cwd="$2"; shift 2 ;;
      -e) export "$2"; shift 2 ;;
      *) break ;;
    esac
  done
  shift
  cd "$cwd" && exec "$@" ;;
*) echo sha256:stub ;;
esac
"#
    );
    hcore::fsutil::write_executable(&docker, script.as_bytes())?;
    Ok(docker)
}

/// A workspace whose credentials present through a listener ([`Listening`],
/// `//auth:listen`), a helper the rendering hands the target
/// (`//auth:helper`) and a helper it does not (`//auth:silent`). Runner
/// targets: `//xr:wrap` (builtin, here), `//xr:switched` ([`Switched`],
/// crossing the plugin seam, on when `on` is), and oci runners on the
/// container's own network (`//xr:oci`) and the host's (`//xr:oci_host`),
/// whose `docker` stub names its daemon `daemon`. A consumer
/// `//app:<credential>_<runner>` per pair used below, and one with no runner.
fn listener_workspace(
    daemon: &str,
    on: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<(htestkit::Workspace, tempfile::TempDir)> {
    let bin = tempfile::tempdir()?;
    let docker = docker_stub(bin.path(), daemon)?
        .to_string_lossy()
        .into_owned();
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .with_plugin(PLUGIN, move |_| {
            let mut parts = heph::engine::PluginParts::default()
                .with_presenters(vec![Arc::new(Listening), Arc::new(Calling)]);
            // As the host holds a cdylib's runner: exported through the SDK
            // and wrapped by the host, so its answer crosses the seam.
            parts
                .runners
                .push(Arc::new(hplugin_stabby::runner::PluginRunner::new(
                    "switched".to_string(),
                    hplugin_sdk::stabby::make_dyn_runner(Arc::new(Switched(Arc::clone(&on)))),
                )));
            Ok(parts)
        })
        // The runner is what the oci cdylib hands the host; in process it
        // joins the plugin's parts.
        .with_plugin("oci", move |init| {
            let mut parts = heph::engine::PluginParts::default().with_managed_driver(Box::new(
                hplugin_oci::pluginoci::runner::Driver::new(init.home.to_path_buf())
                    .with_docker_bin(docker.clone()),
            ));
            parts.runners.push(Arc::new(
                hplugin_oci::pluginoci::exec_runner::OciRunner::new(),
            ));
            Ok(parts)
        })
        .build()?;
    let credential = |name: &str, present: &str| {
        format!(
            r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"t-{name}\"}}'"],
           fields = {{"token": "token"}})],
       present = {present})
"#
        )
    };
    ws.write_build_file(
        "auth",
        &[
            credential(
                "listen",
                &format!(r#"{{"helper": {{"presenter": "{PLUGIN}.listening"}}}}"#),
            ),
            credential(
                "helper",
                &format!(r#"{{"helper": {{"presenter": "{PLUGIN}.calling", "hand": True}}}}"#),
            ),
            credential(
                "silent",
                &format!(r#"{{"helper": {{"presenter": "{PLUGIN}.calling"}}}}"#),
            ),
        ]
        .concat(),
    );
    let json_runner = |name: &str, runner: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", out = "runner.json", run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-{name}", "runner": "{runner}", "config": {{}}}}
JSON""")
"#
        )
    };
    ws.write_build_file(
        "xr",
        &[
            json_runner("wrap", "wrap"),
            json_runner("switched", "switched"),
            r#"target(name = "oci", driver = "oci.runner", image = "img")
target(name = "oci_host", driver = "oci.runner", image = "img", run_args = ["--network=host"])
"#
            .to_string(),
        ]
        .concat(),
    );
    let consumer = |cred: &str, runner: &str| {
        let (name, runner) = if runner.is_empty() {
            (format!("{cred}_none"), String::new())
        } else {
            (
                format!("{cred}_{runner}"),
                format!(r#"runner = "//xr:{runner}","#),
            )
        };
        format!(
            r#"target(name = "{name}", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:{cred}"], {runner} run = ["true > o.txt"])
"#
        )
    };
    let mut app = String::new();
    for cred in ["listen", "helper", "silent"] {
        for runner in ["", "wrap", "switched", "oci", "oci_host"] {
            app.push_str(&consumer(cred, runner));
        }
    }
    ws.write_build_file("app", &app);
    Ok((ws, bin))
}

/// The refusal a run through a runner with no route to the client ends in,
/// as its failure record carries it, and the record's message.
async fn refused(
    ws: &htestkit::Workspace,
    addr: &str,
) -> anyhow::Result<(
    hcore::failure::ClientUnreachableData,
    hcore::failure::FailureRecord,
)> {
    let rs = ws.engine.new_state();
    let res = Arc::clone(&ws.engine)
        .result_addr(
            rs.clone(),
            &heph::htaddr::parse_addr(addr)?,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    anyhow::ensure!(res.is_err(), "{addr} must be refused");
    let failures = rs.take_failures();
    let [failure] = failures.as_slice() else {
        anyhow::bail!("{addr}: one failure, got {}", failures.len());
    };
    anyhow::ensure!(failure.addr.format() == addr, "{addr}: {:?}", failure.addr);
    let record = failure.record.as_ref().clone();
    let refusal = record
        .client_unreachable
        .clone()
        .ok_or_else(|| anyhow::anyhow!("{addr}: a typed refusal: {record:?}"))?;
    Ok((refusal, record))
}

/// `heph run <addr> --json`'s record of a refused run, and `heph inspect
/// failure <addr> --json`'s view of its slot.
async fn refusal_json(
    ws: &htestkit::Workspace,
    addr: &str,
) -> anyhow::Result<(serde_json::Value, serde_json::Value)> {
    let at = heph::htaddr::parse_addr(addr)?;
    let m = heph::htmatcher::Matcher::Addr(at.clone());
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        crate::run_json::run_json(&ws.engine, &m, &["--json"], None),
    )
    .await?;
    anyhow::ensure!(run.res.is_err(), "{addr} must be refused");
    ws.engine.failure_slots().writes_drained().await;
    let entry = run.entry(addr).clone();
    anyhow::ensure!(
        entry.get("outcome").and_then(serde_json::Value::as_str) == Some("failed"),
        "{entry}"
    );
    let view = heph::commands::inspect::failure::inspect_view(&ws.engine, &at)?
        .ok_or_else(|| anyhow::anyhow!("{addr}: no failure slot"))?;
    Ok((entry, serde_json::to_value(&view)?))
}

/// A run whose process has to reach the client (a listener, a helper its
/// rendering hands it) runs here, and through a runner that says the target
/// reaches this host (`wrap`; an oci container on the host network of a
/// daemon on this host). Through an oci container on its own network, or on
/// the host network of a daemon elsewhere (`docker-desktop`), it is refused
/// before its command starts, naming the target, the credential, the
/// presenter, the runner, the runner's reason and the presenter's remedy.
/// The helper socket is never reachable from a container; a helper the
/// rendering never names asks nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_with_no_route_to_the_client_is_refused() -> anyhow::Result<()> {
    let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (ws, _bin) = listener_workspace("$(uname -n)", Arc::clone(&on))?;
    for runs in [
        "//app:listen_none",
        "//app:listen_wrap",
        "//app:listen_oci_host",
        "//app:helper_none",
        "//app:helper_wrap",
        "//app:silent_oci",
    ] {
        ws.run(runs)
            .await
            .map_err(|e| anyhow::anyhow!("{runs} runs: {e:#}"))?;
    }

    let (r, rec) = refused(&ws, "//app:listen_oci").await?;
    assert_eq!(r.credential, "//auth:listen");
    assert_eq!(r.component, format!("{PLUGIN}.listening"));
    assert_eq!(r.runner, "//xr:oci");
    assert_eq!(
        r.kind,
        hcore::failure::ClientUnreachableData::LOOPBACK,
        "{r:?}"
    );
    assert!(r.endpoint.starts_with("127.0.0.1:"), "{r:?}");
    assert!(r.reason.contains("a network of its own"), "{}", r.reason);
    // Refused before the command started, with the presenter's remedy.
    assert_eq!(rec.failed_in, hcore::events::FailedIn::BeforeRun, "{rec:?}");
    assert!(rec.exit.is_none(), "{rec:?}");
    let msg = &rec.diagnostic.message;
    for needle in ["//app:listen_oci cannot run", "the runner //xr:oci", HINT] {
        assert!(msg.contains(needle), "{needle:?} in {msg}");
    }

    // `run --json` and `inspect failure --json` carry the refusal typed,
    // the same object in both, and never the credential's material.
    let (run, inspect) = refusal_json(&ws, "//app:listen_oci").await?;
    let typed = &run["client_unreachable"];
    assert_eq!(typed["credential"], "//auth:listen", "{run}");
    assert_eq!(typed["component"], format!("{PLUGIN}.listening"), "{run}");
    assert_eq!(typed["kind"], "loopback", "{run}");
    // Each run listens on a port of its own.
    let endpoint = typed["endpoint"].as_str().unwrap_or_default();
    assert!(endpoint.starts_with("127.0.0.1:"), "{run}");
    assert_eq!(typed["runner"], "//xr:oci", "{run}");
    assert_eq!(typed["reason"], r.reason.as_str(), "{run}");
    assert_eq!(
        inspect["client_unreachable"], *typed,
        "inspect and run agree"
    );
    for json in [&run, &inspect] {
        assert!(!json.to_string().contains("t-listen"), "material in {json}");
    }

    let (r, _) = refused(&ws, "//app:helper_oci_host").await?;
    let (run, inspect) = refusal_json(&ws, "//app:helper_oci_host").await?;
    assert_eq!(run["client_unreachable"]["kind"], "helper_socket", "{run}");
    assert_eq!(inspect["client_unreachable"], run["client_unreachable"]);
    assert_eq!(r.credential, "//auth:helper");
    assert_eq!(r.component, format!("{PLUGIN}.calling"));
    assert_eq!(
        r.kind,
        hcore::failure::ClientUnreachableData::HELPER_SOCKET,
        "{r:?}"
    );
    assert!(r.reason.contains("helper socket"), "{}", r.reason);

    // Across the plugin seam, the runner's own words.
    on.store(false, std::sync::atomic::Ordering::SeqCst);
    let (r, _) = refused(&ws, "//app:listen_switched").await?;
    assert_eq!(r.reason, "switched off");
    Ok(())
}

/// A daemon that does not run on this host (Docker Desktop's VM) gives a
/// host-network container the VM's loopback: the run is refused, naming
/// the daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_network_container_on_a_daemon_elsewhere_is_refused() -> anyhow::Result<()> {
    let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (ws, _bin) = listener_workspace("docker-desktop", on)?;
    let (r, _) = refused(&ws, "//app:listen_oci_host").await?;
    assert_eq!(r.runner, "//xr:oci_host");
    assert!(r.reason.contains("`docker-desktop`"), "{}", r.reason);
    Ok(())
}

/// The route is the runner's answer at run time, and reaches no key: the
/// runner's and the consumer's `hashin` are the same whichever way it is
/// answered, and a refused run cached nothing, so the next run, answered
/// the other way, runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_route_moves_no_cache_key() -> anyhow::Result<()> {
    let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (ws, _bin) = listener_workspace("$(uname -n)", Arc::clone(&on))?;
    let keys = || async {
        let mut keys = Vec::new();
        for addr in ["//xr:switched", "//app:listen_switched"] {
            let meta = Arc::clone(&ws.engine)
                .meta(ws.engine.new_state(), &heph::htaddr::parse_addr(addr)?)
                .await?;
            keys.push(meta.hashin.clone());
        }
        anyhow::Ok(keys)
    };
    let refused_keys = keys().await?;
    refused(&ws, "//app:listen_switched").await?;
    assert_eq!(keys().await?, refused_keys, "after the refusal");
    on.store(true, std::sync::atomic::Ordering::SeqCst);
    ws.run("//app:listen_switched").await?;
    assert_eq!(keys().await?, refused_keys, "answered the other way");
    Ok(())
}
