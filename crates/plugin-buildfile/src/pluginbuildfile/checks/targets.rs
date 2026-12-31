//! The three check targets every package with a BUILD file gets: their names,
//! labels and drivers (what `list` reports without building a spec), the
//! option that configures them, and the specs `get` builds.
//!
//! As in the Go plugin's `listed.rs`, a spec builder never writes a label or a
//! driver itself. Both come from [`CheckKind`], and so do the listed facts. The
//! test `check_listed_facts_equal_spec_and_def` checks that they agree.

use super::loads::LoadWalk;
use anyhow::Context;
use hcore::diagnostic::SourceLoc;
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::{ListedFacts, ProvenanceFrame, TargetSpec};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

/// The plugin the check drivers belong to; a driver's full name is
/// `<plugin>.<local>`.
const PLUGIN: &str = "buildfile";

/// One of the three check targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CheckKind {
    /// `build-lint-check`: the static typecheck, plus annotations when
    /// `requireTypeAnnotations` is on.
    LintCheck,
    /// `build-format-check`: fails on an owned file that is not formatted.
    FormatCheck,
    /// `build-format`: rewrites the owned files, `codegen = in_place`.
    Format,
}

impl CheckKind {
    /// Every kind, in the order `list` emits them.
    pub(crate) const ALL: [CheckKind; 3] = [Self::LintCheck, Self::FormatCheck, Self::Format];

    /// The target name in every package.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::LintCheck => "build-lint-check",
            Self::FormatCheck => "build-format-check",
            Self::Format => "build-format",
        }
    }

    /// The kind a target name is, if it is one.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }

    /// The labels, mirroring the Go plugin's: the fixer owns `format` and
    /// `fix`, the read-only checks the `*-check` labels.
    pub(crate) fn labels(self) -> &'static [&'static str] {
        match self {
            Self::LintCheck => &["build-lint-check", "lint-check"],
            Self::FormatCheck => &["build-format-check", "format-check"],
            Self::Format => &["build-format", "format", "fix"],
        }
    }

    /// The driver's local name within the `buildfile` plugin.
    pub(crate) fn driver_local(self) -> &'static str {
        match self {
            Self::LintCheck => "lint_check",
            Self::FormatCheck => "format_check",
            Self::Format => "format",
        }
    }

    /// The driver's full name, as a spec names it.
    pub(crate) fn driver(self) -> String {
        format!("{PLUGIN}.{}", self.driver_local())
    }

    /// Only `build-format` writes into the tree (`in_place`).
    pub(crate) fn has_codegen(self) -> bool {
        matches!(self, Self::Format)
    }

    /// What `list` reports for this kind without building its spec. Every
    /// field is known, and a test checks each against the spec and the def.
    pub(crate) fn facts(self) -> ListedFacts {
        let facts = ListedFacts::default()
            .with_labels(self.labels().iter().copied())
            .with_driver(self.driver())
            .with_has_codegen(self.has_codegen())
            // A check's `get` never answers meta.
            .with_attach_hint(std::iter::empty::<String>())
            .with_family(false);
        match self.has_codegen() {
            // `codegen(in_place)` finds it without its spec.
            true => facts.with_has_copy(false),
            false => facts,
        }
    }
}

/// The check kinds a package's own targets shadow. A target declared with a
/// check's name, in the BUILD file or by a plugin function, replaces that check
/// in `list` and `get`. `heph validate` reports each one. Only this function
/// decides which names shadow.
pub(crate) fn shadowed<'a>(
    target_names: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<&'static str> {
    target_names
        .into_iter()
        .filter_map(CheckKind::from_name)
        .map(CheckKind::name)
        .collect()
}

/// A target that shadows a check target, as `heph validate` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowedCheck {
    /// The user's target, which `list` and `get` answer for the check's name.
    pub addr: Addr,
    /// Where it was declared: the innermost call site (`target()`, or the
    /// plugin function's call). `None` if evaluation recorded no call site,
    /// or recorded one outside the workspace.
    pub declared_at: Option<SourceLoc>,
    /// The outermost call site, when that is elsewhere: a macro in a loaded
    /// file, called from the BUILD file. `None` when it is the declaration's
    /// own, or outside the workspace.
    pub called_from: Option<SourceLoc>,
    /// The check it shadows, its target name.
    pub check: &'static str,
}

