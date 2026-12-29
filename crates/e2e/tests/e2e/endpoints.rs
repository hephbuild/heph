#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Endpoints at `get_def` (EP2, EP9): only an entrypoint declares them,
//! every reference names a declared one and every declared one is
//! referenced, `${endpoint:…}` reaches no field that shapes the graph, and
//! `program` is a single-output dep. At run (EP1, EP5, EP8): what
//! `--endpoint` binds reaches the target and nothing else, and the run says
//! what it bound as it starts. Prepare (ED14, ED17): builds the closure,
//! takes no lock and creates no sandbox, and predicts the paths the run with
//! the same ID uses, live run or not.

use crate::common::Workspace;
use anyhow::Context as _;
use hcore::events::{BoundEndpoint, BuildEventKind, CacheOutcomeKind};
use hcore::process::Exit;
use heph::engine::{
    Engine, InvocationId, InvocationStartHook, InvocationStarted, InvokeOutcome, InvokeRequest,
    PrepareRequest, PreparedInvocation,
};
use heph::htaddr::parse_addr;
use hmodel::endpoint::EndpointName;
use hplugin::driver::EndpointBinding;
use std::ffi::OsString;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn read(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

/// `addr`'s `get_def` error, flattened; panics when it resolves.
async fn def_error(e: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    match Arc::clone(e)
        .get_def(e.new_state(), &parse_addr(addr)?)
        .await
    {
        Ok(_) => panic!("{addr}: def resolved"),
        Err(err) => Ok(format!("{err:#}")),
    }
}

fn assert_has(what: &str, err: &str, needles: &[&str]) {
    for n in needles {
        assert!(err.contains(n), "{what}: {n:?} missing from: {err}");
    }
}

const DEBUG: &str = r#"endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345)}"#;

/// A non-entrypoint declaring endpoints is refused at `get_def`, naming it,
/// whether or not a field references one; and a non-entrypoint's literal
/// `${endpoint:…}` is refused with no endpoint declared (EP2, ED19).
#[tokio::test]
async fn endpoint_only_on_entrypoint() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "built", driver = "bash", run = "echo a > $OUT", out = "o.txt", {DEBUG})
target(name = "refs", driver = "bash", run = "echo ${{endpoint:debug}} > $OUT", out = "o.txt", {DEBUG})
target(name = "literal", driver = "bash", run = "echo ${{endpoint:debug}} > $OUT", out = "o.txt")
target(name = "ok", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}", {DEBUG})
"#
        ),
    );
    let e = &ws.engine;
    assert_has(
        "built",
        &def_error(e, "//p:built").await?,
        &[
            "//p:built declares endpoints (only `debug`)",
            "only an entrypoint",
        ],
    );
    for t in ["//p:refs", "//p:literal"] {
        assert_has(
            t,
            &def_error(e, t).await?,
            &[t, "reads ${endpoint:debug}", "only an entrypoint"],
        );
    }
    Arc::clone(e)
        .get_def(e.new_state(), &parse_addr("//p:ok")?)
        .await?;
    Ok(())
}

/// `${endpoint:nope}` names no declared endpoint and is refused, listing the
/// declared ones; a declared endpoint no field references is refused (EP2,
/// ED9). A reference in `env` counts as a use.
#[tokio::test]
async fn endpoint_ref_must_be_declared_and_used() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "undeclared", driver = "bash", entrypoint = True, run = "echo ${{endpoint:nope}} ${{endpoint:debug}}", {DEBUG})
target(name = "none", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}")
target(name = "unused", driver = "bash", entrypoint = True, run = "echo hi", {DEBUG})
target(name = "one_unused", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}",
    endpoints = {{"debug": heph.core.endpoint(protocol = "delve", port = 2345),
                 "aux": heph.core.endpoint(protocol = "v8-inspector", port = 9229)}})
target(name = "in_env", driver = "bash", entrypoint = True, run = "echo $L", env = {{"L": "${{endpoint:debug}}"}}, {DEBUG})
"#
        ),
    );
    let e = &ws.engine;
    assert_has(
        "undeclared",
        &def_error(e, "//p:undeclared").await?,
        &[
            "//p:undeclared",
            "${endpoint:nope}",
            "declares only `debug`",
        ],
    );
    assert_has(
        "none",
        &def_error(e, "//p:none").await?,
        &["//p:none", "${endpoint:debug}", "declares no endpoints"],
    );
    assert_has(
        "unused",
        &def_error(e, "//p:unused").await?,
        &[
            "//p:unused declares the endpoint `debug`",
            "no field references",
        ],
    );
    assert_has(
        "one_unused",
        &def_error(e, "//p:one_unused").await?,
        &["endpoint `aux`", "no field references"],
    );
    Arc::clone(e)
        .get_def(e.new_state(), &parse_addr("//p:in_env")?)
        .await?;
    Ok(())
}

