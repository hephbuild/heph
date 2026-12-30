//! Plugins as their authors wrote them at an older protocol number: each `number_N.rs` compiles
//! against today's SDK, which this module shows by having it, and gives the defs that it gave then.
//!
//! `number_N.json` was recorded with the SDK of number N, by `HEPH_OLD_SOURCES_UPDATE=1`. Once
//! number N is merged, `scripts/protocol-frozen.sh` holds both files.

// Once the SDK deprecates a name that one of these uses, `#[expect(deprecated)]` goes here.
mod number_1;

use super::load;
use hcore::hasync::StdCancellationToken;
use hcore::htvalue::Value as Arg;
use hmodel::htaddr::parse_addr;
use hplugin::driver::sandbox::Sandbox;
use hplugin::driver::{ApplyTransitiveRequest, ParseRequest};
use hplugin::provider::TargetSpec;
use plugin_abi::agree::Switches;
use plugin_abi::protocol::heph_hello;
use plugin_runtime::load::linked;
use plugin_sdk::{Exported, Library, PluginDef};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use tokio::runtime::Handle;

struct Number1;

impl Exported for Number1 {
    const DEF: PluginDef = PluginDef::new(number_1::build);
    const SOFTWARE: &'static str = "old 1.0.0";
}

/// What heph has of each target's def once it crossed, with a heph that ends at protocol number `max`.
async fn defs<P: Exported>(max: Option<&str>) -> anyhow::Result<Value> {
    let home = tempfile::tempdir()?;
    let mut load = load(home.path());
    load.switches = Switches::parse(max.map(AsRef::as_ref), None, &heph_hello("heph")?)?;
    let loaded = linked::<Library<P>>(&load, Handle::current())?;
    let [(_, driver)] = loaded.drivers.as_slice() else {
        anyhow::bail!("not one driver: {loaded:?}");
    };
    let token = StdCancellationToken::new();
    let mut defs = serde_json::Map::new();
    for name in ["plain", "tool", "full"] {
        let mut spec = TargetSpec::new(parse_addr(&format!("//a/b:{name}"))?, "old.copies");
        spec.labels = vec!["l".to_owned()];
        spec.config = [
            ("src".to_owned(), Arg::String("//c:d|out".to_owned())),
            (
                "resources".to_owned(),
                Arg::Map([("cpu".to_owned(), Arg::Int(2))].into()),
            ),
        ]
        .into();
        let request = ParseRequest::new("r", Arc::new(spec));
        let def = driver.parse(request, &token).await?.target_def;
        defs.insert(name.to_owned(), serde_json::to_value(&def)?);
        if name == "plain" {
            let request = ApplyTransitiveRequest::new("r", def, Sandbox::default());
            let def = driver.apply_transitive(request, &token).await?.target_def;
            defs.insert("transitive".to_owned(), serde_json::to_value(&def)?);
        }
    }
    Ok(json!(defs))
}

#[tokio::test(flavor = "multi_thread")]
async fn old_sources_same_defs() -> anyhow::Result<()> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/old_sources/number_1.json");
    let now = defs::<Number1>(None).await?;
    if std::env::var_os("HEPH_OLD_SOURCES_UPDATE").is_some() {
        std::fs::write(&file, format!("{now:#}\n"))?;
    }
    let then: Value = serde_json::from_str(&std::fs::read_to_string(&file)?)?;
    assert_eq!(now, then, "an old source gives another def");
    assert_eq!(defs::<Number1>(Some("1")).await?, then, "with a heph of 1");
    Ok(())
}
