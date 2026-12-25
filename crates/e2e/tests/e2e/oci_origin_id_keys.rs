//! What an image's key holds of its deps (`docs/CACHE_KEYS.md`): which content
//! fills which place, and not the address that produced it.
//!
//! `origin_id_keys` proves both halves for the builtin drivers. An image is where
//! the first half matters most: two layers that trade places are the same
//! bytes in the same number, and another image.
//!
//! No docker: `docker_build` runs `crate::oci`'s fake, so for it the tests
//! compare keys, not images.

#![expect(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    reason = "restriction/style lints scoped to production code; tests are exempt. \
              `serde_json::Value`'s Index is infallible: a missing key reads as Null."
)]

use crate::oci::Fake;
use anyhow::Context as _;
use heph::engine::{OutputMatcher, PluginParts, ResultOptions};
use hplugin_oci::pluginoci;
use htestkit::WorkspaceBuilder;
use std::collections::HashMap;
use std::io::Read as _;
use std::sync::Arc;

fn workspace(fake: &Fake) -> anyhow::Result<htestkit::Workspace> {
    let docker = fake.bin.to_string_lossy().into_owned();
    WorkspaceBuilder::new()?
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
        .with_plugin("oci", move |init| {
            Ok(PluginParts::default()
                .with_provider(Box::new(pluginoci::platform::Provider::new(&init.name)))
                .with_managed_driver(Box::new(pluginoci::image::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::layer::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::index::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::docker_build::Driver::with_binary(
                    docker.clone(),
                )))
                .with_managed_driver(Box::new(pluginoci::platform::Driver::with_binary(docker))))
        })
        .build()
}

/// Build `//app:<name>` of the BUILD file `text` in a workspace of its own: the
/// bytes of its default output, and its key.
async fn build(text: &str, name: &str) -> anyhow::Result<(Vec<u8>, String)> {
    let fake = Fake::new();
    let ws = workspace(&fake)?;
    ws.write_build_file("app", text);
    let addr = heph::htaddr::parse_addr(&format!("//app:{name}"))?;
    let rs = ws.engine.new_state();
    let result = Arc::clone(&ws.engine)
        .result_addr(
            Arc::clone(&rs),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await
        .with_context(|| format!("building {name} of\n{text}"))?;
    let bytes = htestkit::artifact_bytes(&result);
    drop(result);
    let hashin = Arc::clone(&ws.engine).meta(rs, &addr).await?.hashin;
    Ok((bytes, hashin))
}

/// The key of `//app:<name>` is the same in both BUILD files.
async fn assert_stays(name: &str, before: &str, after: &str) -> anyhow::Result<()> {
    assert_ne!(before, after, "the two BUILD files must differ");
    let first = build(before, name).await?;
    let second = build(after, name).await?;
    assert_eq!(first.1, second.1, "the key must stay");
    assert!(first.0 == second.0, "the same key, so the same bytes");
    Ok(())
}

/// The members of the tar `bytes`, by name.
fn members(bytes: &[u8]) -> anyhow::Result<HashMap<String, Vec<u8>>> {
    let mut members = HashMap::new();
    for entry in tar::Archive::new(bytes).entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        members.insert(name, data);
    }
    Ok(members)
}

/// The files of each image in the OCI layout tar `bytes`, bottom layer first,
/// behind the image's architecture: `["amd64: a b"]`.
fn images(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
    let members = members(bytes)?;
    let blob = |descriptor: &serde_json::Value| -> anyhow::Result<&Vec<u8>> {
        let digest = descriptor["digest"].as_str().context("no digest")?;
        members
            .get(&format!("blobs/{}", digest.replace(':', "/")))
            .with_context(|| format!("no blob {digest}"))
    };
    let mut out = Vec::new();
    let mut pending = vec![members.get("index.json").context("no index.json")?];
    while let Some(raw) = pending.pop() {
        let node: serde_json::Value = serde_json::from_slice(raw)?;
        let Some(layers) = node["layers"].as_array() else {
            for manifest in node["manifests"].as_array().context("no manifests")? {
                pending.push(blob(manifest)?);
            }
            continue;
        };
        let config: serde_json::Value = serde_json::from_slice(blob(&node["config"])?)?;
        let arch = config["architecture"].as_str().context("no architecture")?;
        let mut image = format!("{arch}:");
        for layer in layers {
            for entry in tar::Archive::new(blob(layer)?.as_slice()).entries()? {
                let mut entry = entry?;
                if entry.header().entry_type().is_file() {
                    image.push(' ');
                    entry.read_to_string(&mut image)?;
                }
            }
        }
        out.push(image);
    }
    out.sort();
    Ok(out)
}

