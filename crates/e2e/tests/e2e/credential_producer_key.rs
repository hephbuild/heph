//! A credential whose source is a producer target has a store key that holds:
//! - the producer's definition hash;
//! - what its hashed inputs hold, and where each is read;
//! - which target of its closure uses which credential.
//!
//! So each of these fetches again: an edit of the producer's definition, a
//! change to a file it reads, and two deps that trade names. The files of an
//! `exec` source are not in its key (`docs/CREDENTIALS.md`).
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, run_drain};
use heph::engine::Engine;
use heph::engine::credential::{Acquired, Chain};
use heph::htaddr::parse_addr;
use std::sync::Arc;
use std::time::Duration;

const CRED: &str = "//auth:c";
const USE: &str = "//app:use";

/// `//auth:fetch` mints `<role>:<contents of role.txt>`; `//auth:c` keeps it
/// for an hour, so a second process gets it from the store.
fn auth_build(role: &str) -> String {
    format!(
        r#"
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}}, cache = False,
       deps = [file("role.txt")],
       run = "printf '{{\"token\":\"%s:%s\"}}' {role} \"$(cat role.txt)\" > cred.json")
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "1h",
       present = {{"env": {{"T": "${{token}}"}}}})
"#
    )
}

/// A fresh process's acquisition of [`CRED`], then what [`USE`] was presented.
async fn acquire_and_use(engine: &Arc<Engine>) -> anyhow::Result<(Acquired, String)> {
    let got = tokio::time::timeout(
        Duration::from_secs(60),
        engine.acquire_credential(&engine.new_state(), &parse_addr(CRED)?, &Chain::root()),
    )
    .await??;
    let used = tokio::time::timeout(Duration::from_secs(60), run_drain(engine, USE)).await?;
    Ok((got, used))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn editing_the_producer_definition_refetches_and_a_file_it_reads_does_not()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("auth/role.txt", "one");
    ws.write_build_file("auth", &auth_build("reader"));
    ws.write_build_file(
        "app",
        r#"target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], run = "printf '%s' \"$T\" > o.txt")"#,
    );

    let (first, used) = acquire_and_use(&ws.engine).await?;
    assert!(!first.from_disk, "the first acquisition runs the producer");
    assert_eq!(first.material.fields["token"], "reader:one");
    assert_eq!(used, "reader:one");

    // The producer's definition changes: another role. A new process must run
    // it again rather than serve the stored `reader` material.
    ws.write_build_file("auth", &auth_build("admin"));
    let (second, used) = acquire_and_use(&ws.reopen()?).await?;
    assert!(
        !second.from_disk,
        "an edited producer definition must not be served the old entry"
    );
    assert_ne!(second.key, first.key, "the definition is in the store key");
    assert_eq!(second.material.fields["token"], "admin:one");
    assert_eq!(used, "admin:one");

    // A file that the producer reads changes, but its definition does not.
    // What its hashed inputs hold is in the key too
    // (`producer-inputs:<digest>`), so the producer runs again. The old file's
    // material is not served.
    ws.write_file("auth/role.txt", "two");
    let (third, used) = acquire_and_use(&ws.reopen()?).await?;
    assert!(!third.from_disk, "a file the producer reads is keyed");
    assert_ne!(third.key, second.key);
    assert_eq!(third.material.fields["token"], "admin:two");
    assert_eq!(used, "admin:two");
    Ok(())
}

/// `//auth:c` over a producer that mints `$SRC_ROLE`'s content, then
/// `$SRC_FALLBACK`'s, with `deps` as given. `:x` and `:y` are cacheable and
/// hold their names.
fn roles_build(deps: &str, more: &str) -> String {
    format!(
        r#"
target(name = "x", driver = "bash", out = "x.txt", run = "printf x > $OUT")
target(name = "y", driver = "bash", out = "y.txt", run = "printf y > $OUT")
{more}
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}}, cache = False,
       deps = {deps},
       run = "printf '{{\"token\":\"%s\"}}' \"$(cat $SRC_ROLE $SRC_FALLBACK)\" > cred.json")
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "1h",
       present = {{"env": {{"T": "${{token}}"}}}})
"#
    )
}

