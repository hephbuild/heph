//! An entrypoint's run through an engine. heph stores nothing of it, and it takes the place of its caller.
//! A driver in a plugin gets the same as a driver that is linked into heph.

use super::engine::{engine, target};
use super::*;
use hengine::engine::engine::PluginDriver;
use hengine::engine::{InvokeOutcome, InvokeRequest};
use hplugin::driver::{Disposition, EndpointBinding, Signal};
use hplugin::provider::{EndpointSpec, TargetMeta, TargetSpec};

#[path = "../../fixture/enters.rs"]
mod enters;

/// An entrypoint has the endpoint `web`, and any other target nothing.
pub(super) fn meta(spec: &TargetSpec) -> Option<Arc<TargetMeta>> {
    let enters = spec.driver.ends_with("enters");
    enters.then(|| {
        let web = EndpointSpec {
            name: "web".try_into().expect("a name"),
            protocol: "http".into(),
            port: 1.try_into().expect("a port"),
            program: None,
        };
        Arc::new(TargetMeta {
            endpoints: vec![web],
            ..TargetMeta::default()
        })
    })
}

/// How the run of `//a:<name>` by this driver ended, what the driver was given, and which files heph kept
/// of a failure.
async fn entered(root: &Path, driver: &str, name: &str) -> (Exit, serde_json::Value, Vec<PathBuf>) {
    let [ran, given] = ["ran", "given"].map(|file| root.join(file));
    std::fs::write(&ran, "").expect("a file");
    let dep = target(
        "//a:dep",
        &[
            ("says", "from dep"),
            ("file", ran.to_str().expect("a path")),
        ],
    );
    let says = "${read://a:dep}, ${resource:cpu}, ${endpoint:web}";
    let mut entry = target(
        &format!("//a:{name}"),
        &[
            ("says", says),
            ("needs", "//a:dep"),
            ("file", given.to_str().expect("a path")),
        ],
    );
    entry.driver = driver.to_owned();
    let addr = entry.addr.clone();
    let mut engine = engine(root, vec![dep, entry]);
    let here = |_: &PluginInit| {
        Ok(PluginParts {
            drivers: vec![PluginDriver::Managed(Box::new(enters::Enters))],
            ..PluginParts::default()
        })
    };
    let ours = Arc::get_mut(&mut engine).expect("nobody else has it");
    ours.register_plugin("here", here).expect("a plugin");

    let env = [("PATH", "/bin"), ("SAID", "a b"), ("SAID", "é")];
    let env = env.map(|(key, value)| (key.into(), value.into()));
    let port = 4321.try_into().expect("a port");
    let web = "web".try_into().expect("a name");
    let hangup = Signal::from_raw(libc::SIGHUP);
    let request = InvokeRequest::new(addr.clone(), "/", env.into())
        .with_args(vec!["-x y".into(), "".into()])
        .with_endpoints(EndpointBinding::new([(web, port)]))
        .with_dispositions(vec![(hangup, Disposition::Ignore)])
        .with_blocked(vec![Signal::from_raw(libc::SIGUSR1)])
        .with_nofile(Some(256));
    let state = engine.new_state();
    let ended = engine.clone().invoke(state, request);
    let ended = tokio::time::timeout(LONG, ended).await;
    let exit = match ended.expect("it does not hang").expect("an entrypoint") {
        InvokeOutcome::Exited(exit) => Ok(exit),
        InvokeOutcome::Failed(why) => Err(format!("{driver}: {why:#}")),
        other => Err(format!("{driver}: {other:?}")),
    };
    let exit = exit.expect("it runs");
    let given = std::fs::read(&given).expect("what it was given");
    let given = serde_json::from_slice(&given).expect("JSON");
    let kept = engine.failure_outputs(&addr).expect("a listing");
    let kept = kept.into_iter().flat_map(|kept| kept.kept);
    (exit, given, kept.map(|file| file.path).collect())
}

/// The run has no cache key, and a plugin's driver must run it all the same.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_an_entrypoint_is_given_what_it_is_without_a_library() {
    for name in ["called", "fails"] {
        // The same workspace for both, so that its paths are the same.
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let without = entered(dir.path(), "here.enters", name).await;
        let given = entered(dir.path(), "makes.enters", name).await;
        assert_eq!(given, without, "{name}");

        // Two runs that both left something out would be equal too, so check the values as well.
        let (exit, given, kept) = given;
        let (code, reports): (_, &[&str]) = match name {
            "fails" => (3, &["a/report"]),
            _ => (0, &[]),
        };
        assert_eq!(exit, Exit::Code(code));
        assert_eq!(kept, reports.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert_eq!(given["hashin"], serde_json::Value::Null);
        assert_eq!(given["ids"], serde_json::json!([false, false]));
        let said = given["says"].as_str().expect("a text");
        assert!(
            said.starts_with("from dep, ") && said.ends_with(", 127.0.0.1:4321"),
            "{said}"
        );
        assert_eq!(given["args"], serde_json::json!(["-x y", ""]));
        let cwd = (name == "called").then_some("/");
        assert_eq!(given["cwd"], serde_json::json!(cwd));
        let files = &given["inputs"][0][2];
        assert_eq!(files, &serde_json::json!([["a/dep", "from dep"]]));
        assert_eq!(given["streams"], serde_json::json!([false, false, false]));
    }
}
