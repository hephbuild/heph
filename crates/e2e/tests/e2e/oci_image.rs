#![expect(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    reason = "restriction/style lints scoped to production code; tests are exempt. \
              `serde_json::Value`'s Index is infallible — a missing key reads as Null — so \
              indexing a parsed manifest cannot panic the way slicing a Vec can."
)]

//! End-to-end coverage for `oci.layer` + `oci.image`, through the real engine.
//!
//! **Nothing here is gated on docker being installed, and that is the point.**
//! These drivers spawn no process, open no socket and read no host binary — a
//! test that needed a daemon would be testing something else. The `docker_build`
//! suite next door (`oci_docker.rs`) is where a real daemon is required.
//!
//! What only the engine can prove, and so lives here rather than in the
//! plugin's unit tests: that the layer tar really reaches the image target as a
//! collected artifact, that an unchanged input is a cache hit, that changing
//! *only* a config attribute re-keys, and that the layout the driver wrote
//! reads back as an image.

use hplugin_oci::pluginoci;
use htestkit::WorkspaceBuilder;
use std::collections::HashMap;

fn workspace() -> htestkit::Workspace {
    builder().build().expect("build workspace")
}

fn builder() -> WorkspaceBuilder {
    WorkspaceBuilder::new()
        .expect("workspace tempdir")
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .with_plugin("oci", |_| {
            Ok(heph::engine::PluginParts::default()
                .with_managed_driver(Box::new(pluginoci::image::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::layer::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::index::Driver::new())))
        })
}

/// Every member of the image's layout tar, by name.
fn layout_members(bytes: &[u8]) -> Vec<String> {
    let mut ar = tar::Archive::new(std::io::Cursor::new(bytes.to_vec()));
    ar.entries()
        .expect("entries")
        .map(|e| {
            e.expect("entry")
                .path()
                .expect("path")
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// The layout's blobs, by digest, read out of the archive.
fn layout_blobs(bytes: &[u8]) -> HashMap<String, Vec<u8>> {
    use std::io::Read as _;
    let mut ar = tar::Archive::new(std::io::Cursor::new(bytes.to_vec()));
    let mut out = HashMap::new();
    for entry in ar.entries().expect("entries") {
        let mut entry = entry.expect("entry");
        let name = entry.path().expect("path").to_string_lossy().into_owned();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).expect("read");
        if let Some(rest) = name.strip_prefix("blobs/")
            && let Some((algo, hex)) = rest.split_once('/')
        {
            out.insert(format!("{algo}:{hex}"), buf);
        }
    }
    out
}

/// Follow the layout's `index.json` to the one image manifest inside it. The
/// entry point is wrapped in a nested, `ref.name`-annotated index (what buildx's
/// `oci-layout://` needs), so this hops twice.
fn manifest_of(bytes: &[u8]) -> serde_json::Value {
    let blobs = layout_blobs(bytes);
    let mut ar = tar::Archive::new(std::io::Cursor::new(bytes.to_vec()));
    let mut index = None;
    for entry in ar.entries().expect("entries") {
        use std::io::Read as _;
        let mut entry = entry.expect("entry");
        if entry.path().expect("path").to_string_lossy() == "index.json" {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).expect("read");
            index = Some(serde_json::from_slice::<serde_json::Value>(&buf).expect("index"));
        }
    }
    let mut current = index.expect("the layout must have an index.json");
    loop {
        let digest = current["manifests"][0]["digest"]
            .as_str()
            .expect("an index entry")
            .to_string();
        let raw = blobs.get(&digest).expect("the entry's blob");
        let next: serde_json::Value = serde_json::from_slice(raw).expect("json");
        if next.get("layers").is_some() {
            return next;
        }
        current = next;
    }
}

/// The bytes of one file of a layer target's output: it holds the blob and
/// its descriptor, and `artifact_bytes` would concatenate the two.
#[expect(
    clippy::panic,
    reason = "a test helper's failure is the test's failure"
)]
fn layer_blob(result: &heph::engine::EResult, path: &str) -> Vec<u8> {
    use std::io::Read as _;
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("walk artifacts") {
            let entry = entry.expect("artifact entry");
            if entry.path == std::path::Path::new(path)
                && let heph::hartifactcontent::WalkEntryKind::File { mut data, .. } = entry.kind
            {
                let mut out = Vec::new();
                data.read_to_end(&mut out).expect("read artifact");
                return out;
            }
        }
    }
    panic!(
        "no {path} in the layer's output: {:?}",
        htestkit::artifact_paths(result)
    )
}

fn config_of(bytes: &[u8]) -> serde_json::Value {
    let manifest = manifest_of(bytes);
    let digest = manifest["config"]["digest"]
        .as_str()
        .expect("config digest");
    serde_json::from_slice(layout_blobs(bytes).get(digest).expect("config blob")).expect("config")
}

const BUILD: &str = r#"
target(name = "bin", driver = "bash", run = "echo elf > $OUT; chmod +x $OUT", out = "server")
target(name = "conf", driver = "bash", run = "echo k=v > $OUT", out = "app.conf")
target(name = "app", driver = "oci.layer", srcs = [":bin"], prefix = "/usr/bin")
target(name = "etc", driver = "oci.layer", srcs = [":conf"], prefix = "/etc")
target(
    name = "img",
    driver = "oci.image",
    layers = [":app", ":etc"],
    platforms = ["linux/amd64"],
    entrypoint = ["/usr/bin/server"],
    env = {"PORT": "8080"},
)
"#;

