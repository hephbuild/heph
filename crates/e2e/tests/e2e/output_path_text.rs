//! An output path or group that an author may write gives the same build over the
//! plugin interface as with the plugin linked in: the same def hash, the same
//! key and the same files. Examples are an `out` such as `./x`, a file
//! `my report.txt` and a group `linux/arm64`.
//!
//! Go's drivers declare an `out` as it was written, and `go.testmain` is the
//! one that builds without a toolchain. (The drivers of oci and `archive` refuse
//! such an `out`, and `exec` shortens it.) `go.testmain` takes files only, so a
//! driver of this test builds the rest. The files of that driver go into the
//! `go.testmain` and into an `oci.layer`, so they reach a plugin as inputs too.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::drain;
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::{PluginInit, PluginParts};
use heph::htaddr::parse_addr;
use heph::pluginbuildfile;
use hplugin::driver::outputartifact::{self, ContentRaw, OutputArtifact};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse,
};
use hplugin::htspec::Spec;
use hplugin_go::plugingo::{GoPackage, GoTestmainDriver, encode_go_package};
use hplugin_oci::pluginoci;
use htestkit::{WorkspaceBuilder, output_facts};
use std::collections::BTreeMap;
use std::sync::Arc;

type Seam = fn(&PluginInit, PluginParts) -> anyhow::Result<PluginParts>;

const SEAMS: [(&str, Seam); 2] = [
    ("linked", |_, parts| Ok(parts)),
    ("protocol", plugin_testkit::over),
];

/// Each `out`, and the file that it is or has in it. None has a `..`, because
/// heph cannot pack such a path in either case.
const OUTS: [(&str, &str); 4] = [
    ("./x", "app/x"),
    ("a//b", "app/a/b"),
    ("d/", "app/d/f"),
    ("./d//", "app/d/f"),
];

/// Handed over by the run itself, in a group of its own.
const REPORT: &str = "my report.txt";
const REPORT_GROUP: &str = "linux/arm64";

/// Config for a `verbatim` target.
#[derive(Spec)]
struct VerbatimSpec {
    /// The output, a directory if it ends in `/`.
    #[spec(required)]
    out: String,
}

/// Declares its `out` with the text that the author wrote, and writes what
/// `go.golist` would of a package without files.
struct Verbatim;

fn output(group: &str, content: Content, collect: bool) -> Output {
    Output {
        group: group.to_owned(),
        paths: vec![Path {
            content,
            codegen_tree: CodegenMode::None,
            collect,
        }],
    }
}

#[async_trait]
impl ManagedDriver for Verbatim {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "verbatim".to_owned(),
        })
    }

    fn schema(&self) -> DriverSchema {
        VerbatimSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let VerbatimSpec { out } = VerbatimSpec::from(&req.target_spec.config)?;
        let path = format!("{}/{out}", addr.package);
        let content = if out.ends_with('/') {
            Content::DirPath(path)
        } else {
            Content::FilePath(path)
        };
        let report = Content::FilePath(format!("{}/{REPORT}", addr.package));
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                hash: out.clone().into_bytes(),
                raw_def: Arc::new(out),
                outputs: vec![
                    output("", content, true),
                    output(REPORT_GROUP, report, false),
                ],
                cache: CacheConfig::on(false),
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let target = &req.request.target;
        let out = target.def_de::<String>();
        let mut file = req.sandbox_pkg_dir.join(out);
        if out.ends_with('/') {
            file.push("f");
        }
        std::fs::create_dir_all(file.parent().context("a directory")?)?;
        let package = encode_go_package(&GoPackage {
            import_path: "example.com/app".to_owned(),
            ..Default::default()
        })?;
        std::fs::write(&file, package).context("write the output")?;
        Ok(
            ManagedRunResponse::default().with_artifacts(vec![OutputArtifact {
                group: REPORT_GROUP.to_owned(),
                name: REPORT.to_owned(),
                r#type: outputartifact::Type::Output,
                content: outputartifact::Content::Raw(ContentRaw {
                    data: b"fine\n".to_vec(),
                    path: format!("{}/{REPORT}", target.addr.package),
                    x: false,
                }),
                hashout: "f19e".to_owned(),
            }]),
        )
    }
}

/// The def hash, the key and the [`output_facts`] of a target with this `out`,
/// of the layer that has its files and of a `go.testmain`, built over `seam`.
/// `file` is what the first one builds.
async fn build(seam: Seam, out: &str, file: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("verbatim", move |init| {
            let parts = PluginParts::default().with_managed_driver(Box::new(Verbatim));
            seam(init, parts)
        })
        .with_plugin("oci", move |init| {
            let driver = Box::new(pluginoci::layer::Driver::new());
            seam(init, PluginParts::default().with_managed_driver(driver))
        })
        .with_plugin("go", move |init| {
            let parts = PluginParts::default().with_managed_driver(Box::new(GoTestmainDriver));
            seam(init, parts)
        })
        .build()?;
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "t", driver = "verbatim", out = "{out}")
target(name = "layer", driver = "oci.layer", srcs = [":t"], prefix = "/usr/bin")
target(name = "package", driver = "verbatim", out = "./package.bin")
target(
    name = "main",
    driver = "go.testmain",
    deps = {{"golist": [":package"]}},
    out = {{"go": ["./testmain.go"]}},
)
"#
        ),
    );

    let mut facts = BTreeMap::new();
    for (target, files) in [
        ("//app:t", vec![file, "app/my report.txt"]),
        ("//app:layer", vec![]),
        ("//app:main", vec!["app/testmain.go"]),
    ] {
        let addr = parse_addr(target)?;
        let rs = ws.engine.new_state();
        let def = Arc::clone(&ws.engine).get_def(rs.clone(), &addr).await?;
        let meta = Arc::clone(&ws.engine).meta(rs.clone(), &addr).await?;
        drain(rs).await;
        let hash = String::from_utf8(def.target_def.hash.clone())?;
        facts.insert(format!("{target}: def hash"), hash);
        facts.insert(format!("{target}: hashin"), meta.hashin);

        let result = ws.run(target).await?;
        let built = output_facts(&ws.engine, &addr, &result)?;
        for file in files {
            let entry = |fact: &String| fact.ends_with(&format!(" {file}"));
            assert!(built.keys().any(entry), "no {file} in {built:#?}");
        }
        facts.extend(
            built
                .into_iter()
                .map(|(k, v)| (format!("{target}: {k}"), v)),
        );
    }
    Ok(facts)
}

#[tokio::test]
async fn an_output_as_its_author_wrote_it_builds_the_same_over_every_seam() -> anyhow::Result<()> {
    for (out, file) in OUTS {
        let mut first = None;
        for (name, seam) in SEAMS {
            let now = build(seam, out, file)
                .await
                .with_context(|| format!("out = {out:?}, {name}"))?;
            let first = first.get_or_insert_with(|| now.clone());
            assert_eq!(*first, now, "out = {out:?}: {name} differs");
        }
    }
    Ok(())
}
