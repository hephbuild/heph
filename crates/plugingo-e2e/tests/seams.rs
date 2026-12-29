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
use heph::engine::RemoteCacheDef;
use htestkit::{Workspace, output_facts};
use std::collections::{BTreeMap, BTreeSet};

/// Every way heph reaches a plugin. The others are compared with the first.
const SEAMS: [(&str, Seam); 2] = [("linked", linked), ("next", plugin_testkit::over)];

/// What is built: a binary whose library embeds a file and has a generated
/// source, the library's test binary, and what checks the two packages.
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
            let facts = output_facts(&ws.engine, &addr, &result)
                .with_context(|| format!("the outputs of {target}"))?;
            built.outputs.insert(target, facts);
        }
    }
    Ok(built)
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
