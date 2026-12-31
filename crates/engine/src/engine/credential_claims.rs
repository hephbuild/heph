//! The claim rules: what one consumer's credentials, and one credential's
//! sources, may not present together. They are checked on the declarations
//! before anything is acquired.
//!
//! The host does not know what a claim means to its presenter. Each presenter
//! call of a presentation is asked once, at parse, what it claims
//! ([`CredentialPresenter::check`](hplugin::credential::CredentialPresenter::check)).
//! The rules compare claim keys and read the presenter's declaration
//! ([`uniform_claims`](PresenterDecl::uniform_claims),
//! [`env_claim`](PresenterDecl::env_claim)). The presenter itself words the
//! part of a message that is specific to it.
//!
//! Every presentation a credential could use takes part: each source's
//! override and the credential's own. Which one wins is not known until
//! acquisition, and a clash that only a laptop's source causes must fail in CI
//! too.

use crate::engine::credential_presenter::PresenterRegistry;
use anyhow::Context as _;
use hbuiltins::plugincredential::Presentation;
use hplugin::credential::{CheckRequest, Claim, PresenterDecl};
use std::collections::{BTreeMap, BTreeSet};

/// What one presentation presents, as the claim rules see it.
#[derive(Debug, Clone, Default)]
pub(crate) struct PresentationClaims {
    /// Each presenter it calls, by component, with what its check claimed.
    calls: BTreeMap<String, Vec<Claim>>,
    /// The environment names its own `env` sets.
    env: BTreeSet<String>,
}

impl PresentationClaims {
    /// Ask every presenter call of `present` what it claims. This is the guarded
    /// `check`, which also refuses a config the presenter cannot present.
    pub(crate) async fn of(
        presenters: &PresenterRegistry,
        credential: &str,
        present: &Presentation,
    ) -> anyhow::Result<Self> {
        let raw = |m: &BTreeMap<String, hplugin::driver::Deferred<String>>| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.raw().to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        let (env, files) = (raw(&present.env), raw(&present.files));
        let mut calls = BTreeMap::new();
        for call in present.calls()? {
            let claims = presenters
                .get(call.component)?
                .check(&CheckRequest {
                    credential: credential.to_string(),
                    config: call.config,
                    env: env.clone(),
                    files: files.clone(),
                })
                .await
                .with_context(|| format!("credential {credential}"))?;
            calls.insert(call.component.to_string(), claims);
        }
        Ok(Self {
            calls,
            env: env.into_keys().collect(),
        })
    }

    /// The variable of `decl`'s [`env_claim`](PresenterDecl::env_claim) this
    /// presentation's `env` sets, if any.
    fn env_claim_var<'a>(&'a self, decl: &PresenterDecl) -> Option<&'a str> {
        let ec = decl.env_claim.as_ref()?;
        self.env
            .iter()
            .map(String::as_str)
            .find(|n| ec.names.iter().any(|c| c == n))
    }

    /// What this presentation claims of `component`, or `None` when it does
    /// not present through it. A presentation that does not call the presenter
    /// but sets one of its [`env_claim`](PresenterDecl::env_claim) names also
    /// presents through it, and makes the declared claim.
    fn claims_of<'a>(
        &'a self,
        component: &str,
        decl: &'a PresenterDecl,
    ) -> Option<BTreeMap<&'a str, &'a Claim>> {
        if let Some(claims) = self.calls.get(component) {
            return Some(claims.iter().map(|c| (c.key.as_str(), c)).collect());
        }
        self.env_claim_var(decl)?;
        let ec = decl.env_claim.as_ref()?;
        Some(ec.claim.iter().map(|c| (c.key.as_str(), c)).collect())
    }
}

