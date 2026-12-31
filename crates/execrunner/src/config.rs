//! `runner.json` is the file a runner target produces, and the only thing that
//! decides how a target's command is rewritten.
//!
//! A runner is a *target*, because only a target has a hashout, and only a
//! hashout reaches a consumer's cache key without a second hash component. Any
//! driver can produce the file. A hand-written `text_file` target is a valid
//! runner, so a runner does not need a plugin.

use hcore::diagnostic::HINT_CAP;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The only `runner.json` schema version this host understands.
///
/// Checked by exact match, not a range: this file decides where a build runs,
/// so a version this host does not know must fail.
pub const RUNNER_JSON_VERSION: u32 = 1;

/// The name of the file a runner target must produce.
pub const RUNNER_JSON: &str = "runner.json";

/// A parsed `runner.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RunnerConfig {
    /// Schema version. Must equal [`RUNNER_JSON_VERSION`].
    pub version: u32,

    /// A digest of the environment this runner provides.
    ///
    /// **The cache is correct only if this field is.** A consumer keys on the
    /// runner target's *hashout*, the hash of these bytes. A config that names
    /// only a reference (`{"root": "/x", "profile": "ci"}`) keeps the same
    /// bytes when the environment it points at changes. The hashout then does
    /// not move, and every consumer serves results built in the old
    /// environment. The digest in the file makes the output change when the
    /// environment does.
    ///
    /// It must be *derived*, never written by hand: hash the runner's own
    /// declared inputs, or better, the resolved environment itself. A copied
    /// fingerprint in a hand-written runner gives consumers wrong cache hits,
    /// so the docs give a recipe and `heph inspect` shows the value.
    pub fingerprint: String,

    /// Which registered runner interprets `config`.
    ///
    /// A *name*, not an address: the address is what the consumer wrote and
    /// what reaches the cache key; the name selects code. This lets a
    /// hand-written `text_file` runner target use a plugin's runner without
    /// going through that plugin's driver.
    pub runner: String,

    /// Opaque to everything but the named runner, which validates its own
    /// shape. Defaults to null so a runner needing no configuration (`local`)
    /// can omit it.
    #[serde(default)]
    pub config: serde_json::Value,

    /// What a user can do when a command fails in this runner. heph shows it on
    /// each target whose command failed there. It has at most [`HINT_CAP`] bytes,
    /// because the record of a failure keeps no more.
    ///
    /// It is in the key of every consumer, as all of this file is. An empty hint
    /// is not written, so a file without one keeps its bytes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_hint: String,
}

impl RunnerConfig {
    /// Parse and validate the version. The error names the runner target
    /// because the bytes arrive without any other provenance.
    pub fn parse(bytes: &[u8], addr: &str) -> anyhow::Result<Self> {
        let cfg: Self = serde_json::from_slice(bytes)
            .map_err(|e| anyhow::anyhow!("runner {addr}: parse {RUNNER_JSON}: {e}"))?;
        if cfg.version != RUNNER_JSON_VERSION {
            anyhow::bail!(
                "runner {addr}: {RUNNER_JSON} declares version {} but this heph understands only \
                 version {RUNNER_JSON_VERSION}",
                cfg.version
            );
        }
        if cfg.fingerprint.is_empty() {
            anyhow::bail!(
                "runner {addr}: {RUNNER_JSON} has an empty `fingerprint`. The fingerprint must \
                 change whenever the environment this runner provides changes — derive it from \
                 the runner's own declared inputs, or from the resolved environment. Without it, \
                 consumers keep serving artifacts built in a stale environment."
            );
        }
        if cfg.runner.is_empty() {
            anyhow::bail!("runner {addr}: {RUNNER_JSON} has an empty `runner` name");
        }
        let hint = cfg.failure_hint.len();
        if hint > HINT_CAP {
            anyhow::bail!(
                "runner {addr}: the `failure_hint` in {RUNNER_JSON} has {hint} bytes. The most is \
                 {HINT_CAP}"
            );
        }
        Ok(cfg)
    }

    /// The host variables this runner reads at each spawn, by name: its
    /// config's `runtime_pass_env` ([`WrapConfig::runtime_pass_env`]). No hash
    /// holds their values. Read by key, whichever runner is named, so one that
    /// takes the option under the same name is covered too.
    pub fn runtime_pass_env(&self) -> impl Iterator<Item = &str> {
        self.config
            .get("runtime_pass_env")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
    }
}

