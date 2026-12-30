use std::{collections::BTreeMap, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use db_queries::gateway_requests::{chat_recovery, chat_streams};
use reqwest::{StatusCode, header};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::{Value, value::RawValue};
use tokio::{
    sync::{mpsc, Semaphore, SemaphorePermit},
    time::{timeout_at, Instant},
};

use crate::gateway_demo::chat::logprobs::StreamEvidence;
use crate::gateway_demo::chat_input::{
    valid_tool_label, AudioOutput, ChatDelta, ChatParameters, FunctionCall, ImageOutput,
    OutputModality, ToolCall, ToolCallDelta, ToolType,
};
use super::super::payloads::Payloads;
use super::{
    provider_label, response_limit, safe_label, ChatCall, ChatClient, ChatDispatch, ChatInput,
    ChatResult, Completion, Destination, SubmitOutcome, Usage, CHAT_ATTEMPT_CLOSED, CHAT_ATTEMPT_HEADER,
    MAX_MEDIA_RESULT, MAX_RESULT,
};

const MAX_FRAME: usize = 64 * 1024;
const MAX_MEDIA_FRAME: usize = MAX_MEDIA_RESULT + MAX_FRAME;
// Allow space for the typed delta marker and authenticated encryption.
const MAX_ENCRYPTED_DELTA_BYTES: usize = MAX_MEDIA_FRAME + 64;
const MAX_CHUNKS: i16 = 512;
// Stop waiting at the original flush threshold. A slow commit can leave a
// larger backlog already in memory, still bounded by MAX_ENCRYPTED_DELTA_BYTES.
const DELTA_FLUSH_COUNT: usize = 8;
const DELTA_BATCH_SIZE: usize = 2 * DELTA_FLUSH_COUNT;
const DELTA_BATCH_WINDOW: Duration = Duration::from_millis(65);

pub(in crate::gateway_demo::providers) struct StreamSink<'a> {
    pub pool: &'a db::PgPool,
    pub writes: &'a super::super::QueueWrites,
    pub request: &'a str,
    pub trace_id: Option<&'a str>,
    pub lease: DateTime<Utc>,
    pub payloads: &'a Payloads,
}

impl ChatClient {
    pub(in crate::gateway_demo::providers) async fn stream(
        &self,
        model: &str,
        input: ChatInput,
        sink: StreamSink<'_>,
        tenant_key: Option<&header::HeaderValue>,
        attempt: Option<&str>,
    ) -> sqlx::Result<SubmitOutcome> {
        let response = match self
            .send_with_attempt(&ChatCall {
                model,
                input: &input,
                stream: true,
                tenant_key,
                dispatch: Some(ChatDispatch {
                    pool: Some(sink.pool),
                    request_id: sink.request,
                    trace_id: sink.trace_id,
                    lease: sink.lease,
                }),
            }, attempt)
            .await
        {
            Ok(response) => response,
            Err(outcome) => return Ok(outcome),
        };
        if attempt.is_some_and(|expected| response.headers().get(CHAT_ATTEMPT_HEADER)
            .and_then(|value| value.to_str().ok()) != Some(expected)) {
            return Ok(SubmitOutcome::Uncertain("provider_response_unrecognized"));
        }
        self.receive_stream(response, model, &input.parameters, sink, Accumulator::default()).await
    }