/// `after` is another image: each BUILD file gives its own under its own key.
async fn assert_moves(
    before: &str,
    after: &str,
    want_before: &[&str],
    want_after: &[&str],
) -> anyhow::Result<()> {
    let first = build(before, "img").await?;
    let second = build(after, "img").await?;
    assert_eq!(images(&first.0)?, want_before);
    assert_eq!(images(&second.0)?, want_after);
    assert_ne!(first.1, second.1, "the key must move");
    Ok(())
}

/// A target `name` writing `text` to `<text>.txt`.
fn leaf(name: &str, text: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"bash\", out = \"{text}.txt\", \
         run = \"printf {text} > $OUT\")\n"
    )
}

/// An uncompressed layer `name` of the target `src`.
fn layer(name: &str, src: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"oci.layer\", srcs = [\":{src}\"], \
         prefix = \"/etc\", compress = False)\n"
    )
}

fn group(name: &str, deps: &str) -> String {
    format!("target(name = \"{name}\", driver = \"group\", deps = [{deps}])\n")
}

/// An image `name` of one platform, `linux/<arch>`.
fn image(name: &str, arch: &str, args: &str) -> String {
    format!(
        "target(name = \"{name}\", driver = \"oci.image\", platforms = [\"linux/{arch}\"], \
         {args})\n"
    )
}

/// The layers `:one`, holding `one`, and `:two`, holding `two`.
fn one_and_two() -> String {
    [
        leaf("f1", "one"),
        leaf("f2", "two"),
        layer("one", "f1"),
        layer("two", "f2"),
    ]
    .concat()
}

#[tokio::test]
async fn renaming_an_alias_of_a_layer_keeps_the_images_key() -> anyhow::Result<()> {
    let text = |alias: &str| {
        [
            one_and_two(),
            group(alias, "\":one\""),
            image(
                "img",
                "amd64",
                &format!("layers = [\":{alias}\", \":two\"]"),
            ),
        ]
        .concat()
    };
    assert_stays("img", &text("alias"), &text("renamed")).await
}

#[tokio::test]
async fn renaming_a_layers_src_keeps_its_key_and_the_images() -> anyhow::Result<()> {
    let text = |src: &str| {
        [
            leaf(src, "one"),
            layer("one", src),
            image("img", "amd64", "layers = [\":one\"]"),
        ]
        .concat()
    };
    for name in ["one", "img"] {
        assert_stays(name, &text("src"), &text("renamed")).await?;
    }
    Ok(())
}

/// The image's `out` is fixed, so its files say nothing of its name.
#[tokio::test]
async fn renaming_an_image_keeps_its_indexs_key() -> anyhow::Result<()> {
    let text = |amd: &str| {
        [
            one_and_two(),
            image(amd, "amd64", "layers = [\":one\"], out = \"amd.tar\""),
            image("arm", "arm64", "layers = [\":two\"], out = \"arm.tar\""),
            format!(
                "target(name = \"idx\", driver = \"oci.index\", images = [\":{amd}\", \":arm\"])\n"
            ),
        ]
        .concat()
    };
    assert_stays("idx", &text("amd"), &text("renamed")).await
}

#[tokio::test]
async fn layers_trading_places_move_the_key() -> anyhow::Result<()> {
    let text = |layers: &str| {
        [
            one_and_two(),
            image("img", "amd64", &format!("layers = [{layers}]")),
        ]
        .concat()
    };
    assert_moves(
        &text("\":one\", \":two\""),
        &text("\":two\", \":one\""),
        &["amd64: one two"],
        &["amd64: two one"],
    )
    .await
}

