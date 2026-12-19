//! `heph inspect retry <addr>` (engine-retry D13): a target's effective
//! retry policy, each field with its source. The command is a thin print over
//! `heph::commands::inspect::retry::policy_view`, so the test drives that
//! against a real engine over BUILD files, with the real drivers' parse.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::decl_site_hashin::{BASE, CONFIG, engine, write};
use heph::commands::inspect::retry::{MARKS_NOTHING, PolicySource, RetryPolicyView, policy_view};
use heph::htaddr::parse_addr;
use serde_json::json;

const BUILD: &str = r#"
target(name = "own", driver = "bash", run = "true", out = "o.txt",
       retry_on_log = ["flaky"],
       retry = {"max_retries": 7, "backoff": {"initial": "500ms"}})
target(name = "logged", driver = "bash", run = "true", out = "o.txt",
       retry_on_log = ["flaky"])
target(name = "on", driver = "bash", run = "true", out = "o.txt", retry = True)
target(name = "plain", driver = "bash", run = "true", out = "o.txt")
target(name = "off", driver = "bash", run = "true", out = "o.txt",
       retry_on_log = ["flaky"], retry = False)
target(name = "fetch", driver = "http_fetch", url = "https://example.com/x",
       retry = {"backoff": {"max": "2s"}})
"#;

/// Each field's source, in the order `enabled`, `max_retries`,
/// `backoff.initial_ms`, `backoff.max_ms`, `backoff.multiplier`.
fn sources(v: &RetryPolicyView) -> [PolicySource; 5] {
    [
        v.enabled.source,
        v.max_retries.source,
        v.backoff.initial_ms.source,
        v.backoff.max_ms.source,
        v.backoff.multiplier.source,
    ]
}

/// Every source a field can come from, and the note: the target's own
/// `retry` wins field by field over the driver's default (exec's with
/// `retry_on_log`, `http_fetch`'s always), which wins over the engine's; the
/// target's policy is read from beside the spec, where the engine keeps it,
/// not from the spec a driver sees (I1). `retry = True` over a driver that
/// advertises nothing is on, with the note; `retry = False` over a default is
/// off; nothing declared is no policy.
#[tokio::test]
async fn retry_policy_sources() -> anyhow::Result<()> {
    use PolicySource::{Driver, Engine, Target};
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path();
    write(root, ".hephconfig", CONFIG);
    write(root, "base/BUILD", BASE);
    write(root, "r/BUILD", BUILD);
    let engine = engine(root);
    let view = async |name: &str| -> anyhow::Result<RetryPolicyView> {
        let addr = parse_addr(&format!("//r:{name}"))?;
        policy_view(&engine, &engine.new_state(), &addr).await
    };

    let own = view("own").await?;
    assert_eq!(sources(&own), [Target, Target, Target, Engine, Engine]);
    assert_eq!(
        serde_json::to_value(&own)?,
        json!({
            "addr": "//r:own",
            "state": "enabled",
            "enabled": {"value": true, "source": "target"},
            "max_retries": {"value": 7, "source": "target"},
            "max_attempts": 8,
            "backoff": {
                "initial_ms": {"value": 500, "source": "target"},
                "max_ms": {"value": 30000, "source": "engine"},
                "multiplier": {"value": 2.0, "source": "engine"},
            },
            "driver": "bash",
            "driver_default": true,
            "note": null,
        })
    );

    let logged = view("logged").await?;
    assert_eq!(sources(&logged), [Driver, Engine, Engine, Engine, Engine]);
    assert_eq!((logged.state.as_str(), logged.max_attempts), ("enabled", 4));
    assert!(logged.driver_default);
    assert_eq!(logged.note, None);

    let on = view("on").await?;
    assert_eq!(sources(&on), [Target, Engine, Engine, Engine, Engine]);
    assert_eq!(on.state, "enabled");
    assert!(!on.driver_default);
    assert_eq!(on.note.as_deref(), Some(MARKS_NOTHING));

    let plain = view("plain").await?;
    assert_eq!(plain.state, "no_policy");
    assert_eq!(sources(&plain), [Engine; 5]);
    assert_eq!((plain.max_attempts, plain.note), (1, None));

    let off = view("off").await?;
    assert_eq!(off.state, "disabled");
    assert_eq!(off.enabled.source, Target);
    assert!(off.driver_default);
    assert_eq!((off.max_attempts, off.note), (1, None));

    let fetch = view("fetch").await?;
    assert_eq!(fetch.driver, "http_fetch");
    assert_eq!(sources(&fetch), [Target, Driver, Driver, Target, Engine]);
    assert_eq!(
        (
            fetch.max_retries.value,
            fetch.backoff.initial_ms.value,
            fetch.backoff.max_ms.value,
        ),
        (5, 500, 2_000)
    );
    assert_eq!(fetch.note, None);
    Ok(())
}
