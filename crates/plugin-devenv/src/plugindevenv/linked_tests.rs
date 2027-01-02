//! The driver as heph has it over the plugin interface, with the same
//! stand-ins for `devenv`, `nix` and the store as the driver's own tests.

use super::ca_tests::{note_cas, noted};
use super::log_tests::{Format, fake, faked, parse, run_mode, run_with_cas, script};
use super::root_tests::{an_earlier_root, env_naming_store_paths, fake_nix, root_path};
use super::*;
use hcore::hasync::StdCancellationToken;
use plugin_testkit::{Loaded, Plugin, same};

in_both_formats!(
    #[tokio::test(flavor = "multi_thread")]
    a_loaded_driver_answers_as_the_driver_itself,
    a_loaded_driver_downloads_with_the_cas_and_records_without,
    a_loaded_driver_links_in_its_own_directory_and_leaves_the_old_link,
);

/// [`fake`] as the plugin has it, loaded.
fn linked(format: Format, dir: &Path, body: &str) -> Loaded {
    let (fakes, body) = (dir.to_owned(), body.to_owned());
    let loaded = plugin_testkit::loaded("devenv", dir, &dir.join("home"), move |cx| {
        let driver = Driver::new(&cx.state_dir);
        let driver = faked(driver, format, &fakes, &body);
        Ok(Plugin::new().driver(Arc::new(driver)))
    });
    loaded.expect("load")
}

fn driver(loaded: &Loaded) -> &dyn ManagedDriver {
    let [(name, driver)] = loaded.drivers.as_slice() else {
        panic!("one driver: {loaded:?}")
    };
    assert_eq!(name, "runner");
    &**driver
}

fn runner_json(dir: &Path) -> PathBuf {
    dir.join("sandbox/ws/pkg").join(OUT_FILE)
}

/// All that a run leaves: `runner.json`, the declared paths, and what it wrote
/// to its two writers.
type Ran = (String, Vec<HostPath>, String, String);

/// A run whose log heph keeps, as it does of every run of a loaded driver.
async fn ran(driver: &dyn ManagedDriver, dir: &Path, mode: Option<&str>) -> anyhow::Result<Ran> {
    let out = runner_json(dir);
    if out.exists() {
        std::fs::remove_file(&out).expect("the last run's");
    }
    let (res, stdout, stderr) = run_mode(driver, dir, true, mode).await;
    let res = res?;
    assert!(res.artifacts.is_empty());
    let json = std::fs::read_to_string(&out).expect("runner.json");
    Ok((json, res.host_paths, stdout, stderr))
}

/// The definition with its hash, `runner.json`, the declared paths, the log and
/// the errors are those of the driver itself.
async fn a_loaded_driver_answers_as_the_driver_itself(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (env, _) = env_naming_store_paths(dir.path());
    fake_nix(dir.path());
    for (body, passes) in [
        (format!("echo building >&2\n{env}"), true),
        ("echo 'no such attribute' >&2\nexit 3".to_owned(), false),
    ] {
        let here = fake(format, dir.path(), &body);
        let loaded = linked(format, dir.path(), &body);
        let there = driver(&loaded);
        for mode in [None, Some("session")] {
            let def = |def: TargetDef| serde_json::to_value(def).expect("a def as JSON");
            let of_here = def(parse(&here, mode).await);
            assert_eq!(def(parse(there, mode).await), of_here);
            let of_here = ran(&here, dir.path(), mode).await;
            assert_eq!(of_here.is_ok(), passes, "{of_here:?}");
            same::result(of_here, ran(there, dir.path(), mode).await);
        }
    }
}

/// The bundle that heph gives a run reaches the first `devenv` of a loaded
/// driver, and not the recorded one.
async fn a_loaded_driver_downloads_with_the_cas_and_records_without(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let runs = dir.path().join("runs");
    let loaded = linked(format, dir.path(), &format!("{}\nenv -0", note_cas(&runs)));
    let driver = driver(&loaded);
    let def = parse(driver, None).await;
    let bundle = dir.path().join("cas.pem");
    std::fs::write(&bundle, "").expect("write the bundle");
    let ctoken = StdCancellationToken::new();
    let run = run_with_cas(driver, dir.path(), true, &def, Some(&bundle), &ctoken);
    run.await.0.expect("run");

    let path = bundle.to_str().expect("UTF-8");
    let first = noted(&[("NIX_SSL_CERT_FILE", path), ("SSL_CERT_FILE", path)]);
    let seen = std::fs::read_to_string(&runs).expect("runs");
    assert_eq!(seen, format!("{first}\n{}\n", noted(&[])));
    let json = std::fs::read_to_string(runner_json(dir.path())).expect("runner.json");
    assert!(!json.contains("cas.pem"), "{json}");
}

/// A loaded driver links in the plugin's own directory. The link that an
/// older heph made is neither moved nor deleted.
async fn a_loaded_driver_links_in_its_own_directory_and_leaves_the_old_link(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (env, _) = env_naming_store_paths(dir.path());
    fake_nix(dir.path());
    let (old, earlier) = an_earlier_root(dir.path());
    let name = old.file_name().expect("the address's hash");
    let new = dir.path().join("home/plugin-state/devenv/gcroots");
    let new = new.join(name);

    let loaded = linked(format, dir.path(), &env);
    let run = ran(driver(&loaded), dir.path(), None).await;
    let (_, declared, ..) = run.expect("run");
    let root = root_path(dir.path());
    assert_eq!(declared, [HostPath::new(&root).expect("path")]);
    assert_eq!(std::fs::read_link(&new).expect("link"), Path::new(&root));
    let still = std::fs::read_link(&old).expect("the old link");
    assert_eq!(still, Path::new(&earlier));

    // Without its link a run leaves nothing to rely on, and the last link holds.
    script(&dir.path().join("nix"), "exit 1");
    let failed = ran(driver(&loaded), dir.path(), None).await;
    failed.expect_err("nothing is rooted");
    assert!(!runner_json(dir.path()).exists());
    assert_eq!(std::fs::read_link(&new).expect("link"), Path::new(&root));
}
