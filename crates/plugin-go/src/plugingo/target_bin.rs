use crate::plugingo::addr_util::{
    LinkLibs, go_run_prelude, insert_go_link_config, insert_toolchain_config, link_libs,
    to_run_value,
};
use crate::plugingo::factors::{BuildMode, Factors};
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::TargetSpec;
use std::collections::{BTreeMap, HashMap};

/// Extra link configuration plumbed onto the `build` (binary) target from a
/// package's `provider_state(provider="go", link={...})`.
///
/// - `flags`: passed verbatim to `go tool link` (e.g. `-X main.version=...`).
/// - `deps`: target addresses staged into the link sandbox (hashed inputs) so
///   `flags` can reference their outputs.
/// - `runtime_deps`: target addresses that travel with the binary at run time
///   only (not hashed — they do not invalidate the link cache).
///
/// `deps`/`runtime_deps` are grouped: a plain list lands in the default group
/// (`""`), while a map lets the BUILD author name groups explicitly. The default
/// (empty) group is a plugin-controlled bucket emitted under the namespaced
/// `link_deps`/`link_runtime_deps` key; user-named groups are emitted verbatim,
/// keeping the userland dep-group namespace flat. The plugin's own groups are
/// `golibs`, `gomain`, `gosdk` and `link_deps*`, so a verbatim user group only
/// collides if it deliberately reuses one of those.
#[derive(Debug, Default, Clone)]
pub struct LinkConfig {
    pub flags: Vec<String>,
    pub deps: BTreeMap<String, Vec<String>>,
    pub runtime_deps: BTreeMap<String, Vec<String>>,
}

/// Map a link dep group name onto the target's dep-group key. The default
/// (empty) group is the plugin-controlled bucket and takes the namespaced
/// `prefix` (`link_deps`/`link_runtime_deps`); a user-named group is used
/// verbatim so authors own a flat namespace.
fn link_group_key(prefix: &str, group: &str) -> String {
    if group.is_empty() {
        prefix.to_string()
    } else {
        group.to_string()
    }
}

/// The plugin's own dep groups on a link target, which a user-named `link`
/// group may not reuse.
const RESERVED_LINK_GROUPS: &[&str] = &[
    crate::plugingo::addr_util::LINK_LIBS_DEP_GROUP,
    MAIN_DEP_GROUP,
    crate::plugingo::addr_util::GO_SDK_DEP_GROUP,
    "link_deps",
    "link_runtime_deps",
];

/// Refuse a user `link` group that would land on one of the plugin's groups.
///
/// Compared as the exec driver names their variables (ASCII uppercase, any
/// other byte `_`), so `GoLibs` and `go-libs` are refused too: they would
/// share `$SRC_GOLIBS`/`$LIST_SRC_GOLIBS` with the plugin's group. Reusing
/// `golibs` replaced the archives the importcfg pairs with its import paths,
/// and with as many entries as there were archives the link was skewed
/// without a word.
pub(crate) fn check_link_groups(link: &LinkConfig) -> anyhow::Result<()> {
    let env_key = |group: &str| -> String {
        group
            .chars()
            .map(|c| {
                let u = c.to_ascii_uppercase();
                if u.is_ascii_alphanumeric() { u } else { '_' }
            })
            .collect()
    };
    for (field, groups) in [("deps", &link.deps), ("runtime_deps", &link.runtime_deps)] {
        for group in groups.keys().filter(|g| !g.is_empty()) {
            if let Some(reserved) = RESERVED_LINK_GROUPS
                .iter()
                .find(|r| env_key(r) == env_key(group))
            {
                anyhow::bail!(
                    "go provider_state `link.{field}` group `{group}` is reserved: the go plugin \
                     uses `{reserved}` on every link. Rename the group"
                );
            }
        }
    }
    Ok(())
}

