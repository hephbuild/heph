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

pub use super::sign_in::{
    ChoiceFrom, ChoiceRequest, ChoiceSlot, ChoiceUnavailable, Chosen, CommandExit, HostRefusal,
    LoginContext, LoginRequest, SessionStatus, SignIn, SignInDecl, SignInReport, SignInStatus,
};
use super::{AcceptedField, Material};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A material kind: the contract between what a source yields and what a
/// presenter (or a cache scheme) accepts (D4).
///
/// Kinds are declared by the plugins that know them, on a presenter's
/// [`PresenterDecl::kinds`](super::PresenterDecl::kinds), and the host holds
/// the union ([`Reservations`](super::Reservations) refuses a name declared
/// twice). The SDK names none but [`FILES_KIND`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct MaterialKindDecl {
    /// The name declarations and messages use.
    pub name: String,
    /// The fields material of this kind always holds, by their canonical
    /// spelling. Empty for a kind of opaque files.
    pub fields: Vec<String>,
    /// The fields it may also hold.
    #[serde(default)]
    pub optional: Vec<String>,
    /// Other spellings a field is accepted under, by its canonical name
    /// (e.g. a vendor API's PascalCase key). Checked by
    /// [`check`](Self::check); a source still yields the canonical name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, Vec<String>>,
}

/// The kind of material that is named files and no field: what a
/// [`Yield::Files`] is.
pub const FILES_KIND: &str = "files";

impl MaterialKindDecl {
    /// A kind with these required and optional fields.
    pub fn new(name: &str, fields: &[&str], optional: &[&str]) -> Self {
        let owned = |s: &[&str]| s.iter().map(|f| (*f).to_string()).collect();
        Self {
            name: name.to_string(),
            fields: owned(fields),
            optional: owned(optional),
            aliases: BTreeMap::new(),
        }
    }

    /// Every field it may hold, required first.
    pub fn all_fields(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().chain(&self.optional).map(String::as_str)
    }

    /// This kind, also accepting `field` under each of `spellings` (a
    /// vendor's own spelling of a canonical field).
    pub fn with_aliases(mut self, field: &str, spellings: &[&str]) -> Self {
        self.aliases.insert(
            field.to_string(),
            spellings.iter().map(|s| (*s).to_string()).collect(),
        );
        self
    }

    /// The spellings `field` is accepted under, canonical first.
    pub fn spellings<'a>(&'a self, field: &'a str) -> impl Iterator<Item = &'a str> {
        std::iter::once(field).chain(
            self.aliases
                .get(field)
                .into_iter()
                .flatten()
                .map(String::as_str),
        )
    }

    /// `field` of `material`, under the first of its
    /// [`spellings`](Self::spellings) the material holds: how a reader of a
    /// kind's field sees what [`check`](Self::check) accepted.
    pub fn field<'m>(
        &self,
        material: &'m crate::credential::Material,
        field: &str,
    ) -> Option<&'m str> {
        self.spellings(field)
            .find_map(|n| material.fields.get(n))
            .map(String::as_str)
    }

    /// Whether `material` is of this kind: it holds every required
    /// [`field`](Self::fields) under one of its [`spellings`](Self::spellings),
    /// or, for a kind of files, at least one file. `Err` names the first field
    /// it lacks, by its canonical spelling ([`FILES_KIND`] for files).
    pub fn check<'a>(&'a self, material: &crate::credential::Material) -> Result<(), &'a str> {
        if self.fields.is_empty() {
            return if material.files.is_empty() {
                Err(FILES_KIND)
            } else {
                Ok(())
            };
        }
        match self
            .fields
            .iter()
            .find(|f| !self.spellings(f).any(|n| material.fields.contains_key(n)))
        {
            Some(missing) => Err(missing.as_str()),
            None => Ok(()),
        }
    }

    /// The kind a set of field names is structurally, when exactly one of
    /// `kinds` fits (D4: a legacy undeclared source is typed from its
    /// fields). A kind fits when the set holds every field it requires,
    /// under one of its [`spellings`](Self::spellings) as
    /// [`check`](Self::check) reads it; a kind that requires none (files)
    /// never fits a field set.
    pub fn infer<'k>(fields: &BTreeSet<String>, kinds: &'k [MaterialKindDecl]) -> Option<&'k str> {
        let mut fits = kinds.iter().filter(|k| {
            !k.fields.is_empty()
                && k.fields
                    .iter()
                    .all(|f| k.spellings(f).any(|n| fields.contains(n)))
        });
        match (fits.next(), fits.next()) {
            (Some(one), None) => Some(one.name.as_str()),
            _ => None,
        }
    }
}

