//! heph asks a driver out of a library to check a connection (`driver.network_check`). The driver is
//! `fixture/driver.rs`, and the name of the target says what it does.

use super::features::saying;
use super::runs::until;
use super::*;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::ManagedDriver;
use hexecrunner::{PrepareOutcome, RunnerHost, SpecRewrite, install_host};
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, TargetDef};
use hplugin::driver::{NetworkCheck, NetworkCheckRequest, TargetAddr};
use plugin_abi::agree::Switches;
use plugin_abi::protocol::heph_hello;
use serde_json::json;

/// Checks a connection for `//a:{name}` with the shell script `helper`. The driver writes what it does to
/// `file`.
async fn check(
    driver: &dyn ManagedDriver,
    name: &str,
    file: &Path,
    helper: &str,
    ca_bundle: Option<PathBuf>,
    token: &StdCancellationToken,
) -> anyhow::Result<NetworkCheck> {
    let target = target(name, file);
    check_of(driver, &target, "", helper, ca_bundle, token).await
}

fn target(name: &str, file: &Path) -> TargetDef {
    TargetDef {
        addr: parse_addr(&format!("//a:{name}")).expect("an address"),
        raw_def: Arc::new(json!({"file": file})),
        ..Default::default()
    }
}

/// [`check`] for the run `run_id` of `target`.
async fn check_of(
    driver: &dyn ManagedDriver,
    target: &TargetDef,
    run_id: &str,
    helper: &str,
    ca_bundle: Option<PathBuf>,
    token: &StdCancellationToken,
) -> anyhow::Result<NetworkCheck> {
    let sandbox = tempfile::tempdir().expect("a sandbox");
    let helper = ["/bin/sh", "-c", helper].map(str::to_owned);
    let mut request = NetworkCheckRequest::new(
        target,
        sandbox.path().to_owned(),
        "example.com:443",
        &helper,
    );
    request.run_id = run_id;
    request.ca_bundle = ca_bundle;
    request.limit = LONG;
    let checked = tokio::time::timeout(LONG, driver.check_network(request, token)).await;
    checked.expect("it ends")
}

/// [`check`] for a target whose driver writes to no file, and that nobody cancels.
pub(super) async fn answer(
    driver: &dyn ManagedDriver,
    name: &str,
    helper: &str,
    ca_bundle: Option<PathBuf>,
) -> anyhow::Result<NetworkCheck> {
    let token = StdCancellationToken::new();
    check(driver, name, Path::new("unused"), helper, ca_bundle, &token).await
}

/// The error is the reason for which heph or the driver refuses a check that otherwise works.
pub(super) async fn checked_by(driver: &dyn ManagedDriver) -> anyhow::Result<()> {
    match answer(driver, "t", "echo connected", None).await? {
        NetworkCheck::Ran { stdout, .. } => {
            assert_eq!(stdout, "connected");
            Ok(())
        }
        NetworkCheck::Refused { reason, .. } => Err(anyhow::anyhow!(reason)),
        NetworkCheck::FromHeph => anyhow::bail!("the driver did not start the helper"),
    }
}

fn driver() -> Held<Box<dyn ManagedDriver>> {
    let mut loaded = loaded("drives").expect("a plugin");
    Held(loaded.drivers.pop().expect("one driver").1, loaded.hold)
}

