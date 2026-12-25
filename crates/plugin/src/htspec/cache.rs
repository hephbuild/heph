//! The shared `cache` target attribute.
//!
//! Any driver that lets a target configure its own caching exposes a `cache`
//! field of type [`TargetSpecCache`]. It accepts either a bare bool (`cache =
//! True/False`, toggling local **and** remote) or a
//! `{enabled, remote, key_on, history, max_age_local}` dict, and lowers into
//! the engine's [`CacheConfig`]. Defined once here so `exec`, `http_fetch`, and
//! every future driver parse the knob identically. `remote` takes a bool or
//! `"hashout"` ([`RemoteCache`]).

use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;

use crate::driver::MaxAgeLocal;
use crate::driver::targetdef::{CacheConfig, DependentsKey};
use crate::htspec::{FromSpecValue, SpecStruct};

/// `cache.remote`: what of a target goes to the remote cache. What its
/// dependents are keyed on is `cache.key_on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCache {
    /// `True`: the files.
    Files,
    /// `False`: nothing.
    Off,
    /// `"hashout"`: the output's hashes, without the files. Dependents are
    /// keyed on them, so it cannot go with `key_on = "inputs"`.
    Hashout,
}

/// `cache.remote = "hashout"`.
pub const REMOTE_HASHOUT: &str = "hashout";

impl RemoteCache {
    /// The value a BUILD file writes for it.
    pub fn to_value(self) -> Value {
        match self {
            Self::Files => Value::Bool(true),
            Self::Off => Value::Bool(false),
            Self::Hashout => Value::String(REMOTE_HASHOUT.to_owned()),
        }
    }
}

impl FromSpecValue for RemoteCache {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        match v {
            Value::Bool(true) => Ok(Self::Files),
            Value::Bool(false) => Ok(Self::Off),
            Value::String(s) if s == REMOTE_HASHOUT => Ok(Self::Hashout),
            _ => anyhow::bail!("`cache.remote` must be True, False or \"hashout\""),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::Bool, ParamType::literal(REMOTE_HASHOUT)])
    }
}

/// `cache.key_on = "output"`, the default.
pub const KEY_ON_OUTPUT: &str = "output";
/// `cache.key_on = "inputs"`.
pub const KEY_ON_INPUTS: &str = "inputs";

