//! What the driver of `fixture/defines.rs` is asked, over any link: also by the tests of
//! `plugin-link-pipe`.

use hcore::hasync::StdCancellationToken;
use hcore::htvalue::Value;
use hdriver_support::driver_managed::ManagedDriver;
use hmodel::htaddr::parse_addr;
use hplugin::driver::sandbox::{Dep, Env, EnvValue, Sandbox, Tool};
use hplugin::driver::{ApplyTransitiveRequest, ParseRequest, TargetAddr};
use hplugin::provider::TargetSpec;
use plugin_abi::convert1::def::target_def_to_pb;
use plugin_abi::protocol::pb;
use std::sync::Arc;

/// A value of each kind, and what each kind of dependency passes on.
pub fn spec() -> TargetSpec {
    let text = |text: &str| Value::String(text.to_owned());
    let nested = [("z", text("ü")), ("a", Value::Null()), ("m", text(""))];
    let nested = nested.map(|(k, v)| (k.to_owned(), v));
    let config = [
        ("bool", Value::Bool(true)),
        ("float", Value::Float(0.1)),
        ("int", Value::Int(i64::MIN)),
        ("uint", Value::Uint(u64::MAX)),
        ("list", Value::List(vec![text("b"), text("a")])),
        ("map", Value::Map(nested.into())),
    ];
    let addr = |output: Option<&str>| TargetAddr {
        r#ref: parse_addr("//a/b:dep@k=v").expect("an address"),
        output: output.map(str::to_owned),
        ..Default::default()
    };
    let mut transitive = Sandbox::default();
    transitive.push_tool(Tool {
        r#ref: addr(None),
        group: "g".to_owned(),
        hash: true,
        id: "tool".to_owned(),
    });
    transitive.push_dep(Dep {
        r#ref: addr(Some("")),
        runtime: true,
        id: "dep".to_owned(),
        ..Default::default()
    });
    let literal = EnvValue::Literal("1".to_owned());
    for (name, value) in [("B", EnvValue::Pass), ("A", literal)] {
        let env = Env {
            value,
            hash: true,
            append: false,
            append_prefix: String::new(),
        };
        transitive.env.insert(name.to_owned(), env);
    }
    TargetSpec {
        addr: parse_addr("//a:t@os=linux").expect("an address"),
        driver: "defines".to_owned(),
        config: config.map(|(k, v)| (k.to_owned(), v)).into(),
        labels: vec!["z".to_owned(), "a".to_owned()],
        transitive,
        ..Default::default()
    }
}

/// The defs that `driver` answers `parse` and then `apply_transitive` with.
pub async fn asked(driver: &dyn ManagedDriver) -> anyhow::Result<[pb::TargetDef; 2]> {
    let token = StdCancellationToken::new();
    let spec = spec();
    let sandbox = spec.transitive.clone();
    let request = ParseRequest {
        request_id: "a request".to_owned(),
        target_spec: Arc::new(spec),
    };
    let parsed = driver.parse(request, &token).await?.target_def;
    let first = target_def_to_pb(&parsed)?;
    let request = ApplyTransitiveRequest {
        request_id: "a request".to_owned(),
        target_def: parsed,
        sandbox,
    };
    let applied = driver.apply_transitive(request, &token).await?.target_def;
    Ok([first, target_def_to_pb(&applied)?])
}

/// Each def over one link is the one that the driver gives without any: its hash, each of its fields, and
/// its bytes.
#[track_caller]
pub fn assert_same(over: &[pb::TargetDef; 2], linked_in: &[pb::TargetDef; 2]) {
    for (op, (over, linked_in)) in ["parse", "apply_transitive"]
        .into_iter()
        .zip(over.iter().zip(linked_in))
    {
        let hash = |def: &pb::TargetDef| {
            let hash = def.def_hash.as_deref().unwrap_or_default();
            assert!(!hash.is_empty(), "{op}: a def without a hash");
            String::from_utf8_lossy(hash).into_owned()
        };
        assert_eq!(hash(over), hash(linked_in), "{op}: the hash");
        assert_eq!(over, linked_in, "{op}: the def");
        let bytes = |def: &pb::TargetDef| buffa::Message::encode_to_vec(def);
        assert_eq!(bytes(over), bytes(linked_in), "{op}: the bytes");
    }
}
