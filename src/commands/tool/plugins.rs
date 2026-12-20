use crate::tui::session::SessionSlot;
use anyhow::Context;
use std::io::Write;
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::engine::PluginInfo;
use crate::tui::LogSink;

#[derive(clap::Args, Clone)]
pub struct Args {
    #[command(flatten)]
    pub out: output::JsonArgs<PluginRow<'static>>,
}

/// One registered plugin in `heph tool plugins --json`.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct PluginRow<'a> {
    /// The plugin's name.
    name: &'a str,
    /// Where it came from: `builtin plugin "fs"`, or a cdylib's path and manifest.
    source: &'a str,
    /// The full name of its provider; `null` when it has none.
    provider: Option<&'a str>,
    /// The full name of each driver it contributed.
    drivers: &'a [String],
    /// Each function it contributed, as called from a BUILD file: `heph.<plugin>.<fn>`.
    functions: &'a [String],
    /// The full name of each runner it contributed.
    runners: &'a [String],
    /// How many hooks it registered.
    hooks: usize,
    /// Each remote cache backend it contributed, with the URI schemes it
    /// serves: a cache whose URI has one of them needs this plugin.
    cache_backends: Vec<CacheBackendRow<'a>>,
    /// The full name of each credential presenter it contributed.
    presenters: &'a [String],
    /// The full name of each credential source it contributed.
    sources: &'a [String],
}

/// One remote cache backend in [`PluginRow::cache_backends`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct CacheBackendRow<'a> {
    /// The backend's full name.
    name: &'a str,
    /// The URI schemes it serves, without `://` (`objstore`, `mem`).
    schemes: &'a [String],
    /// The `https://` hosts it claims: a cache on one is refused when the
    /// engine starts, naming the URI on one of its schemes.
    https_hosts: Vec<HttpsHostRow<'a>>,
}

/// One `https://` host suffix in [`CacheBackendRow::https_hosts`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct HttpsHostRow<'a> {
    /// The host suffix, matched on a label boundary (`example.com`).
    suffix: &'a str,
    /// The patterns of the hosts under the suffix it claims, over the whole
    /// host: `*` is a run within one label, `**` any run, `{name}` a
    /// non-empty one. Any other host under the suffix is a plain HTTP cache.
    hosts: &'a [String],
}

impl<'a> From<&'a PluginInfo> for PluginRow<'a> {
    fn from(p: &'a PluginInfo) -> Self {
        Self {
            name: &p.name,
            source: &p.source,
            provider: p.provider.as_deref(),
            drivers: &p.drivers,
            functions: &p.functions,
            runners: &p.runners,
            hooks: p.hooks,
            cache_backends: p
                .cache_backends
                .iter()
                .map(|b| CacheBackendRow {
                    name: &b.name,
                    schemes: &b.schemes,
                    https_hosts: b
                        .https_hosts
                        .iter()
                        .map(|h| HttpsHostRow {
                            suffix: &h.suffix,
                            hosts: &h.hosts,
                        })
                        .collect(),
                })
                .collect(),
            presenters: &p.presenters,
            sources: &p.sources,
        }
    }
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    _sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    // Lists plugins and uses no cache: it must work while a cache's backend
    // plugin is missing, which is when it is most wanted (D23).
    let (engine, _shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    let plugins = engine.plugins();
    if args.out.enabled() {
        return args.out.list_iter(
            plugins.iter().map(|p| PluginRow::from(*p)),
            &output::never_cancelled,
        );
    }
    let mut out = std::io::stdout().lock();
    for line in render_text(&plugins) {
        writeln!(out, "{line}").context("writing the plugin list")?;
    }
    Ok(())
}

/// The kind column's width: the longest kind, `presenter`.
const KIND_WIDTH: usize = 9;

