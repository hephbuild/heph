//! A published manifest read by url, for `heph tool plugin add` and
//! `check`: its bytes and their checksum, before any `.hephconfig` pins
//! it, and the checks `add` runs against this heph without fetching an
//! asset.

use std::io::Write;

use anyhow::Context as _;

use super::manifest::{self, MAX_MANIFEST_BYTES, Manifest, ManifestBase, ManifestOrigin, Platform};
use crate::engine::Engine;

/// A manifest fetched by url.
#[derive(Debug)]
pub struct Fetched {
    pub url: String,
    /// `sha256:<hex>` of its bytes: what a `url:` entry pins.
    pub checksum: String,
    pub manifest: Manifest,
}

/// Fetches the manifest at `url` (and nothing else), at most
/// [`MAX_MANIFEST_BYTES`] of it, and parses it as a `url:` manifest.
pub async fn fetch_manifest(url: &str) -> anyhow::Result<Fetched> {
    let shown = hcore::redact::redact_url(url);
    let mut body = Capped::default();
    let fetched = hfetch::Fetcher::default()
        .get_async(url, &mut body, |_| ())
        .await;
    // An oversized body stops the download. The parse below refuses it, with
    // the error to show.
    if !body.over() {
        fetched.with_context(|| format!("fetching plugin manifest {shown}"))?;
    }
    let manifest = manifest::parse_manifest_bytes(&body.bytes, &shown, ManifestOrigin::Url)?;
    Ok(Fetched {
        url: url.to_owned(),
        checksum: sha256(&body.bytes),
        manifest,
    })
}

/// What `add` checks before writing a pin, with no asset fetched: every
/// host is registered, runs its entries' kinds and accepts its `requires`,
/// and every start-up asset has a variant for this platform whose url
/// resolves against `base`.
pub fn check_installable(engine: &Engine, m: &Manifest, base: &ManifestBase) -> anyhow::Result<()> {
    engine.check_manifest_hosts(m)?;
    m.select_startup(&Platform::host(), base)?;
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// A body kept up to one byte past [`MAX_MANIFEST_BYTES`]: a write past
/// that fails, which stops the download.
#[derive(Default)]
struct Capped {
    bytes: Vec<u8>,
}

impl Capped {
    fn over(&self) -> bool {
        self.bytes.len() > MAX_MANIFEST_BYTES
    }
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.over() {
            return Err(std::io::Error::other("plugin manifest is over 1 MiB"));
        }
        let room = MAX_MANIFEST_BYTES + 1 - self.bytes.len();
        let take = buf.len().min(room);
        self.bytes
            .extend_from_slice(buf.get(..take).unwrap_or_default());
        Ok(take)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
