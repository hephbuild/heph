//! [`KeyRecord`]: the typed record of what one hashed input contributes to its
//! consumer's key. It is the one source for the `HEPH_DEBUG_HASH` trace, the
//! stale-rebuild report and `heph inspect hashin --inputs`. [`KeyReport`] adds
//! what a key holds of the target itself.
//!
//! A record is built from [`keyed_entries`], the same selection the key's
//! bytes are written from, so the record and the key cannot disagree. It is
//! built only when someone reads it (a trace note, `--inputs`): computing a
//! key never allocates one.

use crate::engine::Engine;
use crate::engine::driver::targetdef::{DependentsKey, Input, InputMode};
use crate::engine::expand::Via;
use crate::engine::meta::{
    InputParts, KeyParts, PathPart, ReferencePart, input_parts, keyed_entries, selects,
};
use crate::engine::request_state::RequestState;
use hmodel::htaddr::Addr;
use hplugin::driver::input_facts::{Role, Staging};
use hplugin::eresult::{ArtifactMeta, MetaKind};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The key format that `hashin` writes. A key's bytes and its text both begin
/// with this tag, so that no store ever finds a result of another format. Bump
/// it when what a key means changes. Never use a name again that a release
/// wrote.
pub const KEY_FORMAT_NAME: &str = "k4";

/// What `selection` says where no group is selected.
const ALL_GROUPS: &str = "all";

/// `heph inspect hashin --inputs`: a target's key and all that it holds, so
/// that two reports of different keys differ in more than the key.
#[derive(Debug)]
pub struct KeyReport {
    pub hashin: String,
    /// The driver's name.
    pub driver: String,
    /// The def hash, in hex.
    pub def_hash: String,
    /// Sorted by kind, then text; each once.
    pub references: Vec<KeyReference>,
    /// Sorted by group.
    pub outputs: Vec<KeyOutput>,
    /// Sorted by kind, then path.
    pub support_files: Vec<KeyPath>,
    /// The record of each hashed input, in expansion order.
    pub inputs: Vec<KeyRecord>,
}

impl KeyReport {
    pub(crate) fn of(hashin: String, parts: KeyParts<'_>, inputs: Vec<KeyRecord>) -> Self {
        // Destructured, so that what is new in keys is shown here.
        let KeyParts {
            driver,
            def_hash,
            references,
            outputs,
            support_files,
        } = parts;
        let paths = |paths: Vec<PathPart<'_>>| paths.into_iter().map(KeyPath::of).collect();
        Self {
            hashin,
            driver: driver.to_owned(),
            def_hash: hex::encode(def_hash),
            references: references.into_iter().map(KeyReference::of).collect(),
            outputs: outputs
                .into_iter()
                .map(|(group, of)| KeyOutput {
                    group: group.to_owned(),
                    paths: paths(of),
                })
                .collect(),
            support_files: paths(support_files),
            inputs,
        }
    }
}

/// A kind of `${…}` that heph resolves in the target's options. The key says
/// that one is there, not where or how often: the def hash does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct KeyReference {
    pub kind: KeyReferenceKind,
    /// The whole reference as written, for a `resource` or an `endpoint`.
    /// Null for one that names a target: the key holds no address, and what
    /// the target gives is among the inputs.
    pub text: Option<String>,
}

impl KeyReference {
    fn of(part: ReferencePart<'_>) -> Self {
        let ReferencePart {
            word: _,
            text,
            kind,
        } = part;
        Self {
            kind,
            text: (!text.is_empty()).then(|| text.to_owned()),
        }
    }
}

/// The word of a reference: additive only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyReferenceKind {
    Read,
    RuntimeRead,
    Src,
    Resource,
    Endpoint,
}

impl KeyReferenceKind {
    /// The JSON spelling, for text output.
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::RuntimeRead => "runtime_read",
            Self::Src => "src",
            Self::Resource => "resource",
            Self::Endpoint => "endpoint",
        }
    }
}

/// An output group that the target declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct KeyOutput {
    pub group: String,
    /// Sorted by kind, then path.
    pub paths: Vec<KeyPath>,
}

