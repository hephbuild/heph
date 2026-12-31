//! [`GuardSlot::hold`], branch by branch: a request resolved a revision, let go
//! of its read, and comes back after someone else changed the revision.
//!
//! The change is made between the two, so nothing here races. Blobs are over
//! the memory tier's per-entry limit unless the test is about that tier.

use super::*;
use crate::engine::cache_codec::Generation;
use crate::engine::cache_test_support::{addr, test_engine};
use crate::engine::local_cache::{
    MANIFEST_CURRENT, MANIFEST_V3_VERSION, ManifestArtifactContentType, ManifestArtifactEncoding,
};

const HASHIN: &str = "h";

/// One artifact of a revision: its type, group, blob name and hashout.
struct Art<'a> {
    r#type: ManifestArtifactType,
    group: &'a str,
    name: &'a str,
    hashout: &'a str,
}

fn out<'a>(group: &'a str, name: &'a str, hashout: &'a str) -> Art<'a> {
    Art {
        r#type: ManifestArtifactType::Output,
        group,
        name,
        hashout,
    }
}

/// 64 KiB of `fill`: too large for the memory tier.
fn big(fill: u8) -> Vec<u8> {
    vec![fill; 64 * 1024]
}

fn store(engine: &Engine, name: &str, bytes: &[u8]) {
    let mut w = engine
        .local_cache
        .writer(&addr("t"), HASHIN, name)
        .expect("open writer");
    std::io::Write::write_all(&mut w, bytes).expect("write");
    w.commit().expect("commit");
    assert!(
        engine
            .local_cache
            .exists(&addr("t"), HASHIN, name)
            .expect("the write lands")
    );
}

fn delete(engine: &Engine, name: &str) {
    engine
        .local_cache
        .delete(&addr("t"), HASHIN, name)
        .expect("delete");
}

