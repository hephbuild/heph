//! How material reaches a consumer.
//!
//! A presentation is the *shape* a credential arrives in, and nothing else. It
//! has one rule:
//!
//! > A presentation may carry only **material** and the handles needed to use
//! > it: keys, tokens, a token-file path, a helper argv. Anything that **selects
//! > content** (a region, an account, a project, a profile in the ambient
//! > config) is an ordinary hashed input on the consumer.
//!
//! A helper's profile name (e.g. a presenter's `profile`) is a handle. It names
//! the section heph writes for this credential, and the consumer's own hashed
//! command selects it.
//!
//! heph can check only a part of that rule:
//!
//! - A presentation has four keys, so a *key* like `region` beside them is
//!   refused.
//! - A helper's config belongs to its presenter, which refuses keys it does not
//!   read.
//! - A presenter declares the variables that select content, and the host
//!   refuses them.
//! - A **value** in `env` that selects content under any other name is not
//!   caught. heph cannot tell it from a handle such as a role name.
//!
//! For that last case there is only a contract: a target whose *output* depends
//! on which identity ran it is not cacheable, and says so with `cache = False`.
//! No check enforces it, because that would stop CI from sharing the result of
//! any private fetch through the remote cache. `heph auth explain` is there to
//! audit it. See `docs/CREDENTIALS.md`, "The rule that is easiest to get wrong".

use anyhow::Context as _;
use hcore::htvalue::Value;
use hplugin::credential::kit::check_template;
use hplugin::driver::Deferred;
use hplugin::htspec::{FromSpecValue, SpecStruct};
use std::collections::BTreeMap;

/// A helper presentation: the presenter that speaks a callback protocol on a
/// tool's behalf, and its configuration.
///
/// Each protocol is a **third-party wire format with exactly one correct
/// encoding**. So it is a presenter in the plugin that owns the format, and
/// authors do not write it by hand. The auth plugin knows none of them.
/// `presenter` names the component (`<plugin>` or `<plugin>.<name>`, as
/// `heph tool plugin list` lists it). The rest of the dict is opaque here: it is
/// the config of that presenter, which checks it at parse.
///
/// Serialized flat, `{"presenter": …, <config keys, sorted>}`. The resolution
/// key covers that text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Default)]
pub struct Helper {
    /// The presenter component.
    pub presenter: String,
    /// Everything else the author wrote, for the presenter.
    #[serde(flatten)]
    pub config: BTreeMap<String, serde_json::Value>,
}

impl Helper {
    /// The presenter's config: the dict without `presenter`.
    pub fn config_value(&self) -> serde_json::Value {
        serde_json::Value::Object(
            self.config
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    }
}

/// The kind of `${netrc:<field>}`, which `heph.auth.netrc` writes for its
/// `login` and `password`, and why a value cannot be one netrc token. Both
/// belong to the template renderer, which is in the SDK because presenters in
/// several plugins share it.
pub use hplugin::credential::kit::{NETRC_KIND, NetrcTokenProblem};

/// How material reaches the sandbox.
///
/// The shapes compose: a helper may be a `files` config, an `env` that points at
/// it, and the callback argv.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Default, SpecStruct)]
pub struct Presentation {
    /// Name → template. Injected as **runtime** environment, never through the
    /// target's `env` or `pass_env`, so it cannot reach a def hash.
    pub env: BTreeMap<String, Deferred<String>>,
    /// Name → content template. Written by the host at `0600` under the sandbox
    /// root, beside the workspace directory and never inside it, and deleted at
    /// run end whatever the outcome. Reachable as `${file:<name>}`.
    pub files: BTreeMap<String, Deferred<String>>,
    /// A callback protocol. The only presentation that survives expiry.
    #[spec(parse = parse_helper, ty = super::functions::helper_ty())]
    pub helper: Option<Helper>,
    /// netrc entries, which the host renders and **merges** with every other
    /// netrc credential of the same target into the one file `NETRC` names.
    /// What `heph.auth.netrc` returns.
    ///
    /// Left out of the serialization when unset. Otherwise every declaration
    /// without it would get another resolution key and lose the material that
    /// an older heph cached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub netrc: Option<Netrc>,
}

/// A netrc presentation: one `machine <m> login <login> password <password>`
/// entry per machine.
///
/// It is typed, and not a `files` template, so that the host can merge the
/// entries of every netrc credential of a target into one file. The host also
/// refuses a machine that two of them cover, and tells a driver which credential
/// covers which host (`CredentialMount::netrc`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Default, SpecStruct)]
pub struct Netrc {
    /// The hosts this credential covers, one entry each.
    pub machines: Vec<String>,
    /// The `login` token: a template over material, `${netrc:<field>}`.
    pub login: Deferred<String>,
    /// The `password` token, likewise.
    pub password: Deferred<String>,
}

/// The variable a netrc presentation points at the consumer's merged netrc.
pub const NETRC_ENV: &str = "NETRC";

/// The name of a credential's own netrc file in its directory, which a
/// `files` entry beside a `netrc` presentation may not take.
pub const NETRC_FILE: &str = "netrc";

impl Netrc {
    /// The machines in lower case, to compare two credentials: a host name is
    /// case-insensitive.
    pub fn machine_keys(&self) -> impl Iterator<Item = String> + '_ {
        self.machines.iter().map(|m| m.to_ascii_lowercase())
    }
}

