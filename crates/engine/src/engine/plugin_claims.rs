//! Whose a name is, when heph and a loaded plugin both want it.
//!
//! A plugin that was built once is loaded by every later heph, so a later heph
//! may not refuse one for a name that heph has only just taken. Two rules hold
//! that up, for the variables, files and kinds of material of a presenter and for
//! the schemes and hosts of a cache backend:
//! - the names reserved for heph are a fixed set, with those in it that its
//!   builtins claimed when plugins were first built for good. Every later name of
//!   heph's own is within `HEPH_*` or `heph*`, which no plugin may claim
//!   ([`ReservedClaim`]), or it is not reserved;
//! - any other name that a builtin claims gives way to a loaded plugin's claim to
//!   it, whichever of the two registers first.
//!
//! `builtins_claim_the_fixed_names_and_no_other`, among the tests of the binary's
//! bootstrap, compares the set with what the builtins claim.

use hplugin::credential::{HEPH_ENV_PREFIX, PresenterDecl};

/// What every scheme that is heph's begins with.
const HEPH_SCHEME_PREFIX: &str = "heph";

/// Where a plugin comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Part of this heph.
    Builtin,
    /// Its manifest was loaded.
    Loaded,
}

/// The plugin whose components are registered.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Claimant<'a> {
    pub(crate) plugin: &'a str,
    pub(crate) origin: Origin,
}

impl<'a> Claimant<'a> {
    pub(crate) fn builtin(plugin: &'a str) -> Self {
        let origin = Origin::Builtin;
        Self { plugin, origin }
    }

    pub(crate) fn loaded(plugin: &'a str) -> Self {
        let origin = Origin::Loaded;
        Self { plugin, origin }
    }
}

#[cfg(test)]
impl<'a> From<&'a str> for Claimant<'a> {
    fn from(plugin: &'a str) -> Self {
        Self::loaded(plugin)
    }
}

/// A loaded plugin claims a name that is heph's, whichever heph loads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservedClaim {
    pub plugin: String,
    /// `<plugin>` or `<plugin>.<local>`.
    pub component: String,
    pub claim: Claim,
}

/// What is claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// A credential presenter's variable, or `X*` for all that begin with `X`.
    Variable(String),
    /// A name that a credential presenter gives a file, a directory or an
    /// executable.
    File(String),
    /// A kind of material that a credential presenter defines.
    Kind(String),
    /// A cache backend's scheme, without `://`.
    Scheme(String),
}

impl ReservedClaim {
    /// Refuses a presenter for a name in its `decl` that is heph's.
    pub(crate) fn check_presenter(
        by: Claimant<'_>,
        component: &str,
        decl: &PresenterDecl,
    ) -> Result<(), Self> {
        let file = || decl.heph_file().map(|name| Claim::File(name.to_owned()));
        let kind = || decl.heph_kind().map(|name| Claim::Kind(name.to_owned()));
        let variable = decl.heph_variable().map(Claim::Variable);
        Self::refuse(by, component, variable.or_else(file).or_else(kind))
    }

    /// Refuses the reserved one of a cache backend's `schemes`.
    pub(crate) fn check_schemes(
        by: Claimant<'_>,
        component: &str,
        schemes: &[String],
    ) -> Result<(), Self> {
        let mut schemes = schemes.iter();
        let reserved = schemes.find(|scheme| scheme.starts_with(HEPH_SCHEME_PREFIX));
        Self::refuse(by, component, reserved.map(|s| Claim::Scheme(s.clone())))
    }

    fn refuse(by: Claimant<'_>, component: &str, claim: Option<Claim>) -> Result<(), Self> {
        match claim {
            Some(claim) if by.origin == Origin::Loaded => Err(Self {
                plugin: by.plugin.to_owned(),
                component: component.to_owned(),
                claim,
            }),
            _ => Ok(()),
        }
    }
}

impl std::fmt::Display for ReservedClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (plugin, component) = (&self.plugin, &self.component);
        write!(f, "plugin {plugin:?} cannot be loaded: ")?;
        match &self.claim {
            Claim::Variable(name) => write!(
                f,
                "its credential presenter `{component}` claims the variable `{name}`, and every \
                 variable that begins with `{HEPH_ENV_PREFIX}` is heph's own"
            )?,
            Claim::File(name) => write!(
                f,
                "its credential presenter `{component}` claims the file name `{name}`, which is \
                 heph's own"
            )?,
            Claim::Kind(name) => write!(
                f,
                "its credential presenter `{component}` claims the material kind `{name}`, which \
                 is heph's own"
            )?,
            Claim::Scheme(scheme) => write!(
                f,
                "its cache backend `{component}` claims the scheme `{scheme}://`, and every \
                 scheme that begins with `{HEPH_SCHEME_PREFIX}` is heph's own"
            )?,
        }
        write!(
            f,
            ". Use a release of {plugin:?} that claims another name, or remove the plugin from \
             `plugins:` in `.hephconfig`"
        )
    }
}

impl std::error::Error for ReservedClaim {}
