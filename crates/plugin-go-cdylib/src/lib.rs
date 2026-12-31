//! The go plugin as a loadable library: its provider, its drivers and its
//! `heph.go.*` functions.
//!
//! Settings are the plugin's `options:`. Nothing is read from the environment.

use hplugin_go::plugingo::{self, Provider, runner::read_runner_option};
use hwalk::CachedWalker;
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use std::path::Path;
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build));

/// The option that names the file a walk is cached in.
const WALK_DB: &str = "walk_db";

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let mut options = cx.options;
    if !options.contains_key(WALK_DB) {
        remove_old_walk_db(&cx.state_dir);
    }
    // This library's own option: the provider refuses one it does not know.
    let walk_db = hplugin::config::decode_opt(&options, "go", WALK_DB)?
        .unwrap_or_else(|| cx.state_dir.join("fswalk.db"));
    options.remove(WALK_DB);
    // The environment every Go *tool* runs in: `go list`, `go tool compile`,
    // `heph-govet`, `gofmt`. A target address producing a `runner.json`, or the
    // literal "local" (the default) to spawn on the host. It configures the
    // drivers, not package discovery.
    //
    // It is NOT the runner for generated *test* targets. A test is an exec/bash
    // target, and it takes its runner from `provider_state(provider = "go",
    // test = {"runner": ...})`, falling back to the exec/bash driver's own
    // `runner:` option. The two are separate because a build needs the
    // environment of the compiler, and a test often needs that of the runtime.
    let drivers = plugingo::managed_drivers(read_runner_option(&options)?);
    let walker = Arc::new(CachedWalker::open(&walk_db));
    let provider = Provider::from_options(cx.workspace_root, &cx.walk_ignore, &options, walker)?;
    let mut plugin = Plugin::new();
    for function in provider.functions() {
        plugin = plugin.function(function);
    }
    for driver in drivers {
        plugin = plugin.driver(driver.into());
    }
    Ok(plugin.provider(Arc::new(provider)))
}

/// The file in heph's home where an older heph caches a walk.
const OLD_WALK_DB: &str = "heph-plugin-go-fswalk.db";