/// `oci.image`'s own `entrypoint = [...]` is that driver's config, not the
/// engine's entrypoint attribute: the def is not an entrypoint, keeps its
/// cache, and the image builds as before, reproducibly.
#[tokio::test]
async fn oci_image_entrypoint_unaffected() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file("app", BUILD);
    let addr = heph::htaddr::parse_addr("//app:img")?;
    let def = std::sync::Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &addr)
        .await?;
    assert!(def.target_def.entrypoint.is_none(), "not an entrypoint");
    assert!(def.target_def.cache.enabled, "still cached");

    let first = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    let second = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    assert_eq!(first, second, "the same image both times");
    Ok(())
}

/// The whole path, with no docker anywhere: two layers assembled into an image
/// whose layout reads back with the config the BUILD file asked for.
#[tokio::test]
async fn test_an_image_is_assembled_from_layers_without_docker() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file("app", BUILD);

    let result = ws.run("//app:img").await?;
    let bytes = htestkit::artifact_bytes(&result);

    let members = layout_members(&bytes);
    assert!(
        members.contains(&"oci-layout".to_string()) && members.contains(&"index.json".to_string()),
        "an OCI layout needs both markers, got: {members:?}"
    );

    let manifest = manifest_of(&bytes);
    let layers = manifest["layers"].as_array().expect("layers");
    assert_eq!(layers.len(), 2, "one blob per oci.layer target");
    for layer in layers {
        assert_eq!(
            layer["mediaType"], "application/vnd.oci.image.layer.v1.tar+gzip",
            "layers are gzipped by default"
        );
    }

    let config = config_of(&bytes);
    assert_eq!(config["os"], "linux");
    assert_eq!(config["architecture"], "amd64");
    assert_eq!(
        config["config"]["Entrypoint"],
        serde_json::json!(["/usr/bin/server"])
    );
    assert_eq!(config["config"]["Env"], serde_json::json!(["PORT=8080"]));
    assert!(
        config.get("created").is_none(),
        "a wall clock in the config would re-digest the image on every build"
    );

    // Each diff_id is the digest of the *inflated* blob. A runtime checks
    // exactly this on unpack, so a compressed digest here is an image that
    // pushes and then fails to start.
    let diff_ids = config["rootfs"]["diff_ids"].as_array().expect("diff_ids");
    let blobs = layout_blobs(&bytes);
    let inflated_digests: Vec<serde_json::Value> = layers
        .iter()
        .map(|l| {
            use std::io::Read as _;
            let blob = blobs
                .get(l["digest"].as_str().expect("layer digest"))
                .expect("layer blob");
            let mut tar = Vec::new();
            flate2::read::GzDecoder::new(blob.as_slice())
                .read_to_end(&mut tar)
                .expect("the blob is gzip");
            serde_json::json!(format!(
                "sha256:{}",
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&tar))
            ))
        })
        .collect();
    assert_eq!(
        diff_ids.to_vec(),
        inflated_digests,
        "a diff_id is the uncompressed tar's digest"
    );
    Ok(())
}

/// `compress = False` files the tar as it is, under the uncompressed media
/// type, and its diff_id is then the blob's own digest.
#[tokio::test]
async fn test_an_uncompressed_layer_keeps_the_tar_media_type() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "conf", driver = "bash", run = "echo k=v > $OUT", out = "app.conf")
target(name = "etc", driver = "oci.layer", srcs = [":conf"], prefix = "/etc", compress = False)
target(name = "img", driver = "oci.image", layers = [":etc"], platforms = ["linux/amd64"])
"#,
    );
    let bytes = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    let manifest = manifest_of(&bytes);
    let layer = &manifest["layers"][0];
    assert_eq!(layer["mediaType"], "application/vnd.oci.image.layer.v1.tar");
    assert_eq!(
        config_of(&bytes)["rootfs"]["diff_ids"],
        serde_json::json!([layer["digest"]]),
        "uncompressed, the diff_id and the blob digest are one value"
    );
    let blob = layout_blobs(&bytes)
        .remove(layer["digest"].as_str().expect("digest"))
        .expect("layer blob");
    let mut ar = tar::Archive::new(blob.as_slice());
    let names: Vec<String> = ar
        .entries()?
        .map(|e| Ok(e?.path()?.to_string_lossy().into_owned()))
        .collect::<std::io::Result<_>>()?;
    assert_eq!(names, vec!["etc/app/app.conf"]);
    Ok(())
}

/// The reported bug: a target that is not an `oci.layer` was filed into the
/// image as a layer blob, as it was, under a tar media type. The build and the
/// push both succeeded; Cloud Run refused it at deploy with "Container import
/// failed". Through `layers` and through `layers_by_platform` (with a bare
/// string, which is one address), the image must fail, name the dep and say
/// what to wrap it in.
#[tokio::test]
async fn test_a_non_layer_dep_is_refused_by_name() {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "file", driver = "bash", run = "echo not a tar > $OUT", out = "hello")
target(name = "img_layers", driver = "oci.image", platforms = ["linux/amd64"], layers = [":file"])
target(
    name = "img_by_platform",
    driver = "oci.image",
    platforms = ["linux/amd64"],
    layers_by_platform = {"linux/amd64": ":file"},
)
"#,
    );
    for (addr, attr) in [
        ("//app:img_layers", "`layers`"),
        (
            "//app:img_by_platform",
            "`layers_by_platform[\"linux/amd64\"]`",
        ),
    ] {
        let err = format!(
            "{:#}",
            ws.run(addr)
                .await
                .err()
                .expect("a non-layer dep must fail the image")
        );
        assert!(
            err.contains(&format!(
                "{attr} entry //app:file is not an `oci.layer` target"
            )),
            "{addr}: names the attribute and the dep: {err}"
        );
        assert!(
            err.contains("it produced: hello"),
            "{addr}: says what it produced: {err}"
        );
        assert!(
            err.contains("driver = \"oci.layer\", srcs = [\"//app:file\"]"),
            "{addr}: shows the wrapper: {err}"
        );
    }
}