/// `${endpoint:debug}` in a field that shapes the graph or identity, in what
/// a dependent inherits, in a credential declaration, or in a non-entrypoint
/// template's vars is refused, on an entrypoint that otherwise declares and
/// uses it (EP1, EP2, ED19).
#[tokio::test]
async fn endpoint_ref_refused_outside_run_fields() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("p/conf.j2", "{{ addr }}\n");
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.env(["ENDPOINTS_NEVER_READ"])],
       present = {"env": {"C": "${endpoint:debug}"}})"#,
    );
    let ep = |name: &str, extra: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}", {DEBUG}, {extra})"#
        )
    };
    ws.write_build_file(
        "p",
        &[
            ep("deps", r#"deps = ["${endpoint:debug}"]"#),
            // An entrypoint takes no runner at all (O8): a build target's.
            r#"target(name = "runner", driver = "bash", run = "echo x > $OUT", out = "r", runner = "${endpoint:debug}")"#.to_owned(),
            ep("cred", r#"credentials = ["//auth:c"]"#),
            ep("inherits", r#"deps = [":tr"]"#),
            r#"target(name = "outs", driver = "bash", run = "echo x > $OUT", out = "${endpoint:debug}")"#.to_owned(),
            r#"target(name = "tr", driver = "bash", run = "echo x > $OUT", out = "t.txt",
       transitive = {"env": {"R": "${endpoint:debug}"}})"#
                .to_owned(),
            r#"target(name = "tpl", driver = "template", src = file("conf.j2"), out = "conf",
       vars = {"addr": "${endpoint:debug}"})"#
                .to_owned(),
        ]
        .join("\n"),
    );
    // Its own package: a label is checked as the file evaluates, which
    // takes the whole package down.
    ws.write_build_file("l", &ep("labels", r#"labels = ["${endpoint:debug}"]"#));
    let e = &ws.engine;
    // Each needle is the refusal's reason, not the reference text: a field
    // that took the reference as a plain string would fail on it too (an
    // address `${endpoint:debug}`), for the wrong reason.
    let deferred = "`${endpoint:debug}` is a deferred value reference, and this field does not \
                    accept one";
    let field = |f: &str| format!("{f}: {deferred}");
    for (t, needles) in [
        ("//p:deps", vec![field("parse `deps`")]),
        ("//p:runner", vec![field("parse `runner`")]),
        (
            "//l:labels",
            vec![r#"invalid label "${endpoint:debug}""#.to_owned()],
        ),
        // The credential plugin refuses the kind at parse; the host's own
        // `refuse_in_credential` holds every other plugin to it.
        (
            "//p:cred",
            vec![
                "references credential //auth:c".to_owned(),
                r#"parse `present`: unknown template kind "endpoint" in `C`"#.to_owned(),
            ],
        ),
        (
            "//p:inherits",
            vec!["`transitive` has a reference in `env.R`, `${endpoint:debug}`".to_owned()],
        ),
        ("//p:outs", vec![field("parse `out`")]),
        (
            "//p:tpl",
            vec![
                "`vars.addr` reads ${endpoint:debug}, but only an entrypoint (`entrypoint = True`) \
                 has endpoints"
                    .to_owned(),
            ],
        ),
    ] {
        let needles: Vec<&str> = needles.iter().map(String::as_str).collect();
        assert_has(t, &def_error(e, t).await?, &needles);
    }
    Ok(())
}

/// A param's value or default can never carry `${endpoint:debug}` into a
/// field (I4): the address refuses the value, and the declaration refuses
/// the default.
#[tokio::test]
async fn endpoint_param_cannot_inject() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "v", driver = "bash", entrypoint = True, run = "echo ${{param:x}} ${{endpoint:debug}}",
    params = {{"x": heph.core.param()}}, {DEBUG})
"#
        ),
    );
    let e = &ws.engine;
    let value = heph::htaddr::Addr::new(
        parse_addr("//p:v")?.package.clone(),
        "v".to_owned(),
        [("x".to_owned(), "${endpoint:debug}".to_owned())].into(),
    );
    let err = Arc::clone(e)
        .get_def(e.new_state(), &value)
        .await
        .err()
        .map(|e| format!("{e:#}"))
        .expect("a value holding ${endpoint:debug} is refused");
    assert_has(
        "value",
        &err,
        &["param `x`: `${endpoint:debug}` is not a param value: it contains `${`"],
    );

    ws.write_build_file(
        "q",
        &format!(
            r#"
target(name = "d", driver = "bash", entrypoint = True, run = "echo ${{param:x}} ${{endpoint:debug}}",
    params = {{"x": heph.core.param(default = "${{endpoint:debug}}")}}, {DEBUG})
"#
        ),
    );
    let e = ws.reopen()?;
    assert_has(
        "default",
        &def_error(&e, "//q:d").await?,
        &["param `x` default: `${endpoint:debug}` is not a param value"],
    );
    Ok(())
}

