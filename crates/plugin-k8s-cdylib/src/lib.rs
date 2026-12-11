//! The k8s plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that hands back the plugin's
//! credential presenter (`k8s.kubernetes`, the client-go `ExecCredential` a
//! kubeconfig `user.exec` reads) as an ABI-stable handle. No provider, no
//! driver, no hook: the presenter is the whole plugin. The host registers it
//! exactly as a builtin's, under the same declaration and render checks.
//!
//! The presenter is pure: it reads nothing from [`CreateConfig`], spawns
//! nothing and reads no environment, so this create cannot fail on the host.

use plugin_sdk::stabby::abi::{DynFunctionRegistry, PluginComponents};
use plugin_sdk::stabby::{CreateConfig, create_entry, named_presenters};

/// Stable ABI create entry. `#[stabby::export]` emits the type-report symbols the
/// host's `get_stabbied` checks for ABI compatibility. The plugin exports no
/// functions, so the engine's function registry goes unused.
#[stabby::export]
pub extern "C" fn heph_plugin_create(
    cfg: stabby::vec::Vec<u8>,
    _functions: DynFunctionRegistry,
) -> PluginComponents {
    create_entry(&cfg, build)
}

// The log sink carries the presenter's diagnostics; the rest of the host
// entries cost nothing to a plugin that uses none of them.
plugin_sdk::export_host_entries!();

fn build(_cfg: CreateConfig) -> anyhow::Result<PluginComponents> {
    Ok(PluginComponents {
        presenters: named_presenters(hplugin_k8s::presenters()),
        ..PluginComponents::empty()
    })
}
