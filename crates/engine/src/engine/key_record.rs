//! D8: the typed record of what one hashed input contributes to its
//! consumer's key, the one source for the `HEPH_DEBUG_HASH` trace, the
//! stale-rebuild report and `heph inspect hashin --inputs`.
//!
//! A record is built from [`keyed_entries`], the very selection the key's
//! bytes are written from, so it cannot say a different thing than the key
//! did. It is built only when someone reads it (a trace note, `--inputs`):
//! the key itself never allocates one.

use crate::engine::Engine;
use crate::engine::driver::targetdef::{DependentsKey, Input, InputMode};
use crate::engine::expand::Via;
use crate::engine::meta::{DepKey, keyed_entries, selects};
use crate::engine::realize::Unrealized;
use crate::engine::request_state::RequestState;
use crate::engine::result::ran_at;
use hmodel::htaddr::Addr;
use hplugin::eresult::{ArtifactMeta, MetaKind};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The key format `hashin` writes today (K6).
pub const KEY_FORMAT_NAME: &str = "k2";

/// `heph inspect hashin --inputs`: a target's key and the record of each of
/// its hashed inputs, in expansion order.
#[derive(Debug)]
pub struct KeyReport {
    pub hashin: String,
    pub inputs: Vec<KeyRecord>,
}

/// What one hashed input contributes to its consumer's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct KeyRecord {
    /// The dep, without its selection or filters.
    pub addr: Addr,
    /// How the consumer takes it: `standard`, `link` or `tool`.
    pub mode: KeyMode,
    /// The group this input came through, when it is a group's member or a
    /// group's inherited `transitive`; null for the target's own input.
    pub via: Option<KeyVia>,
    /// The output group the reference selects, or `all`.
    pub selection: String,
    /// The reference's filters, sorted: bound into the key.
    pub filters: Vec<String>,
    /// Whether filters narrow what is staged while the key still reads the
    /// whole selected artifacts (an edit elsewhere in them reruns).
    pub filters_ignored_by_content: bool,
    /// What the dep's entries are made of: its real output hashes, or, for a
    /// `cache.key_on = "inputs"` dep, its own `hashin`. Absent (an older
    /// heph's output) means `output`.
    pub keyed_on: KeyedOn,
    /// Where the hashes of a `cache.remote = "hashout"` dep came from this
    /// time; null for any other dep, and it can differ between two runs.
    pub hashes_from: Option<HashesFrom>,
    /// Each entry of the dep's result the key reads, sorted by
    /// `(group, kind, hashout)`. With `keyed_on` `inputs` each `hashout`
    /// stands in for the real one.
    pub keyed: Vec<KeyedEntry>,
    /// Each output group of the dep the key does not read, sorted.
    pub skipped: Vec<SkippedGroup>,
}

/// An input's mode, as its key record binds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyMode {
    Standard,
    Link,
    Tool,
}

/// What a dep's key entries are made of: [`DependentsKey`], in the words of
/// `cache.key_on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyedOn {
    /// The hashes of its real output.
    Output,
    /// Its own `hashin`: a change of its output alone reruns no dependent.
    Inputs,
}

impl From<DependentsKey> for KeyedOn {
    fn from(key: DependentsKey) -> Self {
        match key {
            DependentsKey::Hashout | DependentsKey::PublishedHashout => Self::Hashout,
            DependentsKey::Hashin => Self::Hashin,
        }
    }
}

impl KeyedOn {
    /// What a text listing adds to the dep's line: nothing for `output`, the
    /// usual case.
    pub fn text(self) -> &'static str {
        match self {
            Self::Output => "",
            Self::Inputs => " keyed_on=inputs",
        }
    }
}

/// Where the hashes of a `"hashout"` dep came from (D9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum HashesFrom {
    /// Its entry in the local cache: it ran on this machine before.
    Local,
    /// The hashes published for it, which it was not run to check.
    Published,
    /// It ran just now, to find them out.
    Run,
}

impl HashesFrom {
    /// What a text listing adds to the dep's line.
    pub fn text(self) -> &'static str {
        match self {
            Self::Local => " hashes_from=local",
            Self::Published => " hashes_from=published",
            Self::Run => " hashes_from=run",
        }
    }
}

/// Where an input came from (D8, D13): `group` is the outermost group, and
/// `name` the dep name it was taken under there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct KeyVia {
    pub group: Addr,
    /// The dep name in `group`, or the selection passed through an unnamed
    /// group; empty when there is neither.
    pub name: String,
    pub reason: ViaReason,
}

