//! A credential's material, in each of its forms, everywhere it crosses the
//! interface: into a presenter's questions, into a cache backend's calls, and
//! out of a source. Every secret here is made up, and its text says so.

use crate::backend::{self, CALLS, backends_of};
use crate::driver::with;
use crate::harness::Scenario;
use crate::link::Link;
use crate::presenter::{self, presenter};
use crate::source::{self, Ctx, Op, source};
use anyhow::Context as _;
use serde_json::{Map, Value as Json, json};

/// The forms of a material, by name: with nothing, with every part empty, and
/// with each `expiry_note`. A source gives that note to heph, and heph passes it
/// to no plugin.
fn forms() -> Vec<(String, Json)> {
    let whys = [
        "NotAString",
        "NotAJwt",
        "TooLarge",
        "NotBase64",
        "NotJson",
        "NoExp",
        "NotAnInteger",
        "Past",
        "TooFar",
    ];
    let expires =
        |note: Json| json!({"fields": {"t": "made-up"}, "expires_at": 7, "expiry_note": note});
    let empty = json!({"fields": {}, "files": {}, "expires_at": 0, "env_digest": ""});
    let mut all = vec![
        ("nothing".to_owned(), json!({})),
        ("empty".to_owned(), empty),
    ];
    for note in ["Ttl", "JwtExp"] {
        all.push((note.to_owned(), expires(json!(note))));
    }
    for why in whys {
        all.push((why.to_owned(), expires(json!({"NoJwtExp": why}))));
    }
    all
}

/// Sends each form everywhere a material crosses. The names are in lower case,
/// because each is also the name of a source, which must be in lower case. The
/// question `admit` is left out, because heph asks it before it has a material.
pub async fn materials(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("materials")?;
    let mut materials = forms();
    for (name, _) in &mut materials {
        name.make_ascii_lowercase();
    }
    let presents = json!({"declaration": presenter::able()});
    std::fs::write(s.path("src"), "x").context("the object to put")?;
    let asks = json!([{"material": null}]);
    let mut calls = Map::from_iter(CALLS.map(|op| (op.to_owned(), asks.clone())));
    calls.insert("open".to_owned(), asks);
    let sources = materials.iter().map(|(name, m)| {
        let acquires = json!({"acquire": [{"reply": {"Material": m}}]});
        (name.clone(), acquires)
    });
    let sources: Map<String, Json> = sources.collect();
    let presents = with(&json!({"serve": [{"reply": {}}]}), &presents);
    let script = json!({"presenters": {"p": presents}, "sources": sources});
    let script = with(&script, &backends_of(json!({"b": calls})));
    let loaded = s.load(link, &script, json!({}))?;
    let ctx = Ctx::new(&s, Json::Null);
    for (name, m) in &materials {
        for op in ["present", "respond", "serve"] {
            // The answer is not recorded, because only the question varies here.
            let asked = with(
                &presenter::crossing_request("", op),
                &json!({"material": m}),
            );
            presenter::ask(presenter(&loaded, "p")?, op, &asked).await?;
        }
        let got = source::ask(source(&loaded, name)?, Op::Acquire, &ctx, &Json::Null).await;
        s.got(&format!("Acquire {name}"), got);
        let keeper = backend::keeper(&mut s, name, m.clone());
        let cache = backend::open(&loaded, "b", keeper, &backend::nothing()).await?;
        for op in CALLS {
            let given = backend::given(&s, op);
            backend::ask(&*cache.backend, op, &given).await?;
        }
        backend::closes(&s, "b", cache.backend).await?;
    }
    s.check(loaded).await
}