/// `program` is one of the target's deps whose single output is a file: not
/// a non-dep, not a dep with several outputs or a directory, not the target
/// itself, not a family (EP9).
#[tokio::test]
async fn program_must_be_single_output_dep() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ep = |name: &str, program: &str, deps: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", entrypoint = True, run = "echo ${{endpoint:debug}}", deps = [{deps}],
    endpoints = {{"debug": heph.core.endpoint(protocol = "gdb-remote", port = 1234, program = "{program}")}})"#
        )
    };
    ws.write_build_file(
        "p",
        &[
            r#"target(name = "bin", driver = "bash", run = "echo x > $OUT", out = "bin")"#
                .to_owned(),
            r#"target(name = "two", driver = "bash", run = "touch a b", out = ["a", "b"])"#
                .to_owned(),
            r#"target(name = "dir", driver = "bash", run = "mkdir d", out = "d/")"#.to_owned(),
            r#"target(name = "fam", driver = "bash", run = "echo ${param:t} > $OUT", out = "f",
    params = {"t": heph.core.param()})"#
                .to_owned(),
            ep("ok", "//p:bin", r#"":bin""#),
            ep("not_dep", "//p:bin", ""),
            ep("several", "//p:two", r#"":two""#),
            ep("directory", "//p:dir", r#"":dir""#),
            ep("itself", "//p:itself", ""),
            ep("family", "//p:fam", r#"":fam""#),
        ]
        .join("\n"),
    );
    let e = &ws.engine;
    Arc::clone(e)
        .get_def(e.new_state(), &parse_addr("//p:ok")?)
        .await?;
    for (t, needle) in [
        ("//p:not_dep", "is not one of its deps"),
        ("//p:several", "declares 2 outputs"),
        ("//p:directory", "not a single file"),
        ("//p:itself", "is the target itself"),
        ("//p:family", "//p:fam"),
    ] {
        assert_has(t, &def_error(e, t).await?, &[t, needle]);
    }
    Ok(())
}

/// The caller's environment for an invocation: a `PATH`, and the file the
/// tool writes what it saw to.
fn caller_env(out: &Path) -> Vec<(OsString, OsString)> {
    vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("HEPH_TEST_OUT".into(), out.as_os_str().to_owned()),
    ]
}

/// What `--endpoint` gives: `(name, port)` pairs.
type Ports<'a> = [(&'a str, u16)];

fn binding(ports: &Ports) -> anyhow::Result<EndpointBinding> {
    let mut b = EndpointBinding::default();
    for (name, port) in ports {
        b.insert(
            EndpointName::new(name)?,
            NonZeroU16::new(*port).context("port 0")?,
        );
    }
    Ok(b)
}

/// An invocation of `addr` in `ws` with `ports` from `--endpoint` and,
/// optionally, an invocation ID.
fn request(
    ws: &Path,
    addr: &str,
    out: &Path,
    ports: &[(&str, u16)],
    id: Option<&str>,
) -> anyhow::Result<InvokeRequest> {
    let mut req =
        InvokeRequest::new(parse_addr(addr)?, ws, caller_env(out)).with_endpoints(binding(ports)?);
    if let Some(id) = id {
        req = req.with_invocation(InvocationId::new(id)?, None);
    }
    Ok(req)
}