impl ShadowedCheck {
    /// What is wrong: the check it shadows, the call it was declared through,
    /// and what to do. The text leaves out the target and where it was declared,
    /// because an error box shows them in its header and excerpt.
    pub fn problem(&self) -> String {
        let mut out = format!("shadows the BUILD-file check `{}`", self.check);
        if let Some(from) = &self.called_from {
            out.push_str(&format!(" (called from {from})"));
        }
        out.push_str(": rename the target, or remove it to get the check back");
        out
    }
}

impl std::fmt::Display for ShadowedCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.addr.format())?;
        if let Some(at) = &self.declared_at {
            write!(f, ", declared at {at},")?;
        }
        write!(f, " {}", self.problem())
    }
}

/// The [`ShadowedCheck`]s of `pkg`'s targets, given each target's name and
/// call-site provenance (outermost frame first, as evaluation captures it).
/// Each site is a location relative to `root`, at the call's start.
pub(crate) fn shadowed_checks<'a>(
    root: &std::path::Path,
    pkg: &hmodel::htpkg::PkgBuf,
    targets: impl IntoIterator<Item = (&'a str, &'a [ProvenanceFrame])>,
) -> Vec<ShadowedCheck> {
    // A frame outside the workspace (or not UTF-8 under it) has no
    // workspace-relative location to give.
    let site = |f: &ProvenanceFrame| {
        let rel = std::path::Path::new(&f.file)
            .strip_prefix(root)
            .ok()?
            .to_str()?;
        SourceLoc::checked(rel.to_owned(), f.line_start, f.col_start).ok()
    };
    targets
        .into_iter()
        .filter_map(|(name, provenance)| {
            let check = CheckKind::from_name(name)?;
            let inner = provenance.last();
            let outer = provenance.first().filter(|outer| Some(*outer) != inner);
            Some(ShadowedCheck {
                addr: Addr::new(pkg.clone(), name.to_string(), Default::default()),
                declared_at: inner.and_then(site),
                called_from: outer.and_then(site),
                check: check.name(),
            })
        })
        .collect()
}

/// Every [`ShadowedCheck`] the provider found, per package, recorded as it
/// lists each one. Clones share the record. Only `heph validate` reads it, after
/// its walks have listed every package in scope. So `heph run` and `query`
/// report nothing about a deliberate shadow.
#[derive(Debug, Clone, Default)]
pub struct ShadowedChecks(Arc<Mutex<BTreeMap<String, Vec<ShadowedCheck>>>>);

impl ShadowedChecks {
    /// Replace what is recorded for `pkg`. A package can be listed again, by a
    /// later request or after a fix to its BUILD file, and must not then report
    /// a stale conflict or the same one twice.
    pub(crate) fn record(&self, pkg: &str, found: Vec<ShadowedCheck>) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if found.is_empty() {
            map.remove(pkg);
        } else {
            map.insert(pkg.to_string(), found);
        }
    }

    /// Every conflict recorded, sorted by package, then in the package's
    /// target order.
    pub fn all(&self) -> Vec<ShadowedCheck> {
        let map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.values().flatten().cloned().collect()
    }
}

/// The buildfile options the checks read, decoded once by `plugin_parts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChecksOptions {
    /// `requireTypeAnnotations`: every `def` parameter must be annotated.
    pub require_type_annotations: bool,
    /// `indent`: the formatter's indentation width.
    pub indent: usize,
}

impl Default for ChecksOptions {
    fn default() -> Self {
        Self {
            require_type_annotations: false,
            indent: crate::pluginbuildfile::DEFAULT_INDENT,
        }
    }
}

impl ChecksOptions {
    /// Decode from the buildfile plugin's `options:`. A value of the wrong
    /// type is refused, naming the option.
    pub fn from_options(opts: &hplugin::config::Options) -> anyhow::Result<Self> {
        let require_type_annotations =
            hplugin::config::decode_opt(opts, "buildfile provider", "requireTypeAnnotations")?
                .unwrap_or(false);
        let indent = crate::pluginbuildfile::build_file_indent_from_options(opts)?;
        Ok(Self {
            require_type_annotations,
            indent,
        })
    }
}