/// A layer's own `srcs` entry that the member of a group beside it also hands
/// down in its `transitive` is the layer's: a mistake in it is the layer's.
#[tokio::test]
async fn an_own_src_a_group_member_also_hands_down_is_the_layers() {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "file", driver = "bash", run = "echo hi > $OUT", out = "hello")
target(name = "lib", driver = "bash", run = "echo lib > $OUT", out = "lib",
       transitive = {"deps": [":file|tpyo"]})
target(name = "grp", driver = "group", deps = [":lib"])
target(name = "etc", driver = "oci.layer", srcs = [":grp", ":file|tpyo"], prefix = "/etc")
"#,
    );
    let Err(err) = ws.run("//app:etc").await else {
        panic!("`:file` declares no output group `tpyo`");
    };
    let err = format!("{err:#}");
    assert!(
        err.contains("//app:etc: input \"//app:file|tpyo\""),
        "blames the layer: {err}"
    );
}

/// A tar some other tool built, with its own mtimes and owners, written into
/// the workspace as `app/rootfs.tar`. Returns its bytes.
fn write_rootfs_tar(ws: &htestkit::Workspace) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut dir = tar::Header::new_ustar();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_size(0);
    dir.set_mode(0o755);
    dir.set_mtime(1_700_000_000);
    dir.set_cksum();
    b.append_data(&mut dir, "etc/", std::io::empty())
        .expect("dir");
    let mut file = tar::Header::new_ustar();
    file.set_size(4);
    file.set_mode(0o640);
    file.set_uid(1000);
    file.set_mtime(1_700_000_000);
    file.set_cksum();
    b.append_data(&mut file, "etc/motd", &b"hi!\n"[..])
        .expect("file");
    let bytes = b.into_inner().expect("finish the tar");
    std::fs::write(htestkit::root(ws).join("app/rootfs.tar"), &bytes).expect("write the tar");
    bytes
}

/// `oci.layer(tar = ...)` adopts a prebuilt tar as the layer: the image's
/// layer inflates to exactly the tar's bytes — names, modes, owners and times
/// as its producer wrote them — and its diff_id is their digest.
#[tokio::test]
async fn test_a_prebuilt_tar_is_adopted_as_the_layer() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "rootfs", driver = "oci.layer", tar = glob("rootfs.tar"))
target(name = "img", driver = "oci.image", layers = [":rootfs"], platforms = ["linux/amd64"])
"#,
    );
    let fixture = write_rootfs_tar(&ws);

    let bytes = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    let manifest = manifest_of(&bytes);
    let layer = &manifest["layers"][0];
    assert_eq!(
        layer["mediaType"], "application/vnd.oci.image.layer.v1.tar+gzip",
        "an adopted tar is gzipped by default"
    );
    let blob = layout_blobs(&bytes)
        .remove(layer["digest"].as_str().expect("digest"))
        .expect("layer blob");
    let mut inflated = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(blob.as_slice()),
        &mut inflated,
    )?;
    assert!(
        inflated == fixture,
        "the layer inflates to the tar, byte for byte ({} bytes, want {})",
        inflated.len(),
        fixture.len()
    );
    assert_eq!(
        config_of(&bytes)["rootfs"]["diff_ids"],
        serde_json::json!([format!(
            "sha256:{}",
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&fixture))
        )]),
        "the diff_id is the adopted tar's digest"
    );
    Ok(())
}

/// `tar =` with `compress = False` files the tar's own bytes as the blob,
/// under the uncompressed media type, and its diff_id is the blob's digest.
#[tokio::test]
async fn test_an_uncompressed_adopted_tar_is_the_blob() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "rootfs", driver = "oci.layer", tar = glob("rootfs.tar"), compress = False)
target(name = "img", driver = "oci.image", layers = [":rootfs"], platforms = ["linux/amd64"])
"#,
    );
    let fixture = write_rootfs_tar(&ws);

    let bytes = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    let manifest = manifest_of(&bytes);
    let layer = &manifest["layers"][0];
    assert_eq!(layer["mediaType"], "application/vnd.oci.image.layer.v1.tar");
    assert_eq!(
        config_of(&bytes)["rootfs"]["diff_ids"],
        serde_json::json!([layer["digest"]]),
        "uncompressed, the diff_id and the blob digest are one value"
    );
    let blob = layout_blobs(&bytes)
        .remove(layer["digest"].as_str().expect("digest"))
        .expect("layer blob");
    assert!(
        blob == fixture,
        "the blob is the tar, byte for byte ({} bytes, want {})",
        blob.len(),
        fixture.len()
    );
    Ok(())
}

/// A rootfs tar's absolute symlinks resolve against the image's root, so
/// adopting one succeeds and keeps the link as written.
#[tokio::test]
async fn test_an_adopted_tar_keeps_its_absolute_symlinks() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "rootfs", driver = "oci.layer", tar = glob("rootfs.tar"), compress = False)
target(name = "img", driver = "oci.image", layers = [":rootfs"], platforms = ["linux/amd64"])
"#,
    );
    let mut b = tar::Builder::new(Vec::new());
    let mut link = tar::Header::new_ustar();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    link.set_mode(0o777);
    b.append_link(&mut link, "usr/bin/awk", "/etc/alternatives/awk")?;
    let fixture = b.into_inner()?;
    std::fs::write(htestkit::root(&ws).join("app/rootfs.tar"), &fixture)?;

    let bytes = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    let manifest = manifest_of(&bytes);
    let blob = layout_blobs(&bytes)
        .remove(manifest["layers"][0]["digest"].as_str().expect("digest"))
        .expect("layer blob");
    assert!(blob == fixture, "the tar is adopted as it is");
    let mut ar = tar::Archive::new(blob.as_slice());
    let mut entries = ar.entries()?;
    let entry = entries.next().expect("one entry")?;
    assert_eq!(
        entry.link_name()?.as_deref(),
        Some(std::path::Path::new("/etc/alternatives/awk"))
    );
    Ok(())
}

