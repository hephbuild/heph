//! The credential source seam: what a plugin implements to obtain material,
//! and the material kinds a source yields and a presenter accepts (D3, D4,
//! D25).
//!
//! The chain, the store, the resolution key, nested credentials and target
//! sources stay in core. A source sees one declaration's slice (its
//! `config`) and a [`SourceContext`] the host hands it: the environment, a
//! program lookup and a `run_command` that goes through the host's exec
//! runner, never a spawn of its own (D25). Outcomes cross typed
//! ([`ProbeOutcome::Skip`], [`Acquired::NeedsLogin`]), never as text.

use super::{AcceptedField, Material};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

/// A material kind: the core contract between what a source yields and what a
/// presenter (or a cache scheme) accepts (D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterialKind {
    /// `access_key_id`, `secret_access_key`, optional `session_token`.
    Aws,
    /// `token`.
    Bearer,
    /// `id_token`.
    IdToken,
    /// `username`, `password`.
    Basic,
    /// Opaque named files.
    Files,
}

impl MaterialKind {
    pub const ALL: [MaterialKind; 5] = [
        MaterialKind::Aws,
        MaterialKind::Bearer,
        MaterialKind::IdToken,
        MaterialKind::Basic,
        MaterialKind::Files,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aws => "aws",
            Self::Bearer => "bearer",
            Self::IdToken => "id_token",
            Self::Basic => "basic",
            Self::Files => "files",
        }
    }

    /// The fields material of this kind holds, by their canonical spelling.
    pub fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Aws => &["access_key_id", "secret_access_key", "session_token"],
            Self::Bearer => &["token"],
            Self::IdToken => &["id_token"],
            Self::Basic => &["username", "password"],
            Self::Files => &[],
        }
    }

    /// `aws` material's access key id, under each spelling it is accepted
    /// under, canonical first: `AccessKeyId` is the AWS CLI's. A plugin that
    /// reads `aws` material reads these, so it accepts exactly what
    /// [`check`](Self::check) let through.
    pub const AWS_ACCESS_KEY_ID: &'static [&'static str] = &["access_key_id", "AccessKeyId"];
    /// `aws` material's secret access key; see [`Self::AWS_ACCESS_KEY_ID`].
    pub const AWS_SECRET_ACCESS_KEY: &'static [&'static str] =
        &["secret_access_key", "SecretAccessKey"];
    /// `aws` material's optional session token; see
    /// [`Self::AWS_ACCESS_KEY_ID`].
    pub const AWS_SESSION_TOKEN: &'static [&'static str] = &["session_token", "SessionToken"];

    /// The fields material of this kind must hold, each with the spellings
    /// it is accepted under, canonical first. `Files` names files instead.
    pub fn required(self) -> &'static [&'static [&'static str]] {
        match self {
            Self::Aws => &[Self::AWS_ACCESS_KEY_ID, Self::AWS_SECRET_ACCESS_KEY],
            Self::Bearer => &[&["token"]],
            Self::IdToken => &[&["id_token"]],
            Self::Basic => &[&["username"], &["password"]],
            Self::Files => &[],
        }
    }

    /// Whether `material` is of this kind: it holds every
    /// [`required`](Self::required) field under one of its spellings, or, for
    /// `Files`, at least one file. `Err` names the first field it lacks, by
    /// its canonical spelling (`files` for `Files`).
    pub fn check(self, material: &crate::credential::Material) -> Result<(), &'static str> {
        if self == Self::Files {
            return if material.files.is_empty() {
                Err("files")
            } else {
                Ok(())
            };
        }
        match self
            .required()
            .iter()
            .find(|spellings| material.field(spellings).is_none())
        {
            Some(spellings) => Err(spellings.first().copied().unwrap_or_default()),
            None => Ok(()),
        }
    }

    /// The kind a set of field names is structurally, when exactly one fits
    /// (D4: a legacy undeclared source is typed from its fields).
    pub fn infer(fields: &BTreeSet<String>) -> Option<MaterialKind> {
        let has = |n: &str| fields.contains(n);
        let fits: Vec<MaterialKind> = [
            (
                MaterialKind::Aws,
                has("access_key_id") && has("secret_access_key"),
            ),
            (MaterialKind::Basic, has("username") && has("password")),
            (MaterialKind::IdToken, has("id_token")),
            (MaterialKind::Bearer, has("token")),
        ]
        .into_iter()
        .filter_map(|(k, fit)| fit.then_some(k))
        .collect();
        match fits.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }
}

impl std::fmt::Display for MaterialKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a source yields, known when its declaration is parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Yield {
    /// These material fields, by name.
    Fields(BTreeSet<String>),
    /// Named files, which a presenter reads as `${file:<name>}`.
    Files(BTreeSet<String>),
    /// Unknown until acquire: the kind is checked then (E2).
    Deferred,
}