impl Presentation {
    pub fn is_empty(&self) -> bool {
        self.env.is_empty()
            && self.files.is_empty()
            && self.helper.is_none()
            && self.netrc.is_none()
    }

    /// The presenter calls that render this presentation, in order: the template
    /// presenter for `env`/`files`, then `netrc`, then the helper's presenter.
    ///
    /// Each call holds the presenter's part of the declaration and the name of
    /// the presentation's helper presenter. The host turns that name into the
    /// callback argv, from which every presenter renders `${helper:…}`.
    pub fn calls(&self) -> anyhow::Result<Vec<PresenterCall<'_>>> {
        use anyhow::Context as _;
        let helper = self.helper.as_ref().map(|h| h.presenter.as_str());
        let mut out = Vec::with_capacity(3);
        if !self.env.is_empty() || !self.files.is_empty() {
            out.push(PresenterCall {
                component: hplugin::credential::TEMPLATE_PRESENTER,
                config: serde_json::json!({ "env": self.env, "files": self.files }),
                helper,
            });
        }
        if let Some(n) = &self.netrc {
            out.push(PresenterCall {
                component: NETRC_PRESENTER,
                config: serde_json::to_value(n).context("serialize the netrc presentation")?,
                helper,
            });
        }
        if let Some(h) = &self.helper {
            out.push(PresenterCall {
                component: &h.presenter,
                config: h.config_value(),
                helper,
            });
        }
        Ok(out)
    }
}

/// The builtin netrc presenter's component.
pub const NETRC_PRESENTER: &str = "auth.netrc";

/// One presenter call of a [`Presentation`]: which presenter, its part of the
/// declaration, and the presentation's helper presenter.
#[derive(Debug, Clone, PartialEq)]
pub struct PresenterCall<'a> {
    /// `<plugin>` or `<plugin>.<local>`.
    pub component: &'a str,
    /// Handed to the presenter as `PresentRequest::config`.
    pub config: serde_json::Value,
    /// The presentation's helper presenter, if any: the host passes the
    /// callback argv (`PresentRequest::helper`), which names it, to every call.
    pub helper: Option<&'a str>,
}

