//! The shared `cache` target attribute.
//!
//! Any driver that lets a target configure its own caching exposes a `cache`
//! field of type [`TargetSpecCache`]. It accepts either a bare bool (`cache =
//! True/False`, toggling local **and** remote) or a
//! `{enabled, remote, key_on, history, max_age_local}` dict, and lowers into
//! the engine's [`CacheConfig`]. Defined once here so that `exec`, `http_fetch`
//! and every other driver parse the attribute identically.

use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;

use crate::driver::MaxAgeLocal;
use crate::driver::targetdef::{CacheConfig, DependentsKey};
use crate::htspec::{FromSpecValue, SpecStruct};

/// `cache.key_on = "output"`, the default.
pub const KEY_ON_OUTPUT: &str = "output";
/// `cache.key_on = "inputs"`.
pub const KEY_ON_INPUTS: &str = "inputs";

/// `cache.key_on`: what the target's dependents are keyed on. Independent of
/// `cache.remote`, which says whether its files are shared.
impl FromSpecValue for DependentsKey {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        crate::htspec::reject_deferred_value(v)?;
        match v {
            Value::String(s) if s == KEY_ON_OUTPUT => Ok(Self::Hashout),
            Value::String(s) if s == KEY_ON_INPUTS => Ok(Self::Hashin),
            _ => anyhow::bail!("`cache.key_on` must be \"output\" or \"inputs\""),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![
            ParamType::literal(KEY_ON_OUTPUT),
            ParamType::literal(KEY_ON_INPUTS),
        ])
    }
}

/// A parsed `cache` attribute. `local`/`remote` gate the two cache tiers;
/// `history` is how many cache revisions to retain; `max_age_local` bounds
/// how old a local entry may be and still hit. Defaults to both tiers on with
/// history 1 and no max age, the same as an absent `cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSpecCache {
    pub local: bool,
    /// Always `false` when `max_age_local` is set: the parse turns it off,
    /// and refuses `"remote": True` beside it.
    pub remote: bool,
    /// How many cache revisions to retain for this target. Default 1.
    pub history: u32,
    /// How old a local entry may get before it is a miss. Never hashed.
    pub max_age_local: Option<MaxAgeLocal>,
    /// `cache.key_on`. Code that copies the caller's `cache` onto a target it
    /// declares must decide this for that target: `"inputs"` is a statement
    /// about one target's output.
    pub dependents_key: DependentsKey,
}

impl Default for TargetSpecCache {
    fn default() -> Self {
        TargetSpecCache {
            local: true,
            remote: true,
            history: 1,
            max_age_local: None,
            dependents_key: DependentsKey::Hashout,
        }
    }
}

impl From<TargetSpecCache> for CacheConfig {
    fn from(c: TargetSpecCache) -> Self {
        CacheConfig {
            enabled: c.local,
            // Off with a max age, whatever the struct says: an older host that
            // decodes no `max_age_local_ms` still keeps such a target off the
            // remote cache.
            remote_enabled: c.remote && c.max_age_local.is_none(),
            history: c.history,
            max_age_local: c.max_age_local,
            dependents_key: c.dependents_key,
        }
    }
}

/// The dict form of `cache`:
/// `{"enabled": bool, "remote": bool, "key_on": "output" | "inputs", "history": int, "max_age_local": duration}`,
/// each key optional and defaulting (enabled/remote true, keyed on the output,
/// history 1, no max age). The `SpecStruct` derive parses the map and rejects
/// unknown keys.
#[derive(SpecStruct)]
struct CacheDict {
    #[spec(rename = "enabled", default = true)]
    local: bool,
    /// Read and write the remote cache. Default true; false when
    /// `max_age_local` is set, which refuses `True` here.
    remote: Option<bool>,
    /// What dependents are keyed on. `"output"`, the default: the hashes of
    /// this target's real output, so it must have run or be cached first.
    /// `"inputs"`: this target's inputs, so a machine whose dependents are
    /// cached never runs or fetches it. Only for a target whose output is
    /// fully decided by its hashed inputs: nothing checks that it is.
    #[spec(default = DependentsKey::Hashout)]
    key_on: DependentsKey,
    #[spec(default = 1u32, parse = parse_cache_history)]
    history: u32,
    /// A local entry older than this (e.g. `"24h"`) is a miss and the target
    /// re-runs. Turns the remote cache off for this target. Never hashed.
    max_age_local: Option<MaxAgeLocal>,
}

impl TryFrom<CacheDict> for TargetSpecCache {
    type Error = anyhow::Error;

