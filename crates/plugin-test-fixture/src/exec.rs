//! The drivers and the exec runners.

use crate::plain::{Plain, choice, field, object, record};
use crate::provider::{content_to_plain, keyed};
use crate::script::{Core, NoPort, Port};
use crate::shape::{Shape, Shaped};
use crate::terminal::{Attached, stdio_to_plain};
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hcore::template::Substituted;
use hdriver_support::driver_managed::{
    InputList, ManagedDriver, ManagedRunInput, ManagedRunRequest, ManagedRunResponse,
};
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, HostRoute, Network, RunnerCtx};
use hexecrunner::{PathPolicy, RunnerRef, SpecRewrite};
use hplugin::driver::outputartifact::{
    Content, ContentFile, ContentPath, ContentRaw, OutputArtifact, Type,
};
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse,
    CredentialMount, DeferredValue, DriverSchema, HostPath, NetworkCheck, NetworkCheckRequest,
    ParseRequest, ParseResponse, RunInput, ScratchMount, inputartifact,
};
use hplugin::driver::{RunDef, RunDefInput, RunDefOutput, RunDefPath};
use hproc::proc_exec;
use serde_json::{Value as Json, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

record!(ScratchMount {
    addr,
    path,
    env,
    dir
});
record!(CredentialMount {
    addr,
    env,
    path_prefix,
    redact,
    netrc
});
choice!(DeferredValue { ; Ready; NeedsSandbox { reads, srcs } });

/// Only the text is recorded. Which parts of it are substituted values is known
/// to heph alone.
impl Shaped for Substituted {
    fn shape() -> Shape {
        String::shape()
    }
}

impl Plain for Substituted {
    fn to_plain(&self) -> Json {
        self.as_str().to_owned().to_plain()
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Ok(String::from_plain(j)?.into())
    }
}

record!(SpecRewrite {
    program,
    args,
    env,
    cwd
});
/// The variables of [`Network::ThisMachine`] are left out, because they never
/// cross.
pub fn network_to_plain(network: &Network) -> Json {
    match network {
        Network::ThisMachine { cas, .. } => json!({"ThisMachine": cas.to_plain()}),
        Network::OtherMachine => json!("OtherMachine"),
        Network::Unknown { reason, .. } => json!({"Unknown": reason}),
        _ => json!("an answer that the fixture does not know"),
    }
}

fn network_from_plain(j: &Json) -> anyhow::Result<Network> {
    Ok(match crate::plain::arm(j)? {
        ("ThisMachine", cas) => Network::this_machine(Plain::from_plain(cas)?),
        ("OtherMachine", _) => Network::OtherMachine,
        ("Unknown", reason) => Network::unknown(String::from_plain(reason)?),
        (other, _) => anyhow::bail!("no answer {other:?}"),
    })
}

choice!(Type { Output, Log, SupportFile;; });
record!(ContentRaw { data, path, x });
record!(ContentFile {
    source_path,
    out_path,
    x,
    passthrough
});
record!(ContentPath { path, owned });

/// Only the contents that are data. The others hold objects that exist in one
/// process.
impl Plain for Content {
    fn to_plain(&self) -> Json {
        match self {
            Self::File(c) => json!({"File": c.to_plain()}),
            Self::Raw(c) => json!({"Raw": c.to_plain()}),
            Self::TarPath(c) => json!({"TarPath": c.to_plain()}),
            Self::CpioPath(c) => json!({"CpioPath": c.to_plain()}),
            Self::View(_) => json!("View"),
            Self::InProcess(_) => json!("InProcess"),
        }
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Ok(match crate::plain::arm(j)? {
            ("File", b) => Self::File(Plain::from_plain(b)?),
            ("Raw", b) => Self::Raw(Plain::from_plain(b)?),
            ("TarPath", b) => Self::TarPath(Plain::from_plain(b)?),
            ("CpioPath", b) => Self::CpioPath(Plain::from_plain(b)?),
            (other, _) => anyhow::bail!("a script cannot make content {other:?}"),
        })
    }
}
record!(OutputArtifact {
    group,
    name,
    r#type,
    content,
    hashout
});

/// A run's reply: what it produced, and the host paths that must stay.
pub fn run_response_to_plain(r: &ManagedRunResponse) -> Json {
    let ManagedRunResponse {
        artifacts,
        host_paths,
    } = r;
    let host_paths: Vec<&str> = host_paths.iter().map(HostPath::as_str).collect();
    json!({"artifacts": artifacts.to_plain(), "host_paths": host_paths})
}

/// One input as the run gets it, with the content of its list file.
fn input(i: &ManagedRunInput) -> anyhow::Result<Json> {
    let ManagedRunInput {
        input:
            run_input @ RunInput {
                artifact:
                    inputartifact::InputArtifact {
                        r#type,
                        origin_id: artifact_origin_id,
                        content,
                    },
                // `has_hashout` below records what a driver learns from it.
                hash: _,
                origin_id,
                source_addr,
                filters,
                annotations,
            },
        list_path,
        unpack_root,
        // Internal to heph: no plugin gets it.
        stage: _,
    } = i;
    let list = list_path
        .as_ref()
        .map(|list| match list {
            InputList::File(p) => {
                std::fs::read(p).with_context(|| format!("reading {}", p.display()))
            }
            // The same form as in the list file: one path on each line.
            InputList::Contents(_) => {
                let lines = list.texts()?.into_iter().map(|path| path + "\n");
                Ok(lines.collect::<String>().into_bytes())
            }
        })
        .transpose()?;
    Ok(json!({
        "type": match r#type {
            inputartifact::Type::Dep => "Dep",
            inputartifact::Type::Support => "Support",
        },
        "artifact_origin_id": artifact_origin_id,
        // Read from the files that heph staged, because no object of heph
        // reaches a plugin.
        "content": content_to_plain(&**content).ok(),
        "has_hashout": run_input.hashout()?.is_some(),
        "origin_id": origin_id,
        "source_addr": source_addr.to_plain(),
        "filters": filters,
        "annotations": annotations.to_plain(),
        "list": list.to_plain(),
        "unpack_root": unpack_root.to_plain(),
    }))
}

