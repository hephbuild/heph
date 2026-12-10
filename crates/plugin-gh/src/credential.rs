//! `heph.gh.*` credential functions: GitHub's sources and presentation,
//! as pure functions that expand to the builtin `auth` plugin's sources
//! (D3, D21). The gh plugin ships no source of its own: every token comes
//! from a user-declared tool (`cli_token`), the job's environment
//! (`job_token`), or one HTTP request to the Actions OIDC endpoint
//! (`actions_id_token`, I11, I16). `heph.auth.oidc("github_actions", …)`
//! maps to `actions_id_token` (D7).
//!
//! Each returns the same dict the matching `heph.auth.*` constructor returns
//! for the same declaration, so it keys exactly like a hand-written source.

use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use percent_encoding::utf8_percent_encode;
use std::collections::HashMap;
use std::sync::Arc;

/// The variable GitHub Actions sets in every job, and what each function's
/// default `when` names.
pub const ACTIONS_ENV: &str = "GITHUB_ACTIONS";

/// The job's token variable.
pub const JOB_TOKEN_ENV: &str = "GITHUB_TOKEN";

/// The Actions OIDC endpoint's URL and its bearer, set when the job has
/// `permissions: { id-token: write }`.
pub const ID_TOKEN_URL_ENV: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
pub const ID_TOKEN_BEARER_ENV: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";

/// The hint an `actions_id_token` source shows when it does not apply.
pub const ID_TOKEN_HINT: &str = "add `permissions: { id-token: write }` to the job";

fn s(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

fn strs(vs: impl IntoIterator<Item = String>) -> Value {
    Value::List(vs.into_iter().map(Value::String).collect())
}

/// One string or a list of them.
fn strs_ty() -> ParamType {
    ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)])
}

/// What `present` takes. The auth plugin's parser checks it in full.
fn presentation_arg_ty() -> ParamType {
    let leaf = ParamType::union(vec![
        ParamType::String,
        ParamType::Bool,
        ParamType::list(ParamType::String),
    ]);
    ParamType::map(ParamType::union(vec![
        ParamType::String,
        ParamType::map(leaf),
    ]))
}

/// The fields these functions' sources hold: a subset of the auth plugin's
/// source shape.
fn source_ty() -> ParamType {
    ParamType::strukt(vec![
        ("kind", ParamType::one_of(["env", "exec", "http"])),
        ("when", ParamType::String),
        ("credentials", strs_ty()),
        ("present", presentation_arg_ty()),
        ("hint", ParamType::String),
        ("names", strs_ty()),
        ("run", strs_ty()),
        ("tools", strs_ty()),
        ("login", ParamType::list(strs_ty())),
        ("yields", ParamType::one_of(["bearer", "id_token"])),
        ("url", ParamType::String),
        ("headers", ParamType::map(ParamType::String)),
        ("fields", ParamType::map(ParamType::String)),
    ])
}

/// The presentation `present` returns.
fn presentation_ty() -> ParamType {
    ParamType::strukt(vec![
        ("env", ParamType::map(ParamType::String)),
        (
            "helper",
            ParamType::strukt(vec![("dialect", ParamType::String), ("hosts", strs_ty())]),
        ),
    ])
}

/// `when`, `credentials`, `present` and `hint`, as every `heph.auth.*`
/// source constructor takes them.
fn common_params() -> Vec<Param> {
    vec![
        Param::optional("when", ParamType::String, Value::Null()),
        Param::optional("credentials", strs_ty(), Value::Null()),
        Param::optional("present", presentation_arg_ty(), Value::Null()),
        Param::optional("hint", ParamType::String, Value::Null()),
    ]
}

/// The common fields set on a call, onto `out`; `when` defaults to
/// `env:GITHUB_ACTIONS` where `in_actions`, and `hint` to `hint`.
fn apply_common(
    out: &mut HashMap<String, Value>,
    args: &FnArgs,
    in_actions: bool,
    hint: Option<&str>,
) {
    for key in ["when", "credentials", "present", "hint"] {
        if let Some(v) = args.named.get(key)
            && !matches!(v, Value::Null())
        {
            out.insert(key.to_string(), v.clone());
        }
    }
    if in_actions {
        out.entry("when".to_string())
            .or_insert_with(|| s(format!("env:{ACTIONS_ENV}")));
    }
    if let Some(h) = hint {
        out.entry("hint".to_string()).or_insert_with(|| s(h));
    }
}