    pub(in crate::gateway_demo::providers) async fn replay_stream(
        &self,
        lookup: &chat_recovery::Lookup,
        parameters: &ChatParameters,
        sink: StreamSink<'_>,
    ) -> sqlx::Result<Option<SubmitOutcome>> {
        let Destination::Direct { endpoint, credentials: Some(credentials), tenant_keys: false } = &self.destination
            else { return Ok(None) };
        let attempt = &lookup.attempt;
        if self.receipt_lookup_window().is_none()
            || attempt.len() != 32 || !attempt.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Ok(None);
        }
        let mut replay = endpoint.clone();
        replay.set_path(&format!("/v1/chat/completions/by-attempt/{attempt}"));
        let Ok(response) = self.client.get(replay.clone()).header(header::AUTHORIZATION, credentials.clone())
            .header(header::ACCEPT, "text/event-stream").timeout(Duration::from_secs(10)).send().await
            else { return Ok(None) };
        let matches_attempt = |response: &reqwest::Response| response.headers().get(CHAT_ATTEMPT_HEADER)
            .and_then(|value| value.to_str().ok()) == Some(attempt.as_str());
        match response.status() {
            StatusCode::GONE if matches_attempt(&response) => {
                return Ok(Some(SubmitOutcome::Rejected(CHAT_ATTEMPT_CLOSED)));
            }
            StatusCode::NOT_FOUND => {
                replay.set_path(&format!("/v1/chat/completions/by-attempt/{attempt}/close-if-unaccepted"));
                let closed = self.client.post(replay).header(header::AUTHORIZATION, credentials.clone())
                    .timeout(Duration::from_secs(3)).send().await.is_ok_and(|response|
                        response.status() == StatusCode::NO_CONTENT && matches_attempt(&response));
                return Ok(closed.then_some(SubmitOutcome::Rejected(CHAT_ATTEMPT_CLOSED)));
            }
            StatusCode::OK if matches_attempt(&response) => {}
            _ => return Ok(None),
        }
        let Some(prefix) = chat_recovery::prefix(sink.pool, lookup).await? else { return Ok(None) };
        let state = Accumulator { handle: prefix.handle, replay_prefix: prefix.deltas, ..Default::default() };
        self.receive_stream(response, &lookup.upstream_model, parameters, sink, state).await.map(Some)
    }

    async fn receive_stream(
        &self,
        response: reqwest::Response,
        model: &str,
        parameters: &ChatParameters,
        sink: StreamSink<'_>,
        mut state: Accumulator,
    ) -> sqlx::Result<SubmitOutcome> {
        let is_sse = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"));
        if !is_sse {
            return Ok(SubmitOutcome::Uncertain("provider_response_unrecognized"));
        }

        let memory = Semaphore::new(MAX_ENCRYPTED_DELTA_BYTES);
        let (sender, receiver) = mpsc::channel(DELTA_BATCH_SIZE);
        let (complete, saved) = {
            let read = state.read_frames(response, &sink, parameters, model, sender, &memory);
            let write = persist_deltas(&sink, receiver);
            tokio::pin!(read, write);
            // A lost lease stops provider reads. Otherwise drain the queue
            // before recording either completion or an interrupted stream.
            tokio::select! {
                saved = &mut write => {
                    let saved = saved?;
                    (saved && read.await, saved)
                }
                done = &mut read => (done, write.await?),
            }
        };
        if !saved {
            return Ok(SubmitOutcome::Uncertain("provider_stream_interrupted"));
        }
        let matched_prefix = state.ordinal as usize >= state.replay_prefix.len();
        Ok(state.outcome(complete && matched_prefix, parameters, self.reports_billed_usd, model))
    }
}

struct PendingDelta<'a> {
    ordinal: i16,
    payload: Vec<u8>,
    handle: String,
    _memory: SemaphorePermit<'a>,
}

async fn collect_deltas<'a>(
    first: PendingDelta<'a>,
    receiver: &mut mpsc::Receiver<PendingDelta<'a>>,
    batch: &mut Vec<PendingDelta<'a>>,
) {
    let first_output = first.ordinal == 1;
    batch.push(first);
    // Flush the first output immediately, including frames already in the
    // channel. Only later batches may wait for the flush threshold.
    if !first_output {
        let deadline = Instant::now() + DELTA_BATCH_WINDOW;
        while batch.len() < DELTA_FLUSH_COUNT {
            let Ok(Some(delta)) = timeout_at(deadline, receiver.recv()).await else {
                return;
            };
            batch.push(delta);
        }
    }
    // Never wait for extra frames. Preserve the original send order, handles
    // and ciphertext for the lease-checked append and any retries.
    while batch.len() < DELTA_BATCH_SIZE {
        let Ok(delta) = receiver.try_recv() else { break };
        batch.push(delta);
    }
}

async fn persist_deltas(
    sink: &StreamSink<'_>,
    mut receiver: mpsc::Receiver<PendingDelta<'_>>,
) -> sqlx::Result<bool> {
    let mut batch = Vec::with_capacity(DELTA_BATCH_SIZE);
    while let Some(first) = receiver.recv().await {
        let ordinal = first.ordinal;
        collect_deltas(first, &mut receiver, &mut batch).await;
        let payloads: Vec<_> = batch.iter().map(|delta| delta.payload.as_slice()).collect();
        if !super::super::retry::store(sink.lease, || async {
            // Keep the checkout local to a single completed statement. A false
            // result can represent a rejected replay, so never hand it on.
            let mut turn = sink.writes.acquire().await?;
            let saved = chat_streams::append_batch(
                turn.as_mut(), sink.request, sink.lease, ordinal, &payloads, &batch[0].handle,
            ).await?;
            if saved {
                sink.writes.release(turn);
            }
            Ok(saved)
        }).await? {
            return Ok(false);
        }
        batch.clear();
    }
    Ok(true)
}