/// Acquires [`CRED`] in a fresh process for `before`, for `before` again, then
/// for `after`. The unchanged definition must be served from the store. `after`
/// must be minted, since it is another arrangement of the same inputs.
async fn assert_mints_again(before: &str, after: &str, want: [&str; 2]) -> anyhow::Result<()> {
    let ws = Workspace::new();
    let acquire = async |build: &str| {
        ws.write_build_file("auth", build);
        let engine = ws.reopen()?;
        let got = tokio::time::timeout(
            Duration::from_secs(60),
            engine.acquire_credential(&engine.new_state(), &parse_addr(CRED)?, &Chain::root()),
        )
        .await??;
        anyhow::Ok(got)
    };
    let first = acquire(before).await?;
    assert!(!first.from_disk, "the first acquisition runs the producer");
    let again = acquire(before).await?;
    assert!(
        again.from_disk,
        "an unchanged producer is served from the store"
    );
    assert_eq!(again.key, first.key);
    let moved = acquire(after).await?;
    assert_eq!(
        [&first, &moved].map(|got| got.material.fields.get("token").map(String::as_str)),
        want.map(Some),
        "the credential of the arrangement declared now"
    );
    assert!(!moved.from_disk, "minted, not served");
    assert_ne!(moved.key, first.key);
    Ok(())
}

/// The def hash holds the names of the dep groups, and the inputs hold the
/// same bytes at the same addresses. Only which one is read where differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deps_trading_names_mint_again() -> anyhow::Result<()> {
    assert_mints_again(
        &roles_build(r#"{"role": [":x"], "fallback": [":y"]}"#, ""),
        &roles_build(r#"{"role": [":y"], "fallback": [":x"]}"#, ""),
        ["xy", "yx"],
    )
    .await
}

/// The same swap in an uncached dep, which keys on its definition and not on
/// its output. Where it reads its own inputs is in the key too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deps_trading_names_under_an_uncached_dep_mint_again() -> anyhow::Result<()> {
    let build = |one: &str, two: &str| {
        roles_build(
            r#"{"role": [":mid"], "fallback": [":x"]}"#,
            &format!(
                r#"target(name = "mid", driver = "bash", out = "mid.txt", cache = False,
       deps = {{"one": [":{one}"], "two": [":{two}"]}}, run = "cat $SRC_ONE $SRC_TWO > $OUT")"#
            ),
        )
    };
    assert_mints_again(&build("x", "y"), &build("y", "x"), ["xyx", "yxx"]).await
}

/// A dep read under two names counts for each, though it is resolved once.
/// `:y` keeps the second name in the def when `:x` leaves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dep_read_under_two_names_then_one_mints_again() -> anyhow::Result<()> {
    assert_mints_again(
        &roles_build(r#"{"role": [":x"], "fallback": [":x", ":y"]}"#, ""),
        &roles_build(r#"{"role": [":x"], "fallback": [":y"]}"#, ""),
        ["xxy", "xy"],
    )
    .await
}

/// The producer and its uncached dep share a dep. The key holds where each of
/// the two reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dep_shared_with_an_uncached_dep_counts_under_each() -> anyhow::Result<()> {
    let build = |role: &str, one: &str, two: &str| {
        roles_build(
            &format!(r#"{{"role": [":{role}"], "fallback": [":mid"]}}"#),
            &format!(
                r#"target(name = "mid", driver = "bash", out = "mid.txt", cache = False,
       deps = {{"one": [":{one}"], "two": [":{two}"]}}, run = "cat $SRC_ONE $SRC_TWO > $OUT")"#
            ),
        )
    };
    assert_mints_again(&build("x", "x", "y"), &build("y", "x", "y"), ["xxy", "yxy"]).await
}

/// The credentials that `fetch` and its uncached deps `mid` and `other` name.
/// Each run prints the identity it gets in `$CRED`, or `none`. `:admin`
/// presents its token as `admin_as` says.
struct Identities<'a> {
    fetch: &'a str,
    mid: &'a str,
    deps: &'a str,
    admin_as: &'a str,
}

impl Default for Identities<'_> {
    fn default() -> Self {
        Self {
            fetch: "[]",
            mid: "[]",
            deps: r#"[":mid"]"#,
            admin_as: "${token}",
        }
    }
}