pub fn build_spec(
    addr: Addr,
    import_path: &str,
    factors: &Factors,
    // All transitive libs including own build_lib at index 0
    transitive_libs: &[(String, Addr)],
    link: &LinkConfig,
    go_version: &str,
) -> TargetSpec {
    let binary_name = import_path
        .rsplit('/')
        .next()
        .unwrap_or(import_path)
        .to_string();

    // Link flags = the variant's ldflags first, then any per-package `link`
    // provider_state flags (so a package can append/override).
    let mut link_flags = factors.ldflags.clone();
    link_flags.extend(link.flags.iter().cloned());

    // The main package is passed as a positional arg to the linker, not via
    // importcfg, so it gets a group of its own and stays out of `golibs`.
    let LinkLibs {
        mut deps,
        importcfg_script,
    } = link_libs(transitive_libs, Some(import_path), go_version);
    if let Some((_, main_addr)) = transitive_libs.iter().find(|(ip, _)| ip == import_path) {
        deps.insert(
            MAIN_DEP_GROUP.to_string(),
            Value::List(vec![Value::String(main_addr.format())]),
        );
    }

    let mut run = go_run_prelude(go_version);
    run.extend(importcfg_script);
    run.push(link_command(&binary_name, &link_flags, factors.buildmode));

    // Link deps from provider_state. The default (empty) group is the
    // plugin-controlled `link_deps` bucket, namespaced away from userland;
    // user-named groups land verbatim.
    for (group, addrs) in &link.deps {
        if addrs.is_empty() {
            continue;
        }
        deps.insert(
            link_group_key("link_deps", group),
            Value::List(addrs.iter().cloned().map(Value::String).collect()),
        );
    }

    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("run".to_string(), to_run_value(run));
    config.insert(
        "deps".to_string(),
        Value::Map(deps.into_iter().collect::<HashMap<_, _>>()),
    );
    // Runtime-only link deps: staged with the binary at run time, excluded from
    // the link's def hash (pluginexec excludes runtime_deps from the hash).
    let runtime_deps: HashMap<String, Value> = link
        .runtime_deps
        .iter()
        .filter(|(_, addrs)| !addrs.is_empty())
        .map(|(group, addrs)| {
            (
                link_group_key("link_runtime_deps", group),
                Value::List(addrs.iter().cloned().map(Value::String).collect()),
            )
        })
        .collect();
    if !runtime_deps.is_empty() {
        config.insert("runtime_deps".to_string(), Value::Map(runtime_deps));
    }
    insert_toolchain_config(&mut config, go_version);
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([(
            String::new(),
            Value::List(vec![Value::String(binary_name)]),
        )])),
    );
    insert_go_link_config(&mut config, factors);

    TargetSpec {
        addr,
        driver: crate::plugingo::listed::DRIVER_BASH.to_string(),
        config,
        ..Default::default()
    }
}

/// Dep group of the binary's main package archive, read as `$SRC_GOMAIN`.
const MAIN_DEP_GROUP: &str = "gomain";