    fn try_from(d: CacheDict) -> anyhow::Result<Self> {
        if d.key_on == DependentsKey::Hashin {
            anyhow::ensure!(
                d.max_age_local.is_none(),
                "`cache.key_on = \"inputs\"` cannot go with `cache.max_age_local`: a max age says \
                 the output changes with time, and nothing would tell the dependents. Drop one"
            );
            anyhow::ensure!(
                d.local,
                "`cache.key_on = \"inputs\"` needs the local cache, so it cannot go with \
                 `\"enabled\": False`"
            );
        }
        let remote = match (d.max_age_local, d.remote) {
            (Some(_), Some(true)) => anyhow::bail!(
                "`cache.max_age_local` turns the remote cache off for this target, so \
                 `\"remote\": True` cannot go with it: the remote keeps no write time, and a \
                 remote hit would bring back an entry older than the max age. Drop `remote`"
            ),
            (Some(_), _) => false,
            (None, remote) => remote.unwrap_or(true),
        };
        Ok(TargetSpecCache {
            local: d.local,
            remote,
            history: d.history,
            max_age_local: d.max_age_local,
            dependents_key: d.key_on,
        })
    }
}

/// The `cache` attribute accepts either a bare bool (`cache = True/False`
/// toggles both local and remote, history 1) or the [`CacheDict`] form. The impl
/// matches on the shape instead of deriving `SpecUnion`: a map always takes the
/// dict arm, so its specific parse errors (unknown key, bad `history`) surface.
/// A union would hide them behind a generic "expected bool | map" error.
impl FromSpecValue for TargetSpecCache {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        match v {
            // A bare bool toggles both local and remote; history stays at 1.
            Value::Bool(b) => Ok(TargetSpecCache {
                local: *b,
                remote: *b,
                history: 1,
                max_age_local: None,
                dependents_key: DependentsKey::Hashout,
            }),
            Value::Map(_) => CacheDict::from_spec_value(v).and_then(TargetSpecCache::try_from),
            _ => anyhow::bail!("`cache` must be a bool or a dict"),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::Bool, CacheDict::spec_param_type()])
    }
}

