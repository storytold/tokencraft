use std::{net::IpAddr, sync::Arc, time::Duration};

use anyhow::ensure;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use db_queries::gateway_requests::{artifacts, managed_files};
use reqwest::{header, Client, Method, RequestBuilder, StatusCode, Url};
use tokio::{sync::{OnceCell, Semaphore}, task::JoinSet};

use super::{
    archive_blobs::{BAD_OBJECT, IO_ERROR},
    catalog::digest,
    readiness::Readiness,
};

const ORIGIN: &str = "TOKENCRAFT_MANAGED_STORAGE_ORIGIN";
const SECRET: &str = "TOKENCRAFT_MANAGED_STORAGE_SECRET";
const WRITES: &str = "TOKENCRAFT_MANAGED_STORAGE_WRITES";

pub(super) fn configured() -> bool {
    [ORIGIN, SECRET, WRITES]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

pub(super) struct ManagedStorage {
    origin: Url,
    secret: String,
    target: String,
    client: Client,
    namespace: OnceCell<String>,
    io: Semaphore,
    pub(super) writes: bool,
}

impl ManagedStorage {
    pub(super) fn load() -> anyhow::Result<Option<Self>> {
        let origin = std::env::var(ORIGIN).ok();
        let secret = std::env::var(SECRET).ok();
        let writes = std::env::var(WRITES).ok();
        if origin.is_none() && secret.is_none() && writes.is_none() {
            return Ok(None);
        }
        let origin =
            origin.ok_or_else(|| anyhow::anyhow!("set TOKENCRAFT_MANAGED_STORAGE_ORIGIN"))?;
        let origin =
            Url::parse(&origin).map_err(|_| anyhow::anyhow!("invalid managed storage origin"))?;
        let loopback = origin.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        });
        ensure!(
            origin.host().is_some()
                && (origin.scheme() == "https" || (loopback && origin.scheme() == "http"))
                && origin.username().is_empty()
                && origin.password().is_none()
                && origin.path() == "/"
                && origin.query().is_none()
                && origin.fragment().is_none(),
            "invalid managed storage origin"
        );
        let secret = secret
            .filter(|value| {
                URL_SAFE_NO_PAD
                    .decode(value)
                    .is_ok_and(|bytes| bytes.len() == 32)
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "set TOKENCRAFT_MANAGED_STORAGE_SECRET to a 32-byte base64url secret"
                )
            })?;
        let writes = match writes.as_deref() {
            None | Some("1") => true,
            Some("0") => false,
            _ => anyhow::bail!("set TOKENCRAFT_MANAGED_STORAGE_WRITES to 0 or 1"),
        };
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(30))
            .build()?;
        let target = format!("sc_{}", digest(origin.as_str().as_bytes()));
        Ok(Some(Self {
            origin,
            secret,
            target,
            client,
            namespace: OnceCell::new(),
            io: Semaphore::new(4),
            writes,
        }))
    }

    pub(super) fn target(&self) -> &str {
        &self.target
    }

    async fn request(
        &self,
        pool: &db::PgPool,
        method: Method,
        key: &str,
    ) -> Result<RequestBuilder, &'static str> {
        if !super::artifact_storage::valid_key(key) {
            return Err(BAD_OBJECT);
        }
        let namespace = self
            .namespace
            .get_or_try_init(|| async {
                artifacts::namespace(pool)
                    .await
                    .map(|scope| digest(scope.as_bytes()))
            })
            .await
            .map_err(|_| IO_ERROR)?;
        let mut url = self.origin.clone();
        url.set_path(&format!("/internal/v1/tokencraft-assets/{namespace}/{key}"));
        Ok(self.client.request(method, url).bearer_auth(&self.secret))
    }

    pub(super) async fn write(
        &self,
        pool: &db::PgPool,
        key: &str,
        payload: Vec<u8>,
    ) -> Result<(), &'static str> {
        let _permit = self.io.acquire().await.map_err(|_| IO_ERROR)?;
        self.write_verified(pool, key, payload).await
    }

    async fn write_verified(
        &self,
        pool: &db::PgPool,
        key: &str,
        payload: Vec<u8>,
    ) -> Result<(), &'static str> {
        let size = payload.len();
        let checksum = digest(&payload);
        let response = self
            .request(pool, Method::PUT, key)
            .await?
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(payload)
            .send()
            .await;
        // An interrupted upload can have committed. Confirm the immutable bytes
        // before the caller publishes the reference in PostgreSQL.
        if response.is_ok_and(|result| result.status() == StatusCode::CONFLICT) {
            return Err(BAD_OBJECT);
        }
        let bytes = self.get(pool, key, size).await?.ok_or(IO_ERROR)?;
        if digest(&bytes) != checksum {
            return Err(BAD_OBJECT);
        }
        Ok(())
    }

    pub(super) async fn read(
        &self,
        pool: &db::PgPool,
        key: &str,
        size: usize,
    ) -> Result<Vec<u8>, &'static str> {
        let _permit = self.io.acquire().await.map_err(|_| IO_ERROR)?;
        self.get(pool, key, size).await?.ok_or(IO_ERROR)
    }

    async fn get(
        &self,
        pool: &db::PgPool,
        key: &str,
        size: usize,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        let mut response = self
            .request(pool, Method::GET, key)
            .await?
            .send()
            .await
            .map_err(|_| IO_ERROR)?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::NOT_FOUND => return Ok(None),
            _ => return Err(IO_ERROR),
        }
        if response.content_length() != Some(size as u64) {
            return Err(BAD_OBJECT);
        }
        let mut bytes = Vec::with_capacity(size);
        while let Some(chunk) = response.chunk().await.map_err(|_| IO_ERROR)? {
            if chunk.len() > size - bytes.len() {
                return Err(BAD_OBJECT);
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() == size {
            Ok(Some(bytes))
        } else {
            Err(BAD_OBJECT)
        }
    }

    pub(super) async fn delete(&self, pool: &db::PgPool, key: &str) -> Result<(), &'static str> {
        let _permit = self.io.acquire().await.map_err(|_| IO_ERROR)?;
        let response = self
            .request(pool, Method::DELETE, key)
            .await?
            .send()
            .await
            .map_err(|_| IO_ERROR)?;
        if response.status() == StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(IO_ERROR)
        }
    }

    pub(super) async fn stage(
        &self,
        pool: &db::PgPool,
        payload: Vec<u8>,
    ) -> anyhow::Result<String> {
        let key = super::artifact_storage::generate_key()?;
        managed_files::reserve(pool, &key, self.target()).await?;
        self.write(pool, &key, payload)
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(key)
    }

    pub(super) fn spawn_cleanup(self: Arc<Self>, pool: db::PgPool, readiness: Arc<Readiness>) {
        readiness.tasks().spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(2));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while readiness.work_tick(&mut timer).await {
                // A replacement worker can retry a claimed deletion after its lease.
                let Some(result) = readiness.run_until_shutdown(self.cleanup(&pool)).await else { break };
                if let Err(error) = result {
                    tracing::warn!(sqlstate = ?error.as_database_error().and_then(|e| e.code()), "managed file cleanup deferred");
                }
            }
        });
    }

    async fn cleanup(self: &Arc<Self>, pool: &db::PgPool) -> sqlx::Result<()> {
        let mut deletions = JoinSet::new();
        for key in managed_files::claim_deletions(pool, self.target()).await? {
            let (storage, pool) = (Arc::clone(self), pool.clone());
            deletions.spawn(async move {
                if storage.delete(&pool, &key).await.is_ok() {
                    managed_files::deleted(&pool, &key).await?;
                } else {
                    tracing::warn!("managed file removal deferred");
                }
                Ok::<_, sqlx::Error>(())
            });
        }
        while let Some(result) = deletions.join_next().await {
            match result {
                Ok(Err(error)) => tracing::warn!(sqlstate = ?error.as_database_error().and_then(|e| e.code()),
                    "recording managed file removal deferred"),
                Err(_) => tracing::warn!("managed file cleanup task interrupted"),
                Ok(Ok(())) => {}
            }
        }
        Ok(())
    }

    pub(super) async fn probe(&self, pool: &db::PgPool) -> bool {
        const KEY: &str = "00000000000000000000000000000000";
        const MARKER: &[u8] = b"TokenCraft managed storage v1";
        // A small probe observes the service independently of the busy data lane.
        match self.get(pool, KEY, MARKER.len()).await {
            Ok(Some(payload)) => payload == MARKER,
            Ok(None) => self.write_verified(pool, KEY, MARKER.to_vec()).await.is_ok(),
            Err(_) => false,
        }
    }
}