/// The part of its def that a run can see.
fn target(def: RunDef<'_>) -> Json {
    let paths = |paths: &mut dyn Iterator<Item = RunDefPath<'_>>| {
        let path =
            |p: RunDefPath<'_>| json!({"content": p.content.to_plain(), "collect": p.collect});
        paths.map(path).collect::<Json>()
    };
    let input = |i: RunDefInput<'_>| {
        json!({
            "ref": i.r#ref.to_plain(),
            "mode": i.mode.to_plain(),
            "origin_id": i.origin_id,
            "annotations": i.annotations.to_plain(),
            "hashed": i.hashed,
            "runtime": i.runtime,
            "is_runner": i.is_runner,
        })
    };
    let output = |o: RunDefOutput<'_>| json!({"group": o.group(), "paths": paths(&mut o.paths())});
    json!({
        "addr": def.addr.to_plain(),
        "raw_def": serde_json::to_value(def.raw_def)
            .unwrap_or_else(|e| json!({"unserializable": e.to_string()})),
        "inputs": def.inputs().map(input).collect::<Json>(),
        "outputs": def.outputs().map(output).collect::<Json>(),
        "support_files": paths(&mut def.support_files()),
        "entrypoint": def.entrypoint.cloned().to_plain(),
        "hash": def.hash.to_vec().to_plain(),
        "transparent": def.transparent,
    })
}

