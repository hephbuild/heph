//! The type of a presentation's `helper` comes from the registered presenters.
//! Each presenter declares the settings of a helper that names it
//! (`PresenterDecl::helper_fields`). From these the engine builds the type that
//! every signature and driver schema with a `helper` reads.
//!
//! So evaluation fails when a BUILD file names a key that the presenter does
//! not take, or gives a key a value of the wrong type. The error names the key,
//! and the presenter is not asked. The presenters here belong to a test plugin,
//! as those of a third party would.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use heph::htaddr::parse_addr;
use hplugin::credential::{
    CredentialPresenter, HelperField, HelperFieldType, PresentRequest, PresenterDecl, Rendered,
};
use std::sync::Arc;

const PLUGIN: &str = "helper_type_e2e";

/// A presenter declaring `fields` as its helper settings, and nothing else.
struct Fixture {
    name: &'static str,
    fields: Vec<HelperField>,
}

#[async_trait::async_trait]
impl CredentialPresenter for Fixture {
    fn name(&self) -> &str {
        self.name
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            helper_fields: self.fields.clone(),
            ..PresenterDecl::default()
        }
    }

    async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }
}

/// A workspace whose plugin registers `helper_type_e2e.typed` (a list of
/// hosts and a closed `mode`) and `helper_type_e2e.other` (a `user`), and
/// whose `//auth:t` is one env source presented as `present`.
fn workspace(present: &str) -> anyhow::Result<htestkit::Workspace> {
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_plugin(PLUGIN, |_| {
            let typed = Fixture {
                name: "typed",
                fields: vec![
                    HelperField::new("hosts", HelperFieldType::Strings),
                    HelperField::new("mode", HelperFieldType::OneOf(vec!["a".into(), "b".into()])),
                ],
            };
            let other = Fixture {
                name: "other",
                fields: vec![HelperField::new("user", HelperFieldType::String)],
            };
            Ok(heph::engine::PluginParts::default()
                .with_presenters(vec![Arc::new(typed), Arc::new(other)]))
        })
        .build()?;
    ws.write_build_file(
        "auth",
        &format!(
            "target(name = \"t\", driver = \"auth.credential\",\n       \
             sources = [heph.auth.env(\"TOKEN\", present = {present})])\n"
        ),
    );
    Ok(ws)
}

/// `//auth:t`'s spec, or why evaluation refused it.
async fn spec(present: &str) -> anyhow::Result<Result<(), String>> {
    let ws = workspace(present)?;
    Ok(Arc::clone(&ws.engine)
        .get_spec(ws.engine.new_state(), &parse_addr("//auth:t")?)
        .await
        .map(drop)
        .map_err(|e| format!("{e:#}")))
}

/// Each helper that the declared settings of its presenter allow evaluates: the
/// shorthand, a dict with every setting, and a dict with none.
///
/// A helper that names a component of no registered plugin evaluates too, in
/// either shape. Its plugin may not be configured. Resolving the credential
/// refuses that and names the plugin (`credential_presenter`), so the type does
/// not refuse it first.
#[tokio::test]
async fn a_helper_within_its_presenters_declared_settings_evaluates() -> anyhow::Result<()> {
    for present in [
        r#"{"helper": "helper_type_e2e.typed"}"#,
        r#"{"helper": {"presenter": "helper_type_e2e.typed", "hosts": ["h"], "mode": "b"}}"#,
        r#"{"helper": {"presenter": "helper_type_e2e.other", "user": "u"}}"#,
        r#"{"helper": {"presenter": "helper_type_e2e.other"}}"#,
        r#"{"helper": "unconfigured.thing"}"#,
        r#"{"helper": {"presenter": "unconfigured.thing", "any": ["x"]}}"#,
    ] {
        if let Err(e) = spec(present).await? {
            panic!("{present} is refused: {e}");
        }
    }
    Ok(())
}

/// Evaluation fails for a key that the named presenter does not take, even if
/// another presenter takes it, and for a value of the wrong type. The error
/// names the argument and the place of the mistake in it.
#[tokio::test]
async fn a_helper_outside_its_presenters_declared_settings_is_refused_naming_the_key()
-> anyhow::Result<()> {
    let rows: &[(&str, &str)] = &[
        (
            r#"{"helper": {"presenter": "helper_type_e2e.typed", "bogus": "x"}}"#,
            "(`helper.bogus`: unknown field)",
        ),
        (
            r#"{"helper": {"presenter": "helper_type_e2e.typed", "user": "u"}}"#,
            "(`helper.user`: unknown field)",
        ),
        (
            r#"{"helper": {"presenter": "helper_type_e2e.typed", "hosts": "h"}}"#,
            "(`helper.hosts`: string)",
        ),
        (
            r#"{"helper": {"presenter": "helper_type_e2e.typed", "mode": "c"}}"#,
            "(`helper.mode`: \"c\")",
        ),
    ];
    for (present, names) in rows {
        let Err(e) = spec(present).await? else {
            panic!("{present} must be refused");
        };
        assert!(e.contains("argument `present`"), "{present}: {e}");
        assert!(e.contains(names), "{present}: expected {names} in: {e}");
    }
    Ok(())
}
