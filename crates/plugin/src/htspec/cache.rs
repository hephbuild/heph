//! The shared `cache` target attribute.
//!
//! Any driver that lets a target configure its own caching exposes a `cache`
//! field of type [`TargetSpecCache`]. It accepts either a bare bool (`cache =
//! True/False`, toggling local **and** remote) or a
//! `{enabled, remote, history, max_age_local}` dict, and lowers into the
//! engine's [`CacheConfig`]. Defined once here so `exec`, `http_fetch`, and
//! every future driver parse the knob identically. `remote` takes a bool or
//! `"hashin"` or `"hashout"` ([`RemoteCache`]).

use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;

use crate::driver::MaxAgeLocal;
use crate::driver::targetdef::{CacheConfig, DependentsKey};
use crate::htspec::{FromSpecValue, SpecStruct};

/// `cache.remote`: what goes to the remote cache, and what the target's
/// dependents are keyed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCache {
    /// `True`: the files. Dependents are keyed on the output's hashes.
    Files,
    /// `False`: nothing. Dependents are keyed on the output's hashes, so the
    /// target runs on every machine that needs a dependent's key.
    Off,
    /// `"hashin"`: nothing, and dependents are keyed on the target's `hashin`.
    Hashin,
    /// `"hashout"`: the output's hashes, without the files. Dependents are
    /// keyed on them.
    Hashout,
}

/// `cache.remote = "hashin"`.
pub const REMOTE_HASHIN: &str = "hashin";
/// `cache.remote = "hashout"`.
pub const REMOTE_HASHOUT: &str = "hashout";

impl RemoteCache {
    /// The value a BUILD file writes for it.
    pub fn to_value(self) -> Value {
        match self {
            Self::Files => Value::Bool(true),
            Self::Off => Value::Bool(false),
            Self::Hashin => Value::String(REMOTE_HASHIN.to_owned()),
            Self::Hashout => Value::String(REMOTE_HASHOUT.to_owned()),
        }
    }
}

impl FromSpecValue for RemoteCache {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        match v {
            Value::Bool(true) => Ok(Self::Files),
            Value::Bool(false) => Ok(Self::Off),
            Value::String(s) if s == REMOTE_HASHIN => Ok(Self::Hashin),
            Value::String(s) if s == REMOTE_HASHOUT => Ok(Self::Hashout),
            _ => anyhow::bail!("`cache.remote` must be True, False, \"hashin\" or \"hashout\""),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![
            ParamType::Bool,
            ParamType::literal(REMOTE_HASHIN),
            ParamType::literal(REMOTE_HASHOUT),
        ])
    }
}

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
    /// `Hashin` and `PublishedHashout` only with `remote: false`. Code that copies the caller's
    /// `cache` onto a target it declares must decide this for that target:
    /// it is a statement about one target's output.
    pub dependents_key: DependentsKey,
}

impl TargetSpecCache {
    /// The `cache.remote` value this was parsed from.
    pub fn remote_value(&self) -> RemoteCache {
        match (self.dependents_key, self.remote) {
            (DependentsKey::Hashin, _) => RemoteCache::Hashin,
            (DependentsKey::PublishedHashout, _) => RemoteCache::Hashout,
            (DependentsKey::Hashout, true) => RemoteCache::Files,
            (DependentsKey::Hashout, false) => RemoteCache::Off,
        }
    }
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
/// `{"enabled": bool, "remote": bool | "hashin" | "hashout", "history": int, "max_age_local": duration}`,
/// each key optional and defaulting (enabled/remote true, history 1, no max
/// age). The `SpecStruct` derive parses the map and rejects unknown keys.
#[derive(SpecStruct)]
struct CacheDict {
    #[spec(rename = "enabled", default = true)]
    local: bool,
    /// Read and write the remote cache. Default true; false when
    /// `max_age_local` is set, which refuses `True` here. `"hashin"` keeps the
    /// files off it and keys dependents on this target's inputs instead of its
    /// output, so a machine whose dependents are cached never runs it. Only
    /// for a target whose output is fully decided by its hashed inputs:
    /// nothing checks that it is. `"hashout"` keeps the files off it too, and
    /// sends the hashes of the output.
    remote: Option<RemoteCache>,
    #[spec(default = 1u32, parse = parse_cache_history)]
    history: u32,
    /// A local entry older than this (e.g. `"24h"`) is a miss and the target
    /// re-runs. Turns the remote cache off for this target. Never hashed.
    max_age_local: Option<MaxAgeLocal>,
}

impl TryFrom<CacheDict> for TargetSpecCache {
    type Error = anyhow::Error;

    fn try_from(d: CacheDict) -> anyhow::Result<Self> {
        let dependents_key = match d.remote {
            Some(RemoteCache::Hashin) => DependentsKey::Hashin,
            Some(RemoteCache::Hashout) => DependentsKey::PublishedHashout,
            Some(RemoteCache::Files | RemoteCache::Off) | None => DependentsKey::Hashout,
        };
        if let Some(mode) = dependents_key.remote_value() {
            anyhow::ensure!(
                d.max_age_local.is_none(),
                "`cache.remote = \"{mode}\"` cannot go with `cache.max_age_local`: a max age says \
                 the output changes with time, and nothing would tell the dependents. Drop one"
            );
            anyhow::ensure!(
                d.local,
                "`cache.remote = \"{mode}\"` needs the local cache, so it cannot go with \
                 `\"enabled\": False`"
            );
        }
        let remote = match (d.max_age_local, d.remote) {
            (Some(_), Some(RemoteCache::Files)) => anyhow::bail!(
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
            dependents_key,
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
    fn cache_remote_values() {
        let remote = |v: Value| parse(dict([("remote", v)]));
        for (v, files, key) in [
            (Value::Bool(true), true, DependentsKey::Hashout),
            (Value::Bool(false), false, DependentsKey::Hashout),
            (Value::String("hashin".into()), false, DependentsKey::Hashin),
            (
                Value::String("hashout".into()),
                false,
                DependentsKey::PublishedHashout,
            ),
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

        let err = remote(Value::String("files".into())).expect_err("unknown");
        assert!(
            format!("{err:#}").contains("\"hashin\" or \"hashout\""),
            "{err:#}"
        );

        // Completion offers what parses, and nothing refused.
        assert_eq!(
            RemoteCache::spec_param_type().literals(),
            ["hashin", "hashout"]
        );

        for mode in ["hashin", "hashout"] {
            for (other, needle) in [
                (("enabled", Value::Bool(false)), "enabled"),
                (("max_age_local", Value::String("1h".into())), "max_age"),
            ] {
                let remote = ("remote", Value::String(mode.into()));
                let err = parse(dict([remote, other])).expect_err(needle);
                let err = format!("{err:#}");
                assert!(err.contains(needle), "{err}");
                assert!(err.contains(&format!("= \"{mode}\"")), "{err}");
            }
        }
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
