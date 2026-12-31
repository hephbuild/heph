//! Runs of a driver: what it is given, what it writes, and what it leaves.

use crate::driver::{def, of, with};
use crate::harness::Scenario;
use crate::host::Tar;
use crate::link::Link;
use anyhow::Context as _;
use hcore::hartifactcontent::tar::TarPacker;
use hcore::hasync::StdCancellationToken;
use hcore::template::{DEFERRED_KINDS, substitute};
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunInput, ManagedRunRequest};
use hmodel::endpoint::EndpointName;
use hplugin::driver::inputartifact::{InputArtifact, Type};
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{
    Allotment, ApplyTransitiveRequest, DeferredValue, EndpointBinding, ParseRequest, RunClock,
    RunClockState, RunInput, RunOptions, RunRequest,
};
use hplugin::provider::{GetError, GetRequest, ListRequest, NoopExecutor, ProbeRequest};
use plugin_test_fixture::exec::run_response_to_plain;
use plugin_test_fixture::plain::Plain;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::AsyncWrite;

/// What reached heph's two writers, in the order it came. The interface decides
/// how to cut a stream into pieces, so consecutive pieces of one stream are
/// joined.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<Piece>>>);

/// The name of the stream, and the bytes that came on it.
type Piece = (&'static str, Vec<u8>);

impl Written {
    fn to(&self, stream: &'static str) -> Writer {
        Writer {
            to: self.clone(),
            stream,
            wait: None,
            breaks: false,
        }
    }

    fn to_plain(&self) -> Json {
        let pieces = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let pieces = pieces.iter().map(|(s, b)| json!([s, b.to_plain()]));
        pieces.collect::<Vec<_>>().into()
    }
}

/// A slow writer. If a run returns before its output is written, the recording
/// lacks that output and the test fails.
pub struct Writer {
    to: Written,
    stream: &'static str,
    wait: Option<Pin<Box<tokio::time::Sleep>>>,
    /// If set, every write fails.
    breaks: bool,
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let w = self.get_mut();
        let wait = w
            .wait
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(5))));
        if wait.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        w.wait = None;
        if w.breaks {
            return Poll::Ready(Err(std::io::Error::other("the reader went away")));
        }
        let mut pieces = w.to.0.lock().unwrap_or_else(PoisonError::into_inner);
        match pieces.last_mut() {
            Some((stream, bytes)) if *stream == w.stream => bytes.extend_from_slice(buf),
            _ => pieces.push((w.stream, buf.to_vec())),
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// A run's request with only a hashin and its directories. The sandbox
/// directories exist.
pub fn request<'a, 'io>(
    s: &Scenario,
    request_id: &'a String,
    target: &'a TargetDef,
) -> anyhow::Result<ManagedRunRequest<'a, 'io>> {
    let sandbox_dir = s.path("sandbox");
    let sandbox_ws_dir = sandbox_dir.join("ws");
    let sandbox_pkg_dir = sandbox_ws_dir.join("p");
    std::fs::create_dir_all(&sandbox_pkg_dir).context("the run's sandbox")?;
    let mut request = RunRequest::new(request_id, target, sandbox_dir.clone());
    request.tree_root_path = s.path("root");
    request.hashin = Some("in");
    Ok(ManagedRunRequest {
        request,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs: Vec::new(),
    })
}

/// [`run_as`], under a request that nobody cancels.
async fn run(
    s: &Scenario,
    d: &dyn ManagedDriver,
    def: &Json,
    more: impl FnOnce(&mut ManagedRunRequest<'_, '_>, &mut Writer) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let nobody = ("r", &StdCancellationToken::new());
    run_as(s, d, def, nobody, more).await
}

/// Runs the target of `def`, after `more` has changed the request. Records what
/// heph has when the run returns: the output written so far, and the result.
pub async fn run_as(
    s: &Scenario,
    d: &dyn ManagedDriver,
    def: &Json,
    (id, token): (&str, &StdCancellationToken),
    more: impl FnOnce(&mut ManagedRunRequest<'_, '_>, &mut Writer) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let (id, target) = (id.to_owned(), TargetDef::from_plain(def)?);
    let written = Written::default();
    let (mut out, mut err) = (written.to("stdout"), written.to("stderr"));
    let mut req = request(s, &id, &target)?;
    more(&mut req, &mut out)?;
    req.request.stdout = Some(&mut out);
    req.request.stderr = Some(&mut err);
    let r = d.run(req, token).await;
    let what = target.addr.format();
    s.got(&format!("{what} wrote"), Ok(written.to_plain()));
    s.got(&what, r.map(|r| run_response_to_plain(&r)));
    Ok(())
}

/// One input as heph stages it: `files` are under `root`, and the list file at
/// `list` names them. The input and its artifact have different ids, so that a
/// mix-up of the two shows.
fn input(
    root: &Path,
    list: Option<&Path>,
    files: &[(&str, &str)],
    origin_id: &str,
) -> anyhow::Result<ManagedRunInput> {
    std::fs::create_dir_all(root).context("an input's root")?;
    let mut listed = String::new();
    let mut tar = TarPacker::new();
    for (name, text) in files {
        std::fs::write(root.join(name), text).context("staging an input")?;
        listed.push_str(&format!("{}\n", root.join(name).display()));
        tar.create_raw(text.as_bytes().to_vec(), *name, false);
    }
    if let Some(list) = list {
        std::fs::write(list, listed).context("an input's list")?;
    }
    Ok(ManagedRunInput {
        input: RunInput {
            artifact: InputArtifact {
                r#type: if list.is_some() {
                    Type::Dep
                } else {
                    Type::Support
                },
                origin_id: format!("artifact {origin_id}"),
                content: Arc::new(Tar::pack(tar)?),
            },
            hash: Default::default(),
            origin_id: origin_id.to_owned(),
            source_addr: hmodel::htaddr::parse_addr("//p:dep@a=1")?,
            filters: vec!["f".to_owned()],
            annotations: BTreeMap::from([("k".to_owned(), "v".to_owned())]),
        },
        list_path: list.map(|list| list.to_owned().into()),
        unpack_root: root.to_owned(),
        stage: None,
    })
}