/// `cache.history`, for a driver with a `cache` dict of its own (nix).
pub fn parse_cache_history(v: &Value) -> anyhow::Result<u32> {
    let n: i64 = match v {
        Value::Int(i) => *i,
        Value::Uint(u) => i64::try_from(*u).context("`cache.history` too large")?,
        _ => anyhow::bail!("`cache.history` must be an integer"),
    };
    if n < 1 {
        anyhow::bail!("`cache.history` must be >= 1, got {n}");
    }
    u32::try_from(n).context("`cache.history` too large")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(v: Value) -> anyhow::Result<TargetSpecCache> {
        TargetSpecCache::from_spec_value(&v)
    }

    fn dict(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
        Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    #[test]
    fn default_is_both_tiers_on() {
        let c = TargetSpecCache::default();
        assert!(c.local && c.remote);
        assert_eq!(c.history, 1);
    }

    #[test]
    fn bool_true_toggles_both() {
        let c = parse(Value::Bool(true)).expect("parse");
        assert!(c.local && c.remote);
        assert_eq!(c.history, 1);
    }

    #[test]
    fn bool_false_disables_both() {
        let c = parse(Value::Bool(false)).expect("parse");
        assert!(!c.local && !c.remote);
    }

    #[test]
    fn dict_partial_keys_default_the_rest() {
        // Only `remote` set → local defaults on, remote honored off.
        let c = parse(dict([("remote", Value::Bool(false))])).expect("parse");
        assert!(c.local, "enabled defaults to true");
        assert!(!c.remote);
        assert_eq!(c.history, 1);
    }

    #[test]
    fn dict_history_honored() {
        let c = parse(dict([("history", Value::Int(5))])).expect("parse");
        assert_eq!(c.history, 5);
        assert!(c.local && c.remote);
    }

    #[test]
    fn dict_zero_history_errors() {
        let err = parse(dict([("history", Value::Int(0))])).expect_err("zero");
        assert!(format!("{err:#}").contains(">= 1"), "got: {err:#}");
    }

    #[test]
    fn dict_unknown_key_errors() {
        let err = parse(dict([("nope", Value::Bool(true))])).expect_err("unknown");
        assert!(format!("{err:#}").contains("unknown"), "got: {err:#}");
    }

    #[test]
    fn non_bool_non_map_errors() {
        let err = parse(Value::Int(1)).expect_err("bad type");
        assert!(
            format!("{err:#}").contains("bool or a dict"),
            "got: {err:#}"
        );
    }

    #[test]
    fn lowers_into_cache_config() {
        let cfg: CacheConfig = TargetSpecCache {
            local: true,
            remote: false,
            history: 3,
            max_age_local: None,
            dependents_key: DependentsKey::Hashout,
        }
        .into();
        assert!(cfg.enabled);
        assert!(!cfg.remote_enabled);
        assert_eq!(cfg.history, 3);
        assert_eq!(cfg.max_age_local, None);
    }

    /// `key_on` and `remote` are independent: every pair parses, and neither
    /// moves the other. What `"inputs"` cannot go with is refused.
    #[test]
    fn cache_key_on_values() {
        let s = |v: &str| Value::String(v.into());
        for (key_on, key) in [
            (None, DependentsKey::Hashout),
            (Some("output"), DependentsKey::Hashout),
            (Some("inputs"), DependentsKey::Hashin),
        ] {
            for remote in [None, Some(true), Some(false)] {
                let pairs = [
                    key_on.map(|k| ("key_on", s(k))),
                    remote.map(|r| ("remote", Value::Bool(r))),
                ];
                let c = parse(dict(pairs.into_iter().flatten())).expect("parse");
                let cfg: CacheConfig = c.into();
                assert_eq!(
                    (cfg.remote(), cfg.dependents_key),
                    (remote.unwrap_or(true), key),
                    "{key_on:?} {remote:?}"
                );
            }
        }

        for bad in [s("hashin"), Value::Bool(true)] {
            let err = parse(dict([("key_on", bad)])).expect_err("unknown");
            assert!(format!("{err:#}").contains("\"inputs\""), "{err:#}");
        }

        // Completion offers what parses.
        assert_eq!(
            DependentsKey::spec_param_type().literals(),
            ["output", "inputs"]
        );

        for (other, needle) in [
            (("enabled", Value::Bool(false)), "enabled"),
            (("max_age_local", s("1h")), "max_age"),
        ] {
            let err = parse(dict([("key_on", s("inputs")), other])).expect_err(needle);
            assert!(format!("{err:#}").contains(needle), "{err:#}");
        }
    }

    /// `max_age_local` parses as a duration, turns the remote cache off
    /// for the target (read and write: `CacheConfig::remote`), and lowers into
    /// the engine's config. `"remote": False` beside it is allowed.
    #[test]
    fn max_age_local_turns_the_remote_off() {
        let c = parse(dict([("max_age_local", Value::String("24h".into()))])).expect("parse");
        assert!(c.local);
        assert!(!c.remote, "a max age turns the remote cache off");
        let age = c.max_age_local.expect("max age");
        assert_eq!(age.duration(), std::time::Duration::from_secs(24 * 3600));
        assert_eq!(age.to_string(), "1d");

        let cfg: CacheConfig = c.into();
        assert!(cfg.enabled && !cfg.remote_enabled && !cfg.remote());
        assert_eq!(cfg.max_age_local, Some(age));

        let c = parse(dict([
            ("max_age_local", Value::Int(90)),
            ("remote", Value::Bool(false)),
        ]))
        .expect("remote False beside a max age");
        assert_eq!(
            c.max_age_local.map(MaxAgeLocal::duration),
            Some(std::time::Duration::from_secs(90))
        );
    }

    /// `"remote": True` beside `max_age_local` is refused at parse, and
    /// the message says why and what to do.
    #[test]
    fn max_age_local_with_remote_is_refused() {
        let err = parse(dict([
            ("max_age_local", Value::String("1h".into())),
            ("remote", Value::Bool(true)),
        ]))
        .expect_err("remote True with a max age");
        let msg = format!("{err:#}");
        assert!(msg.contains("max_age_local"), "got: {msg}");
        assert!(msg.contains("remote"), "got: {msg}");
    }

    /// Zero is refused (a target that never reuses its entry says
    /// `cache = False`); a value past `u64::MAX` milliseconds is refused rather
    /// than wrapped; the largest one that fits parses, and a negative or
    /// non-duration value is refused.
    #[test]
    fn max_age_local_zero_and_overflow() {
        for zero in [Value::String("0s".into()), Value::Int(0)] {
            let err = parse(dict([("max_age_local", zero)])).expect_err("zero");
            assert!(format!("{err:#}").contains("above zero"), "got: {err:#}");
        }
        let err = parse(dict([(
            "max_age_local",
            Value::String(format!("{}s", u64::MAX)),
        )]))
        .expect_err("overflow");
        assert!(format!("{err:#}").contains("too long"), "got: {err:#}");
        let err = parse(dict([("max_age_local", Value::Uint(u64::MAX))])).expect_err("overflow");
        assert!(format!("{err:#}").contains("too long"), "got: {err:#}");
        let fits = u64::MAX / 1000;
        let c = parse(dict([("max_age_local", Value::Uint(fits))])).expect("largest that fits");
        assert_eq!(
            c.max_age_local.map(MaxAgeLocal::as_millis),
            Some(fits * 1000)
        );
        for bad in [
            Value::Int(-1),
            Value::String("soon".into()),
            Value::Bool(true),
        ] {
            parse(dict([("max_age_local", bad.clone())])).expect_err(&format!("{bad:?}"));
        }
        // `null` is the absent value, as for every optional key.
        let c = parse(dict([("max_age_local", Value::Null())])).expect("null");
        assert_eq!(c.max_age_local, None);
        assert!(c.remote);
    }
}
