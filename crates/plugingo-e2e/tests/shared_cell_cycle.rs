//! The go provider resolves a package's imports once, into caches of its own that
//! every `get` for the same imports shares. That work needs the `_golist` of the
//! imported package. The `_golist` needs that package's generated sources, and
//! those need whatever the generator needs. If a `get` waited for another `get`
//! to finish that work, the engine would not know of the wait. A dependency cycle
//! through it would then hang instead of being reported.
//!
//! `//a` and `//b` both import `//p`. `//p` has a generated source, `//p:gen`,
//! which needs `//tools:dep`.
//!
//! Each scenario runs with the plugin linked in, and as the cdylib heph ships.
//! The cdylib has its own statics, so the host sees nothing of what waits inside
//! it. CI runs the linked scenarios here, and one cycle through the shipped
//! cdylib in `crates/bin-e2e/tests/plugin_dylib.rs`. The cdylib runs here need
//! `HEPH_GO_CDYLIB`, the path of a built `plugin-go-cdylib`:
//!
//! ```text
//! cargo build -p plugin-go-cdylib
//! HEPH_GO_CDYLIB=<target>/debug/libplugin_go_cdylib.dylib \
//!   cargo test -p plugingo-e2e --test shared_cell_cycle -- --include-ignored
//! ```

mod common;

use anyhow::Context as _;
use common::{HOST_GO, govet_addr, require_go};
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog};
use heph::engine::request_state::RequestState;
use heph::engine::{OutputMatcher, PluginParts, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::pluginstatictarget::Target;
use htestkit::{Workspace, WorkspaceBuilder};
use plugin_go::plugingo;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Only detects a hang: each build here takes seconds.
const BOUND: Duration = Duration::from_secs(90);

const GEN: &str = "//p:gen";
const DEP: &str = "//tools:dep";

/// Looks at `//b:build_lib` only, the one target there with the label. The go
/// provider's listing carries the label, and a listed match is still resolved.
const QUERY: &str =
    r#"//@heph/query:q@exclude_provider=__none__,expr="//b/... && label(go-build)""#;

#[derive(Clone, Copy)]
enum Plugin {
    Linked,
    Cdylib,
}

/// What `//a` and `//b` are, and which of their targets a scenario builds.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A compile: the package's direct imports. Both import exactly the same,
    /// so they share the whole result.
    Lib,
    /// A link: everything the package reaches. For the three links `//b` also
    /// imports `//q`, so `//a` and `//b` share only what is resolved about
    /// `//p`.
    Bin,
    /// The link of an internal test, which imports `//p`.
    Test,
    /// The link of an external test, which imports `//p`.
    Xtest,
}

impl Kind {
    fn target(self, pkg: &str) -> String {
        let name = match self {
            Kind::Lib => "build_lib",
            Kind::Bin => "build",
            Kind::Test => "build_test",
            Kind::Xtest => "build_xtest",
        };
        format!("//{pkg}:{name}@v=host")
    }

    fn write(self, ws: &Workspace, pkg: &str, imports: &[&str]) {
        let import: String = imports
            .iter()
            .map(|i| format!("import \"example.com/m/{i}\"\n"))
            .collect();
        let uses: String = imports
            .iter()
            .map(|i| format!("const V{i} = {i}.V\n"))
            .collect();
        match self {
            Kind::Lib => {
                ws.write_file(
                    &format!("{pkg}/{pkg}.go"),
                    &format!("package {pkg}\n\n{import}\n{uses}"),
                );
            }
            Kind::Bin => {
                ws.write_file(
                    &format!("{pkg}/{pkg}.go"),
                    &format!("package main\n\n{import}\n{uses}\nfunc main() {{}}\n"),
                );
            }
            Kind::Test | Kind::Xtest => {
                ws.write_file(&format!("{pkg}/{pkg}.go"), &format!("package {pkg}\n"));
                // Both have an internal test: with one, an external test's link
                // first walks its imports to choose the `//a` it links.
                let internal = format!("package {pkg}\n\n{import}\n{uses}");
                let external = format!("package {pkg}_test\n\n{import}\n{uses}");
                let (internal, external) = match self {
                    Kind::Test => (internal, None),
                    _ => (format!("package {pkg}\n"), Some(external)),
                };
                ws.write_file(&format!("{pkg}/{pkg}_test.go"), &internal);
                if let Some(external) = external {
                    ws.write_file(&format!("{pkg}/{pkg}_ext_test.go"), &external);
                }
            }
        }
    }
}

fn addr(a: &str) -> Addr {
    parse_addr(a).expect("addr")
}