fn opt_str<'a>(args: &'a FnArgs, name: &str) -> Option<&'a str> {
    match args.named.get(name) {
        Some(Value::String(v)) if !v.is_empty() => Some(v),
        _ => None,
    }
}

struct PureFn(fn(&FnArgs) -> anyhow::Result<Value>);

#[async_trait]
impl PluginFn for PureFn {
    async fn call(&self, _ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        (self.0)(&args).map(FnOutcome::from)
    }
}

fn def(
    name: &str,
    mut named: Vec<Param>,
    returns: ParamType,
    doc: &str,
    f: fn(&FnArgs) -> anyhow::Result<Value>,
) -> PluginFnDef {
    named.sort_by_key(|p| p.name);
    PluginFnDef {
        name: name.to_string(),
        signature: FnSignature {
            positional: vec![],
            named,
            variadic: None,
            returns,
        },
        doc: doc.to_string(),
        func: Arc::new(PureFn(f)),
    }
}

/// `heph.gh.cli_token`: `gh auth token`, run from `tool`.
pub fn cli_token(args: &FnArgs) -> anyhow::Result<Value> {
    let Some(tool) = opt_str(args, "tool") else {
        anyhow::bail!("heph.gh.cli_token: `tool` is required: the target that provides `gh`")
    };
    let bin = opt_str(args, "bin").unwrap_or("gh");
    let host: Vec<String> = opt_str(args, "hostname")
        .map(|h| vec!["--hostname".to_string(), h.to_string()])
        .unwrap_or_default();
    let argv = |verb: &str| {
        [bin, "auth", verb]
            .into_iter()
            .map(str::to_string)
            .chain(host.iter().cloned())
            .collect::<Vec<_>>()
    };
    let mut out = HashMap::from([
        ("kind".to_string(), s("exec")),
        ("run".to_string(), strs(argv("token"))),
        ("tools".to_string(), strs([tool.to_string()])),
        ("login".to_string(), Value::List(vec![strs(argv("login"))])),
        ("yields".to_string(), s("bearer")),
    ]);
    apply_common(&mut out, args, false, None);
    Ok(Value::Map(out))
}

/// `heph.gh.job_token`: the job's `GITHUB_TOKEN`, inside Actions.
pub fn job_token(args: &FnArgs) -> anyhow::Result<Value> {
    let mut out = HashMap::from([
        ("kind".to_string(), s("env")),
        ("names".to_string(), strs([JOB_TOKEN_ENV.to_string()])),
        ("yields".to_string(), s("bearer")),
    ]);
    apply_common(&mut out, args, true, None);
    Ok(Value::Map(out))
}

/// The OIDC request's URL template: the endpoint the job was handed, with
/// the audience percent-encoded into its query (GitHub's URL always carries
/// one), as the auth plugin's minting did before it moved here.
pub fn id_token_url(audience: Option<&str>) -> String {
    match audience {
        None => format!("${ID_TOKEN_URL_ENV}"),
        Some(a) => format!(
            "${ID_TOKEN_URL_ENV}&audience={}",
            utf8_percent_encode(a, crate::release::SEGMENT)
        ),
    }
}

/// `heph.gh.actions_id_token`: one `heph.auth.http` request to the Actions
/// OIDC endpoint. It reads `$ACTIONS_ID_TOKEN_REQUEST_*`, so its material is
/// never persisted (D22).
pub fn actions_id_token(args: &FnArgs) -> anyhow::Result<Value> {
    let mut out = HashMap::from([
        ("kind".to_string(), s("http")),
        (
            "url".to_string(),
            s(id_token_url(opt_str(args, "audience"))),
        ),
        (
            "headers".to_string(),
            Value::Map(HashMap::from([(
                "Authorization".to_string(),
                s(format!("Bearer ${ID_TOKEN_BEARER_ENV}")),
            )])),
        ),
        (
            "fields".to_string(),
            Value::Map(HashMap::from([("id_token".to_string(), s("value"))])),
        ),
        ("yields".to_string(), s("id_token")),
    ]);
    apply_common(&mut out, args, true, Some(ID_TOKEN_HINT));
    Ok(Value::Map(out))
}