/// `build-lint-check`'s spec config keys.
pub(crate) mod lint_keys {
    pub(crate) const WALK: &str = "walk";
    pub(crate) const REQUIRE: &str = "requireTypeAnnotations";
    pub(crate) const PATTERNS: &str = "patterns";
    pub(crate) const PLUGIN_FNS_DIGEST: &str = "pluginFnsDigest";
    pub(crate) const DRIVER_KWARGS_DIGEST: &str = "driverKwargsDigest";
}

/// One digest of the `(plugin, fn)` names the checker knows, sorted and
/// deduplicated. The lint spec carries it instead of the names, so a spec
/// costs the same however many functions the plugins export. The driver reads
/// the names from the plugin function registry and checks them against the
/// digest.
///
/// Plugin functions are hashed by name only: the checker sees each as an
/// opaque callable that takes and returns anything. The signature of a function
/// cannot move the verdict, only whether `heph.<plugin>.<fn>` exists.
pub(crate) fn plugin_fns_digest<'a>(names: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    use std::hash::Hash;
    let names: BTreeSet<(&str, &str)> = names.into_iter().collect();
    let mut h = xxhash_rust::xxh3::Xxh3Default::new();
    names.hash(&mut h);
    format!("{:032x}", h.digest128())
}

/// The format kinds' spec config keys.
pub(crate) mod format_keys {
    pub(crate) const FILES: &str = "files";
    pub(crate) const INDENT: &str = "indent";
}

fn strings(items: impl IntoIterator<Item = impl Into<String>>) -> Value {
    Value::List(items.into_iter().map(|s| Value::String(s.into())).collect())
}

fn spec(addr: Addr, kind: CheckKind, config: HashMap<String, Value>) -> TargetSpec {
    TargetSpec {
        addr,
        driver: kind.driver(),
        config,
        labels: kind.labels().iter().map(|l| (*l).to_string()).collect(),
        transitive: Default::default(),
        approval: Default::default(),
        source: None,
    }
}

/// `build-lint-check`'s spec: the package's load walk (its edges and every
/// file it reads), the option, the BUILD patterns, the
/// [digest](plugin_fns_digest) of the plugin function names the checker
/// knows, and the [digest](crate::pluginbuildfile::types::DriverKwargs::digest)
/// of every `heph.types.<driver>.Kwargs` it sees.
pub(crate) fn lint_spec<'a>(
    addr: Addr,
    walk: &LoadWalk,
    opts: ChecksOptions,
    patterns: &[glob::Pattern],
    plugin_fns: impl IntoIterator<Item = (&'a str, &'a str)>,
    driver_kwargs_digest: &str,
) -> anyhow::Result<TargetSpec> {
    let walk = serde_json::to_string(walk).context("encoding the load walk")?;
    let config = HashMap::from([
        (lint_keys::WALK.to_string(), Value::String(walk)),
        (
            lint_keys::REQUIRE.to_string(),
            Value::Bool(opts.require_type_annotations),
        ),
        (
            lint_keys::PATTERNS.to_string(),
            strings(patterns.iter().map(glob::Pattern::as_str)),
        ),
        (
            lint_keys::PLUGIN_FNS_DIGEST.to_string(),
            Value::String(plugin_fns_digest(plugin_fns)),
        ),
        (
            lint_keys::DRIVER_KWARGS_DIGEST.to_string(),
            Value::String(driver_kwargs_digest.to_string()),
        ),
    ]);
    Ok(spec(addr, CheckKind::LintCheck, config))
}

/// A format kind's spec: the package's owned files and the indent.
pub(crate) fn format_spec(
    addr: Addr,
    kind: CheckKind,
    walk: &LoadWalk,
    opts: ChecksOptions,
) -> TargetSpec {
    let config = HashMap::from([
        (format_keys::FILES.to_string(), strings(walk.owned())),
        (
            format_keys::INDENT.to_string(),
            Value::Uint(opts.indent as u64),
        ),
    ]);
    spec(addr, kind, config)
}
