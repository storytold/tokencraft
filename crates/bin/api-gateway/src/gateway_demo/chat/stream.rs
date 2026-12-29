use std::{convert::Infallible, future::Future, sync::Arc, time::Duration};

use axum::http::{HeaderValue, StatusCode};
use axum::response::{
    sse::{Event, KeepAlive, Sse},
    IntoResponse, Response,
};
use db_queries::gateway_requests::chat_streams;
use serde_json::{json, Value};
use tokio::sync::{mpsc, OwnedSemaphorePermit};
use tokio_stream::wrappers::ReceiverStream;

use super::{
    access, anthropic, read_completion, request_headers, requests, require_content, responses, result_expired,
    result_removed, routing_metadata, GatewayCaller, Permission, ScopeQuery,
    supported_finish_reason, wait_for_change, AcceptedRequest, ChatError, ReadAccess, RequestStatus, Usage, Wire,
    X_SHOULD_RETRY,
};
use crate::error::ApiError;
use crate::gateway_demo::chat_input::{ChatDelta, ChatResult};
use crate::gateway_demo::providers::{stream_chunk_purpose, ProviderRuntime};
use crate::gateway_demo::read_capacity;
use crate::state::AppState;
use crate::middleware::key_network;

const WAIT: Duration = Duration::from_secs(45);
const DELIVERY_WAIT: Duration = Duration::from_secs(10);
const DETACH_WRITE_WAIT: Duration = Duration::from_secs(1);
const MAX_POLL_DELAY: Duration = Duration::from_millis(400);
const MAX_QUEUED_POLL_DELAY: Duration = Duration::from_secs(1);
const IDLE_AUTH_INTERVAL: Duration = Duration::from_secs(1);
type Sender = mpsc::Sender<Result<Event, Infallible>>;

// The reader's existing deadline bounds recovery. Keep the cursor and the
// already queued frames in place, including while rechecking authorization.
async fn retry_read<T, Fut>(mut read: impl FnMut() -> Fut) -> Result<T, ChatError>
where
    Fut: Future<Output = Result<T, ChatError>>,
{
    let mut delay = Duration::from_millis(100);
    loop {
        match read().await {
            Err(error) if error.database_interrupted() || error.batch_code() == "database_busy" =>
                wait_for_change(&mut delay, MAX_POLL_DELAY).await,
            result => return result,
        }
    }
}