impl Presentation {
    /// Parse a presentation from its BUILD-file value, then check it.
    ///
    /// The value is a dict written by hand or returned by a `heph.auth.*` preset.
    /// Both have the same form.
    ///
    /// `#[derive(SpecStruct)]` does the parsing: the key set, the decoding of
    /// each field and the refusal of unknown keys come from the field list, so
    /// the parser and the schema cannot differ. This function adds the refusal
    /// of an empty presentation and [`validate`](Self::validate).
    pub fn parse(v: &Value) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let out = Self::from_spec_value(v).context(
            "credential `present` takes `env` (name → template), `files` (name → content \
             template) and/or `helper` (a callback protocol). Configuration that selects content \
             (a region, an account, a project) is a hashed input on the consumer, not part of a \
             presentation",
        )?;
        if out.is_empty() {
            anyhow::bail!(
                "credential `present` is empty — a credential that presents nothing hands its \
                 consumer no identity"
            );
        }
        out.validate()?;
        Ok(out)
    }

    /// Refuse a template that refers to a kind that does not exist here, a bad
    /// file name and a bad netrc.
    ///
    /// The check is on the declaration, so a mistake is reported once and before
    /// any material is fetched. At acquisition time it would be reported once
    /// per consumer.
    fn validate(&self) -> anyhow::Result<()> {
        // A presented file's name becomes one path component under the run's
        // credential directory. Any other name could write outside it. The
        // teardown removes only that directory, so a `0600` token outside it
        // would never be deleted.
        for name in self.files.keys() {
            validate_file_name(name)?;
        }
        // The helper's config is not checked here. Only its presenter knows which
        // of the fields are templates, and its `check` runs at parse.
        let netrc = self
            .netrc
            .iter()
            .flat_map(|n| [("netrc.login", &n.login), ("netrc.password", &n.password)]);
        for (name, tmpl) in self
            .env
            .iter()
            .chain(self.files.iter())
            .map(|(k, v)| (k.as_str(), v))
            .chain(netrc)
        {
            check_template(name, tmpl.raw())?;
        }
        if let Some(n) = &self.netrc {
            n.validate()?;
            if self.env.contains_key(NETRC_ENV) {
                anyhow::bail!(
                    "`{NETRC_ENV}` in `env` beside `netrc`: heph points `{NETRC_ENV}` at the netrc \
                     it merges from every netrc credential of the target. Drop it from `env`"
                );
            }
            if self.files.contains_key(NETRC_FILE) {
                anyhow::bail!(
                    "a `files` entry named `{NETRC_FILE}` beside `netrc`: that name is the \
                     credential's own netrc file. Rename the entry"
                );
            }
        }
        Ok(())
    }
}

impl Netrc {
    /// There is at least one machine, and each is one netrc token. A netrc with
    /// no machine covers nothing, because heph writes no `default` entry.
    fn validate(&self) -> anyhow::Result<()> {
        if self.machines.is_empty() {
            anyhow::bail!(
                "`netrc` needs at least one entry in `machines` — a netrc with no machine \
                 authenticates nothing"
            );
        }
        for m in &self.machines {
            // A host name, not material: quoting it is safe.
            if let Some(problem) = NetrcTokenProblem::of(m) {
                anyhow::bail!("netrc machine {m:?} {problem}, so it cannot be one netrc token");
            }
        }
        for (name, t) in [("login", &self.login), ("password", &self.password)] {
            if t.raw().is_empty() {
                anyhow::bail!("`netrc` needs a `{name}`");
            }
        }
        Ok(())
    }
}

/// A presented file's name must be a single plain path component.
pub fn validate_file_name(name: &str) -> anyhow::Result<()> {
    let mut comps = std::path::Path::new(name).components();
    let plain =
        matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none();
    if !plain {
        anyhow::bail!(
            "credential file name {name:?} must be a plain name with no `/` and no `..` — it \
             becomes one path component under the run's credential directory, and that directory \
             is what gets deleted at run end"
        );
    }
    Ok(())
}

/// The key of a helper dict that names its presenter.
pub use hplugin::credential::HELPER_PRESENTER_KEY;

/// The key that helper dicts written for an older heph name their presenter by.
/// It is refused, not ignored, so that the error can say what to write.
const LEGACY_HELPER_KEY: &str = "dialect";