fn request(req: &ManagedRunRequest<'_, '_>) -> anyhow::Result<Json> {
    let ManagedRunRequest {
        request: r,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs,
    } = req;
    let endpoints: serde_json::Map<String, Json> = r
        .endpoints
        .iter()
        .map(|(name, port)| (name.to_string(), json!(port)))
        .collect();
    let mut all = json!({
        "has_request_id": !r.request_id.is_empty(),
        "target": target(r.target),
        "tree_root_path": r.tree_root_path.to_plain(),
        "bare_inputs": r.inputs.len(),
        "inputs": inputs.iter().map(input).collect::<anyhow::Result<Vec<_>>>()?,
        "has_hashin": r.hashin.is_some(),
        "has_stdin": r.stdin.is_some(),
        "has_stdout": r.stdout.is_some(),
        "has_stderr": r.stderr.is_some(),
        "request_sandbox_dir": r.sandbox_dir.to_plain(),
        "sandbox_dir": sandbox_dir.to_plain(),
        "sandbox_ws_dir": sandbox_ws_dir.to_plain(),
        "sandbox_pkg_dir": sandbox_pkg_dir.to_plain(),
        "scratch": r.scratch.to_plain(),
        "credentials": r.credentials.to_plain(),
        "deferred": r.deferred.to_plain(),
        "cwd": r.options.cwd.to_plain(),
        "base_env": r.options.base_env.to_plain(),
        "args": r.options.args.to_plain(),
        "stdio": stdio_to_plain(&r.options.stdio),
        "winsize": r.winsize.as_ref().map(|w| *w.borrow()).to_plain(),
        "allotment": r.allotment.as_ref().map(|a| {
            a.iter().map(|(p, v)| (p.to_owned(), json!(v))).collect::<serde_json::Map<_, _>>()
        }),
        "endpoints": endpoints,
        "log_capture": r.log_capture,
    });
    // Written only if it is set, because the recordings of protocol numbers 1 and 2 do
    // not have it and must not change.
    if let Some(ca_bundle) = &r.ca_bundle {
        all["ca_bundle"] = ca_bundle.to_plain();
    }
    Ok(all)
}

choice!(NetworkCheck { FromHeph;; Ran { stdout, unset_env }, Refused { reason, said } });

/// A check's request. The id of the run is left out, because it is a new one in
/// each library.
fn check(request: &NetworkCheckRequest<'_>) -> Json {
    let NetworkCheckRequest {
        request_id,
        run_id: _,
        target,
        sandbox_dir,
        ca_bundle,
        tree_root_path,
        cwd,
        base_env,
        host,
        helper,
        limit,
    } = request;
    json!({
        "has_request_id": !request_id.is_empty(),
        "target": target.to_plain(),
        "sandbox_dir": sandbox_dir.to_plain(),
        "ca_bundle": ca_bundle.to_plain(),
        "tree_root_path": tree_root_path.to_plain(),
        "cwd": cwd.to_plain(),
        "base_env": base_env.to_plain(),
        "host": host,
        "helper": helper,
        "limit": limit.to_plain(),
    })
}

/// What a run can do while it runs.
struct Running<'a, 'io> {
    req: ManagedRunRequest<'a, 'io>,
    /// Taken out of `req`.
    attached: Attached,
    ctoken: &'a (dyn Cancellable + Send + Sync),
}

#[async_trait::async_trait]
impl Port for Running<'_, '_> {
    async fn step(&mut self, name: &str, body: &Json) -> Option<anyhow::Result<Json>> {
        Some(match name {
            "stdout" => match &mut self.req.request.stdout {
                Some(to) => write(&mut **to, body).await,
                None => Err(anyhow::anyhow!("the run was given no stdout")),
            },
            "stderr" => match &mut self.req.request.stderr {
                Some(to) => write(&mut **to, body).await,
                None => Err(anyhow::anyhow!("the run was given no stderr")),
            },
            "stdin" => match &mut self.req.request.stdin {
                Some(from) => read(&mut **from, body).await,
                None => Err(anyhow::anyhow!("the run was given no stdin")),
            },
            "clock_start" => {
                self.req.request.clock.start();
                Ok(Json::Null)
            }
            "clock_stop" => {
                self.req.request.clock.stop();
                Ok(Json::Null)
            }
            "write_file" => self.write_file(body),
            "set_mode" => self.set_mode(body),
            "make_dir" => self.make_dir(body),
            "make_link" => self.make_link(body),
            "write_request" => self.write_request(body),
            "prepare_exec" => self.prepare_exec(body).await,
            _ => return self.attached.step(name, body).await,
        })
    }
}

async fn write(
    to: &mut (dyn AsyncWrite + Send + Sync + Unpin),
    body: &Json,
) -> anyhow::Result<Json> {
    to.write_all(&Vec::<u8>::from_plain(body)?).await?;
    to.flush().await?;
    Ok(Json::Null)
}