/// The tool's exit, or heph's failure flattened.
async fn invoke(e: &Arc<Engine>, req: InvokeRequest) -> Result<Exit, String> {
    match Arc::clone(e).invoke(e.new_state(), req).await {
        Ok(InvokeOutcome::Exited(exit)) => Ok(exit),
        Ok(InvokeOutcome::Failed(err)) | Err(err) => Err(format!("{err:#}")),
        Ok(other) => Err(format!("{other:?}")),
    }
}

/// `--endpoint debug=P` gives the target `127.0.0.1:P`; without it, the
/// declared default. An endpoint the client did not name keeps its default
/// beside one it did: the binding covers every declared endpoint.
#[tokio::test]
async fn endpoint_renders_client_port() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "ep", driver = "bash", entrypoint = True,
    run = 'echo "${endpoint:debug} ${endpoint:dap}" > "$HEPH_TEST_OUT"',
    endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345),
                 "dap": heph.core.endpoint(protocol = "dap-x", port = 4711)})
"#,
    );
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let e = &ws.engine;
    let req = request(root, "//p:ep", &out, &[("debug", 41234)], None)?;
    assert_eq!(invoke(e, req).await, Ok(Exit::Code(0)));
    assert_eq!(read(&out)?, "127.0.0.1:41234 127.0.0.1:4711\n");
    let req = request(root, "//p:ep", &out, &[], None)?;
    assert_eq!(invoke(e, req).await, Ok(Exit::Code(0)));
    assert_eq!(read(&out)?, "127.0.0.1:2345 127.0.0.1:4711\n");
    Ok(())
}

/// The engine refuses what `--endpoint` cannot bind, before anything builds:
/// a name the target does not declare (listing the ones it does), and two
/// endpoints ending on one port, override against another's default and
/// override against override. Swapping two defaults is no collision.
#[tokio::test]
async fn endpoint_binding_refusals() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "dep_marker", driver = "bash", run = "echo d > $OUT", out = "d")
target(name = "ep", driver = "bash", entrypoint = True, deps = [":dep_marker"],
    run = 'echo ${endpoint:a} ${endpoint:b} > "$HEPH_TEST_OUT"',
    endpoints = {"a": heph.core.endpoint(protocol = "x", port = 1234),
                 "b": heph.core.endpoint(protocol = "y", port = 1235)})
"#,
    );
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let e = &ws.engine;
    let cases: [(&Ports, &[&str]); 3] = [
        (
            &[("nope", 1)],
            &["//p:ep", "--endpoint nope=1", "only `a`, `b`"],
        ),
        (
            &[("a", 1235)],
            &["`a` (by --endpoint) and `b` (by default)", "port 1235"],
        ),
        (
            &[("a", 7), ("b", 7)],
            &["`a` (by --endpoint) and `b` (by --endpoint)", "port 7"],
        ),
    ];
    for (ports, needles) in cases {
        let err = invoke(e, request(root, "//p:ep", &out, ports, None)?)
            .await
            .expect_err("refused");
        assert_has(&format!("{ports:?}"), &err, needles);
    }
    assert!(!out.exists(), "nothing ran");
    let built = |cache: &[u8]| cache.windows(10).any(|w| w == b"dep_marker");
    let cache = ws.engine.home.join("cache");
    assert!(!built(&haystack(&cache)?), "nothing built");
    let req = request(root, "//p:ep", &out, &[("a", 1235), ("b", 1234)], None)?;
    assert_eq!(invoke(e, req).await, Ok(Exit::Code(0)));
    assert_eq!(read(&out)?, "127.0.0.1:1235 127.0.0.1:1234\n");
    assert!(
        built(&haystack(&cache)?),
        "the scan sees the dep once built"
    );
    Ok(())
}

/// A field holding both `${endpoint:debug}` and `${src://…}` is finished by
/// the managed layer once the artifact is staged, with the address from the
/// run's own binding (ED15).
#[tokio::test]
async fn endpoint_mixed_with_src_completes() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "cfg", driver = "bash", run = "echo c > $OUT", out = "cfg.txt")
target(name = "ep", driver = "bash", entrypoint = True,
    env = {"X": "${src://p:cfg}|${endpoint:debug}"},
    run = 'test -f "${X%|*}" && echo "${X##*|}" > "$HEPH_TEST_OUT"',
    endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345)})