impl Yield {
    /// The kind it is, declared or inferred, for messages.
    pub fn kind(&self) -> Option<MaterialKind> {
        match self {
            Self::Fields(f) => MaterialKind::infer(f),
            Self::Files(_) => Some(MaterialKind::Files),
            Self::Deferred => None,
        }
    }

    /// What acquired material yields.
    pub fn of(material: &Material) -> Self {
        if material.fields.is_empty() && !material.files.is_empty() {
            Self::Files(material.files.keys().cloned().collect())
        } else {
            Self::Fields(material.fields.keys().cloned().collect())
        }
    }
}

/// The kinds a presenter accepts, derived from the fields it reads: every
/// kind whose canonical fields satisfy each required field.
pub fn accepted_kinds(accepts: &[AcceptedField]) -> Vec<MaterialKind> {
    MaterialKind::ALL
        .into_iter()
        .filter(|k| *k != MaterialKind::Files)
        .filter(|k| {
            let fields: BTreeSet<String> = k.fields().iter().map(|s| (*s).to_string()).collect();
            !accepts.is_empty() && missing_fields(&fields, accepts).is_empty()
        })
        .collect()
}

/// The required fields of `accepts` that `fields` holds under none of their
/// spellings. Compared byte-exact (T-K).
pub fn missing_fields<'a>(
    fields: &BTreeSet<String>,
    accepts: &'a [AcceptedField],
) -> Vec<&'a AcceptedField> {
    accepts
        .iter()
        .filter(|a| a.required && !a.spellings.iter().any(|s| fields.contains(s)))
        .collect()
}

/// A probe's answer: does this source apply here?
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProbeOutcome {
    Applies,
    /// It does not, and why. `sign_in_repairs` says whether the source's
    /// sign-in would make it apply (an expired session, a missing file its
    /// tool writes), so the hint can offer `heph auth login`.
    Skip {
        reason: String,
        sign_in_repairs: bool,
    },
}

impl ProbeOutcome {
    pub fn skip(reason: impl Into<String>) -> Self {
        Self::Skip {
            reason: reason.into(),
            sign_in_repairs: false,
        }
    }
}

/// An acquire's answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Acquired {
    Material(Material),
    /// The source needs a sign-in first: these argvs, in order.
    NeedsLogin {
        argv: Vec<Vec<String>>,
    },
}

/// One command a source asks the host to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRequest {
    pub argv: Vec<String>,
    /// Set over the host's acquire allowlist.
    pub env: Vec<(String, String)>,
    /// A runner target address, relative to the declaring package.
    pub runner: Option<String>,
    /// Stopped and failed as timed out after this long.
    pub timeout: Duration,
}

/// What a command printed. The host has already failed a non-zero exit, so a
/// source only ever sees a success.
#[derive(Clone, Serialize, Deserialize)]
pub struct CommandOutput {
    /// The credential, usually: never logged.
    pub stdout: Vec<u8>,
}

impl std::fmt::Debug for CommandOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandOutput")
            .field("stdout", &self.stdout.len())
            .finish()
    }
}

/// What the host hands a source (D25).
#[async_trait::async_trait]
pub trait SourceContext: Send + Sync {
    /// The workspace root, which relative paths are from.
    fn root(&self) -> &Path;
    /// A host environment variable.
    fn env(&self, name: &str) -> Option<String>;
    /// Whether `program` resolves where `runner` (or this host) would run it:
    /// `None` when it does, else the reason it does not.
    async fn resolves(&self, program: &str, runner: Option<&str>)
    -> anyhow::Result<Option<String>>;
    /// Run a command through the host's exec runner, with the source's
    /// nested credentials presented to it, killed on cancel or timeout.
    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput>;
}

/// A source kind: one way to obtain material.
#[async_trait::async_trait]
pub trait CredentialSource: Send + Sync {
    /// The local name; the component is `<plugin>.<local>`.
    fn name(&self) -> &str;
    /// What a source of this kind declared with `config` yields.
    fn yields(&self, config: &serde_json::Value) -> anyhow::Result<Yield>;
    /// Does it apply here? Cheap by the kind's own design; the host bounds it
    /// in time (I8).
    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome>;
    /// Obtain the material.
    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired>;
}

/// The kinds a source yields and a presentation accepts did not meet (I14).
/// Names the source by index and label, and never holds material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindMismatch {
    pub credential: String,
    /// 1-based, as the chain is read.
    pub index: usize,
    pub label: String,
    pub yields: Yield,
    pub presenter: String,
    /// The fields it needs and the source lacks, with their spellings.
    pub missing: Vec<AcceptedField>,
    pub accepted: Vec<MaterialKind>,
}

