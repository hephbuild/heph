//! How a store's environment is split between heph's own namespaces and the
//! ambient one.

use crate::client::transfer_opts;
use hplugin::cache_backend::BackendFailure;

/// How a store's settings bear on who signs its requests, for
/// [`SchemeEnv::split_signing`].
#[derive(Debug, Clone, Copy)]
pub struct Signing<K> {
    /// Whether a setting chooses who signs: a key, a token, a credential
    /// file, an endpoint or a flag that yields a credential. Answer `true`
    /// for any setting not known to be about something else, so one a later
    /// store version adds is kept out until it is classified.
    pub signs: fn(&K) -> bool,
    /// Whether the cache names a credential.
    pub credentialed: bool,
}

/// A setting in heph's own namespace that would choose who signs a cache
/// naming no credential. Refused rather than ignored: it was set for heph on
/// purpose, and only the cache's credential signs.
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

/// The environment one store builder should see, split by whether it was aimed
/// at heph.
///
/// Three sources can describe a store, in order of how specifically they name
/// it: this one cache (`HEPH_CACHE_<NAME>_*`), any cache of this kind
/// (`HEPH_<SCHEME>_*`), and the ambient cloud environment. **The most
/// specific source that says anything configures the store, alone** — the
/// sources never merge, not even with each other.
///
/// That is deliberate, because a credential set is atomic. Merging per key
/// would let an ambient session token left over from a cloud CLI login ride
/// along with a `HEPH_<SCHEME>_*` key pair meant for another provider,
/// signing every request with a token that key never issued — a 403 with no
/// trace of its cause in either the config or the variables the user set. So
/// naming one setting in a namespace means naming all of them there, which is
/// the point: the cache's credentials stop being a function of whatever else
/// the shell happens to carry.
///
/// A cache's own config file settings (its `endpoint`/`region`)
/// still win over all three — they are the repo's own statement of where its
/// cache lives.
///
/// A store that signs is split with [`SchemeEnv::split_signing`], which lets
/// no setting choosing who signs through from any of the three: only the
/// cache's credential signs.
#[derive(Debug, Default)]
pub struct SchemeEnv {
    /// `HEPH_<KIND>_*` entries: prefix stripped, name lowercased, each already
    /// validated against the builder's own `ConfigKey`.
    pub scoped: Vec<(String, String)>,
    /// Everything else, verbatim — the ambient environment the builder's own
    /// `from_env` would read. Empty whenever `scoped` is not.
    pub ambient: Vec<(String, String)>,
}

impl SchemeEnv {
    /// Split `env` around `prefixes` — most specific first — rejecting a scoped
    /// name the builder does not know.
    ///
    /// `K` is the builder's own config-key type, whose `FromStr` decides what is
    /// a real setting. Unlike the ambient environment — where most variables
    /// have nothing to do with object storage and silently skipping them is the
    /// only option — every `prefixes` entry is heph's namespace, so a name that
    /// does not parse is a typo. Failing here names it at engine startup instead
    /// of surfacing later as an unexplained missing credential. A typo is
    /// rejected even in a namespace this store ends up not using: it is still a
    /// mistake, and reporting it only once a *different* variable is unset would
    /// be the worst of both.
    pub fn split<K: std::str::FromStr>(
        prefixes: &[&str],
        env: impl IntoIterator<Item = (String, String)>,
    ) -> anyhow::Result<Self> {
        Self::split_with::<K>(prefixes, env, None)
    }

    /// [`split`](Self::split) for a store that signs its requests: no setting
    /// that chooses who signs survives, from any source. A cache is signed by
    /// the credential it names and by nothing else, and one that names none
    /// is sent unsigned.
    ///
    /// - In heph's own namespaces, such a setting was set for heph on
    ///   purpose. On a cache that names no credential it is refused, typed
    ///   ([`SigningSetting`], a refused credential, so the cache is off from
    ///   its first use): signing silently without it would turn a private
    ///   cache into a stream of refusals nobody can trace. On a credentialed
    ///   cache it is dropped: the credential is the only identity.
    /// - In the ambient environment it is dropped: a vendor's variables, and
    ///   whatever file or endpoint they name, are not heph's to read.
    ///
    /// Every other setting (where the store is, how to reach it) keeps its
    /// place.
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
        // One bucket per namespace, in the order given — most specific first.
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
        // The most specific namespace that says anything takes the store; the
        // ambient environment only survives if none of them did.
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

    /// The `(key, value)` list to fold onto a builder. Order *is* precedence,
    /// since `with_config` overwrites: the ambient environment first, then
    /// heph's fixed transfer settings — so a stray `TIMEOUT` in the environment,
    /// aimed at nothing in particular, cannot chop a multi-GiB transfer — then
    /// the scoped namespace last, because `HEPH_<KIND>_TIMEOUT` *is* aimed at
    /// this cache and gets the last word.
    pub fn opts(self, scheme: &str) -> Vec<(String, String)> {
        self.ambient
            .into_iter()
            .chain(transfer_opts(scheme))
            .chain(self.scoped)
            .collect()
    }
}

/// `str::strip_prefix`, case-insensitive over ASCII. Environment variable names
/// are conventionally uppercase, but nothing enforces it and a lowercase
/// `heph_cache_ci_key_id` should not silently become an ambient variable.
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
    /// a credential; where the store is keeps its place.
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

    /// In heph's namespaces a signing setting is refused, typed, on a cache
    /// naming no credential, and dropped on one that names one.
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