"#,
    );
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let req = request(root, "//p:ep", &out, &[("debug", 41234)], None)?;
    assert_eq!(invoke(&ws.engine, req).await, Ok(Exit::Code(0)));
    assert_eq!(read(&out)?, "127.0.0.1:41234\n");
    Ok(())
}

/// Every run request the recording driver received: the address and the
/// endpoint binding on it.
type SeenBindings = Arc<std::sync::Mutex<Vec<(String, EndpointBinding)>>>;

/// A build driver that records the endpoint binding of every run request.
struct RecordingDep {
    seen: SeenBindings,
}

#[async_trait::async_trait]
impl hplugin::driver::Driver for RecordingDep {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "recording".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        Ok(hplugin::driver::ParseResponse {
            target_def: hplugin::driver::targetdef::TargetDef {
                addr: req.target_spec.addr.clone(),
                hash: b"recording".to_vec(),
                ..Default::default()
            },
        })
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        Ok(hplugin::driver::ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }
    async fn run<'a, 'io>(
        &self,
        req: hplugin::driver::RunRequest<'a, 'io>,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::RunResponse> {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((req.target.addr.format(), req.endpoints.clone()));
        Ok(hplugin::driver::RunResponse::default())
    }
    async fn run_shell<'a, 'io>(
        &self,
        _req: hplugin::driver::RunRequest<'a, 'io>,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::RunResponse> {
        anyhow::bail!("not a shell test")
    }
}

/// Every path under `dir` and every file's bytes, as one haystack.
fn haystack(dir: &Path) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            out.extend_from_slice(p.to_string_lossy().as_bytes());
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                out.extend(std::fs::read(&p)?);
            }
        }
    }
    Ok(out)
}

async fn def_hash(e: &Arc<Engine>, addr: &str) -> anyhow::Result<Vec<u8>> {
    Ok(Arc::clone(e)
        .get_def(e.new_state(), &parse_addr(addr)?)
        .await?
        .target_def
        .hash
        .clone())
}

/// Nothing about an endpoint reaches a hash (EP1, EP5): the def hash is the
/// same across ports, invocation IDs and an edited default port or
/// protocol; nothing of the entrypoint is cached; and the dep built for the
/// invocation gets a run request with no binding.
#[tokio::test]
async fn endpoint_never_hashed() -> anyhow::Result<()> {
    const BUILD: &str = r#"
target(name = "dep", driver = "recording")
target(name = "cached_dep", driver = "bash", run = "echo d > $OUT", out = "d.txt")
target(name = "entry_unique_name", driver = "bash", entrypoint = True,
    deps = [":dep", ":cached_dep"],
    run = 'echo ${endpoint:debug} > "$HEPH_TEST_OUT"',
    endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345)})
"#;
    let seen: SeenBindings = Arc::default();
    let build = |seen: &SeenBindings| {
        let seen = Arc::clone(seen);
        htestkit::WorkspaceBuilder::new()?
            .with_provider(|init| {
                Box::new(heph::pluginbuildfile::Provider::new(
                    init.root.to_path_buf(),
                    init.runtime.clone(),
                    Arc::clone(&init.functions),
                ))
            })
            .with_managed_driver(Box::new(
                heph::pluginexec::Driver::new_bash().with_host_path(),
            ))
            .with_plugin("recording", move |_| {
                Ok(
                    heph::engine::PluginParts::default().with_driver(Box::new(RecordingDep {
                        seen: Arc::clone(&seen),
                    })),
                )
            })
            .build()
    };
    let ws = build(&seen)?;
    ws.write_build_file("p", BUILD);
    let addr = "//p:entry_unique_name";
    let before = def_hash(&ws.engine, addr).await?;
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let runs: [(&Ports, Option<&str>); 3] = [
        (&[], None),
        (&[("debug", 41234)], Some("a")),
        (&[("debug", 41235)], Some("b")),
    ];
    for (ports, id) in runs {
        let req = request(root, addr, &out, ports, id)?;
        assert_eq!(
            invoke(&ws.engine, req).await,
            Ok(Exit::Code(0)),
            "{ports:?} {id:?}"
        );
    }
    assert_eq!(read(&out)?, "127.0.0.1:41235\n");
    assert_eq!(def_hash(&ws.engine, addr).await?, before, "ports and IDs");

    let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(!seen.is_empty(), "the dep ran");
    for (who, b) in &seen {
        assert_eq!(who, "//p:dep");
        assert!(b.is_empty(), "the dep's run carries no binding: {b:?}");
    }

    let cache = haystack(&ws.engine.home.join("cache"))?;
    let contains = |needle: &str| cache.windows(needle.len()).any(|w| w == needle.as_bytes());
    assert!(contains("cached_dep"), "the scan sees cached addresses");
    assert!(
        !contains("entry_unique_name"),
        "nothing of the entrypoint is cached"
    );

    // An edited default port and protocol, read by a fresh engine over the
    // same root: the def hash does not move.
    let edited = BUILD.replace(
        r#"protocol = "delve", port = 2345"#,
        r#"protocol = "gdb-remote", port = 2346"#,
    );
    assert_ne!(edited, BUILD);
    let ws2 = build(&Arc::default())?;
    ws2.write_build_file("p", BUILD);
    assert_eq!(def_hash(&ws2.engine, addr).await?, before, "a fresh engine");
    let ws3 = build(&Arc::default())?;
    ws3.write_build_file("p", &edited);
    assert_eq!(def_hash(&ws3.engine, addr).await?, before, "edited default");
    Ok(())
}