/// A path that the target declares, as an output or as a support file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct KeyPath {
    pub kind: KeyPathKind,
    /// From the workspace's root.
    pub path: String,
    /// Whether heph collects it from the sandbox after the run.
    pub collect: bool,
}

impl KeyPath {
    fn of(part: PathPart<'_>) -> Self {
        let PathPart {
            kind,
            path,
            collect,
        } = part;
        Self {
            kind,
            path: path.to_owned(),
            collect,
        }
    }
}

/// What a declared path is. In the order that keys sort them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyPathKind {
    File,
    Dir,
    Glob,
}

impl KeyPathKind {
    /// The JSON spelling, for text output.
    pub fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Glob => "glob",
        }
    }
}

/// What one hashed input contributes to its consumer's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct KeyRecord {
    /// The dep, without its selection or filters. The key holds all of it
    /// when `address_keyed`, its package when `mode` is `tool`, and otherwise
    /// nothing of it.
    pub addr: Addr,
    /// Whether the key holds `addr` whole: the run is told which target
    /// produced the input.
    pub address_keyed: bool,
    /// How the consumer takes it: `standard`, `link` or `tool`.
    pub mode: KeyMode,
    /// The group this input came through, when it is a group's member or a
    /// group's inherited `transitive`; null for the target's own input.
    pub via: Option<KeyVia>,
    /// Where the run reads it: the driver's own id, whose text means nothing
    /// outside the driver. Inputs that share one are keyed in no order.
    pub origin_id: String,
    /// Whether its files are in the sandbox.
    pub staged: bool,
    /// How they get there. An input that says nothing is `copied`.
    pub staging: KeyStaging,
    /// The directory of the sandbox it is unpacked in, if the driver says one.
    pub unpack_root: Option<String>,
    /// What the input is to heph.
    pub role: KeyRole,
    /// The driver's own annotations, which mean nothing to heph.
    pub annotations: BTreeMap<String, String>,
    /// The output group the reference selects, or `all`. A group may have that
    /// name too: `selected_group` tells the two apart.
    pub selection: String,
    /// The output group the reference selects, or null for all of them.
    pub selected_group: Option<String>,
    /// The reference's filters, sorted: bound into the key.
    pub filters: Vec<String>,
    /// Whether filters narrow what is staged while the key still reads the
    /// whole selected artifacts (an edit elsewhere in them reruns).
    pub filters_ignored_by_content: bool,
    /// What the dep's entries are made of: its real output hashes, or, for a
    /// `cache.key_on = "inputs"` dep, its own `hashin`. Absent (an older
    /// heph's output) means `output`.
    pub keyed_on: KeyedOn,
    /// Each entry of the dep's result the key reads, sorted by
    /// `(group, kind, hashout)`. With `keyed_on` `inputs` each `hashout`
    /// stands in for the real one.
    pub keyed: Vec<KeyedEntry>,
    /// Each output group of the dep the key does not read, sorted.
    pub skipped: Vec<SkippedGroup>,
}

/// How an input is staged, as its key record binds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyStaging {
    Copied,
    ReadOnly,
    ReadOnlyPerFile,
}

impl KeyStaging {
    fn of(staging: Staging) -> Self {
        match staging {
            Staging::Copied => Self::Copied,
            Staging::ReadOnly => Self::ReadOnly,
            Staging::ReadOnlyPerFile => Self::ReadOnlyPerFile,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Copied => "copied",
            Self::ReadOnly => "read_only",
            Self::ReadOnlyPerFile => "read_only_per_file",
        }
    }
}

/// An input's role, as its key record binds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum KeyRole {
    Dep,
    Scratch,
    Credential,
    Runner,
    RuntimeRead,
    Src,
    Driver,
}

