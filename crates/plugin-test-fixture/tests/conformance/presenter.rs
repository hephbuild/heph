//! Credential presenters: what each declares, what heph asks it, and how heph
//! reads its answers. Each call is one question and one answer. Every secret
//! here is made up, and its text says so.

use crate::driver::with;
use crate::harness::Scenario;
use crate::link::{Link, Loaded};
use crate::runner::failures;
use anyhow::Context as _;
use hplugin::credential::CredentialPresenter;
use plugin_test_fixture::plain::Plain;
use serde_json::{Map, Value as Json, json};

/// The script's presenter `name`.
pub fn presenter<'a>(
    loaded: &'a Loaded,
    name: &str,
) -> anyhow::Result<&'a dyn CredentialPresenter> {
    let found = loaded.presenters.iter().find(|p| p.name() == name);
    Ok(&**found.with_context(|| format!("the script's presenter {name}"))?)
}

/// Every question except the declaration.
pub const ASKED: [&str; 7] = [
    "present", "requires", "check", "merge", "respond", "admit", "serve",
];

/// Asks `p` the question `op` with the request `req`.
pub async fn ask(p: &dyn CredentialPresenter, op: &str, req: &Json) -> anyhow::Result<Json> {
    Ok(match op {
        "present" => p.present(&Plain::from_plain(req)?).await?.to_plain(),
        "requires" => p.requires(req).await?.to_plain(),
        "check" => p.check(&Plain::from_plain(req)?).await?.to_plain(),
        "merge" => p.merge(&Plain::from_plain(req)?).await?.to_plain(),
        "respond" => p.respond(&Plain::from_plain(req)?).await?.to_plain(),
        "admit" => p.admit(&Plain::from_plain(req)?).await?.to_plain(),
        "serve" => p.serve(&Plain::from_plain(req)?).await?.to_plain(),
        other => anyhow::bail!("a presenter has no question {other}"),
    })
}

/// A configuration with every kind of value JSON has.
pub fn config() -> Json {
    json!({"n": -1, "big": u64::MAX, "f": 1.5, "none": null, "list": [], "map": {"k": [true, "é"]}})
}

/// Material with every part set.
pub fn material() -> Json {
    json!({
        "fields": {"token": "made-up-secret é", "empty": ""},
        "files": {"key": "/run/a key"},
        "expires_at": u64::MAX,
        "env_digest": "digest",
        "expiry_note": "JwtExp",
    })
}

/// One setting of each type.
pub fn settings() -> Json {
    json!([
        {"name": "a", "ty": "String"}, {"name": "b", "ty": "Bool"}, {"name": "c", "ty": "Int"},
        {"name": "d", "ty": "Strings"}, {"name": "e", "ty": {"OneOf": ["x", "y"]}},
    ])
}

fn full_declaration() -> Json {
    let claim = json!({"key": "k", "label": "l", "clash": "c"});
    json!({
        "env": [{"Exact": "TOKEN"}, {"Indexed": "TOKEN_"}],
        "files": ["f"], "subdir": "sub", "config_keys": ["k"], "merged_files": ["m"],
        "merges": true,
        "shims": ["s"], "credential_shims": ["cs"],
        "accepts": [
            {"name": "token", "spellings": ["t", "tok"], "required": true, "hint": "h"},
            {"name": "user", "spellings": [], "required": false, "hint": ""},
        ],
        "responds": true, "reads_request": true, "templated": true,
        "kinds": [{"name": "kind", "fields": ["a"], "optional": ["b"], "aliases": {"a": ["x", "y"]}}],
        "content_selectors": ["SELECTS"], "env_prefixes": ["P_"], "owned_names": ["OWNED"],
        "uniform_claims": true,
        "env_claim": {"names": ["N"], "claim": claim, "why": "w"},
        "helper_fields": settings(),
        "listener": {"headers": ["h"], "body": true, "unreachable_hint": "hint"},
    })
}

/// A declaration whose optional parts are present but empty.
fn empty_declaration() -> Json {
    json!({
        "accepts": [{"name": ""}], "subdir": "", "env_claim": {"names": [], "claim": null, "why": ""},
        "helper_fields": [{"name": "", "ty": {"OneOf": []}}],
        "listener": {"headers": [], "body": false, "unreachable_hint": ""},
    })
}

