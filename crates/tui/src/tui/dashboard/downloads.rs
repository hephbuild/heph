//! The plugin assets being downloaded now, and the targets that wait for them:
//! the fold of `PluginAssetDownloadStart` and the five events beside it.
//!
//! A download is kept from its `Start` to its `End`. A wait is kept until its
//! own `WaitEnd` or its download's `End`, whichever comes first. So the memory
//! is bounded by the downloads and waits that go on. An event of a download
//! with no `Start` is ignored, because there is no name to show for it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use hcore::events::BuildEventKind;
use hcore::units::human_bytes;

use super::WaitWords;
use crate::tui::text::{clean_inline, cut_right};

/// How long a download or a wait for one lasts before the spotlight shows it.
const SPOT_AFTER_MS: u64 = 1_000;

/// The greatest width of a download's name beside its target, in columns. A
/// longer name is cut, so that the text after it still has room.
const NAME_MAX: usize = 40;

#[derive(Debug, Default)]
pub struct Downloads {
    /// By id. Ids go up, so the first is the one that started first.
    by_id: BTreeMap<u64, Download>,
    /// The downloads each waiting target waits for, and since when.
    waits: HashMap<String, BTreeMap<u64, u64>>,
}

/// One download under way.
#[derive(Debug, Clone, Default)]
pub struct Download {
    pub plugin: String,
    pub asset: String,
    pub since_ms: u64,
    pub bytes: u64,
    /// The size the server announced, if it did.
    pub total_bytes: Option<u64>,
    /// The attempt that failed, and why. Set only during the wait before a
    /// retry.
    pub retry: Option<(u32, String)>,
    /// `(since, addr)` of every waiting target.
    waiters: BTreeSet<(u64, String)>,
    /// Whether a target has waited for it.
    waited: bool,
}

impl Download {
    /// `go sdk`.
    pub fn name(&self) -> String {
        download_name(&self.plugin, &self.asset)
    }

    /// Whether a target of this run waits for it, or did. If the download
    /// fails, that target's own failure says why.
    pub fn had_waiter(&self) -> bool {
        self.waited
    }

    /// The text after `downloading` when the name comes before it:
    /// ` 12.0/40.0 MiB`, or `: attempt 1 failed (HTTP 503), retrying` during
    /// the wait before a retry.
    pub fn progress(&self) -> String {
        match &self.retry {
            Some((attempt, reason)) => format!(": attempt {attempt} failed ({reason}), retrying"),
            None => format!(" {}", bytes_text(self.bytes, self.total_bytes)),
        }
    }

    /// The text after `downloading`, with the name: `12.0/40.0 MiB of go sdk`,
    /// or `go sdk: attempt 1 failed (HTTP 503), retrying` during the wait
    /// before a retry. The bytes come first because a narrow row cuts the text
    /// from the right. `more` follows the name.
    fn words(&self, more: &str) -> String {
        let name = self.name();
        let name = cut_right(&name, NAME_MAX);
        match &self.retry {
            Some(_) => format!("{name}{more}{}", self.progress()),
            None => {
                let bytes = bytes_text(self.bytes, self.total_bytes);
                format!("{bytes} of {name}{more}")
            }
        }
    }
}

/// The name of a plugin's asset: `go sdk`. Control bytes are removed.
pub fn download_name(plugin: &str, asset: &str) -> String {
    clean_inline(&format!("{plugin} {asset}")).into_owned()
}

/// `12.0/40.0 MiB`; `512.0 KiB/40.0 MiB` when the units differ; `12.0 MiB`
/// without a total.
pub fn bytes_text(bytes: u64, total: Option<u64>) -> String {
    let done = human_bytes(bytes);
    let Some(total) = total.map(human_bytes) else {
        return done;
    };
    match (done.split_once(' '), total.split_once(' ')) {
        (Some((n, unit)), Some((_, of))) if unit == of => format!("{n}/{total}"),
        _ => format!("{done}/{total}"),
    }
}