impl KeyRole {
    fn of(role: Role) -> Self {
        match role {
            Role::Dep => Self::Dep,
            Role::Scratch => Self::Scratch,
            Role::Credential => Self::Credential,
            Role::Runner => Self::Runner,
            Role::RuntimeRead => Self::RuntimeRead,
            Role::Src => Self::Src,
            Role::Driver => Self::Driver,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Dep => "dep",
            Self::Scratch => "scratch",
            Self::Credential => "credential",
            Self::Runner => "runner",
            Self::RuntimeRead => "runtime_read",
            Self::Src => "src",
            Self::Driver => "driver",
        }
    }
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
            DependentsKey::Hashout => Self::Output,
            DependentsKey::Hashin => Self::Inputs,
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

/// Where an input came from: `group` is the outermost group, and `name` the
/// dep name it was taken under there.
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
    /// whatever name the consumer selected.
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
    /// A support file is keyed whatever the selection.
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
        // Destructured, so that what is new in keys is shown here.
        let InputParts {
            origin_id,
            producer,
            source_map,
            staged,
            mode,
            staging,
            unpack_root,
            role,
            own,
            group,
            filters,
        } = input_parts(input)?;
        let mut keyed: Vec<KeyedEntry> = keyed_entries(r, meta)?
            .filter_map(|m| {
                let kind = KeyKind::of(m.kind)?;
                let reason = match (kind, group) {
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

        let mut filters = filters.to_vec();
        filters.sort_unstable();
        Ok(Self {
            addr: producer.clone(),
            mode: match mode {
                InputMode::Standard => KeyMode::Standard,
                InputMode::Link => KeyMode::Link,
                InputMode::Tool => KeyMode::Tool,
            },
            via,
            origin_id: origin_id.to_owned(),
            address_keyed: source_map,
            staged,
            staging: KeyStaging::of(staging),
            unpack_root: unpack_root.map(str::to_owned),
            role: KeyRole::of(role),
            annotations: own
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            selection: group.unwrap_or(ALL_GROUPS).to_owned(),
            selected_group: group.map(str::to_owned),
            filters_ignored_by_content: !filters.is_empty(),
            filters,
            keyed_on: keyed_on.into(),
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

    /// `selection=<selection>`, for a text line. A group whose own name is
    /// `all` also gets `selected_group=all`, to tell it from all groups.
    pub fn selection_text(&self) -> String {
        match self.selected_group.as_deref() {
            Some(ALL_GROUPS) => format!("selection={ALL_GROUPS} selected_group={ALL_GROUPS}"),
            _ => format!("selection={}", self.selection),
        }
    }

    /// Where and how the run reads the input, for a text line: `id=<origin_id>`,
    /// then ` address_keyed` when the key holds the address, then each other
    /// property whose value is not the usual one.
    pub fn place(&self) -> String {
        let mut place = format!("id={}", self.origin_id);
        if self.address_keyed {
            place.push_str(" address_keyed");
        }
        if !self.staged {
            place.push_str(" not_staged");
        }
        if self.staging != KeyStaging::Copied {
            place.push_str(" staging=");
            place.push_str(self.staging.name());
        }
        if let Some(root) = &self.unpack_root {
            place.push_str(" unpack_root=");
            place.push_str(root);
        }
        if self.role != KeyRole::Dep {
            place.push_str(" role=");
            place.push_str(self.role.name());
        }
        if !self.annotations.is_empty() {
            place.push_str(&format!(" annotations={:?}", self.annotations));
        }
        place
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
        write!(f, "{mode} {} {}", self.addr.format(), self.selection_text())?;
        if !self.filters.is_empty() {
            write!(f, " filters=[{}]", self.filters.join(","))?;
        }
        f.write_str(self.keyed_on.text())?;
        if let Some(via) = &self.via {
            write!(f, " (via {})", via.display())?;
        }
        write!(f, " {}", self.place())?;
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

    /// `//p:G|name`, or `//p:G` with no name. An input inherited from a
    /// member's `transitive` also gets `, transitive_all_names`.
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
/// target's keyed entries before and after a re-run, sorted. The stale-rebuild
/// report names them. Each pair's hashouts are compared as a multiset, so a
/// different order is not a change.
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

impl Engine {
    /// The key of `addr` and all that it holds, with the record of each hashed
    /// input, for `heph inspect hashin --inputs`. Every read is memoized on
    /// `rs`, so the records describe the same results the key was computed
    /// from.
    pub async fn key_report(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<KeyReport> {
        let hashin = Arc::clone(&self).meta(rs.clone(), addr).await?.hashin;
        let rs = rs.with_parent(addr.clone());
        let def = Arc::clone(&self).get_def_no_track(rs.clone(), addr).await?;
        let expanded = Arc::clone(&self)
            .expanded_inputs_for(rs.clone(), addr)
            .await?;
        let mut inputs = Vec::new();
        for (idx, (input, dep)) in expanded.with_defs().enumerate() {
            if !input.hashed {
                continue;
            }
            let key = Arc::clone(&self)
                .dep_key(rs.clone(), &dep.target_def)
                .await?;
            let via = match expanded.via(idx) {
                Some(via) => Some(KeyVia::selected(via)),
                None => self.inherited_via(&rs, &def, input).await?,
            };
            inputs.push(KeyRecord::of(input, key.keyed_on, &key.entries, via)?);
        }
        Ok(KeyReport::of(hashin, KeyParts::of(&def), inputs))
    }

    /// When `input` was merged from the `transitive` of a member of a group
    /// with named deps: that group and the member's name there.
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

    /// The stale-rebuild report names the group and kind whose bytes changed,
    /// not only that the target's outputs did.
    #[test]
    fn stale_rebuild_report_names_group() {
        let was = [out("1", "bin"), out("2", "lib"), sup("3", "lib")];
        // Only `lib`'s support file changed. The new order is not a change.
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

    /// `selection` alone shows the same text when no group is selected and when
    /// a group named `all` is.
    #[test]
    fn a_group_named_all_is_told_from_all_groups() -> anyhow::Result<()> {
        use crate::engine::driver::TargetAddr;
        use hmodel::htpkg::PkgBuf;

        for (addr, group, text) in [
            ("//d:a", None, "selection=all"),
            ("//d:a|all", Some("all"), "selection=all selected_group=all"),
            ("//d:a|lib", Some("lib"), "selection=lib"),
        ] {
            let input = Input::standard(
                TargetAddr::parse(addr, &PkgBuf::from(""))?,
                InputMode::Standard,
                "x|y".to_owned(),
                Default::default(),
            );
            let record = KeyRecord::of(&input, DependentsKey::Hashout, &[], None)?;
            assert_eq!(record.selection, group.unwrap_or("all"));
            assert_eq!(record.selected_group.as_deref(), group);
            assert_eq!(record.to_string(), format!("dep //d:a {text} id=x|y:"));
        }
        Ok(())
    }

    /// A record says what of the input's place its key holds: always the id,
    /// and that the address is keyed only when it is.
    #[test]
    fn a_record_says_what_places_it() -> anyhow::Result<()> {
        use crate::engine::driver::TargetAddr;
        use crate::engine::driver::targetdef::SOURCE_MAP_ANNOTATION;
        use hmodel::htpkg::PkgBuf;

        for (annotation, want) in [
            (None, "dep //d:a selection=all id=x|y:"),
            (
                Some((SOURCE_MAP_ANNOTATION, "true")),
                "dep //d:a selection=all id=x|y address_keyed:",
            ),
            (
                Some(("read_only", "true")),
                "dep //d:a selection=all id=x|y staging=read_only:",
            ),
            (
                Some(("unpack_root", "r")),
                "dep //d:a selection=all id=x|y unpack_root=r:",
            ),
            (
                Some(("heph.deferred.src", "")),
                "dep //d:a selection=all id=x|y role=src:",
            ),
            (
                Some(("k", "v")),
                "dep //d:a selection=all id=x|y annotations={\"k\": \"v\"}:",
            ),
        ] {
            let input = Input::standard(
                TargetAddr::parse("//d:a", &PkgBuf::from(""))?,
                InputMode::Standard,
                "x|y".to_owned(),
                annotation
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .into_iter()
                    .collect(),
            );
            let record = KeyRecord::of(&input, DependentsKey::Hashout, &[], None)?;
            assert_eq!(record.to_string(), want);
        }
        Ok(())
    }

    /// A dep's support files are keyed whatever the selection, also those of
    /// an unselected group, and the record says why.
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