impl Accumulator {
    async fn read_frames<'a>(
        &mut self,
        mut response: reqwest::Response,
        sink: &StreamSink<'_>,
        parameters: &ChatParameters,
        model: &str,
        sender: mpsc::Sender<PendingDelta<'a>>,
        memory: &'a Semaphore,
    ) -> bool {
        let mut buffer = Vec::new();
        let mut data = Vec::new();
        let mut received = 0;
        let mut first_line = true;
        let mut skip_lf = false;
        let max_body = response_limit(parameters);
        let max_frame = if max_body > super::DEFAULT_MAX_BODY { MAX_MEDIA_FRAME } else { MAX_FRAME };
        while let Ok(Some(chunk)) = response.chunk().await {
            received += chunk.len();
            if received > max_body {
                break;
            }
            buffer.extend_from_slice(&chunk);
            let mut remaining = buffer.as_slice();
            while let Some(mut line) = next_line(&mut remaining, &mut skip_lf) {
                if first_line {
                    line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
                    first_line = false;
                }
                if line.is_empty() && !data.is_empty() {
                    if data == b"[DONE]" {
                        return true;
                    }
                    if !self.accept(&data, sink, parameters, model, &sender, memory).await {
                        return false;
                    }
                    data.clear();
                } else if let Some(field) = line.strip_prefix(b"data:") {
                    if !data.is_empty() {
                        data.push(b'\n');
                    }
                    data.extend_from_slice(field.strip_prefix(b" ").unwrap_or(field));
                    if data.len() > max_frame {
                        return false;
                    }
                }
            }
            let consumed = buffer.len() - remaining.len();
            buffer.drain(..consumed);
            if buffer.len() > max_frame {
                break;
            }
        }
        false
    }
}

fn next_line<'a>(input: &mut &'a [u8], skip_lf: &mut bool) -> Option<&'a [u8]> {
    // A CR ends the line immediately. Its optional LF can arrive in the next chunk.
    if !input.is_empty() && std::mem::take(skip_lf) {
        *input = input.strip_prefix(b"\n").unwrap_or(*input);
    }
    let bytes = *input;
    let end = bytes.iter().position(|byte| matches!(*byte, b'\r' | b'\n'))?;
    *skip_lf = bytes[end] == b'\r';
    *input = &bytes[end + 1..];
    Some(&bytes[..end])
}

#[derive(Deserialize)]
struct Frame {
    id: String,
    model: Option<String>,
    provider: Option<Value>,
    choices: Vec<Choice>,
    usage: Option<Usage>,
    error: Option<IgnoredAny>,
}

impl Frame {
    fn is_usage_footer(&self, finished: Option<&str>) -> bool {
        if finished.is_none() || self.error.is_some() || self.usage.is_none() {
            return false;
        }
        // Some compatible endpoints repeat the finish marker in their usage footer.
        match self.choices.as_slice() {
            [] => true,
            [choice] => {
                let delta = &choice.delta.chat;
                choice.index == 0
                    && choice.finish_reason.as_deref() == finished
                    && choice.delta.function_call.is_none()
                    && delta.content.as_deref().is_none_or(str::is_empty)
                    && delta.tool_calls.is_empty()
                    && delta.images.is_empty()
                    && delta.audio.is_none()
            }
            _ => false,
        }
    }
}

#[derive(Deserialize)]
struct Choice {
    index: u8,
    #[serde(default)]
    delta: Delta,
    finish_reason: Option<String>,
    logprobs: Option<Box<RawValue>>,
}

#[derive(Default, Deserialize)]
struct Delta {
    #[serde(flatten)]
    chat: ChatDelta,
    function_call: Option<IgnoredAny>,
    #[serde(rename = "logprobs")]
    _untrusted_logprobs: Option<IgnoredAny>,
}