/// Gives a run everything it can be given, and records what reaches the driver.
pub async fn run_given(link: &dyn Link) -> anyhow::Result<()> {
    given(link, "run_given", false).await
}

/// [`run_given`], with only what heph itself can give a run. The def is as heph's own drivers write
/// one, and each deferred value belongs to an option of the target. The allotment names the CPUs, and
/// the caller's directory is not empty.
pub async fn run_given_full(link: &dyn Link) -> anyhow::Result<()> {
    given(link, "run_given_full", true).await
}

/// The texts of options that hold a deferred value, each with the text that heph substitutes for it.
fn values() -> anyhow::Result<BTreeMap<String, DeferredValue>> {
    let texts = [
        "${read://p:url}",
        "a $$ ${read://p:none}",
        "-j${resource:cpu}",
    ];
    let values = texts.map(|text| {
        let value = substitute(text, DEFERRED_KINDS, |reference| {
            Ok(match reference.arg {
                "cpu" => "2".to_owned(),
                "//p:none" | "p:none" => String::new(),
                _ => "${read://p:none}".to_owned(),
            })
        });
        Ok((text.to_owned(), DeferredValue::Ready(value?)))
    });
    values.into_iter().collect()
}

async fn given(link: &dyn Link, scenario: &'static str, full: bool) -> anyhow::Result<()> {
    let s = Scenario::new(scenario)?;
    let done = json!([{"reply": {}}]);
    let script = json!({"drivers": {"d": {"run": {
        "//p:full": [{"clock_start": null}, {"stdin": null}, {"reply": {}}],
        "*": done,
    }}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    run(&s, d, &def("//p:bare", &Json::Null), |_, _| Ok(())).await?;

    let (clock, at) = RunClock::new();
    let (_size, winsize) = tokio::sync::watch::channel((24, 80));
    let mut typed: &[u8] = b"typed";
    let target = match full {
        true => crate::driver::full_def_of_heph(),
        false => crate::driver::full_def(),
    };
    let (id, target) = ("r".to_owned(), TargetDef::from_plain(&target)?);
    let target = TargetDef {
        addr: hmodel::htaddr::parse_addr("//p:full")?,
        ..target
    };
    let mut req = request(&s, &id, &target)?;
    let (ws, sandbox) = (req.sandbox_ws_dir.clone(), req.sandbox_dir.clone());
    let list = sandbox.join("list");
    let mut vague = input(&sandbox.join("vague"), None, &[], "vague")?;
    vague.input.artifact.content = Arc::new(Tar {
        vague: true,
        ..Tar::pack(TarPacker::new())?
    });
    let [dep, tool, support] = match full {
        // The `origin_id`s of three inputs that the def has, and whose content is in its key.
        true => ["Deps", "tool|0", "Driver"],
        false => ["dep|0", "", "support"],
    };
    req.inputs = vec![
        vague,
        input(&ws, Some(&list), &[("a", "A"), ("b", "B")], dep)?,
        input(
            &sandbox.join("tool"),
            Some(&sandbox.join("none")),
            &[],
            tool,
        )?,
        input(&sandbox.join("support"), None, &[("s", "S")], support)?,
    ];
    if full {
        // heph sends only the files of an input that its filters select.
        for staged in &mut req.inputs {
            staged.input.filters = ["a", "b", "s"].map(str::to_owned).into();
        }
    }
    req.request.stdin = Some(&mut typed);
    req.request.clock = clock;
    req.request.winsize = Some(winsize);
    req.request.log_capture = true;
    let bare = match full {
        true => json!({"addr": "//p:scratch", "path": "t/u", "env": "T", "dir": s.path("scratch")}),
        false => json!({"addr": "//p:scratch", "path": "", "env": "", "dir": ""}),
    };
    req.request.scratch = Plain::from_plain(&json!([
        {"addr": "//p:scratch", "path": "s", "env": "S", "dir": s.path("scratch")}, bare,
    ]))?;
    req.request.credentials = Plain::from_plain(&json!([
        {"addr": "//p:cred", "env": {"TOKEN": "t", "EMPTY": ""}, "path_prefix": ["/bin/a"],
         "redact": ["t"], "netrc": s.path("netrc")},
    ]))?;
    // Nobody asks it.
    let only_helper = crate::asks::mount(&s.record, Json::Null)?;
    req.request.credentials.push(only_helper);
    req.request.deferred = match full {
        true => values()?,
        false => Plain::from_plain(&json!({"url": {"Ready": "u"}, "empty": {"Ready": ""}}))?,
    };
    let memory = if full { "4294967296" } else { "4G" };
    req.request.allotment = Some(allotment(&[("cpu", "2"), ("memory", memory)]));
    let port = std::num::NonZeroU16::new(80).context("a port")?;
    req.request.endpoints = EndpointBinding::new([(EndpointName::try_from("web")?, port)]);
    let r = d.run(req, &StdCancellationToken::new()).await;
    s.got("//p:full", r.map(|r| run_response_to_plain(&r)));
    let started = *at.borrow() != RunClockState::Idle;
    s.got("the run's clock", Ok(json!({"started": started})));

    let deferred: BTreeMap<_, _> =
        Plain::from_plain(&json!({"url": {"NeedsSandbox": {"reads": {}, "srcs": {}}}}))?;
    let bare = |addr| def(addr, &Json::Null);
    run(&s, d, &bare("//p:unfinished_value"), |r, _| {
        r.request.deferred = deferred;
        Ok(())
    })
    .await?;
    run(&s, d, &bare("//p:no_cpu"), |r, _| {
        r.request.allotment = Some(allotment(&[("memory", "4G")]));
        Ok(())
    })
    .await?;
    if !full {
        run(&s, d, &bare("//p:empty_allotment"), |r, _| {
            r.request.allotment = Some(allotment(&[]));
            Ok(())
        })
        .await?;
    }
    let entry = json!({"entrypoint": {"accepts_args": true, "workdir": "Caller"}});
    for (addr, more) in [("//p:called", &entry), ("//p:not_callable", &Json::Null)] {
        run(&s, d, &def(addr, more), |r, _| {
            r.request.options = RunOptions::default()
                .with_cwd("/w/é")
                .with_base_env(vec![("A".into(), "".into()), ("A".into(), "é".into())])
                .with_args(vec!["".into(), "é".into(), "-x y".into()]);
            Ok(())
        })
        .await?;
    }
    run(&s, d, &def("//p:called_bare", &entry), |r, _| {
        r.request.options = RunOptions::default()
            .with_cwd(if full { "/" } else { "" })
            .with_base_env(Vec::new())
            .with_args(Vec::new());
        Ok(())
    })
    .await?;
    for (_, def) in crate::driver::elsewhere() {
        run(&s, d, &def, |_, _| Ok(())).await?;
    }
    s.check(loaded).await
}

/// Every call that carries a request's id, with an empty id. The interface
/// accepts that: the call serves no request. The run also has no hashin, which
/// heph refuses, because only the run of an entrypoint may have none.
pub async fn without_ids(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("without_ids")?;
    let bare = def("//p:t", &Json::Null);
    let script = json!({
        "provider": {
            "get": {"//p:t": [{"reply": {"spec": {"addr": "//p:t", "driver": "d"}}}]},
            "probe": {"p": [{"reply": []}]},
            "list": {"p": [{"reply": ["//p:t"]}]},
        },
        "drivers": {"d": {
            "parse": {"//p:t": [{"reply": bare}]},
            "run": {"//p:t": [{"reply": {}}]},
        }},
    });
    let loaded = s.load(link, &script, json!({}))?;
    let (p, d) = (crate::provider::of(&loaded)?, of(&loaded, "d")?);
    let never = StdCancellationToken::new();
    let got = p.get(
        GetRequest {
            request_id: String::new(),
            addr: hmodel::htaddr::parse_addr("//p:t")?,
            states: vec![],
            executor: Arc::new(NoopExecutor),
        },
        &never,
    );
    let got = got.await.map_err(|e| match e {
        GetError::NotFound => anyhow::anyhow!("not found"),
        GetError::Other(e) => e,
    });
    s.got("get", got.map(|r| r.target_spec.to_plain()));
    let probed = p.probe(
        ProbeRequest {
            request_id: String::new(),
            package: "p".into(),
        },
        &never,
    );
    s.got("probe", probed.await.map(|r| r.states.to_plain()));
    let listed = p.list(
        ListRequest {
            request_id: String::new(),
            package: "p".into(),
            states: vec![],
            executor: Arc::new(NoopExecutor),
        },
        &never,
    );
    let listed: anyhow::Result<Vec<Json>> = match listed.await {
        Ok(list) => list.map(|r| Ok(r?.addr.to_plain())).collect(),
        Err(e) => Err(e),
    };
    s.got("list", listed.map(Json::from));
    let parsed = d.parse(
        ParseRequest {
            request_id: String::new(),
            target_spec: Plain::from_plain(&json!({"addr": "//p:t", "driver": "d"}))?,
        },
        &never,
    );
    s.got("parse", parsed.await.map(|r| r.target_def.to_plain()));
    let applied = d.apply_transitive(
        ApplyTransitiveRequest {
            request_id: String::new(),
            target_def: Plain::from_plain(&bare)?,
            sandbox: Plain::from_plain(&Json::Null)?,
        },
        &never,
    );
    let applied = applied.await.map(|r| r.target_def.to_plain());
    s.got("apply_transitive", applied);
    run_as(&s, d, &bare, ("", &never), |r, _| {
        r.request.hashin = None;
        Ok(())
    })
    .await?;
    s.check(loaded).await
}

fn allotment(pools: &[(&str, &str)]) -> Allotment {
    let pools = pools.iter();
    Allotment::new(pools.map(|(p, v)| ((*p).to_owned(), (*v).to_owned())))
}

/// What a run writes and leaves. heph has everything that the run wrote before
/// it has the result.
pub async fn run_output(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("run_output")?;
    let long = json!({"repeat": "0123456789abcdef", "times": 300_000});
    let mut turns: Vec<Json> = Vec::new();
    for n in 0..50 {
        turns.push(json!({"stdout": format!("{n} out\n")}));
        turns.push(json!({"stderr": format!("{n} err\n")}));
    }
    let ws = s.path("sandbox/ws");
    let content = |c: Json, name: &str, ty: &str| json!({"name": name, "type": ty, "content": c});
    let artifacts = json!([
        {"group": "g", "name": "file", "type": "Output", "hashout": "h", "content": {"File":
            {"source_path": ws.join("p/out"), "out_path": "p/out", "x": true, "passthrough": true}}},
        content(json!({"File": {"source_path": ws.join("p/out"), "out_path": "p/plain"}}),
                "plain", "Output"),
        content(json!({"Raw": {"data": "hex:00ff", "path": "p/raw", "x": true}}), "raw", "Output"),
        content(json!({"Raw": {"data": "", "path": "p/empty"}}), "empty", "SupportFile"),
        content(json!({"Raw": {"data": long, "path": "log.txt"}}), "log", "Log"),
        content(json!({"TarPath": {"path": ws.join("t.tar"), "owned": true}}), "tar", "Output"),
        content(json!({"CpioPath": {"path": ws.join("t.cpio"), "owned": true}}), "cpio", "Output"),
    ]);
    let mut turned = turns;
    turned.push(json!({"reply": {}}));
    let script = json!({"drivers": {"d": {"run": {
        "//p:turns": turned,
        "//p:bytes": [{"stdout": "hex:00ff0a"}, {"stdout": ""}, {"stderr": "é"}, {"reply": {}}],
        "//p:large": [{"stdout": long}, {"stderr": long}, {"stdout": "end"}, {"reply": {}}],
        "//p:one_breaks": [{"stdout": "lost"}, {"stderr": "kept"}, {"stdout": "lost"},
                           {"reply": {}}],
        "//p:leaves": [{"write_file": {"path": "p/out", "text": "made"}},
                       {"reply": {"artifacts": artifacts,
                                  "host_paths": ["/opt/b", "/opt/a/", "/opt/b"]}}],
        "//p:bad_host_path": [{"reply": {"host_paths": ["opt/a"]}}],
        "//p:unwatched": [{"stdout": "nobody"}, {"stderr": "reads"}, {"reply": {}}],
    }}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    let bare = |addr| def(addr, &Json::Null);
    for addr in [
        "//p:turns",
        "//p:bytes",
        "//p:large",
        "//p:leaves",
        "//p:bad_host_path",
    ] {
        run(&s, d, &bare(addr), |_, _| Ok(())).await?;
    }
    let made = std::fs::read_to_string(ws.join("p/out")).context("the output on disk")?;
    s.got("the output on disk", Ok(json!(made)));
    run(&s, d, &bare("//p:one_breaks"), |_, out| {
        out.breaks = true;
        Ok(())
    })
    .await?;
    let (id, target) = (
        "r".to_owned(),
        TargetDef::from_plain(&bare("//p:unwatched"))?,
    );
    let req = request(&s, &id, &target)?;
    let r = d.run(req, &StdCancellationToken::new()).await;
    s.got("//p:unwatched", r.map(|r| run_response_to_plain(&r)));
    s.check(loaded).await
}

/// Every kind of artifact that a run leaves, except a cpio archive. Each file
/// that an artifact names exists. One output has no hash.
pub async fn run_output_full(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("run_output_full")?;
    let ws = s.path("sandbox/ws");
    let file = |name: &str| json!({"File": {"source_path": ws.join(name), "out_path": name}});
    let artifacts = json!([
        {"group": "g", "name": "file", "type": "Output", "hashout": "h", "content": file("p/out")},
        {"name": "unhashed", "type": "Output", "content": file("p/out")},
        {"name": "raw", "type": "Output", "hashout": "i",
         "content": {"Raw": {"data": "hex:00ff", "path": "p/raw", "x": true}}},
        {"name": "empty", "type": "SupportFile", "hashout": "j",
         "content": {"Raw": {"data": "", "path": "p/empty"}}},
        {"name": "log", "type": "Log", "content": {"Raw": {"data": "said", "path": "log.txt"}}},
        {"name": "tar", "type": "Output", "hashout": "k",
         "content": {"TarPath": {"path": ws.join("t.tar"), "owned": false}}},
    ]);
    let script = json!({"drivers": {"d": {"run": {"//p:leaves": [
        {"write_file": {"path": "p/out", "text": "made"}},
        // A complete tar archive with no entries.
        {"write_file": {"path": "t.tar", "text": "\0".repeat(1024)}},
        {"reply": {"artifacts": artifacts, "host_paths": ["/opt/b", "/opt/a/", "/opt/b"]}},
    ]}}}});
    let loaded = s.load(link, &script, json!({}))?;
    let leaves = def("//p:leaves", &Json::Null);
    run(&s, of(&loaded, "d")?, &leaves, |_, _| Ok(())).await?;
    s.check(loaded).await
}

/// What a failed run can leave behind over either interface. Each artifact has its own name, and each
/// file and archive exists.
pub async fn run_failures_full(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("run_failures_full")?;
    let ws = s.path("sandbox/ws");
    let file = |name: &str| json!({"File": {"source_path": ws.join(name), "out_path": name}});
    let artifacts = json!([
        {"name": "log.txt", "type": "Log", "content": {"Raw": {"data": "said", "path": "log.txt"}}},
        {"name": "file", "group": "g", "type": "Output", "hashout": "h", "content": file("p/out")},
        {"name": "unhashed", "type": "Output", "content": file("p/out")},
        {"name": "raw", "group": "g", "type": "SupportFile", "hashout": "i",
         "content": {"Raw": {"data": "hex:00ff", "path": "p/raw", "x": true}}},
        {"name": "tar", "type": "Output", "hashout": "k",
         "content": {"TarPath": {"path": ws.join("t.tar"), "owned": false}}},
    ]);
    let fails = |error: Json| {
        json!([
            {"write_file": {"path": "p/out", "text": "made"}},
            // A complete tar archive with no entries.
            {"write_file": {"path": "t.tar", "text": "\0".repeat(1024)}},
            {"stdout": "said"},
            {"error": with(&error, &json!({"artifacts": artifacts}))},
        ])
    };
    let script = json!({"drivers": {"d": {"run": {
        "//p:exits": fails(json!({"frames": ["running //p:t"], "typed": {"exit": 3}})),
        "//p:after": fails(json!({"frames": ["no output p/out"], "after_process": true})),
        "//p:plain": fails(json!({"frames": ["outer", "inner é"]})),
    }}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    for addr in ["//p:exits", "//p:after", "//p:plain"] {
        run(&s, d, &def(addr, &Json::Null), |_, _| Ok(())).await?;
    }
    s.check(loaded).await
}

/// Each kind of failed run that heph can tell from the others, and what the run
/// leaves behind.
pub async fn run_failures(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("run_failures")?;
    let raw = |name: &str| json!({"name": name, "type": "Log", "content": {"Raw": {"data": name, "path": name}}});
    let left = json!({
        "frames": ["running //p:t"], "typed": {"exit": 3},
        "artifacts": [raw("log.txt"),
            {"name": "failure_out", "type": "Output", "hashout": "h",
             "content": {"TarPath": {"path": s.path("failure.tar"), "owned": true}}}],
        "write_back": [raw("fix")],
        "fixes_not_written": {"Refused": ["the source moved", "p/x"]},
        "failure_out_not_kept": ["packing", "no space"],
    });
    let file = |x: bool| json!({"File": {"source_path": s.path("src"), "out_path": "p/out", "x": x, "passthrough": x}});
    let support = |content: Json| json!({"name": "support", "group": "g", "type": "SupportFile", "content": content});
    let contents = json!({
        "frames": ["x"],
        "artifacts": [
            support(file(true)), support(file(false)),
            support(json!({"CpioPath": {"path": s.path("failure.cpio"), "owned": false}})),
            support(json!({"Raw": {"data": "hex:00ff", "path": "raw", "x": true}})),
        ],
    });
    let fails: Vec<(&str, Json)> = vec![
        ("//p:contents", contents),
        ("//p:plain", json!({"frames": ["outer", "", "inner é"]})),
        (
            "//p:exits",
            json!({"frames": ["outer"], "typed": {"exit": 3}}),
        ),
        (
            "//p:signalled",
            json!({"frames": ["outer"], "typed": {"signal": 9}}),
        ),
        ("//p:leaves", left),
        (
            "//p:write_fails",
            json!({"frames": ["x"], "fixes_not_written": {"WriteFailed": ["w"]}}),
        ),
        (
            "//p:unknown_why",
            json!({"frames": ["x"], "fixes_not_written": {"Unknown": ["w"]}}),
        ),
        (
            "//p:after",
            json!({"frames": ["no output p/out"], "after_process": true}),
        ),
        (
            "//p:cycles",
            json!({"frames": ["outer"], "typed": {"cycle": ["//a:b", "//a:c"]}}),
        ),
        (
            "//p:cancelled",
            json!({"frames": ["outer"], "typed": {"cancelled": null}}),
        ),
        (
            "//p:hinted",
            json!({"frames": ["outer"], "typed":
            {"hinted": {"message": "no such tool", "hint": "z"}}}),
        ),
        (
            "//p:diagnosed",
            json!({"frames": ["outer"], "artifacts": [raw("log.txt")], "typed":
            {"diagnostic": {"message": "bad name", "file": "p/x.go", "snippet": "x = y",
                            "hint": "z"}}}),
        ),
    ];
    let mut calls = json!({});
    for (addr, error) in &fails {
        // Output written just before the failure must not be lost.
        let steps = json!([{"stdout": "said"}, {"stderr": "why"}, {"error": error}]);
        calls = with(&calls, &json!({*addr: steps}));
    }
    let script = json!({"drivers": {"d": {"run": calls}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    for (addr, _) in &fails {
        run(&s, d, &def(addr, &Json::Null), |_, _| Ok(())).await?;
    }
    s.check(loaded).await
}
