//! The environment variables that tell the programs of a target about the CA
//! bundle of its run, and the `caVariables` option that names them.

use hexecrunner::machine::table::MAIN_CA_VAR;
use hexecrunner::machine::variables::CaVars;
use hplugin::config::{Options, decode_opt};
use serde::{Deserialize, Deserializer, de};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::path::Path;

pub(super) const OPTION: &str = "caVariables";

/// This variable names a folder of CAs, and heph has only a file.
const CA_FOLDER_VARIABLE: &str = "SSL_CERT_DIR";

/// The variables that the `exec` driver's options `opts` name, after
/// `SSL_CERT_FILE`. The `bash` driver, and the commands that heph starts itself,
/// use the same ones.
pub fn ca_variables(opts: &Options) -> anyhow::Result<CaVars> {
    let names: Option<Option<Vec<Name>>> = decode_opt(opts, "exec driver", OPTION)?;
    let names = names.flatten().unwrap_or_default();
    Ok(CaVars::new(names.into_iter().map(|name| name.0)))
}

/// Refuse the option on the `bash` driver, where it would have no effect.
pub(super) fn refuse_on_bash(opts: &Options) -> anyhow::Result<()> {
    anyhow::ensure!(
        !opts.contains_key(OPTION),
        "bash driver: `{OPTION}` is an option of the `exec` plugin, and `bash` uses its list: \
         move it to the options of `exec`"
    );
    Ok(())
}

/// The name of an environment variable that can name a file of CAs.
struct Name(String);

impl Name {
    fn parse(name: &str) -> Result<Self, String> {
        let starts_well = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
        if !starts_well || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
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
impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = Name;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("the name of an environment variable")
            }

            fn visit_str<E: de::Error>(self, name: &str) -> Result<Name, E> {
                Name::parse(name).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Point the variables `vars` of `env` at `bundle`.
///
/// `declared` has the names that the target, a scratch or a credential sets. A
/// target that sets [`MAIN_CA_VAR`] has chosen its CAs, so it gets no variable. A
/// [`MAIN_CA_VAR`] passed from the host gets the bundle, which has the CAs of the
/// host's file. Any other variable that is set already keeps its value, because the
/// bundle can lack the CAs in its file.
pub(super) fn set(
    env: &mut Vec<(OsString, OsString)>,
    vars: &CaVars,
    bundle: &Path,
    declared: &BTreeSet<String>,
) {
    if declared.contains(MAIN_CA_VAR) {
        return;
    }
    for name in vars.iter() {
        match env.iter_mut().find(|(k, _)| k == name) {
            Some((_, value)) if name == MAIN_CA_VAR => *value = bundle.into(),
            Some(_) => {}
            None => env.push((name.into(), bundle.into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(list: &str) -> anyhow::Result<Vec<String>> {
        let opts = serde_yaml::from_str(&format!("{OPTION}: {list}"))?;
        Ok(ca_variables(&opts)?.iter().map(str::to_string).collect())
    }

    #[test]
    fn the_option_adds_names_and_refuses_what_is_no_name() {
        let names = named("[B, _tool9, SSL_CERT_FILE, B, \"true\"]").expect("names");
        assert_eq!(names, [MAIN_CA_VAR, "B", "_tool9", "true"]);
        let none = ca_variables(&Options::new()).expect("no option");
        assert_eq!(none, CaVars::default());
        for bad in [
            "[1]",
            "[true]",
            "[~]",
            "[\"\"]",
            "[9TOOL]",
            "[TOOL-CA]",
            "[\"TOOL\\n\"]",
            "[SSL_CERT_DIR]",
            "TOOL",
        ] {
            let error = format!("{:#}", named(bad).expect_err(bad));
            assert!(error.contains(OPTION), "{bad}: {error}");
        }
    }

    #[test]
    fn what_the_target_or_the_host_set_decides_which_variables_name_the_bundle() {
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
            set(&mut env, &vars, Path::new(bundle), &declared);
            let value = |name: &str| {
                let found = env.iter().find(|(k, _)| k == name);
                found.and_then(|(_, v)| v.to_str())
            };
            assert_eq!((value(main), value(tool)), want, "{given:?}");
        }
    }
}