/// The driver gets the file of CAs if heph has one. Otherwise the variable is not set, because an empty
/// one could make the helper trust nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_helper_runs_with_the_cas_that_heph_gives() {
    let driver = driver();
    let helper = r#"echo "${SSL_CERT_FILE-no bundle}"; echo not shown >&2"#;
    for (bundle, wanted) in [
        (Some("/cas/all.pem".into()), "/cas/all.pem"),
        (None, "no bundle"),
    ] {
        let came = answer(&**driver, "t", helper, bundle).await;
        let ran = NetworkCheck::ran(wanted, ["TOKEN".to_owned()].into());
        assert_eq!(came.expect("an answer"), ran);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_driver_says_that_it_connects_from_heph() {
    let came = answer(&**driver(), "connects_itself", "exit 1", None).await;
    assert_eq!(came.expect("an answer"), NetworkCheck::FromHeph);
}

/// Without the reason and the end of what the helper wrote, a user cannot tell a closed connection from a
/// helper that does not start.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_that_fails_is_a_refusal_with_its_reason() {
    let came = answer(&**driver(), "t", "echo no route >&2; exit 3", None).await;
    let NetworkCheck::Refused { reason, said } = came.expect("an answer") else {
        panic!("the helper failed");
    };
    assert!(reason.contains("the helper failed"), "{reason}");
    assert_eq!(said, "no route");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panic_in_a_check_is_an_error() {
    let why = answer(&**driver(), "panics", "exit 0", None).await;
    let why = format!("{:#}", why.expect_err("a panic"));
    for part in ["check_network(//a:panics)", "a panic in a driver"] {
        assert!(why.contains(part), "{why}");
    }
}

const CHECK: &str = "the check in a runner";

/// Prepares commands for [`CHECK`] in place of the engine. The runner `//tools:broken` does not start.
struct Runner;

#[async_trait::async_trait]
impl RunnerHost for Runner {
    fn owns(&self, run_id: &str) -> bool {
        run_id == CHECK
    }

    fn alive(&self) -> bool {
        true
    }

    async fn prepare(
        &self,
        run_id: &str,
        runner: &TargetAddr,
        mut rewrite: SpecRewrite,
        _: bool,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PrepareOutcome> {
        let runner = runner.to_string();
        anyhow::ensure!(runner != "//tools:broken", "the environment is broken");
        let prepared = format!("{runner} for {run_id}");
        rewrite.env.push(("PREPARED".into(), prepared.into()));
        Ok(PrepareOutcome {
            rewrite,
            supplies_environment: true,
        })
    }
}

/// Checks a connection for the target `name`, whose commands run in `runner`.
async fn answer_in(runner: &str, name: &str) -> NetworkCheck {
    install_host(Arc::new(Runner));
    let mut target = target(name, Path::new("unused"));
    target.inputs.push(Input {
        r#ref: parse_addr(runner).expect("an address").into(),
        mode: InputMode::Standard,
        origin_id: "runner".to_owned(),
        annotations: Default::default(),
        hashed: true,
        runtime: false,
        origin: InputOrigin::Runner,
        dep_name: String::new(),
    });
    let token = StdCancellationToken::new();
    let helper = "echo \"$PREPARED\"";
    let came = check_of(&**driver(), &target, CHECK, helper, None, &token).await;
    came.expect("an answer")
}

/// Outside the runner, the helper could reach a server that the target's command cannot reach.
#[tokio::test(flavor = "multi_thread")]
async fn the_helper_runs_in_the_runner_of_the_target() {
    let wanted = format!("//tools:env for {CHECK}");
    let ran = NetworkCheck::ran(wanted, ["TOKEN".to_owned()].into());
    assert_eq!(answer_in("//tools:env", "t").await, ran);
}

/// Without this, a driver that ignores the failure makes heph report a connection from the wrong place.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_cannot_hide_that_the_runner_failed() {
    let hides = "hides_its_runner";
    let came = answer_in("//tools:env", hides).await;
    assert_eq!(came, NetworkCheck::FromHeph, "the runner works");

    let came = answer_in("//tools:broken", hides).await;
    let NetworkCheck::Refused { reason, .. } = came else {
        panic!("{came:?}");
    };
    for part in [
        "the check could not run in the target's runner: ",
        "the environment is broken",
    ] {
        assert!(reason.contains(part), "{reason}");
    }
}

/// Without this, a check that hangs would go on in the plugin after heph has given up on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_heph_stops_ends_on_both_sides() {
    let driver = driver();
    let dir = tempfile::tempdir().expect("a directory");
    let file = |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, "").expect("a file");
        file
    };

    let (stops, token) = (file("stops"), StdCancellationToken::new());
    let ends = check(&**driver, "stops", &stops, "exit 0", None, &token);
    let cancel = async {
        until(&stops, "begun").await;
        token.cancel();
    };
    let (ended, ()) = futures::join!(ends, cancel);
    let why = ended.expect_err("a cancel");
    assert!(is_cancelled(&why), "{why:#}");

    let (ticks, token) = (file("ticks"), StdCancellationToken::new());
    let mut never = Box::pin(check(&**driver, "ticks", &ticks, "exit 0", None, &token));
    tokio::select! {
        _ = &mut never => panic!("it does not end"),
        () = until(&ticks, "begun") => {}
    }
    drop(never);
    until(&ticks, "begun dropped").await;
}

/// heph refuses the check, because it does not know from where the driver connects.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_without_driver_network_check_is_a_refusal() {
    let own = heph_hello("heph").expect("its hello");
    for (max, edits) in [
        (Some("6"), ""),
        (Some("1"), ""),
        (None, "older"),
        (None, "-driver.network_check"),
    ] {
        let at = format!("{max:?}, {edits:?}");
        let home = tempfile::tempdir().expect("a home");
        let mut given = given("drives", home.path());
        let switches = Switches::parse(max.map(AsRef::as_ref), None, &own);
        given.switches = switches.expect("switches");
        let loaded = saying(edits, || load(&library(), &given, Handle::current()));
        let mut loaded = loaded.expect(&at).expect(&at);
        let (_, driver) = loaded.drivers.pop().expect("one driver");
        // The driver would panic if heph asked it.
        let came = answer(&*driver, "panics", "exit 0", None).await;
        let NetworkCheck::Refused { reason, .. } = came.expect(&at) else {
            panic!("{at}: it is checked");
        };
        for part in [
            "heph cannot ask the driver `reads` of the ",
            "drives",
            "`driver.network_check`: heph cannot check a connection from where the targets of a \
             driver run; ",
        ] {
            assert!(reason.contains(part), "{at}: {reason}");
        }
    }
}