/// Why an input is there through its group: additive only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum ViaReason {
    /// The consumer's reference to the group selected it.
    Selected,
    /// Merged from the `transitive` of a member of a group with named deps,
    /// whatever name the consumer selected (accepted exemption E-T).
    TransitiveAllNames,
}

/// One entry of a dep's result its consumer's key reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct KeyedEntry {
    /// The output group it belongs to.
    pub group: String,
    pub kind: KeyKind,
    pub hashout: String,
    pub reason: KeyedReason,
}

/// What an entry is: an output, or a support file of its group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    Output,
    Support,
}

/// Why the key reads an entry: additive only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyedReason {
    /// The reference selects its group.
    SelectedGroup,
    /// The reference selects no group, so every one.
    AllGroups,
    /// A support file is keyed whatever the selection (K5).
    SupportAlwaysKeyed,
}

/// An output group of the dep the key does not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct SkippedGroup {
    pub group: String,
    pub reason: KeySkipReason,
}

/// Why a group is not keyed: additive only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeySkipReason {
    NotSelected,
}

impl KeyKind {
    fn of(kind: MetaKind) -> Option<Self> {
        match kind {
            MetaKind::Output => Some(Self::Output),
            MetaKind::Support => Some(Self::Support),
            MetaKind::Opaque => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Support => "support",
        }
    }
}

impl KeyedReason {
    /// The JSON spelling, for text output.
    pub fn name(self) -> &'static str {
        match self {
            Self::SelectedGroup => "selected_group",
            Self::AllGroups => "all_groups",
            Self::SupportAlwaysKeyed => "support_always_keyed",
        }
    }
}

impl KeyRecord {
    /// The record of `input` over its dep's `meta`: what [`keyed_entries`]
    /// keys, and what it leaves out. `keyed_on` says what those entries are
    /// made of. Fails as `keyed_entries` does, on an entry that cannot be
    /// keyed.
    pub(crate) fn of(
        input: &Input,
        keyed_on: DependentsKey,
        meta: &[ArtifactMeta],
        via: Option<KeyVia>,
    ) -> anyhow::Result<Self> {
        let r = &input.r#ref;
        let mut keyed: Vec<KeyedEntry> = keyed_entries(r, meta)?
            .filter_map(|m| {
                let kind = KeyKind::of(m.kind)?;
                let reason = match (kind, &r.output) {
                    (KeyKind::Support, _) => KeyedReason::SupportAlwaysKeyed,
                    (KeyKind::Output, Some(_)) => KeyedReason::SelectedGroup,
                    (KeyKind::Output, None) => KeyedReason::AllGroups,
                };
                Some(KeyedEntry {
                    group: m.group.clone(),
                    kind,
                    hashout: m.hashout.clone(),
                    reason,
                })
            })
            .collect();
        keyed.sort_unstable_by(|a, b| {
            (a.group.as_str(), a.kind, a.hashout.as_str()).cmp(&(
                b.group.as_str(),
                b.kind,
                b.hashout.as_str(),
            ))
        });

        let mut skipped: Vec<&str> = meta
            .iter()
            .filter(|m| m.kind == MetaKind::Output && !selects(r, &m.group))
            .map(|m| m.group.as_str())
            .collect();
        skipped.sort_unstable();
        skipped.dedup();

        let mut filters = r.filters.clone();
        filters.sort_unstable();
        Ok(Self {
            addr: r.r#ref.clone(),
            mode: match input.mode {
                InputMode::Standard => KeyMode::Standard,
                InputMode::Link => KeyMode::Link,
                InputMode::Tool => KeyMode::Tool,
            },
            via,
            selection: r.output.clone().unwrap_or_else(|| "all".to_owned()),
            filters_ignored_by_content: !filters.is_empty(),
            filters,
            keyed_on: keyed_on.into(),
            // Not the key's to know: `key_report` says it.
            hashes_from: None,
            keyed,
            skipped: skipped
                .into_iter()
                .map(|group| SkippedGroup {
                    group: group.to_owned(),
                    reason: KeySkipReason::NotSelected,
                })
                .collect(),
        })
    }
}