/// Reads up to `body` bytes, or to the end where it is `null`.
async fn read(
    from: &mut (dyn AsyncRead + Send + Sync + Unpin),
    body: &Json,
) -> anyhow::Result<Json> {
    let limit = Option::<u64>::from_plain(body)?.unwrap_or(u64::MAX);
    let mut got = Vec::new();
    from.take(limit).read_to_end(&mut got).await?;
    Ok(got.to_plain())
}

impl Running<'_, '_> {
    /// Writes `text` to `path`, relative to the sandboxed workspace.
    fn write_file(&self, body: &Json) -> anyhow::Result<Json> {
        let o = object(body, "write_file", &["path", "text"])?;
        let path = self.req.sandbox_ws_dir.join(field::<String>(o, "path")?);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).context("creating the output's directory")?;
        }
        std::fs::write(&path, field::<Vec<u8>>(o, "text")?).context("writing the output")?;
        Ok(Json::Null)
    }

    /// Gives `path` the permission bits `mode`.
    fn set_mode(&self, body: &Json) -> anyhow::Result<Json> {
        use std::os::unix::fs::PermissionsExt as _;
        let o = object(body, "set_mode", &["path", "mode"])?;
        let path = self.req.sandbox_ws_dir.join(field::<String>(o, "path")?);
        let mode = u32::try_from(field::<u64>(o, "mode")?).context("a mode")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .context("setting an output's mode")?;
        Ok(Json::Null)
    }

    fn make_dir(&self, body: &Json) -> anyhow::Result<Json> {
        let path = self.req.sandbox_ws_dir.join(String::from_plain(body)?);
        std::fs::create_dir_all(path).context("creating an output directory")?;
        Ok(Json::Null)
    }

    /// Makes `path` a symbolic link that reads `target`.
    fn make_link(&self, body: &Json) -> anyhow::Result<Json> {
        let o = object(body, "make_link", &["path", "target"])?;
        let path = self.req.sandbox_ws_dir.join(field::<String>(o, "path")?);
        std::os::unix::fs::symlink(field::<String>(o, "target")?, path)
            .context("linking an output")?;
        Ok(Json::Null)
    }

    /// Writes the named `fields` of the request to `path`, in the form that the
    /// journal has. `<sandbox>` and `<root>` replace this machine's directories.
    /// An input's `content` is left out, because only a plugin that is linked in
    /// gets one.
    ///
    /// `has_hashout` is left out too, although the journal has it. The file is
    /// a recorded output, and it may change only when what heph hands over
    /// changes. The recordings do not have `has_hashout`, which is a note that
    /// the fixture adds.
    fn write_request(&self, body: &Json) -> anyhow::Result<Json> {
        let o = object(body, "write_request", &["path", "fields"])?;
        let mut all = request(&self.req)?;
        for input in all["inputs"].as_array_mut().into_iter().flatten() {
            if let Some(input) = input.as_object_mut() {
                input.remove("content");
                input.remove("has_hashout");
            }
        }
        let fields: serde_json::Map<String, Json> = field::<Vec<String>>(o, "fields")?
            .into_iter()
            .map(|name| {
                let value = all.get(&name).cloned();
                let value = value.with_context(|| format!("a request has no field {name:?}"))?;
                Ok((name, value))
            })
            .collect::<anyhow::Result<_>>()?;
        let sandbox = self.req.sandbox_dir.to_string_lossy();
        let root = self.req.request.tree_root_path.to_string_lossy();
        let text = serde_json::to_string_pretty(&fields)?
            .replace(&*sandbox, "<sandbox>")
            .replace(&*root, "<root>");
        self.write_file(&json!({"path": field::<String>(o, "path")?, "text": text}))
    }

    /// Runs a command in the environment that the runner target describes. heph
    /// prepares that environment, and the output of the command shows it.
    /// `path` is the driver's policy for `PATH`. Without it, the policy only has
    /// the fallback `/fallback`.
    async fn prepare_exec(&self, body: &Json) -> anyhow::Result<Json> {
        let o = object(
            body,
            "prepare_exec",
            &["runner", "program", "args", "env", "ctty", "path"],
        )?;
        let spec = proc_exec::Spec {
            program: field::<PathBuf>(o, "program")?,
            args: field(o, "args")?,
            env: field(o, "env")?,
            cwd: self.req.sandbox_ws_dir.clone(),
            stdin: proc_exec::StdioSpec::Null,
            stdout: proc_exec::StdioSpec::Piped,
            stderr: proc_exec::StdioSpec::Piped,
            setsid: false,
            ctty: field(o, "ctty")?,
        };
        let addr = field(o, "runner")?;
        let runner = RunnerRef::target(self.req.request.run_id, &addr);
        let path = match o.get("path") {
            Some(says) => {
                let says = object(says, "path", &["prefix", "suffix", "fallback"])?;
                PathPolicy {
                    prefix: field(says, "prefix")?,
                    suffix: field(says, "suffix")?,
                    fallback: field(says, "fallback")?,
                }
            }
            None => PathPolicy {
                fallback: Some("/fallback".into()),
                ..PathPolicy::default()
            },
        };
        let ran = hexecrunner::output_with_path(runner, spec, &path, self.ctoken).await?;
        Ok(json!({"code": ran.status.code(), "stdout": ran.stdout.to_plain()}))
    }
}

