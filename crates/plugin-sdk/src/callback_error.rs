//! Whose fault it is when heph fails a call that a plugin made: the same words over every interface.

/// What a host callback's error hint says, so a plugin's error that is really
/// the host's reads as one.
pub(crate) const CALLBACK_HINT: &str =
    "the failure is in heph, not in the plugin: fix the cause named above";

/// The error a host callback named `callback` returns to plugin code, for the
/// host's error `host`, `plugin` being the plugin whose call made it.
///
/// A cancel or a cycle stays typed, so the plugin's reply carries it as
/// itself. Anything else becomes a [`Diagnostic`] that names only the plugin
/// and the callback (`plugin `go`: host callback `note_dep` failed`), with a
/// hint that the failure is heph's, over the host's chain: the host's frames
/// stay frames below it, so the plugin's reply sends them as the
/// diagnostic's causes and the failure box shows them under it. A
/// diagnostic the host sent (a host function's, through `call_registered`)
/// becomes the guest's, its location, snippet and hints kept, and only its
/// message stays among the causes, where it was on the chain. The host caps
/// and escapes it all on decode, like any plugin diagnostic.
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
        // The stage is the host's to give on decode; `Spec` is what a
        // callback during `get` / `list` mostly is.
        let d = Diagnostic::new(Stage::Spec, message).with_hint(hint);
        return host.context(d);
    };
    // The host's diagnostic becomes the guest's, its location, snippet and
    // hints kept, so its place in the causes is its message alone: they
    // are the frames above it, its message, then the frames below it.
    use plugin_abi::chain::{ChainFrames, Rebuild, Typed, TypedError, chain_frames, rebuild_chain};
    let mut d = sent.clone();
    let ChainFrames { frames, causes } = chain_frames(&host, Some(Typed::Diagnostic));
    // The guest's message restates nothing: the host's is now a cause. A
    // host diagnostic that restated its source says the frames under it
    // already, so they are not causes of their own.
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