/// `cache.key_on`: what the target's dependents are keyed on. Independent of
/// `cache.remote`, which says whether its files are shared.
impl FromSpecValue for DependentsKey {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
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

/// What `cache.remote` and `cache.key_on` say together of the target's
/// dependents: `None` when neither says anything. For every driver with a
/// `cache`, nix's own included.
pub fn dependents_key(
    remote: Option<RemoteCache>,
    key_on: Option<DependentsKey>,
) -> anyhow::Result<Option<DependentsKey>> {
    if remote != Some(RemoteCache::Hashout) {
        return Ok(key_on);
    }
    anyhow::ensure!(
        key_on != Some(DependentsKey::Hashin),
        "`cache.remote = \"{REMOTE_HASHOUT}\"` cannot go with `cache.key_on = \"{KEY_ON_INPUTS}\"`: \
         dependents would be keyed on this target's inputs, so nobody would read the hashes it \
         publishes. Drop `key_on` to key them on those hashes, or drop `remote`"
    );
    Ok(Some(DependentsKey::PublishedHashout))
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
    /// `cache.key_on`, or `PublishedHashout` for `"remote": "hashout"`, which
    /// goes with `remote: false` only. Code that copies the caller's `cache`
    /// onto a target it declares must decide this for that target: any but the
    /// default is a statement about one target's output.
    pub dependents_key: DependentsKey,
}

impl TargetSpecCache {
    /// The `cache.remote` value this was parsed from.
    pub fn remote_value(&self) -> RemoteCache {
        match (self.dependents_key, self.remote) {
            (DependentsKey::PublishedHashout, _) => RemoteCache::Hashout,
            (DependentsKey::Hashout | DependentsKey::Hashin, true) => RemoteCache::Files,
            (DependentsKey::Hashout | DependentsKey::Hashin, false) => RemoteCache::Off,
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
/// `{"enabled": bool, "remote": bool | "hashout", "key_on": "output" | "inputs", "history": int, "max_age_local": duration}`,
/// each key optional and defaulting (enabled/remote true, keyed on the output,
/// history 1, no max age). The `SpecStruct` derive parses the map and rejects
/// unknown keys.
#[derive(SpecStruct)]
struct CacheDict {
    #[spec(rename = "enabled", default = true)]
    local: bool,
    /// Read and write the remote cache. Default true; false when
    /// `max_age_local` is set, which refuses `True` here. `"hashout"` keeps the
    /// files off it and sends the hashes of the output, so a machine whose
    /// dependents are cached never runs this target. Not with `"key_on":
    /// "inputs"`, under which nobody would read them.
    remote: Option<RemoteCache>,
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
        let dependents_key = dependents_key(d.remote, Some(d.key_on))?.unwrap_or_default();
        if let Some(mode) = dependents_key.unrun() {
            anyhow::ensure!(
                d.max_age_local.is_none(),
                "{mode} cannot go with `cache.max_age_local`: a max age says the output changes \
                 with time, and nothing would tell the dependents. Drop one"
            );
            anyhow::ensure!(
                d.local,
                "{mode} needs the local cache, so it cannot go with `\"enabled\": False`"
            );
        }
        let remote = match (d.max_age_local, d.remote) {
            (Some(_), Some(RemoteCache::Files)) => anyhow::bail!(
                "`cache.max_age_local` turns the remote cache off for this target, so \
                 `\"remote\": True` cannot go with it: the remote keeps no write time, and a \
                 remote hit would bring back an entry older than the max age. Drop `remote`"
            ),
            (Some(_), _) => false,
            (None, Some(RemoteCache::Files) | None) => true,
            (None, Some(RemoteCache::Off | RemoteCache::Hashout)) => false,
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

    /// `"hashout"` sends no files and has dependents keyed on what it
    /// publishes, whether `key_on` says `"output"` or nothing. With `"inputs"`
    /// it is refused.
    #[test]
    fn cache_remote_values() {
        let s = |v: &str| Value::String(v.into());
        for (v, files, key) in [
            (Value::Bool(true), true, DependentsKey::Hashout),
            (Value::Bool(false), false, DependentsKey::Hashout),
            (s("hashout"), false, DependentsKey::PublishedHashout),
        ] {
            for key_on in [None, Some(("key_on", s("output")))] {
                let c =
                    parse(dict(key_on.into_iter().chain([("remote", v.clone())]))).expect("parse");
                assert_eq!(c.remote_value().to_value(), v, "round trip");
                let cfg: CacheConfig = c.into();
                assert_eq!((cfg.remote(), cfg.dependents_key), (files, key), "{v:?}");
            }
        }

        for bad in ["hashin", "files"] {
            let err = parse(dict([("remote", s(bad))])).expect_err("unknown");
            assert!(format!("{err:#}").contains("or \"hashout\""), "{err:#}");
        }

        let err = parse(dict([("remote", s("hashout")), ("key_on", s("inputs"))]))
            .expect_err("nobody would read the hashes");
        let err = format!("{err:#}");
        for needle in [
            "`cache.remote = \"hashout\"` cannot go with `cache.key_on = \"inputs\"`",
            "nobody would read the hashes",
            "Drop `key_on`",
        ] {
            assert!(err.contains(needle), "{needle}: {err}");
        }

        // Completion offers what parses, and nothing refused.
        assert_eq!(RemoteCache::spec_param_type().literals(), ["hashout"]);
    }

    /// `key_on` and a boolean `remote` are independent: every pair parses, and
    /// neither moves the other.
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
    }

    /// What neither mode in which dependents need no run can go with, each
    /// refusal naming the setting as it was written.
    #[test]
    fn unrun_modes_need_a_plain_local_cache() {
        for (key, value) in [("key_on", "inputs"), ("remote", "hashout")] {
            for (other, needle) in [
                (("enabled", Value::Bool(false)), "enabled"),
                (("max_age_local", Value::String("1h".into())), "max_age"),
            ] {
                let mode = (key, Value::String(value.into()));
                let err = parse(dict([mode, other])).expect_err(needle);
                let err = format!("{err:#}");
                assert!(err.contains(needle), "{err}");
                assert!(
                    err.contains(&format!("`cache.{key} = \"{value}\"`")),
                    "{err}"
                );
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