fn link_command(binary_name: &str, link_flags: &[String], buildmode: BuildMode) -> String {
    // User link flags from provider_state, inserted verbatim before `-o`.
    let flags = if link_flags.is_empty() {
        String::new()
    } else {
        format!(" {}", link_flags.join(" "))
    };
    // The variant's buildmode, defaulting to `exe` — same as plain `go build`,
    // so on Linux the binary comes out statically linked with no PT_INTERP. It
    // must agree with whether the libs were compiled `-shared`
    // (`BuildMode::needs_shared`): a `-shared` archive cannot be linked into a
    // non-PIE executable, its asm relocations fail to resolve.
    let mode = buildmode.as_str();
    format!(
        "\"$GO\" tool link -importcfg \"$importcfg\" -buildmode={mode}{flags} -o {binary_name} \
         \"$SRC_{}\"",
        MAIN_DEP_GROUP.to_uppercase()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;

    /// Go version under test.
    const V: &str = crate::plugingo::toolchain::DEFAULT_GO_VERSION;

    fn run_str(spec: &TargetSpec) -> String {
        match spec.config.get("run").unwrap() {
            Value::String(s) => s.clone(),
            Value::List(v) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.as_str(),
                    _ => panic!("run entry not a string"),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => panic!("run not string or list"),
        }
    }

    fn test_factors() -> Factors {
        Factors {
            goos: "linux".into(),
            goarch: "amd64".into(),
            build_tags: vec![],
            ..Default::default()
        }
    }

    fn test_addr() -> Addr {
        Addr::new(PkgBuf::from("cmd"), "build".to_string(), Default::default())
    }

    fn lib_addr(pkg: &str) -> Addr {
        Addr::new(
            PkgBuf::from(pkg),
            "build_lib".to_string(),
            Default::default(),
        )
    }

    #[test]
    fn test_driver_is_bash() {
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &LinkConfig::default(),
            V,
        );
        assert_eq!(spec.driver, "bash");
    }

    #[test]
    fn test_binary_name_from_import_path() {
        let spec = build_spec(
            test_addr(),
            "example.com/myapp/cmd",
            &test_factors(),
            &[],
            &LinkConfig::default(),
            V,
        );
        let out = match spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        let files = match out.get("").unwrap() {
            Value::List(v) => v,
            _ => panic!(),
        };
        assert!(matches!(&files[0], Value::String(s) if s == "cmd"));
    }

    #[test]
    fn test_run_has_go_tool_link() {
        let libs = vec![
            ("example.com/cmd".to_string(), lib_addr("cmd")),
            ("fmt".to_string(), lib_addr("@heph/go/std/fmt")),
        ];
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &libs,
            &LinkConfig::default(),
            V,
        );
        let run = run_str(&spec);
        assert!(run.contains("tool link"));
        assert!(run.contains("importcfg"));
    }

    // heph used to hardcode `-buildmode=pie`, which on Linux emits a PT_INTERP
    // even with cgo off — the binary then fails to exec in a scratch image. The
    // default must be `exe`, what plain `go build` does.
    #[test]
    fn test_link_defaults_to_buildmode_exe() {
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &LinkConfig::default(),
            V,
        );
        let run = run_str(&spec);
        assert!(run.contains("-buildmode=exe"), "{run}");
        assert!(!run.contains("-buildmode=pie"), "{run}");
    }

    #[test]
    fn test_link_honors_the_pie_buildmode() {
        let factors = Factors {
            buildmode: BuildMode::Pie,
            ..test_factors()
        };
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &factors,
            &[],
            &LinkConfig::default(),
            V,
        );
        assert!(run_str(&spec).contains("-buildmode=pie"));
    }

    // The buildmode must precede the user's ldflags, so a variant can still pass
    // linker flags without them being swallowed by the mode argument.
    #[test]
    fn test_ldflags_follow_the_buildmode() {
        let factors = Factors {
            ldflags: vec!["-X".to_string(), "main.v=1".to_string()],
            ..test_factors()
        };
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &factors,
            &[],
            &LinkConfig::default(),
            V,
        );
        let run = run_str(&spec);
        assert!(run.contains("-buildmode=exe -X main.v=1 -o"), "{run}");
    }

    #[test]
    fn test_run_uses_hermetic_go() {
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &LinkConfig::default(),
            V,
        );
        let run = run_str(&spec);
        assert!(
            run.contains("\"$GO\""),
            "link script must invoke the hermetic \"$GO\": {run}"
        );
        assert!(
            run.contains(&format!(
                "$WORKSPACE_ROOT/{}",
                crate::plugingo::toolchain::staged_goroot(V)
            )),
            "GOROOT must point at the staged hermetic SDK: {run}"
        );
        assert!(
            !run.contains("TOOL_GO"),
            "must not use the host go tool: {run}"
        );
    }

    #[test]
    fn test_deps_include_hermetic_sdk() {
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &LinkConfig::default(),
            V,
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        assert!(
            deps.contains_key(crate::plugingo::addr_util::GO_SDK_DEP_GROUP),
            "bin link must dep on the hermetic SDK: {deps:?}"
        );
        assert!(
            !spec.config.contains_key("tools"),
            "no host tool should be referenced"
        );
    }

    #[test]
    fn test_env_pins_cgo_disabled() {
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &LinkConfig::default(),
            V,
        );
        let env = match spec.config.get("env").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected map"),
        };
        assert!(
            matches!(env.get("CGO_ENABLED"), Some(Value::String(s)) if s == "0"),
            "env must pin CGO_ENABLED=0 in the hashed map: {:?}",
            env.get("CGO_ENABLED")
        );
    }

    #[test]
    fn test_link_flags_threaded_into_link_command() {
        let link = LinkConfig {
            flags: vec!["-X main.version=1.2.3".to_string(), "-s".to_string()],
            ..Default::default()
        };
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &link,
            V,
        );
        let run = run_str(&spec);
        let link_line = run
            .lines()
            .find(|l| l.contains("tool link"))
            .expect("link line present");
        assert!(
            link_line.contains("-X main.version=1.2.3") && link_line.contains(" -s "),
            "link flags must be threaded into the link command: {link_line}"
        );
        let flags_pos = link_line.find("-X main.version").unwrap();
        let o_pos = link_line.find(" -o ").unwrap();
        assert!(flags_pos < o_pos, "flags must precede -o: {link_line}");
    }

    #[test]
    fn test_link_deps_added_to_deps_map() {
        let link = LinkConfig {
            deps: BTreeMap::from([(String::new(), vec!["//some:target".to_string()])]),
            ..Default::default()
        };
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &link,
            V,
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        let group = match deps.get("link_deps").expect("link_deps group present") {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        assert!(matches!(&group[0], Value::String(s) if s == "//some:target"));
    }

    #[test]
    fn test_link_deps_named_groups_are_verbatim() {
        // A user-named dep group lands under its own key verbatim, keeping the
        // userland namespace flat; the default (empty) group is the
        // plugin-controlled `link_deps` bucket.
        let link = LinkConfig {
            deps: BTreeMap::from([
                (String::new(), vec!["//d:default".to_string()]),
                ("assets".to_string(), vec!["//a:one".to_string()]),
            ]),
            ..Default::default()
        };
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &link,
            V,
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("expected deps map"),
        };
        let group = match deps.get("assets").expect("assets group present") {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        assert!(matches!(&group[0], Value::String(s) if s == "//a:one"));
        assert!(
            deps.contains_key("link_deps"),
            "default group uses the plugin-controlled link_deps key"
        );
    }

    #[test]
    fn test_link_runtime_deps_added_to_runtime_deps_map() {
        let link = LinkConfig {
            runtime_deps: BTreeMap::from([(String::new(), vec!["//some:rt".to_string()])]),
            ..Default::default()
        };
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &link,
            V,
        );
        let rdeps = match spec
            .config
            .get("runtime_deps")
            .expect("runtime_deps present")
        {
            Value::Map(m) => m,
            _ => panic!("expected runtime_deps map"),
        };
        let group = match rdeps
            .get("link_runtime_deps")
            .expect("link_runtime_deps group present")
        {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        assert!(matches!(&group[0], Value::String(s) if s == "//some:rt"));
    }

    #[test]
    fn test_link_runtime_deps_named_groups_are_verbatim() {
        let link = LinkConfig {
            runtime_deps: BTreeMap::from([("data".to_string(), vec!["//r:one".to_string()])]),
            ..Default::default()
        };
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &link,
            V,
        );
        let rdeps = match spec
            .config
            .get("runtime_deps")
            .expect("runtime_deps present")
        {
            Value::Map(m) => m,
            _ => panic!("expected runtime_deps map"),
        };
        let group = match rdeps.get("data").expect("data group present") {
            Value::List(v) => v,
            _ => panic!("expected list"),
        };
        assert!(matches!(&group[0], Value::String(s) if s == "//r:one"));
    }

    #[test]
    fn test_link_empty_omits_extra_keys() {
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &[],
            &LinkConfig::default(),
            V,
        );
        assert!(
            !spec.config.contains_key("runtime_deps"),
            "no runtime_deps key when link config empty"
        );
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!(),
        };
        assert!(
            !deps.contains_key("link_deps"),
            "no link_deps group when link config empty"
        );
    }

    #[test]
    fn test_run_self_not_in_importcfg() {
        // The main package is passed as a positional arg to the linker, not via importcfg.
        let libs = vec![
            ("example.com/cmd".to_string(), lib_addr("cmd")),
            ("fmt".to_string(), lib_addr("@heph/go/std/fmt")),
        ];
        let spec = build_spec(
            test_addr(),
            "example.com/cmd",
            &test_factors(),
            &libs,
            &LinkConfig::default(),
            V,
        );
        let libs = crate::plugingo::addr_util::link_importcfg_addrs(&spec);
        assert_eq!(
            libs.keys().collect::<Vec<_>>(),
            ["fmt"],
            "the importcfg names every lib but the main package"
        );
        let Some(Value::Map(deps)) = spec.config.get("deps") else {
            panic!("expected a deps map");
        };
        assert_eq!(
            deps.get(MAIN_DEP_GROUP),
            Some(&Value::List(vec![Value::String(lib_addr("cmd").format())])),
        );
        assert!(run_str(&spec).contains("\"$SRC_GOMAIN\""));
    }

    /// The exec driver exports `$SRC_<G>` and `$LIST_SRC_<G>` per dep group,
    /// so the number of groups is what the link's environment grows with. A
    /// link of thousands of packages once reached ~1 MB of environment and
    /// failed to spawn with `E2BIG`.
    #[test]
    fn dep_groups_do_not_grow_with_the_libs() {
        let groups = |n: usize| {
            let mut libs = vec![("example.com/cmd".to_string(), lib_addr("cmd"))];
            libs.extend(
                (0..n).map(|i| (format!("example.com/pkg{i}"), lib_addr(&format!("pkg{i}")))),
            );
            let spec = build_spec(
                test_addr(),
                "example.com/cmd",
                &test_factors(),
                &libs,
                &LinkConfig::default(),
                V,
            );
            match spec.config.get("deps") {
                Some(Value::Map(m)) => m.keys().cloned().collect::<std::collections::BTreeSet<_>>(),
                other => panic!("expected a deps map: {other:?}"),
            }
        };
        assert_eq!(groups(1), groups(5000));
    }
}