/// Configuration for the builtin `wrap` runner.
///
/// The rewrite is static and is only data, so a wrap runner needs no plugin
/// code.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WrapConfig {
    /// argv prepended to the target's command.
    #[serde(default)]
    pub prefix: Vec<String>,

    /// Environment applied over the target's own.
    ///
    /// This is the **hashed** channel: it lives in `runner.json`, so it is part
    /// of the runner target's hashout and therefore part of every consumer's
    /// cache key. A runner that wants to give targets an environment puts it
    /// here, baked at runner-build time.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// Host environment variables pulled through at spawn time, by name.
    ///
    /// **Unhashed, and the name says so.** In the exec driver `pass_env` means
    /// "read at parse and hashed", and `runtime_pass_env` means "read at run
    /// time, excluded from the key". These variables are read at spawn, so
    /// only the second name is true. Under the name `pass_env` they would look
    /// hashed, while host state silently reached every consumer's cache entry.
    ///
    /// There is no hashed `pass_env` here. Put the value into [`env`] instead,
    /// where the runner target's hashout covers it.
    ///
    /// [`env`]: WrapConfig::env
    #[serde(default)]
    pub runtime_pass_env: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(s: &str) -> Vec<u8> {
        s.as_bytes().to_vec()
    }

    #[test]
    fn parses_a_minimal_config() {
        let cfg = RunnerConfig::parse(
            &json(r#"{"version":1,"fingerprint":"abc","runner":"local"}"#),
            "//x:r",
        )
        .expect("parse");
        assert_eq!(cfg.runner, "local");
        assert_eq!(cfg.fingerprint, "abc");
    }

    /// Without this check, a file in a newer schema would be read with this
    /// version's rules.
    #[test]
    fn an_unknown_version_is_rejected_by_name() {
        let err = RunnerConfig::parse(
            &json(r#"{"version":2,"fingerprint":"abc","runner":"local"}"#),
            "//x:r",
        )
        .expect_err("version 2 must be rejected");
        let msg = format!("{err:#}");
        assert!(msg.contains("version 2"), "{msg}");
        assert!(msg.contains("//x:r"), "{msg}");
    }

    #[test]
    fn a_missing_fingerprint_is_rejected_with_the_reason() {
        let err = RunnerConfig::parse(
            &json(r#"{"version":1,"fingerprint":"","runner":"local"}"#),
            "//x:r",
        )
        .expect_err("empty fingerprint must be rejected");
        let msg = format!("{err:#}");
        assert!(msg.contains("fingerprint"), "{msg}");
        assert!(msg.contains("stale environment"), "{msg}");
    }

    #[test]
    fn an_unknown_key_is_rejected() {
        let err = RunnerConfig::parse(
            &json(r#"{"version":1,"fingerprint":"a","runner":"local","bogus":1}"#),
            "//x:r",
        )
        .expect_err("unknown key must be rejected");
        assert!(format!("{err:#}").contains("bogus"), "{err:#}");
    }

    #[test]
    fn a_hint_has_at_most_as_many_bytes_as_a_record_keeps() {
        let parse = |hint: &str| {
            let file = serde_json::json!({
                "version": 1, "fingerprint": "a", "runner": "local", "failure_hint": hint,
            });
            RunnerConfig::parse(file.to_string().as_bytes(), "//x:r")
        };
        // Two bytes per character: the limit counts bytes.
        let most = "é".repeat(HINT_CAP / 2);
        assert_eq!(parse(&most).expect("parse").failure_hint, most);
        let err = parse(&format!("{most}x")).expect_err("one byte too many");
        let err = format!("{err:#}");
        for part in ["//x:r", "`failure_hint`", "257 bytes", "256"] {
            assert!(err.contains(part), "{part}: {err}");
        }
    }

    /// These bytes are in the key of every consumer, so a field that a runner does
    /// not use must not appear in them.
    #[test]
    fn a_file_without_a_hint_keeps_its_bytes() {
        let file = r#"{"version":1,"fingerprint":"a","runner":"wrap","config":{"env":{}}}"#;
        let cfg = RunnerConfig::parse(&json(file), "//x:r").expect("parse");
        assert_eq!(cfg.failure_hint, "");
        assert_eq!(serde_json::to_string(&cfg).expect("json"), file);
    }

    /// The wrap config has no `pass_env`, because it would mean the opposite of
    /// what it means in the exec driver.
    #[test]
    fn wrap_config_has_no_hashed_pass_env() {
        let err = serde_json::from_str::<WrapConfig>(r#"{"pass_env":["HOME"]}"#)
            .expect_err("pass_env must not be accepted");
        assert!(format!("{err}").contains("pass_env"), "{err}");
    }

    #[test]
    fn wrap_config_defaults_are_empty() {
        let w: WrapConfig = serde_json::from_str("{}").expect("parse");
        assert_eq!(w, WrapConfig::default());
    }
}