/// Removes the walk cache of an older heph, which this version does not read.
/// `state_dir` is the plugin's own directory, `<home>/plugin-state/<name>`. With
/// any other path the home is unknown, and nothing is removed.
///
/// An older heph that is using the file keeps it open, and at worst walks
/// without a cache. The database is removed last: if a removal stops halfway,
/// the next one still finds the database, and so the files left behind.
fn remove_old_walk_db(state_dir: &Path) {
    let Some(all) = state_dir.parent().filter(|p| p.ends_with("plugin-state")) else {
        return;
    };
    let Some(home) = all.parent() else {
        return;
    };
    let db = home.join(OLD_WALK_DB);
    if db.symlink_metadata().is_err() {
        return;
    }
    for suffix in ["-wal", "-shm", ""] {
        let file = home.join(format!("{OLD_WALK_DB}{suffix}"));
        match std::fs::remove_file(&file) {
            Ok(()) => tracing::debug!(file = %file.display(), "removed the old walk cache"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::debug!(file = %file.display(), %err, "the old walk cache stays");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hplugin::provider::ListPackagesRequest;
    use plugin_testkit::{Load, load, loaded_with, parts_with};
    use std::fs;

    const OLD: [&str; 3] = [
        "heph-plugin-go-fswalk.db",
        "heph-plugin-go-fswalk.db-wal",
        "heph-plugin-go-fswalk.db-shm",
    ];

    /// The plugin loaded, with `options` besides `gotool`.
    fn load_go(home: &Path, options: &[(&str, &Path)]) -> anyhow::Result<()> {
        let mut load = Load {
            ..load("go", home, home)
        };
        load.options.insert("gotool".into(), "host".into());
        for (name, path) in options {
            let path = path.to_str().expect("a UTF-8 path");
            load.options.insert((*name).into(), path.into());
        }
        loaded_with(load, build).map(drop)
    }

    /// The plugin cannot be built without `gotool`. Its component kinds do not
    /// depend on the value.
    #[tokio::test]
    async fn its_release_manifest_is_true() {
        let options = [("gotool", "host")];
        plugin_testkit::release_manifest::<HephPlugin>(env!("CARGO_MANIFEST_DIR"), &options)
            .expect("true");
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().into_string().expect("UTF-8"))
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn the_old_walk_cache_goes_and_nothing_else() {
        let home = tempfile::tempdir().expect("tempdir");
        let keep = [
            "fswalk.db",
            "fswalk.db-wal",
            "heph-plugin-go-fswalk.db.bak",
            "heph-plugin-go-fswalk.db2",
            "x-heph-plugin-go-fswalk.db",
        ];
        for name in OLD.iter().chain(&keep) {
            fs::write(home.path().join(name), name).expect("write");
        }
        let state = home.path().join("plugin-state/go");
        fs::create_dir_all(&state).expect("mkdir");
        fs::write(state.join(OLD[0]), "not in the home").expect("write");

        load_go(home.path(), &[]).expect("loads");
        let mut left = keep.to_vec();
        left.push("plugin-state");
        left.sort_unstable();
        assert_eq!(files(home.path()), left);
        assert!(state.join(OLD[0]).exists());

        load_go(home.path(), &[]).expect("loads with nothing to remove");
        assert_eq!(files(home.path()), left);
    }

    /// The file that a user names in `walk_db` may be the old cache itself.
    #[tokio::test]
    async fn a_named_walk_db_leaves_the_old_one() {
        let home = tempfile::tempdir().expect("tempdir");
        for name in OLD {
            fs::write(home.path().join(name), name).expect("write");
        }
        load_go(home.path(), &[(WALK_DB, &home.path().join(OLD[0]))]).expect("loads");
        for name in OLD {
            assert!(home.path().join(name).exists(), "{name}");
        }
    }

    /// The plugin's walk skips what heph's walks skip, by path and by pattern.
    #[tokio::test]
    async fn the_plugin_walks_where_heph_does() {
        let home = tempfile::tempdir().expect("tempdir");
        let ws = tempfile::tempdir().expect("tempdir");
        for dir in ["kept", "by_path", "by_pattern"] {
            fs::create_dir(ws.path().join(dir)).expect("mkdir");
        }
        fs::write(ws.path().join("go.mod"), "module example.com/x\n").expect("write");
        let mut load = Load {
            skip_dirs: vec![ws.path().join("by_path")],
            skip_globs: vec!["by_pattern/**".to_owned()],
            ..load("go", ws.path(), home.path())
        };
        load.options.insert("gotool".into(), "host".into());
        let parts = parts_with(load, build).expect("loads");
        let provider = parts.provider.expect("a provider");
        let request = ListPackagesRequest { prefix: "".into() };
        let token = StdCancellationToken::new();
        let packages = provider.list_packages(request, &token).await.expect("list");
        let mut packages: Vec<_> = packages
            .map(|p| p.expect("a package").pkg.to_string())
            .collect();
        packages.sort_unstable();
        assert_eq!(packages, ["", "kept"]);
    }

    #[test]
    fn only_a_plugins_own_directory_says_where_the_home_is() {
        let home = tempfile::tempdir().expect("tempdir");
        let db = home.path().join(OLD[0]);
        fs::write(&db, "").expect("write");
        for state in ["elsewhere/go", "go", "my-plugin-state/go"] {
            remove_old_walk_db(&home.path().join(state));
            assert!(db.exists(), "{state}");
        }
        remove_old_walk_db(Path::new("/"));
        remove_old_walk_db(Path::new(""));
        remove_old_walk_db(&home.path().join("plugin-state/go"));
        assert!(!db.exists());
    }

    /// A removal that fails is no error. It leaves the database, which a later
    /// removal needs to find the rest.
    #[tokio::test]
    async fn an_old_walk_cache_that_cannot_go_is_no_error() {
        let home = tempfile::tempdir().expect("tempdir");
        fs::write(home.path().join(OLD[0]), "").expect("write");
        fs::create_dir(home.path().join(OLD[1])).expect("mkdir");
        load_go(home.path(), &[]).expect("loads");
        assert!(home.path().join(OLD[0]).exists());

        fs::remove_dir(home.path().join(OLD[1])).expect("rmdir");
        load_go(home.path(), &[]).expect("loads");
        assert!(!home.path().join(OLD[0]).exists());
    }

    /// An older heph that is running in the same home still walks correctly,
    /// before and after the workspace changes. So does one that starts later.
    #[tokio::test]
    async fn an_older_heph_at_work_only_loses_its_cache() {
        let home = tempfile::tempdir().expect("tempdir");
        let ws = tempfile::tempdir().expect("tempdir");
        let names = |walker: &CachedWalker| -> Vec<String> {
            let listing = walker.read_dir(ws.path()).expect("read_dir");
            listing.entries.iter().map(|e| e.name.to_string()).collect()
        };
        fs::write(ws.path().join("a"), "").expect("write");
        let db = home.path().join(OLD[0]);
        let at_work = CachedWalker::open(&db);
        assert_eq!(names(&at_work), ["a"]);
        assert!(db.exists(), "the walk is cached there");

        load_go(home.path(), &[]).expect("loads");
        assert!(!db.exists());
        assert_eq!(names(&at_work), ["a"]);
        fs::write(ws.path().join("b"), "").expect("write");
        assert_eq!(names(&at_work), ["a", "b"]);

        let next = CachedWalker::open(&db);
        assert_eq!(names(&next), ["a", "b"]);
        drop(at_work);
        assert_eq!(names(&CachedWalker::open(&db)), ["a", "b"]);
    }
}