/// A prebuilt tar listed straight in `layers` is refused like any other
/// non-layer, and the fix offered is to adopt it with `tar =`, not to wrap
/// its bytes as a file with `srcs`.
#[tokio::test]
async fn test_a_raw_tar_in_layers_is_refused_suggesting_tar() {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "img", driver = "oci.image", layers = [glob("rootfs.tar")], platforms = ["linux/amd64"])
"#,
    );
    write_rootfs_tar(&ws);
    let err = format!(
        "{:#}",
        ws.run("//app:img")
            .await
            .err()
            .expect("a raw tar must fail the image")
    );
    assert!(
        err.contains("is not an `oci.layer` target"),
        "the stable phrase: {err}"
    );
    assert!(
        err.contains("It is a tar; adopt it as the layer")
            && err.contains("driver = \"oci.layer\", tar = \""),
        "suggests `tar =`: {err}"
    );
    assert!(!err.contains("srcs = ["), "not the srcs wrap: {err}");
}

/// A `group` re-exporting one layer is that layer: the descriptor and the blob
/// travel through it together. A group of two layers is refused rather than
/// one of them picked, since `layers` order is the stacking order and a group
/// has none to offer.
#[tokio::test]
async fn test_a_group_of_one_layer_is_a_layer_and_of_two_is_refused() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "conf", driver = "bash", run = "echo k=v > $OUT", out = "app.conf")
target(name = "bin", driver = "bash", run = "echo elf > $OUT", out = "server")
target(name = "etc", driver = "oci.layer", srcs = [":conf"], prefix = "/etc")
target(name = "app", driver = "oci.layer", srcs = [":bin"], prefix = "/usr/bin")
target(name = "one", driver = "group", deps = [":etc"])
target(name = "two", driver = "group", deps = [":etc", ":app"])
target(name = "img_direct", driver = "oci.image", layers = [":etc"], platforms = ["linux/amd64"])
target(name = "img_one", driver = "oci.image", layers = [":one"], platforms = ["linux/amd64"])
target(name = "img_two", driver = "oci.image", layers = [":two"], platforms = ["linux/amd64"])
"#,
    );
    let direct = manifest_of(&htestkit::artifact_bytes(
        &*ws.run("//app:img_direct").await?,
    ));
    let via_group = manifest_of(&htestkit::artifact_bytes(&*ws.run("//app:img_one").await?));
    assert_eq!(
        via_group["layers"], direct["layers"],
        "a group of one layer is that layer"
    );

    let err = format!(
        "{:#}",
        ws.run("//app:img_two")
            .await
            .err()
            .expect("a group of two layers must be refused")
    );
    assert!(
        err.contains("`layers` entry //app:two produced 2 layers"),
        "names the entry and the count: {err}"
    );
    Ok(())
}

/// One image mixing a gzipped and an uncompressed layer: each keeps its own
/// media type, and the diff_ids follow the layers in order — the inflated
/// tar's digest for the gzipped one, the blob's own for the plain one.
#[tokio::test]
async fn test_one_image_mixes_compressed_and_plain_layers() -> anyhow::Result<()> {
    use std::io::Read as _;
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "conf", driver = "bash", run = "echo k=v > $OUT", out = "app.conf")
target(name = "bin", driver = "bash", run = "echo elf > $OUT", out = "server")
target(name = "gz", driver = "oci.layer", srcs = [":conf"], prefix = "/etc")
target(name = "plain", driver = "oci.layer", srcs = [":bin"], prefix = "/usr/bin", compress = False)
target(name = "img", driver = "oci.image", layers = [":gz", ":plain"], platforms = ["linux/amd64"])
"#,
    );
    let bytes = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    let manifest = manifest_of(&bytes);
    let layers = manifest["layers"].as_array().expect("layers");
    assert_eq!(
        layers
            .iter()
            .map(|l| l["mediaType"].clone())
            .collect::<Vec<_>>(),
        vec![
            serde_json::json!("application/vnd.oci.image.layer.v1.tar+gzip"),
            serde_json::json!("application/vnd.oci.image.layer.v1.tar"),
        ],
        "each layer keeps its own encoding, in order"
    );

    let blobs = layout_blobs(&bytes);
    let blob = |l: &serde_json::Value| {
        blobs
            .get(l["digest"].as_str().expect("digest"))
            .expect("layer blob")
            .clone()
    };
    let sha = |b: &[u8]| {
        format!(
            "sha256:{}",
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b))
        )
    };
    let mut inflated = Vec::new();
    flate2::read::GzDecoder::new(blob(&layers[0]).as_slice()).read_to_end(&mut inflated)?;
    assert_eq!(
        config_of(&bytes)["rootfs"]["diff_ids"],
        serde_json::json!([sha(&inflated), sha(&blob(&layers[1]))]),
        "diff_ids in layer order: the inflated tar's digest, then the plain blob's"
    );
    Ok(())
}