/// Every source of one credential must make the same claims of each presenter
/// declaring [`uniform_claims`](PresenterDecl::uniform_claims). If one source
/// claimed one key and another a different one (or none), the identity that a
/// target reaches would depend on which source won.
/// `sources` is each source's label with the presentation it uses, in chain
/// order.
pub(crate) fn check_uniform(
    presenters: &PresenterRegistry,
    sources: &[(String, &PresentationClaims)],
) -> anyhow::Result<()> {
    for component in presenters.components() {
        let decl = presenters.get(component)?.declaration();
        if !decl.uniform_claims {
            continue;
        }
        let keyed = |p: &PresentationClaims| -> BTreeMap<String, String> {
            p.claims_of(component, decl)
                .unwrap_or_default()
                .into_iter()
                .map(|(k, c)| (k.to_string(), c.label.clone()))
                .collect()
        };
        let Some(((first_label, first), rest)) = sources.split_first() else {
            continue;
        };
        let theirs = keyed(first);
        for (i, (label, p)) in rest.iter().enumerate() {
            let ours = keyed(p);
            if ours.keys().ne(theirs.keys()) {
                anyhow::bail!(
                    "sources[0] {first_label} claims {} of `{component}` and sources[{}] {label} \
                     claims {}. Every source of one credential makes the same claims of \
                     `{component}`, or a target reaches a different identity depending on which \
                     source won",
                    describe(&theirs),
                    i.saturating_add(1),
                    describe(&ours),
                );
            }
        }
    }
    Ok(())
}

