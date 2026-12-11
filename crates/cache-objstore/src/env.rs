//! How a store's environment is split between heph's own namespaces and the
//! ambient one.

use crate::client::transfer_opts;

/// The environment one store builder should see, split by whether it was aimed
/// at heph.
///
/// Three sources can describe a store, in order of how specifically they name
/// it: this one cache (`HEPH_CACHE_<NAME>_*`), any cache of this kind
/// (`HEPH_S3_*` and friends), and the ambient cloud environment. **The most
/// specific source that says anything configures the store, alone** — the
/// sources never merge, not even with each other.
///
/// That is deliberate, because a credential set is atomic. Merging per key
/// would let an `AWS_SESSION_TOKEN` left over from an SSO login ride along with
/// a `HEPH_S3_ACCESS_KEY_ID` / `HEPH_S3_SECRET_ACCESS_KEY` pair meant for R2,
/// signing every request with a token that key never issued — a 403 with no
/// trace of its cause in either the config or the variables the user set. So
/// naming one setting in a namespace means naming all of them there, which is
/// the point: the cache's credentials stop being a function of whatever else
/// the shell happens to carry.
///
/// A cache's own config file settings (an S3 cache's `endpoint`/`region`)
/// still win over all three — they are the repo's own statement of where its
/// cache lives.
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
                ambient.push((name, value));
                continue;
            };
            if key.parse::<K>().is_err() {
                anyhow::bail!(
                    "unknown remote cache setting `{name}`: `{prefix}` is heph's own \
                     namespace, and `{key}` is not a setting this store understands"
                );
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
/// `heph_s3_access_key_id` should not silently become an ambient variable.
fn strip_prefix_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    // `split_at_checked` rather than indexing: a name shorter than the prefix,
    // or one whose first character is multi-byte, has no boundary there.
    let (head, rest) = s.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}