/// `helper = "<component>"`, the shorthand for a presenter that needs no config,
/// or `{"presenter": "<component>", …config}`.
///
/// Here the dict is only split and converted. The presenter checks the keys of
/// its config at parse, through the engine.
fn parse_helper(v: &Value) -> anyhow::Result<Option<Helper>> {
    let name_it = || {
        format!(
            "name the presenter component: `helper = {{\"{HELPER_PRESENTER_KEY}\": \
             \"<plugin>.<name>\", …}}`; `heph tool plugin list` lists them"
        )
    };
    let h = match v {
        Value::Null() => return Ok(None),
        Value::String(_) | Value::Template(_) => Helper {
            presenter: String::from_spec_value(v).context("credential `present.helper`")?,
            config: BTreeMap::new(),
        },
        Value::Map(m) => {
            if m.contains_key(LEGACY_HELPER_KEY) {
                anyhow::bail!(
                    "credential `present.helper` takes no `{LEGACY_HELPER_KEY}`: {}",
                    name_it()
                );
            }
            let presenter = m
                .get(HELPER_PRESENTER_KEY)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "credential `present.helper` needs a `{HELPER_PRESENTER_KEY}`: {}",
                        name_it()
                    )
                })
                .and_then(|p| {
                    String::from_spec_value(p).with_context(|| {
                        format!("credential `present.helper.{HELPER_PRESENTER_KEY}`")
                    })
                })?;
            let config = m
                .iter()
                .filter(|(k, _)| k.as_str() != HELPER_PRESENTER_KEY)
                .map(|(k, v)| {
                    to_json(v)
                        .with_context(|| format!("credential `present.helper.{k}`"))
                        .map(|j| (k.clone(), j))
                })
                .collect::<anyhow::Result<_>>()?;
            Helper { presenter, config }
        }
        other => anyhow::bail!(
            "credential `present.helper` must be a presenter component or a dict, got {}",
            other.render()
        ),
    };
    if h.presenter.is_empty() {
        anyhow::bail!(
            "credential `present.helper` names an empty presenter: {}",
            name_it()
        );
    }
    // These two already render `env`/`files` and `netrc`. A helper that names one
    // would render the presentation twice.
    for (own, key) in [
        (hplugin::credential::TEMPLATE_PRESENTER, "`env`/`files`"),
        (NETRC_PRESENTER, "`netrc`"),
    ] {
        if h.presenter == own {
            anyhow::bail!(
                "credential `present.helper` names `{own}`, which is what {key} render through: \
                 write {key} instead"
            );
        }
    }
    Ok(Some(h))
}

/// A BUILD value as the JSON a presenter decodes its config from.
fn to_json(v: &Value) -> anyhow::Result<serde_json::Value> {
    use serde_json::Value as J;
    Ok(match v {
        Value::Null() => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => J::from(*i),
        Value::Uint(u) => J::from(*u),
        Value::Float(f) => J::Number(
            serde_json::Number::from_f64(*f)
                .ok_or_else(|| anyhow::anyhow!("{f} has no JSON form"))?,
        ),
        Value::String(s) => J::String(s.clone()),
        Value::Template(t) => J::String(t.text().to_owned()),
        Value::List(items) => J::Array(items.iter().map(to_json).collect::<anyhow::Result<_>>()?),
        // A BUILD dict is a `HashMap`, and the resolution key covers this JSON.
        // So the object is built from a sorted iterator, which gives sorted keys
        // with or without serde_json's `preserve_order`.
        Value::Map(m) => J::Object(
            m.iter()
                .map(|(k, v)| Ok((k.clone(), to_json(v)?)))
                .collect::<anyhow::Result<BTreeMap<_, _>>>()?
                .into_iter()
                .collect(),
        ),
    })
}

// An entry of `sources` is a bare address or an inline source of the kind its
// `kind` names. The derive's field types cannot describe that, so
// [`SourceDecl::parse`] dispatches by hand. The three helpers below add the field
// name to the error. They decode with `FromSpecValue`, as every other driver
// does, so a string means the same thing everywhere.