/// As the tool starts, the run says what it bound (EP8): one
/// `InvocationStart` event and the caller's start hook, carrying every
/// endpoint in name order with its protocol and address, the invocation ID
/// and its sandbox; without an ID, the random sandbox and no ID.
#[tokio::test]
async fn endpoint_start_line() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "ep", driver = "bash", entrypoint = True,
    run = 'echo "${endpoint:debug} ${endpoint:dap}" > "$HEPH_TEST_OUT"',
    endpoints = {"debug": heph.core.endpoint(protocol = "delve", port = 2345),
                 "dap": heph.core.endpoint(protocol = "dap-x", port = 4711)})
"#,
    );
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let expected = vec![
        BoundEndpoint {
            name: "dap".into(),
            protocol: "dap-x".into(),
            address: "127.0.0.1:4711".into(),
        },
        BoundEndpoint {
            name: "debug".into(),
            protocol: "delve".into(),
            address: "127.0.0.1:41234".into(),
        },
    ];
    for id in [Some("vsc-7f3a"), None] {
        let hooked: Arc<std::sync::Mutex<Vec<InvocationStarted>>> = Arc::default();
        let req = request(root, "//p:ep", &out, &[("debug", 41234)], id)?.with_on_start(
            InvocationStartHook::new({
                let hooked = Arc::clone(&hooked);
                move |s| {
                    hooked
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(s.clone())
                }
            }),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = ws.engine.new_state_with_events(false, Some(tx));
        let outcome = Arc::clone(&ws.engine).invoke(rs, req).await?;
        assert!(
            matches!(outcome, InvokeOutcome::Exited(Exit::Code(0))),
            "{outcome:?}"
        );
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let BuildEventKind::InvocationStart {
                addr,
                endpoints,
                invocation,
                sandbox,
            } = ev.kind
            {
                events.push((addr, endpoints, invocation, sandbox));
            }
        }
        let hooked = hooked.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let [started] = &hooked[..] else {
            panic!("{id:?}: one start hook call, got {hooked:?}");
        };
        let [(addr, endpoints, invocation, sandbox)] = &events[..] else {
            panic!("{id:?}: one start event, got {events:?}");
        };
        assert_eq!(addr, "//p:ep");
        assert_eq!(endpoints, &expected);
        assert_eq!(started.endpoints, expected);
        assert_eq!(invocation.as_deref(), id);
        assert_eq!(
            started
                .invocation
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            id
        );
        assert_eq!(
            sandbox.as_deref(),
            Some(&*started.sandbox.to_string_lossy())
        );
        let parent = ws.engine.home.join("sandbox/p/__invoke/ep");
        match id {
            Some(id) => assert_eq!(started.sandbox, parent.join(format!("id-{id}"))),
            None => assert_eq!(started.sandbox.parent(), Some(&*parent)),
        }
    }
    Ok(())
}

