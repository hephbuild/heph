//! How a store's environment is split between heph's own namespaces and the
//! ambient one.

use crate::client::transfer_opts;
use hplugin::cache_backend::BackendFailure;

/// Which settings of a store choose who signs its requests, for
/// [`SchemeEnv::split_signing`].
#[derive(Debug, Clone, Copy)]
pub struct Signing<K> {
    /// Whether a setting chooses who signs: a key, a token, a credential
    /// file, an endpoint or a flag that yields a credential. Answer `true`
    /// for any setting not known to be about something else. A setting that a
    /// later store version adds is then kept out until it is classified.
    pub signs: fn(&K) -> bool,
    /// Whether the cache names a credential.
    pub credentialed: bool,
}

/// A setting in heph's own namespace that would choose who signs the requests of
/// a cache that names no credential. It is refused and not ignored: somebody set
/// it for heph on purpose, but only the cache's credential signs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningSetting {
    /// The environment variable, as it was set.
    pub variable: String,
}

impl std::fmt::Display for SigningSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` would choose who signs this cache's requests, and heph does not read it: \
             only the credential the cache names (`credential:`) signs them. Unset it",
            self.variable
        )
    }
}

impl std::error::Error for SigningSetting {}

/// The environment one store builder should see, split by whether it was set for
/// heph.
///
/// Three sources can describe a store. From the most specific to the least:
/// this one cache (`HEPH_CACHE_<NAME>_*`), any cache of this kind
/// (`HEPH_<SCHEME>_*`), and the ambient cloud environment. **Only the most
/// specific source that has a setting configures the store.** The sources never
/// merge.
///
/// The reason is that the settings of one source belong together. With a merge
/// per key, an ambient session token from a cloud CLI login could join a
/// `HEPH_<SCHEME>_*` key pair meant for another provider. The store would then
/// answer 403, and neither the config nor the variables the user set would show
/// why. So a user who sets one setting in a namespace must set all of them there.
///
/// The settings in a cache's config (its `endpoint`/`region`) win over all three:
/// there the repo itself says where its cache is.
///
/// A store that signs is split with [`SchemeEnv::split_signing`]. It removes
/// every setting that chooses who signs, from all three sources: only the
/// cache's credential signs.
#[derive(Debug, Default)]
pub struct SchemeEnv {
    /// The entries of the most specific namespace that has any: prefix stripped,
    /// name lowercased, each already validated against the builder's own
    /// `ConfigKey`.
    pub scoped: Vec<(String, String)>,
    /// The ambient environment, which the builder's own `from_env` would read.
    /// Names and values are as they were set. Empty whenever `scoped` is not.
    pub ambient: Vec<(String, String)>,
}

impl SchemeEnv {
    /// Split `env` by `prefixes`, the most specific first. A name under one of
    /// them that the builder does not know is an error.
    ///
    /// `K` is the builder's own config-key type, whose `FromStr` decides what is
    /// a real setting. Every prefix is heph's own namespace, so a name there that
    /// does not parse is a typo. The error names it at once, instead of a missing
    /// credential later that nothing explains. In the ambient environment most
    /// variables have nothing to do with object storage, so those are kept
    /// without a check.
    ///
    /// A typo is an error even in a namespace that this store does not use.
    /// Otherwise it would show only after somebody unsets a *different* variable.
    pub fn split<K: std::str::FromStr>(
        prefixes: &[&str],
        env: impl IntoIterator<Item = (String, String)>,
    ) -> anyhow::Result<Self> {
        Self::split_with::<K>(prefixes, env, None)
    }

    /// [`split`](Self::split) for a store that signs its requests. It removes
    /// every setting that chooses who signs, from every source. Only the
    /// credential that a cache names signs its requests. The requests of a cache
    /// that names none are unsigned.
    ///
    /// - In heph's own namespaces, somebody set such a setting for heph on
    ///   purpose. On a cache that names no credential it is an error, typed as a
    ///   refused credential ([`SigningSetting`]), so the cache is off from its
    ///   first use. If heph ignored it, a private cache would refuse every
    ///   request and nothing would say why. On a cache that names a credential
    ///   it is dropped: that credential is the only identity.
    /// - In the ambient environment it is dropped: heph does not read a vendor's
    ///   variables, nor the file or endpoint they name.
    ///
    /// Every other setting (where the store is, how to reach it) is kept.
    pub fn split_signing<K: std::str::FromStr>(
        prefixes: &[&str],
        env: impl IntoIterator<Item = (String, String)>,
        signing: Signing<K>,
    ) -> anyhow::Result<Self> {
        Self::split_with(prefixes, env, Some(signing))
    }

    fn split_with<K: std::str::FromStr>(
        prefixes: &[&str],
        env: impl IntoIterator<Item = (String, String)>,
        signing: Option<Signing<K>>,
    ) -> anyhow::Result<Self> {
        let signs = |key: &K| signing.as_ref().is_some_and(|s| (s.signs)(key));
        // One bucket per namespace, in the order given: the most specific first.
        let mut buckets: Vec<(&str, Vec<(String, String)>)> = prefixes
            .iter()
            .map(|prefix| (*prefix, Vec::new()))
            .collect();
        let mut ambient = Vec::new();
        for (name, value) in env {
            let matched = buckets.iter_mut().find_map(|(prefix, bucket)| {
                let rest = strip_prefix_ascii_case(&name, prefix)?;
                Some((*prefix, rest.to_ascii_lowercase(), bucket))
            });
            let Some((prefix, key, bucket)) = matched else {
                // A store reads an ambient name lowercased.
                if !name
                    .to_ascii_lowercase()
                    .parse::<K>()
                    .is_ok_and(|k| signs(&k))
                {
                    ambient.push((name, value));
                }
                continue;
            };
            let Ok(parsed) = key.parse::<K>() else {
                anyhow::bail!(
                    "unknown remote cache setting `{name}`: `{prefix}` is heph's own \
                     namespace, and `{key}` is not a setting this store understands; remove it, \
                     or see the store's documentation for its settings"
                );
            };
            if signs(&parsed) {
                if signing.as_ref().is_some_and(|s| s.credentialed) {
                    continue;
                }
                return Err(BackendFailure::auth(anyhow::Error::new(SigningSetting {
                    variable: name,
                })));
            }
            bucket.push((key, value));
        }
        // The most specific namespace that has a setting configures the store.
        // The ambient environment is kept only when no namespace has one.
        let scoped = buckets
            .into_iter()
            .map(|(_, bucket)| bucket)
            .find(|bucket| !bucket.is_empty())
            .unwrap_or_default();
        if !scoped.is_empty() {
            ambient.clear();
        }
        Ok(Self { scoped, ambient })
    }

    /// The `(key, value)` list to fold onto a builder. A later entry wins, since
    /// `with_config` overwrites:
    /// 1. the ambient environment;
    /// 2. heph's fixed transfer settings, so an unrelated `TIMEOUT` in the
    ///    environment cannot cut a multi-GiB transfer;
    /// 3. the scoped namespace, because `HEPH_<KIND>_TIMEOUT` is meant for this
    ///    cache.
    pub fn opts(self, scheme: &str) -> Vec<(String, String)> {
        self.ambient
            .into_iter()
            .chain(transfer_opts(scheme))
            .chain(self.scoped)
            .collect()
    }
}

/// `str::strip_prefix`, case-insensitive over ASCII. Environment variable names
/// are uppercase by convention only, and a lowercase `heph_cache_ci_key_id` must
/// not silently become an ambient variable.
fn strip_prefix_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    // `split_at_checked` rather than indexing: a name shorter than the prefix,
    // or one whose first character is multi-byte, has no boundary there.
    let (head, rest) = s.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::cache_backend::FailureKind;

    /// A store's settings, as a test needs them: one that signs, one that
    /// does not.
    #[derive(Debug, PartialEq, Eq)]
    enum Key {
        SecretKey,
        Region,
    }

    impl std::str::FromStr for Key {
        type Err = ();
        fn from_str(s: &str) -> Result<Self, ()> {
            match s {
                "secret_key" | "store_secret_key" => Ok(Self::SecretKey),
                "region" | "store_region" => Ok(Self::Region),
                _ => Err(()),
            }
        }
    }

    fn signs(key: &Key) -> bool {
        *key == Key::SecretKey
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn split(pairs: &[(&str, &str)], credentialed: bool) -> anyhow::Result<SchemeEnv> {
        SchemeEnv::split_signing::<Key>(
            &["HEPH_CACHE_CI_", "HEPH_X_"],
            env(pairs),
            Signing {
                signs,
                credentialed,
            },
        )
    }

    /// An ambient signing setting is dropped whether or not the cache names
    /// a credential. A setting that says where the store is stays.
    #[test]
    fn an_ambient_signing_setting_is_dropped() {
        for credentialed in [false, true] {
            let got = split(
                &[
                    ("STORE_SECRET_KEY", "s"),
                    ("STORE_REGION", "r"),
                    ("PATH", "/bin"),
                ],
                credentialed,
            )
            .expect("split");
            assert_eq!(got.ambient, env(&[("STORE_REGION", "r"), ("PATH", "/bin")]));
            assert!(got.scoped.is_empty());
        }
    }

    /// In heph's namespaces, a signing setting is a typed error on a cache that
    /// names no credential. On a cache that names one, it is dropped.
    #[test]
    fn a_heph_signing_setting_is_refused_without_a_credential() {
        for name in [
            "HEPH_X_SECRET_KEY",
            "HEPH_CACHE_CI_SECRET_KEY",
            "heph_x_secret_key",
        ] {
            let Err(err) = split(&[(name, "s"), ("HEPH_X_REGION", "r")], false) else {
                panic!("{name}: not refused");
            };
            assert_eq!(BackendFailure::kind_of(&err), FailureKind::Auth, "{name}");
            let refused = err
                .chain()
                .find_map(|e| e.downcast_ref::<SigningSetting>())
                .expect("typed");
            assert_eq!(refused.variable, name);
            assert!(format!("{err:#}").contains("`credential:`"), "{err:#}");
        }
        let got = split(&[("HEPH_X_SECRET_KEY", "s"), ("HEPH_X_REGION", "r")], true)
            .expect("credentialed");
        assert_eq!(got.scoped, env(&[("region", "r")]));
    }
}