impl std::fmt::Display for KindMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names = |s: &BTreeSet<String>| {
            if s.is_empty() {
                "nothing".to_string()
            } else {
                s.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
            }
        };
        let (what, fields) = match &self.yields {
            Yield::Fields(f) => ("fields", names(f)),
            Yield::Files(f) => ("files", names(f)),
            Yield::Deferred => ("fields", "nothing known".to_string()),
        };
        let kind = self
            .yields
            .kind()
            .map_or_else(|| "no single kind".to_string(), |k| k.to_string());
        let missing = self
            .missing
            .iter()
            .map(|a| format!("`{}` (spelled {})", a.name, a.spellings.join(" or ")))
            .collect::<Vec<_>>()
            .join(", ");
        let accepted = if self.accepted.is_empty() {
            "none of the material kinds".to_string()
        } else {
            self.accepted
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        write!(
            f,
            "credential {}: source {} ({}) yields {kind} ({what}: {fields}), but `{}` needs \
             {missing}; it accepts {accepted}",
            self.credential, self.index, self.label, self.presenter
        )
    }
}

impl std::error::Error for KindMismatch {}

/// Check one source's yield against the fields one presenter call needs.
/// `Ok` for a deferred yield: that is checked at acquire (E2).
pub fn check_kind(yields: &Yield, needs: &[AcceptedField]) -> Result<(), Vec<AcceptedField>> {
    let fields = match yields {
        Yield::Fields(f) => f,
        Yield::Deferred => return Ok(()),
        // A file presenter reads `${file:…}`, which `needs` does not list.
        Yield::Files(_) => &BTreeSet::new(),
    };
    let missing: Vec<AcceptedField> = missing_fields(fields, needs).into_iter().cloned().collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

/// A field in a source's field map: a path into what the source printed, or
/// a literal (D21). A path serializes as a bare string and a literal as
/// `{"literal": …}`, so the two can never share a resolution key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FieldRef {
    Path(String),
    Literal { literal: String },
}

/// A field map, serialized in sorted order whatever it arrived as.
pub type FieldMap = BTreeMap<String, FieldRef>;

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn source_outcomes_cross_typed() {
        // Skip and NeedsLogin round-trip as variants, never as text.
        let skip = ProbeOutcome::Skip {
            reason: "AWS_PROFILE unset".into(),
            sign_in_repairs: true,
        };
        let json = serde_json::to_string(&skip).expect("ser");
        let back: ProbeOutcome = serde_json::from_str(&json).expect("de");
        assert_eq!(back, skip);
        let login = Acquired::NeedsLogin {
            argv: vec![vec!["aws".into(), "sso".into(), "login".into()]],
        };
        let json = serde_json::to_string(&login).expect("ser");
        match serde_json::from_str::<Acquired>(&json).expect("de") {
            Acquired::NeedsLogin { argv } => assert_eq!(argv[0][0], "aws"),
            Acquired::Material(_) => panic!("NeedsLogin arrived as material"),
        }
    }

    #[test]
    fn kinds_are_inferred_only_when_unambiguous() {
        assert_eq!(
            MaterialKind::infer(&set(&["token"])),
            Some(MaterialKind::Bearer)
        );
        assert_eq!(
            MaterialKind::infer(&set(&["access_key_id", "secret_access_key"])),
            Some(MaterialKind::Aws)
        );
        assert_eq!(MaterialKind::infer(&set(&["token", "id_token"])), None);
        assert_eq!(MaterialKind::infer(&set(&["value"])), None);
    }

    /// Each kind's check: every required field under one of its spellings,
    /// and the first missing one named canonically.
    #[test]
    fn a_kind_check_names_the_first_missing_field() {
        let m = |pairs: &[(&str, &str)]| crate::credential::Material {
            fields: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Default::default()
        };
        let pair = m(&[("access_key_id", "a"), ("secret_access_key", "s")]);
        let pascal = m(&[("AccessKeyId", "a"), ("SecretAccessKey", "s")]);
        assert_eq!(MaterialKind::Aws.check(&pair), Ok(()));
        assert_eq!(MaterialKind::Aws.check(&pascal), Ok(()));
        assert_eq!(
            MaterialKind::Aws.check(&m(&[("access_key_id", "a")])),
            Err("secret_access_key")
        );
        assert_eq!(MaterialKind::Bearer.check(&pair), Err("token"));
        assert_eq!(MaterialKind::Bearer.check(&m(&[("token", "t")])), Ok(()));
        assert_eq!(
            MaterialKind::Basic.check(&m(&[("username", "u")])),
            Err("password")
        );
        assert_eq!(MaterialKind::Files.check(&pair), Err("files"));
    }

    #[test]
    fn a_literal_and_a_path_serialize_apart() {
        let path = serde_json::to_string(&FieldRef::Path("x".into())).expect("ser");
        let lit = serde_json::to_string(&FieldRef::Literal {
            literal: "x".into(),
        })
        .expect("ser");
        assert_eq!(path, r#""x""#);
        assert_eq!(lit, r#"{"literal":"x"}"#);
    }
}
