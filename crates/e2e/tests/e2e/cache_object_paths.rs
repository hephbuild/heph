//! The object path of a cache key under each cloud plugin's schemes, pinned
//! byte for byte: a path that moved would orphan every entry a previous
//! version wrote. Core's own schemes are pinned beside the engine's golden
//! remote-cache bytes; these are the plugins', so they are built here through
//! each plugin crate's own builder.

use hplugin::cache_backend::{BackendContext, OpenRequest};
use hplugin::credential::Material;
use std::sync::Arc;

/// `(uri, path of the manifest key)`: the URI's path is the prefix, the key
/// joins under it.
const SCHEME_PATHS: &[(&str, &str)] = &[
    ("s3://bucket", "p/t/abc/manifest-v2.borsh"),
    ("s3://bucket/", "p/t/abc/manifest-v2.borsh"),
    ("s3://bucket/repo-a", "repo-a/p/t/abc/manifest-v2.borsh"),
    ("s3://bucket/a%20b/c/", "a b/c/p/t/abc/manifest-v2.borsh"),
    ("s3a://bucket/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("gs://bucket", "p/t/abc/manifest-v2.borsh"),
    ("gs://bucket/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("az://container/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("adl://container/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("azure://container/repo", "repo/p/t/abc/manifest-v2.borsh"),
    (
        "abfs://fs@acct.dfs.core.windows.net/repo",
        "repo/p/t/abc/manifest-v2.borsh",
    ),
    (
        "abfss://fs@acct.dfs.core.windows.net/repo",
        "repo/p/t/abc/manifest-v2.borsh",
    ),
];

/// No credential: the test builds stores and never reads one.
struct NoCredential;

#[async_trait::async_trait]
impl BackendContext for NoCredential {
    async fn material(&self) -> anyhow::Result<Material> {
        anyhow::bail!("this cache names no credential")
    }
}

/// The object path of `key` under `uri`, built by the plugin that serves its
/// scheme.
fn object_path_under(uri: &str, env: &[(String, String)], key: &str) -> anyhow::Result<String> {
    let req = OpenRequest {
        uri: uri.to_owned(),
        concurrency: 4,
        endpoint: None,
        region: None,
        cache_env_prefix: String::new(),
        env: env.to_vec(),
        credentialed: false,
    };
    let ctx = || -> Arc<dyn BackendContext> { Arc::new(NoCredential) };
    let scheme = uri.split_once("://").map_or("", |(s, _)| s);
    let backend = match scheme {
        "s3" | "s3a" => hplugin_aws::backend::build(&req, None)?,
        "gs" => hplugin_gcp::build(&req, ctx())?,
        "az" | "adl" | "azure" | "abfs" | "abfss" => hplugin_azure::open_backend(&req, ctx())?,
        other => anyhow::bail!("no plugin serves {other}:// here"),
    };
    Ok(backend.object_path(key).as_ref().to_owned())
}

#[test]
fn object_paths_per_plugin_scheme_are_byte_identical_across_versions() {
    let env: Vec<(String, String)> = [
        ("AWS_REGION", "us-east-1"),
        ("AZURE_STORAGE_ACCOUNT_NAME", "a"),
        ("HEPH_GCS_BEARER_TOKEN", "t"),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
    .collect();
    for (uri, want) in SCHEME_PATHS {
        let got = object_path_under(uri, &env, "p/t/abc/manifest-v2.borsh")
            .unwrap_or_else(|e| panic!("build backend for {uri}: {e:#}"));
        assert_eq!(got, *want, "object path under {uri}");
    }
}