#[derive(Default)]
struct PendingToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl PendingToolCall {
    fn append(&mut self, delta: &ToolCallDelta) -> bool {
        if let Some(id) = &delta.id {
            if !valid_tool_label(id) || self.id.as_ref().is_some_and(|prior| prior != id) {
                return false;
            }
            self.id.get_or_insert_with(|| id.clone());
        }
        if let Some(function) = &delta.function {
            if let Some(name) = &function.name {
                if !valid_tool_label(name) || self.name.as_ref().is_some_and(|prior| prior != name) {
                    return false;
                }
                self.name.get_or_insert_with(|| name.clone());
            }
            if let Some(arguments) = &function.arguments {
                if self.arguments.len() + arguments.len() > 16 * 1024 {
                    return false;
                }
                self.arguments.push_str(arguments);
            }
        }
        true
    }

    fn finish(self) -> Option<ToolCall> {
        Some(ToolCall {
            id: self.id?,
            kind: ToolType::Function,
            function: FunctionCall { name: self.name?, arguments: self.arguments },
        })
    }
}

#[derive(Default)]
struct Accumulator {
    handle: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    finish_reason: Option<String>,
    text: String,
    tools: BTreeMap<u8, PendingToolCall>,
    images: Vec<ImageOutput>,
    audio: Option<AudioOutput>,
    audio_bytes: Vec<u8>,
    usage: Usage,
    billed_usd_nanos: Option<i64>,
    cost_conflict: bool,
    ordinal: i16,
    replay_prefix: Vec<Vec<u8>>,
    logprobs: StreamEvidence,
}

