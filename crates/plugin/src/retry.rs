//! A target's effective retry policy, resolved field by field (I4): the
//! target's own `retry` first, then the default its driver advertises, then
//! the engine's defaults. A pure function of the two declarations, so the
//! engine resolves it only on the failure path, and `heph inspect` shows the
//! same answer with where each field came from.

use crate::provider::RetrySpec;
use hcore::hasync::retry::Backoff;
use std::time::Duration;

/// The engine's `max_retries` when no declaration says one.
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// The engine's wait before the first retry.
pub const DEFAULT_INITIAL: Duration = Duration::from_secs(1);
/// The engine's longest wait.
pub const DEFAULT_MAX: Duration = Duration::from_secs(30);
/// The engine's backoff multiplier.
pub const DEFAULT_MULTIPLIER: f64 = 2.0;

/// Where a field of a resolved policy came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RetrySource {
    /// The target's own `retry`.
    Target,
    /// The default the target's driver advertises.
    Driver,
    /// The engine's default: neither declaration says it.
    Engine,
}

impl RetrySource {
    /// The source as `--json` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Driver => "driver",
            Self::Engine => "engine",
        }
    }

    /// Whether a field from `self` takes precedence over one from `other`:
    /// the target over its driver, either over the engine.
    fn outranks(self, other: Self) -> bool {
        fn rank(s: RetrySource) -> u8 {
            match s {
                RetrySource::Target => 2,
                RetrySource::Driver => 1,
                RetrySource::Engine => 0,
            }
        }
        rank(self) > rank(other)
    }
}

impl std::fmt::Display for RetrySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A resolved field and where it came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sourced<T> {
    pub value: T,
    pub source: RetrySource,
}

/// Whether a resolved policy retries at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyState {
    /// Neither the target nor its driver declares a policy: a retryable
    /// failure fails as it is (outcome `no_policy`).
    NoPolicy,
    /// A declaration turned it off (`retry = False`, `{"enabled": False}`):
    /// outcome `disabled`.
    Disabled,
    /// On, for up to [`RetryPolicy::max_retries`] retries (0 retries none).
    Enabled,
}

/// A target's effective retry policy (I4), every field with its source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    pub enabled: Sourced<bool>,
    pub max_retries: Sourced<u32>,
    pub initial: Sourced<Duration>,
    pub max: Sourced<Duration>,
    pub multiplier: Sourced<f64>,
}

impl RetryPolicy {
    /// The policy of a target declaring `target` whose driver advertises
    /// `driver`, each field from the first that declares it.
    ///
    /// `enabled`: a present declaration that does not say it is on (a map
    /// with no `enabled`, a driver's advertised default), so a driver's
    /// default turns retrying on and the target's `retry = False` turns it
    /// back off. With neither declared it is off, from the engine: no policy.
    pub fn resolve(target: Option<&RetrySpec>, driver: Option<&RetrySpec>) -> Self {
        fn pick<T>(
            target: Option<&RetrySpec>,
            driver: Option<&RetrySpec>,
            field: impl Fn(&RetrySpec) -> Option<T>,
            default: T,
        ) -> Sourced<T> {
            if let Some(value) = target.and_then(&field) {
                return Sourced {
                    value,
                    source: RetrySource::Target,
                };
            }
            if let Some(value) = driver.and_then(&field) {
                return Sourced {
                    value,
                    source: RetrySource::Driver,
                };
            }
            Sourced {
                value: default,
                source: RetrySource::Engine,
            }
        }
        let enabled = match (target, driver) {
            (Some(t), _) => Sourced {
                value: t.enabled.unwrap_or(true),
                source: RetrySource::Target,
            },
            (None, Some(d)) => Sourced {
                value: d.enabled.unwrap_or(true),
                source: RetrySource::Driver,
            },
            (None, None) => Sourced {
                value: false,
                source: RetrySource::Engine,
            },
        };
        let initial = pick(target, driver, |s| s.backoff.initial(), DEFAULT_INITIAL);
        let mut max = pick(target, driver, |s| s.backoff.max(), DEFAULT_MAX);
        // A wait declared above a ceiling that a *lower* source set (a
        // target's `initial: 60s` over the engine's 30s max) raises that
        // ceiling: the more specific declaration wins, and the policy never
        // has `initial > max`. Each spec's own check refuses `initial > max`
        // within one declaration, so equal sources never get here.
        if initial.value > max.value && initial.source.outranks(max.source) {
            max = initial;
        }
        Self {
            enabled,
            max_retries: pick(target, driver, |s| s.max_retries, DEFAULT_MAX_RETRIES),
            initial,
            max,
            multiplier: pick(target, driver, |s| s.backoff.multiplier, DEFAULT_MULTIPLIER),
        }
    }

