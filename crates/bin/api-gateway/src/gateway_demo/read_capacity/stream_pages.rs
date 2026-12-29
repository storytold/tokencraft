use std::sync::Arc;

use db_queries::gateway_requests::{
    chat_streams::{self, StreamPage, StreamRead},
    RequestScope,
};
use ids::{AccountId, GatewayProjectId, GatewayRequestId};
use tokio::sync::{mpsc, oneshot, Mutex, OnceCell};

use super::{stream_statement, SCOPED_QUEUE_WAIT, SCOPED_READ_WAIT};
use crate::error::{ApiError, ApiResult};

const PAGE_QUEUE_SIZE: usize = 128;
const PAGES_PER_STATEMENT: usize = 8;
// Leave a reserved stream permit available for live delivery authorization.
const PAGE_READERS: usize = 2;

#[derive(Default)]
pub(in crate::gateway_demo) struct StreamPages {
    queue: OnceCell<mpsc::Sender<PendingPage>>,
}

struct PendingPage {
    account: AccountId,
    project: GatewayProjectId,
    client_ref: Option<String>,
    request: GatewayRequestId,
    after: i16,
    prefetch_plain_completion: bool,
    reply: oneshot::Sender<Result<Option<StreamPage>, ReadFailure>>,
}

#[derive(Clone, Copy)]
enum ReadFailure {
    Busy,
    Unavailable,
    Internal,
}

impl From<ReadFailure> for ApiError {
    fn from(error: ReadFailure) -> Self {
        match error {
            ReadFailure::Busy => Self::DatabaseBusy,
            ReadFailure::Unavailable => Self::DatabaseUnavailable,
            ReadFailure::Internal => Self::Internal("chat stream page read failed".into()),
        }
    }
}

impl StreamPages {
    pub(in crate::gateway_demo) async fn read(
        &self,
        pool: &db::PgPool,
        scope: RequestScope<'_>,
        request: &GatewayRequestId,
        after: i16,
        prefetch_plain_completion: bool,
    ) -> ApiResult<Option<StreamPage>> {
        let queue = self.queue.get_or_init(|| async {
            let (send, recv) = mpsc::channel(PAGE_QUEUE_SIZE);
            let recv = Arc::new(Mutex::new(recv));
            for _ in 0..PAGE_READERS {
                tokio::spawn(read_pages(pool.clone(), Arc::clone(&recv)));
            }
            send
        }).await;
        let (reply, result) = oneshot::channel();
        queue.try_send(PendingPage {
            account: scope.account.clone(),
            project: scope.project.clone(),
            client_ref: scope.client_ref.map(str::to_owned),
            request: request.clone(),
            after,
            prefetch_plain_completion,
            reply,
        }).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => ApiError::DatabaseBusy,
            mpsc::error::TrySendError::Closed(_) => ApiError::DatabaseUnavailable,
        })?;
        tokio::time::timeout(SCOPED_QUEUE_WAIT + SCOPED_READ_WAIT, result)
            .await.map_err(|_| ApiError::DatabaseBusy)?
            .map_err(|_| ApiError::DatabaseUnavailable)?
            .map_err(ApiError::from)
    }
}

async fn read_pages(pool: db::PgPool, queue: Arc<Mutex<mpsc::Receiver<PendingPage>>>) {
    loop {
        let mut pending = Vec::with_capacity(PAGES_PER_STATEMENT);
        {
            let mut queue = queue.lock().await;
            let Some(first) = queue.recv().await else { return };
            pending.push(first);
            // Use work that is already queued, without delaying the first poll.
            while pending.len() < PAGES_PER_STATEMENT {
                let Ok(next) = queue.try_recv() else { break };
                pending.push(next);
            }
        }
        pending.retain(|read| !read.reply.is_closed());
        if pending.is_empty() {
            continue;
        }
        let reads: Vec<_> = pending.iter().map(|read| StreamRead {
            scope: RequestScope {
                account: &read.account,
                project: &read.project,
                client_ref: read.client_ref.as_deref(),
            },
            request: &read.request,
            after: read.after,
            prefetch_plain_completion: read.prefetch_plain_completion,
        }).collect();
        let pages = stream_statement(&pool, async |connection| {
            Ok(chat_streams::read_pages(connection, &reads).await?)
        }).await;
        match pages {
            Ok(pages) => {
                for (read, page) in pending.into_iter().zip(pages) {
                    let _ = read.reply.send(Ok(page));
                }
            }
            Err(error) => {
                let failure = match error {
                    ApiError::DatabaseBusy | ApiError::DatabaseWait(_) => ReadFailure::Busy,
                    ApiError::DatabaseUnavailable => ReadFailure::Unavailable,
                    _ => ReadFailure::Internal,
                };
                for read in pending {
                    let _ = read.reply.send(Err(failure));
                }
            }
        }
    }
}