/// The question `op` with every part set.
pub fn full_request(op: &str) -> Json {
    match op {
        "present" => json!({
            "credential": "//c:cred", "package": "p/q", "material": material(),
            "config": config(), "deferred": {"d": "//d:t"}, "dir": "/run/dir é",
            "files": {"f": "/run/dir/f"},
            "helper": {"command": "/bin/heph", "args": ["", "a b"]},
            "listener": {"address": "127.0.0.1:1", "secret": "made-up-secret of a listener"},
        }),
        "requires" => config(),
        "check" => json!({
            "credential": "//c:cred", "config": config(), "env": {"K": "v", "E": ""},
            "files": {"f": "/run/f"},
        }),
        "merge" => json!({"dir": "/run/dir", "parts": [
            {"credential": "//c:a", "sections": [
                {"claims": ["host"], "entries": [["k", "v"], ["k", "made-up-secret"]]},
                {"claims": [], "entries": []},
            ]},
            {"credential": "", "sections": []},
        ]}),
        "respond" => json!({
            "operation": "get", "stdin": "made-up-secret\n\u{0}é", "material": material(),
            "config": config(),
        }),
        _ => json!({
            "method": "POST", "path": "/a b?", "query": "q=é", "headers": {"h": "made-up-secret", "e": ""},
            "body": "hex:ff00", "secret": "made-up-secret of a listener", "material": material(),
            "material_error": "why there is none", "config": config(),
        }),
    }
}

/// The question `op` with its optional parts present but empty.
fn empty_request(op: &str) -> Json {
    match op {
        "present" => json!({"material": {"env_digest": ""}, "helper": {"command": "", "args": []},
                            "listener": {"address": "", "secret": ""}}),
        "respond" => json!({"operation": "", "config": {"some": null}}),
        "admit" | "serve" => json!({"query": "", "material": {}, "material_error": ""}),
        _ => json!({}),
    }
}

/// The answer to `op` with every part set.
fn full_answer(op: &str) -> Json {
    let response = json!({
        "status": 599, "headers": [["h", "a"], ["h", "made-up-secret"]], "body": "hex:ff00",
    });
    match op {
        "present" => json!({
            "env": {"TOKEN": "made-up-secret", "E": ""},
            "files": {"raw": "hex:ff00", "empty": "", "long": {"repeat": "x", "times": 200_000}},
            "shims": ["s"], "sections": [{"claims": ["host"], "entries": [["k", "v"], ["k", ""]]}],
            "netrc_file": "netrc",
        }),
        "requires" => json!([
            {"name": "token", "spellings": ["t"], "required": true, "hint": "h"},
            {"name": "", "spellings": [], "required": false, "hint": null},
            {"name": "", "spellings": [""], "required": false, "hint": ""},
        ]),
        "check" => json!([{"key": "k", "label": "l", "clash": "c"}, {}]),
        "merge" => json!({"files": {"f": "hex:ff00", "e": ""}, "env": {"K": "v", "E": ""}}),
        "respond" => json!("hex:ff006d6164652d75702d736563726574"),
        "admit" => json!({"Refuse": response}),
        _ => response,
    }
}

/// The answer to `op` with its optional parts present but empty.
fn empty_answer(op: &str) -> Json {
    match op {
        "present" => json!({"sections": [{}], "netrc_file": ""}),
        "requires" | "check" => json!([]),
        "respond" => json!(""),
        "admit" => json!({"Refuse": {}}),
        _ => json!({}),
    }
}

/// What the presenters of a scenario declare, what heph asks them, and what they
/// answer.
struct Says {
    /// The declaration of the presenter with this name.
    declares: fn(&str) -> Json,
    /// The question of a kind, for an op. The kind is `full`, `empty`, or `""`
    /// for a question with only its required parts.
    asks: fn(&str, &str) -> Json,
    /// The answer of a kind, for an op. The kind is `full` or `empty`.
    answers: fn(&str, &str) -> Json,
}

/// Asks every question with every part set, with each optional part empty, and
/// with nothing. Also covers every kind of failure, and a presenter that always
/// panics. heph itself never sends many of these values. [`presenters_full`] has
/// only the ones that heph does send.
pub async fn presenters(link: &dyn Link) -> anyhow::Result<()> {
    let says = Says {
        declares: |of| match of {
            "full" => full_declaration(),
            "empty" => empty_declaration(),
            _ => json!({}),
        },
        asks: |kind, op| match kind {
            "full" => full_request(op),
            "empty" => empty_request(op),
            _ => Json::Null,
        },
        answers: |kind, op| match kind {
            "full" => full_answer(op),
            _ => empty_answer(op),
        },
    };
    let s = Scenario::new("presenters")?;
    asks_all(link, s, &says).await
}

