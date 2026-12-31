//! What a build asks of a cloud vendor's plugin for each target: the small files of a remote cache,
//! and a credential in the shape that a command needs.

use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackend, CacheBackendFactory, OpenRequest, Opened,
};
use hplugin::credential::{CredentialPresenter, PresentRequest, PresenterDecl, Rendered};
use std::path::Path;
use std::sync::Arc;

/// The name of the presenter here, and the scheme and name of the cache backend.
pub const NAME: &str = "cost";

/// The environment variable that the presenter puts the credential's token into.
pub const TOKEN_ENV: &str = "COST_TOKEN";

/// The size in bytes of the small file that the cache has under every key.
pub const SMALL: usize = 200;

pub struct Cache;

#[async_trait::async_trait]
impl CacheBackendFactory for Cache {
    fn name(&self) -> &str {
        NAME
    }

    fn declaration(&self) -> BackendDecl {
        BackendDecl {
            schemes: vec![NAME.to_owned()],
            kind_label: NAME.to_owned(),
            ..BackendDecl::default()
        }
    }

    async fn open(&self, _: Arc<dyn BackendContext>, _: OpenRequest) -> anyhow::Result<Opened> {
        Ok(Opened {
            backend: Arc::new(Self),
            remedy: None,
        })
    }
}

#[async_trait::async_trait]
impl CacheBackend for Cache {
    async fn get_to_file(&self, _: &str, _: &Path) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }

    async fn put_from_file(&self, _: &str, _: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    async fn read_small(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(Some(vec![7; SMALL]))
    }

    async fn write_small(&self, _: &str, _: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }

    async fn exists(&self, _: &str) -> anyhow::Result<bool> {
        Ok(true)
    }

    async fn list_names(&self, _: &str) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// Puts the token into [`TOKEN_ENV`].
pub struct Presents;

#[async_trait::async_trait]
impl CredentialPresenter for Presents {
    fn name(&self) -> &str {
        NAME
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl::default()
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let token = req.material.fields.get("token");
        let token = anyhow::Context::context(token, "the credential has no token")?;
        let mut rendered = Rendered::default();
        rendered.env.insert(TOKEN_ENV.to_owned(), token.clone());
        Ok(rendered)
    }
}