impl Downloads {
    /// Folds an event at `at`. Returns the targets whose waits it changed.
    pub(super) fn apply(&mut self, kind: &BuildEventKind, at: u64) -> Vec<String> {
        match kind {
            BuildEventKind::PluginAssetDownloadStart { id, plugin, asset } => {
                self.by_id.entry(*id).or_insert_with(|| Download {
                    plugin: plugin.clone(),
                    asset: asset.clone(),
                    since_ms: at,
                    ..Download::default()
                });
            }
            BuildEventKind::PluginAssetDownloadProgress {
                id,
                bytes,
                total_bytes,
            } => {
                if let Some(d) = self.by_id.get_mut(id) {
                    d.bytes = *bytes;
                    d.total_bytes = *total_bytes;
                    d.retry = None;
                }
            }
            BuildEventKind::PluginAssetDownloadRetry {
                id,
                attempt,
                reason,
                ..
            } => {
                if let Some(d) = self.by_id.get_mut(id) {
                    d.retry = Some((*attempt, clean_inline(reason).into_owned()));
                }
            }
            BuildEventKind::PluginAssetDownloadEnd { id, .. } => {
                let waiters = self.by_id.remove(id).unwrap_or_default().waiters;
                let addrs: Vec<String> = waiters.into_iter().map(|(_, addr)| addr).collect();
                for addr in &addrs {
                    self.forget(addr, *id);
                }
                return addrs;
            }
            BuildEventKind::PluginAssetWaitStart { addr, id } => {
                if let Some(d) = self.by_id.get_mut(id) {
                    let waits = self.waits.entry(addr.clone()).or_default();
                    let since = *waits.entry(*id).or_insert(at);
                    d.waiters.insert((since, addr.clone()));
                    d.waited = true;
                    return vec![addr.clone()];
                }
            }
            BuildEventKind::PluginAssetWaitEnd { addr, id } => {
                if let Some(since) = self.forget(addr, *id) {
                    if let Some(d) = self.by_id.get_mut(id) {
                        d.waiters.remove(&(since, addr.clone()));
                    }
                    return vec![addr.clone()];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Drops `addr`'s wait for `id`. Returns when the wait started.
    fn forget(&mut self, addr: &str, id: u64) -> Option<u64> {
        let waits = self.waits.get_mut(addr)?;
        let since = waits.remove(&id);
        if waits.is_empty() {
            self.waits.remove(addr);
        }
        since
    }

    pub fn get(&self, id: u64) -> Option<&Download> {
        self.by_id.get(&id)
    }

    /// Whether nothing is held: no download, no wait.
    #[cfg(test)]
    pub(in crate::tui) fn is_empty(&self) -> bool {
        self.by_id.is_empty() && self.waits.is_empty()
    }

    /// Every wait, as `(addr, download, since)`, by address.
    pub fn waits(&self) -> Vec<(&str, &Download, u64)> {
        let mut out: Vec<_> = self
            .by_id
            .values()
            .flat_map(|d| d.waiters.iter().map(move |(t, a)| (a.as_str(), d, *t)))
            .collect();
        // Stable: a target's waits stay in the order the downloads started.
        out.sort_by_key(|(addr, ..)| *addr);
        out
    }

    pub fn is_waiting(&self, addr: &str) -> bool {
        self.waits.contains_key(addr)
    }

    /// What `addr` waits for: the download that started first, and how many
    /// more it waits for.
    pub fn wait_words(&self, addr: &str, now_ms: u64) -> Option<WaitWords> {
        let waits = self.waits.get(addr)?;
        let (id, since) = waits.first_key_value()?;
        let d = self.by_id.get(id)?;
        let more = match waits.len() {
            1 => String::new(),
            n => format!(" (+{} more)", n - 1),
        };
        let detail = d.words(&more);
        Some(WaitWords {
            phase: "downloading".to_owned(),
            row_detail: detail.clone(),
            detail,
            waited_ms: now_ms.saturating_sub(*since),
        })
    }

    /// The wait that started first, `(since, addr)`, once it has lasted
    /// [`SPOT_AFTER_MS`]. This reads one entry per download, however many
    /// targets wait.
    pub(in crate::tui) fn spot_wait(&self, now_ms: u64) -> Option<(u64, &str)> {
        self.by_id
            .values()
            .filter_map(|d| d.waiters.first())
            .min()
            .filter(|(since, _)| now_ms.saturating_sub(*since) >= SPOT_AFTER_MS)
            .map(|(since, addr)| (*since, addr.as_str()))
    }

    /// The first download that no target waits for, once it has lasted
    /// [`SPOT_AFTER_MS`].
    pub(in crate::tui) fn spot_alone(&self, now_ms: u64) -> Option<u64> {
        self.by_id
            .iter()
            .find(|(_, d)| d.waiters.is_empty())
            .filter(|(_, d)| now_ms.saturating_sub(d.since_ms) >= SPOT_AFTER_MS)
            .map(|(id, _)| *id)
    }
}
