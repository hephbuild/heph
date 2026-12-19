use crate::plugingo::driver_link::{LinkMain, LinkParams, build_link_spec};
use crate::plugingo::factors::Factors;
use hmodel::htaddr::Addr;
use hplugin::provider::TargetSpec;
use std::collections::BTreeMap;

/// Extra link configuration plumbed onto the `build` (binary) target from a
/// package's `provider_state(provider="go", link={...})`.
///
/// - `flags`: passed to `go tool link` after the variant's `ldflags`, one entry
///   per argument (e.g. `["-X", "main.version=${read://pkg:version}"]`).
/// - `deps`: target addresses staged into the link sandbox (hashed inputs).
///
/// `deps` is grouped: a plain list lands in the default group (`""`), while a
/// map lets the BUILD author name groups explicitly. The default group is
/// emitted under the plugin's `link_deps` key; user-named groups are emitted
/// verbatim, and one that lands on a plugin group is refused
/// ([`crate::plugingo::driver_link::check_link_group`]).
#[derive(Debug, Default, Clone)]
pub struct LinkConfig {
    pub flags: Vec<String>,
    pub deps: BTreeMap<String, Vec<String>>,
}

/// Refuse a race binary (`build@race=1`) for a `goos` other than darwin.
///
/// Race binaries are macOS-only for now (a user decision). Off darwin,
/// `runtime/race` is a cgo package, so the binary link would need cgo and the C
/// toolchain, which only the `test_race`/`xtest_race` targets are wired for. An
/// ordinary build, and a darwin race build, pass.
pub fn check_race_binary(addr: &Addr, factors: &Factors) -> anyhow::Result<()> {
    anyhow::ensure!(
        !factors.race || factors.goos == "darwin",
        "{}: a race binary is supported on macOS only for now (this build's goos \
         is `{}`); for race testing use the `test_race`/`xtest_race` target",
        addr.format(),
        factors.goos
    );
    Ok(())
}