/// Same inputs, same bytes. This is the claim the rule is built on, and the one
/// that a wall clock, a map iteration order or a `read_dir` order would break —
/// none of which a single run can catch.
#[tokio::test]
async fn test_the_same_inputs_produce_the_same_image() -> anyhow::Result<()> {
    let first = {
        let ws = workspace();
        ws.write_build_file("app", BUILD);
        let r = ws.run("//app:img").await?;
        htestkit::artifact_bytes(&r)
    };
    // A second workspace: a different absolute path, a different sandbox, a
    // cold cache. Re-running in one workspace would prove almost nothing.
    let second = {
        let ws = workspace();
        ws.write_build_file("app", BUILD);
        let r = ws.run("//app:img").await?;
        htestkit::artifact_bytes(&r)
    };
    assert_eq!(
        first, second,
        "two workspaces, same declared inputs — the image must be byte-identical"
    );
    Ok(())
}

/// Two layers that trade contents make another image, although the image's own
/// declaration does not change and the set of its inputs' contents is the same:
/// the key holds which layer is at which position.
#[tokio::test]
async fn test_layers_trading_contents_rebuild_the_image() -> anyhow::Result<()> {
    let diff_ids = |bytes: &[u8]| config_of(bytes)["rootfs"]["diff_ids"].clone();
    let ws = workspace();
    ws.write_build_file("app", BUILD);
    let before = htestkit::artifact_bytes(&*ws.run("//app:img").await?);
    let traded = BUILD
        .replace(
            r#"srcs = [":bin"], prefix = "/usr/bin""#,
            r#"srcs = [":conf"], prefix = "@""#,
        )
        .replace(
            r#"srcs = [":conf"], prefix = "/etc""#,
            r#"srcs = [":bin"], prefix = "/usr/bin""#,
        )
        .replace(r#"prefix = "@""#, r#"prefix = "/etc""#);
    ws.write_build_file("app", &traded);
    // The next `heph run`: one engine reads a BUILD file once.
    let next = builder().build_beside(&ws)?;
    let after = htestkit::artifact_bytes(
        &*std::sync::Arc::clone(&next)
            .result_addr(
                next.new_state(),
                &heph::htaddr::parse_addr("//app:img")?,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await?,
    );

    let (before, after) = (diff_ids(&before), diff_ids(&after));
    assert_eq!(before.as_array().map(Vec::len), Some(2), "{before}");
    assert_ne!(before, after, "the old image was served");
    assert_eq!(
        serde_json::json!([before[1], before[0]]),
        after,
        "the same two layers, the other way round"
    );
    Ok(())
}

/// A config attribute changes the image even though it touches no input file.
///
/// Paired with the reproducibility test above, this is what pins the def hash
/// from both sides: identical attributes must give identical bytes, and a
/// changed attribute must give different ones. (That `env` reaches the *key* is
/// asserted directly in `plugin-oci`'s def-hash test; here the two workspaces
/// are independent, so a shared cache entry could not hide the difference.)
#[tokio::test]
async fn test_an_env_var_changes_the_image() -> anyhow::Result<()> {
    let image_with = |env: &str| {
        let build = BUILD.replace(r#""8080""#, &format!(r#""{env}""#));
        async move {
            let ws = workspace();
            ws.write_build_file("app", &build);
            let r = ws.run("//app:img").await?;
            anyhow::Ok(htestkit::artifact_bytes(&r))
        }
    };
    let before = image_with("8080").await?;
    let after = image_with("9090").await?;

    assert_eq!(
        config_of(&before)["config"]["Env"],
        serde_json::json!(["PORT=8080"])
    );
    assert_eq!(
        config_of(&after)["config"]["Env"],
        serde_json::json!(["PORT=9090"])
    );
    assert_ne!(before, after, "a changed attribute must change the image");
    Ok(())
}

/// An image built on another image: the base's layer sits underneath, and its
/// config is inherited rather than replaced.
///
/// Dropping a base's `PATH` is the easiest way to ship an image that starts and
/// then cannot find its own entrypoint, so the inheritance is asserted through
/// the real thing — a layout written by one target and read by the next — not
/// only against a hand-built config map.
#[tokio::test]
async fn test_an_image_inherits_its_base() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "libc", driver = "bash", run = "echo so > $OUT", out = "libc.so")
target(name = "base_layer", driver = "oci.layer", srcs = [":libc"], prefix = "/lib")
target(
    name = "base",
    driver = "oci.image",
    layers = [":base_layer"],
    platforms = ["linux/amd64"],
    layout = True,
    env = {"PATH": "/usr/bin", "LANG": "C"},
    cmd = ["--base-arg"],
)

target(name = "bin", driver = "bash", run = "echo elf > $OUT; chmod +x $OUT", out = "server")
target(name = "app", driver = "oci.layer", srcs = [":bin"], prefix = "/usr/bin")
target(
    name = "img",
    driver = "oci.image",
    base = ":base",
    layers = [":app"],
    platforms = ["linux/amd64"],
    entrypoint = ["/usr/bin/server"],
    env = {"PORT": "8080"},
)
"#,
    );

    let r = ws.run("//app:img").await?;
    let bytes = htestkit::artifact_bytes(&r);

    let manifest = manifest_of(&bytes);
    let layers = manifest["layers"].as_array().expect("layers");
    assert_eq!(layers.len(), 2, "the base's layer plus this image's own");

    let config = config_of(&bytes);
    assert_eq!(
        config["config"]["Env"],
        serde_json::json!(["LANG=C", "PATH=/usr/bin", "PORT=8080"]),
        "the base's variables must survive alongside this image's"
    );
    assert_eq!(
        config["config"]["Entrypoint"],
        serde_json::json!(["/usr/bin/server"])
    );
    assert!(
        config["config"].get("Cmd").is_none(),
        "setting entrypoint must clear the base's Cmd: those arguments were \
         meant for a different program, got {config}"
    );
    assert_eq!(
        config["rootfs"]["diff_ids"]
            .as_array()
            .expect("diff_ids")
            .len(),
        2,
        "diff_ids must cover the base's layers as well as this image's"
    );
    Ok(())
}