pub struct Drives(pub Arc<Core>, pub String);

impl Drives {
    fn at(&self, op: &str) -> String {
        format!("driver.{op} {}", self.1)
    }

    fn says(&self, what: &str) -> &Json {
        self.0.at(&["drivers", &self.1, what])
    }
}

#[async_trait::async_trait]
impl ManagedDriver for Drives {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: self.1.clone(),
        })
    }

    fn schema(&self) -> DriverSchema {
        Plain::from_plain(self.says("schema")).unwrap_or_default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let ParseRequest {
            request_id,
            target_spec,
        } = req;
        let at = self.at("parse");
        self.0.note(
            &at,
            "req",
            json!({"has_request_id": !request_id.is_empty(), "spec": target_spec.to_plain()}),
        );
        let steps = keyed(self.says("parse"), &target_spec.addr.format());
        let reply = self.0.play(&at, steps, &mut NoPort, Some(ctoken)).await?;
        Ok(ParseResponse {
            target_def: TargetDef::from_plain(&reply).context("the script's def")?,
        })
    }

    /// Without a scripted reply, returns the def unchanged, as most drivers do.
    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let ApplyTransitiveRequest {
            request_id,
            target_def,
            sandbox,
        } = req;
        let at = self.at("apply_transitive");
        self.0.note(
            &at,
            "req",
            json!({
                "has_request_id": !request_id.is_empty(),
                "def": target_def.to_plain(),
                "sandbox": sandbox.to_plain(),
            }),
        );
        let steps = keyed(self.says("apply_transitive"), &target_def.addr.format());
        let reply = self.0.play(&at, steps, &mut NoPort, Some(ctoken)).await?;
        Ok(ApplyTransitiveResponse {
            target_def: if reply.is_null() {
                target_def
            } else {
                Plain::from_plain(&reply)?
            },
        })
    }

    async fn run<'a, 'io>(
        &self,
        mut req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let at = self.at("run");
        self.0.note(&at, "req", request(&req)?);
        let steps = keyed(self.says("run"), &req.request.target.addr.format()).clone();
        let attached = Attached::take(&mut req.request.options.stdio);
        let mut port = Running {
            req,
            attached,
            ctoken,
        };
        let reply = self.0.play(&at, &steps, &mut port, Some(ctoken)).await?;
        let o = object(&reply, "a run's reply", &["artifacts", "host_paths"])?;
        Ok(ManagedRunResponse {
            artifacts: field(o, "artifacts")?,
            host_paths: field::<Vec<String>>(o, "host_paths")?
                .iter()
                .map(|p| HostPath::new(p))
                .collect::<anyhow::Result<_>>()?,
        })
    }

    async fn check_network(
        &self,
        request: NetworkCheckRequest<'_>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        let at = self.at("network_check");
        self.0.note(&at, "req", check(&request));
        let steps = keyed(self.says("check_network"), &request.target.addr.format());
        let reply = self.0.play(&at, steps, &mut NoPort, Some(ctoken)).await?;
        NetworkCheck::from_plain(&reply)
    }

    fn streams_log(&self) -> bool {
        self.says("streams_log").as_bool().unwrap_or(true)
    }

    fn arms_run_clock(&self) -> bool {
        self.says("arms_run_clock").as_bool().unwrap_or(false)
    }

    fn forwards_transitive(&self) -> bool {
        self.says("forwards_transitive").as_bool().unwrap_or(false)
    }
}