/// `heph.gh.present`: `GH_TOKEN` plus a git credential helper for `hosts`,
/// the same presentation `heph.auth.github` returns.
pub fn present(args: &FnArgs) -> anyhow::Result<Value> {
    let hosts = match args.named.get("hosts") {
        None | Some(Value::Null()) => vec![s("github.com")],
        Some(Value::String(h)) => vec![s(h.clone())],
        Some(Value::List(hs)) => hs.clone(),
        Some(other) => anyhow::bail!("heph.gh.present: `hosts` must be strings, got {other:?}"),
    };
    Ok(Value::Map(HashMap::from([
        (
            "env".to_string(),
            Value::Map(HashMap::from([("GH_TOKEN".to_string(), s("${token}"))])),
        ),
        (
            "helper".to_string(),
            Value::Map(HashMap::from([
                ("dialect".to_string(), s("git")),
                ("hosts".to_string(), Value::List(hosts)),
            ])),
        ),
    ])))
}

/// The credential functions, `heph.gh.<name>`. They declare no target.
pub fn functions() -> Vec<PluginFnDef> {
    let with_common = |own: Vec<Param>| {
        let mut p = own;
        p.extend(common_params());
        p
    };
    vec![
        def(
            "cli_token",
            with_common(vec![
                Param::required("tool", ParamType::String),
                Param::optional("bin", ParamType::String, s("gh")),
                Param::optional("hostname", ParamType::String, Value::Null()),
            ]),
            source_ty(),
            "A source running `gh auth token` from `tool` (a target providing `gh`; \
             `bin` if it names it otherwise), yielding a bearer `${token}`. The token \
             reports no expiry, so it is never written to disk. `heph auth login` runs \
             `gh auth login`. `hostname` selects a GitHub Enterprise server.",
            cli_token,
        ),
        def(
            "job_token",
            with_common(vec![]),
            source_ty(),
            "A source reading the job's `GITHUB_TOKEN` as a bearer `${token}`, applying \
             only inside GitHub Actions (`when = \"env:GITHUB_ACTIONS\"` unless given).",
            job_token,
        ),
        def(
            "actions_id_token",
            with_common(vec![Param::optional(
                "audience",
                ParamType::String,
                Value::Null(),
            )]),
            source_ty(),
            "A source minting a GitHub Actions OIDC token for `audience`: one \
             `heph.auth.http` request to `$ACTIONS_ID_TOKEN_REQUEST_URL` with the bearer \
             `$ACTIONS_ID_TOKEN_REQUEST_TOKEN`, yielding `${id_token}`. Applies only \
             inside GitHub Actions; the job needs `permissions: { id-token: write }`. \
             It reads the job's environment, so its material is never written to disk. \
             `heph.auth.oidc(\"github_actions\", …)` is this function.",
            actions_id_token,
        ),
        def(
            "present",
            vec![Param::optional("hosts", strs_ty(), s("github.com"))],
            presentation_ty(),
            "Present a GitHub token as `GH_TOKEN` and a git credential helper for \
             `hosts`, so `gh`, `git` and `go mod download` over HTTPS authenticate. \
             The same presentation as `heph.auth.github`.",
            present,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(named: &[(&str, Value)]) -> FnArgs {
        FnArgs {
            positional: vec![],
            named: named
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        }
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn actions_id_token_expands_to_the_documented_http_source() {
        let got = actions_id_token(&args(&[("audience", s("sts.amazonaws.com"))])).expect("call");
        let want = map(&[
            ("kind", s("http")),
            (
                "url",
                s("$ACTIONS_ID_TOKEN_REQUEST_URL&audience=sts.amazonaws.com"),
            ),
            (
                "headers",
                map(&[("Authorization", s("Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN"))]),
            ),
            ("fields", map(&[("id_token", s("value"))])),
            ("yields", s("id_token")),
            ("when", s("env:GITHUB_ACTIONS")),
            ("hint", s(ID_TOKEN_HINT)),
        ]);
        assert_eq!(got, want);
    }

    #[test]
    fn the_audience_is_percent_encoded_as_the_old_minting_did() {
        // Unreserved bytes stay; everything else, `$` included, is %XX.
        assert_eq!(
            id_token_url(Some("api://a b/$x~._-")),
            "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=api%3A%2F%2Fa%20b%2F%24x~._-"
        );
        assert_eq!(id_token_url(None), "$ACTIONS_ID_TOKEN_REQUEST_URL");
    }

    #[test]
    fn a_given_when_and_hint_are_kept() {
        let got = actions_id_token(&args(&[("when", s("ci")), ("hint", s("h"))])).expect("call");
        let Value::Map(m) = got else { panic!("map") };
        assert_eq!(m.get("when"), Some(&s("ci")));
        assert_eq!(m.get("hint"), Some(&s("h")));
    }

    #[test]
    fn job_token_is_a_bearer_over_github_token_inside_actions() {
        let got = job_token(&args(&[])).expect("call");
        assert_eq!(
            got,
            map(&[
                ("kind", s("env")),
                ("names", Value::List(vec![s("GITHUB_TOKEN")])),
                ("yields", s("bearer")),
                ("when", s("env:GITHUB_ACTIONS")),
            ])
        );
    }

    #[test]
    fn cli_token_runs_gh_auth_token_from_the_tool() {
        let got = cli_token(&args(&[("tool", s("//tools:gh"))])).expect("call");
        assert_eq!(
            got,
            map(&[
                ("kind", s("exec")),
                ("run", Value::List(vec![s("gh"), s("auth"), s("token")])),
                ("tools", Value::List(vec![s("//tools:gh")])),
                (
                    "login",
                    Value::List(vec![Value::List(vec![s("gh"), s("auth"), s("login")])])
                ),
                ("yields", s("bearer")),
            ])
        );
        let ghe = cli_token(&args(&[
            ("tool", s("//tools:gh")),
            ("bin", s("gh2")),
            ("hostname", s("ghe.example")),
        ]))
        .expect("call");
        let Value::Map(m) = ghe else { panic!("map") };
        assert_eq!(
            m.get("run"),
            Some(&Value::List(vec![
                s("gh2"),
                s("auth"),
                s("token"),
                s("--hostname"),
                s("ghe.example")
            ]))
        );
        assert!(cli_token(&args(&[])).is_err(), "tool is required");
    }

    #[test]
    fn present_is_gh_token_plus_the_git_helper() {
        let got = present(&args(&[])).expect("call");
        assert_eq!(
            got,
            map(&[
                ("env", map(&[("GH_TOKEN", s("${token}"))])),
                (
                    "helper",
                    map(&[
                        ("dialect", s("git")),
                        ("hosts", Value::List(vec![s("github.com")]))
                    ])
                ),
            ])
        );
    }

    #[test]
    fn every_return_matches_its_declared_type() {
        let cases: [(&str, FnArgs); 4] = [
            ("cli_token", args(&[("tool", s("//t:gh"))])),
            ("job_token", args(&[])),
            ("actions_id_token", args(&[("audience", s("a"))])),
            ("present", args(&[])),
        ];
        let defs = functions();
        for (name, a) in cases {
            let d = defs.iter().find(|d| d.name == name).expect("defined");
            let v = futures_lite_block_on(d.func.call(
                &FnCallContext {
                    pkg: "p",
                    root: std::path::Path::new("/ws"),
                },
                a,
            ))
            .expect("call")
            .into_value_only()
            .expect("value");
            assert!(d.signature.returns.matches(&v), "{name}: {v:?}");
            assert!(!d.doc.is_empty(), "{name} has no doc");
        }
    }

    fn futures_lite_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(f)
    }

    /// The `$NAME`s stay templates: the request is expanded by the auth
    /// plugin at acquire, never by the function at evaluation.
    #[test]
    fn the_job_environment_is_named_never_read() {
        let Value::Map(m) = actions_id_token(&args(&[])).expect("call") else {
            panic!("map")
        };
        assert_eq!(m.get("url"), Some(&s("$ACTIONS_ID_TOKEN_REQUEST_URL")));
    }
}
