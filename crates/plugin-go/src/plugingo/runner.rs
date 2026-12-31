//! Exec-runner plumbing shared by the Go drivers.
//!
//! Every Go driver runs a tool: `go list`, `go tool compile`, `gofmt` or
//! `heph-govet`. Each can run it inside an environment that a runner target
//! describes, rather than directly on the host. The code for that is the same in
//! all of them, so it is here once.
//!
//! It follows the same rules as the exec driver:
//!
//! - The runner is a **hash dep** (`hashed: true, runtime: false`). Its hashout
//!   is part of the consumer's `hashin`, so a changed environment changes the
//!   key of the compile. Nothing about it enters the sandbox, so the runner
//!   target's own tools and env cannot leak into the inputs of a Go target.
//! - The address is **not** in the driver's def hash. `hash_deps` are tracked
//!   through their hashout alone (see
//!   `test_parse_hash_deps_excluded_from_def_hash` in the exec driver). So two
//!   runner targets that describe the same environment share cache entries, and
//!   a workspace without a runner keeps the keys it has.
//! - `"local"` is the explicit opt-out. A package overrides a workspace-wide
//!   default with it, and needs no second option.

use hmodel::htpkg::PkgBuf;
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin};
use hplugin::driver::{RunRequest, TargetAddr};
use std::collections::BTreeMap;

/// The `origin_id` a Go driver's runner input carries. Distinct from any dep
/// group, so it is never routed into the tool's inputs.
pub(crate) const RUNNER_ORIGIN: &str = "runner";

/// Resolve a driver's `runner` spec field into the address to run under and the
/// input that puts it in the cache key.
///
/// `None` for an absent field or the literal `"local"`.
pub(crate) fn parse_runner(
    raw: &str,
    pkg: &PkgBuf,
) -> anyhow::Result<(Option<TargetAddr>, Option<Input>)> {
    if raw.is_empty() || raw == "local" {
        return Ok((None, None));
    }
    let target = TargetAddr::parse(raw, pkg).map_err(|e| {
        anyhow::anyhow!(
            "`runner` must be a target address producing a runner.json, or the literal \
             \"local\"; got {raw:?}: {e}"
        )
    })?;
    let input = Input {
        dep_name: String::new(),
        r#ref: target.clone(),
        mode: InputMode::Standard,
        origin_id: RUNNER_ORIGIN.to_string(),
        annotations: BTreeMap::new(),
        hashed: true,
        runtime: false,
        origin: InputOrigin::Runner,
    };
    Ok((Some(target), Some(input)))
}

/// Resolve the runner for one target: the spec's own `runner` field when it
/// names one, otherwise the driver-wide default from the plugin's `runner:`
/// option in the config yaml.
///
/// `"local"` means "spawn on the host" at either level. A spec that says it
/// overrides the default, so one target can opt out of a workspace-wide setting.
pub(crate) fn parse_runner_with_default(
    raw: &str,
    default: Option<&str>,
    pkg: &PkgBuf,
) -> anyhow::Result<(Option<TargetAddr>, Option<Input>)> {
    let effective = if raw.is_empty() {
        default.unwrap_or_default()
    } else {
        raw
    };
    parse_runner(effective, pkg)
}

/// Read the plugin's `runner` option from the config-yaml `options:` map. It
/// names the environment that every Go tool runs in.
///
/// The option is **not** consumed, because the provider reads the same key.
/// The `go_*` driver targets take the runner as a driver default. The bash
/// targets (the std install, the thirdparty download) take it as a spec field.
/// Both are required: see `Config::runner`.
///
/// This is a separate function so that a test covers the config key itself. The
/// provider's `deny_unknown` catches a misspelling, but not a *mismatch* between
/// this key and the provider's. A mismatch would run the bash targets in the
/// environment and the compile drivers on the host, which is the object-version
/// failure that `Config::runner` describes.
pub fn read_runner_option(options: &hplugin::config::Options) -> anyhow::Result<Option<String>> {
    Ok(hplugin::config::decode_opt::<String>(options, "go", "runner")?.filter(|r| !r.is_empty()))
}

