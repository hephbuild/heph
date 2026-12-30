//! The body of a cdylib's `heph_plugin_create`: build the components, and
//! report a failure instead of hiding or aborting on it.
//!
//! The create entry returns bare `PluginComponents`, with no error slot, and
//! a panic across it is a non-unwinding abort. Since ABI 0.22.0 a failed
//! create reports itself in `PluginComponents.meta` (`pb::CreateMeta`), and
//! the host fails the plugin's load with it, exit 1.

use hplugin_stabby::abi::PluginComponents;
use hplugin_stabby::seam::encode_svec;
use plugin_abi::convert_stabby::{self, CreateConfig};

/// Decode `cfg` (recording the host's capabilities, as
/// [`create_config_from_bytes`](crate::stabby::create_config_from_bytes)
/// does) and run `build` on it. An error from either, or a panic in `build`,
/// becomes a bundle that exports nothing and carries the failure in `meta`.
///
/// The body every `heph_plugin_create` should be:
///
/// ```ignore
/// #[stabby::export]
/// pub extern "C" fn heph_plugin_create(
///     cfg: stabby::vec::Vec<u8>,
///     _functions: DynFunctionRegistry,
/// ) -> PluginComponents {
///     plugin_sdk::stabby::create_entry(&cfg, build)
/// }
/// ```
///
/// Never return an empty bundle for a failed create: the workspace would then
/// fail far from the cause, on "unknown driver". A caught panic's text is the
/// error ("panicked during create: …"), and std's panic hook does not print
/// it raw on stderr as well.
pub fn create_entry(
    cfg: &[u8],
    build: impl FnOnce(CreateConfig) -> anyhow::Result<PluginComponents>,
) -> PluginComponents {
    let built = crate::capabilities::create_config_from_bytes(cfg).and_then(|cfg| {
        crate::seam_panic::catch(|| build(cfg))
            .unwrap_or_else(|panic| Err(anyhow::anyhow!("panicked during create: {panic}")))
    });
    match built {
        Ok(components) => components,
        Err(e) => failed(&e),
    }
}

/// A bundle that exports nothing and reports `err` in `meta`.
fn failed(err: &anyhow::Error) -> PluginComponents {
    PluginComponents {
        meta: encode_svec(&convert_stabby::create_error_meta(err)),
        ..PluginComponents::empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_abi::convert_stabby::create_error_from_meta;

    fn cfg() -> Vec<u8> {
        buffa::Message::encode_to_vec(&convert_stabby::create_config_to_pb(&CreateConfig::new(
            "/ws",
            "/ws/.heph",
            "p",
            Default::default(),
        )))
    }

    /// [`create_entry`], under the lock of the host capabilities it records,
    /// so it never races `capabilities`' test of that global.
    fn create_entry(
        cfg: &[u8],
        build: impl FnOnce(CreateConfig) -> anyhow::Result<PluginComponents>,
    ) -> PluginComponents {
        let _global = crate::capabilities::host_capabilities_test_lock();
        super::create_entry(cfg, build)
    }

    /// What the host makes of the bundle's `meta`.
    fn host_error(c: &PluginComponents) -> Option<String> {
        create_error_from_meta(&c.meta, "p")
            .expect("meta decodes")
            .map(|e| format!("{e:#}"))
    }

    #[test]
    fn a_create_that_succeeds_reports_nothing() {
        let c = create_entry(&cfg(), |_| Ok(PluginComponents::empty()));
        assert!(c.meta.is_empty());
        assert_eq!(host_error(&c), None);
    }

    #[test]
    fn a_create_error_reaches_the_host_whole() {
        let c = create_entry(&cfg(), |_| {
            Err(anyhow::anyhow!("walk_db: invalid type").context("decoding options"))
        });
        assert_eq!(
            host_error(&c).as_deref(),
            Some("decoding options: walk_db: invalid type")
        );
    }

    /// A create error carrying a [`Diagnostic`] arrives typed: every field
    /// the plugin set, at [`Stage::Config`] and blamed on the name the host
    /// loaded it under, whatever stage and plugin the plugin wrote.
    ///
    /// [`Diagnostic`]: hplugin::diagnostic::Diagnostic
    /// [`Stage::Config`]: hplugin::diagnostic::Stage::Config
    #[test]
    fn a_create_errors_diagnostic_reaches_the_host_typed() {
        use hplugin::diagnostic::{Diagnostic, Hint, HintKind, SourceLoc, Stage, find_diagnostic};
        let loc = || SourceLoc::checked(".hephconfig".into(), 7, 3).expect("relative");
        let c = create_entry(&cfg(), |_| {
            let mut d = Diagnostic::new(Stage::Run, "option `walk_db` takes a bool")
                .with_location(loc())
                .with_snippet("  7 |   walk_db: 3")
                .with_hint(Hint::new(HintKind::DidYouMean, "true"))
                .with_hint(Hint::new(HintKind::SeeLog, "see the plugin docs"))
                .with_plugin("impostor");
            d.truncated = true;
            Err(anyhow::Error::new(d).context("decoding options"))
        });
        let err = create_error_from_meta(&c.meta, "p")
            .expect("meta decodes")
            .expect("an error");
        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("no diagnostic: {err:#}"));
        assert_eq!(d.stage, Stage::Config);
        assert_eq!(d.plugin.as_deref(), Some("p"));
        assert_eq!(d.message, "option `walk_db` takes a bool");
        assert_eq!(d.location, Some(loc()));
        assert_eq!(d.snippet.as_deref(), Some("  7 |   walk_db: 3"));
        assert_eq!(
            d.hints,
            vec![
                Hint::new(HintKind::DidYouMean, "true"),
                Hint::new(HintKind::SeeLog, "see the plugin docs"),
            ]
        );
        assert!(d.truncated);
        let text = hcore::hmemoizer::chain_message(&err);
        assert!(text.contains("decoding options"), "{text}");
        assert_eq!(text.matches("takes a bool").count(), 1, "{text}");
    }

    #[test]
    fn a_create_panic_is_caught_and_reported() {
        let c = create_entry(&cfg(), |_| panic!("boom"));
        assert_eq!(
            host_error(&c).as_deref(),
            Some("panicked during create: boom")
        );
    }

    #[test]
    fn an_undecodable_config_is_reported() {
        let c = create_entry(b"\xff\xff", |_| Ok(PluginComponents::empty()));
        let e = host_error(&c).expect("an error");
        assert!(e.contains("decoding CreateConfig"), "{e}");
    }

    /// The host caps and escapes what the plugin wrote.
    #[test]
    fn the_host_bounds_the_plugins_text() {
        let long = format!("\x1b[31m{}", "x".repeat(10_000));
        let c = create_entry(&cfg(), |_| Err(anyhow::anyhow!(long)));
        let e = host_error(&c).expect("an error");
        assert!(e.len() <= hcore::diagnostic::MESSAGE_CAP, "{}", e.len());
        assert!(!e.contains('\x1b'), "{e}");
        assert!(e.ends_with('…'), "{e}");
    }
}
