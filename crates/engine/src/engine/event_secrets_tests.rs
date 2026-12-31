//! heph blanks every secret that it knows in the text of a failure, not only the secrets of the
//! target that failed. `crates/e2e/tests/e2e/event_secrets.rs` tests the same for a whole run.
//!
//! All tests share the process's table of secrets, so each test has a secret of its own.

use crate::engine::event::ErrorDetail;
use crate::engine::request_state::RequestState;
use crate::engine::result::gap_record;
use crate::engine::{Config, Engine};
use hcore::failure::FailureRecord;
use hmodel::htaddr::parse_addr;
use hplugin::error::{Exit, ProcessFailed};
use hplugin_runtime::logs::add_log_redaction;
use std::sync::Arc;

fn request() -> (tempfile::TempDir, Arc<RequestState>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = {
        let _rt = crate::engine::test_rt_enter();
        Arc::new(Engine::new(Config::for_tests(dir.path())).expect("engine"))
    };
    let rs = engine.new_state();
    (dir, rs)
}

fn all_of(record: &FailureRecord) -> String {
    serde_json::to_string(record).expect("a record")
}

/// `//p:b` got no secret, but its failure quotes the secret that `//p:a` got and wrote to a file.
#[test]
fn a_failure_quotes_no_secret_of_another_target() {
    const SECRET: &str = "secret-of-another-target";
    let (_dir, rs) = request();
    let [a, b] = ["//p:a", "//p:b"].map(|addr| parse_addr(addr).expect("addr"));
    rs.add_scrub(&a, [SECRET.to_owned()]);
    let why = anyhow::anyhow!("line 3: {SECRET}").context(format!("bad line {SECRET} of a file"));
    let (record, own) = gap_record(&rs, Some(&b), &why);
    assert!(own);
    let text = all_of(&record);
    assert!(!text.contains(SECRET), "{text}");
    assert!(text.contains("bad line [redacted] of a file"), "{text}");
}

/// No target of the request got the secret: a provider read it by itself, or it belongs to a cache.
#[test]
fn a_skipped_listing_quotes_no_secret_of_the_process() {
    const SECRET: &str = "secret-of-the-process";
    let (_dir, rs) = request();
    let why = anyhow::anyhow!("listing https://user:{SECRET}@host/x");
    let (before, _) = gap_record(&rs, None, &why);
    assert!(all_of(&before).contains(SECRET), "heph does not know it");
    // heph learns the secret after the request has already blanked a text. The request must not keep
    // using the secrets it knew then.
    add_log_redaction("event-secrets-listing", [SECRET]);
    let (record, own) = gap_record(&rs, None, &why);
    assert!(own);
    let text = all_of(&record);
    assert!(!text.contains(SECRET), "{text}");
    assert!(
        text.contains("listing https://user:[redacted]@host/x"),
        "{text}"
    );
}

/// An HTTP client quotes the request that was refused. The header has the secret in base64, after a
/// user name, and the URL has it percent-encoded.
#[test]
fn a_failure_quotes_no_secret_in_a_header_or_a_url() {
    const SECRET: &str = "secret/of/a/header";
    let (_dir, rs) = request();
    add_log_redaction("event-secrets-header", [SECRET]);
    // `me:` and the secret in base64. The secret ends on a whole group of 4 characters.
    let header = "Basic bWU6c2VjcmV0L29mL2EvaGVhZGVy";
    let why = anyhow::anyhow!("GET /?t=secret%2fof%2fa%2fheader with {header}, refused");
    let (record, _) = gap_record(&rs, None, &why);
    let text = all_of(&record);
    let blanked = "GET /?t=[redacted] with Basic bWU6[redacted], refused";
    assert!(text.contains(blanked), "{text}");
    assert_eq!(rs.data.scrub_event_text(&format!("{why:#}")), blanked);
}

/// Only the request knows the secret of a run's own listener. It is blanked in the same forms as a secret
/// that the process knows: in an event, in a record, and in a text that is scrubbed for its target alone.
/// The same holds for a secret that replaces another.
#[test]
fn a_secret_that_only_the_request_knows_leaves_in_every_form() {
    const FIRST: &str = "secret/of/a/listen";
    const SECOND: &str = "secret/of/a/second";
    let (_dir, rs) = request();
    let addr = parse_addr("//p:a").expect("addr");
    let quotes = |secret: &str, url: &str, header: &str| {
        let why = anyhow::anyhow!("{secret}: GET /?t={url} with Basic {header}, refused");
        let (record, _) = gap_record(&rs, None, &why);
        let blanked = "[redacted]: GET /?t=[redacted] with Basic bWU6[redacted], refused";
        let text = all_of(&record);
        assert!(text.contains(blanked), "{text}");
        let why = format!("{why:#}");
        assert_eq!(rs.data.scrub_event_text(&why), blanked);
        assert_eq!(rs.scrub_for(&[&addr]).apply(&why), blanked);
        assert!(!hplugin_runtime::logs::log_redaction_holds(secret));
    };
    rs.add_scrub(&addr, [FIRST.to_owned()]);
    quotes(
        FIRST,
        "secret%2Fof%2Fa%2Flisten",
        "bWU6c2VjcmV0L29mL2EvbGlzdGVu",
    );
    rs.rotate_scrub(&addr, "event-secrets-request", [FIRST], [SECOND]);
    quotes(
        SECOND,
        "secret%2fof%2fa%2fsecond",
        "bWU6c2VjcmV0L29mL2Evc2Vjb25k",
    );
}

/// A longer secret of the process can begin with a secret of the request. If the shorter one were blanked
/// first, the rest of the longer one would stay.
#[test]
fn the_longest_secret_goes_first_whoever_knows_it() {
    const SHORT: &str = "secret-that-begins";
    const LONG: &str = "secret-that-begins-another";
    let (_dir, rs) = request();
    rs.add_scrub(&parse_addr("//p:a").expect("addr"), [SHORT.to_owned()]);
    add_log_redaction("event-secrets-longest", [LONG]);
    let text = rs.data.scrub_event_text(&format!("{LONG}, {SHORT}"));
    assert_eq!(text, "[redacted], [redacted]");
}

/// Secrets are blanked in a driver's own words for how its process ended. The words that heph itself uses
/// for an exit stay.
#[test]
fn how_a_process_ended_says_no_secret() {
    const SECRET: &str = "secret-of-an-exit-text";
    let (_dir, rs) = request();
    rs.add_scrub(&parse_addr("//p:a").expect("addr"), [SECRET.to_owned()]);
    let status = |why: ProcessFailed| ErrorDetail::for_event(&why.into(), &rs.data).exit_status;
    let own = status(ProcessFailed::new(
        format!("--token={SECRET} was refused"),
        None,
    ));
    assert_eq!(own.as_deref(), Some("--token=[redacted] was refused"));
    let hephs = status(ProcessFailed::new("", Some(Exit::Code(3))));
    assert_eq!(hephs, Some(Exit::Code(3).to_string()));
}
