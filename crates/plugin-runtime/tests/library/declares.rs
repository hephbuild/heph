//! What a component says of itself as the plugin is created, where heph can do without the answer. A
//! panic, or an answer that no message can hold, becomes an error in heph's log, and the plugin starts.
//! The components are those of `fixture/declares.rs`.

use super::features::told;
use super::runs::ran_by;
use super::sources::{Answers, Heph, source_of};
use super::*;
use hplugin::credential::source::{Acquired, LoginRequest};
use hplugin::driver::HostPath;

/// Loads the plugin `name`, and checks that it leaves one error in heph's log: `during`, with the names of
/// the plugin and its component.
#[track_caller]
fn loaded_telling(name: &str, during: &str) -> Loaded {
    listen();
    let loaded = loaded(name).expect("the plugin starts");
    let line = format!(r#"{during} plugin="{name}" component="{name}.it""#);
    assert_eq!(
        told("plugin_sdk::serve::runtime", name),
        [(Level::ERROR, line)]
    );
    loaded
}

/// The error for a panic of the plugin `name` in the method `at` of its only component, a `kind`.
fn panicked(kind: &str, name: &str, at: &str) -> String {
    format!(
        "plugin `{name}` panicked in {kind} `{name}.it` during {at}: a panic in its {at} \
         (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)"
    )
}

/// The error for a type of the plugin `name` that has no meaning.
fn unsent(kind: &str, name: &str, at: &str) -> String {
    format!(
        "plugin `{name}` failed in {kind} `{name}.it` during {at}: own: ParamType.Union.types is empty"
    )
}

/// heph still gets its other answers, and can ask it for targets.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_fails_to_describe_itself_starts() {
    for (name, at, schema, args) in [
        ("provider_panics_in_state_schema", "state_schema", None, 1),
        ("provider_missays_state_schema", "state_schema", None, 1),
        (
            "provider_panics_in_address_args",
            "address_args",
            Some(1),
            0,
        ),
    ] {
        let during = match name.contains("missays") {
            true => unsent("provider", name, at),
            false => panicked("provider", name, at),
        };
        let provider = only(loaded_telling(name, &during));
        let has = provider.state_schema().map(|schema| schema.fields.len());
        assert_eq!((has, provider.address_args().len()), (schema, args));
        let found = get(&provider, "//a:t").await;
        assert!(matches!(found, Err(GetError::NotFound)), "{name}");
    }
}

/// heph still gets its other answers, and the driver runs. In place of the failed answer heph takes the
/// default of a driver that says nothing. The run uses that default and does not ask the driver again.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_that_fails_to_describe_itself_starts() {
    // The number of its options, then `streams_log`, `arms_run_clock` and `forwards_transitive`.
    for (name, at, says) in [
        ("driver_panics_in_schema", "schema", (0, false, true, true)),
        ("driver_missays_schema", "schema", (0, false, true, true)),
        (
            "driver_panics_in_streams_log",
            "streams_log",
            (1, true, true, true),
        ),
        (
            "driver_panics_in_arms_run_clock",
            "arms_run_clock",
            (1, false, false, true),
        ),
        (
            "driver_panics_in_forwards_transitive",
            "forwards_transitive",
            (1, false, true, false),
        ),
    ] {
        let during = match name.contains("missays") {
            true => unsent("driver", name, at),
            false => panicked("driver", name, at),
        };
        let mut loaded = loaded_telling(name, &during);
        let (_, driver) = loaded.drivers.pop().expect("a driver");
        let has = (
            driver.schema().fields.len(),
            driver.streams_log(),
            driver.arms_run_clock(),
            driver.forwards_transitive(),
        );
        assert_eq!(has, says, "{name}");
        let ran = ran_by(&*driver).await.expect(name);
        assert_eq!(ran.host_paths, [HostPath::new("/it/ran").expect("a path")]);
    }
}

/// The source still obtains credentials. heph assumes that it has a sign-in, so a user who asks for one
/// sees the panic, and not a source without a sign-in.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_panics_in_its_sign_in_starts() {
    let name = "source_panics_in_sign_in";
    let kind = "credential source";
    drop(loaded_telling(name, &panicked(kind, name, "sign_in")));

    let (source, heph) = (source_of(name), Heph::new(Answers::Well));
    let config = serde_json::json!({});
    let obtained = source.acquire(&heph, &config).await.expect("a credential");
    assert!(matches!(obtained, Acquired::Material(it) if it.fields["token"] == "t"));

    let sign_in = source.sign_in().expect("a sign-in");
    let wanted = LoginRequest::default();
    for (op, why) in [
        ("sign_in", source.sign_in_decl(&config).await.map(drop)),
        (
            "login",
            sign_in.login(&heph, &config, wanted).await.map(drop),
        ),
        (
            "sign_in_status",
            sign_in.status(&heph, &config).await.map(drop),
        ),
    ] {
        let why = format!("{:#}", why.expect_err(op));
        let said = format!(
            "plugin `{name}` panicked in {kind} `{name}.it` during {op}: a panic in its sign_in"
        );
        assert!(why.contains(&said), "{why}");
    }
}