/// The architectures an index lists, in order, in the layout tar `bytes`.
fn listed(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
    let members = members(bytes)?;
    let mut node: serde_json::Value =
        serde_json::from_slice(members.get("index.json").context("no index.json")?)?;
    // The layout's own index names the image index, which lists the images.
    while node["manifests"][0]["platform"].is_null() {
        let digest = node["manifests"][0]["digest"]
            .as_str()
            .context("no digest")?;
        let blob = members
            .get(&format!("blobs/{}", digest.replace(':', "/")))
            .with_context(|| format!("no blob {digest}"))?;
        node = serde_json::from_slice(blob)?;
    }
    node["manifests"]
        .as_array()
        .context("no manifests")?
        .iter()
        .map(|m| {
            let arch = m["platform"]["architecture"].as_str();
            arch.map(str::to_owned).context("no architecture")
        })
        .collect()
}

/// The index lists its images in the order of `images`, which is in its bytes,
/// so in its digest.
#[tokio::test]
async fn images_trading_places_move_the_indexs_key() -> anyhow::Result<()> {
    let text = |images: &str| {
        [
            one_and_two(),
            image("amd", "amd64", "layers = [\":one\"]"),
            image("arm", "arm64", "layers = [\":two\"]"),
            format!("target(name = \"idx\", driver = \"oci.index\", images = [{images}])\n"),
        ]
        .concat()
    };
    let first = build(&text("\":amd\", \":arm\""), "idx").await?;
    let second = build(&text("\":arm\", \":amd\""), "idx").await?;
    assert_eq!(listed(&first.0)?, ["amd64", "arm64"]);
    assert_eq!(listed(&second.0)?, ["arm64", "amd64"]);
    assert_ne!(first.1, second.1, "the key must move");
    Ok(())
}

#[tokio::test]
async fn platforms_trading_layers_move_the_key() -> anyhow::Result<()> {
    let text = |amd: &str, arm: &str| {
        format!(
            "{}target(name = \"img\", driver = \"oci.image\", \
             platforms = [\"linux/amd64\", \"linux/arm64\"], layers_by_platform = \
             {{\"linux/amd64\": [\":{amd}\"], \"linux/arm64\": [\":{arm}\"]}})\n",
            one_and_two()
        )
    };
    assert_moves(
        &text("one", "two"),
        &text("two", "one"),
        &["amd64: one", "arm64: two"],
        &["amd64: two", "arm64: one"],
    )
    .await
}

/// The layer in the base trades places with the one stacked on it.
#[tokio::test]
async fn the_base_and_a_layer_trading_contents_move_the_key() -> anyhow::Result<()> {
    let text = |below: &str, above: &str| {
        [
            one_and_two(),
            image(
                "base",
                "amd64",
                &format!("layers = [\":{below}\"], layout = True"),
            ),
            image(
                "img",
                "amd64",
                &format!("base = \":base\", layers = [\":{above}\"]"),
            ),
        ]
        .concat()
    };
    assert_moves(
        &text("one", "two"),
        &text("two", "one"),
        &["amd64: one two"],
        &["amd64: two one"],
    )
    .await
}

/// `layers` names two groups and does not change: only their members trade.
/// One group of two is no case of its own, since `layers` refuses an entry
/// that produced two layers.
#[tokio::test]
async fn groups_of_layers_trading_members_move_the_key() -> anyhow::Result<()> {
    let text = |lower: &str, upper: &str| {
        [
            one_and_two(),
            group("lower", &format!("\":{lower}\"")),
            group("upper", &format!("\":{upper}\"")),
            image("img", "amd64", "layers = [\":lower\", \":upper\"]"),
        ]
        .concat()
    };
    assert_moves(
        &text("one", "two"),
        &text("two", "one"),
        &["amd64: one two"],
        &["amd64: two one"],
    )
    .await
}