pub(super) fn response(
    state: AppState,
    runtime: Arc<ProviderRuntime>,
    accepted: AcceptedRequest,
    model: Option<String>,
    read: ReadAccess,
    wire: Wire,
    permit: OwnedSemaphorePermit,
    has_metadata: bool,
    include_routing: bool,
) -> Response {
    let mut response = request_headers(&accepted);
    response.insert(X_SHOULD_RETRY, HeaderValue::from_static("false"));
    response.insert("x-accel-buffering", HeaderValue::from_static("no"));
    let reader = Reader {
        state,
        runtime,
        accepted,
        model,
        read,
        wire,
        has_metadata,
        include_routing,
    };
    let (send, receive) = mpsc::channel(8);
    // A spawned stream must continue applying the verified ingress network.
    tokio::spawn(key_network::with_source(key_network::source(), reader.run(send, permit)));
    (
        response,
        Sse::new(ReceiverStream::new(receive)).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

struct Reader {
    state: AppState,
    runtime: Arc<ProviderRuntime>,
    accepted: AcceptedRequest,
    model: Option<String>,
    read: ReadAccess,
    wire: Wire,
    has_metadata: bool,
    include_routing: bool,
}

impl Reader {
    async fn run(self, send: Sender, permit: OwnedSemaphorePermit) {
        let mut responses_stream = responses::Stream::default();
        let mut anthropic_stream = anthropic::Stream::default();
        let mut delivery = Delivery::new(&send, DELIVERY_WAIT);
        let outcome = tokio::select! {
            result = tokio::time::timeout(
                WAIT, self.pump(&mut delivery, &mut responses_stream, &mut anthropic_stream)
            ) => Some(result),
            _ = send.closed() => None,
        };
        let (error, mut detached) = match outcome {
            None => (None, true),
            Some(_) if send.is_closed() => (None, true),
            Some(_) if delivery.stalled => (
                Some(ChatError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "stream_backpressure",
                    "Stream delivery stalled. Follow Location to poll the accepted request.",
                )),
                true,
            ),
            Some(Err(_)) => (
                Some(ChatError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "request_pending",
                    "The request is still running. Follow Location to poll its status.",
                )),
                true,
            ),
            Some(Ok(Err(error))) => (Some(error), false),
            Some(Ok(Ok(()))) => (None, false),
        };
        if let Some(error) = error {
            let event = match self.wire {
                Wire::Chat { .. } => Event::default().data(error.stream_data()),
                // A batch can reserve sequence numbers for frames that never reached the queue.
                Wire::Responses(_) => responses::Stream::error(error, delivery.queued),
                Wire::Anthropic => error.traced(&self.accepted).anthropic_event(),
            };
            detached |= send
                .send_timeout(Ok(event), Duration::from_secs(1))
                .await
                .is_err();
        }
        drop(send);
        drop(permit);
        if detached {
            self.record_detach().await;
        }
    }

    async fn record_detach(&self) {
        let Ok(_slot) = self.runtime.stream_detach_writes.try_acquire() else {
            return;
        };
        let result = tokio::time::timeout(
            DETACH_WRITE_WAIT,
            chat_streams::record_detach(&self.state.pool, &self.accepted.id),
        )
        .await;
        if let Ok(Err(error)) = result {
            tracing::debug!(sqlstate = ?error.as_database_error().and_then(|error| error.code()),
                "could not record chat stream detachment");
        }
    }

    async fn pump(
        &self,
        delivery: &mut Delivery<'_>,
        responses_stream: &mut responses::Stream,
        anthropic_stream: &mut anthropic::Stream,
    ) -> Result<(), ChatError> {
        let id = &self.accepted.id;
        let scope = self.read.scope();
        let mut after = 0;
        let mut sent_bytes = 0;
        let mut response_started = false;
        let mut item_started = false;
        let mut delay = Duration::from_millis(100);
        let mut queued_delay = delay;
        let wake = self.runtime.stream_wakes.subscribe(id.as_str());
        let mut next_idle_check = tokio::time::Instant::now();
        loop {
            // Subscribe before reading the durable state so a worker update
            // during that read can wake the stream as soon as the read ends.
            let changed = wake.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let batch = retry_read(|| self.read_page(after)).await?;
            let Some(mut page) = batch else {
                wait_for_change(&mut delay, MAX_POLL_DELAY).await;
                continue;
            };
            let exposes_output = page.as_ref().is_none_or(|page| {
                !page.chunks.is_empty() || page.content_removed_at.is_some()
                    || !matches!(page.status, RequestStatus::Queued | RequestStatus::Running)
                    || (!response_started && self.model.is_some() && !matches!(self.wire, Wire::Chat { .. }))
            });
            // If this page emits nothing, the check after reading the terminal
            // result is the one that protects the remaining output.
            let terminal_only = page.as_ref().is_some_and(|page| {
                matches!(page.status, RequestStatus::Succeeded)
                    && page.chunks.is_empty()
                    && page.content_removed_at.is_none()
                    && response_started
                    && (!matches!(self.wire, Wire::Chat { .. }) || item_started)
            });
            // Plain chat can read its final page and completion before one live
            // authorization check. Neither result can become visible before
            // that check, and Delivery rechecks after an output queue wait.
            let completion = if !terminal_only && matches!(self.wire, Wire::Chat { include_usage: false })
                && page.as_ref().is_some_and(|page| page.status == RequestStatus::Succeeded
                    && page.content_removed_at.is_none() && page.chunks.len() < chat_streams::PAGE_SIZE)
            {
                Some(match page.as_mut().and_then(|page| page.plain_completion.take()) {
                    Some(completion) => Ok(completion),
                    None => retry_read(|| self.read_result(false)).await,
                })
            } else {
                None
            };
            if !terminal_only && (exposes_output || tokio::time::Instant::now() >= next_idle_check) {
                let check_content = completion.is_some() || page.as_ref().is_some_and(|page| !page.chunks.is_empty());
                retry_read(|| self.confirm_delivery(check_content)).await?;
                next_idle_check = tokio::time::Instant::now() + IDLE_AUTH_INTERVAL;
            }
            let page = page.ok_or_else(|| ApiError::NotFound("request not found".into()))?;
            if page.content_removed_at.is_some() {
                return Err(result_removed());
            }
            let created = page.created_at.timestamp();
            let model = self.model.as_deref().unwrap_or(&page.model);
            let has_output = !page.chunks.is_empty() || page.status == RequestStatus::Succeeded;
            let lifecycle = match &self.wire {
                Wire::Chat { .. } | Wire::Anthropic => None,
                Wire::Responses(settings) => Some(responses::TextLifecycle {
                    service_tier: None,
                    request: id.as_str(),
                    model,
                    created,
                    settings,
                }),
            };
            if !response_started && (self.model.is_some() || has_output) {
                let sent = if let Some(lifecycle) = lifecycle.as_ref() {
                    let metadata = retry_read(|| self.read.metadata(&self.state, &self.runtime, id, self.has_metadata)).await?;
                    self.emit_all(delivery, responses_stream.created(lifecycle, metadata))
                        .await?
                } else if matches!(self.wire, Wire::Anthropic) {
                    self.emit(delivery, anthropic_stream.start(id.as_str(), model))
                        .await?
                } else {
                    true
                };
                if !sent {
                    return Ok(());
                }
                response_started = true;
            }
            if matches!(self.wire, Wire::Chat { .. })
                && !item_started
                && has_output
            {
                let sent = self
                    .emit_chat(
                        delivery,
                        model,
                        created,
                        json!([choice(json!({"role":"assistant"}), Value::Null)]),
                        None,
                        None,
                    )
                    .await?;
                if !sent {
                    return Ok(());
                }
                item_started = true;
            }
            let more = page.chunks.len() == chat_streams::PAGE_SIZE;
            for chunk in page.chunks {
                let mut delta = self
                    .runtime
                    .payloads
                    .open(
                        id.as_str(),
                        &stream_chunk_purpose(chunk.ordinal),
                        &chunk.payload,
                    )
                    .and_then(ChatDelta::decode)
                    .ok_or_else(stream_unavailable)?;
                if chunk.ordinal != after + 1 {
                    return Err(stream_unavailable());
                }
                after = chunk.ordinal;
                sent_bytes += delta.content.as_ref().map_or(0, String::len);
                let sent = match &lifecycle {
                    Some(lifecycle) => {
                        self.emit_all(delivery, responses_stream.delta(lifecycle, delta))
                            .await?
                    }
                    None if matches!(self.wire, Wire::Anthropic) => {
                        self.emit_all(delivery, anthropic_stream.delta(delta))
                            .await?
                    }
                    None => {
                        let logprobs = delta.logprobs.take();
                        let mut output = choice(json!(delta), Value::Null);
                        if let Some(logprobs) = logprobs {
                            output["logprobs"] = json!(logprobs);
                        }
                        self.emit_chat(
                            delivery,
                            model,
                            created,
                            json!([output]),
                            None,
                            None,
                        )
                        .await?
                    }
                };
                if !sent {
                    return Ok(());
                }
                delay = Duration::from_millis(100);
            }
            if more {
                continue;
            }
            match page.status {
                RequestStatus::Queued => {
                    tokio::select! {
                        _ = changed => {}
                        _ = wait_for_change(&mut queued_delay, MAX_QUEUED_POLL_DELAY) => {}
                    }
                }
                RequestStatus::Running => {
                    tokio::select! {
                        _ = changed => {}
                        _ = wait_for_change(&mut delay, MAX_POLL_DELAY) => {}
                    }
                }
                RequestStatus::Succeeded => {
                    let completion = match completion {
                        Some(completion) => completion?,
                        None => {
                            let include_usage = !matches!(self.wire, Wire::Chat { include_usage: false });
                            let completion = match page.plain_completion {
                                Some(completion) => Ok(completion),
                                None => retry_read(|| self.read_result(include_usage)).await,
                            };
                            retry_read(|| self.confirm_delivery(true)).await?;
                            completion?
                        }
                    };
                    let usage = Usage::from_completion(&completion);
                    let result: ChatResult = requests::decode_provider_result(&self.runtime, id, &completion.payload)?;
                    if result.text.len() != sent_bytes {
                        return Err(stream_unavailable());
                    }
                    let routing = routing_metadata::load(self.include_routing, &self.state, scope, id,
                        routing_metadata::Stage::Terminal).await;
                    if let Some(lifecycle) = &lifecycle {
                        let reason = supported_finish_reason(result.finish_reason.as_deref())?;
                        let completed_at = completion.succeeded_at.timestamp();
                        let metadata = retry_read(|| self.read.metadata(&self.state, &self.runtime, id, self.has_metadata)).await?;
                        let response =
                            lifecycle.terminal(result, reason, completed_at, usage, metadata).with_routing(routing);
                        self.emit_all(delivery, responses_stream.finish(lifecycle, response))
                            .await?;
                        return Ok(());
                    }
                    if matches!(self.wire, Wire::Anthropic) {
                        let reason = supported_finish_reason(result.finish_reason.as_deref())?;
                        let envelope = anthropic::Envelope::terminal(
                            id.as_str(),
                            model,
                            result,
                            reason,
                            usage.map(Usage::token_pair),
                        )?;
                        self.emit_all(delivery, anthropic_stream.finish(envelope))
                            .await?;
                        return Ok(());
                    }
                    if !self
                        .emit_chat(
                            delivery,
                            model,
                            created,
                            json!([choice(json!({}), json!(result.finish_reason))]),
                            None,
                            routing,
                        )
                        .await?
                    {
                        return Ok(());
                    }
                    if matches!(
                        self.wire,
                        Wire::Chat {
                            include_usage: true
                        }
                    ) {
                        if let Some(usage) = usage {
                            if !self
                                .emit_chat(delivery, model, created, json!([]), Some(usage), None)
                                .await?
                            {
                                return Ok(());
                            }
                        }
                    }
                    self.emit(delivery, Event::default().data("[DONE]")).await?;
                    return Ok(());
                }
                RequestStatus::AwaitingReconciliation => return Err(ChatError::new(
                    StatusCode::BAD_GATEWAY,
                    "provider_outcome_unconfirmed",
                    "The provider outcome is unconfirmed. Follow Location to inspect this request.",
                )),
                RequestStatus::Failed => {
                    return Err(ChatError::new(
                        StatusCode::BAD_GATEWAY,
                        "provider_failed",
                        "The provider request failed. Follow Location to inspect this request.",
                    ))
                }
                RequestStatus::Canceled => {
                    return Err(ChatError::new(
                        StatusCode::CONFLICT,
                        "request_canceled",
                        "The request was canceled.",
                    ))
                }
            }
        }
    }

    async fn emit_chat(
        &self,
        delivery: &mut Delivery<'_>,
        model: &str,
        created: i64,
        choices: Value,
        usage: Option<Usage>,
        routing: Option<routing_metadata::InlineRoutingMetadata>,
    ) -> Result<bool, ChatError> {
        let mut payload = json!({
            "id": self.accepted.id, "object": "chat.completion.chunk",
            "created": created, "model": model, "choices": choices
        });
        if matches!(
            self.wire,
            Wire::Chat {
                include_usage: true
            }
        ) {
            payload["usage"] = json!(usage);
        }
        if let Some(routing) = routing {
            payload["tokencraft_metadata"] = json!(routing);
        }
        self.emit(delivery, Event::default().data(payload.to_string()))
            .await
    }

    async fn read_page(&self, after: i16) -> Result<Option<Option<chat_streams::StreamPage>>, ChatError> {
        let scope = self.read.scope();
        let id = &self.accepted.id;
        let prefetch = matches!(self.wire, Wire::Chat { include_usage: false });
        match self.state.gateway_read_pool.as_ref() {
            Some(pool) => Ok(Some(self.runtime.stream_pages.read(pool, scope, id, after, prefetch).await?)),
            None => Ok(read_capacity::chat_read(&self.state.pool, &self.runtime.stream_batch_reads,
                async |connection| chat_streams::read(connection, scope, id, after, prefetch).await,
            ).await.map_err(ApiError::from)?),
        }
    }

    async fn read_result(&self, include_usage: bool) -> Result<chat_streams::CompletedChat, ChatError> {
        let scope = self.read.scope();
        let id = &self.accepted.id;
        match self.state.gateway_read_pool.as_ref() {
            Some(pool) => read_capacity::stream_statement(pool, async |connection| {
                Ok(chat_streams::completed(connection, scope, id, include_usage).await?)
            }).await?.ok_or_else(result_expired),
            None => read_completion(&self.state.pool, &self.runtime.stream_batch_reads, scope, id, include_usage).await,
        }
    }

    async fn confirm_delivery(&self, check_content: bool) -> Result<(), ChatError> {
        let id = &self.accepted.id;
        let scope = self.read.scope();
        if let (Some(pool), Some(hash)) = (&self.state.gateway_read_pool, &self.read.project_key_hash) {
            // Each event still gets a new post-fetch check. Keep the caller's
            // source and scope attached even when sharing a statement.
            let (key, content) = pool
                .delivery_check(hash, key_network::source(), scope, check_content.then_some(id))
                .await?
                .ok_or_else(|| ApiError::Unauthorized("invalid project credential".into()))?;
            key_network::require_allowed(key.source_allowed)?;
            let query = ScopeQuery {
                account_id: Some(scope.account.as_str().to_owned()),
                project_id: Some(scope.project.as_str().to_owned()),
            };
            access::resolve(&self.state, GatewayCaller::Project(key), query, Permission::ReadRequests)
                .await?.confirm_read_scope(scope)?;
            return if check_content { require_content(content) } else { Ok(()) };
        }
        self.read.confirm(&self.state).await?;
        if check_content {
            self.read.confirm_content(&self.state, id).await?;
        }
        Ok(())
    }

    async fn emit(&self, delivery: &mut Delivery<'_>, event: Event) -> Result<bool, ChatError> {
        delivery.emit(event, || retry_read(|| self.confirm_delivery(true))).await
    }

    async fn emit_all(
        &self,
        delivery: &mut Delivery<'_>,
        events: impl IntoIterator<Item = Event>,
    ) -> Result<bool, ChatError> {
        for event in events {
            if !self.emit(delivery, event).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

struct Delivery<'a> {
    send: &'a Sender,
    wait: Duration,
    queued: u64,
    stalled: bool,
}

impl<'a> Delivery<'a> {
    fn new(send: &'a Sender, wait: Duration) -> Self {
        Self {
            send,
            wait,
            queued: 0,
            stalled: false,
        }
    }

    async fn emit<Fut>(
        &mut self,
        event: Event,
        confirm: impl FnOnce() -> Fut,
    ) -> Result<bool, ChatError>
    where
        Fut: Future<Output = Result<(), ChatError>>,
    {
        let permit = match self.send.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Closed(())) => return Ok(false),
            Err(mpsc::error::TrySendError::Full(())) => {
                let permit = match tokio::time::timeout(self.wait, self.send.reserve()).await {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => return Ok(false),
                    Err(_) => {
                        self.stalled = true;
                        return Ok(false);
                    }
                };
                // The permission check for this page predates the queue wait.
                confirm().await?;
                permit
            }
        };
        permit.send(Ok(event));
        self.queued += 1;
        Ok(true)
    }
}

