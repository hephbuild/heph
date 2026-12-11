//! A remote cache served by a plugin's backend (D16): the
//! [`CacheBackend`] core's cache code drives, over the backend a registered
//! [`CacheBackendFactory`](hplugin::cache_backend::CacheBackendFactory) opens.
//!
//! Construction stays synchronous and makes no call into the plugin: the
//! backend is opened on the cache's first operation, inside that operation's
//! own request budget and timeout. An open that fails is retried by the next
//! operation; the cache's breaker counts each failure as any other.

use super::cache_backend_registry::RegisteredBackend;
use super::cache_credential::CacheCredentialCell;
use super::remote_cache_credential::ClientMaterial;
use anyhow::Context;
use hplugin::cache_backend::{BackendContext, CacheBackend, OpenRequest};
use hplugin::credential::Material;
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// One cache over a plugin backend, opened on first use.
pub(crate) struct PluginCacheBackend {
    registered: Arc<RegisteredBackend>,
    req: OpenRequest,
    ctx: Arc<dyn BackendContext>,
    opened: tokio::sync::OnceCell<Arc<dyn CacheBackend>>,
    /// Filled from the open's answer: the command that renews what the
    /// backend signs with, shared with the cache's [`ConfiguredCache`].
    ///
    /// [`ConfiguredCache`]: super::remote_cache
    remedy: Arc<OnceLock<String>>,
}

impl PluginCacheBackend {
    pub(crate) fn new(
        registered: Arc<RegisteredBackend>,
        req: OpenRequest,
        credential: Option<Arc<CacheCredentialCell>>,
        remedy: Arc<OnceLock<String>>,
    ) -> Self {
        Self {
            registered,
            req,
            ctx: Arc::new(CellContext(credential)),
            opened: tokio::sync::OnceCell::new(),
            remedy,
        }
    }

    async fn backend(&self) -> anyhow::Result<&Arc<dyn CacheBackend>> {
        self.opened
            .get_or_try_init(|| async {
                let opened = self
                    .registered
                    .factory
                    .open(Arc::clone(&self.ctx), self.req.clone())
                    .await
                    .with_context(|| {
                        format!(
                            "open the cache backend `{}` of plugin {:?}",
                            self.registered.component, self.registered.plugin
                        )
                    })?;
                if let Some(remedy) = opened.remedy {
                    // Only the open that won the cell gets here.
                    self.remedy.get_or_init(|| remedy);
                }
                Ok(opened.backend)
            })
            .await
    }
}

#[async_trait::async_trait]
impl CacheBackend for PluginCacheBackend {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        self.backend().await?.get_to_file(key, dest).await
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        self.backend().await?.put_from_file(key, src).await
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.backend().await?.read_small(key).await
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.backend().await?.write_small(key, bytes).await
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        self.backend().await?.exists(key).await
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.backend().await?.list_names(prefix).await
    }
}

/// What a plugin backend asks of the host: the cache credential's current
/// material, read, and refreshed in place, through the cache's cell.
struct CellContext(Option<Arc<CacheCredentialCell>>);

#[async_trait::async_trait]
impl BackendContext for CellContext {
    async fn material(&self) -> anyhow::Result<Material> {
        let Some(cell) = &self.0 else {
            anyhow::bail!("this cache names no credential");
        };
        let client = cell.material_for_op().await?;
        Ok(material_of(&client))
    }
}

/// The cell's material back in the generic shape a backend reads. Until the
/// cell holds the material itself (stage 5's last step), it holds the client
/// shape its kind check produced; the fields are the material kinds' own
/// names.
fn material_of(client: &ClientMaterial) -> Material {
    let mut fields = std::collections::BTreeMap::new();
    match client {
        ClientMaterial::Aws {
            key_id,
            secret,
            token,
        } => {
            fields.insert("access_key_id".to_owned(), key_id.clone());
            fields.insert("secret_access_key".to_owned(), secret.clone());
            if let Some(token) = token {
                fields.insert("session_token".to_owned(), token.clone());
            }
        }
        ClientMaterial::Bearer(token) => {
            fields.insert("token".to_owned(), token.clone());
        }
        ClientMaterial::Basic { username, password } => {
            fields.insert("username".to_owned(), username.clone());
            fields.insert("password".to_owned(), password.clone());
        }
    }
    Material {
        fields,
        ..Default::default()
    }
}