/// Each driver keys the output group its option names, `:both|release` or
/// `:both|debug`: the dep is one target either way.
#[tokio::test]
async fn naming_another_output_group_of_a_dep_moves_the_key() -> anyhow::Result<()> {
    let both = |release: &str, debug: &str| {
        format!(
            "{}target(name = \"both\", driver = \"group\", \
             deps = {{\"release\": [\":{release}\"], \"debug\": [\":{debug}\"]}})\n",
            one_and_two()
        )
    };
    let img = |group: &str| {
        let args = format!("layers = [\":both|{group}\"]");
        [both("one", "two"), image("img", "amd64", &args)].concat()
    };
    assert_moves(
        &img("release"),
        &img("debug"),
        &["amd64: one"],
        &["amd64: two"],
    )
    .await?;

    let srcs = |group: &str| [both("f1", "f2"), layer("img", &format!("both|{group}"))].concat();
    // A tar of one file, `name`, the same bytes on every run.
    let tarred = |name: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"{name}.tar\", \
             run = \"touch -t 200001010000 {name} && tar -cf $OUT {name}\")\n"
        )
    };
    let tar = |group: &str| {
        [
            tarred("t1"),
            tarred("t2"),
            both("t1", "t2"),
            format!("target(name = \"img\", driver = \"oci.layer\", tar = \":both|{group}\")\n"),
        ]
        .concat()
    };
    let context = |group: &str| {
        let args = format!(
            "context_by_platform = {{\"linux/amd64\": {{\"bin\": [\":both|{group}\"]}}, \
             \"linux/arm64\": {{\"bin\": [\":both|{group}\"]}}}}"
        );
        [both("f1", "f2"), docker_build(&args)].concat()
    };
    for text in [&srcs as &dyn Fn(&str) -> String, &tar, &context] {
        let release = build(&text("release"), "img").await?;
        let debug = build(&text("debug"), "img").await?;
        assert_ne!(release.1, debug.1, "the key must move: {}", text("debug"));
    }
    Ok(())
}

/// A `docker_build` with the given arguments, beside its Dockerfile.
fn docker_build(args: &str) -> String {
    format!(
        "target(name = \"dockerfile\", driver = \"bash\", out = \"Dockerfile\", \
         run = \"echo FROM scratch > $OUT\")\n\
         target(name = \"img\", driver = \"oci.docker_build\", context = [\":dockerfile\"], \
         platforms = [\"linux/amd64\", \"linux/arm64\"], {args})\n"
    )
}

#[tokio::test]
async fn docker_build_platforms_trading_contexts_move_the_key() -> anyhow::Result<()> {
    // One file name on both platforms, as `SRC_BIN` names one path.
    let bin = |name: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"bin\", \
             run = \"printf {name} > $OUT\")\n"
        )
    };
    let text = |amd: &str, arm: &str| {
        [
            bin("a"),
            bin("b"),
            docker_build(&format!(
                "context_by_platform = {{\"linux/amd64\": {{\"bin\": [\":{amd}\"]}}, \
                 \"linux/arm64\": {{\"bin\": [\":{arm}\"]}}}}"
            )),
        ]
        .concat()
    };
    let first = build(&text("a", "b"), "img").await?;
    let second = build(&text("b", "a"), "img").await?;
    assert_ne!(first.1, second.1, "the key must move");
    Ok(())
}

#[tokio::test]
async fn docker_build_base_names_trading_images_move_the_key() -> anyhow::Result<()> {
    let text = |build_on: &str, run_on: &str| {
        [
            one_and_two(),
            image("i1", "amd64", "layers = [\":one\"], layout = True"),
            image("i2", "amd64", "layers = [\":two\"], layout = True"),
            docker_build(&format!(
                "bases = {{\"build\": [\":{build_on}\"], \"run\": [\":{run_on}\"]}}"
            )),
        ]
        .concat()
    };
    let first = build(&text("i1", "i2"), "img").await?;
    let second = build(&text("i2", "i1"), "img").await?;
    assert_ne!(first.1, second.1, "the key must move");
    Ok(())
}