pub struct Runs(pub Arc<Core>, pub String);

impl Runs {
    fn says(&self, what: &str) -> &Json {
        self.0.at(&["runners", &self.1, what])
    }

    fn note(&self, op: &str, ctx: &RunnerCtx<'_>, more: Json) -> String {
        let RunnerCtx {
            addr,
            fingerprint,
            config,
            visible_dirs,
            request_id,
            ctoken: _,
            tty,
        } = ctx;
        let at = format!("runner.{op} {}", self.1);
        let req = json!({
            "addr": addr, "fingerprint": fingerprint, "config": config, "tty": tty, "of": more,
            "visible_dirs": visible_dirs, "request_id": request_id,
        });
        self.0.note(&at, "req", req);
        at
    }
}

#[async_trait::async_trait]
impl ExecRunner for Runs {
    fn name(&self) -> &str {
        &self.1
    }

    async fn prepare(
        &self,
        ctx: &RunnerCtx<'_>,
        rewrite: SpecRewrite,
    ) -> anyhow::Result<SpecRewrite> {
        let at = self.note("prepare", ctx, rewrite.to_plain());
        let steps = keyed(self.says("prepare"), ctx.addr);
        let reply = self
            .0
            .play(&at, steps, &mut NoPort, Some(ctx.ctoken))
            .await?;
        if reply.is_null() {
            return Ok(rewrite);
        }
        Plain::from_plain(&reply)
    }

    async fn start(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<()> {
        let at = self.note("start", ctx, Json::Null);
        let steps = keyed(self.says("start"), ctx.addr);
        let played = self.0.play(&at, steps, &mut NoPort, Some(ctx.ctoken)).await;
        played.map(|_| ())
    }

    async fn network(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        let at = self.note("network", ctx, Json::Null);
        let steps = keyed(self.says("network"), ctx.addr);
        let played = self.0.play(&at, steps, &mut NoPort, Some(ctx.ctoken)).await;
        network_from_plain(&played?)
    }

    fn supplies_environment(&self) -> bool {
        self.says("supplies_environment").as_bool().unwrap_or(false)
    }

    fn pins_presented_files(&self) -> bool {
        self.says("pins_presented_files").as_bool().unwrap_or(true)
    }

    fn host_route(&self) -> Option<&dyn HostRoute> {
        (!self.says("route_to_client").is_null()).then_some(self as _)
    }

    /// Logs an error of the script. Only a panic of the script reaches the
    /// caller.
    fn shutdown(&self) {
        let at = format!("runner.shutdown {}", self.1);
        self.0.note(&at, "req", Json::Null);
        if let Err(error) = self.0.play_now(&at, self.says("shutdown")) {
            tracing::error!(%error, "the script's shutdown fails");
        }
    }
}

#[async_trait::async_trait]
impl HostRoute for Runs {
    /// This call cannot return an error, so an error of the script becomes an
    /// unreachable route.
    async fn route_to_client(&self, ctx: &RunnerCtx<'_>, endpoint: &ClientEndpoint) -> ClientRoute {
        let of = match endpoint {
            ClientEndpoint::Loopback(at) => json!({"Loopback": at.to_string()}),
            ClientEndpoint::HelperSocket { path, command } => json!({
                "HelperSocket": {"path": path.to_plain(), "command": command.to_plain()},
            }),
            _ => json!("an endpoint the fixture does not know"),
        };
        let at = self.note("route_to_client", ctx, of);
        let steps = keyed(self.says("route_to_client"), ctx.addr);
        let played = self.0.play(&at, steps, &mut NoPort, Some(ctx.ctoken)).await;
        match played {
            Ok(Json::String(reason)) => ClientRoute::unreachable(reason),
            Ok(_) => ClientRoute::Direct,
            Err(e) => ClientRoute::unreachable(format!("{e:#}")),
        }
    }
}
