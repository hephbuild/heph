//! The shared `cache` target attribute.
//!
//! Any driver that lets a target configure its own caching exposes a `cache`
//! field of type [`TargetSpecCache`]. It accepts either a bare bool (`cache =
//! True/False`, toggling local **and** remote) or a
//! `{enabled, remote, history, max_age_local}` dict, and lowers into the
//! engine's [`CacheConfig`]. Defined once here so `exec`, `http_fetch`, and
//! every future driver parse the knob identically.

use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;

use crate::driver::MaxAgeLocal;
use crate::driver::targetdef::CacheConfig;
use crate::htspec::{FromSpecValue, SpecStruct};

/// A parsed `cache` attribute. `local`/`remote` gate the two cache tiers;
/// `history` is how many cache revisions to retain; `max_age_local` bounds
/// how old a local entry may be and still hit. Defaults to both tiers on with
/// history 1 and no max age — the same as an absent `cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSpecCache {
    pub local: bool,
    /// Always `false` when `max_age_local` is set: the parse turns it off
    /// (D17), and refuses `"remote": True` beside it.
    pub remote: bool,
    /// How many cache revisions to retain for this target. Default 1.
    pub history: u32,
    /// How old a local entry may get before it is a miss. Never hashed.
    pub max_age_local: Option<MaxAgeLocal>,
}

impl Default for TargetSpecCache {
    fn default() -> Self {
        TargetSpecCache {
            local: true,
            remote: true,
            history: 1,
            max_age_local: None,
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
        }
    }
}

/// The dict form of `cache`:
/// `{"enabled": bool, "remote": bool, "history": int, "max_age_local": duration}`,
/// each key optional and defaulting (enabled/remote true, history 1, no max
/// age). The `SpecStruct` derive parses the map and rejects unknown keys.
#[derive(SpecStruct)]
struct CacheDict {
    #[spec(rename = "enabled", default = true)]
    local: bool,
    /// Read and write the remote cache. Default true; false when
    /// `max_age_local` is set, which refuses `True` here.
    remote: Option<bool>,
    #[spec(default = 1u32, parse = parse_cache_history)]
    history: u32,
    /// A local entry older than this (e.g. `"24h"`) is a miss and the target
    /// re-runs. Turns the remote cache off for this target. Never hashed.
    max_age_local: Option<MaxAgeLocal>,
}

impl TryFrom<CacheDict> for TargetSpecCache {
    type Error = anyhow::Error;

    fn try_from(d: CacheDict) -> anyhow::Result<Self> {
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
        })
    }
}

/// The `cache` attribute accepts either a bare bool (`cache = True/False`
/// toggles both local and remote, history 1) or the [`CacheDict`] form. This is
/// shape-dispatch (not `SpecUnion`): a map *commits* to the dict arm so its
/// specific parse errors (unknown key, bad `history`) surface, rather than being
/// masked by a generic "expected bool | map" union error.
impl FromSpecValue for TargetSpecCache {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        match v {
            // A bare bool toggles both local and remote; history stays at 1.
            Value::Bool(b) => Ok(TargetSpecCache {
                local: *b,
                remote: *b,
                history: 1,
                max_age_local: None,
            }),
            Value::Map(_) => CacheDict::from_spec_value(v).and_then(TargetSpecCache::try_from),
            _ => anyhow::bail!("`cache` must be a bool or a dict"),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::Bool, CacheDict::spec_param_type()])
    }
}

fn parse_cache_history(v: &Value) -> anyhow::Result<u32> {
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
        }
        .into();
        assert!(cfg.enabled);
        assert!(!cfg.remote_enabled);
        assert_eq!(cfg.history, 3);
        assert_eq!(cfg.max_age_local, None);
    }

    /// D17: `max_age_local` parses as a duration, turns the remote cache off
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

    /// D17: `"remote": True` beside `max_age_local` is refused at parse, and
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