    /// Whether the policy retries at all, and if not, why.
    pub fn state(&self) -> PolicyState {
        match (self.enabled.value, self.enabled.source) {
            (true, _) => PolicyState::Enabled,
            (false, RetrySource::Engine) => PolicyState::NoPolicy,
            (false, _) => PolicyState::Disabled,
        }
    }

    /// The retries this policy allows after the first attempt: 0 unless
    /// [`Enabled`](PolicyState::Enabled).
    pub fn retries(&self) -> u32 {
        match self.state() {
            PolicyState::Enabled => self.max_retries.value,
            PolicyState::NoPolicy | PolicyState::Disabled => 0,
        }
    }

    /// "Attempt n of M": `M`, the first attempt plus every retry allowed.
    pub fn max_attempts(&self) -> u32 {
        self.retries().saturating_add(1)
    }

    /// The waits between attempts.
    pub fn backoff(&self) -> Backoff {
        Backoff {
            initial: self.initial.value,
            max: self.max.value,
            multiplier: self.multiplier.value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::RetryBackoff;

    /// What a driver advertises in D1: five retries, from 500ms up to 8s.
    fn driver_default() -> RetrySpec {
        RetrySpec {
            enabled: None,
            max_retries: Some(5),
            backoff: RetryBackoff {
                initial_ms: Some(500),
                max_ms: Some(8_000),
                multiplier: None,
            },
        }
    }

    fn sources(p: &RetryPolicy) -> [RetrySource; 5] {
        [
            p.enabled.source,
            p.max_retries.source,
            p.initial.source,
            p.max.source,
            p.multiplier.source,
        ]
    }

    /// Neither declares: no policy, everything the engine's, no retry.
    #[test]
    fn policy_resolution_nothing_declared_is_no_policy() {
        let p = RetryPolicy::resolve(None, None);
        assert_eq!(p.state(), PolicyState::NoPolicy);
        assert_eq!(p.retries(), 0);
        assert_eq!(p.max_attempts(), 1);
        assert_eq!(sources(&p), [RetrySource::Engine; 5]);
    }

    /// `retry = True` alone: on, with the engine's defaults.
    #[test]
    fn policy_resolution_true_takes_the_engine_defaults() {
        let p = RetryPolicy::resolve(Some(&RetrySpec::on()), None);
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(p.enabled.source, RetrySource::Target);
        assert_eq!(p.max_retries.value, DEFAULT_MAX_RETRIES);
        assert_eq!(p.max_attempts(), 4, "attempt n of max_retries + 1");
        assert_eq!(
            p.backoff(),
            Backoff {
                initial: Duration::from_secs(1),
                max: Duration::from_secs(30),
                multiplier: 2.0,
            }
        );
        assert_eq!(
            sources(&p),
            [
                RetrySource::Target,
                RetrySource::Engine,
                RetrySource::Engine,
                RetrySource::Engine,
                RetrySource::Engine,
            ]
        );
    }

    /// `retry = True` over a driver's default: the driver's fields.
    #[test]
    fn policy_resolution_true_over_a_driver_default_takes_the_drivers() {
        let d = driver_default();
        let p = RetryPolicy::resolve(Some(&RetrySpec::on()), Some(&d));
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(p.max_retries.value, 5);
        assert_eq!(p.initial.value, Duration::from_millis(500));
        assert_eq!(p.max.value, Duration::from_secs(8));
        assert_eq!(
            sources(&p),
            [
                RetrySource::Target,
                RetrySource::Driver,
                RetrySource::Driver,
                RetrySource::Driver,
                RetrySource::Engine,
            ]
        );
    }

    /// A driver's default alone turns retrying on, from the driver.
    #[test]
    fn policy_resolution_a_driver_default_alone_is_on() {
        let d = driver_default();
        let p = RetryPolicy::resolve(None, Some(&d));
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(p.enabled.source, RetrySource::Driver);
        assert_eq!(p.max_attempts(), 6);
    }

    /// `retry = False` and `{"enabled": False}` turn a driver's default off:
    /// disabled, not "no policy".
    #[test]
    fn policy_resolution_false_disables_a_driver_default() {
        let d = driver_default();
        let map_off = RetrySpec {
            enabled: Some(false),
            max_retries: Some(9),
            ..RetrySpec::default()
        };
        for t in [RetrySpec::off(), map_off] {
            let p = RetryPolicy::resolve(Some(&t), Some(&d));
            assert_eq!(p.state(), PolicyState::Disabled, "{t:?}");
            assert_eq!(p.retries(), 0, "{t:?}");
            assert_eq!(p.max_attempts(), 1, "{t:?}");
            assert_eq!(p.enabled.source, RetrySource::Target);
        }
        let p = RetryPolicy::resolve(Some(&RetrySpec::off()), None);
        assert_eq!(p.state(), PolicyState::Disabled);
    }

    /// `{}`: enabled, every field inherited.
    #[test]
    fn policy_resolution_empty_map_is_on_and_inherits() {
        let empty = RetrySpec::default();
        let d = driver_default();
        let p = RetryPolicy::resolve(Some(&empty), Some(&d));
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(
            p.max_retries,
            Sourced {
                value: 5,
                source: RetrySource::Driver
            }
        );
        let p = RetryPolicy::resolve(Some(&empty), None);
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(p.max_retries.value, DEFAULT_MAX_RETRIES);
    }

    /// `{"max_retries": 0}` over a driver's default: on, and no retries.
    #[test]
    fn policy_resolution_zero_retries_over_a_default_retries_none() {
        let zero = RetrySpec {
            max_retries: Some(0),
            ..RetrySpec::default()
        };
        let p = RetryPolicy::resolve(Some(&zero), Some(&driver_default()));
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(
            p.max_retries,
            Sourced {
                value: 0,
                source: RetrySource::Target
            }
        );
        assert_eq!(p.retries(), 0);
        assert_eq!(p.max_attempts(), 1);
    }

    /// `retry = 5`: on, five retries, the rest inherited.
    #[test]
    fn policy_resolution_int_is_max_retries() {
        let p = RetryPolicy::resolve(Some(&RetrySpec::retries(5)), None);
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(
            p.max_retries,
            Sourced {
                value: 5,
                source: RetrySource::Target
            }
        );
        assert_eq!(p.max_attempts(), 6);
        assert_eq!(p.initial.source, RetrySource::Engine);
    }

    /// Field by field: each field from the first declaration that says it.
    #[test]
    fn policy_resolution_merges_field_by_field() {
        let t = RetrySpec {
            enabled: None,
            max_retries: None,
            backoff: RetryBackoff {
                initial_ms: Some(2_000),
                max_ms: None,
                multiplier: Some(3.0),
            },
        };
        let d = RetrySpec {
            enabled: None,
            max_retries: Some(7),
            backoff: RetryBackoff {
                initial_ms: Some(100),
                max_ms: Some(60_000),
                multiplier: Some(1.5),
            },
        };
        let p = RetryPolicy::resolve(Some(&t), Some(&d));
        assert_eq!(p.state(), PolicyState::Enabled);
        assert_eq!(
            p.backoff(),
            Backoff {
                initial: Duration::from_secs(2),
                max: Duration::from_secs(60),
                multiplier: 3.0,
            }
        );
        assert_eq!(p.max_retries.value, 7);
        assert_eq!(
            sources(&p),
            [
                RetrySource::Target,
                RetrySource::Driver,
                RetrySource::Target,
                RetrySource::Driver,
                RetrySource::Target,
            ]
        );
    }

    /// An `initial` above a ceiling a lower source set raises the ceiling,
    /// with `initial`'s source; a ceiling the same or a higher source set
    /// stays.
    #[test]
    fn policy_resolution_initial_over_a_lower_sources_max_raises_it() {
        let initial = |ms| RetrySpec {
            backoff: RetryBackoff {
                initial_ms: Some(ms),
                ..RetryBackoff::default()
            },
            ..RetrySpec::default()
        };
        // Target `initial: 60s` over the engine's 30s max.
        let p = RetryPolicy::resolve(Some(&initial(60_000)), None);
        let raised = Sourced {
            value: Duration::from_secs(60),
            source: RetrySource::Target,
        };
        assert_eq!(p.initial, raised);
        assert_eq!(p.max, raised);

        // Target `initial: 10s` over the driver's 8s max.
        let p = RetryPolicy::resolve(Some(&initial(10_000)), Some(&driver_default()));
        assert_eq!(
            p.max,
            Sourced {
                value: Duration::from_secs(10),
                source: RetrySource::Target,
            }
        );

        // A driver's `initial: 45s` over the engine's 30s max.
        let p = RetryPolicy::resolve(Some(&RetrySpec::on()), Some(&initial(45_000)));
        assert_eq!(
            p.max,
            Sourced {
                value: Duration::from_secs(45),
                source: RetrySource::Driver,
            }
        );

        // Under the ceiling: the ceiling is untouched.
        let p = RetryPolicy::resolve(Some(&initial(2_000)), None);
        assert_eq!(
            p.max,
            Sourced {
                value: DEFAULT_MAX,
                source: RetrySource::Engine,
            }
        );

        // The target's own max is the higher source: it stays, even below
        // the driver's initial.
        let t = RetrySpec {
            backoff: RetryBackoff {
                max_ms: Some(100),
                ..RetryBackoff::default()
            },
            ..RetrySpec::default()
        };
        let p = RetryPolicy::resolve(Some(&t), Some(&driver_default()));
        assert_eq!(
            p.max,
            Sourced {
                value: Duration::from_millis(100),
                source: RetrySource::Target,
            }
        );
    }

    /// D6's checks, whoever declared the spec.
    #[test]
    fn retry_spec_check_refuses_what_d6_refuses() {
        let ok = [
            RetrySpec::on(),
            RetrySpec::retries(RetrySpec::MAX_RETRIES),
            RetrySpec {
                backoff: RetryBackoff {
                    initial_ms: Some(0),
                    max_ms: Some(0),
                    multiplier: Some(1.0),
                },
                ..RetrySpec::default()
            },
        ];
        for s in ok {
            s.check().unwrap_or_else(|e| panic!("{s:?}: {e:#}"));
        }
        let bad = |backoff: RetryBackoff| RetrySpec {
            backoff,
            ..RetrySpec::default()
        };
        for (s, says) in [
            (RetrySpec::retries(101), "at most 100"),
            (
                bad(RetryBackoff {
                    multiplier: Some(0.5),
                    ..RetryBackoff::default()
                }),
                "at least 1",
            ),
            (
                bad(RetryBackoff {
                    multiplier: Some(f64::NAN),
                    ..RetryBackoff::default()
                }),
                "finite",
            ),
            (
                bad(RetryBackoff {
                    multiplier: Some(f64::INFINITY),
                    ..RetryBackoff::default()
                }),
                "finite",
            ),
            (
                bad(RetryBackoff {
                    initial_ms: Some(2),
                    max_ms: Some(1),
                    multiplier: None,
                }),
                "must not be longer",
            ),
        ] {
            let e = s.check().expect_err("refused");
            assert!(format!("{e:#}").contains(says), "{s:?}: {e:#}");
        }
    }
}