fn bash(addr: &str, run: &str, out: &str, deps: &[&str], labels: &[&str]) -> Target {
    Target {
        addr: addr.into(),
        driver: "bash".into(),
        run: Some(run.into()),
        out: HashMap::from([(String::new(), vec![out.to_owned()])]),
        deps: HashMap::from([(
            String::new(),
            deps.iter().map(|d| (*d).to_owned()).collect(),
        )]),
        labels: labels.iter().map(|l| (*l).to_owned()).collect(),
        ..Default::default()
    }
}

/// How `//p` finds its generated source.
#[derive(Clone, Copy, PartialEq)]
enum Lane {
    /// The `go_src` label on `//p:gen`, found by the query of `//p:_golist`.
    Label,
    /// `go_codegen_deps` in `//p`'s `provider_state`.
    Explicit,
}

/// `//tools:dep` needs `dep_needs`; the `get` of `//p:gen` waits for `gen_held`.
fn workspace(
    plugin: Plugin,
    kind: Kind,
    lane: Lane,
    dep_needs: &str,
    gen_held: &Arc<Semaphore>,
) -> anyhow::Result<(Workspace, Arc<GetLog>)> {
    let goroot = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()?;
    let go = format!("{}/bin/go", String::from_utf8(goroot.stdout)?.trim());
    let provider = FaultProvider::new(
        vec![
            bash(
                "//@heph/bin:go",
                &format!("cp -p '{go}' go"),
                "go",
                &[],
                &[],
            ),
            Target {
                codegen: Some("copy".into()),
                ..bash(
                    GEN,
                    "printf 'package p\\nconst Gen = 1\\n' > $OUT",
                    "gen.go",
                    &[DEP],
                    match lane {
                        Lane::Label => &["go_src"],
                        Lane::Explicit => &[],
                    },
                )
            },
            bash(DEP, "echo dep > $OUT", "dep.txt", &[dep_needs], &[]),
        ],
        Faults {
            held_get: vec![(addr(GEN), Arc::clone(gen_held))],
            ..Faults::default()
        },
    )?;
    let gets = provider.gets();

    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path().to_path_buf();
    let mut b = WorkspaceBuilder::from_dir(dir)
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_exec().with_host_path(),
        ));
    b = match plugin {
        Plugin::Linked => b.with_plugin("go", |init| {
            let provider = plugingo::Provider::with_config(
                init.root.to_path_buf(),
                plugingo::Config {
                    go_version: HOST_GO.to_owned(),
                    govet: govet_addr(),
                    ..Default::default()
                },
                init.runtime.clone(),
            )?;
            let parts = PluginParts::default()
                .with_functions(provider.functions())
                .with_provider(Box::new(provider));
            Ok(plugingo::managed_drivers(None)
                .into_iter()
                .fold(parts, PluginParts::with_managed_driver))
        }),
        Plugin::Cdylib => {
            let dylib = std::env::var("HEPH_GO_CDYLIB").context("HEPH_GO_CDYLIB is not set")?;
            let manifest = serde_json::json!({
                "name": "go",
                "artifacts": [{
                    "os": hcore::htplatform::os(),
                    "arch": hcore::htplatform::arch(),
                    "path": dylib,
                }],
            });
            std::fs::write(root.join("plugin-go.json"), manifest.to_string())
                .context("write the manifest")?;
            b.with_engine(move |e| {
                let spec = serde_json::from_value(serde_json::json!({
                    "path": "plugin-go.json",
                    "options": {"gotool": HOST_GO, "govet": govet_addr()},
                }))
                .expect("plugin spec");
                e.register_plugins(&[spec]).expect("load the go cdylib");
            })
        }
    };
    let ws = b.build()?;
    ws.write_build_file(
        "",
        &format!(
            r#"provider_state(provider = "go", variants = {{"host": {{"goos": "{}", "goarch": "{}"}}}})
"#,
            hcore::htplatform::os(),
            hcore::htplatform::arch(),
        ),
    );
    if lane == Lane::Explicit {
        ws.write_build_file(
            "p",
            &format!("provider_state(provider = \"go\", go_codegen_deps = [\"{GEN}\"])\n"),
        );
    }
    ws.write_file("go.mod", "module example.com/m\n\ngo 1.22\n");
    ws.write_file("p/p.go", "package p\n\nconst V = Gen\n");
    ws.write_file("q/q.go", "package q\n\nconst V = 1\n");
    kind.write(&ws, "a", &["p"]);
    kind.write(
        &ws,
        "b",
        if kind == Kind::Lib {
            &["p"]
        } else {
            &["p", "q"]
        },
    );
    Ok((ws, gets))
}

