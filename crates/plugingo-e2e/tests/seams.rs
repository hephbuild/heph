#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The go plugin builds the same outputs over every plugin interface.
//!
//! `recorded_outputs` in `crates/e2e` proves this for the plugins that need no
//! toolchain, against a recording. Here there is none, since one would hold for
//! a single Go version: each interface is compared with the plugin linked in,
//! built by the same `go` in the same test. A new interface is an entry in
//! [`SEAMS`].
//!
//! The module builds for linux/amd64 on every machine, and nothing it builds is
//! run. It imports the standard library only, so the test needs no network.

mod common;

use anyhow::Context as _;
use common::shared_std::cache_def;
use common::{SEAM_VARIANT, Seam, cache_outcomes, fixture, linked, make_workspace_over};
use hcore::events::CacheOutcomeKind;
use heph::engine::{EResult, PluginDriver, PluginInit, PluginParts, RemoteCacheDef};
use hplugin_sdk::stabby as guest;
use hplugin_stabby::load_stable as host;
use htestkit::{Workspace, output_facts};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Every way heph reaches a plugin. The others are compared with the first.
const SEAMS: [(&str, Seam); 2] = [("linked", linked), ("stabby", stabby)];

/// The go plugin as a loaded cdylib's is: exported as `plugin-go-cdylib` does,
/// taken in as the engine does.
fn stabby(init: &PluginInit, parts: PluginParts) -> anyhow::Result<PluginParts> {
    use buffa::Message as _;
    let plugin = init.name.as_str();
    // What heph hands a cdylib's create entry: the SDK learns from it what this
    // heph knows.
    let config = hplugin_abi::convert_stabby::CreateConfig::new(
        &init.root,
        &*init.home,
        plugin,
        Default::default(),
    );
    let config = hplugin_abi::convert_stabby::create_config_to_pb(&config).encode_to_vec();
    guest::create_config_from_bytes(&config)?;

    // Whatever else the plugin has one day has to cross too, or be left out
    // here on purpose.
    let PluginParts {
        provider,
        drivers,
        functions,
        hooks,
        runners,
        presenters,
        credential_decl: _,
        sources,
        cache_backends,
        hosts,
        holds,
        left_out,
    } = parts;
    anyhow::ensure!(
        hooks.is_empty()
            && runners.is_empty()
            && presenters.is_empty()
            && sources.is_empty()
            && cache_backends.is_empty()
            && hosts.is_empty()
            && holds.is_empty()
            && left_out.is_empty(),
        "the go plugin has a kind of component this test does not carry over"
    );

    let (functions, handle) = guest::make_plugin_functions(plugin, functions)?;
    let functions = host::decode_functions(plugin, functions.into_iter().collect(), handle)?;
    let provider = provider.context("the go plugin's provider")?;
    let provider = guest::make_dyn_plugin_provider(plugin, Arc::from(provider));
    let provider = host::StableRemoteProvider::new(provider, plugin)?;
    let drivers = drivers
        .into_iter()
        .map(|driver| match driver {
            PluginDriver::Managed(d) => guest::named_boxed_managed_driver(plugin, d),
            PluginDriver::Plain(_) => anyhow::bail!("a driver no cdylib can export"),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let parts = PluginParts::default()
        .with_functions(functions)
        .with_provider(Box::new(provider));
    Ok(host::decode_drivers(drivers)?
        .into_iter()
        .fold(parts, |parts, (_, driver)| {
            parts.with_managed_driver(Box::new(driver.with_plugin(plugin)))
        }))
}

/// What is built: a binary whose library embeds a file, the library's test
/// binary, and what checks the two packages.
fn roots() -> [String; 6] {
    [
        format!("//cmd:build@v={SEAM_VARIANT}"),
        format!("//lib:build_test@v={SEAM_VARIANT}"),
        "//lib:lint-check".to_owned(),
        "//cmd:lint-check".to_owned(),
        "//lib:lint-inspect".to_owned(),
        "//lib:format-check".to_owned(),
    ]
}

/// The drivers that have to have built something, or the comparison would miss
/// what they hand over the interface.
const DRIVERS: [&str; 8] = [
    "go.golist",
    "go.compile",
    "go.testmain",
    "go.link",
    "go.lint",
    "go.lint_gate",
    "go.lint_inspect",
    "go.format_check",
];

/// Fills the remote cache at `dir` with the standard library, compiled and
/// analyzed once for every seam: it is most of the work, and over a hundred
/// packages that all go through the same drivers. It comes from a module that
/// imports what the fixture and its test binary do, except `html`, so that
/// each seam still builds one standard package itself. An upload that failed
/// costs time and nothing else.
async fn seed_std(dir: &std::path::Path) -> anyhow::Result<()> {
    let module = hcore::fsutil::tempdir().context("tempdir")?;
    for (name, content) in [
        ("go.mod", "module example.com/seed\n\ngo 1.21\n"),
        (".golangci.yml", "version: \"2\"\n"),
        (
            "seed.go",
            "package seed\n\nimport (\n\t_ \"embed\"\n\t_ \"os\"\n\t_ \"strings\"\n)\n",
        ),
        (
            "seed_test.go",
            "package seed\n\nimport \"testing\"\n\nfunc TestSeed(t *testing.T) {}\n",
        ),
    ] {
        std::fs::write(module.path().join(name), content)
            .with_context(|| format!("write the seeding module's {name}"))?;
    }
    let ws = make_workspace_over(linked, module, vec![cache_def(dir, true)])?;
    for root in [
        format!("//:build_test@v={SEAM_VARIANT}"),
        "//:lint-check".to_owned(),
    ] {
        outcomes(&ws, &root).await?;
    }
    Ok(())
}

/// Builds `addr`; what each target of the build found in the cache.
async fn outcomes(ws: &Workspace, addr: &str) -> anyhow::Result<Vec<(String, CacheOutcomeKind)>> {
    match cache_outcomes(ws, addr).await {
        Ok(outcomes) => Ok(outcomes),
        // `err` only marks the failure; a second run's names the cause.
        Err(err) => Err(ws.run(addr).await.err().unwrap_or(err)),
    }
    .with_context(|| format!("build {addr}"))
}

/// What the workspace built itself, and not got from the shared cache. A seam
/// that changed the cache key of a standard package's target would miss there
/// and build it, so it would show as a target the first seam does not have.
struct Built {
    /// Each target's [`output_facts`].
    outputs: BTreeMap<String, BTreeMap<String, String>>,
    drivers: BTreeSet<String>,
}

async fn build(seam: Seam, std: RemoteCacheDef) -> anyhow::Result<Built> {
    let ws = make_workspace_over(seam, fixture("seams")?, vec![std])?;
    let mut built = Built {
        outputs: BTreeMap::new(),
        drivers: BTreeSet::new(),
    };
    for root in roots() {
        for (target, outcome) in outcomes(&ws, &root).await? {
            if outcome != CacheOutcomeKind::Miss {
                continue;
            }
            let addr = heph::htaddr::parse_addr(&target)?;
            built
                .drivers
                .insert(ws.get_spec(&target).await?.driver.clone());
            let result = ws.run_addr(addr.clone()).await?;
            let facts = output_facts(&ws.engine, &addr, &by_group(&result)?)
                .with_context(|| format!("the outputs of {target}"))?;
            built.outputs.insert(target, facts);
        }
    }
    Ok(built)
}

/// `result` with its artifacts sorted by output group, each group's in the order
/// they came in. The go drivers list a target's groups in the order of a
/// `HashMap`, which is another one in every run, linked in or not. No key sees
/// it. That an interface keeps the order it is given is held by
/// `recorded_outputs`, whose fixture always gives the same.
fn by_group(result: &EResult) -> anyhow::Result<EResult> {
    let mut meta = result.artifacts_meta.to_vec();
    meta.sort_by(|a, b| a.group.cmp(&b.group));
    let mut artifacts = Vec::with_capacity(result.artifacts.len());
    for artifact in &result.artifacts {
        let hashout = artifact.hashout()?;
        let group = meta.iter().position(|m| m.hashout == hashout);
        artifacts.push((group, Arc::clone(artifact)));
    }
    artifacts.sort_by_key(|(group, _)| *group);
    Ok(EResult {
        artifacts: artifacts.into_iter().map(|(_, a)| a).collect(),
        support_artifacts: result.support_artifacts.clone(),
        artifacts_meta: meta.into(),
    })
}

/// One line for each fact that only one of the two has.
fn differences(a: &Built, b: &Built) -> Vec<String> {
    let none = BTreeMap::new();
    let targets: BTreeSet<&String> = a.outputs.keys().chain(b.outputs.keys()).collect();
    let mut lines = Vec::new();
    for target in targets {
        let a = a.outputs.get(target).unwrap_or(&none);
        let b = b.outputs.get(target).unwrap_or(&none);
        let facts: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
        for fact in facts {
            let (a, b) = (a.get(fact), b.get(fact));
            if a != b {
                lines.push(format!("{target}: {fact}: {a:?}, now {b:?}"));
            }
        }
    }
    lines
}

#[tokio::test]
async fn the_go_plugin_builds_the_same_over_every_seam() -> anyhow::Result<()> {
    common::require_go!();
    let std = hcore::fsutil::tempdir().context("tempdir")?;
    seed_std(std.path()).await.context("seed std")?;

    let mut first: Option<Built> = None;
    for (name, seam) in SEAMS {
        let now = build(seam, cache_def(std.path(), false))
            .await
            .with_context(|| format!("over {name}"))?;
        for driver in DRIVERS {
            assert!(
                now.drivers.contains(driver),
                "{name}: {driver} built nothing"
            );
        }
        let Some(first) = &first else {
            first = Some(now);
            continue;
        };
        let lines = differences(first, &now);
        assert!(
            lines.is_empty(),
            "{name} differs from {}:\n{}",
            SEAMS[0].0,
            lines.join("\n")
        );
    }
    Ok(())
}
