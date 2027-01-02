//! A `runner.json` is in the key of every target of its runner, so it must not
//! depend on the network of one machine. A runner target that writes down its
//! whole environment breaks this, because it has the CA variables too.

use super::bundle::names_a_bundle;
use super::table::PROXY_VARS;
use crate::config::{RUNNER_JSON, RunnerConfig};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

/// Checks each `runner.json` that an engine reads.
#[derive(Debug, Default)]
pub(super) struct RunnerJsonCheck {
    /// The runners that heph has warned about.
    warned: Mutex<HashSet<String>>,
}

impl RunnerJsonCheck {
    /// Refuse a `runner.json` that names a bundle of heph. Warn once about a
    /// runner whose config holds a proxy.
    ///
    /// The bundle can be in the home of another heph: a remote cache can hold a
    /// `runner.json` that another machine wrote.
    pub(super) fn check(&self, addr: &str, cfg: &RunnerConfig) -> anyhow::Result<()> {
        let mut bundle = names_a_bundle(&cfg.fingerprint).then(|| "fingerprint".to_string());
        let mut proxies = Vec::new();
        strings(&cfg.config, "config", &mut |at, name, text| {
            if names_a_bundle(text) {
                bundle.get_or_insert_with(|| at.to_string());
            }
            let is_proxy = PROXY_VARS.iter().any(|var| var.eq_ignore_ascii_case(name));
            if is_proxy && !text.is_empty() {
                proxies.push(at.to_string());
            }
        });
        if let Some(at) = bundle {
            anyhow::bail!(
                "runner {addr}: its {RUNNER_JSON} names a CA bundle that heph made for one \
                 machine, in `{at}`. The path differs between machines, and it would be in the \
                 cache key of every target of this runner. Leave that variable out of what the \
                 runner records: heph gives it to the runner's targets itself"
            );
        }
        if !proxies.is_empty() {
            let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
            if warned.insert(addr.to_string()) {
                tracing::warn!(
                    runner = addr,
                    held_in = proxies.join(", "),
                    "a runner's {RUNNER_JSON} holds a proxy, so machines with another proxy \
                     share no cache entry of its targets"
                );
            }
        }
        Ok(())
    }
}

/// Calls `visit` for every string in `value`, with where it is, the name of the
/// field that holds it, and the string. The name of a field is a string too.
fn strings(value: &Value, at: &str, visit: &mut impl FnMut(&str, &str, &str)) {
    match value {
        Value::String(text) => {
            let name = at.rsplit('.').next().unwrap_or(at);
            visit(at, name, text);
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                strings(item, &format!("{at}[{i}]"), visit);
            }
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                let at = format!("{at}.{name}");
                visit(&at, "", name);
                strings(field, &at, visit);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(fingerprint: &str, config: Value) -> (Result<(), String>, bool) {
        let cfg = RunnerConfig {
            version: 1,
            fingerprint: fingerprint.to_string(),
            runner: "wrap".to_string(),
            config,
            failure_hint: String::new(),
        };
        let check = RunnerJsonCheck::default();
        let result = check.check("//t:runner", &cfg).map_err(|e| e.to_string());
        let warned = !check.warned.lock().expect("lock").is_empty();
        (result, warned)
    }

    #[test]
    fn a_path_of_a_bundle_is_refused_wherever_it_is() {
        let sha = "a".repeat(64);
        for home in ["/h/.heph", "/another/home"] {
            let bundle = format!("{home}/machine/{sha}.pem");
            for (fingerprint, config, at) in [
                (
                    "fp",
                    json!({"env": {"SSL_CERT_FILE": bundle}}),
                    "config.env.SSL_CERT_FILE",
                ),
                (
                    "fp",
                    json!({"prefix": ["env", format!("A={bundle}")]}),
                    "config.prefix[1]",
                ),
                (
                    "fp",
                    json!({"x": {&bundle: 1}}),
                    &format!("config.x.{bundle}"),
                ),
                (&format!("PATH=/bin {bundle}"), json!({}), "fingerprint"),
            ] {
                let err = check(fingerprint, config).0.expect_err("refused");
                assert!(
                    err.starts_with("runner //t:runner: ") && err.contains(&format!("`{at}`")),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn a_path_beside_the_bundles_is_accepted() {
        for path in [
            "/h/.heph/machine",
            "/h/.heph/machine/a.pem",
            "/h/.heph/cache/x",
        ] {
            let (result, warned) = check(path, json!({"env": {"A": path}}));
            assert_eq!((result, warned), (Ok(()), false), "{path}");
        }
    }

    #[test]
    fn a_proxy_warns() {
        for (config, warns) in [
            (json!({"env": {"HTTPS_PROXY": "http://p"}}), true),
            (json!({"env": {"http_proxy": "http://p"}}), true),
            (json!({"env": {"HTTPS_PROXY": ""}}), false),
            (json!({"env": {"NO_PROXY": "localhost"}}), false),
            (json!({"runtime_pass_env": ["HTTPS_PROXY"]}), false),
        ] {
            assert_eq!(check("fp", config.clone()), (Ok(()), warns), "{config}");
        }
    }
}
