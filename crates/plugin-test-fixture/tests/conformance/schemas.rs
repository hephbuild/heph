//! The types that a driver, a provider and a function declare. Each of the three
//! declares every type that exists.

use crate::functions::values;
use crate::harness::Scenario;
use crate::link::{Link, Loaded};
use crate::{driver, provider};
use plugin_test_fixture::plain::Plain as _;
use serde_json::{Value as Json, json};

/// Every type that crosses the interface, except `Any`. A type that can hold
/// another type does.
fn types() -> Json {
    json!([
        "String", "Bool", "Int", "Uint", "Float", "Null",
        {"List": "Bool"}, {"Map": {"List": "Float"}}, {"Union": ["Null", "Uint"]},
        {"Struct": []}, {"Struct": [{"name": "f", "ty": {"Literal": "x"}}, {"name": "", "ty": "Null"}]},
        {"Literal": ""}, {"Named": {"name": "n", "fallback": {"Map": "String"}}},
    ])
}

/// A field for each of the `types`. Every second field is required.
fn fields(types: &Json) -> Json {
    let types = types.as_array().into_iter().flatten().enumerate();
    let field = |(n, ty): (usize, &Json)| {
        let doc = if n == 0 { "" } else { "Says it." };
        json!({"name": format!("f{n}"), "ty": ty, "doc": doc, "required": n % 2 == 1})
    };
    json!({"fields": types.map(field).collect::<Vec<_>>()})
}

/// Records what each of the plugin's components says it takes.
fn says(s: &Scenario, loaded: &Loaded) -> anyhow::Result<()> {
    let p = provider::of(loaded)?;
    s.got("provider", provider::declaration(p));
    for (name, d) in &loaded.drivers {
        s.got(&format!("driver {name}"), driver::declaration(&**d));
    }
    for f in &loaded.functions {
        let decl = json!({"signature": f.signature.to_plain(), "doc": f.doc});
        s.got(&format!("function {}", f.name), Ok(decl));
    }
    Ok(())
}

/// Declares every type and every kind of default, then nothing at all, then `Any`. An empty union and
/// two parameters with the same name are left out, because heph refuses to load a plugin that has
/// either.
pub async fn schemas(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("schemas")?;
    let types = types();
    let named = |n: usize| format!("p{n}");
    let all = fields(&types);
    let of_each_type: Vec<Json> = types
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(n, ty)| json!({"name": named(n), "ty": ty}))
        .collect();
    // A plain `null` means that there is no default. `{"some": null}` is a default whose value is null.
    let with_defaults: Vec<Json> = [json!({"some": null})]
        .into_iter()
        .chain(
            values()
                .as_object()
                .into_iter()
                .flat_map(|v| v.values().cloned()),
        )
        .enumerate()
        .map(|(n, default)| json!({"name": named(n), "ty": "Null", "default": default}))
        .collect();
    let every = json!({
        "provider": {"state_schema": all},
        "drivers": {"d": {"schema": all}},
        "functions": {
            "types": {"signature": {"positional": of_each_type, "returns": "Float"}},
            "defaults": {"signature": {"named": with_defaults, "returns": "Null"}},
        },
    });
    let loaded = s.load(link, &every, json!({}))?;
    says(&s, &loaded)?;

    let nothing = json!({"provider": {}, "drivers": {"d": {}}});
    let second = s.load(link, &nothing, json!({}))?;
    says(&s, &second)?;

    let any = json!({"fields": [{"name": "a", "ty": "Int"}, {"name": "b", "ty": {"List": "Any"}}]});
    let script = json!({"provider": {"state_schema": any}, "drivers": {"d": {"schema": any}}});
    let third = s.load(link, &script, json!({}))?;
    says(&s, &third)?;
    let script = json!({"provider": {}, "functions": {"any": {"signature": {"returns": "Any"}}}});
    let fourth = s.load(link, &script, json!({}))?;
    says(&s, &fourth)?;
    s.check((loaded, second, third, fourth)).await
}