/// The `go.link` spec of a `main` package's binary.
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

    build_link_spec(LinkParams {
        addr,
        factors,
        go_version,
        main: LinkMain::Binary {
            import_path,
            binary_name,
        },
        libs: transitive_libs,
        link_flags: &link.flags,
        link_deps: &link.deps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugingo::addr_util::import_path_to_dep_group;
    use crate::plugingo::factors::BuildMode;
    use hcore::htvalue::Value;
    use hmodel::htpkg::PkgBuf;

    /// Go version under test.
    const V: &str = crate::plugingo::toolchain::DEFAULT_GO_VERSION;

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

    /// The main package's own lib plus `fmt`, as the provider passes them.
    fn libs() -> Vec<(String, Addr)> {
        vec![
            ("example.com/cmd".to_string(), lib_addr("cmd")),
            ("fmt".to_string(), lib_addr("@heph/go/std/fmt")),
        ]
    }

    fn spec_with(factors: &Factors, link: &LinkConfig) -> TargetSpec {
        build_spec(test_addr(), "example.com/cmd", factors, &libs(), link, V)
    }

    fn spec() -> TargetSpec {
        spec_with(&test_factors(), &LinkConfig::default())
    }

    fn strs(spec: &TargetSpec, key: &str) -> Vec<String> {
        match spec.config.get(key) {
            Some(Value::List(v)) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("{key} entry not a string: {other:?}"),
                })
                .collect(),
            other => panic!("{key} not a list: {other:?}"),
        }
    }

    fn str_of(spec: &TargetSpec, key: &str) -> String {
        match spec.config.get(key) {
            Some(Value::String(s)) => s.clone(),
            other => panic!("{key} not a string: {other:?}"),
        }
    }

    fn deps(spec: &TargetSpec) -> &std::collections::HashMap<String, Value> {
        match spec.config.get("deps") {
            Some(Value::Map(m)) => m,
            other => panic!("expected deps map: {other:?}"),
        }
    }

    fn group(spec: &TargetSpec, name: &str) -> Vec<String> {
        match deps(spec).get(name) {
            Some(Value::List(v)) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("dep not a string: {other:?}"),
                })
                .collect(),
            other => panic!("group {name}: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_binary_link_is_a_go_link_the_driver_parses() {
        let spec = spec();
        assert_eq!(spec.driver, crate::plugingo::listed::DRIVER_LINK);
        crate::plugingo::driver_link::parse_for_test(spec)
            .await
            .expect("the go.link driver parses the spec the provider builds");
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
        assert_eq!(
            out.get(""),
            Some(&Value::List(vec![Value::String("cmd".to_string())]))
        );
    }

    /// The main package is the link's positional argument, so it stays out of
    /// the importcfg (`import_paths`) but keeps its lib group, which is where
    /// the driver finds its archive.
    #[test]
    fn the_main_package_keeps_its_group_but_not_an_importcfg_entry() {
        let spec = spec();
        assert_eq!(str_of(&spec, "main_import_path"), "example.com/cmd");
        assert_eq!(strs(&spec, "import_paths"), vec!["fmt".to_string()]);
        assert_eq!(
            group(&spec, &import_path_to_dep_group("example.com/cmd")),
            vec!["//cmd:build_lib|a".to_string()]
        );
        assert_eq!(
            group(&spec, &import_path_to_dep_group("fmt")),
            vec!["//@heph/go/std/fmt:build_lib|a".to_string()]
        );
    }

    // heph used to hardcode `-buildmode=pie`, which on Linux emits a PT_INTERP
    // even with cgo off — the binary then fails to exec in a scratch image. The
    // default must be `exe`, what plain `go build` does.
    #[test]
    fn test_link_defaults_to_buildmode_exe() {
        assert_eq!(str_of(&spec(), "buildmode"), "exe");
    }

    #[test]
    fn test_link_honors_the_pie_buildmode() {
        let factors = Factors {
            buildmode: BuildMode::Pie,
            ..test_factors()
        };
        assert_eq!(
            str_of(&spec_with(&factors, &LinkConfig::default()), "buildmode"),
            "pie"
        );
    }

    /// The variant's ldflags come first, then the package's link flags, each
    /// entry one argument as written.
    #[test]
    fn variant_ldflags_then_link_flags() {
        let factors = Factors {
            ldflags: vec!["-X".to_string(), "main.v=1".to_string()],
            ..test_factors()
        };
        let link = LinkConfig {
            flags: vec![
                "-X".to_string(),
                "main.version=${read://ver:v}".to_string(),
                "-s".to_string(),
            ],
            ..Default::default()
        };
        assert_eq!(
            strs(&spec_with(&factors, &link), "flags"),
            ["-X", "main.v=1", "-X", "main.version=${read://ver:v}", "-s"]
        );
    }

    /// A race binary links with `-race`, since every archive under it is
    /// instrumented; an ordinary one does not. Neither is a test binary.
    #[test]
    fn a_race_binary_links_with_race_and_is_not_a_test() {
        for race in [true, false] {
            let factors = Factors {
                goos: "darwin".into(),
                goarch: "arm64".into(),
                race,
                ..Default::default()
            };
            let spec = spec_with(&factors, &LinkConfig::default());
            assert!(
                !spec.config.contains_key("test_binary"),
                "{:?}",
                spec.config
            );
            assert_eq!(
                spec.config.get("race"),
                race.then_some(&Value::Bool(true)),
                "race={race}: {:?}",
                spec.config
            );
        }
    }

    /// Race binaries are macOS-only for now: off darwin one is refused, naming
    /// the target; an ordinary build and a darwin race build pass.
    #[test]
    fn a_race_binary_is_refused_off_darwin() {
        let race = |goos: &str| Factors {
            goos: goos.into(),
            race: true,
            ..test_factors()
        };
        let err = check_race_binary(&test_addr(), &race("linux"))
            .expect_err("a linux race binary must be refused")
            .to_string();
        assert!(err.contains(&test_addr().format()), "{err}");
        assert!(err.contains("macOS only"), "{err}");
        check_race_binary(&test_addr(), &race("darwin")).expect("darwin race binary");
        check_race_binary(&test_addr(), &test_factors()).expect("ordinary linux binary");
    }

    #[tokio::test]
    async fn the_binary_link_stages_its_toolchain_as_the_tool_go() {
        let spec = spec();
        assert_eq!(str_of(&spec, "go_version"), V);
        let def = crate::plugingo::driver_link::parse_for_test(spec)
            .await
            .expect("parse");
        crate::plugingo::toolchain::tests::assert_declares_toolchain_tool(
            &def,
            &crate::plugingo::toolchain::toolchain_addr(V).format(),
        );
    }

    #[test]
    fn test_link_deps_named_groups_are_verbatim() {
        // A user-named dep group lands under its own key verbatim; the default
        // (empty) group is the plugin-controlled `link_deps` bucket.
        let link = LinkConfig {
            deps: BTreeMap::from([
                (String::new(), vec!["//d:default".to_string()]),
                ("assets".to_string(), vec!["//a:one".to_string()]),
            ]),
            ..Default::default()
        };
        let spec = spec_with(&test_factors(), &link);
        assert_eq!(group(&spec, "assets"), vec!["//a:one".to_string()]);
        assert_eq!(group(&spec, "link_deps"), vec!["//d:default".to_string()]);
    }

    #[test]
    fn test_link_empty_omits_extra_keys() {
        let spec = spec();
        assert!(
            !deps(&spec).contains_key("link_deps"),
            "no link_deps group when link config empty"
        );
        assert!(!spec.config.contains_key("runtime_deps"));
    }
}