/// What a source yields, known when its declaration is parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum Yield {
    /// These material fields, by name.
    Fields(BTreeSet<String>),
    /// Named files, which a presenter reads as `${file:<name>}`.
    Files(BTreeSet<String>),
    /// Unknown until acquire: the kind is checked then (E2).
    Deferred,
}

impl Yield {
    /// The kind it is among the registered `kinds`, for messages.
    pub fn kind<'k>(&self, kinds: &'k [MaterialKindDecl]) -> Option<&'k str> {
        match self {
            Self::Fields(f) => MaterialKindDecl::infer(f, kinds),
            Self::Files(_) => Some(FILES_KIND),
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

/// The kinds of `kinds` a presenter accepts, derived from the fields it
/// reads: every kind with fields whose fields satisfy each required field, in
/// the order `kinds` lists them.
pub fn accepted_kinds(accepts: &[AcceptedField], kinds: &[MaterialKindDecl]) -> Vec<String> {
    if accepts.is_empty() {
        return Vec::new();
    }
    kinds
        .iter()
        .filter(|k| !k.fields.is_empty())
        .filter(|k| {
            let fields: BTreeSet<String> = k.all_fields().map(str::to_string).collect();
            missing_fields(&fields, accepts).is_empty()
        })
        .map(|k| k.name.clone())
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
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum ProbeOutcome {
    Applies,
    /// It does not, and why. `sign_in_repairs` says whether the source's
    /// sign-in would make it apply (an expired session, a missing file its
    /// tool writes), so the hint can offer `heph auth login`.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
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

    /// A skip that the source's sign-in would repair.
    pub fn skip_until_sign_in(reason: impl Into<String>) -> Self {
        Self::Skip {
            reason: reason.into(),
            sign_in_repairs: true,
        }
    }
}

/// An acquire's answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum Acquired {
    Material(Material),
    /// The source needs a sign-in first: these argvs, in order. A source
    /// that signs in itself ([`SignIn`]) returns none, and says why.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    NeedsLogin {
        argv: Vec<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl Acquired {
    pub fn needs_login(argv: Vec<Vec<String>>, reason: Option<String>) -> Self {
        Self::NeedsLogin { argv, reason }
    }
}

/// One command a source asks the host to run. Its `Debug` prints the names of
/// `env` and the values' lengths: a nested credential's secret may be there.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct CommandRequest {
    pub argv: Vec<String>,
    /// Set over the host's acquire allowlist.
    pub env: Vec<(String, String)>,
    /// A runner target address, relative to the declaring package.
    pub runner: Option<String>,
    /// Stopped and failed as timed out after this long.
    pub timeout: Duration,
}

impl CommandRequest {
    pub fn new(argv: Vec<String>, timeout: Duration) -> Self {
        Self {
            argv,
            env: Vec::new(),
            runner: None,
            timeout,
        }
    }

    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = env;
        self
    }

    pub fn with_runner(mut self, runner: impl Into<String>) -> Self {
        self.runner = Some(runner.into());
        self
    }
}

impl std::fmt::Debug for CommandRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            argv,
            env,
            runner,
            timeout,
        } = self;
        f.debug_struct("CommandRequest")
            .field("argv", argv)
            .field("env", &super::redacted_pairs(env))
            .field("runner", runner)
            .field("timeout", timeout)
            .finish()
    }
}

/// What a command printed. The host has already failed a non-zero exit, so a
/// source only ever sees a success.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct CommandOutput {
    /// The credential, usually: never logged.
    pub stdout: Vec<u8>,
}

impl CommandOutput {
    pub fn new(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            stdout: stdout.into(),
        }
    }
}

impl std::fmt::Debug for CommandOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandOutput")
            .field("stdout", &self.stdout.len())
            .finish()
    }
}

/// Reads the host's environment variables. It holds what it needs for that, so
/// it can answer on another thread than the one that waits for the source.
pub trait EnvLookup: Send + Sync {
    fn get(&self, name: &str) -> Option<String>;
}