type Build = tokio::task::JoinHandle<anyhow::Result<()>>;

fn start(ws: &Workspace, rs: &Arc<RequestState>, target: &str) -> Build {
    let (engine, rs, target) = (Arc::clone(&ws.engine), Arc::clone(rs), target.to_owned());
    tokio::spawn(async move {
        tokio::time::timeout(
            BOUND,
            engine.result_addr(
                rs,
                &addr(&target),
                OutputMatcher::All,
                &ResultOptions::default(),
            ),
        )
        .await
        .with_context(|| format!("{target} hung"))?
        .with_context(|| format!("building {target}"))
        .map(drop)
    })
}

async fn until(what: &str, ready: impl Fn() -> bool) -> anyhow::Result<()> {
    tokio::time::timeout(BOUND, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .with_context(|| format!("never happened: {what}"))
}

/// `//a` is resolving `//p`, which waits for `//p:gen`. The query of
/// `//tools:dep` then looks at `//b`, which needs the same of `//p`, and
/// `//p:gen` needs `//tools:dep`.
async fn query_joins(plugin: Plugin) -> anyhow::Result<()> {
    let gen_held = Arc::new(Semaphore::new(0));
    let (ws, gets) = workspace(plugin, Kind::Lib, Lane::Label, QUERY, &gen_held)?;
    let rs = ws.engine.new_state();
    let a = start(&ws, &rs, &Kind::Lib.target("a"));
    until("//a waits for //p:gen", || {
        gets.addrs().contains(&addr(GEN))
    })
    .await?;
    // `//a` can have looks of its own open (the query for `go_src` sources).
    let before = rs.speculative_live();
    let dep = start(&ws, &rs, DEP);
    until("the query looks at //b", || rs.speculative_live() > before).await?;
    gen_held.add_permits(1);
    let (a, dep) = (a.await?, dep.await?);
    a.and(dep)
}

/// The query's look at `//b` is the first to resolve `//p`, and meets the
/// cycle. The test then builds `//b`, and `//a` which no query looked at, as
/// ordinary targets.
///
/// With [`Lane::Label`] it is the query of `//p:_golist` that meets the cycle.
/// The query must not go on without `//p:gen`, and the go provider must not keep
/// a listing made that way: `//p` would be compiled without its generated source.
/// `p.go` uses what that source declares, so `//p`, and what imports it, only
/// builds with it.
async fn query_is_first(plugin: Plugin, lane: Lane) -> anyhow::Result<()> {
    let gen_held = Arc::new(Semaphore::new(1));
    let (ws, gets) = workspace(plugin, Kind::Lib, lane, QUERY, &gen_held)?;
    let rs = ws.engine.new_state();
    start(&ws, &rs, DEP).await??;
    // Nothing else has asked for `//p:gen` yet. `//tools:dep` needs it only
    // through the query's look at `//b`, which imports `//p`.
    anyhow::ensure!(
        gets.addrs().contains(&addr(GEN)),
        "the query never got to the cycle: {:?}",
        gets.addrs()
    );
    let a = start(&ws, &rs, &Kind::Lib.target("a")).await?;
    let b = start(&ws, &rs, &Kind::Lib.target("b")).await?;
    match (a, b) {
        (Ok(()), Ok(())) => Ok(()),
        (a, b) => anyhow::bail!("//a: {a:?}\n//b: {b:?}"),
    }
}

/// No query: `//p`'s generator needs `//b`, which imports `//p`. The user wrote
/// this cycle, so heph must report it whichever importer of `//p` is built.
async fn real_cycle_is_reported(plugin: Plugin, kind: Kind, built: &str) -> anyhow::Result<()> {
    let gen_held = Arc::new(Semaphore::new(1));
    let (ws, _gets) = workspace(plugin, kind, Lane::Label, &kind.target("b"), &gen_held)?;
    let rs = ws.engine.new_state();
    is_a_cycle(start(&ws, &rs, &kind.target(built)).await?);
    Ok(())
}

fn is_a_cycle(end: anyhow::Result<()>) {
    let err = format!("{:#}", end.expect_err("a dependency cycle cannot build"));
    assert!(
        err.contains("cyclic dependency detected"),
        "expected a cycle error, got: {err}"
    );
}

/// The same cycle, met from `//a` and `//b` at once: both start before the `get`
/// of `//p:gen` returns what it needs.
async fn real_cycle_is_reported_to_both(plugin: Plugin, kind: Kind) -> anyhow::Result<()> {
    let gen_held = Arc::new(Semaphore::new(0));
    let (ws, gets) = workspace(plugin, kind, Lane::Label, &kind.target("b"), &gen_held)?;
    let rs = ws.engine.new_state();
    let a = start(&ws, &rs, &kind.target("a"));
    let b = start(&ws, &rs, &kind.target("b"));
    until("//p:gen is asked for", || gets.addrs().contains(&addr(GEN))).await?;
    gen_held.add_permits(1);
    is_a_cycle(a.await?);
    is_a_cycle(b.await?);
    Ok(())
}

/// Go packages that import each other, which Go refuses. One link walks into
/// the cycle and must end in an error that says so.
async fn go_import_cycle_is_reported(plugin: Plugin) -> anyhow::Result<()> {
    let gen_held = Arc::new(Semaphore::new(1));
    let (ws, _gets) = workspace(plugin, Kind::Bin, Lane::Label, "//tools:none", &gen_held)?;
    ws.write_file(
        "main/main.go",
        "package main\n\nimport _ \"example.com/m/x\"\n\nfunc main() {}\n",
    );
    ws.write_file("x/x.go", "package x\n\nimport _ \"example.com/m/y\"\n");
    ws.write_file("y/y.go", "package y\n\nimport _ \"example.com/m/x\"\n");
    let rs = ws.engine.new_state();
    let err = start(&ws, &rs, &Kind::Bin.target("main"))
        .await?
        .expect_err("an import cycle cannot build");
    let err = format!("{err:#}");
    assert!(
        err.contains("import cycle not allowed"),
        "expected an import cycle error, got: {err}"
    );
    Ok(())
}

macro_rules! scenarios {
    ($($(#[$attr:meta])* $name:ident => $run:expr;)*) => {$(
        $(#[$attr])*
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() -> anyhow::Result<()> {
            require_go!();
            $run.await
        }
    )*};
}

scenarios! {
    linked_query_joins => query_joins(Plugin::Linked);
    linked_query_is_first => query_is_first(Plugin::Linked, Lane::Explicit);
    linked_query_is_first_labelled => query_is_first(Plugin::Linked, Lane::Label);
    linked_lib_cycle_from_its_member => real_cycle_is_reported(Plugin::Linked, Kind::Lib, "b");
    linked_lib_cycle_from_another_importer => real_cycle_is_reported(Plugin::Linked, Kind::Lib, "a");
    linked_bin_cycle_from_its_member => real_cycle_is_reported(Plugin::Linked, Kind::Bin, "b");
    linked_bin_cycle_from_another_importer => real_cycle_is_reported(Plugin::Linked, Kind::Bin, "a");
    linked_test_cycle_from_another_importer => real_cycle_is_reported(Plugin::Linked, Kind::Test, "a");
    linked_xtest_cycle_from_another_importer => real_cycle_is_reported(Plugin::Linked, Kind::Xtest, "a");
    linked_lib_cycle_from_both => real_cycle_is_reported_to_both(Plugin::Linked, Kind::Lib);
    linked_bin_cycle_from_both => real_cycle_is_reported_to_both(Plugin::Linked, Kind::Bin);
    linked_go_import_cycle => go_import_cycle_is_reported(Plugin::Linked);
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_query_joins => query_joins(Plugin::Cdylib);
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_query_is_first => query_is_first(Plugin::Cdylib, Lane::Explicit);
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_query_is_first_labelled => query_is_first(Plugin::Cdylib, Lane::Label);
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_lib_cycle_from_its_member => real_cycle_is_reported(Plugin::Cdylib, Kind::Lib, "b");
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_lib_cycle_from_another_importer => real_cycle_is_reported(Plugin::Cdylib, Kind::Lib, "a");
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_bin_cycle_from_its_member => real_cycle_is_reported(Plugin::Cdylib, Kind::Bin, "b");
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_bin_cycle_from_another_importer => real_cycle_is_reported(Plugin::Cdylib, Kind::Bin, "a");
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_test_cycle_from_another_importer => real_cycle_is_reported(Plugin::Cdylib, Kind::Test, "a");
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_xtest_cycle_from_another_importer => real_cycle_is_reported(Plugin::Cdylib, Kind::Xtest, "a");
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_lib_cycle_from_both => real_cycle_is_reported_to_both(Plugin::Cdylib, Kind::Lib);
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_bin_cycle_from_both => real_cycle_is_reported_to_both(Plugin::Cdylib, Kind::Bin);
    #[ignore = "needs HEPH_GO_CDYLIB"]
    cdylib_go_import_cycle => go_import_cycle_is_reported(Plugin::Cdylib);
}