/// `ep` serves `debug`, whose program is `:bin`, and `aux`, with none. The
/// tool copies the program at `$HEPH_TEST_PROG` into `$HEPH_TEST_OUT`, after
/// waiting for the file `$HEPH_TEST_GO` to exist.
const PREPARED: &str = r#"
target(name = "bin", driver = "bash", run = "echo bin > $OUT", out = "bin")
target(name = "ep", driver = "bash", entrypoint = True, deps = [":bin"],
    run = 'touch "$HEPH_TEST_OUT.started"; while [ ! -f "$HEPH_TEST_GO" ]; do sleep 0.05; done; echo ${endpoint:debug} ${endpoint:aux} > /dev/null; cat "$HEPH_TEST_PROG" > "$HEPH_TEST_OUT"',
    endpoints = {"debug": heph.core.endpoint(protocol = "gdb-remote", port = 2345, program = "//p:bin"),
                 "aux": heph.core.endpoint(protocol = "dap-x", port = 4711)})
"#;

async fn prepare(
    e: &Arc<Engine>,
    id: &str,
    ports: &Ports<'_>,
) -> anyhow::Result<PreparedInvocation> {
    Arc::clone(e)
        .prepare_invocation(
            e.new_state(),
            PrepareRequest::new(
                parse_addr("//p:ep")?,
                Vec::new(),
                binding(ports)?,
                InvocationId::new(id)?,
            ),
        )
        .await
}

/// The program `prepared` predicts for `debug`, after checking `aux` has
/// none and both carry their bound addresses.
fn debug_program(prepared: &PreparedInvocation) -> PathBuf {
    let [aux, debug] = &prepared.endpoints[..] else {
        panic!("two endpoints: {prepared:?}");
    };
    assert_eq!(
        (&*aux.bound.name, &*aux.bound.address, &aux.program),
        ("aux", "127.0.0.1:4711", &None)
    );
    assert_eq!(
        (&*debug.bound.name, &*debug.bound.address),
        ("debug", "127.0.0.1:41234")
    );
    debug.program.clone().expect("debug's program")
}

/// `prepare_json`'s engine half: prepare builds the closure and invokes
/// nothing (no `id-<ID>`, no `.id-<ID>.lock`, the tool never ran); the run
/// with the same ID then finds `:bin` cached, starts in the sandbox prepare
/// named, and the program is at the path prepare printed while it runs.
#[tokio::test]
async fn prepare_then_invoke() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", PREPARED);
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let e = &ws.engine;
    let prepared = prepare(e, "vsc-7f3a", &[("debug", 41234)]).await?;
    let program = debug_program(&prepared);
    let parent = ws.engine.home.join("sandbox/p/__invoke/ep");
    assert_eq!(prepared.sandbox_ws, parent.join("id-vsc-7f3a/ws"));
    assert_eq!(program, prepared.sandbox_ws.join("p/bin"));
    assert!(
        !parent.join("id-vsc-7f3a").exists(),
        "prepare made a sandbox"
    );
    assert!(!parent.join(".id-vsc-7f3a.lock").exists(), "prepare locked");
    assert!(!out.exists(), "the tool ran");

    // Already there: the tool does not wait.
    let go = root.join("go");
    std::fs::write(&go, "")?;
    let mut env = caller_env(&out);
    env.push(("HEPH_TEST_PROG".into(), program.clone().into_os_string()));
    env.push(("HEPH_TEST_GO".into(), go.into_os_string()));
    let req = InvokeRequest::new(parse_addr("//p:ep")?, root, env)
        .with_endpoints(binding(&[("debug", 41234)])?)
        .with_invocation(InvocationId::new("vsc-7f3a")?, None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let outcome = Arc::clone(&ws.engine).invoke(rs, req).await?;
    assert!(
        matches!(outcome, InvokeOutcome::Exited(Exit::Code(0))),
        "{outcome:?}"
    );
    assert_eq!(read(&out)?, "bin\n", "the program was not at {program:?}");
    let (mut sandbox, mut bin) = (None, Vec::new());
    while let Ok(ev) = rx.try_recv() {
        match ev.kind {
            BuildEventKind::InvocationStart { sandbox: s, .. } => sandbox = s,
            BuildEventKind::CacheOutcome { addr, outcome, .. } if addr == "//p:bin" => {
                bin.push(outcome);
            }
            _ => {}
        }
    }
    let sandbox = PathBuf::from(sandbox.context("no start event")?);
    assert_eq!(sandbox.join("ws"), prepared.sandbox_ws);
    assert_eq!(bin, [CacheOutcomeKind::LocalHit], "prepare built :bin");
    Ok(())
}

