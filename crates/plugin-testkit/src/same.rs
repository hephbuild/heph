//! Compares a loaded plugin with the plugin itself. Both must give the same answers and the same errors.
//!
//! `here` is always the plugin's own component. `there` is the same component as heph has it after the
//! load.

use crate::Loaded;
use hcore::htvalue::Value;
use hplugin::cache_backend::{
    BackendContext, BackendFailure, CacheBackend, CacheBackendFactory, FailureKind, OpenRequest,
};
use hplugin::credential::declare::testing::call;
use hplugin::credential::kit::testing::{material, present_req};
use hplugin::credential::{
    CheckRequest, CredentialPresenter, ListenerHandle, Material, MergePart, MergeRequest,
    PresentRequest, RespondRequest,
};
use hplugin::function::PluginFnDef;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;

/// A test puts this text into each secret. No error may contain it.
const SECRET: &str = "SECRET";

/// Asserts that `there` equals `here`. If both are errors, the text of `there` must contain the text of
/// `here`.
#[track_caller]
pub fn result<T: PartialEq + Debug>(here: anyhow::Result<T>, there: anyhow::Result<T>) {
    match (here, there) {
        (Ok(here), Ok(there)) => assert_eq!(there, here),
        (Err(here), Err(there)) => {
            let (here, there) = (format!("{here:#}"), format!("{there:#}"));
            assert!(there.contains(&here), "{there}\nis not\n{here}");
        }
        (here, there) => panic!("{there:?} is not {here:?}"),
    }
}