impl<F: Fn(&str) -> Option<String> + Send + Sync> EnvLookup for F {
    fn get(&self, name: &str) -> Option<String> {
        self(name)
    }
}

/// What the host hands a source (D25).
#[async_trait::async_trait]
pub trait SourceContext: Send + Sync {
    /// The workspace root, which relative paths are from.
    fn root(&self) -> &Path;
    /// What answers [`env`](Self::env), for a caller that keeps it.
    fn env_lookup(&self) -> Arc<dyn EnvLookup>;
    /// A host environment variable.
    fn env(&self, name: &str) -> Option<String> {
        self.env_lookup().get(name)
    }
    /// Every registered material kind (G3), which a source that declares a
    /// kind by name looks it up among.
    fn kinds(&self) -> &[MaterialKindDecl];
    /// Whether `program` resolves where `runner` (or this host) would run it:
    /// `None` when it does, else the reason it does not.
    async fn resolves(&self, program: &str, runner: Option<&str>)
    -> anyhow::Result<Option<String>>;
    /// Run a command through the host's exec runner, with the source's
    /// nested credentials presented to it, killed on cancel or timeout.
    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput>;

    /// The source's per-user state directory, for a source with a
    /// [`SignIn`]: the path only, created by the first write. A source puts
    /// it in a command's `env`; it never opens it itself.
    fn state_dir(&self) -> Option<&Path> {
        None
    }
    /// The state file at `rel` (`/`-separated parts of
    /// `[A-Za-z0-9._-]{1,255}`), `None` when it does not exist. At most 1 MiB.
    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Err(no_state("state_read", rel))
    }
    /// Write `bytes` at `rel`, atomically and readable by the user only. At
    /// most 1 MiB.
    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let _ = bytes;
        Err(no_state("state_write", rel))
    }
    /// Remove the file or the whole subtree at `rel`, never following a link.
    /// A missing one is not an error.
    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        Err(no_state("state_remove", rel))
    }
    /// The stored answer to the choice `id` among `scope`, if any. A
    /// variable is never read here: only `heph auth login` reads one.
    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        Err(no_state("choice", &format!("{id}/{scope}")))
    }
}

/// A state call on a context that keeps none: a source without a
/// [`SignIn`], or a host that predates state.
fn no_state(what: &str, rel: &str) -> anyhow::Error {
    anyhow::anyhow!("{what}({rel:?}): this source keeps no state (it declares no sign-in)")
}

/// A source kind: one way to obtain material.
#[async_trait::async_trait]
pub trait CredentialSource: Send + Sync {
    /// The local name; the component is `<plugin>.<local>`.
    fn name(&self) -> &str;
    /// What a source of this kind declared with `config` yields. `kinds` is
    /// every registered material kind (G3), handed typed rather than in
    /// `config`, so a kind a source declares by name is looked up among them
    /// and none of it reaches the source's resolution key.
    ///
    /// Asked at every parse of the declaration, with no deadline: answer from
    /// `config` and `kinds` alone. A run that is cancelled drops the call.
    async fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield>;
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
    /// The handle to the source's sign-in, for a source that keeps per-user
    /// state and drives its own sign-in. Not the "does it sign in" predicate:
    /// [`sign_in_decl`](Self::sign_in_decl) is, and the host asks it first. A
    /// source loaded from a cdylib answers `Some` here whatever it does; the
    /// handle is valid only once `sign_in_decl` returned `Some`.
    fn sign_in(&self) -> Option<&dyn SignIn> {
        None
    }
    /// The state this declaration keeps, or `None` for a source that does
    /// not sign in itself. What the host decides by: a source loaded from a
    /// cdylib answers it across the seam, where [`sign_in`](Self::sign_in)
    /// alone cannot tell.
    ///
    /// Asked as [`SignIn::decl`] is.
    async fn sign_in_decl(&self, config: &serde_json::Value) -> anyhow::Result<Option<SignInDecl>> {
        match self.sign_in() {
            Some(sign_in) => sign_in.decl(config).await.map(Some),
            None => Ok(None),
        }
    }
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
    /// The registered kind `yields` is, if exactly one fits.
    pub yields_kind: Option<String>,
    pub presenter: String,
    /// The fields it needs and the source lacks, with their spellings.
    pub missing: Vec<AcceptedField>,
    /// The registered kinds the presenter accepts, by name.
    pub accepted: Vec<String>,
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
        let kind = self.yields_kind.as_deref().unwrap_or("no single kind");
        let missing = self
            .missing
            .iter()
            .map(|a| format!("`{}` (spelled {})", a.name, a.spellings.join(" or ")))
            .collect::<Vec<_>>()
            .join(", ");
        let accepted = if self.accepted.is_empty() {
            "none of the material kinds".to_string()
        } else {
            self.accepted.join(", ")
        };
        write!(
            f,
            "credential {}: source {} ({}) yields {kind} ({what}: {fields}), but `{}` needs \
             {missing}; it accepts {accepted}",
            self.credential, self.index, self.label, self.presenter
        )?;
        for hint in self.missing.iter().filter_map(|a| a.hint.as_deref()) {
            write!(f, ". {hint}")?;
        }
        Ok(())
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

