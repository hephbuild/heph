//! The error that a plugin gets when heph fails a call that the plugin made. It says that the failure
//! is heph's, in the same words for every call.

/// The hint on the error of a host callback. It tells the user that the plugin's
/// error comes from the host.
pub(crate) const CALLBACK_HINT: &str =
    "the failure is in heph, not in the plugin: fix the cause named above";

/// The error that the host callback `callback` returns to plugin code. `host` is
/// the host's error, and `plugin` is the plugin that made the call.
///
/// - A cancel or a cycle keeps its type, so the plugin's reply carries it as
///   such.
/// - Any other error becomes a [`Diagnostic`] that names only the plugin and the
///   callback (`plugin `go`: host callback `note_dep` failed`), with a hint that
///   the failure is heph's. The host's frames stay below it on the chain, so the
///   plugin's reply sends them as the diagnostic's causes and the failure box
///   shows them under it.
/// - A diagnostic that the host sent (a host function's, through
///   `call_registered`) becomes the plugin's diagnostic and keeps its location,
///   snippet and hints. Its message becomes one of the causes, at the place it
///   had on the chain.
///
/// The host caps and escapes all of it on decode, as for any plugin diagnostic.
///
/// [`Diagnostic`]: hplugin::diagnostic::Diagnostic
pub(crate) fn callback_error(
    callback: &str,
    plugin: Option<&str>,
    host: anyhow::Error,
) -> anyhow::Error {
    use hplugin::diagnostic::{Diagnostic, Hint, HintKind, Stage, find_diagnostic};
    if plugin_abi::chain::is_cycle(&host) || hplugin::error::is_cancelled(&host) {
        return host;
    }
    let message = match plugin {
        Some(p) => format!("plugin `{p}`: host callback `{callback}` failed"),
        None => format!("host callback `{callback}` failed"),
    };
    let hint = Hint::new(HintKind::Other, CALLBACK_HINT);
    let Some(sent) = find_diagnostic(&host) else {
        // The host sets the stage on decode. `Spec` fits most callbacks,
        // which come from `get` and `list`.
        let d = Diagnostic::new(Stage::Spec, message).with_hint(hint);
        return host.context(d);
    };
    // The plugin's diagnostic keeps the location, snippet and hints of the
    // host's, so only the host's message goes into the causes. These are, in
    // order: the frames above it, its message, the frames below it.
    use plugin_abi::chain::{ChainFrames, Rebuild, Typed, TypedError, chain_frames, rebuild_chain};
    let mut d = sent.clone();
    let ChainFrames { frames, causes } = chain_frames(&host, Some(Typed::Diagnostic));
    // A host diagnostic that restates its source already says the frames
    // under it, so they are not causes of their own. The plugin's diagnostic
    // restates nothing, because the host's message is one of its causes.
    let below = if sent.restates_source {
        Vec::new()
    } else {
        causes
    };
    d.restates_source = false;
    let causes = frames
        .into_iter()
        .chain(std::iter::once(std::mem::replace(&mut d.message, message)))
        .chain(below)
        .collect();
    d.hints.push(hint);
    let chain = ChainFrames {
        frames: Vec::new(),
        causes,
    };
    rebuild_chain(Some(TypedError::Diagnostic(d)), chain, Rebuild::default())
}