/// The runner to spawn this driver's tool under, in the run `req`.
pub(crate) fn runner_ref<'a>(
    req: &RunRequest<'a, '_>,
    runner: Option<&'a TargetAddr>,
) -> hexecrunner::RunnerRef<'a> {
    match runner {
        // Pass the whole address, with any `|group`: the host refuses a runner
        // that names a group.
        Some(t) => hexecrunner::RunnerRef::target(req.run_id, t),
        None => hexecrunner::RunnerRef::local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg() -> PkgBuf {
        PkgBuf::from("some/pkg")
    }

    #[test]
    fn absent_and_local_both_mean_no_runner() {
        for raw in ["", "local"] {
            let (target, input) = parse_runner(raw, &pkg()).expect("parse");
            assert!(target.is_none(), "{raw:?}");
            assert!(input.is_none(), "{raw:?}");
        }
    }

    /// The runner is hashed, so it is part of the cache key. It is not a runtime
    /// input, so it never reaches the sandbox and its transitives never merge
    /// into the Go target's.
    #[test]
    fn a_runner_is_a_hash_dep() {
        let (target, input) = parse_runner("//tools/devenv:runner", &pkg()).expect("parse");
        assert_eq!(
            target.expect("target").r#ref.format(),
            "//tools/devenv:runner"
        );
        let input = input.expect("input");
        assert!(input.hashed);
        assert!(!input.runtime);
        assert_eq!(input.origin_id, RUNNER_ORIGIN);
    }

    /// A runner address is relative to the target's own package, like every other
    /// address in a driver spec.
    #[test]
    fn a_relative_address_resolves_against_the_package() {
        let (target, _) = parse_runner(":runner", &pkg()).expect("parse");
        assert_eq!(target.expect("target").r#ref.format(), "//some/pkg:runner");
    }

    /// The driver-wide default applies only where the spec names no runner.
    #[test]
    fn the_default_fills_in_for_a_spec_that_names_no_runner() {
        let (target, input) =
            parse_runner_with_default("", Some("//tools/devenv:runner"), &pkg()).expect("parse");
        assert_eq!(
            target.expect("target").r#ref.format(),
            "//tools/devenv:runner"
        );
        assert!(input.expect("input").hashed);
    }

    /// The spec overrides the default, so a hand-written Go target can name an
    /// environment other than the workspace-wide one.
    #[test]
    fn a_spec_runner_beats_the_default() {
        let (target, _) = parse_runner_with_default(":own", Some("//tools/devenv:runner"), &pkg())
            .expect("parse");
        assert_eq!(target.expect("target").r#ref.format(), "//some/pkg:own");
    }

    /// Without this, a target that must not have the workspace-wide default
    /// cannot opt out of it.
    #[test]
    fn a_spec_saying_local_escapes_the_default() {
        let (target, input) =
            parse_runner_with_default("local", Some("//tools/devenv:runner"), &pkg())
                .expect("parse");
        assert!(target.is_none());
        assert!(input.is_none());
    }

    /// A default of `"local"` (or absent) leaves everything on the host, so the
    /// option can be set to the opt-out value rather than deleted.
    #[test]
    fn a_local_or_absent_default_means_no_runner() {
        for default in [None, Some("local"), Some("")] {
            let (target, input) = parse_runner_with_default("", default, &pkg()).expect("parse");
            assert!(target.is_none(), "{default:?}");
            assert!(input.is_none(), "{default:?}");
        }
    }

    fn opts(pairs: &[(&str, &str)]) -> hplugin::config::Options {
        let mut o = hplugin::config::Options::new();
        for (k, v) in pairs {
            o.insert(
                (*k).to_string(),
                serde_yaml::Value::String((*v).to_string()),
            );
        }
        o
    }

    /// The provider reads the same config-yaml key after the drivers do, so
    /// reading it here must not remove it.
    #[test]
    fn the_runner_option_is_read_and_left_for_the_provider() {
        let o = opts(&[("gotool", "host"), ("runner", "//tools/devenv:runner")]);
        assert_eq!(
            read_runner_option(&o).expect("decode").as_deref(),
            Some("//tools/devenv:runner")
        );
        assert!(
            o.contains_key("runner"),
            "the provider reads the same key: consuming it here would move the bash targets \
             (std install, thirdparty download) and leave the compile drivers behind"
        );
    }

    /// Absent and empty both mean "spawn on the host", so a user can empty the
    /// option instead of deleting it.
    #[test]
    fn an_absent_or_empty_option_means_no_runner() {
        assert_eq!(read_runner_option(&opts(&[])).expect("decode"), None);
        assert_eq!(
            read_runner_option(&opts(&[("runner", "")])).expect("decode"),
            None
        );
    }

    /// A bare word that is not the reserved `local` must say what the field
    /// takes, rather than failing later as "target not found".
    #[test]
    fn a_bare_word_is_rejected_with_the_shape() {
        let err = match parse_runner("locl", &pkg()) {
            Ok(_) => panic!("a bare word that is not `local` must be rejected"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("target address"), "{msg}");
        assert!(msg.contains("local"), "{msg}");
    }
}