/// `--prepare` with the ID of a live run is not refused (it takes no lock)
/// and predicts the paths that run is using.
#[tokio::test]
async fn prepare_during_live_run() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", PREPARED);
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let go = root.join("go");
    let first = prepare(&ws.engine, "live", &[("debug", 41234)]).await?;
    let program = debug_program(&first);

    let mut env = caller_env(&out);
    env.push(("HEPH_TEST_PROG".into(), program.clone().into_os_string()));
    env.push(("HEPH_TEST_GO".into(), go.clone().into_os_string()));
    let req = InvokeRequest::new(parse_addr("//p:ep")?, root, env)
        .with_endpoints(binding(&[("debug", 41234)])?)
        .with_invocation(InvocationId::new("live")?, None);
    let e = Arc::clone(&ws.engine);
    let rs = e.new_state();
    let run = tokio::spawn(async move { e.invoke(rs, req).await });
    let started = root.join("out.started");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the tool never started"
        );
        assert!(!run.is_finished(), "the run ended before its tool started");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let parent = ws.engine.home.join("sandbox/p/__invoke/ep");
    assert!(
        parent.join(".id-live.lock").exists(),
        "the run holds the ID"
    );

    let during = prepare(&ws.engine, "live", &[("debug", 41234)]).await?;
    assert_eq!(during, first);
    assert!(program.is_file(), "{program:?} is not staged");

    std::fs::write(&go, "")?;
    let outcome = run.await??;
    assert!(
        matches!(outcome, InvokeOutcome::Exited(Exit::Code(0))),
        "{outcome:?}"
    );
    assert_eq!(read(&out)?, "bin\n");
    Ok(())
}

/// How many entries `dir` holds; 0 when it does not exist.
fn entries(dir: &Path) -> anyhow::Result<usize> {
    match std::fs::read_dir(dir) {
        Ok(it) => Ok(it.count()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).with_context(|| format!("listing {}", dir.display())),
    }
}

/// `prepare_json`'s "leaves no scratch guard or credential acquisition
/// behind": preparing an entrypoint that declares a credential and a scratch
/// runs neither the credential's source (which leaves a marker) nor makes
/// the scratch's directory; the run with the same ID then acquires both,
/// which proves the two observations can see an acquisition.
#[tokio::test]
async fn prepare_acquires_no_credential_or_scratch() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let (root, out) = (ws.dir.path(), ws.dir.path().join("out"));
    let marker = root.join("acquired");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "touch '{}'; printf '{{\"token\":\"tok\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})"#,
            marker.display()
        ),
    );
    ws.write_build_file(
        "build",
        r#"target(name = "s", driver = "scratch", env = "MYCACHE")"#,
    );
    ws.write_build_file(
        "p",
        &format!(
            r#"target(name = "ep", driver = "bash", entrypoint = True,
    credentials = ["//auth:c"], scratch = ["//build:s"], workdir = "sandbox",
    run = 'echo "$TOKEN ${{endpoint:debug}} $MYCACHE" > "$HEPH_TEST_OUT"', {DEBUG})"#
        ),
    );
    let e = &ws.engine;
    let scratch = e.home.join("scratch");
    Arc::clone(e)
        .prepare_invocation(
            e.new_state(),
            PrepareRequest::new(
                parse_addr("//p:ep")?,
                Vec::new(),
                binding(&[])?,
                InvocationId::new("prep")?,
            ),
        )
        .await?;
    assert!(!marker.exists(), "prepare acquired the credential");
    assert_eq!(entries(&scratch)?, 0, "prepare made a scratch directory");
    assert!(!out.exists(), "the tool ran");

    let exit = invoke(e, request(root, "//p:ep", &out, &[], Some("prep"))?).await;
    assert!(matches!(exit, Ok(Exit::Code(0))), "{exit:?}");
    let seen = read(&out)?;
    let mut words = seen.split_whitespace();
    assert_eq!(
        (words.next(), words.next()),
        (Some("tok"), Some("127.0.0.1:2345")),
        "{seen}"
    );
    let cache = PathBuf::from(words.next().context("no MYCACHE")?);
    assert!(marker.exists(), "the run did not acquire the credential");
    assert!(
        cache.starts_with(&scratch),
        "{cache:?} not under {scratch:?}"
    );
    assert!(
        cache.is_dir(),
        "the run made no scratch directory: {cache:?}"
    );
    Ok(())
}