pub(crate) fn string(v: &Value, what: &str) -> anyhow::Result<String> {
    use anyhow::Context as _;
    String::from_spec_value(v).with_context(|| format!("credential `{what}`"))
}

pub(crate) fn strings(v: &Value, what: &str) -> anyhow::Result<Vec<String>> {
    use anyhow::Context as _;
    Vec::<String>::from_spec_value(v).with_context(|| format!("credential `{what}`"))
}

pub(crate) fn str_map(v: &Value, what: &str) -> anyhow::Result<BTreeMap<String, String>> {
    use anyhow::Context as _;
    BTreeMap::<String, String>::from_spec_value(v).with_context(|| format!("credential `{what}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The resolution key covers this JSON, where a template is its text. In a
    /// source's options (`component_config`) a template is refused, and so is
    /// the same text as a plain string.
    #[test]
    fn a_template_hashes_as_its_text() {
        let text = "${read://a:b}";
        let template = Value::Template(Box::new(
            hcore::references::Template::of(text).expect("splits"),
        ));
        let nested = |v| map(&[("user", Value::List(vec![v]))]);
        assert_eq!(
            to_json(&nested(template.clone())).expect("json"),
            to_json(&nested(s(text))).expect("json")
        );
        let refused = |v: &Value| format!("{:#}", string(v, "sources[0].x").expect_err("refused"));
        assert_eq!(refused(&template), refused(&s(text)));
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn helper(presenter: &str, config: &[(&str, serde_json::Value)]) -> Helper {
        Helper {
            presenter: presenter.to_string(),
            config: config
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        }
    }

    /// A presentation is the template presenter, then netrc, then its helper's
    /// presenter, each with its part of the declaration.
    #[test]
    fn a_presentation_maps_to_its_presenter_calls_in_order() {
        let p = Presentation {
            env: BTreeMap::from([("TOOL_CONFIG".to_string(), Deferred::new("${file:kc}"))]),
            netrc: Some(Netrc {
                machines: vec!["x.example".to_string()],
                login: Deferred::new("${netrc:u}"),
                password: Deferred::new("${netrc:p}"),
            }),
            helper: Some(helper(
                "x.proto",
                &[("hosts", serde_json::json!(["git.example"]))],
            )),
            ..Presentation::default()
        };
        let calls = p.calls().expect("calls");
        let names: Vec<&str> = calls.iter().map(|c| c.component).collect();
        assert_eq!(names, ["auth.template", "auth.netrc", "x.proto"]);
        assert!(calls.iter().all(|c| c.helper == Some("x.proto")));
        assert_eq!(
            calls.first().map(|c| &c.config),
            Some(&serde_json::json!({"env": {"TOOL_CONFIG": "${file:kc}"}, "files": {}}))
        );
        assert_eq!(
            calls.get(1).map(|c| &c.config["login"]),
            Some(&serde_json::json!("${netrc:u}"))
        );
        assert_eq!(
            calls.get(2).map(|c| &c.config["hosts"]),
            Some(&serde_json::json!(["git.example"]))
        );

        // A helper alone is one call, to the component it names, with an empty
        // config when it has none. An empty presentation makes no call.
        let only = Presentation {
            helper: Some(helper("y", &[])),
            ..Presentation::default()
        };
        let calls = only.calls().expect("calls");
        assert_eq!(calls.iter().map(|c| c.component).collect::<Vec<_>>(), ["y"]);
        assert_eq!(
            calls.first().map(|c| &c.config),
            Some(&serde_json::json!({}))
        );
        assert!(Presentation::default().calls().expect("calls").is_empty());
    }

    #[test]
    fn an_env_presentation_parses() {
        let p = Presentation::parse(&map(&[("env", map(&[("API_TOKEN", s("${token}"))]))]))
            .expect("parse");
        assert_eq!(p.env.get("API_TOKEN").map(|d| d.raw()), Some("${token}"));
    }

    /// A presentation refuses `${runtime_read://…}` in every template field and
    /// names it in the error, but accepts `${read://…}` in the same place.
    #[test]
    fn runtime_read_allowed_or_refused_per_driver() {
        Presentation::parse(&map(&[(
            "env",
            map(&[("ROLE", s("${read://infra:role}"))]),
        )]))
        .expect("a read is accepted");
        for field in ["env", "files"] {
            let err = Presentation::parse(&map(&[(
                field,
                map(&[("X", s("role:${runtime_read://infra:role}"))]),
            )]))
            .expect_err(field);
            let msg = format!("{err:#}");
            assert!(
                msg.contains("refuses `${runtime_read://…}`")
                    && msg.contains("a label, never a selector"),
                "{field}: {msg}"
            );
        }
    }

    /// A deferred value is allowed only in a presentation template. heph renders
    /// nothing else in a credential, so elsewhere the text would reach the tool
    /// as it is written.
    #[test]
    fn a_deferred_reference_outside_a_presentation_template_is_refused() {
        // The value of an `env`/`files` entry is a template: allowed.
        Presentation::parse(&map(&[(
            "env",
            map(&[("ROLE", s("${read://infra:role}"))]),
        )]))
        .expect("a presentation template renders references");

        // Its *key* is not.
        let err = Presentation::parse(&map(&[("env", map(&[("${read://infra:name}", s("x"))]))]))
            .expect_err("a variable name is not a template");
        assert!(
            format!("{err:#}").contains("does not accept one"),
            "{err:#}"
        );
        // In a helper's handles, the presenter refuses it (`kit::no_deferred`,
        // in its `check`).
    }

    #[test]
    fn a_region_has_nowhere_to_go() {
        // A region selects content, so a presentation has no key for it.
        let err = Presentation::parse(&map(&[("region", s("eu-west-1"))])).expect_err("must fail");
        let msg = format!("{err:#}");
        // The derive names the refused key, and the context says where a region
        // belongs.
        assert!(msg.contains("region"), "{msg}");
        assert!(msg.contains("hashed input on the consumer"), "{msg}");
    }

    #[test]
    fn an_unknown_template_kind_is_rejected_at_the_declaration() {
        let err = Presentation::parse(&map(&[("env", map(&[("A", s("${secret:x}"))]))]))
            .expect_err("must fail");
        assert!(
            format!("{err:#}").contains("unknown template kind"),
            "{err:#}"
        );
    }

    #[test]
    fn a_bare_field_reference_is_accepted_because_only_a_source_knows_its_fields() {
        Presentation::parse(&map(&[("env", map(&[("A", s("${anything}"))]))])).expect("parse");
    }

    #[test]
    fn a_file_name_that_escapes_the_credential_directory_is_rejected() {
        for bad in ["../leak", "a/b", "/tmp/leak", "..", "."] {
            let err = Presentation::parse(&map(&[("files", map(&[(bad, s("${token}"))]))]))
                .expect_err("must reject");
            assert!(format!("{err:#}").contains("plain name"), "{bad}: {err:#}");
        }
        Presentation::parse(&map(&[("files", map(&[("token", s("${token}"))]))])).expect("parse");
    }

    #[test]
    fn an_empty_presentation_is_rejected() {
        let err = Presentation::parse(&Value::Map(Default::default())).expect_err("must fail");
        assert!(format!("{err:#}").contains("presents nothing"), "{err:#}");
    }

    /// The dict names its presenter, and everything else is that presenter's
    /// config. The config is opaque here and is serialized flat with sorted
    /// keys. The resolution key covers that text.
    #[test]
    fn a_helper_names_its_presenter_and_the_rest_is_its_config() {
        let p = Presentation::parse(&map(&[(
            "helper",
            map(&[
                ("presenter", s("x.proto")),
                ("zone", s("b")),
                ("hosts", Value::List(vec![s("h.example")])),
                ("on", Value::Bool(true)),
            ]),
        )]))
        .expect("parse");
        let h = p.helper.expect("a helper");
        assert_eq!(h.presenter, "x.proto");
        assert_eq!(
            h.config_value(),
            serde_json::json!({"hosts": ["h.example"], "on": true, "zone": "b"})
        );
        assert_eq!(
            serde_json::to_string(&h).expect("serialize"),
            r#"{"presenter":"x.proto","hosts":["h.example"],"on":true,"zone":"b"}"#
        );
        // The presenter's `check` accepts or refuses a deferred value in the
        // config, because auth cannot tell a template from a handle.
        Presentation::parse(&map(&[(
            "helper",
            map(&[("presenter", s("x")), ("role", s("${read://infra:a}"))]),
        )]))
        .expect("opaque to auth");
    }

    /// A nested dict in a helper's config serializes with sorted keys. In the
    /// iteration order of the BUILD map, the resolution key would change between
    /// runs.
    #[test]
    fn a_nested_helper_dict_serializes_in_key_order() {
        let keys: Vec<String> = (0..32).map(|i| format!("k{i:02}")).collect();
        let nested = |order: &mut dyn Iterator<Item = &String>| {
            let mut m = std::collections::HashMap::new();
            for k in order {
                m.insert(k.clone(), map(&[("z", s("1")), ("a", s(k))]));
            }
            Value::Map(m)
        };
        let key_of = |inner: Value| {
            let p = Presentation::parse(&map(&[(
                "helper",
                map(&[("presenter", s("x.proto")), ("opts", inner)]),
            )]))
            .expect("parse");
            serde_json::to_string(&p.helper.expect("a helper")).expect("serialize")
        };
        let forward = key_of(nested(&mut keys.iter()));
        let backward = key_of(nested(&mut keys.iter().rev()));
        assert_eq!(forward, backward);
        let sorted_inner: String = keys
            .iter()
            .map(|k| format!(r#""{k}":{{"a":"{k}","z":"1"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            forward,
            format!(r#"{{"presenter":"x.proto","opts":{{{sorted_inner}}}}}"#)
        );
    }

    /// The string shorthand is a component with no config.
    #[test]
    fn the_helper_shorthand_is_a_presenter_component() {
        let p = Presentation::parse(&map(&[("helper", s("x.proto"))])).expect("parse");
        let h = p.helper.expect("a helper");
        assert_eq!(h.presenter, "x.proto");
        assert!(h.config.is_empty());
    }

    /// A helper that names no presenter is refused. For a `dialect` key, the
    /// error says to name the component and where components are listed. It does
    /// not translate the old value to a component.
    #[test]
    fn a_helper_without_a_presenter_is_refused() {
        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "a leftover dialect",
                map(&[("dialect", s("x")), ("hosts", Value::List(vec![]))]),
                "takes no `dialect`",
            ),
            (
                "no presenter",
                map(&[("hosts", Value::List(vec![]))]),
                "needs a `presenter`",
            ),
            ("an empty one", s(""), "empty presenter"),
            (
                "a list",
                Value::List(vec![s("x")]),
                "a presenter component or a dict",
            ),
            (
                "a deferred one",
                map(&[("presenter", s("${read://p:n}"))]),
                "does not accept one",
            ),
        ];
        for (what, v, want) in cases {
            let err = Presentation::parse(&map(&[("helper", v)])).expect_err(what);
            let msg = format!("{err:#}");
            assert!(msg.contains(want), "{what}: {msg}");
            if what != "a deferred one" && what != "a list" {
                assert!(msg.contains("`heph tool plugin list`"), "{what}: {msg}");
            }
        }
    }

    /// `env`/`files` and `netrc` already render through auth's own two
    /// presenters. A helper that names one is refused, because the presentation
    /// would be rendered twice.
    #[test]
    fn a_helper_naming_auths_own_presenters_is_refused() {
        for own in ["auth.template", "auth.netrc"] {
            let err = Presentation::parse(&map(&[("helper", s(own))])).expect_err(own);
            assert!(
                format!("{err:#}").contains("render through"),
                "{own}: {err:#}"
            );
        }
    }
}
