//! A loaded plugin held to the plugin itself: it answers the same, and fails saying the same.
//!
//! `here` is always the component as the plugin has it, `there` the same as heph has it.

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

/// What a test puts into each secret: no error may hold it.
const SECRET: &str = "SECRET";

/// `there` is `here`, or an error that says all that `here` says.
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

/// The plugin's functions are `here`, as they are declared, and each says of each of its `calls`
/// what it says in the plugin. Each has to take one. A call may have one unknown argument: which of
/// two the error names is a matter of chance.
#[track_caller]
pub fn functions(here: &[PluginFnDef], there: &Loaded, calls: &[(&str, Args<'_>)]) {
    // A signature has no `==`.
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

/// The presenter is declared as it is in the plugin, and says the same of each of `configs`, beside
/// these templates of `files`. The first sets every setting that is declared, and is taken.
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
            // As heph resolves each deferred value.
            let values = config.as_object().into_iter().flat_map(|c| c.values());
            let read =
                values.filter_map(|v| v.as_str()?.strip_prefix("${read:")?.strip_suffix('}'));
            request.deferred = read.map(|addr| (addr.into(), "arn:x".into())).collect();
            // As heph does for a presenter that wants one.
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

/// Two credentials with these configs are merged as in the plugin, and two that have the first are
/// refused as there.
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

/// The helper of the credential answers with `material` as in the plugin, and no error quotes a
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
        // A field may be named after its secret, in lower case.
        let why = format!("{why:#} {why:?}");
        assert!(!why.contains(SECRET), "{why}");
    }
    result(here.respond(&request).await, of_there);
}

/// Each request to the cache that `request` opens fails, saying `says` and no `SECRET`. A read and a
/// listing are of this `kind`, and each other request of the one that it is of in the plugin. The
/// store has to answer with a status that nobody tries again.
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
    // heph makes it before it asks, and takes it away when the read fails.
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

/// `e` says `says` and nothing that a test has marked `SECRET`, however it is written.
#[track_caller]
pub fn no_secret(e: &anyhow::Error, says: &str) {
    for text in [format!("{e:#}"), format!("{e:?}")] {
        assert!(!text.to_ascii_uppercase().contains(SECRET), "{text}");
        assert!(text.contains(says), "no `{says}`: {text}");
    }
}
