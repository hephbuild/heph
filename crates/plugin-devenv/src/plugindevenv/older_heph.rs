//! What the plugin writes under a heph that cannot check a recorded environment
//! (it lacks the feature `runner_json.recorded_env`).
//!
//! That heph does not know the fields that the plugin writes today. The bytes here
//! are in the cache keys of such a heph, so they never change.

use super::{DEVENV_VOLATILE, DevenvDef, Mode, TargetSpec};
use std::collections::BTreeMap;
use std::hash::Hash as _;
use xxhash_rust::xxh3::Xxh3;

/// The counterpart of [`FORMAT_VERSION`](super::FORMAT_VERSION). What an entry
/// cached under an older version lacks:
///
/// - Before 2: results built under a `session` runner did not get its
///   environment, because the agent started a target from an empty one. The file
///   has the same shape, but those results must not be served.
/// - Before 3: a `session` config has no `launch_env` (the `pass_env` snapshot).
///   The session runner starts the launch from an empty environment, so such a
///   runner would launch `devenv` with no `PATH`.
///   <https://github.com/hephbuild/heph/issues/580>
/// - Before 4: an entry declares no `host_paths`, so nothing would notice that a
///   store path it names was garbage-collected. The `runner.json` bytes are the
///   same in 4. This version reaches the def hash only, not the fingerprint, so
///   consumers keep their keys.
pub(super) const FORMAT_VERSION: u32 = 4;

/// The variable that holds devenv's resolved profile, a nix store path.
pub(super) const DEVENV_PROFILE: &str = "DEVENV_PROFILE";

/// That heph fails on a field that it does not know, so an option that needs one
/// is refused here, where the message can say why.
pub(super) fn check_options(spec: &TargetSpec) -> anyhow::Result<()> {
    for (name, set) in [
        ("launch_pass_env", !spec.launch_pass_env.is_empty()),
        ("runtime_pass_env", !spec.runtime_pass_env.is_empty()),
    ] {
        anyhow::ensure!(
            !set,
            "devenv_runner: `{name}` needs a newer heph. This one cannot read a runner.json that \
             has it. Update heph, or remove `{name}`."
        );
    }
    Ok(())
}

/// The runner-specific half of `runner.json`. `launch` is the argv that enters the
/// environment.
pub(super) fn config(
    def: &DevenvDef,
    launch: &[String],
    cwd: &str,
    captured: &BTreeMap<String, String>,
) -> serde_json::Value {
    match def.mode {
        Mode::Wrap => serde_json::json!({ "env": captured }),
        Mode::Session => serde_json::json!({
            "launch": launch,
            "launch_env": def.pass_env,
            "cwd": cwd,
        }),
    }
}

/// Parse NUL-separated `KEY=VALUE` records, dropping per-process noise.
pub(super) fn parse_env0(bytes: &[u8]) -> BTreeMap<String, String> {
    bytes
        .split(|b| *b == 0)
        .filter(|rec| !rec.is_empty())
        .filter_map(|rec| {
            let s = std::str::from_utf8(rec).ok()?;
            let (k, v) = s.split_once('=')?;
            if DEVENV_VOLATILE.contains(&k) {
                return None;
            }
            Some((k.to_string(), normalize_value(v)))
        })
        .collect()
}

/// Remove `-frandom-seed=<token>`, which nix generates again on every invocation,
/// from inside a value.
pub(super) fn normalize_value(value: &str) -> String {
    if !value.contains("-frandom-seed=") {
        return value.to_string();
    }
    value
        .split_whitespace()
        .filter(|tok| !tok.starts_with("-frandom-seed="))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The profile's name in the store, or a digest of the environment if devenv
/// exports no profile.
///
/// The profile does not cover `env.*` and `enterShell`.
pub(super) fn fingerprint_of(env: &BTreeMap<String, String>) -> String {
    if let Some(profile) = env.get(DEVENV_PROFILE)
        && let Some(hash) = profile.rsplit('/').next()
        && !hash.is_empty()
    {
        return format!("devenv:{hash}");
    }
    let mut h = Xxh3::new();
    h.update(b"devenv/v2");
    // `Hash` puts a boundary after each string, `update` does not.
    env.hash(&mut h);
    format!("devenv:{:016x}", h.digest())
}