/// `//auth:c` over a producer that mints its own identity, followed by the
/// identities that the runs of its deps held.
fn identities_build(ids: &Identities<'_>) -> String {
    let Identities {
        fetch,
        mid,
        deps,
        admin_as,
    } = ids;
    let cred = |name: &str, shown: &str| {
        format!(
            r#"
target(name = "{name}", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{name}\"}}'"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"CRED": "{shown}"}}}})
"#
        )
    };
    format!(
        r#"
{admin}{reader}
target(name = "seed", driver = "bash", out = "seed.txt", run = "printf s > $OUT")
target(name = "mid", driver = "bash", out = "mid.txt", cache = False, deps = [":seed"],
       credentials = {mid}, run = "printf '%s' \"${{CRED-none}}\" > $OUT")
target(name = "other", driver = "bash", out = "other.txt", cache = False, deps = [":seed"],
       credentials = [":reader"], run = "printf '%s' \"$CRED\" > $OUT")
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}}, cache = False,
       deps = {{"held": {deps}}}, credentials = {fetch},
       run = "printf '{{\"token\":\"%s+%s\"}}' \"${{CRED-none}}\" \"$(cat $SRC_HELD)\" > cred.json")
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "1h",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
        admin = cred("admin", admin_as),
        reader = cred("reader", "${token}"),
    )
}

/// The closure uses the same two credentials under the same keys, and no def
/// hash holds a `credentials` list. Only which target acts as which differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_and_its_dep_trading_credentials_mint_again() -> anyhow::Result<()> {
    assert_mints_again(
        &identities_build(&Identities {
            fetch: r#"[":admin"]"#,
            mid: r#"[":reader"]"#,
            ..Default::default()
        }),
        &identities_build(&Identities {
            fetch: r#"[":reader"]"#,
            mid: r#"[":admin"]"#,
            ..Default::default()
        }),
        ["admin+reader", "reader+admin"],
    )
    .await
}

/// The closure already uses `:reader` when the producer starts to name it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_given_a_credential_its_dep_uses_mints_again() -> anyhow::Result<()> {
    assert_mints_again(
        &identities_build(&Identities {
            mid: r#"[":reader"]"#,
            ..Default::default()
        }),
        &identities_build(&Identities {
            fetch: r#"[":reader"]"#,
            mid: r#"[":reader"]"#,
            ..Default::default()
        }),
        ["none+reader", "reader+reader"],
    )
    .await
}

/// A credential's `present` is not in its own key, since the material is the
/// same. It is in the key of a credential whose producer uses it, since it
/// changes what the producer's run gets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn presenting_a_producers_credential_otherwise_mints_again() -> anyhow::Result<()> {
    let build = |admin_as| {
        identities_build(&Identities {
            fetch: r#"[":admin"]"#,
            admin_as,
            ..Default::default()
        })
    };
    assert_mints_again(
        &build("${token}"),
        &build("as-${token}"),
        ["admin+none", "as-admin+none"],
    )
    .await
}

/// The walk meets the deps, and so the credentials they use, in the order
/// they are listed. The run cannot see that order, so it does not change the
/// key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_order_a_closure_is_walked_in_is_served_from_the_store() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let mut keys = Vec::new();
    for (deps, minted) in [
        (r#"[":mid", ":other"]"#, true),
        (r#"[":other", ":mid"]"#, false),
        (r#"[":mid", ":other"]"#, false),
    ] {
        ws.write_build_file(
            "auth",
            &identities_build(&Identities {
                fetch: r#"[":reader"]"#,
                mid: r#"[":admin"]"#,
                deps,
                ..Default::default()
            }),
        );
        let engine = ws.reopen()?;
        let got = tokio::time::timeout(
            Duration::from_secs(60),
            engine.acquire_credential(&engine.new_state(), &parse_addr(CRED)?, &Chain::root()),
        )
        .await??;
        assert_eq!(got.from_disk, !minted, "deps = {deps}");
        keys.push(got.key);
    }
    keys.dedup();
    assert_eq!(keys.len(), 1, "one key: {keys:?}");
    Ok(())
}