/// Two platforms sharing a layer store one blob, not two. buildx cannot do this
/// at all — it builds each platform separately — so it is worth freezing.
#[tokio::test]
async fn test_platforms_share_one_blob_for_a_shared_layer() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "conf", driver = "bash", run = "echo k=v > $OUT", out = "app.conf")
target(name = "etc", driver = "oci.layer", srcs = [":conf"], prefix = "/etc")
target(
    name = "img",
    driver = "oci.image",
    layers = [":etc"],
    platforms = ["linux/amd64", "linux/arm64"],
)
"#,
    );

    let r = ws.run("//app:img").await?;
    let bytes = htestkit::artifact_bytes(&r);
    let blobs = layout_blobs(&bytes);
    // Both instances name the same layer digest, so the layer appears once.
    let layer_blobs: Vec<&String> = blobs
        .iter()
        .filter(|(_, v)| v.starts_with(&[0x1f, 0x8b]))
        .map(|(k, _)| k)
        .collect();
    assert!(
        !layer_blobs.is_empty(),
        "the layer blob must be in the layout"
    );

    let mut ar = tar::Archive::new(std::io::Cursor::new(bytes.clone()));
    let names: Vec<String> = ar
        .entries()
        .expect("entries")
        .map(|e| {
            e.expect("entry")
                .path()
                .expect("path")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(
        names.len(),
        sorted.len(),
        "a layout must not carry the same blob twice: {names:?}"
    );
    Ok(())
}

/// `format = "docker"` writes the hybrid shape a daemon's `docker load` takes:
/// the OCI layout plus a `manifest.json` naming the config and layers by their
/// blob paths.
///
/// Not gated on docker, deliberately — the archive's *shape* is what this
/// driver owns, and gating it would leave the docker-format path covered only
/// by a suite that skips on most machines.
#[tokio::test]
async fn test_the_docker_format_archive_has_a_manifest_json() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "conf", driver = "bash", run = "echo k=v > $OUT", out = "app.conf")
target(name = "etc", driver = "oci.layer", srcs = [":conf"], prefix = "/etc")
target(
    name = "img",
    driver = "oci.image",
    layers = [":etc"],
    platforms = ["linux/amd64"],
    format = "docker",
)
"#,
    );

    let r = ws.run("//app:img").await?;
    let bytes = htestkit::artifact_bytes(&r);
    let members = layout_members(&bytes);
    assert!(
        members.contains(&"manifest.json".to_string()),
        "a docker-format archive needs manifest.json, got: {members:?}"
    );

    use std::io::Read as _;
    let mut ar = tar::Archive::new(std::io::Cursor::new(bytes.clone()));
    let mut manifest = None;
    for entry in ar.entries().expect("entries") {
        let mut entry = entry.expect("entry");
        if entry.path().expect("path").to_string_lossy() == "manifest.json" {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).expect("read");
            manifest = Some(serde_json::from_slice::<serde_json::Value>(&buf).expect("json"));
        }
    }
    let manifest = manifest.expect("manifest.json");
    let layers = manifest[0]["Layers"].as_array().expect("Layers");
    assert_eq!(layers.len(), 1);
    let layer_path = layers[0].as_str().expect("layer path");
    assert!(
        members.contains(&layer_path.to_string()),
        "manifest.json names {layer_path}, which must be in the archive: {members:?}"
    );
    assert!(
        members.contains(&manifest[0]["Config"].as_str().expect("Config").to_string()),
        "manifest.json's Config must be in the archive too"
    );
    Ok(())
}

/// A layer whose `strip` matched nothing is the failure this rule is most
/// likely to produce and least likely to be noticed: the image builds, pushes
/// and starts, and dies when something execs the binary that is not there. It
/// has to fail the build, naming what the sources did produce.
#[tokio::test]
async fn test_an_empty_layer_fails_and_names_what_was_produced() {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "bin", driver = "bash", run = "echo elf > $OUT", out = "server")
target(
    name = "app",
    driver = "oci.layer",
    srcs = [":bin"],
    prefix = "/usr/bin",
    strip = "nowhere",
)
"#,
    );
    let err = format!(
        "{:#}",
        ws.run("//app:app")
            .await
            .err()
            .expect("empty layer must fail")
    );
    assert!(err.contains("empty"), "got: {err}");
    assert!(
        err.contains("app/server"),
        "the error must name what the srcs produced: {err}"
    );
}

/// `platforms` has no default on purpose: it is a label written into the config
/// and nothing checks it against the layers, so a host-derived default would
/// ship an amd64 binary in an arm64 image on one machine and not the other.
#[tokio::test]
async fn test_platforms_is_required() {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "conf", driver = "bash", run = "echo x > $OUT", out = "app.conf")
target(name = "etc", driver = "oci.layer", srcs = [":conf"], prefix = "/etc")
target(name = "img", driver = "oci.image", layers = [":etc"])
"#,
    );
    let err = format!(
        "{:#}",
        ws.run("//app:img")
            .await
            .err()
            .expect("missing platforms must fail")
    );
    assert!(err.contains("`platforms` is required"), "got: {err}");
}

