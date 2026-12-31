//! What the hosts below a plugin mean for it: when remote cache writes are off.

use super::*;

/// Runs any plugin, and is one of these hosts, given by their full names. The
/// first is a builtin's, `top.s`. Each other host comes with its plugin when that
/// loads.
struct Host(Arc<[&'static str]>);

impl PluginHost for Host {
    fn check_requires(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
        Ok(())
    }
    fn components(&self) -> &[ComponentKind] {
        &[
            Drivers,
            Functions,
            ComponentKind::Runners,
            ComponentKind::Hosts,
        ]
    }
    fn requires_summary(&self) -> String {
        "anything".to_owned()
    }
    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        let mut parts = echo()(&source)?;
        for name in self.0.iter() {
            if let Some((plugin, local)) = name.split_once('.')
                && plugin == init.name
            {
                parts.hosts.push(HostDef {
                    local: local.to_owned(),
                    host: Arc::new(Self(Arc::clone(&self.0))),
                });
            }
        }
        Ok(parts)
    }
}

fn engine(all: &[&'static str]) -> Fixture {
    let mut f = fixture(vec![]);
    let parts = PluginParts {
        hosts: vec![HostDef {
            local: "s".to_owned(),
            host: Arc::new(Host(all.into())),
        }],
        ..Default::default()
    };
    let registered = f.engine.register_plugin("top", |_| Ok(parts));
    registered.expect("register a builtin");
    f
}

/// Plugin `name` with `kind` on host `h`, from a `local` asset or a pinned one.
fn plugin(name: &str, kind: &str, h: &str, local: bool, keeps: bool) -> PendingPlugin {
    let lib = match local {
        true => json!([{"local": "lib"}]),
        false => json!([{"url": "https://h/lib", "checksum": SUM}]),
    };
    with_assets(name, kind, h, json!({"lib": lib}), keeps)
}

/// Plugin `name` with `kind` on host `h`, all of it from the asset `lib`.
fn with_assets(
    name: &str,
    kind: &str,
    h: &str,
    assets: serde_json::Value,
    keeps: bool,
) -> PendingPlugin {
    let mut m = json!({
        "manifest": 1, "name": name, "version": "1.0.0", "host": host(h),
        "entries": {}, "assets": assets
    });
    m["entries"][kind] = json!("lib");
    let manifest = parse_manifest_bytes(m.to_string().as_bytes(), SRC, ManifestOrigin::Path);
    PendingPlugin {
        base: ManifestBase::Path("/w/p.json".into()),
        remote_cache_writes: keeps,
        ..pending(manifest.expect("manifest"))
    }
}

fn load(f: &mut Fixture, plugins: Vec<PendingPlugin>) {
    let platform = Platform::new("linux", "amd64");
    let loaded = (f.engine).load_manifest_plugins(plugins, &platform, &CountingFetch::default());
    loaded.expect("loaded");
}

/// `guest` runs on `up.h`, whose plugin runs on `mid.h`, whose plugin runs on
/// `top.s`. Each plugin that is local keeps writes off, until its own entry says
/// otherwise.
#[test]
fn a_local_host_turns_remote_writes_off() {
    const RELEASED: (bool, bool) = (false, false);
    const LOCAL: (bool, bool) = (true, false);
    const KEEPS: (bool, bool) = (true, true);
    let own = "plugin \"guest\" provides drivers or runners and has a local asset, which no cache \
               key covers; set remote_cache_writes: true on its plugins entry to keep them";
    let host = |of: &str| {
        format!(
            "plugin \"guest\" runs on \"{of}.h\", and plugin \"{of}\" has a local asset, which \
             no cache key covers; set remote_cache_writes: true on the entry of \"{of}\" to keep \
             them"
        )
    };
    let after = ". What is made with a local host stays in the local cache, also after a change \
                 back to the released one";
    let (mid_off, up_off) = (host("mid"), host("up"));
    for (kind, guest, up, mid, want) in [
        ("drivers", RELEASED, RELEASED, RELEASED, None),
        ("drivers", LOCAL, RELEASED, RELEASED, Some(own.to_owned())),
        ("drivers", KEEPS, RELEASED, RELEASED, None),
        (
            "drivers",
            RELEASED,
            LOCAL,
            RELEASED,
            Some(format!("{up_off}{after}")),
        ),
        ("drivers", RELEASED, KEEPS, RELEASED, None),
        (
            "drivers",
            RELEASED,
            RELEASED,
            LOCAL,
            Some(format!("{mid_off}{after}")),
        ),
        ("drivers", RELEASED, RELEASED, KEEPS, None),
        // The opt-in of one plugin does not cover another.
        (
            "drivers",
            KEEPS,
            LOCAL,
            KEEPS,
            Some(format!("{up_off}{after}")),
        ),
        ("drivers", LOCAL, KEEPS, KEEPS, Some(own.to_owned())),
        (
            "drivers",
            KEEPS,
            KEEPS,
            LOCAL,
            Some(format!("{mid_off}{after}")),
        ),
        ("drivers", KEEPS, KEEPS, KEEPS, None),
        (
            "drivers",
            LOCAL,
            LOCAL,
            LOCAL,
            Some(format!("{own}. Also, {mid_off}. Also, {up_off}{after}")),
        ),
        ("functions", LOCAL, LOCAL, LOCAL, None),
    ] {
        let mut f = engine(&["top.s", "mid.h", "up.h"]);
        let plugins = vec![
            plugin("guest", kind, "up.h", guest.0, guest.1),
            plugin("up", "hosts", "mid.h", up.0, up.1),
            plugin("mid", "hosts", "top.s", mid.0, mid.1),
        ];
        load(&mut f, plugins);
        let want = want.map(|why| format!("remote cache writes are off: {why}"));
        assert_eq!(
            f.engine.remote_caches.uploads_off(),
            want.as_deref(),
            "{kind} {guest:?} {up:?} {mid:?}"
        );
    }
}

/// A plugin can read any asset of its own while it runs. So one `local` asset
/// beside released code counts as local code does, for a plugin with drivers,
/// with runners or with a host. An asset does not count where this platform
/// selects a released variant of it.
#[test]
fn any_local_asset_turns_remote_writes_off() {
    let beside = |more: serde_json::Value| json!({"lib": [{"url": "https://h/lib", "checksum": SUM}], "more": more});
    let local = beside(json!([{"local": "engine.bin"}]));
    let elsewhere = beside(json!([
        {"local": "engine.bin", "os": "darwin", "arch": "arm64"},
        {"url": "https://h/engine.bin", "checksum": SUM, "os": "linux", "arch": "amd64"},
    ]));
    for (kind, assets, keeps, off) in [
        ("drivers", &local, false, true),
        ("runners", &local, false, true),
        ("hosts", &local, false, true),
        ("functions", &local, false, false),
        ("drivers", &local, true, false),
        ("hosts", &local, true, false),
        ("drivers", &elsewhere, false, false),
        ("hosts", &elsewhere, false, false),
    ] {
        let mut f = engine(&["top.s", "mid.h"]);
        // A host alone makes nothing: its guest does.
        let brings = kind == "hosts";
        let name = if brings { "mid" } else { "plain" };
        let mut plugins = vec![with_assets(name, kind, "top.s", assets.clone(), keeps)];
        if brings {
            plugins.push(plugin("guest", "drivers", "mid.h", false, false));
        }
        load(&mut f, plugins);
        let why = f.engine.remote_caches.uploads_off();
        let names = |why: &str| why.contains(&format!("plugin {name:?} "));
        assert_eq!(
            why.map(names),
            off.then_some(true),
            "{kind} {assets} {keeps}: {why:?}"
        );
    }
}
