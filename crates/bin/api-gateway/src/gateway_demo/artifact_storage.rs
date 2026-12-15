mod bucket;

use std::{sync::Arc, time::Duration};

use db_queries::gateway_requests::artifacts::ArtifactData;
use ids::GatewayRequestId;
use ring::rand::{SecureRandom, SystemRandom};

use super::{archive_blobs::{BAD_OBJECT, IO_ERROR}, artifact_files::FileStore, managed_storage::ManagedStorage, readiness::Readiness};
use bucket::BucketStore;

const PROBE_INTERVAL: Duration = Duration::from_secs(5);
const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(4);

pub(super) struct ArtifactStorage {
    files: Option<Arc<FileStore>>,
    bucket: Option<Arc<BucketStore>>,
    managed: Option<Arc<BucketStore>>,
    pub(super) managed_client: Option<Arc<ManagedStorage>>,
}

impl ArtifactStorage {
    pub(super) fn load() -> anyhow::Result<Option<Self>> {
        let files = FileStore::load()?.map(Arc::new);
        let bucket = BucketStore::load()?.map(Arc::new);
        let managed_client = ManagedStorage::load()?.map(Arc::new);
        let managed = managed_client.as_ref().map(|client| Arc::new(BucketStore::managed(Arc::clone(client))));
        Ok((files.is_some() || bucket.is_some() || managed.is_some())
            .then_some(Self { files, bucket, managed, managed_client }))
    }

    pub(super) fn backend(&self) -> &'static str {
        if self.managed.is_some() {
            "storagecraft"
        } else if self.bucket.is_some() {
            "s3"
        } else {
            "filesystem"
        }
    }

    fn managed_writer(&self) -> Option<&BucketStore> {
        self.managed_client.as_ref().filter(|client| client.writes)?;
        self.managed.as_deref()
    }

    pub(super) async fn write(
        &self,
        pool: &db::PgPool,
        request: &GatewayRequestId,
        payload: Vec<u8>,
    ) -> anyhow::Result<ArtifactData> {
        if let Some(bucket) = self.managed_writer().or(self.bucket.as_deref()) {
            return bucket.write(pool, request, payload).await.map(ArtifactData::Bucket);
        }
        if let Some(files) = &self.files {
            return files.write(pool, request, payload).await.map(ArtifactData::File);
        }
        Ok(ArtifactData::Inline(payload))
    }

    pub(super) async fn read_file(
        &self,
        pool: &db::PgPool,
        request: &GatewayRequestId,
        key: &str,
        size: usize,
    ) -> Result<Vec<u8>, &'static str> {
        self.files.as_ref().ok_or(BAD_OBJECT)?
            .read(pool, request, key, size).await.map_err(|_| BAD_OBJECT)
    }

    pub(super) async fn read_bucket(
        &self,
        pool: &db::PgPool,
        request: &GatewayRequestId,
        key: &str,
        target: &str,
        size: usize,
    ) -> Result<Vec<u8>, &'static str> {
        [self.managed.as_ref(), self.bucket.as_ref()].into_iter().flatten()
            .find(|bucket| bucket.target() == target).ok_or(IO_ERROR)?
            .read(pool, request, key, size).await
    }

    pub(super) fn spawn(self: Arc<Self>, pool: db::PgPool, readiness: Arc<Readiness>, collect: bool) {
        if collect {
            if let Some(files) = &self.files {
                let (files, pool, readiness) = (Arc::clone(files), pool.clone(), Arc::clone(&readiness));
                readiness.tasks().spawn(async move { files.sweep_forever(&pool, &readiness).await });
            }
            for bucket in [&self.bucket, &self.managed].into_iter().flatten() {
                Arc::clone(bucket).spawn_cleanup(pool.clone(), Arc::clone(&readiness));
            }
            if let Some(storage) = &self.managed_client {
                Arc::clone(storage).spawn_cleanup(pool.clone(), Arc::clone(&readiness));
            }
        }
        readiness.tasks().spawn(async move {
            let mut timer = tokio::time::interval(PROBE_INTERVAL);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while readiness.work_tick(&mut timer).await {
                let files_available = match &self.files {
                    Some(files) => files.probe(&pool).await.is_ok(),
                    None => true,
                };
                let check = async |store: &Option<Arc<BucketStore>>| match store {
                    Some(store) => tokio::time::timeout(REMOTE_PROBE_TIMEOUT, store.probe(&pool)).await.unwrap_or(false),
                    None => true,
                };
                let remote = async {
                    let (bucket, managed) = tokio::join!(check(&self.bucket), check(&self.managed));
                    bucket && managed
                };
                let Some(remote_available) = readiness.run_until_shutdown(remote).await else { break };
                readiness.artifact_observed(files_available && remote_available);
            }
        });
    }
}

pub(super) fn generate_key() -> anyhow::Result<String> {
    let mut key = [0u8; 16];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow::anyhow!("could not generate an artifact key"))?;
    Ok(hex::encode(key))
}

pub(super) const OBJECT_SUFFIX: &str = ".tcm";

pub(super) fn name(request: &GatewayRequestId, key: &str) -> String {
    format!("{request}-{key}{OBJECT_SUFFIX}")
}

pub(super) fn valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