/// The digest group is a real output a downstream target can read without
/// unpacking the archive — parity with `docker_build`, whose consumers rely on
/// it.
#[tokio::test]
async fn test_the_digest_group_is_consumable() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"{BUILD}
target(
    name = "show",
    driver = "bash",
    run = "cat $SRC_DIGEST > $OUT",
    out = "out.txt",
    deps = {{"digest": ["//app:img|digest"]}},
)
"#
        ),
    );
    let r = ws.run("//app:show").await?;
    let digest = htestkit::artifact_string(&r);
    assert!(
        digest.trim().starts_with("sha256:") && digest.trim().len() == 71,
        "the digest group must carry a sha256 digest, got: {digest:?}"
    );

    // …and it is the manifest the layout actually filed.
    let r = ws.run("//app:img").await?;
    let bytes = htestkit::artifact_bytes(&r);
    let manifest_bytes = serde_json::to_vec(&manifest_of(&bytes)).expect("re-encode");
    assert!(
        layout_blobs(&bytes)
            .get(digest.trim())
            .is_some_and(|b| b.len() == manifest_bytes.len()),
        "the reported digest must name a manifest in the layout"
    );
    Ok(())
}

/// The image digest, frozen as a constant.
///
/// CI runs this suite natively on `x86_64-unknown-linux-gnu`,
/// `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin`, so one shared
/// constant turns those three jobs into the cross-platform reproducibility
/// guarantee the rule's docs claim. Two runs on one machine cannot prove that:
/// they share a filesystem, a umask and an architecture, which is exactly where
/// the interesting divergences live.
///
/// If this changes, the emitted bytes changed. That is either a bug or a
/// deliberate format change — and a deliberate one needs `OCI_IMAGE_FORMAT_VERSION`
/// (or `OCI_LAYER_FORMAT_VERSION`) bumped in the same commit, or every cached
/// image in every workspace keeps its old key with new meaning.
#[tokio::test]
async fn test_the_image_digest_is_the_same_on_every_supported_target() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file("app", BUILD);
    let r = ws.run("//app:img").await?;
    let manifest = manifest_of(&htestkit::artifact_bytes(&r));
    let raw = serde_json::to_vec(&manifest).expect("re-encode");
    let digest = format!(
        "sha256:{}",
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&raw))
    );
    assert_eq!(
        digest, "sha256:f787941bf061e31b7b8caf02fbb4027e3412170adde99b7815d1d310b280f8d7",
        "the image manifest's bytes changed. If that was deliberate, bump \
         OCI_IMAGE_FORMAT_VERSION (or OCI_LAYER_FORMAT_VERSION) in the same commit — \
         otherwise every cached image keeps its old key with new meaning. If it was not \
         deliberate, something host-dependent reached the bytes."
    );
    Ok(())
}

/// `oci.index` groups images built *separately* into one multi-platform image.
///
/// This is the shape `docker_build` cannot express on its own: one buildx
/// invocation means one Dockerfile for every platform, so platforms needing
/// genuinely different recipes have nowhere to put the difference. Here each
/// platform is its own target with its own layers, and the index makes them one
/// image from the repo's point of view.
///
/// Built out of `oci.image` rather than `docker_build` so it needs no daemon —
/// the grouping is the same either way, and the driver takes any layout.
#[tokio::test]
async fn test_an_index_groups_separately_built_images() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "bin_amd64", driver = "bash", run = "echo amd > $OUT", out = "server-amd64")
target(name = "bin_arm64", driver = "bash", run = "echo arm > $OUT", out = "server-arm64")
target(name = "l_amd64", driver = "oci.layer", srcs = [":bin_amd64"], prefix = "/usr/bin")
target(name = "l_arm64", driver = "oci.layer", srcs = [":bin_arm64"], prefix = "/usr/bin")

# Deliberately different per platform: different layers, different entrypoint,
# different env. One `docker_build` could not produce both.
target(
    name = "amd64",
    driver = "oci.image",
    layers = [":l_amd64"],
    platforms = ["linux/amd64"],
    entrypoint = ["/usr/bin/server-amd64"],
    env = {"ARCH": "amd64"},
)
target(
    name = "arm64",
    driver = "oci.image",
    layers = [":l_arm64"],
    platforms = ["linux/arm64"],
    entrypoint = ["/usr/bin/server-arm64"],
)

target(name = "img", driver = "oci.index", images = [":amd64", ":arm64"])
"#,
    );

    let r = ws.run("//app:img").await?;
    let bytes = htestkit::artifact_bytes(&r);

    // The entry point is a manifest *list* naming both platforms — not the
    // single manifest each input held.
    let blobs = layout_blobs(&bytes);
    let mut ar = tar::Archive::new(std::io::Cursor::new(bytes.clone()));
    let mut index = None;
    for entry in ar.entries().expect("entries") {
        use std::io::Read as _;
        let mut entry = entry.expect("entry");
        if entry.path().expect("path").to_string_lossy() == "index.json" {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).expect("read");
            index = Some(serde_json::from_slice::<serde_json::Value>(&buf).expect("index"));
        }
    }
    // `write_layout_*` wraps a multi-image set in a nested, ref.name-annotated
    // index so buildx can resolve it; the list is one hop in.
    let outer = index.expect("index.json");
    let inner_digest = outer["manifests"][0]["digest"]
        .as_str()
        .expect("entry digest");
    let list: serde_json::Value =
        serde_json::from_slice(blobs.get(inner_digest).expect("list blob")).expect("list");
    let manifests = list["manifests"].as_array().expect("manifests");
    assert_eq!(manifests.len(), 2, "one entry per grouped image");

    let mut seen: Vec<String> = manifests
        .iter()
        .map(|m| {
            format!(
                "{}/{}",
                m["platform"]["os"].as_str().unwrap_or("?"),
                m["platform"]["architecture"].as_str().unwrap_or("?")
            )
        })
        .collect();
    seen.sort();
    assert_eq!(seen, vec!["linux/amd64", "linux/arm64"]);

    // Each entry still points at the image its own target built, config and all
    // — nothing was rebuilt or merged.
    for m in manifests {
        let manifest: serde_json::Value = serde_json::from_slice(
            blobs
                .get(m["digest"].as_str().expect("digest"))
                .expect("blob"),
        )
        .expect("manifest");
        let config: serde_json::Value = serde_json::from_slice(
            blobs
                .get(
                    manifest["config"]["digest"]
                        .as_str()
                        .expect("config digest"),
                )
                .expect("config blob"),
        )
        .expect("config");
        let arch = config["architecture"].as_str().expect("arch");
        assert_eq!(
            config["config"]["Entrypoint"],
            serde_json::json!([format!("/usr/bin/server-{arch}")]),
            "each platform keeps the entrypoint its own target set"
        );
    }
    Ok(())
}

