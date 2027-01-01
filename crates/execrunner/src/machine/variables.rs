//! The variables that heph points at the bundle.

use super::table::MAIN_CA_VAR;
use std::ffi::OsStr;
use std::sync::Arc;

/// The names of the variables: [`MAIN_CA_VAR`], and then those that the workspace's
/// config adds. heph also merges the files that its own values of them name.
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
}
