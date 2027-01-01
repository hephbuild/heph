//! `network:` in `.hephconfig`: what heph does for the tools of targets on a
//! network that intercepts TLS.

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, de};
use std::fmt;

#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schemars(
    description = "How the tools of targets learn of the CAs that are added to this machine."
)]
pub struct NetworkConfig {
    /// More environment variables that heph points at its file of CAs, as
    /// `SSL_CERT_FILE` always is.
    #[schemars(
        description = "Environment variables that heph points at its file of CAs, in addition \
                       to `SSL_CERT_FILE`. Add the variable of each tool that does not read \
                       `SSL_CERT_FILE`. The names in a profile are added to those in the base \
                       file."
    )]
    #[serde(default)]
    #[schemars(transform = crate::schema::empty_is_null)]
    pub ca_variables: Vec<CaVariable>,
}

impl NetworkConfig {
    /// Add the names of `other`, each name once.
    pub(crate) fn merge(&mut self, other: Self) {
        for name in other.ca_variables {
            if !self.ca_variables.contains(&name) {
                self.ca_variables.push(name);
            }
        }
    }
}

/// The name of an environment variable that can name a file of CAs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaVariable(String);

/// This variable names a folder of CAs, and heph has only a file.
pub(crate) const CA_FOLDER_VARIABLE: &str = "SSL_CERT_DIR";

impl CaVariable {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The pattern in the schema accepts the same names.
    fn parse(name: &str) -> Result<Self, String> {
        let mut bytes = name.bytes();
        let starts_well = bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
        if !starts_well || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(format!(
                "{name:?} is not the name of an environment variable: use letters, digits and \
                 `_`, and do not start with a digit"
            ));
        }
        if name == CA_FOLDER_VARIABLE {
            return Err(format!(
                "{CA_FOLDER_VARIABLE} names a folder, but heph sets each variable in this list \
                 to a file: remove it"
            ));
        }
        Ok(Self(name.to_string()))
    }
}

/// Takes only a string. A `String` field also takes a plain number or boolean.
impl<'de> Deserialize<'de> for CaVariable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Name;

        impl de::Visitor<'_> for Name {
            type Value = CaVariable;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("the name of an environment variable")
            }

            fn visit_str<E: de::Error>(self, name: &str) -> Result<CaVariable, E> {
                CaVariable::parse(name).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Name)
    }
}

#[cfg(test)]
mod tests {
    use crate::ConfigYaml;

    fn names(config: &ConfigYaml) -> Vec<&str> {
        let network = config.network.as_ref().expect("network");
        network.ca_variables.iter().map(|n| n.as_str()).collect()
    }

    fn load(list: &str) -> Result<ConfigYaml, String> {
        serde_yaml::from_str(&format!("network:\n  caVariables: {list}\n"))
            .map_err(|e| e.to_string())
    }

    #[test]
    fn a_name_that_cannot_work_is_refused_with_its_place() {
        const NO_NAME: &str = "is not the name of an environment variable";
        const NO_TEXT: &str = "expected the name of an environment variable";
        for (name, why) in [
            ("\"\"", NO_NAME),
            ("9TOOL", NO_NAME),
            ("TOOL-CA", NO_NAME),
            ("TOOL=x", NO_NAME),
            ("\"TOOL \"", NO_NAME),
            ("\"TOOL\\n\"", NO_NAME),
            ("TOOL_É", NO_NAME),
            ("1", NO_TEXT),
            ("true", NO_TEXT),
            ("~", NO_TEXT),
            ("SSL_CERT_DIR", "SSL_CERT_DIR names a folder"),
        ] {
            let error = load(&format!("[GOOD, {name}]")).expect_err(name);
            assert!(error.contains(why), "{name}: {error}");
            assert!(error.contains("network.caVariables[1]"), "{name}: {error}");
        }
    }

    #[test]
    fn a_profile_adds_names_and_keeps_those_of_the_base() {
        let merged = |base: &str, profile: &str| {
            let mut base: ConfigYaml = serde_yaml::from_str(base).expect("base");
            base.merge(serde_yaml::from_str(profile).expect("profile"));
            base
        };
        let base = "network: {caVariables: [B, A]}";
        let both = merged(base, "network: {caVariables: [C, A]}");
        assert_eq!(names(&both), ["B", "A", "C"]);
        assert_eq!(names(&merged(base, "network: {}")), ["B", "A"]);
        assert_eq!(names(&merged(base, "version: v1")), ["B", "A"]);
        assert_eq!(names(&merged("version: v1", base)), ["B", "A"]);
    }
}