/// A listener declaration with every part empty.
fn empty_listener() -> Json {
    json!({"headers": [], "body": false, "unreachable_hint": ""})
}

/// Like [`presenters`], but only with values that occur in heph. A presenter
/// declares every ability that heph asks it for. Each accepted field has a
/// spelling, and each question is one that heph asks.
pub async fn presenters_full(link: &dyn Link) -> anyhow::Result<()> {
    let says = Says {
        declares: |of| match of {
            "full" => with(
                &full_declaration(),
                &json!({
                    // Only a presenter inside heph can be templated.
                    "templated": false,
                    // `merged_files` and `config_keys` already say that it merges.
                    "merges": false,
                    "accepts": [
                        {"name": "token", "spellings": ["t", "tok"], "required": true, "hint": "h"},
                        {"name": "user", "spellings": ["user"], "required": false, "hint": ""},
                    ],
                }),
            ),
            // It declares no ability, and is asked no question.
            "does_less" => json!({
                "accepts": [{"name": "a", "spellings": ["a"], "required": false, "hint": null}],
            }),
            "empty" => json!({
                "subdir": "", "env_claim": {"names": [], "claim": null, "why": ""},
                "merges": true, "responds": true, "listener": empty_listener(),
            }),
            _ => able(),
        },
        asks: crossing_request,
        answers: |kind, op| match (kind, op) {
            ("full", "requires") => json!([
                {"name": "token", "spellings": ["t"], "required": true, "hint": "h"},
                {"name": "", "spellings": ["", "u"], "required": false, "hint": null},
                {"name": "user", "spellings": [""], "required": false, "hint": ""},
            ]),
            ("full", _) => full_answer(op),
            _ => empty_answer(op),
        },
    };
    let s = Scenario::new("presenters_full")?;
    asks_all(link, s, &says).await
}

/// The declaration of a presenter that heph can ask every question.
pub fn able() -> Json {
    json!({
        "merges": true, "responds": true, "reads_request": true, "listener": empty_listener(),
    })
}

/// The listener of a presenter that reads the body of a request.
pub fn reading_listener() -> Json {
    with(&empty_listener(), &json!({"body": true}))
}

/// The question `op` as heph asks it. For `kind`, see [`Says`].
pub fn crossing_request(kind: &str, op: &str) -> Json {
    let address = json!({"credential": "//c:cred"});
    match (kind, op) {
        ("full", "present") => with(
            &full_request(op),
            &json!({
                "package": "c",
                // `//d:t` is in three templates, and `a` has two producers.
                "config": with(&config(), &json!({
                    "a": "é ${read://d:t} and ${read://d:u@v=1}", "b": ["${read://d:t}"],
                    "again": "${read://d:t}", "plain": "$ {read} $${x}",
                })),
                "deferred": {"//d:t": "made-up-secret of d", "//d:u@v=1": ""},
            }),
        ),
        ("empty", "present") => json!({
            "credential": "//c:cred", "package": "c", "material": {"env_digest": ""},
            "config": {"some": null}, "helper": {"command": "", "args": []},
            "listener": {"address": "127.0.0.1:65535", "secret": ""},
        }),
        (_, "present") => with(&address, &json!({"package": "c"})),
        ("full", "merge") => json!({"dir": "/run/dir", "parts": [
            {"credential": "//c:a", "sections": [
                {"claims": ["host"], "entries": [["k", "v"], ["k", "made-up-secret"]]},
                {"claims": [], "entries": []},
            ]},
            {"credential": "//c:b@v=1", "sections": []},
        ]}),
        (_, "merge") => json!({"parts": [address]}),
        ("full", "admit") => with(
            &full_request(op),
            &json!({"material": null, "material_error": null}),
        ),
        // The plugin's side accepts only the settings that [`settings`] declares.
        ("full", "requires") => {
            json!({"a": "é ${read://d:t}", "b": true, "c": -1, "d": ["é"], "e": "y"})
        }
        ("full", "check") => with(
            &full_request(op),
            &json!({"config": crossing_request("full", "requires")}),
        ),
        ("full", "serve") => with(&full_request(op), &json!({"material_error": null})),
        ("empty", "admit") => json!({"query": ""}),
        (_, "admit") => json!({}),
        ("empty", "serve") => json!({"query": "", "material_error": ""}),
        (_, "serve") => json!({"material": {}}),
        ("full", _) => full_request(op),
        (_, "check") => address,
        ("empty", "respond") => json!({"config": {}, "operation": ""}),
        (_, "respond") => json!({"config": {}}),
        _ => json!({}),
    }
}