/// One line: the dep, how it was selected and where it came from, then each
/// keyed entry as `kind|group hashout` and each skipped group. What the
/// `HEPH_DEBUG_HASH` trace notes per record.
impl std::fmt::Display for KeyRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match self.mode {
            KeyMode::Standard => "dep",
            KeyMode::Link => "link",
            KeyMode::Tool => "tool",
        };
        write!(
            f,
            "{mode} {} selection={}",
            self.addr.format(),
            self.selection
        )?;
        if !self.filters.is_empty() {
            write!(f, " filters=[{}]", self.filters.join(","))?;
        }
        f.write_str(self.keyed_on.text())?;
        if let Some(via) = &self.via {
            write!(f, " (via {})", via.display())?;
        }
        f.write_str(":")?;
        for e in &self.keyed {
            write!(f, " {}|{} {}", e.kind.name(), e.group, e.hashout)?;
        }
        for s in &self.skipped {
            write!(f, " skipped|{}", s.group)?;
        }
        Ok(())
    }
}

impl KeyVia {
    fn selected(via: &Via) -> Self {
        Self {
            group: via.group.clone(),
            name: via.name.clone(),
            reason: ViaReason::Selected,
        }
    }

    /// `//p:G|name`, or `//p:G` with no name; with the E-T tag when inherited.
    pub fn display(&self) -> String {
        let mut s = self.group.format();
        if !self.name.is_empty() {
            s.push('|');
            s.push_str(&self.name);
        }
        if self.reason == ViaReason::TransitiveAllNames {
            s.push_str(", transitive_all_names");
        }
        s
    }
}

/// The `(group, kind)` pairs whose entries differ between `was` and `now`, a
/// target's keyed entries before and after a re-run, sorted: what the
/// stale-rebuild report names (D8). Each pair's hashouts are compared as a
/// multiset, so an order change is no change.
pub(crate) fn changed_groups(was: &[ArtifactMeta], now: &[ArtifactMeta]) -> Vec<(String, KeyKind)> {
    type ByGroup<'m> = BTreeMap<(&'m str, KeyKind), Vec<&'m str>>;
    fn by_group(meta: &[ArtifactMeta]) -> ByGroup<'_> {
        let mut map = ByGroup::new();
        for m in meta {
            if let Some(kind) = KeyKind::of(m.kind) {
                map.entry((m.group.as_str(), kind))
                    .or_default()
                    .push(m.hashout.as_str());
            }
        }
        map.values_mut().for_each(|v| v.sort_unstable());
        map
    }
    let (was, now) = (by_group(was), by_group(now));
    let mut changed: Vec<(&str, KeyKind)> = was
        .keys()
        .chain(now.keys())
        .filter(|key| was.get(*key) != now.get(*key))
        .copied()
        .collect();
    changed.sort_unstable();
    changed.dedup();
    changed
        .into_iter()
        .map(|(group, kind)| (group.to_owned(), kind))
        .collect()
}

/// Where `rs` got the hashes in `key`, those of `addr`, a `"hashout"` target.
fn hashes_from(rs: &RequestState, addr: &Addr, key: &DepKey) -> HashesFrom {
    let read = |t: &Unrealized| t.addr == *addr && t.read.is_some();
    if key.realize.iter().any(read) {
        HashesFrom::Published
    } else if ran_at(rs, addr, rs.generation()) {
        HashesFrom::Run
    } else {
        HashesFrom::Local
    }
}