    /// Neither a command's environment nor acquired material prints a value.
    #[test]
    fn no_debug_prints_a_secret() {
        const SECRET: &str = "marker-0123456789";
        let command = CommandRequest {
            argv: vec!["cloud".into(), "token".into()],
            env: vec![("A_VAR".into(), SECRET.into())],
            runner: None,
            timeout: Duration::from_secs(1),
        };
        let printed = format!("{command:?}");
        assert!(!printed.contains(SECRET), "{printed}");
        assert!(
            printed.contains(r#""A_VAR": <redacted, 17 bytes>"#),
            "{printed}"
        );
        let acquired = Acquired::Material(Material {
            fields: BTreeMap::from([("token".into(), SECRET.into())]),
            ..Material::default()
        });
        let printed = format!("{acquired:?}");
        assert!(!printed.contains(SECRET), "{printed}");
        assert!(printed.contains("token"), "{printed}");
    }

    #[test]
    fn source_outcomes_cross_typed() {
        // Skip and NeedsLogin round-trip as variants, never as text.
        let skip = ProbeOutcome::Skip {
            reason: "CLOUD_PROFILE unset".into(),
            sign_in_repairs: true,
        };
        let json = serde_json::to_string(&skip).expect("ser");
        let back: ProbeOutcome = serde_json::from_str(&json).expect("de");
        assert_eq!(back, skip);
        let login = Acquired::NeedsLogin {
            argv: vec![vec!["cloud".into(), "login".into()]],
            reason: None,
        };
        let json = serde_json::to_string(&login).expect("ser");
        match serde_json::from_str::<Acquired>(&json).expect("de") {
            Acquired::NeedsLogin { argv, .. } => assert_eq!(argv[0][0], "cloud"),
            Acquired::Material(_) => panic!("NeedsLogin arrived as material"),
        }
    }

    fn kinds() -> Vec<MaterialKindDecl> {
        vec![
            MaterialKindDecl::new("pair", &["key_id", "secret"], &["session"]),
            MaterialKindDecl::new("bearer", &["token"], &[]),
            MaterialKindDecl::new("id_token", &["id_token"], &[]),
            MaterialKindDecl::new(FILES_KIND, &[], &[]),
        ]
    }

    #[test]
    fn kinds_are_inferred_only_when_unambiguous() {
        let kinds = kinds();
        let infer = |f: &[&str]| MaterialKindDecl::infer(&set(f), &kinds);
        assert_eq!(infer(&["token"]), Some("bearer"));
        assert_eq!(infer(&["key_id", "secret"]), Some("pair"));
        assert_eq!(infer(&["key_id", "secret", "session"]), Some("pair"));
        assert_eq!(infer(&["key_id"]), None);
        assert_eq!(infer(&["token", "id_token"]), None);
        assert_eq!(infer(&["value"]), None);
        // A kind of files never fits a field set, even an empty one.
        assert_eq!(infer(&[]), None);
        assert_eq!(Yield::Files(set(&["f"])).kind(&kinds), Some(FILES_KIND));
        // Nothing registered, nothing inferred.
        assert_eq!(MaterialKindDecl::infer(&set(&["token"]), &[]), None);
    }

    #[test]
    fn accepted_kinds_come_from_the_registered_kinds() {
        use crate::credential::kit::accepts;
        let kinds = kinds();
        let token = [accepts("token", &["token", "id_token"], true)];
        assert_eq!(accepted_kinds(&token, &kinds), ["bearer", "id_token"]);
        // An optional field counts toward what a kind holds.
        let session = [accepts("session", &["session"], true)];
        assert_eq!(accepted_kinds(&session, &kinds), ["pair"]);
        // Reading nothing accepts no kind in particular.
        assert!(accepted_kinds(&[], &kinds).is_empty());
    }

    /// A refusal ends with the hint of each field it misses, and only those.
    #[test]
    fn a_mismatch_ends_with_the_missing_fields_hints() {
        use crate::credential::kit::accepts;
        let needs = [
            accepts("secret", &["token"], true),
            accepts("username", &["username"], true).with_hint("pass `username = \"…\"`"),
        ];
        let yields = Yield::Fields(set(&["token"]));
        let missing = check_kind(&yields, &needs).expect_err("no username");
        let err = KindMismatch {
            credential: "//c:c".into(),
            index: 1,
            label: "exec".into(),
            yields,
            yields_kind: Some("bearer".into()),
            presenter: "p.q".into(),
            missing,
            accepted: vec!["basic".into()],
        };
        assert!(
            err.to_string()
                .ends_with("it accepts basic. pass `username = \"…\"`"),
            "{err}"
        );
        // Nothing missed with a hint: the message is unchanged.
        let plain = KindMismatch {
            missing: vec![accepts("secret", &["token"], true)],
            ..err
        };
        assert!(plain.to_string().ends_with("it accepts basic"), "{plain}");
    }

    /// A field without a hint is the wire shape a plugin predating `hint`
    /// writes and reads.
    #[test]
    fn an_unhinted_field_keeps_its_wire_shape() {
        use crate::credential::kit::accepts;
        let field = accepts("token", &["token"], true);
        let json = serde_json::to_value(&field).expect("ser");
        assert_eq!(
            json,
            serde_json::json!({"name": "token", "spellings": ["token"], "required": true})
        );
        let back: AcceptedField = serde_json::from_value(json).expect("de");
        assert_eq!(back, field);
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
        let kind = MaterialKindDecl::new("pair", &["key_id", "secret"], &["session"])
            .with_aliases("key_id", &["KeyId"])
            .with_aliases("secret", &["Secret"]);
        let bearer = MaterialKindDecl::new("bearer", &["token"], &[]);
        let basic = MaterialKindDecl::new("basic", &["username", "password"], &[]);
        let files = MaterialKindDecl::new(FILES_KIND, &[], &[]);
        let pair = m(&[("key_id", "a"), ("secret", "s")]);
        let aliased = m(&[("KeyId", "a"), ("Secret", "s")]);
        assert_eq!(kind.check(&pair), Ok(()));
        assert_eq!(kind.check(&aliased), Ok(()));
        assert_eq!(kind.check(&m(&[("key_id", "a")])), Err("secret"));
        // An alias is the kind's own: another kind does not accept it.
        assert_eq!(bearer.check(&m(&[("KeyId", "t")])), Err("token"));
        assert_eq!(bearer.check(&pair), Err("token"));
        assert_eq!(bearer.check(&m(&[("token", "t")])), Ok(()));
        assert_eq!(basic.check(&m(&[("username", "u")])), Err("password"));
        assert_eq!(files.check(&pair), Err(FILES_KIND));

        // What the check accepted, a reader and the inference see too.
        assert_eq!(kind.field(&aliased, "key_id"), Some("a"));
        assert_eq!(kind.field(&pair, "secret"), Some("s"));
        assert_eq!(kind.field(&aliased, "session"), None);
        assert_eq!(bearer.field(&aliased, "token"), None);
        let kinds = [kind.clone(), bearer.clone(), basic.clone(), files];
        let names = |set: &[&str]| set.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            MaterialKindDecl::infer(&names(&["KeyId", "Secret"]), &kinds),
            Some("pair")
        );
        assert_eq!(
            MaterialKindDecl::infer(&names(&["key_id", "Secret"]), &kinds),
            Some("pair")
        );
        assert_eq!(MaterialKindDecl::infer(&names(&["KeyId"]), &kinds), None);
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