/// The arguments of a call.
pub type Args<'a> = &'a [(&'a str, Value)];

/// Asserts that heph has the functions `here` with the same declarations, and that each function gives
/// the same result for each of its `calls`. Each function must accept at least one of its calls.
///
/// A call may have at most one unknown argument. With two, it is random which one the error names.
#[track_caller]
pub fn functions(here: &[PluginFnDef], there: &Loaded, calls: &[(&str, Args<'_>)]) {
    // A signature does not implement `PartialEq`, so its debug text is compared.
    let declared = |def: &PluginFnDef| (def.name.clone(), def.doc.clone(), sig(def));
    let of_there: Vec<_> = there.functions.iter().map(declared).collect();
    assert_eq!(of_there, here.iter().map(declared).collect::<Vec<_>>());
    for (here, there) in here.iter().zip(&there.functions) {
        let mut taken = false;
        for (_, with) in calls.iter().filter(|(name, _)| *name == here.name) {
            let of_here = call(here, with);
            taken |= of_here.is_ok();
            result(of_here, call(there, with));
        }
        assert!(taken, "{} takes none of its calls", here.name);
    }
}

fn sig(def: &PluginFnDef) -> String {
    format!("{:?}", def.signature)
}

/// Asserts that the presenter has the same declaration, and gives the same results for each of
/// `configs` with the templates `files`. The first config must set every declared setting, and the
/// presenter must accept it.
pub async fn presenter(
    here: &dyn CredentialPresenter,
    there: &dyn CredentialPresenter,
    files: &[(&str, &str)],
    configs: &[serde_json::Value],
) {
    let decl = here.declaration();
    assert_eq!(there.name(), here.name());
    assert_eq!(there.declaration(), decl);
    let declared: BTreeSet<_> = decl.helper_fields.iter().map(|f| f.name.as_str()).collect();
    let first = configs.first().and_then(|config| config.as_object());
    let set: BTreeSet<_> = first.expect("a dict").keys().map(String::as_str).collect();
    assert_eq!(set, declared, "the first config sets every setting");

    let templates = files.iter().map(|(k, v)| ((*k).into(), (*v).into()));
    let templates: BTreeMap<String, String> = templates.collect();
    for (n, config) in configs.iter().enumerate() {
        let check = CheckRequest {
            credential: "//auth:c".to_owned(),
            config: config.clone(),
            env: BTreeMap::new(),
            files: templates.clone(),
        };
        let of_here = here.check(&check).await;
        let taken = of_here.is_ok();
        assert!(taken || n > 0, "{config}: {of_here:?}");
        result(of_here, there.check(&check).await);
        result(here.requires(config).await, there.requires(config).await);
        if taken {
            let mut request = asked("//auth:c", config);
            let written = templates.keys().map(|k| (k.clone(), request.dir.join(k)));
            request.files = written.collect();
            // heph resolves each deferred value before it calls the presenter.
            let values = config.as_object().into_iter().flat_map(|c| c.values());
            let read =
                values.filter_map(|v| v.as_str()?.strip_prefix("${read:")?.strip_suffix('}'));
            request.deferred = read.map(|addr| (addr.into(), "arn:x".into())).collect();
            // heph gives a listener to a presenter that declares one.
            request.listener = decl.listener.is_some().then(|| ListenerHandle {
                address: "127.0.0.1:4242".to_owned(),
                secret: "of-this-run".to_owned(),
            });
            let of_here = here.present(&request).await;
            assert!(of_here.is_ok() || n > 0, "{config}: {of_here:?}");
            result(of_here, there.present(&request).await);
        }
    }
}

fn asked(credential: &str, config: &serde_json::Value) -> PresentRequest {
    present_req(credential, config.clone(), &material(&[], None))
}

/// Asserts that two credentials with these two configs merge to the same result. Also asserts that two
/// credentials with the first config are refused with the same error.
pub async fn merge(
    here: &dyn CredentialPresenter,
    there: &dyn CredentialPresenter,
    configs: [serde_json::Value; 2],
) {
    let mut parts = Vec::new();
    for (credential, config) in [
        ("//auth:a", &configs[0]),
        ("//auth:b", &configs[1]),
        ("//auth:again", &configs[0]),
    ] {
        let rendered = there.present(&asked(credential, config)).await;
        parts.push(MergePart {
            credential: credential.to_owned(),
            sections: rendered.expect("present").sections,
        });
    }
    for (count, taken) in [(2, true), (3, false)] {
        let request = MergeRequest {
            dir: PathBuf::from("/s/.heph/auth"),
            parts: parts.iter().take(count).cloned().collect(),
        };
        let of_here = here.merge(&request).await;
        assert_eq!(of_here.is_ok(), taken, "{of_here:?}");
        result(of_here, there.merge(&request).await);
    }
}

/// Asserts that the credential helper gives the same answer for `material`, and that no error quotes a
/// field that holds a `SECRET`.
pub async fn respond(
    here: &dyn CredentialPresenter,
    there: &dyn CredentialPresenter,
    material: Material,
) {
    let request = RespondRequest {
        operation: Some("get".to_owned()),
        stdin: String::new(),
        material,
        config: Some(json!({})),
    };
    let of_there = there.respond(&request).await;
    if let Err(why) = &of_there {
        // This check is case-sensitive, because the name of a field may contain `secret` in lower case.
        let why = format!("{why:#} {why:?}");
        assert!(!why.contains(SECRET), "{why}");
    }
    result(here.respond(&request).await, of_there);
}

/// Asserts that each request to the cache that `request` opens fails with the same failure kind as in
/// the plugin. Each error must contain `says` and no `SECRET`. A small read and a listing must fail with
/// `kind`. The store must answer with a status that is not retried.
pub async fn failures(
    here: &dyn CacheBackendFactory,
    there: &dyn CacheBackendFactory,
    ctx: Arc<dyn BackendContext>,
    request: &OpenRequest,
    (kind, says): (FailureKind, &str),
) {
    let [of_here, of_there] = [here, there].map(|factory| async {
        let opened = factory.open(Arc::clone(&ctx), request.clone()).await;
        let failed = failed(&*opened.expect("open").backend).await;
        failed.map(|(asked, e)| {
            no_secret(&e, says);
            (asked, BackendFailure::kind_of(&e))
        })
    });
    let of_here = of_here.await;
    for asked in ["read_small", "list_names"] {
        assert!(of_here.contains(&(asked, kind)), "{of_here:?}");
    }
    assert_eq!(of_there.await, of_here);
}

async fn failed(cache: &dyn CacheBackend) -> [(&'static str, anyhow::Error); 6] {
    let dir = tempfile::tempdir().expect("tempdir");
    let (src, dest) = (dir.path().join("src"), dir.path().join("dest"));
    std::fs::write(&src, b"v").expect("src");
    // heph creates this file before the read, and removes it if the read fails.
    std::fs::write(&dest, b"").expect("dest");
    let got = cache.get_to_file("k", &dest).await;
    let put = cache.put_from_file("k", &src).await;
    let wrote = cache.write_small("k", b"v").await;
    [
        ("get_to_file", got.expect_err("get_to_file")),
        ("put_from_file", put.expect_err("put_from_file")),
        ("write_small", wrote.expect_err("write_small")),
        (
            "read_small",
            cache.read_small("k").await.expect_err("read_small"),
        ),
        ("exists", cache.exists("k").await.expect_err("exists")),
        (
            "list_names",
            cache.list_names("k").await.expect_err("list_names"),
        ),
    ]
}

/// Asserts that `e` contains `says`, and does not contain `SECRET` in upper or lower case. This holds
/// for both the display text and the debug text.
#[track_caller]
pub fn no_secret(e: &anyhow::Error, says: &str) {
    for text in [format!("{e:#}"), format!("{e:?}")] {
        assert!(!text.to_ascii_uppercase().contains(SECRET), "{text}");
        assert!(text.contains(says), "no `{says}`: {text}");
    }
}