impl Engine {
    /// The key of `addr` and the record of each of its hashed inputs (D8),
    /// for `heph inspect hashin --inputs`. Every read is memoized on `rs`,
    /// so the records describe the very results the key was computed from.
    pub async fn key_report(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<KeyReport> {
        loop {
            let meta = Arc::clone(&self).current_meta(rs.clone(), addr).await?;
            let inputs = self.key_records(&rs, addr).await?;
            // Another caller on `rs` can have shown published hashes to be
            // wrong since: the records are then of a later key than `meta`.
            if rs.generation() == meta.generation {
                return Ok(KeyReport {
                    hashin: meta.hashin,
                    inputs,
                });
            }
        }
    }

    async fn key_records(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Vec<KeyRecord>> {
        let rs = rs.with_parent(addr.clone());
        let def = Arc::clone(self).get_def_no_track(rs.clone(), addr).await?;
        let expanded = Arc::clone(self)
            .expanded_inputs_for(rs.clone(), addr)
            .await?;
        let mut inputs = Vec::new();
        for (idx, (input, dep)) in expanded.with_defs().enumerate() {
            if !input.hashed {
                continue;
            }
            let dep = &dep.target_def;
            let key = Arc::clone(self).dep_key(rs.clone(), dep).await?;
            let via = match expanded.via(idx) {
                Some(via) => Some(KeyVia::selected(via)),
                None => self.inherited_via(&rs, &def, input).await?,
            };
            let mut record = KeyRecord::of(input, key.keyed_on, &key.entries, via)?;
            record.hashes_from = match key.keyed_on {
                DependentsKey::PublishedHashout => Some(hashes_from(&rs, &dep.addr, &key)),
                DependentsKey::Hashout | DependentsKey::Hashin => None,
            };
            inputs.push(record);
        }
        Ok(inputs)
    }

    /// E-T: when `input` was merged from the `transitive` of a member of a
    /// group with named deps, that group and the member's name there.
    async fn inherited_via(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &crate::engine::result::ExtendedTargetDef,
        input: &Input,
    ) -> anyhow::Result<Option<KeyVia>> {
        let Some(decl) = def.merged_transitives.get(input) else {
            return Ok(None);
        };
        let (Some(group), Some(member)) = (decl.via.first(), decl.via.get(1)) else {
            return Ok(None);
        };
        let group_def = Arc::clone(self).get_def_no_track(rs.clone(), group).await?;
        let group_def = &group_def.target_def;
        if !group_def.transparent || !crate::engine::group_select::names_deps(group_def) {
            return Ok(None);
        }
        let name = group_def
            .inputs
            .iter()
            .find(|i| i.r#ref.r#ref == *member)
            .map(|i| i.dep_name.clone())
            .unwrap_or_default();
        Ok(Some(KeyVia {
            group: group.clone(),
            name,
            reason: ViaReason::TransitiveAllNames,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(hashout: &str, group: &str) -> ArtifactMeta {
        ArtifactMeta::output(hashout, group)
    }

    fn sup(hashout: &str, group: &str) -> ArtifactMeta {
        ArtifactMeta::support(hashout, group)
    }

    /// D8: the stale-rebuild report names the group and kind whose bytes
    /// moved, not merely that the target's outputs did.
    #[test]
    fn stale_rebuild_report_names_group() {
        let was = [out("1", "bin"), out("2", "lib"), sup("3", "lib")];
        // `lib`'s support file moved; `bin` reordered nothing.
        let now = [sup("4", "lib"), out("2", "lib"), out("1", "bin")];
        assert_eq!(
            changed_groups(&was, &now),
            [("lib".to_owned(), KeyKind::Support)]
        );
        // A group that appears, and one that goes.
        let now = [
            out("1", "bin"),
            out("2", "lib"),
            sup("3", "lib"),
            out("5", "doc"),
        ];
        assert_eq!(
            changed_groups(&was, &now),
            [("doc".to_owned(), KeyKind::Output)]
        );
        assert_eq!(
            changed_groups(&was, &[out("2", "lib"), sup("3", "lib")]),
            [("bin".to_owned(), KeyKind::Output)]
        );
        assert!(changed_groups(&was, &was).is_empty());
    }

    /// K5: a dep's support files are keyed whatever the selection, those of
    /// an unselected group included, and the record says why.
    #[test]
    fn support_files_keyed_with_their_reason() -> anyhow::Result<()> {
        use crate::engine::driver::TargetAddr;
        use hmodel::htpkg::PkgBuf;

        let input = Input::standard(
            TargetAddr::parse("//dep:a|lib", &PkgBuf::from(""))?,
            InputMode::Standard,
            "dep0".to_owned(),
            BTreeMap::new(),
        );
        let meta = [
            out("1", "bin"),
            sup("2", "bin"),
            out("3", "lib"),
            sup("4", "lib"),
        ];
        let record = KeyRecord::of(&input, DependentsKey::Hashout, &meta, None)?;
        let entry = |group: &str, kind, hashout: &str, reason| KeyedEntry {
            group: group.to_owned(),
            kind,
            hashout: hashout.to_owned(),
            reason,
        };
        assert_eq!(
            record.keyed,
            [
                entry(
                    "bin",
                    KeyKind::Support,
                    "2",
                    KeyedReason::SupportAlwaysKeyed
                ),
                entry("lib", KeyKind::Output, "3", KeyedReason::SelectedGroup),
                entry(
                    "lib",
                    KeyKind::Support,
                    "4",
                    KeyedReason::SupportAlwaysKeyed
                ),
            ]
        );
        assert_eq!(
            record.skipped,
            [SkippedGroup {
                group: "bin".to_owned(),
                reason: KeySkipReason::NotSelected,
            }]
        );
        assert_eq!(
            KeyedReason::SupportAlwaysKeyed.name(),
            "support_always_keyed"
        );
        Ok(())
    }
}