fn choice(delta: Value, finish_reason: Value) -> Value {
    json!({"index": 0, "delta": delta, "finish_reason": finish_reason})
}

fn stream_unavailable() -> ChatError {
    ChatError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "stream_unavailable",
        "Stored stream data is unavailable. Follow Location to inspect this request.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_delivery_queue_times_out_without_dropping_queued_events() {
        let (send, mut receive) = mpsc::channel(1);
        let mut delivery = Delivery::new(&send, Duration::from_millis(5));
        let confirm = || async { panic!("no frame should wait for authorization here") };
        assert!(matches!(
            delivery.emit(Event::default().data("first"), confirm).await,
            Ok(true)
        ));
        assert!(matches!(
            delivery
                .emit(Event::default().data("second"), confirm)
                .await,
            Ok(false)
        ));
        assert!(delivery.stalled);
        assert_eq!(delivery.queued, 1);
        assert!(receive.try_recv().is_ok());
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn a_closed_delivery_queue_is_not_classified_as_stalled() {
        let (send, receive) = mpsc::channel(1);
        drop(receive);
        let mut delivery = Delivery::new(&send, DELIVERY_WAIT);
        let confirm = || async { panic!("a closed queue cannot deliver a frame") };
        assert!(matches!(
            delivery
                .emit(Event::default().data("closed"), confirm)
                .await,
            Ok(false)
        ));
        assert!(!delivery.stalled);
        assert_eq!(delivery.queued, 0);
    }

    #[tokio::test]
    async fn a_waiting_frame_requires_fresh_authorization_before_queueing() {
        let (send, mut receive) = mpsc::channel(1);
        assert!(send.try_send(Ok(Event::default().data("first"))).is_ok());
        let mut delivery = Delivery::new(&send, DELIVERY_WAIT);
        let pending = delivery.emit(Event::default().data("waiting"), || async {
            Err(ApiError::Unauthorized("credential is no longer valid".into()).into())
        });
        let mut pending = std::pin::pin!(pending);
        let waits_for_space = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(pending.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(waits_for_space);
        assert!(receive.try_recv().is_ok());
        assert!(pending.await.is_err());
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