/// Two images claiming one platform would silently shadow each other, and which
/// one shipped would depend on the order `images` happens to be written in.
#[tokio::test]
async fn test_two_images_for_one_platform_is_an_error() {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "a", driver = "bash", run = "echo a > $OUT", out = "a.txt")
target(name = "b", driver = "bash", run = "echo b > $OUT", out = "b.txt")
target(name = "la", driver = "oci.layer", srcs = [":a"], prefix = "/etc")
target(name = "lb", driver = "oci.layer", srcs = [":b"], prefix = "/etc")
target(name = "ia", driver = "oci.image", layers = [":la"], platforms = ["linux/amd64"])
target(name = "ib", driver = "oci.image", layers = [":lb"], platforms = ["linux/amd64"])
target(name = "img", driver = "oci.index", images = [":ia", ":ib"])
"#,
    );
    let err = format!(
        "{:#}",
        ws.run("//app:img")
            .await
            .err()
            .expect("duplicate platforms must fail")
    );
    assert!(err.contains("linux/amd64"), "must name the platform: {err}");
    assert!(
        err.contains("//app:ia") && err.contains("//app:ib"),
        "must name both images: {err}"
    );
}

/// The grouped image is consumable downstream exactly like any other: the
/// digest group is there, and the layout reads back as a multi-platform image.
#[tokio::test]
async fn test_a_grouped_image_reads_back_as_one_image() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "a", driver = "bash", run = "echo a > $OUT", out = "a.txt")
target(name = "la", driver = "oci.layer", srcs = [":a"], prefix = "/etc")
target(name = "ia", driver = "oci.image", layers = [":la"], platforms = ["linux/amd64"])
target(name = "ib", driver = "oci.image", layers = [":la"], platforms = ["linux/arm64"])
target(name = "img", driver = "oci.index", images = [":ia", ":ib"], layout = True)
target(
    name = "show",
    driver = "bash",
    run = "cat $SRC_DIGEST > $OUT",
    out = "out.txt",
    deps = {"digest": ["//app:img|digest"]},
)
"#,
    );
    let r = ws.run("//app:show").await?;
    let digest = htestkit::artifact_string(&r);
    assert!(
        digest.trim().starts_with("sha256:") && digest.trim().len() == 71,
        "the digest group must carry the manifest list digest, got: {digest:?}"
    );

    // Both platforms share one layer, so the blob is stored once.
    let r = ws.run("//app:img").await?;
    let paths = htestkit::artifact_paths(&r);
    let layer_blobs: Vec<_> = paths
        .iter()
        .filter(|p| p.to_string_lossy().contains("blobs/sha256/"))
        .collect();
    let unique: std::collections::BTreeSet<_> = layer_blobs.iter().collect();
    assert_eq!(
        layer_blobs.len(),
        unique.len(),
        "a layout must not carry the same blob twice: {layer_blobs:?}"
    );
    Ok(())
}

/// A `glob()` dep produces one artifact per matched file. Every one of them
/// must land in the layer at its own path, once — whether `srcs` is the bare
/// glob or a list holding it.
#[tokio::test]
async fn test_a_glob_src_puts_each_file_at_its_own_path() -> anyhow::Result<()> {
    for srcs in [r#"glob("*.js")"#, r#"[glob("*.js")]"#] {
        let ws = workspace();
        ws.write_file("app/a.js", "a");
        ws.write_file("app/b.js", "bb");
        ws.write_file("app/c.js", "ccc");
        ws.write_file("app/skip.txt", "no");
        ws.write_build_file(
            "app",
            &format!(
                r#"
target(
    name = "layer",
    driver = "oci.layer",
    srcs = {srcs},
    strip = "app",
    prefix = "/transactions",
)
"#
            ),
        );
        let r = ws.run("//app:layer").await?;
        let blob = layer_blob(&r, "app/layer.tar.gz");
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(blob.as_slice()));
        let mut got = Vec::new();
        for e in ar.entries()? {
            let mut e = e?;
            let path = e.path()?.to_string_lossy().into_owned();
            let mut body = String::new();
            std::io::Read::read_to_string(&mut e, &mut body)?;
            got.push((path, body));
        }
        assert_eq!(
            got,
            vec![
                ("transactions/a.js".to_string(), "a".to_string()),
                ("transactions/b.js".to_string(), "bb".to_string()),
                ("transactions/c.js".to_string(), "ccc".to_string()),
            ],
            "srcs = {srcs}"
        );
    }
    Ok(())
}