async fn asks_all(link: &dyn Link, s: Scenario, says: &Says) -> anyhow::Result<()> {
    // A presenter that panics in its declaration, which heph reads as it loads
    // the plugin.
    let panics = json!([{"panic": "the script says so"}]);
    let script = json!({"presenters": {"p": {"declaration": panics}}});
    s.got("load", s.load(link, &script, json!({})).map(|_| Json::Null));

    let all = |steps: &dyn Fn(&str) -> Json| -> Json {
        Json::Object(
            ASKED
                .map(|op| (op.to_owned(), steps(op)))
                .into_iter()
                .collect(),
        )
    };
    let answers = |kind: &str| all(&|op| json!([{"reply": (says.answers)(kind, op)}]));
    let mut presenters = Map::new();
    let mut add = |name: &str, steps: Json| {
        let declares = json!({"declaration": (says.declares)(name)});
        presenters.insert(name.to_owned(), with(&steps, &declares))
    };
    add("full", answers("full"));
    add("empty", answers("empty"));
    add("says_nothing", json!({}));
    add("does_less", json!({}));
    add("panics", all(&|_| panics.clone()));
    add(
        "long",
        json!({"respond": [{"reply": {"repeat": "x", "times": 1_000_000}}]}),
    );
    let failures = failures();
    let failing = failures.as_object().context("the failures")?;
    let failing = failing
        .iter()
        .map(|(addr, steps)| (addr.replace("//p:", ""), steps));
    let failing: Vec<_> = failing.collect();
    for (name, steps) in &failing {
        add(name, all(&|_| (*steps).clone()));
    }
    let script = json!({
        "presenters": presenters,
        "credential_decl": {
            "ci_detectors": [{"name": "ci", "env": "CI", "value": "true"},
                             {"name": "any", "env": "ANY", "value": null},
                             {"name": "", "env": "", "value": ""}],
            "id_token_providers": [{"name": "idp", "function": "f"}],
        },
    });
    let loaded = match s.load(link, &script, json!({})) {
        Ok(loaded) => loaded,
        Err(why) => {
            s.got("load", Err(why));
            return s.check(()).await;
        }
    };
    s.got("credential_decl", Ok(loaded.credential_decl.to_plain()));
    for name in ["full", "empty", "says_nothing", "does_less"] {
        let p = presenter(&loaded, name)?;
        s.got(
            &format!("declaration {name}"),
            Ok(p.declaration().to_plain()),
        );
    }

    let ask = async |name: &str, op: &str, req: &Json| -> anyhow::Result<()> {
        let got = ask(presenter(&loaded, name)?, op, req).await;
        s.got(&format!("{op} {name}"), got);
        Ok(())
    };
    let least = |op: &str| (says.asks)("", op);
    for op in ASKED {
        ask("full", op, &(says.asks)("full", op)).await?;
        ask("empty", op, &(says.asks)("empty", op)).await?;
        ask("says_nothing", op, &least(op)).await?;
    }
    let long = json!({"stdin": {"repeat": "é", "times": 100_000}});
    let without = json!({"material_error": "why there is none"});
    ask("says_nothing", "serve", &without).await?;
    ask("long", "respond", &with(&least("respond"), &long)).await?;
    // This configuration is an empty map. The `empty` question above has one with
    // a null value.
    ask("full", "respond", &json!({"config": {}})).await?;
    // A path need not be UTF-8.
    let elsewhere = json!({"dir": "hex:2fff"});
    for op in ["present", "merge"] {
        ask("full", op, &with(&least(op), &elsewhere)).await?;
    }

    // A failure reads the same for every question, except for where it happened.
    // So two questions are enough for each kind of failure.
    for (name, _) in failing.iter().filter(|(name, _)| name != "fails") {
        for op in ["present", "check"] {
            ask(name, op, &least(op)).await?;
        }
    }
    for op in ASKED {
        ask("fails", op, &least(op)).await?;
        ask("panics", op, &least(op)).await?;
    }
    ask("full", "requires", &least("requires")).await?;
    s.check(loaded).await
}
