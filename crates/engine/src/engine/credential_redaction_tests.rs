//! What a refreshed material is scrubbed from before a run holds it (R-I11,
//! R-I16 steps 1 to 3), and how much of a credential's history each
//! redaction set keeps (R-E7).

use super::*;
use crate::engine::run_log::RunLogs;
use hdriver_support::redact::{KEPT_MATERIALS, Needles};
use hplugin_runtime::logs::log_redaction_holds;

fn token(value: &str) -> Material {
    Material {
        fields: [("token".to_string(), value.to_string())].into(),
        ..Material::default()
    }
}

/// R-I11: a run refreshing its credential 1000 times keeps, in every
/// redaction set (the run log, the consumer's failure scrub, the plugin log
/// set), the current token and the 4 before it, the one it was spawned with
/// leaving in its turn. A run that is closed adds to the plugin log set
/// only.
#[test]
fn needles_are_bounded_across_1000_refreshes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let engine = {
        let _rt = crate::engine::test_rt_enter();
        Arc::new(Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine"))
    };
    let rs = engine.new_state();
    let consumer = Addr::new(
        hmodel::htpkg::PkgBuf::from("pkg"),
        "consumer".to_string(),
        Default::default(),
    );
    // The plugin log set is process-wide: values and key of this test's own.
    let key = "needles-are-bounded-key";
    let tok = |i: usize| format!("needles-bounded-token-{i:04}");

    // What acquiring and spawning registered, before any refresh.
    let mut held = token(&tok(0));
    redact_plugin_logs(key, &held);
    rs.add_scrub(&consumer, held.secrets().map(str::to_owned));
    let logs = RunLogs::new(dir.path());
    let (log, _guard) = logs.create();
    log.set_needles(Needles::new(held.secrets()));

    for i in 1..=1000 {
        let new = token(&tok(i));
        let run = RunRedaction {
            consumer: Some(&consumer),
            log: Some(&log),
        };
        redact_adopted(&rs, key, &held, &new, Some(run));
        held = new;
        assert!(log.needle_count() <= KEPT_MATERIALS, "{i}");
        assert!(rs.scrub_count(&consumer) <= KEPT_MATERIALS, "{i}");
    }
    assert_eq!(log.needle_count(), KEPT_MATERIALS);
    assert_eq!(rs.scrub_count(&consumer), KEPT_MATERIALS);
    let kept = |i: usize| i > 1000 - KEPT_MATERIALS;
    for i in (0..=10).chain(990..=1000) {
        assert_eq!(log_redaction_holds(&tok(i)), kept(i), "plugin log set, {i}");
    }
    let text: String = (994..=1000).map(|i| format!("{} ", tok(i))).collect();
    let expect: String = (994..=1000)
        .map(|i| {
            if kept(i) {
                "[redacted] ".to_owned()
            } else {
                format!("{} ", tok(i))
            }
        })
        .collect();
    assert_eq!(
        rs.scrub_for(&[&consumer]).apply(&text),
        expect,
        "failure scrub"
    );

    // Closed: the plugin log set still takes it; the run's own sets do not.
    redact_adopted(&rs, key, &held, &token(&tok(1001)), None);
    assert!(log_redaction_holds(&tok(1001)));
    assert!(!log_redaction_holds(&tok(1001 - KEPT_MATERIALS)));
    assert_eq!(rs.scrub_for(&[&consumer]).apply(&tok(1001)), tok(1001));
    assert_eq!(rs.scrub_count(&consumer), KEPT_MATERIALS);
    assert_eq!(log.needle_count(), KEPT_MATERIALS);
}

/// A presentation handed a listener scrubs its secret from the run's log
/// beside the material; one under the floor is not handed to the driver.
#[test]
fn a_mount_redacts_its_listeners_secret() {
    let handle = |secret: &str| hplugin::credential::ListenerHandle {
        address: "127.0.0.1:1".to_string(),
        secret: secret.to_string(),
    };
    let secret = "0123456789abcdef0123456789abcdef";
    assert_eq!(
        mount_redact(&token("material-token"), Some(&handle(secret))),
        ["material-token", secret]
    );
    assert_eq!(
        mount_redact(&token("material-token"), None),
        ["material-token"]
    );
    assert_eq!(
        mount_redact(&token("material-token"), Some(&handle("short"))),
        ["material-token"]
    );
}