impl Accumulator {
    async fn accept<'a>(
        &mut self,
        data: &[u8],
        sink: &StreamSink<'_>,
        parameters: &ChatParameters,
        upstream_model: &str,
        sender: &mpsc::Sender<PendingDelta<'a>>,
        memory: &'a Semaphore,
    ) -> bool {
        let Ok(frame) = serde_json::from_slice::<Frame>(data) else {
            return false;
        };
        let usage_footer = frame.is_usage_footer(self.finish_reason.as_deref());
        let Some(handle) = safe_label(frame.id, 160) else {
            return false;
        };
        if self
            .handle
            .as_ref()
            .is_some_and(|existing| existing != &handle)
        {
            return false;
        }
        self.handle.get_or_insert(handle);
        self.model = frame
            .model
            .and_then(|value| safe_label(value, 160))
            .or(self.model.take());
        if let Some(provider) = provider_label(frame.provider.as_ref().and_then(Value::as_str)) {
            self.provider = Some(provider.to_owned());
        }
        if let Some(mut usage) = frame.usage {
            if usage_footer && usage.cost.is_some() {
                match usage.billed_usd_nanos() {
                    Some(amount) if self.billed_usd_nanos.is_none_or(|previous| previous == amount) =>
                        self.billed_usd_nanos = Some(amount),
                    _ => self.cost_conflict = true,
                }
            }
            if self.finish_reason.is_none() && !frame.choices.iter().any(|choice| choice.finish_reason.is_some()) {
                usage.completion_tokens_details = None;
            }
            self.usage = usage;
        }
        if frame.error.is_some() {
            return false;
        }
        if usage_footer {
            return true;
        }
        if frame.choices.len() != 1 {
            return frame.choices.is_empty();
        };
        let choice = frame.choices.into_iter().next().expect("exactly one provider choice");
        if self.finish_reason.is_some()
            || choice.index != 0
            || choice.delta.function_call.is_some()
        {
            return false;
        }
        let mut delta = choice.delta.chat;
        if parameters.logprobs {
            let raw = choice.logprobs.as_deref().filter(|_| self.model.as_deref() == Some(upstream_model)
                && delta.tool_calls.is_empty() && delta.images.is_empty() && delta.audio.is_none());
            delta.logprobs = self.logprobs.append(raw, parameters.top_logprobs,
                delta.content.as_ref().is_some_and(|text| !text.is_empty()));
        }
        let content = delta.content.as_deref().unwrap_or_default();
        if !content.is_empty() || !delta.tool_calls.is_empty() || !delta.images.is_empty() || delta.audio.is_some()
            || delta.logprobs.is_some()
        {
            if self.text.len() + content.len() > MAX_RESULT || self.ordinal == MAX_CHUNKS
                || delta.tool_calls.len() > 16
            {
                return false;
            }
            for tool in &delta.tool_calls {
                if tool.index >= 16 || (parameters.parallel_tool_calls == Some(false) && tool.index != 0)
                    || tool.function.as_ref().and_then(|function| function.name.as_deref())
                        .is_some_and(|name| !parameters.allows_tool(name))
                    || !self.tools.entry(tool.index).or_default().append(tool)
                {
                    return false;
                }
            }
            if !delta.images.is_empty() {
                if !parameters.modalities.contains(&OutputModality::Image)
                    || self.images.len() + delta.images.len() > 8
                    || delta.images.iter().any(|image| !image.valid(MAX_MEDIA_RESULT))
                {
                    return false;
                }
                self.images.extend(delta.images.iter().cloned());
            }
            if let Some(audio) = &delta.audio {
                if !parameters.modalities.contains(&OutputModality::Audio)
                    || !self.audio.get_or_insert_with(AudioOutput::default).append_metadata(audio)
                {
                    return false;
                }
                if let Some(fragment) = &audio.data {
                    let Ok(decoded) = STANDARD.decode(fragment) else {
                        return false;
                    };
                    if self.audio_bytes.len() + decoded.len() > MAX_MEDIA_RESULT * 3 / 4 {
                        return false;
                    }
                    self.audio_bytes.extend_from_slice(&decoded);
                }
            }
            let ordinal = self.ordinal + 1;
            let Some(encoded) = delta.encode() else { return false };
            let field = purpose(ordinal);
            if let Some(saved) = self.replay_prefix.get(ordinal as usize - 1) {
                // Compare the original delta before advancing to unsaved frames.
                if sink.payloads.open(sink.request, &field, saved).as_deref() != Some(encoded.as_slice()) {
                    return false;
                }
            } else {
                let Some(payload) = sink.payloads.seal(sink.request, &field, encoded) else { return false };
                if payload.len() > MAX_ENCRYPTED_DELTA_BYTES {
                    return false;
                }
                let Ok(permit) = memory.acquire_many(payload.len() as u32).await else { return false };
                let pending = PendingDelta {
                    ordinal,
                    payload,
                    handle: self.handle.clone().expect("validated upstream handle"),
                    _memory: permit,
                };
                if sender.send(pending).await.is_err() {
                    return false;
                }
            }
            self.ordinal = ordinal;
            self.text.push_str(content);
        }
        if let Some(reason) = choice.finish_reason.as_deref() {
            if !matches!(reason, "stop" | "length" | "content_filter" | "tool_calls") {
                return false;
            }
            self.finish_reason = Some(reason.into());
        }
        true
    }

    fn outcome(mut self, done: bool, parameters: &ChatParameters, reports_billed_usd: bool, model: &str) -> SubmitOutcome {
        let Some(handle) = self.handle else {
            return SubmitOutcome::Uncertain("provider_stream_interrupted");
        };
        let tool_finished = self.finish_reason.as_deref() == Some("tool_calls");
        let has_tools = !self.tools.is_empty();
        let tools = self.tools.into_iter().enumerate().map(|(expected, (index, tool))| {
            (expected == usize::from(index)).then(|| tool.finish()).flatten()
        }).collect::<Option<Vec<_>>>();
        if let Some(audio) = &mut self.audio {
            audio.data = Some(STANDARD.encode(&self.audio_bytes));
        }
        let finished = done && self.finish_reason.is_some()
            && tool_finished == has_tools
            && tools.is_some()
            && self.audio.as_ref().is_none_or(|audio| audio.valid(
                parameters.audio.as_ref().map(|options| options.format), MAX_MEDIA_RESULT,
            ));
        let cost_usd_nanos = self.billed_usd_nanos.filter(|_| reports_billed_usd && !self.cost_conflict
            && self.model.as_deref() == Some(model));
        let (cached_input_tokens, cache_write_input_tokens) = self.usage.prompt_cache();
        let logprobs = (finished && self.model.as_deref() == Some(model)).then(|| self.logprobs.finish()).flatten();
        let completion = Completion {
            response_healing: None,
            tool_quality: None,
            result: ChatResult {
                text: self.text,
                finish_reason: self.finish_reason,
                citations: Vec::new(),
                tool_calls: tools.unwrap_or_default(),
                images: self.images,
                audio: self.audio,
                logprobs,
            },
            handle,
            model: self.model,
            provider: self.provider,
            input_tokens: self.usage.prompt_tokens.filter(|value| *value >= 0),
            output_tokens: self.usage.completion_tokens.filter(|value| *value >= 0),
            reasoning_tokens: finished.then(|| self.usage.reasoning_tokens()).flatten(),
            cached_input_tokens,
            cache_write_input_tokens,
            cost_usd_nanos,
        };
        if finished {
            completion.settle(parameters, false, model, SubmitOutcome::Interrupted)
        } else {
            SubmitOutcome::Interrupted(completion)
        }
    }
}

