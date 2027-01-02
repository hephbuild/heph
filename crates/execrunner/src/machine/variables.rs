//! The variables that heph points at the bundle.

use super::table::MAIN_CA_VAR;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;

/// The names of the variables: [`MAIN_CA_VAR`], and then those that the workspace's
/// config adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaVars(Arc<[String]>);

impl CaVars {
    /// [`MAIN_CA_VAR`] and `added`, each name once.
    pub fn new(added: impl IntoIterator<Item = String>) -> Self {
        let mut names = vec![MAIN_CA_VAR.to_string()];
        for name in added {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        Self(names.into())
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    pub fn contains(&self, name: impl AsRef<OsStr>) -> bool {
        self.iter().any(|known| name.as_ref() == known)
    }

    /// Point these variables of `env` at `bundle`.
    ///
    /// `declared` has the names that the declaration of the command sets. If it has
    /// [`MAIN_CA_VAR`], the command has chosen its CAs, so it gets no variable. A
    /// [`MAIN_CA_VAR`] passed from the host gets the bundle, which has the CAs of the
    /// host's file. Any other variable that is set already keeps its value, because
    /// the bundle can lack the CAs in its file.
    pub fn point_at(
        &self,
        bundle: &Path,
        env: &mut Vec<(OsString, OsString)>,
        declared: &BTreeSet<String>,
    ) {
        if declared.contains(MAIN_CA_VAR) {
            return;
        }
        for name in self.iter() {
            match env.iter_mut().find(|(k, _)| k == name) {
                Some((_, value)) if name == MAIN_CA_VAR => *value = bundle.into(),
                Some(_) => {}
                None => env.push((name.into(), bundle.into())),
            }
        }
    }
}

/// Only [`MAIN_CA_VAR`].
impl Default for CaVars {
    fn default() -> Self {
        Self::new([])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_adds_to_the_built_in_variable() {
        let names = |added: &[&str]| -> Vec<String> {
            let vars = CaVars::new(added.iter().map(|n| n.to_string()));
            vars.iter().map(str::to_string).collect()
        };
        assert_eq!(names(&[]), [MAIN_CA_VAR]);
        assert_eq!(
            names(&["B", MAIN_CA_VAR, "A", "B"]),
            [MAIN_CA_VAR, "B", "A"]
        );
    }

    #[test]
    fn what_is_declared_or_from_the_host_decides_which_variables_name_the_bundle() {
        let vars = CaVars::new(["TOOL_CA".to_string()]);
        let (main, tool, bundle) = (MAIN_CA_VAR, "TOOL_CA", "/bundle");
        // What is set, which of it is declared, and the values of both variables.
        for (given, declared, want) in [
            (&[][..], &[][..], (Some(bundle), Some(bundle))),
            (&[(main, "/mine")], &[main], (Some("/mine"), None)),
            (&[(tool, "/mine")], &[tool], (Some(bundle), Some("/mine"))),
            (&[(main, "/host")], &[], (Some(bundle), Some(bundle))),
            (&[(tool, "/host")], &[], (Some(bundle), Some("/host"))),
        ] {
            let mut env = given.iter().map(|(k, v)| (k.into(), v.into())).collect();
            let declared = declared.iter().map(|k| k.to_string()).collect();
            vars.point_at(Path::new(bundle), &mut env, &declared);
            let value = |name: &str| {
                let found = env.iter().find(|(k, _)| k == name);
                found.and_then(|(_, v)| v.to_str())
            };
            assert_eq!((value(main), value(tool)), want, "{given:?}");
        }
    }
}
