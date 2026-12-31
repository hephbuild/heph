//! A host: what heph asks it of a plugin, and a plugin that runs on it.

use crate::functions::{call, function};
use crate::harness::Scenario;
use crate::link::{AssetTree, Assets, Link, Load, guest};
use crate::runner::failures;
use anyhow::Context as _;
use futures::future::BoxFuture;
use hmodel::plugin_path::PluginPath;
use hplugin::function::FunctionSlot;
use plugin_runtime::host::HostedEntry;
use plugin_runtime::parts::ComponentKind;
use serde_json::{Value as Json, json};
use std::sync::Arc;

/// The guest's files.
struct Files(AssetTree);

impl Assets for Files {
    fn asset(&self, _: &str) -> BoxFuture<'static, anyhow::Result<AssetTree>> {
        let tree = self.0.clone();
        Box::pin(async { Ok(tree) })
    }
}

/// Hosts that answer `check_requires` and `start` in different ways. A guest runs on one host, and
/// other hosts refuse it when it starts.
pub async fn guests(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("guests")?;
    let says = |reply: Json| json!({"check_requires": [{"reply": reply}]});
    let panics = json!([{"panic": "the script says so"}]);
    let mut hosts = json!({
        "runs": {"functions": ["answers"]},
        "unmet": says(json!({"unmet": "requires level 2; this host has 1"})),
        "misshapen": says(json!({"misshapen": "host.requires must be a number"})),
        "panics": {"check_requires": panics},
        "panics_in_start": {"start": panics},
    });
    let of_kind = hosts.as_object_mut().context("the hosts")?;
    for (addr, steps) in failures().as_object().into_iter().flatten() {
        let name = addr.trim_start_matches("//p:").to_owned();
        of_kind.insert(name, json!({"start": steps}));
    }
    let answers = json!({"signature": {"returns": "Null"}, "call": [{"reply": {"value": "fine"}}]});
    let script = json!({"hosts": hosts, "functions": {"answers": answers}});
    let loaded = s.load(link, &script, json!({}))?;
    let requires = json!({"level": [1, "é"], "none": null});
    let dir = s.path("guest");
    std::fs::create_dir(&dir).context("the guest's directory")?;
    std::fs::write(dir.join("code"), "the code").context("the guest's code")?;
    let files = AssetTree {
        root: dir,
        files: vec![("code".to_owned(), String::new(), false)],
    };
    let entries = [HostedEntry {
        kind: ComponentKind::Functions,
        path: PluginPath::parse("src/code")?,
    }];
    for host in &loaded.hosts {
        let name = host.name();
        if let Err(why) = host.check_requires("guest", &requires) {
            // The error of a broken host begins with the path of its library, which differs between
            // machines.
            let text = why.to_string();
            let why = match text.split_once(") ") {
                Some((_, of_host)) => anyhow::anyhow!(of_host.to_owned()),
                None => why,
            };
            s.got(&format!("{name}: check_requires"), Err(why));
            continue;
        }
        let load = Load {
            name: "guest".to_owned(),
            root: s.path("root"),
            home: s.path("home"),
            options: [("n".to_owned(), json!([1, null]))].into(),
            functions: FunctionSlot::new(),
            assets: Some(Arc::new(Files(files.clone()))),
        };
        match guest(link, host, load, &requires, &entries) {
            Err(why) => s.got(&format!("{name}: open"), Err(why)),
            Ok(guest) => {
                let answer = call(&*function(&guest, "answers").func).await;
                s.got(&format!("{name}: answers"), answer);
            }
        }
    }
    s.check(loaded).await
}