pub(in crate::gateway_demo) fn purpose(ordinal: i16) -> String {
    format!("stream/{ordinal}")
}

#[cfg(test)]
mod tests {
    use super::{next_line, Frame};
    use serde_json::json;

    #[tokio::test]
    async fn stream_drains_buffered_frames_without_waiting_past_the_flush_count() {
        use super::{collect_deltas, mpsc, PendingDelta, Semaphore, DELTA_BATCH_SIZE, DELTA_FLUSH_COUNT};

        let budget = Semaphore::new(DELTA_BATCH_SIZE + 1);
        for (start, queued, expected) in [
            (1, 0, 1),
            (1, 11, 12),
            (1, DELTA_BATCH_SIZE, DELTA_BATCH_SIZE),
            (2, DELTA_FLUSH_COUNT - 1, DELTA_FLUSH_COUNT),
            (2, 10, 11),
            (2, DELTA_BATCH_SIZE, DELTA_BATCH_SIZE),
        ] {
            let make = |ordinal: i16| PendingDelta {
                ordinal, payload: vec![ordinal as u8], handle: "stream".into(),
                _memory: budget.try_acquire().unwrap(),
            };
            let (tx, mut rx) = mpsc::channel(DELTA_BATCH_SIZE);
            for i in 1..=queued {
                tx.try_send(make(start + i as i16)).unwrap();
            }
            let mut batch = Vec::new();
            tokio::select! {
                biased;
                () = collect_deltas(make(start), &mut rx, &mut batch) => {}
                () = std::future::ready(()) => panic!("waited for another frame"),
            }
            assert_eq!(batch.len(), expected);
            for (i, delta) in batch.iter().enumerate() {
                assert_eq!(delta.ordinal, start + i as i16);
                assert_eq!(delta.payload, [delta.ordinal as u8]);
            }
            assert_eq!(rx.len(), 1 + queued - expected);
            assert_eq!(budget.available_permits(), DELTA_BATCH_SIZE - queued);
        }
        assert_eq!(budget.available_permits(), DELTA_BATCH_SIZE + 1);
    }

    #[test]
    fn accepts_only_a_matching_empty_finish_marker_in_a_usage_footer() {
        let mut footer = json!({
            "id": "fixture-stream",
            "choices": [{"index": 0, "finish_reason": "stop", "delta": {"role": "assistant", "content": null}}],
            "usage": {"prompt_tokens": 8, "completion_tokens": 3},
        });
        let accepts = |value, finish| {
            serde_json::from_value::<Frame>(value).unwrap().is_usage_footer(finish)
        };
        assert!(accepts(footer.clone(), Some("stop")));
        assert!(!accepts(footer.clone(), Some("length")));
        assert!(!accepts(footer.clone(), None));
        footer["choices"][0]["delta"]["content"] = json!("extra text");
        assert!(!accepts(footer.clone(), Some("stop")));
        footer["choices"] = json!([]);
        assert!(accepts(footer.clone(), Some("stop")));
        footer["error"] = json!({"message": "fixture"});
        assert!(!accepts(footer, Some("stop")));
    }


    #[test]
    fn accepts_cr_lf_and_crlf_split_across_chunks() {
        let mut skip_lf = false;
        let mut first = b"data: one\r".as_slice();
        assert_eq!(next_line(&mut first, &mut skip_lf), Some(b"data: one".as_slice()));
        assert_eq!(next_line(&mut first, &mut skip_lf), None);

        let mut second = b"\n\rdata: two\n\ndata: partial".as_slice();
        assert_eq!(next_line(&mut second, &mut skip_lf), Some(b"".as_slice()));
        assert_eq!(next_line(&mut second, &mut skip_lf), Some(b"data: two".as_slice()));
        assert_eq!(next_line(&mut second, &mut skip_lf), Some(b"".as_slice()));
        assert_eq!(next_line(&mut second, &mut skip_lf), None);
        assert_eq!(second, b"data: partial");
    }
}
