//! The driver as heph has it over the plugin interface, with the same
//! stand-ins for `devenv`, `nix` and the store as the driver's own tests.

use super::log_tests::{fake, faked, parse, run_mode, script};
use super::root_tests::{an_earlier_root, env_naming_store_paths, fake_nix, root_path};
use super::*;
use plugin_testkit::{Loaded, Plugin, same};

/// [`fake`] as the plugin has it, loaded.
fn linked(dir: &Path, body: &str) -> Loaded {
    let (fakes, body) = (dir.to_owned(), body.to_owned());
    let loaded = plugin_testkit::loaded("devenv", dir, &dir.join("home"), move |cx| {
        let driver = Driver::new(&cx.state_dir);
        let driver = faked(driver, &fakes, &body);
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
#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_driver_answers_as_the_driver_itself() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (env, _) = env_naming_store_paths(dir.path());
    fake_nix(dir.path());
    for (body, passes) in [
        (format!("echo building >&2\n{env}"), true),
        ("echo 'no such attribute' >&2\nexit 3".to_owned(), false),
    ] {
        let here = fake(dir.path(), &body);
        let loaded = linked(dir.path(), &body);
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

/// A loaded driver links in the plugin's own directory. The link that an
/// older heph made is neither moved nor deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_driver_links_in_its_own_directory_and_leaves_the_old_link() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (env, _) = env_naming_store_paths(dir.path());
    fake_nix(dir.path());
    let (old, earlier) = an_earlier_root(dir.path());
    let name = old.file_name().expect("the address's hash");
    let new = dir.path().join("home/plugin-state/devenv/gcroots");
    let new = new.join(name);

    let loaded = linked(dir.path(), &env);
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