/// Claims by label, for a message: `` `a`, `b` `` or "nothing".
fn describe(claims: &BTreeMap<String, String>) -> String {
    if claims.is_empty() {
        return "nothing".to_string();
    }
    claims
        .values()
        .map(|l| format!("`{l}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The claim rules across one consumer's credentials. `creds` is each
/// credential's address with every presentation it could use.
///
/// - One claim key of one presenter in two credentials is refused, with the
///   presenter's [`clash`](Claim::clash) sentence.
/// - A variable of a presenter's [`env_claim`](PresenterDecl::env_claim)
///   is refused beside a call through that presenter in the same
///   presentation, and beside another credential presenting through it,
///   with the presenter's [`why`](hplugin::credential::EnvClaim::why).
pub(crate) fn check_consumer(
    presenters: &PresenterRegistry,
    consumer: &str,
    creds: &[(String, Vec<PresentationClaims>)],
) -> anyhow::Result<()> {
    let components = presenters.components();
    for &component in &components {
        let decl = presenters.get(component)?.declaration();
        let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
        for (addr, presentations) in creds {
            let claimed: BTreeMap<&str, &Claim> = presentations
                .iter()
                .filter_map(|p| p.claims_of(component, decl))
                .flatten()
                .collect();
            for (key, claim) in claimed {
                if let Some(other) = seen.insert(key, addr)
                    && other != addr.as_str()
                {
                    anyhow::bail!(
                        "{consumer} declares both {other} and {addr}, and {}",
                        claim.clash
                    );
                }
            }
        }
    }
    for &component in &components {
        let decl = presenters.get(component)?.declaration();
        let Some(ec) = &decl.env_claim else {
            continue;
        };
        for (a, own) in creds {
            for p in own {
                let Some(var) = p.env_claim_var(decl) else {
                    continue;
                };
                if p.calls.contains_key(component) {
                    anyhow::bail!(
                        "{a} presents `{var}` in `env` beside `{component}` in one \
                         presentation: {}",
                        ec.why
                    );
                }
                let beside = creds.iter().find(|(b, theirs)| {
                    b != a
                        && theirs
                            .iter()
                            .any(|t| t.claims_of(component, decl).is_some())
                });
                if let Some((b, _)) = beside {
                    anyhow::bail!(
                        "{consumer} declares both {a} and {b}, and {a} presents `{var}` itself \
                         beside {b}'s presentation through `{component}`: {}",
                        ec.why
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::credential::{CredentialPresenter, EnvClaim, PresentRequest, Rendered};
    use std::sync::Arc;

    /// A presenter that claims, for each call, the `claims` of its config. The
    /// claims have no meaning beyond their keys.
    #[derive(Debug)]
    struct Claims {
        name: &'static str,
        uniform: bool,
        env_claim: Option<EnvClaim>,
    }

    #[async_trait::async_trait]
    impl CredentialPresenter for Claims {
        fn name(&self) -> &str {
            self.name
        }
        fn declaration(&self) -> PresenterDecl {
            PresenterDecl {
                uniform_claims: self.uniform,
                env_claim: self.env_claim.clone(),
                ..PresenterDecl::default()
            }
        }
        async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
            Ok(Rendered::default())
        }
        async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
            let keys = req.config["claims"].as_array().cloned().unwrap_or_default();
            Ok(keys.iter().filter_map(|k| k.as_str()).map(claim).collect())
        }
    }

    fn claim(key: &str) -> Claim {
        Claim {
            key: key.to_string(),
            label: key.to_string(),
            clash: format!("both claim `{key}`"),
        }
    }

    /// `fx.plain`: claims, nothing else. `fx.uniform`: the same claims of
    /// every source. `fx.env`: `FX_ID` in `env` is `default`.
    fn registry() -> PresenterRegistry {
        let p = |name, uniform, env_claim| -> Arc<dyn CredentialPresenter> {
            Arc::new(Claims {
                name,
                uniform,
                env_claim,
            })
        };
        PresenterRegistry::with_plugins([(
            "fx",
            vec![
                p("plain", false, None),
                p("uniform", true, None),
                p(
                    "env",
                    true,
                    Some(EnvClaim {
                        names: vec!["FX_ID".to_string(), "FX_KEY".to_string()],
                        claim: Some(claim("default")),
                        why: "a tool reads it before any claim".to_string(),
                    }),
                ),
            ],
        )])
        .expect("register the fixture presenters")
    }

    /// A presentation calling `calls` (component, claims) and setting `env`.
    fn pres(calls: &[(&str, &[&str])], env: &[&str]) -> PresentationClaims {
        PresentationClaims {
            calls: calls
                .iter()
                .map(|(c, ks)| ((*c).to_string(), ks.iter().map(|k| claim(k)).collect()))
                .collect(),
            env: env.iter().map(|e| (*e).to_string()).collect(),
        }
    }

    fn consumer(creds: &[(&str, Vec<PresentationClaims>)]) -> anyhow::Result<()> {
        let creds: Vec<(String, Vec<PresentationClaims>)> = creds
            .iter()
            .map(|(a, ps)| ((*a).to_string(), ps.clone()))
            .collect();
        check_consumer(&registry(), "//svc:deploy", &creds)
    }

    /// Two credentials may claim different keys of one presenter, or one key
    /// of two presenters. They may not claim one key of one presenter,
    /// whichever of their presentations claims it.
    #[test]
    fn one_key_of_one_presenter_in_two_credentials_is_refused() {
        consumer(&[
            ("//auth:a", vec![pres(&[("fx.plain", &["x"])], &[])]),
            ("//auth:b", vec![pres(&[("fx.plain", &["y"])], &[])]),
            ("//auth:c", vec![pres(&[("fx.uniform", &["x"])], &[])]),
        ])
        .expect("distinct keys, or another presenter's");

        let err = consumer(&[
            (
                "//auth:a",
                vec![pres(&[("fx.plain", &["x"])], &[]), pres(&[], &[])],
            ),
            ("//auth:b", vec![pres(&[("fx.plain", &["z"])], &[])]),
            (
                "//auth:c",
                vec![pres(&[], &[]), pres(&[("fx.plain", &["x"])], &[])],
            ),
        ])
        .expect_err("one key, two credentials");
        assert_eq!(
            err.to_string(),
            "//svc:deploy declares both //auth:a and //auth:c, and both claim `x`"
        );

        // One credential may claim a key through two presentations: that of
        // its CI source and that of its laptop source.
        consumer(&[(
            "//auth:a",
            vec![
                pres(&[("fx.plain", &["x"])], &[]),
                pres(&[("fx.plain", &["x"])], &[]),
            ],
        )])
        .expect("one credential");
    }

    /// An `env_claim` variable claims the declared key when the presentation
    /// does not call the presenter, and may not sit beside another
    /// credential presenting through it, nor beside a call in its own
    /// presentation.
    #[test]
    fn an_env_claim_variable_presents_through_its_presenter() {
        let err = consumer(&[
            ("//auth:keys", vec![pres(&[], &["FX_KEY"])]),
            ("//auth:cb", vec![pres(&[("fx.env", &["default"])], &[])]),
        ])
        .expect_err("two defaults");
        assert!(err.to_string().contains("both claim `default`"), "{err}");

        for creds in [
            [
                ("//auth:web", vec![pres(&[], &["FX_ID"])]),
                (
                    "//auth:registry",
                    vec![pres(&[("fx.env", &["registry"])], &[])],
                ),
            ],
            [
                (
                    "//auth:registry",
                    vec![pres(&[("fx.env", &["registry"])], &[])],
                ),
                ("//auth:web", vec![pres(&[], &["FX_ID"])]),
            ],
        ] {
            let err = consumer(&creds).expect_err("an env identity beside a named claim");
            assert_eq!(
                err.to_string(),
                "//svc:deploy declares both //auth:web and //auth:registry, and //auth:web presents \
                 `FX_ID` itself beside //auth:registry's presentation through `fx.env`: a tool reads \
                 it before any claim"
            );
        }

        let err = consumer(&[(
            "//auth:a",
            vec![pres(&[("fx.env", &["registry"])], &["FX_ID"])],
        )])
        .expect_err("beside its own call");
        assert!(
            err.to_string()
                .starts_with("//auth:a presents `FX_ID` in `env` beside `fx.env`"),
            "{err}"
        );

        // Beside a credential that does not present through it, no error.
        consumer(&[
            ("//auth:web", vec![pres(&[], &["FX_ID"])]),
            (
                "//auth:forge",
                vec![pres(&[("fx.plain", &["x"])], &["CI_TOKEN"])],
            ),
        ])
        .expect("not presented through `fx.env`");
    }

    /// Every source of one credential claims the same keys of a presenter
    /// declaring `uniform_claims`; a presenter that does not is unchecked.
    #[test]
    fn a_uniform_presenter_is_claimed_alike_by_every_source() {
        let check = |sources: &[PresentationClaims]| {
            let labels: Vec<(String, &PresentationClaims)> = sources
                .iter()
                .enumerate()
                .map(|(i, p)| (format!("s{i}"), p))
                .collect();
            check_uniform(&registry(), &labels)
        };
        check(&[
            pres(&[("fx.uniform", &["a", "b"])], &[]),
            pres(&[("fx.uniform", &["b", "a"])], &[]),
            pres(&[("fx.uniform", &["a", "b"])], &[]),
        ])
        .expect("the same claims");
        check(&[
            pres(&[("fx.plain", &["a"])], &[]),
            pres(&[("fx.plain", &["b"])], &[]),
        ])
        .expect("not uniform");
        check(&[
            pres(&[("fx.env", &["default"])], &[]),
            pres(&[], &["FX_ID"]),
        ])
        .expect("an env identity is `default`");

        let err = check(&[
            pres(&[("fx.uniform", &["a"])], &[]),
            pres(&[("fx.uniform", &["a"])], &[]),
            pres(&[], &[]),
        ])
        .expect_err("a source claiming nothing");
        assert_eq!(
            err.to_string(),
            "sources[0] s0 claims `a` of `fx.uniform` and sources[2] s2 claims nothing. Every \
             source of one credential makes the same claims of `fx.uniform`, or a target \
             reaches a different identity depending on which source won"
        );
    }
}