/// Replace the revision's manifest with one naming `arts`, as a build does
/// after storing its blobs.
fn publish(engine: &Engine, arts: &[Art<'_>]) {
    let manifest = Manifest {
        version: MANIFEST_V3_VERSION.to_string(),
        target: addr("t").format(),
        created_at_nanos: 0,
        hashin: HASHIN.to_string(),
        host_paths: Vec::new(),
        artifacts: arts
            .iter()
            .map(|a| crate::engine::local_cache::ManifestArtifact {
                hashout: a.hashout.to_string(),
                group: a.group.to_string(),
                name: a.name.to_string(),
                size: 64 * 1024,
                r#type: a.r#type.clone(),
                content_type: ManifestArtifactContentType::Tar,
                encoding: ManifestArtifactEncoding::None,
            })
            .collect(),
    };
    store(
        engine,
        MANIFEST_CURRENT,
        &borsh::to_vec(&manifest).expect("encode"),
    );
}

/// The slot of a request that resolved the revision as it is now and has let go
/// of its read since.
async fn lapsed(engine: &Engine, rs: &Arc<RequestState>) -> Arc<GuardSlot> {
    let resolved = engine
        .read_resolved_manifest_blocking(&addr("t"), HASHIN)
        .await
        .expect("read manifest")
        .expect("a manifest");
    let read = engine
        .result_lock()
        .read(&addr("t"), HASHIN, rs.ctoken())
        .await
        .expect("read lock");
    let (slot, read) = GuardSlot::new(&addr("t"), HASHIN, Arc::new(resolved), read);
    drop(read);
    slot
}

/// The bytes the request's artifact named `name` reads under `held`.
fn bytes(slot: &GuardSlot, held: &Held, name: &str) -> Vec<u8> {
    let artifact = slot
        .resolved
        .artifacts
        .iter()
        .find(|a| a.name == name)
        .expect("an artifact the request resolved");
    let content: Arc<dyn Content> = Arc::new(CacheArtifact::from_manifest(
        &held.addr,
        &held.hashin,
        artifact,
        Arc::clone(&held.cache),
    ));
    let mut buf = Vec::new();
    std::io::Read::read_to_end(
        &mut held.current(&content).reader().expect("open"),
        &mut buf,
    )
    .expect("read");
    buf
}

async fn assert_changed(slot: &GuardSlot, engine: &Engine, rs: &Arc<RequestState>) {
    let err = slot.hold(engine, rs).await.err().expect("refused");
    assert!(revision_changed(&err).is_some(), "{err:#}");
}

/// A remote hit's blobs are pulled when read, so an unchanged manifest is
/// enough.
#[tokio::test]
async fn an_unchanged_manifest_is_served_even_with_its_blobs_absent() {
    let (engine, _dir) = test_engine();
    let rs = engine.new_state();
    let name = Generation::fresh().name("out_a");
    publish(&engine, &[out("a", &name, "ha")]);
    let slot = lapsed(&engine, &rs).await;

    let held = slot.hold(&engine, &rs).await.expect("served");
    assert!(!held.adopted);

    // A read someone still holds is shared, whatever the manifest says now.
    publish(
        &engine,
        &[out("a", &Generation::fresh().name("out_a"), "x")],
    );
    let again = slot.hold(&engine, &rs).await.expect("shared");
    assert!(Arc::ptr_eq(&held.read, &again.read));
}

/// While every resolved blob is still stored, the request reads the bytes it
/// resolved, whether the manifest was replaced or is gone.
#[tokio::test]
async fn remaining_blobs_are_served_whatever_became_of_the_manifest() {
    let (engine, _dir) = test_engine();
    let rs = engine.new_state();
    let (old, new) = (Generation::fresh(), Generation::fresh());
    let (old, new) = (old.name("out_a"), new.name("out_a"));
    store(&engine, &old, &big(1));
    publish(&engine, &[out("a", &old, "h1")]);
    let slot = lapsed(&engine, &rs).await;

    store(&engine, &new, &big(2));
    publish(&engine, &[out("a", &new, "h2")]);
    let held = slot.hold(&engine, &rs).await.expect("replaced");
    assert!(!held.adopted);
    assert_eq!(bytes(&slot, &held, &old), big(1));
    drop(held);

    delete(&engine, MANIFEST_CURRENT);
    let held = slot.hold(&engine, &rs).await.expect("gone");
    assert_eq!(bytes(&slot, &held, &old), big(1));
    drop(held);

    delete(&engine, &old);
    assert_changed(&slot, &engine, &rs).await;
}

/// The check that every blob is still stored skips the log, which is normally
/// absent after a remote hit.
#[tokio::test]
async fn an_absent_log_does_not_cost_the_revision() {
    let (engine, _dir) = test_engine();
    let rs = engine.new_state();
    let generation = Generation::fresh();
    let (name, log) = (generation.name("out_a"), generation.name("log_log"));
    store(&engine, &name, &big(1));
    publish(
        &engine,
        &[
            out("a", &name, "h1"),
            Art {
                r#type: ManifestArtifactType::Log,
                ..out("", &log, "hl")
            },
        ],
    );
    let slot = lapsed(&engine, &rs).await;
    delete(&engine, MANIFEST_CURRENT);

    let held = slot.hold(&engine, &rs).await.expect("served");
    assert_eq!(bytes(&slot, &held, &name), big(1));
}

/// When the resolved blobs are gone, a later write of the same outputs is read
/// instead. Here two outputs have one hashout: each reads its content from the
/// new write, and the next recheck starts from that write.
#[tokio::test]
async fn another_write_of_the_same_outputs_stands_in() {
    let (engine, _dir) = test_engine();
    let rs = engine.new_state();
    let (one, two) = (Generation::fresh(), Generation::fresh());
    let old = [one.name("out_a"), one.name("out_b"), one.name("out_c")];
    let new = [two.name("out_a"), two.name("out_b"), two.name("out_c")];
    let publish_all = |names: &[String; 3]| {
        let [a, b, c] = names;
        for (name, fill) in [(a, 1), (b, 1), (c, 3)] {
            store(&engine, name, &big(fill));
        }
        publish(
            &engine,
            &[
                out("a", a, "same"),
                out("b", b, "same"),
                out("c", c, "other"),
            ],
        );
    };
    publish_all(&old);
    let slot = lapsed(&engine, &rs).await;
    publish_all(&new);
    for name in &old {
        delete(&engine, name);
    }

    let [a, b, c] = &old;
    for manifest_gone in [false, true] {
        if manifest_gone {
            delete(&engine, MANIFEST_CURRENT);
        }
        let held = slot.hold(&engine, &rs).await.expect("adopted");
        assert!(held.adopted);
        assert_eq!(bytes(&slot, &held, a), big(1));
        assert_eq!(bytes(&slot, &held, b), big(1));
        assert_eq!(bytes(&slot, &held, c), big(3));
    }
}

/// The same hashouts under swapped groups are other outputs, so the new write
/// is not read instead.
#[tokio::test]
async fn swapped_groups_are_a_changed_revision() {
    let (engine, _dir) = test_engine();
    let rs = engine.new_state();
    let (one, two) = (Generation::fresh(), Generation::fresh());
    publish(
        &engine,
        &[
            out("a", &one.name("out_a"), "h1"),
            out("b", &one.name("out_b"), "h2"),
        ],
    );
    let slot = lapsed(&engine, &rs).await;
    publish(
        &engine,
        &[
            out("a", &two.name("out_a"), "h2"),
            out("b", &two.name("out_b"), "h1"),
        ],
    );
    assert_changed(&slot, &engine, &rs).await;
}

/// An older heph writes `v3.<entry>` in place, so the name being there says
/// nothing: other outputs under it are an error, never the new bytes.
#[tokio::test]
async fn a_legacy_name_overwritten_in_place_is_a_changed_revision() {
    let (engine, _dir) = test_engine();
    let rs = engine.new_state();
    store(&engine, "v3.out_a", &big(1));
    publish(&engine, &[out("a", "v3.out_a", "h1")]);
    let slot = lapsed(&engine, &rs).await;

    store(&engine, "v3.out_a", &big(2));
    publish(&engine, &[out("a", "v3.out_a", "h2")]);
    assert_changed(&slot, &engine, &rs).await;

    delete(&engine, MANIFEST_CURRENT);
    assert_changed(&slot, &engine, &rs).await;
}

/// A blob another process deleted can still be resident in this one's memory
/// tier, which may evict it before it is read: it does not count as there.
#[tokio::test]
async fn a_blob_only_in_memory_is_gone() {
    let (engine, dir) = test_engine();
    let other = Engine::new(crate::engine::Config {
        parallelism: None,
        ..crate::engine::Config::for_tests(dir.path())
    })
    .expect("another engine on the same home");
    let rs = engine.new_state();
    let name = Generation::fresh().name("out_a");
    store(&engine, &name, b"small");
    publish(&engine, &[out("a", &name, "h1")]);
    let slot = lapsed(&engine, &rs).await;
    let cache = &engine.local_cache;
    drop(cache.reader(&addr("t"), HASHIN, &name).expect("resident"));

    delete(&other, &name);
    delete(&other, MANIFEST_CURRENT);
    assert!(
        cache.exists(&addr("t"), HASHIN, &name).expect("exists"),
        "precondition: this engine's memory tier still answers for the blob"
    );
    assert_changed(&slot, &engine, &rs).await;
}