/// One header line per plugin (its name and where it came from), then one
/// indented line per component, under the full name it is reachable by; a
/// cache backend's line ends with the schemes it serves, and is followed by
/// one line per `https://` host suffix it claims.
fn render_text(plugins: &[&PluginInfo]) -> Vec<String> {
    let mut lines = Vec::new();
    for p in plugins {
        lines.push(format!("{}  ({})", p.name, p.source));
        let components = p
            .provider
            .iter()
            .map(|n| ("provider", n))
            .chain(p.drivers.iter().map(|n| ("driver", n)))
            .chain(p.functions.iter().map(|n| ("function", n)))
            .chain(p.runners.iter().map(|n| ("runner", n)));
        for (kind, name) in components {
            lines.push(format!("  {kind:<KIND_WIDTH$}  {name}"));
        }
        for b in &p.cache_backends {
            let schemes: Vec<String> = b.schemes.iter().map(|s| format!("{s}://")).collect();
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {}  ({})",
                "backend",
                b.name,
                schemes.join(", ")
            ));
            for h in &b.https_hosts {
                lines.push(format!(
                    "  {:<KIND_WIDTH$}    https  {}  (under {})",
                    "",
                    h.hosts.join(", "),
                    h.suffix
                ));
            }
        }
        let credentials = p
            .presenters
            .iter()
            .map(|n| ("presenter", n))
            .chain(p.sources.iter().map(|n| ("source", n)));
        for (kind, name) in credentials {
            lines.push(format!("  {kind:<KIND_WIDTH$}  {name}"));
        }
        if p.hooks > 0 {
            lines.push(format!("  {:<KIND_WIDTH$}  {}", "hooks", p.hooks));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> PluginInfo {
        PluginInfo {
            name: "auth".to_string(),
            source: "builtin plugin \"auth\"".to_string(),
            provider: None,
            drivers: vec!["auth.credential".to_string()],
            functions: vec!["heph.auth.oidc".to_string()],
            runners: vec![],
            hooks: 0,
            cache_backends: vec![],
            presenters: vec!["auth.netrc".to_string(), "auth.template".to_string()],
            sources: vec!["auth.env".to_string()],
            hosts: vec![],
        }
    }

    fn go() -> PluginInfo {
        PluginInfo {
            name: "go".to_string(),
            source: "cdylib plugin /p/libgo.so (manifest /p/heph-go.json)".to_string(),
            provider: Some("go".to_string()),
            drivers: vec!["go".to_string(), "go.test".to_string()],
            functions: vec![],
            runners: vec![],
            hooks: 1,
            cache_backends: vec![],
            presenters: vec![],
            sources: vec![],
            hosts: vec![],
        }
    }

    fn cloud() -> PluginInfo {
        PluginInfo {
            name: "cloud".to_string(),
            source: "cdylib plugin /p/libcloud.so (manifest /p/heph-cloud.json)".to_string(),
            provider: None,
            drivers: vec![],
            functions: vec![],
            runners: vec![],
            hooks: 0,
            cache_backends: vec![crate::engine::CacheBackendInfo {
                name: "cloud.store".to_string(),
                schemes: vec!["objstore".to_string(), "objs".to_string()],
                https_hosts: vec![
                    crate::engine::HttpsHostInfo {
                        suffix: "store.example".to_string(),
                        hosts: vec![
                            "{bucket}.api.**".to_string(),
                            "api-*.store.example".to_string(),
                        ],
                    },
                    crate::engine::HttpsHostInfo {
                        suffix: "compat.example".to_string(),
                        hosts: vec!["**".to_string()],
                    },
                ],
            }],
            presenters: vec!["cloud.config".to_string()],
            sources: vec!["cloud.account".to_string()],
            hosts: vec![],
        }
    }

    #[test]
    fn components_are_listed_by_full_name_under_their_plugin() {
        assert_eq!(
            render_text(&[&auth(), &cloud(), &go()]),
            vec![
                "auth  (builtin plugin \"auth\")",
                "  driver     auth.credential",
                "  function   heph.auth.oidc",
                "  presenter  auth.netrc",
                "  presenter  auth.template",
                "  source     auth.env",
                "cloud  (cdylib plugin /p/libcloud.so (manifest /p/heph-cloud.json))",
                "  backend    cloud.store  (objstore://, objs://)",
                "               https  {bucket}.api.**, api-*.store.example  (under store.example)",
                "               https  **  (under compat.example)",
                "  presenter  cloud.config",
                "  source     cloud.account",
                "go  (cdylib plugin /p/libgo.so (manifest /p/heph-go.json))",
                "  provider   go",
                "  driver     go",
                "  driver     go.test",
                "  hooks      1",
            ]
        );
    }

    /// The default set is the keys `PluginInfo` serializes, with the same
    /// values: what it serialized before the command opted in (compatibility
    /// condition C3), plus `cache_backends`, `presenters` and `sources`,
    /// added since.
    #[test]
    fn json_rows_keep_the_plugin_info_shape() {
        let (auth, cloud, go) = (auth(), cloud(), go());
        let mut out = Vec::new();
        output::JsonArgs::<PluginRow<'static>>::try_parse_from(["--json"])
            .expect("--json parses")
            .printer_to(&mut out, output::Style::Compact)
            .list_iter(
                [&auth, &cloud, &go].into_iter().map(PluginRow::from),
                &output::never_cancelled,
            )
            .expect("print");
        let doc: serde_json::Value = serde_json::from_slice(&out).expect("one JSON document");
        let before = serde_json::to_value([&auth, &cloud, &go]).expect("PluginInfo serializes");
        assert_eq!(doc, before);
        assert_eq!(
            doc[1]["cache_backends"],
            serde_json::json!([{
                "name": "cloud.store",
                "schemes": ["objstore", "objs"],
                "https_hosts": [
                    {"suffix": "store.example", "hosts": ["{bucket}.api.**", "api-*.store.example"]},
                    {"suffix": "compat.example", "hosts": ["**"]},
                ],
            }])
        );
        // Asserted on their own, not only through `before`: a field
        // `PluginInfo` stopped serializing would vanish from both sides.
        assert_eq!(
            (&doc[0]["presenters"], &doc[0]["sources"]),
            (
                &serde_json::json!(["auth.netrc", "auth.template"]),
                &serde_json::json!(["auth.env"])
            ),
            "each credential presenter and source, by full name"
        );
        assert_eq!(
            (&doc[2]["presenters"], &doc[2]["sources"]),
            (&serde_json::json!([]), &serde_json::json!([])),
            "a plugin with none has empty lists"
        );
    }

    #[test]
    fn record_keys_subset_of_fields() -> anyhow::Result<()> {
        output::check_keys(&PluginRow::from(&cloud()))
    }
}
