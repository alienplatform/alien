//! Loss-aware translation between the three public inference protocols.
//!
//! Translation is deliberately JSON-to-JSON. Provider schemas evolve faster than this
//! runtime, and preserving unknown fields on a native fast path is important. Cross-
//! protocol requests, however, accept only fields whose meaning can be represented by
//! the destination protocol. Unsupported stateful or provider-specific features fail
//! before credentials are resolved or an upstream request is made. Hints that change
//! nothing in the answer the client reads (a cache key, client tags, a reasoning
//! summary on a request with no reasoning effort) are dropped instead.

use alien_core::ai_catalog::{ClientApi, ProviderApi};
use alien_error::{AlienError, Context, IntoAlienError};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{ErrorData, Result};
use crate::usage::AiTokenUsage;

// OpenAI leaves its output ceiling optional, while Anthropic requires one.
// Use a bounded portable default rather than making valid OpenAI requests fail.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireProtocol {
    ChatCompletions,
    Responses,
    Messages,
}

impl From<ClientApi> for WireProtocol {
    fn from(value: ClientApi) -> Self {
        match value {
            ClientApi::OpenAiChatCompletions => Self::ChatCompletions,
            ClientApi::OpenAiResponses => Self::Responses,
            ClientApi::AnthropicMessages => Self::Messages,
        }
    }
}

impl From<ProviderApi> for WireProtocol {
    fn from(value: ProviderApi) -> Self {
        match value {
            ProviderApi::OpenAi => Self::ChatCompletions,
            ProviderApi::OpenAiResponses => Self::Responses,
            ProviderApi::Anthropic => Self::Messages,
        }
    }
}

impl WireProtocol {
    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/v1/chat/completions",
            Self::Responses => "/v1/responses",
            Self::Messages => "/v1/messages",
        }
    }
}

fn invalid(message: impl Into<String>) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::InvalidRequest {
        message: message.into(),
    })
}

fn object(value: Value, context: &str) -> Result<Map<String, Value>> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| invalid(format!("{context} must be a JSON object")))
}

fn reject_fields(
    obj: &Map<String, Value>,
    fields: &[&str],
    destination: WireProtocol,
) -> Result<()> {
    if let Some(field) = fields.iter().find(|field| obj.contains_key(**field)) {
        return Err(invalid(format!(
            "`{field}` cannot be represented by {}; use a model with a native {} endpoint or remove that field",
            destination.path(),
            destination.path()
        )));
    }
    Ok(())
}

fn reject_non_default(
    obj: &Map<String, Value>,
    field: &str,
    accepted: impl FnOnce(&Value) -> bool,
    destination: WireProtocol,
) -> Result<()> {
    if obj.get(field).is_some_and(|value| !accepted(value)) {
        return Err(invalid(format!(
            "`{field}` cannot be represented by {}; use a model with a native {} endpoint or remove that field",
            destination.path(),
            destination.path()
        )));
    }
    Ok(())
}

pub(crate) fn translate_request(
    payload: Value,
    source: WireProtocol,
    destination: WireProtocol,
) -> Result<Value> {
    if source == destination {
        return Ok(payload);
    }
    let chat = match source {
        WireProtocol::ChatCompletions => payload,
        WireProtocol::Responses => responses_request_to_chat(payload)?,
        WireProtocol::Messages => messages_request_to_chat(payload)?,
    };
    match destination {
        WireProtocol::ChatCompletions => Ok(chat),
        WireProtocol::Responses => chat_request_to_responses(chat),
        WireProtocol::Messages => chat_request_to_messages(chat),
    }
}

pub(crate) fn translate_response(
    payload: Value,
    source: WireProtocol,
    destination: WireProtocol,
    requested_model: &str,
) -> Result<Value> {
    if source == destination {
        return Ok(payload);
    }
    let responses_stop = payload
        .get("stop_reason")
        .and_then(Value::as_str)
        .and_then(messages_stop_for_responses)
        .filter(|_| source == WireProtocol::Messages && destination == WireProtocol::Responses);
    // A Messages answer is cut in its last content block, which may be text after a
    // complete tool call; the Chat message it becomes keeps text and calls apart.
    let text_cut_last = (source == WireProtocol::Messages).then(|| {
        payload
            .get("content")
            .and_then(Value::as_array)
            .and_then(|blocks| {
                blocks.iter().rev().find(|block| {
                    !matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                })
            })
            .and_then(|block| block.get("type"))
            .and_then(Value::as_str)
            == Some("text")
    });
    let mut chat = match source {
        WireProtocol::ChatCompletions => payload,
        WireProtocol::Responses => responses_response_to_chat(payload, requested_model)?,
        WireProtocol::Messages => messages_response_to_chat(payload, requested_model)?,
    };
    if let (Some(finish_reason), Some(choice)) = (responses_stop, chat.pointer_mut("/choices/0")) {
        choice["finish_reason"] = json!(finish_reason);
    }
    match destination {
        WireProtocol::ChatCompletions => Ok(chat),
        WireProtocol::Responses => chat_response_to_responses(chat, requested_model, text_cut_last),
        WireProtocol::Messages => chat_response_to_messages(chat, requested_model),
    }
}

/// Stateful SSE translator. It accepts arbitrarily split transport chunks and
/// emits only complete downstream events; no JSON event is parsed until its SSE
/// frame terminator arrives.
pub(crate) struct SseTranslator {
    source: WireProtocol,
    destination: WireProtocol,
    requested_model: String,
    buffer: Vec<u8>,
    /// The stream's opening event (`response.created` or `message_start`) is in the
    /// output the current call returns, or an earlier call returned it.
    started: bool,
    text_block_started: bool,
    response_id: Value,
    output_items: Vec<OutputItem>,
    /// The item the latest delta went to, which is the one an output limit, content
    /// filter or refusal cuts short.
    last_item: Option<usize>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    /// The `finish_reason` of an answer whose end the client has not been sent yet.
    finish_reason: Option<String>,
    /// The Responses `error.code` for a provider error the stream is failing on.
    failure_code: Option<&'static str>,
    /// An earlier call returned the stream's opening event, so the client has it.
    created_sent: bool,
    /// Whether the Responses client has been sent the response's last event. After it
    /// the rest of the provider's stream is ignored.
    end: ResponseEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseEnd {
    Open,
    /// `response.completed` or `response.incomplete` was sent.
    Finished,
    /// `response.failed` was sent.
    Failed,
}

/// A Responses output item a translated stream is still building, at its `output_index`.
enum OutputItem {
    Message {
        id: String,
        text: String,
    },
    FunctionCall {
        /// The `tool_calls[].index` of the deltas that built this call, recorded from the
        /// first delta that carries one. A delta without an id continues the newest call
        /// recorded at its index.
        chat_index: Option<u64>,
        call_id: String,
        name: String,
        arguments: String,
    },
}

/// The data of one provider SSE frame: a JSON event, or the Chat `[DONE]`.
enum FrameData {
    Event(Value),
    Done,
}

/// The data of one SSE frame, or `None` when it carries none.
fn parse_frame(frame: &[u8]) -> Result<Option<FrameData>> {
    let text =
        std::str::from_utf8(frame)
            .into_alien_error()
            .context(ErrorData::UpstreamFailed {
                message: "provider stream contains invalid UTF-8".to_string(),
            })?;
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        return Ok(None);
    }
    if data == "[DONE]" {
        return Ok(Some(FrameData::Done));
    }
    serde_json::from_str(&data)
        .map(|event| Some(FrameData::Event(event)))
        .into_alien_error()
        .context(ErrorData::UpstreamFailed {
            message: "provider stream contains an invalid JSON event".to_string(),
        })
}

/// The Responses `error.code` for a provider's mid-stream error, read from its `type`
/// or `code`. An overload is a `server_error`: Codex retries that, while for
/// `server_is_overloaded` it stops and asks the user to pick another model.
fn failure_code(error: &Value) -> &'static str {
    let rate_limited = [error.get("type"), error.get("code")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|name| name.contains("rate_limit"));
    if rate_limited {
        "rate_limit_exceeded"
    } else {
        "server_error"
    }
}

/// One Chat Completions stream event: a chunk, or the `[DONE]` that ends the stream.
enum ChatStreamEvent {
    Chunk(Value),
    Done,
}

impl SseTranslator {
    pub(crate) fn new(
        source: WireProtocol,
        destination: WireProtocol,
        requested_model: &str,
    ) -> Self {
        Self {
            source,
            destination,
            requested_model: requested_model.to_string(),
            buffer: Vec::new(),
            started: false,
            text_block_started: false,
            response_id: json!("resp_translated"),
            output_items: Vec::new(),
            last_item: None,
            input_tokens: None,
            output_tokens: None,
            finish_reason: None,
            failure_code: None,
            created_sent: false,
            end: ResponseEnd::Open,
        }
    }

    /// The Responses client has been sent its last event, so the provider's stream can
    /// be dropped.
    pub(crate) fn closed(&self) -> bool {
        self.end != ResponseEnd::Open
    }

    /// The tokens the provider reported before the Responses client was sent
    /// `response.failed`, or `None` while the stream has not failed.
    pub(crate) fn failure_tokens(&self) -> Option<AiTokenUsage> {
        (self.end == ResponseEnd::Failed).then(|| AiTokenUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            ..AiTokenUsage::default()
        })
    }

    /// The connection to the provider broke. A Responses client that has its
    /// `response.created` gets `response.failed`; every other client's body aborts.
    pub(crate) fn fail_connection(&mut self) -> Result<Vec<u8>> {
        self.fail(
            Vec::new(),
            provider_stream_failed("the connection to the model provider broke"),
        )
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        if self.closed() {
            return Ok(Vec::new());
        }
        self.buffer.extend_from_slice(bytes);
        let mut output = Vec::new();
        while let Some((end, delimiter_len)) = next_sse_frame(&self.buffer) {
            let frame: Vec<u8> = self.buffer.drain(..end + delimiter_len).collect();
            let opened = self.started;
            match self.translate_frame(&frame) {
                Ok(bytes) => output.extend(bytes),
                Err(error) => {
                    // The failed frame's output is dropped, with any opening event in it.
                    self.started = opened;
                    return self.fail(output, error);
                }
            }
            if self.closed() {
                break;
            }
        }
        self.created_sent = self.started;
        Ok(output)
    }

    pub(crate) fn finish(&mut self) -> Result<Vec<u8>> {
        if self.closed() {
            return Ok(Vec::new());
        }
        let mut output = Vec::new();
        if !self.buffer.iter().all(u8::is_ascii_whitespace) {
            // A Responses client gets its end only after the provider's last event, so
            // a last event without its blank line is read rather than lost. A cut event
            // fails, unless it was cut before its data; then the stop reason decides.
            let cut =
                || provider_stream_failed("provider stream ended in the middle of an SSE event");
            if self.destination != WireProtocol::Responses {
                return Err(cut());
            }
            let frame = std::mem::take(&mut self.buffer);
            let data = match parse_frame(&frame) {
                Ok(data) => data,
                Err(_) => return self.fail(output, cut()),
            };
            let opened = self.started;
            match self.translate_data(data) {
                Ok(bytes) => output.extend(bytes),
                Err(error) => {
                    self.started = opened;
                    return self.fail(output, error);
                }
            }
        }
        // A provider stream can end after its stop reason without its closing event (a
        // Chat `[DONE]` or a Messages `message_stop`); the answer is whole, so the
        // Responses client still gets its end. A stream that stops before a stop reason
        // fails instead, so a Responses client never takes a cut answer as finished.
        if self.destination == WireProtocol::Responses
            && self.source != WireProtocol::Responses
            && !self.closed()
        {
            match self.finish_responses() {
                Ok(bytes) => output.extend(bytes),
                Err(error) => return self.fail(output, error),
            }
        }
        self.created_sent = self.started;
        Ok(output)
    }

    /// End a Responses stream that has sent `response.created` with `response.failed`,
    /// so the client reads why its answer stopped. Every other stream returns the error,
    /// which aborts the body.
    fn fail(&mut self, mut output: Vec<u8>, error: AlienError<ErrorData>) -> Result<Vec<u8>> {
        if self.destination != WireProtocol::Responses
            || self.source == WireProtocol::Responses
            || !self.started
        {
            // None of this call's output reaches the client, so a later call still has
            // to send the opening event.
            self.started = self.created_sent;
            return Err(error);
        }
        self.end = ResponseEnd::Failed;
        self.created_sent = true;
        self.buffer.clear();
        // The message is the gateway's own, never the provider's body.
        let code = self.failure_code.take().unwrap_or("server_error");
        output.extend(sse_data(&json!({ "type": "response.failed", "response": { "id": self.response_id, "object": "response", "status": "failed", "model": self.requested_model, "output": [], "error": { "code": code, "message": error.message } } })));
        Ok(output)
    }

    fn translate_frame(&mut self, frame: &[u8]) -> Result<Vec<u8>> {
        let data = parse_frame(frame)?;
        self.translate_data(data)
    }

    fn translate_data(&mut self, data: Option<FrameData>) -> Result<Vec<u8>> {
        match data {
            None => Ok(Vec::new()),
            Some(FrameData::Done) => self.finish_events(),
            Some(FrameData::Event(event)) => self.translate_event(&event),
        }
    }

    fn translate_event(&mut self, event: &Value) -> Result<Vec<u8>> {
        if self.source == self.destination {
            return Ok(sse_data(event));
        }
        Ok(match (self.source, self.destination) {
            (WireProtocol::Messages, WireProtocol::ChatCompletions) => {
                match self.messages_to_chat_event(event) {
                    Some(ChatStreamEvent::Chunk(chunk)) => sse_data(&chunk),
                    Some(ChatStreamEvent::Done) => b"data: [DONE]\n\n".to_vec(),
                    None => Vec::new(),
                }
            }
            (WireProtocol::Messages, WireProtocol::Responses) => {
                if event.get("type").and_then(Value::as_str) == Some("error") {
                    self.failure_code =
                        Some(failure_code(event.get("error").unwrap_or(&Value::Null)));
                    return Err(provider_stream_failed(
                        "the model provider reported an error in the middle of the stream",
                    ));
                }
                // The Chat chunks made from Messages events drop the prompt's tokens and
                // report a missing output count as zero, so usage is read here.
                if let Some(tokens) = event
                    .pointer("/message/usage/input_tokens")
                    .and_then(Value::as_u64)
                {
                    self.input_tokens = Some(tokens);
                }
                if let Some(tokens) = event
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.output_tokens = Some(tokens);
                }
                match self.messages_to_chat_event(event) {
                    Some(ChatStreamEvent::Chunk(mut chunk)) => {
                        // A tool_use block without an id reaches a Chat client with the
                        // placeholder `call`; a Responses client gets an id of its own.
                        if let Some(id) = chunk.pointer_mut("/choices/0/delta/tool_calls/0/id") {
                            if event
                                .pointer("/content_block/id")
                                .and_then(Value::as_str)
                                .is_none_or(str::is_empty)
                            {
                                *id = json!(translated_item_id("call"));
                            }
                        }
                        let output = self.chat_to_responses_event(&chunk)?;
                        // The Chat chunk carries these stops as `stop`, as a Chat client
                        // sees them, but a Responses client is told the answer was cut.
                        if let Some(finish_reason) = event
                            .pointer("/delta/stop_reason")
                            .and_then(Value::as_str)
                            .and_then(messages_stop_for_responses)
                        {
                            self.finish_reason = Some(finish_reason.to_string());
                        }
                        output
                    }
                    Some(ChatStreamEvent::Done) => self.finish_responses()?,
                    None => Vec::new(),
                }
            }
            (WireProtocol::ChatCompletions, WireProtocol::Messages) => {
                self.chat_to_messages_event(event)
            }
            (WireProtocol::ChatCompletions, WireProtocol::Responses) => {
                if let Some(error) = event.get("error").filter(|error| !error.is_null()) {
                    self.failure_code = Some(failure_code(error));
                    return Err(provider_stream_failed(
                        "the model provider reported an error in the middle of the stream",
                    ));
                }
                self.chat_to_responses_event(event)?
            }
            (WireProtocol::Responses, WireProtocol::ChatCompletions) => {
                self.responses_to_chat_event(event)
            }
            (WireProtocol::Responses, WireProtocol::Messages) => {
                self.responses_to_messages_event(event)
            }
            _ => Vec::new(),
        })
    }

    fn messages_to_chat_event(&self, event: &Value) -> Option<ChatStreamEvent> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let id = event
            .pointer("/message/id")
            .or_else(|| event.get("id"))
            .cloned()
            .unwrap_or_else(|| json!("chatcmpl_translated"));
        let chunk = match kind {
            "message_start" => {
                json!({ "id": id, "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "" }, "finish_reason": null }] })
            }
            "content_block_start"
                if event.pointer("/content_block/type").and_then(Value::as_str)
                    == Some("tool_use") =>
            {
                json!({ "id": "chatcmpl_translated", "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": { "tool_calls": [{ "index": event.get("index").cloned().unwrap_or_else(|| json!(0)), "id": event.pointer("/content_block/id").cloned().unwrap_or_else(|| json!("call")), "type": "function", "function": { "name": event.pointer("/content_block/name").cloned().unwrap_or_else(|| json!("")), "arguments": "" } }] }, "finish_reason": null }] })
            }
            "content_block_delta"
                if event.pointer("/delta/type").and_then(Value::as_str) == Some("text_delta") =>
            {
                json!({ "id": "chatcmpl_translated", "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": { "content": event.pointer("/delta/text").cloned().unwrap_or_else(|| json!("")) }, "finish_reason": null }] })
            }
            "content_block_delta"
                if event.pointer("/delta/type").and_then(Value::as_str)
                    == Some("input_json_delta") =>
            {
                json!({ "id": "chatcmpl_translated", "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": { "tool_calls": [{ "index": event.get("index").cloned().unwrap_or_else(|| json!(0)), "function": { "arguments": event.pointer("/delta/partial_json").cloned().unwrap_or_else(|| json!("")) } }] }, "finish_reason": null }] })
            }
            "message_delta" => {
                let finish = match event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    Some("max_tokens") => "length",
                    Some("tool_use") => "tool_calls",
                    _ => "stop",
                };
                json!({ "id": "chatcmpl_translated", "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": {}, "finish_reason": finish }], "usage": { "completion_tokens": event.pointer("/usage/output_tokens").cloned().unwrap_or_else(|| json!(0)) } })
            }
            "message_stop" => return Some(ChatStreamEvent::Done),
            _ => return None,
        };
        Some(ChatStreamEvent::Chunk(chunk))
    }

    fn chat_to_messages_event(&mut self, event: &Value) -> Vec<u8> {
        let mut output = Vec::new();
        if !self.started {
            self.started = true;
            output.extend(sse_named("message_start", &json!({ "type": "message_start", "message": { "id": event.get("id").cloned().unwrap_or_else(|| json!("msg_translated")), "type": "message", "role": "assistant", "model": self.requested_model, "content": [], "stop_reason": null, "stop_sequence": null, "usage": { "input_tokens": 0, "output_tokens": 0 } } })));
        }
        let delta = event.pointer("/choices/0/delta").unwrap_or(&Value::Null);
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !self.text_block_started {
                self.text_block_started = true;
                output.extend(sse_named("content_block_start", &json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } })));
            }
            output.extend(sse_named("content_block_delta", &json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": text } })));
        }
        if let Some(reason) = event
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
        {
            if self.text_block_started {
                output.extend(sse_named(
                    "content_block_stop",
                    &json!({ "type": "content_block_stop", "index": 0 }),
                ));
            }
            let reason = if reason == "length" {
                "max_tokens"
            } else if reason == "tool_calls" {
                "tool_use"
            } else {
                "end_turn"
            };
            output.extend(sse_named("message_delta", &json!({ "type": "message_delta", "delta": { "stop_reason": reason, "stop_sequence": null }, "usage": { "output_tokens": event.pointer("/usage/completion_tokens").cloned().unwrap_or_else(|| json!(0)) } })));
            output.extend(sse_named(
                "message_stop",
                &json!({ "type": "message_stop" }),
            ));
        }
        output
    }

    /// Announce each output item when it first appears and stream its deltas. Items
    /// close only in `finish_responses`, so text arriving after a tool call still
    /// lands in the one message item.
    fn chat_to_responses_event(&mut self, event: &Value) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        if !self.started {
            self.started = true;
            self.response_id = event
                .get("id")
                .cloned()
                .unwrap_or_else(|| json!("resp_translated"));
            output.extend(sse_data(&json!({ "type": "response.created", "response": { "id": self.response_id, "object": "response", "status": "in_progress", "model": self.requested_model, "output": [] } })));
        }
        if self.source == WireProtocol::ChatCompletions {
            if let Some(tokens) = event
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
            {
                self.input_tokens = Some(tokens);
            }
            if let Some(tokens) = event
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
            {
                self.output_tokens = Some(tokens);
            }
        }
        if let Some(reason) = event
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
        {
            self.finish_reason = Some(reason.to_string());
        }
        let delta = event.pointer("/choices/0/delta").unwrap_or(&Value::Null);
        // The opening chunk carries `content: ""`; a message item is announced only for
        // real text, so a tool-only answer has none.
        if let Some(text) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            let existing = self
                .output_items
                .iter()
                .position(|item| matches!(item, OutputItem::Message { .. }));
            let output_index = match existing {
                Some(index) => index,
                None => {
                    let index = self.output_items.len();
                    let id = translated_item_id("msg");
                    output.extend(sse_data(&json!({ "type": "response.output_item.added", "output_index": index, "item": { "type": "message", "id": id, "status": "in_progress", "role": "assistant", "content": [] } })));
                    output.extend(sse_data(&json!({ "type": "response.content_part.added", "item_id": id, "output_index": index, "content_index": 0, "part": { "type": "output_text", "text": "" } })));
                    self.output_items.push(OutputItem::Message {
                        id,
                        text: String::new(),
                    });
                    index
                }
            };
            self.last_item = Some(output_index);
            if let OutputItem::Message { id, text: so_far } = &mut self.output_items[output_index] {
                so_far.push_str(text);
                output.extend(sse_data(&json!({ "type": "response.output_text.delta", "item_id": id, "output_index": output_index, "content_index": 0, "delta": text })));
            }
        }
        for call in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let chat_index = call.get("index").and_then(Value::as_u64);
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty());
            // A delta with an id belongs to the call with that id. One without an id
            // opens a call when it names a function, and otherwise continues the newest
            // call at its index. A call never opens without a name.
            let existing = match id {
                Some(id) => self.output_items.iter().position(|item| {
                    matches!(item, OutputItem::FunctionCall { call_id, .. } if call_id == id)
                }),
                None if name.is_some() => None,
                None => self.output_items.iter().rposition(|item| {
                    matches!(item, OutputItem::FunctionCall { chat_index: Some(known), .. } if chat_index == Some(*known))
                }),
            };
            let output_index = match (existing, name) {
                (Some(index), _) => {
                    if let OutputItem::FunctionCall {
                        chat_index: known_index,
                        ..
                    } = &mut self.output_items[index]
                    {
                        if known_index.is_none() {
                            *known_index = chat_index;
                        }
                    }
                    index
                }
                (None, Some(name)) => {
                    let index = self.output_items.len();
                    let call_id = id
                        .map(str::to_string)
                        .unwrap_or_else(|| translated_item_id("call"));
                    let name = name.to_string();
                    output.extend(sse_data(&json!({ "type": "response.output_item.added", "output_index": index, "item": { "type": "function_call", "id": call_id, "call_id": call_id, "name": name, "arguments": "", "status": "in_progress" } })));
                    self.output_items.push(OutputItem::FunctionCall {
                        chat_index,
                        call_id,
                        name,
                        arguments: String::new(),
                    });
                    index
                }
                (None, None) => {
                    return Err(provider_stream_failed(
                        "the model provider continued a tool call it never opened",
                    ));
                }
            };
            self.last_item = Some(output_index);
            let Some(fragment) = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .filter(|fragment| !fragment.is_empty())
            else {
                continue;
            };
            if let OutputItem::FunctionCall {
                call_id, arguments, ..
            } = &mut self.output_items[output_index]
            {
                arguments.push_str(fragment);
                output.extend(sse_data(&json!({ "type": "response.function_call_arguments.delta", "item_id": call_id, "output_index": output_index, "delta": fragment })));
            }
        }
        Ok(output)
    }

    /// Close every output item in `output_index` order, then end the response with those
    /// same items. Clients act on `output_item.done`, not on the final event.
    fn finish_responses(&mut self) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        // Without a stop reason the provider broke off, and a call may be half built.
        let Some(finish_reason) = self.finish_reason.take() else {
            return Err(provider_stream_failed(
                "the model provider ended the stream before the answer finished",
            ));
        };
        let incomplete = incomplete_reason(&finish_reason);
        let cut_short = incomplete.is_some();
        let cut_item = self.last_item.filter(|_| cut_short);
        // A Chat provider may interleave the argument fragments of parallel calls, so a
        // stop that cuts the answer can leave more than the newest call unfinished. A
        // Messages provider streams one block after another, so only the newest one is.
        let interleaved = self.source == WireProtocol::ChatCompletions;
        let mut items = Vec::with_capacity(self.output_items.len());
        for (output_index, item) in std::mem::take(&mut self.output_items)
            .into_iter()
            .enumerate()
        {
            let cut = cut_item == Some(output_index);
            let done = match item {
                OutputItem::Message { id, text } => {
                    output.extend(sse_data(&json!({ "type": "response.output_text.done", "item_id": id, "output_index": output_index, "content_index": 0, "text": text })));
                    let content = chat_content_to_responses(Value::String(text), "assistant")?;
                    output.extend(sse_data(&json!({ "type": "response.content_part.done", "item_id": id, "output_index": output_index, "content_index": 0, "part": content[0] })));
                    responses_message_item(
                        &id,
                        if cut { "incomplete" } else { "completed" },
                        content,
                    )
                }
                // The model was stopped inside it, so its arguments may stop mid-JSON, and
                // a client runs every call it is handed.
                OutputItem::FunctionCall { .. } if cut => continue,
                OutputItem::FunctionCall { ref arguments, .. }
                    if cut_short
                        && interleaved
                        && serde_json::from_str::<Value>(arguments).is_err() =>
                {
                    continue
                }
                OutputItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    // Messages streams a call with no input as an empty JSON fragment.
                    let arguments = if arguments.is_empty() {
                        "{}".to_string()
                    } else {
                        arguments
                    };
                    output.extend(sse_data(&json!({ "type": "response.function_call_arguments.done", "item_id": call_id, "output_index": output_index, "arguments": arguments })));
                    responses_function_call_item(
                        &Value::String(call_id),
                        &Value::String(name),
                        &Value::String(arguments),
                    )
                }
            };
            output.extend(sse_data(&json!({ "type": "response.output_item.done", "output_index": output_index, "item": done })));
            items.push(done);
        }
        let mut response = json!({ "id": self.response_id, "object": "response", "status": if cut_short { "incomplete" } else { "completed" }, "model": self.requested_model, "output": items });
        if let Some(reason) = incomplete {
            response["incomplete_details"] = json!({ "reason": reason });
        }
        // Responses clients read usage whole (all three counts or none), and an unknown
        // count must not be metered as zero.
        if let (Some(input), Some(output_tokens)) = (self.input_tokens, self.output_tokens) {
            response["usage"] = json!({ "input_tokens": input, "output_tokens": output_tokens, "total_tokens": input.saturating_add(output_tokens) });
        }
        let kind = if cut_short {
            "response.incomplete"
        } else {
            "response.completed"
        };
        output.extend(sse_data(&json!({ "type": kind, "response": response })));
        self.end = ResponseEnd::Finished;
        Ok(output)
    }

    fn responses_to_chat_event(&mut self, event: &Value) -> Vec<u8> {
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.created" => sse_data(
                &json!({ "id": event.pointer("/response/id").cloned().unwrap_or_else(|| json!("chatcmpl_translated")), "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "" }, "finish_reason": null }] }),
            ),
            "response.output_text.delta" => sse_data(
                &json!({ "id": "chatcmpl_translated", "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": { "content": event.get("delta").cloned().unwrap_or_else(|| json!("")) }, "finish_reason": null }] }),
            ),
            "response.completed" => {
                let mut out = sse_data(
                    &json!({ "id": "chatcmpl_translated", "object": "chat.completion.chunk", "model": self.requested_model, "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
                );
                out.extend_from_slice(b"data: [DONE]\n\n");
                out
            }
            _ => Vec::new(),
        }
    }

    fn responses_to_messages_event(&mut self, event: &Value) -> Vec<u8> {
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.created" => sse_named(
                "message_start",
                &json!({ "type": "message_start", "message": { "id": event.pointer("/response/id").cloned().unwrap_or_else(|| json!("msg_translated")), "type": "message", "role": "assistant", "model": self.requested_model, "content": [], "stop_reason": null, "usage": { "input_tokens": 0, "output_tokens": 0 } } }),
            ),
            "response.output_text.delta" => {
                let mut out = Vec::new();
                if !self.text_block_started {
                    self.text_block_started = true;
                    out.extend(sse_named("content_block_start", &json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } })));
                }
                out.extend(sse_named("content_block_delta", &json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": event.get("delta").cloned().unwrap_or_else(|| json!("")) } })));
                out
            }
            "response.completed" => {
                let mut out = Vec::new();
                if self.text_block_started {
                    out.extend(sse_named(
                        "content_block_stop",
                        &json!({ "type": "content_block_stop", "index": 0 }),
                    ));
                }
                out.extend(sse_named("message_delta", &json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn", "stop_sequence": null }, "usage": { "output_tokens": event.pointer("/response/usage/output_tokens").cloned().unwrap_or_else(|| json!(0)) } })));
                out.extend(sse_named(
                    "message_stop",
                    &json!({ "type": "message_stop" }),
                ));
                out
            }
            _ => Vec::new(),
        }
    }

    /// Answer a provider's `[DONE]`. A Chat stream's usage arrives after its
    /// `finish_reason` chunk, so a Responses client's `response.completed` waits for it.
    fn finish_events(&mut self) -> Result<Vec<u8>> {
        match (self.source, self.destination) {
            (WireProtocol::ChatCompletions, WireProtocol::Responses) => self.finish_responses(),
            (_, WireProtocol::ChatCompletions) => Ok(b"data: [DONE]\n\n".to_vec()),
            _ => Ok(Vec::new()),
        }
    }
}

fn next_sse_frame(buffer: &[u8]) -> Option<(usize, usize)> {
    let lf = buffer.windows(2).position(|window| window == b"\n\n");
    let crlf = buffer.windows(4).position(|window| window == b"\r\n\r\n");
    match (lf, crlf) {
        (Some(left), Some(right)) if left <= right => Some((left, 2)),
        (Some(_), Some(right)) => Some((right, 4)),
        (Some(end), None) => Some((end, 2)),
        (None, Some(end)) => Some((end, 4)),
        (None, None) => None,
    }
}

fn sse_data(value: &Value) -> Vec<u8> {
    format!("data: {}\n\n", value).into_bytes()
}

fn sse_named(name: &str, value: &Value) -> Vec<u8> {
    format!("event: {name}\ndata: {}\n\n", value).into_bytes()
}

fn responses_request_to_chat(payload: Value) -> Result<Value> {
    let mut obj = object(payload, "Responses request")?;
    reject_fields(
        &obj,
        &[
            "context_management",
            "max_tool_calls",
            "moderation",
            "prompt_cache_options",
            "safety_identifier",
        ],
        WireProtocol::ChatCompletions,
    )?;
    // A cache key and client tags steer only caching and the client's own bookkeeping;
    // the answer is the same without them.
    obj.remove("prompt_cache_key");
    obj.remove("client_metadata");
    // A client that keeps the conversation itself (`store: false`) asks for encrypted
    // reasoning so it can send it back next turn. The translated answer has no
    // reasoning items, so there is nothing to return and nothing to send back.
    if obj.get("store") == Some(&Value::Bool(false))
        && obj.get("include") == Some(&json!(["reasoning.encrypted_content"]))
    {
        obj.remove("include");
    }
    for field in ["previous_response_id", "conversation", "prompt"] {
        reject_non_default(&obj, field, Value::is_null, WireProtocol::ChatCompletions)?;
        obj.remove(field);
    }
    for field in ["include", "metadata"] {
        reject_non_default(
            &obj,
            field,
            |value| match value {
                Value::Null => true,
                Value::Array(items) => items.is_empty(),
                Value::Object(entries) => entries.is_empty(),
                _ => false,
            },
            WireProtocol::ChatCompletions,
        )?;
        obj.remove(field);
    }
    reject_non_default(
        &obj,
        "background",
        |value| value.is_null() || value == false,
        WireProtocol::ChatCompletions,
    )?;
    obj.remove("background");
    reject_non_default(
        &obj,
        "store",
        |value| value.is_null() || value == false,
        WireProtocol::ChatCompletions,
    )?;
    reject_non_default(
        &obj,
        "truncation",
        |value| value.is_null() || value == "disabled",
        WireProtocol::ChatCompletions,
    )?;
    obj.remove("store");
    obj.remove("truncation");
    let input = obj
        .remove("input")
        .ok_or_else(|| invalid("Responses request has no `input` field"))?;
    // Some Chat templates outside OpenAI refuse a `developer` role or a `system` message
    // after the first turn (Mistral on Bedrock does both), so every instruction goes
    // first as `system`, in order, the way Messages folds them into its system prompt.
    // An instruction sent mid-conversation loses its position and reaches the model as
    // part of the leading system messages.
    let mut system = Vec::new();
    let mut turns = Vec::new();
    if let Some(instructions) = obj.remove("instructions") {
        system.push(json!({ "role": "system", "content": instructions }));
    }
    match input {
        Value::String(text) => turns.push(json!({ "role": "user", "content": text })),
        Value::Array(items) => {
            for item in items {
                let mut message = responses_input_item_to_chat(item)?;
                if matches!(message["role"].as_str(), Some("system" | "developer")) {
                    message["role"] = json!("system");
                    system.push(message);
                    continue;
                }
                // Responses replays one assistant turn as separate items: its text and
                // each tool call. Nemotron on Bedrock ends its turn without its next call
                // when they arrive as separate assistant messages, so every item up to the
                // turn's first tool output joins one assistant message, the way a Chat
                // client sends that turn.
                match turns.last_mut() {
                    Some(previous)
                        if previous["role"] == "assistant" && message["tool_calls"].is_array() =>
                    {
                        if !previous["tool_calls"].is_array() {
                            previous["tool_calls"] = json!([]);
                        }
                        if let (Some(calls), Value::Array(new_calls)) = (
                            previous["tool_calls"].as_array_mut(),
                            message["tool_calls"].take(),
                        ) {
                            calls.extend(new_calls);
                        }
                    }
                    Some(previous)
                        if previous["role"] == "assistant"
                            && previous["tool_calls"].is_array()
                            && message["role"] == "assistant" =>
                    {
                        let mut parts = chat_text_parts(previous["content"].take());
                        parts.extend(chat_text_parts(message["content"].take()));
                        previous["content"] = Value::Array(parts);
                    }
                    _ => turns.push(message),
                }
            }
        }
        _ => return Err(invalid("Responses `input` must be a string or an array")),
    }
    system.extend(turns);
    obj.insert("messages".to_string(), Value::Array(system));
    rename(&mut obj, "max_output_tokens", "max_completion_tokens");
    if let Some(reasoning) = obj.remove("reasoning") {
        let reasoning = reasoning
            .as_object()
            .ok_or_else(|| invalid("Responses `reasoning` must be an object"))?;
        reject_fields(
            reasoning,
            &["generate_summary"],
            WireProtocol::ChatCompletions,
        )?;
        let effort = reasoning.get("effort").cloned();
        // `summary` asks for a reasoning summary beside the answer, and no translated
        // stream carries one. With no effort or `none` it is dropped, because Codex asks
        // for a summary on every turn; with an effort set it is refused.
        let reasons = effort
            .as_ref()
            .is_some_and(|effort| !effort.is_null() && effort != "none");
        if reasons
            && reasoning
                .get("summary")
                .is_some_and(|summary| !summary.is_null())
        {
            reject_fields(reasoning, &["summary"], WireProtocol::ChatCompletions)?;
        }
        if let Some(effort) = effort {
            obj.insert("reasoning_effort".to_string(), effort);
        }
    }
    if let Some(text) = obj.remove("text") {
        reject_fields(
            text.as_object()
                .ok_or_else(|| invalid("Responses `text` must be an object"))?,
            &["verbosity"],
            WireProtocol::ChatCompletions,
        )?;
        if let Some(format) = text.get("format") {
            obj.insert("response_format".to_string(), format.clone());
        }
    }
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let tool_obj = tool
                .as_object_mut()
                .ok_or_else(|| invalid("Responses tools must be objects"))?;
            if tool_obj.get("type").and_then(Value::as_str) != Some("function") {
                return Err(invalid(
                    "built-in Responses tools cannot be represented by Chat Completions",
                ));
            }
            let name = tool_obj
                .remove("name")
                .ok_or_else(|| invalid("tool has no `name`"))?;
            let description = tool_description(tool_obj);
            let parameters = tool_obj
                .remove("parameters")
                .filter(|parameters| !parameters.is_null())
                .unwrap_or_else(|| json!({}));
            let strict = tool_obj.remove("strict");
            let mut function = json!({ "name": name, "parameters": parameters });
            if let Some(description) = description {
                function["description"] = description;
            }
            if let Some(strict) = strict {
                function["strict"] = strict;
            }
            *tool = json!({ "type": "function", "function": function });
        }
    }
    if let Some(choice) = obj.remove("tool_choice") {
        obj.insert(
            "tool_choice".to_string(),
            responses_tool_choice_to_chat(choice)?,
        );
    }
    Ok(Value::Object(obj))
}

fn responses_tool_choice_to_chat(choice: Value) -> Result<Value> {
    if choice.is_string() {
        return Ok(choice);
    }
    let obj = object(choice, "Responses tool_choice")?;
    match obj.get("type").and_then(Value::as_str) {
        Some("function") => Ok(json!({
            "type": "function",
            "function": { "name": obj.get("name").cloned().unwrap_or_else(|| json!("")) }
        })),
        Some(kind) => Err(invalid(format!(
            "Responses tool choice `{kind}` is not portable"
        ))),
        None => Err(invalid("Responses tool_choice has no `type`")),
    }
}

fn responses_input_item_to_chat(item: Value) -> Result<Value> {
    let obj = object(item, "Responses input item")?;
    match obj.get("type").and_then(Value::as_str).unwrap_or("message") {
        "message" => {
            let role = obj.get("role").cloned().unwrap_or_else(|| json!("user"));
            let content = obj
                .get("content")
                .cloned()
                .unwrap_or(Value::String(String::new()));
            Ok(json!({ "role": role, "content": responses_content_to_chat(content)? }))
        }
        "function_call" => Ok(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": obj.get("call_id").or_else(|| obj.get("id")).cloned().unwrap_or_else(|| json!("call")),
                "type": "function",
                "function": {
                    "name": obj.get("name").cloned().unwrap_or_else(|| json!("")),
                    "arguments": obj.get("arguments").cloned().unwrap_or_else(|| json!("{}"))
                }
            }]
        })),
        "function_call_output" => Ok(json!({
            "role": "tool",
            "tool_call_id": obj.get("call_id").cloned().unwrap_or_else(|| json!("call")),
            "content": obj.get("output").cloned().unwrap_or_else(|| json!(""))
        })),
        kind => Err(invalid(format!(
            "Responses input item type `{kind}` cannot be represented by Chat Completions"
        ))),
    }
}

/// Chat message content as a list of parts: no content is no parts, and a string is
/// one text part.
fn chat_text_parts(content: Value) -> Vec<Value> {
    match content {
        Value::Null => Vec::new(),
        Value::Array(parts) => parts,
        text => vec![json!({ "type": "text", "text": text })],
    }
}

fn responses_content_to_chat(content: Value) -> Result<Value> {
    let Value::Array(parts) = content else {
        return Ok(content);
    };
    let mut converted = Vec::new();
    for part in parts {
        let obj = object(part, "Responses content part")?;
        match obj.get("type").and_then(Value::as_str) {
            Some("input_text") | Some("output_text") => converted.push(json!({
                "type": "text",
                "text": obj.get("text").cloned().unwrap_or_else(|| json!(""))
            })),
            Some("input_image") => converted.push(json!({
                "type": "image_url",
                "image_url": { "url": obj.get("image_url").cloned().unwrap_or_else(|| json!("")) }
            })),
            Some(kind) => {
                return Err(invalid(format!(
                    "Responses content type `{kind}` is not portable"
                )))
            }
            None => return Err(invalid("Responses content part has no `type`")),
        }
    }
    Ok(Value::Array(converted))
}

fn messages_request_to_chat(payload: Value) -> Result<Value> {
    let mut obj = object(payload, "Messages request")?;
    reject_fields(
        &obj,
        &[
            "cache_control",
            "thinking",
            "container",
            "mcp_servers",
            "context_management",
            "inference_geo",
            "output_config",
            "service_tier",
            "top_k",
        ],
        WireProtocol::ChatCompletions,
    )?;
    let messages = obj
        .remove("messages")
        .and_then(|value| value.as_array().cloned())
        .ok_or_else(|| invalid("Messages request has no `messages` array"))?;
    let mut output = Vec::new();
    if let Some(system) = obj.remove("system") {
        output.push(json!({ "role": "system", "content": anthropic_content_to_chat(system)? }));
    }
    for message in messages {
        let message = object(message, "Messages message")?;
        let role = message
            .get("role")
            .cloned()
            .ok_or_else(|| invalid("Messages message has no `role`"))?;
        let content = message.get("content").cloned().unwrap_or_else(|| json!(""));
        let (content, tool_calls, tool_results) = anthropic_message_content_to_chat(content)?;
        if !tool_results.is_empty() {
            output.extend(tool_results);
            if !content_is_empty(&content) {
                output.push(json!({ "role": role, "content": content }));
            }
        } else {
            let mut converted = json!({ "role": role, "content": content });
            if !tool_calls.is_empty() {
                converted["tool_calls"] = Value::Array(tool_calls);
            }
            output.push(converted);
        }
    }
    obj.insert("messages".to_string(), Value::Array(output));
    rename(&mut obj, "max_tokens", "max_completion_tokens");
    rename(&mut obj, "stop_sequences", "stop");
    if let Some(metadata) = obj.remove("metadata") {
        let metadata = metadata
            .as_object()
            .ok_or_else(|| invalid("Messages `metadata` must be an object"))?;
        reject_fields(metadata, &["other"], WireProtocol::ChatCompletions)?;
        if metadata.keys().any(|key| key != "user_id") {
            return Err(invalid(
                "Messages metadata other than `user_id` is not portable",
            ));
        }
        if let Some(user_id) = metadata.get("user_id") {
            obj.insert("user".to_string(), user_id.clone());
        }
    }
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let tool_obj = object(tool.take(), "Messages tool")?;
            let mut function =
                json!({ "name": tool_obj.get("name").cloned().unwrap_or_else(|| json!("")) });
            if let Some(description) = tool_description(&tool_obj) {
                function["description"] = description;
            }
            function["parameters"] = tool_obj
                .get("input_schema")
                .cloned()
                .unwrap_or_else(|| json!({}));
            *tool = json!({ "type": "function", "function": function });
        }
    }
    if let Some(choice) = obj.remove("tool_choice") {
        obj.insert(
            "tool_choice".to_string(),
            anthropic_tool_choice_to_chat(choice)?,
        );
    }
    Ok(Value::Object(obj))
}

fn anthropic_message_content_to_chat(content: Value) -> Result<(Value, Vec<Value>, Vec<Value>)> {
    let Value::Array(parts) = content else {
        return Ok((content, Vec::new(), Vec::new()));
    };
    let mut content_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();
    for part in parts {
        let obj = object(part, "Messages content block")?;
        match obj.get("type").and_then(Value::as_str) {
            Some("text") => content_parts.push(json!({
                "type": "text",
                "text": obj.get("text").cloned().unwrap_or_else(|| json!(""))
            })),
            Some("image") => {
                let source = obj.get("source").and_then(Value::as_object).ok_or_else(|| invalid("image has no source"))?;
                let media_type = source.get("media_type").and_then(Value::as_str).unwrap_or("image/png");
                let data = source.get("data").and_then(Value::as_str).ok_or_else(|| invalid("image source has no data"))?;
                content_parts.push(json!({ "type": "image_url", "image_url": { "url": format!("data:{media_type};base64,{data}") } }));
            }
            Some("tool_use") => tool_calls.push(json!({
                "id": obj.get("id").cloned().unwrap_or_else(|| json!("call")),
                "type": "function",
                "function": {
                    "name": obj.get("name").cloned().unwrap_or_else(|| json!("")),
                    "arguments": serde_json::to_string(obj.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".to_string())
                }
            })),
            Some("tool_result") => tool_results.push(json!({
                "role": "tool",
                "tool_call_id": obj.get("tool_use_id").cloned().unwrap_or_else(|| json!("call")),
                "content": anthropic_content_to_chat(obj.get("content").cloned().unwrap_or_else(|| json!("")))?
            })),
            Some(kind) => return Err(invalid(format!("Messages content type `{kind}` is not portable"))),
            None => return Err(invalid("Messages content block has no `type`")),
        }
    }
    Ok((Value::Array(content_parts), tool_calls, tool_results))
}

fn anthropic_content_to_chat(content: Value) -> Result<Value> {
    let (content, tool_calls, tool_results) = anthropic_message_content_to_chat(content)?;
    if !tool_calls.is_empty() || !tool_results.is_empty() {
        return Err(invalid(
            "tool blocks are not valid in this Messages content field",
        ));
    }
    Ok(content)
}

fn anthropic_tool_choice_to_chat(choice: Value) -> Result<Value> {
    let obj = object(choice, "Messages tool_choice")?;
    match obj.get("type").and_then(Value::as_str) {
        Some("auto") => Ok(json!("auto")),
        Some("any") => Ok(json!("required")),
        Some("none") => Ok(json!("none")),
        Some("tool") => Ok(json!({
            "type": "function",
            "function": { "name": obj.get("name").cloned().unwrap_or_else(|| json!("")) }
        })),
        Some(kind) => Err(invalid(format!(
            "Messages tool choice `{kind}` is not portable"
        ))),
        None => Err(invalid("Messages tool_choice has no `type`")),
    }
}

fn chat_request_to_messages(payload: Value) -> Result<Value> {
    let mut obj = object(payload, "Chat Completions request")?;
    reject_fields(
        &obj,
        &[
            "audio",
            "function_call",
            "functions",
            "frequency_penalty",
            "logit_bias",
            "logprobs",
            "modalities",
            "n",
            "prediction",
            "presence_penalty",
            "response_format",
            "seed",
            "service_tier",
            "stream_options",
            "top_logprobs",
            "web_search_options",
        ],
        WireProtocol::Messages,
    )?;
    // "none" asks for no reasoning, which is what a Messages request without `thinking` does.
    reject_non_default(
        &obj,
        "reasoning_effort",
        |value| value.is_null() || value == "none",
        WireProtocol::Messages,
    )?;
    obj.remove("reasoning_effort");
    // Messages calls tools in parallel unless `tool_choice` turns it off, and has no
    // field of its own for it.
    let parallel_tool_calls = match obj.remove("parallel_tool_calls") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(parallel)) => parallel,
        Some(_) => return Err(invalid("`parallel_tool_calls` must be a boolean")),
    };
    let messages = obj
        .remove("messages")
        .and_then(|value| value.as_array().cloned())
        .ok_or_else(|| invalid("Chat Completions request has no `messages` array"))?;
    let mut system = Vec::new();
    let mut output = Vec::new();
    for message in messages {
        let message = object(message, "Chat Completions message")?;
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("message has no `role`"))?;
        if role == "system" || role == "developer" {
            system.extend(chat_content_to_anthropic(
                message.get("content").cloned().unwrap_or_else(|| json!("")),
            )?);
            continue;
        }
        if role == "tool" {
            output.push(json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": message.get("tool_call_id").cloned().unwrap_or_else(|| json!("call")),
                    "content": message.get("content").cloned().unwrap_or_else(|| json!(""))
                }]
            }));
            continue;
        }
        let mut content = chat_content_to_anthropic(
            message.get("content").cloned().unwrap_or_else(|| json!("")),
        )?;
        if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in tool_calls {
                let function = call
                    .get("function")
                    .and_then(Value::as_object)
                    .ok_or_else(|| invalid("tool call has no function"))?;
                let input = function
                    .get("arguments")
                    .and_then(Value::as_str)
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|_| invalid("tool call arguments are not valid JSON"))?
                    .unwrap_or_else(|| json!({}));
                content.push(json!({
                    "type": "tool_use",
                    "id": call.get("id").cloned().unwrap_or_else(|| json!("call")),
                    "name": function.get("name").cloned().unwrap_or_else(|| json!("")),
                    "input": input
                }));
            }
        }
        output.push(json!({ "role": role, "content": content }));
    }
    obj.insert("messages".to_string(), Value::Array(output));
    if !system.is_empty() {
        obj.insert("system".to_string(), Value::Array(system));
    }
    rename(&mut obj, "max_completion_tokens", "max_tokens");
    rename(&mut obj, "max_tokens", "max_tokens");
    if obj.get("max_tokens").is_none_or(Value::is_null) {
        obj.insert("max_tokens".to_string(), json!(DEFAULT_MAX_OUTPUT_TOKENS));
    }
    rename(&mut obj, "stop", "stop_sequences");
    if let Some(user) = obj.remove("user") {
        obj.insert("metadata".to_string(), json!({ "user_id": user }));
    }
    obj.remove("n");
    obj.remove("frequency_penalty");
    obj.remove("presence_penalty");
    obj.remove("logit_bias");
    obj.remove("logprobs");
    obj.remove("top_logprobs");
    obj.remove("seed");
    obj.remove("service_tier");
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let function = tool
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid("Chat Completions tool has no function"))?;
            let mut converted =
                json!({ "name": function.get("name").cloned().unwrap_or_else(|| json!("")) });
            if let Some(description) = tool_description(function) {
                converted["description"] = description;
            }
            // Messages refuses an `input_schema` without a `type`, while a Chat function
            // may leave its parameters out, null or untyped.
            let mut schema = function
                .get("parameters")
                .filter(|parameters| !parameters.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(schema) = schema.as_object_mut() {
                schema.entry("type").or_insert_with(|| json!("object"));
            }
            converted["input_schema"] = schema;
            *tool = converted;
        }
    }
    if let Some(choice) = obj.remove("tool_choice") {
        obj.insert(
            "tool_choice".to_string(),
            chat_tool_choice_to_anthropic(choice)?,
        );
    }
    let has_tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    if !parallel_tool_calls && has_tools {
        let choice = obj
            .entry("tool_choice")
            .or_insert_with(|| json!({ "type": "auto" }));
        // `none` calls no tool and takes no options.
        if choice["type"] != "none" {
            choice["disable_parallel_tool_use"] = json!(true);
        }
    }
    Ok(Value::Object(obj))
}

fn chat_content_to_anthropic(content: Value) -> Result<Vec<Value>> {
    match content {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(vec![json!({ "type": "text", "text": text })]),
        Value::Array(parts) => {
            let mut converted = Vec::new();
            for part in parts {
                let obj = object(part, "Chat Completions content part")?;
                match obj.get("type").and_then(Value::as_str) {
                Some("text") => converted.push(json!({ "type": "text", "text": obj.get("text").cloned().unwrap_or_else(|| json!("")) })),
                Some("image_url") => {
                    let url = obj.get("image_url").and_then(|v| v.get("url")).and_then(Value::as_str).ok_or_else(|| invalid("image_url has no URL"))?;
                    let (metadata, data) = url.split_once(",").ok_or_else(|| invalid("Messages translation supports only base64 data image URLs"))?;
                    let media_type = metadata.strip_prefix("data:").and_then(|v| v.strip_suffix(";base64")).ok_or_else(|| invalid("image URL is not base64 data"))?;
                    converted.push(json!({ "type": "image", "source": { "type": "base64", "media_type": media_type, "data": data } }));
                }
                // Anthropic thinking blocks require a provider signature. An
                // unsigned Chat reasoning summary cannot be forwarded as one.
                Some("reasoning") => {}
                Some(kind) => return Err(invalid(format!("Chat content type `{kind}` is not portable"))),
                None => return Err(invalid("Chat content part has no `type`")),
                }
            }
            Ok(converted)
        }
        _ => Err(invalid("Chat message content must be a string or array")),
    }
}

/// The Responses `incomplete_details.reason` for a Chat `finish_reason` that cut the
/// answer short, or `None` when the model finished on its own.
fn incomplete_reason(finish_reason: &str) -> Option<&'static str> {
    match finish_reason {
        "length" => Some("max_output_tokens"),
        "content_filter" => Some("content_filter"),
        _ => None,
    }
}

/// The Chat `finish_reason` a Responses client gets for a Messages stop that cut the
/// answer short. A Chat client gets `stop` for these.
fn messages_stop_for_responses(stop_reason: &str) -> Option<&'static str> {
    match stop_reason {
        "refusal" => Some("content_filter"),
        "model_context_window_exceeded" => Some("length"),
        _ => None,
    }
}

fn provider_stream_failed(message: &str) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::UpstreamFailed {
        message: message.to_string(),
    })
}

/// A tool's description, or `None` when it is absent or null, because Bedrock rejects
/// a Messages tool whose `description` is null.
fn tool_description(tool: &Map<String, Value>) -> Option<Value> {
    tool.get("description")
        .filter(|description| !description.is_null())
        .cloned()
}

fn chat_tool_choice_to_anthropic(choice: Value) -> Result<Value> {
    if let Some(choice) = choice.as_str() {
        return match choice {
            "auto" => Ok(json!({ "type": "auto" })),
            "required" => Ok(json!({ "type": "any" })),
            "none" => Ok(json!({ "type": "none" })),
            other => Err(invalid(format!(
                "Chat tool choice `{other}` is not portable"
            ))),
        };
    }
    let name = choice
        .get("function")
        .and_then(|v| v.get("name"))
        .cloned()
        .ok_or_else(|| invalid("Chat tool choice has no function name"))?;
    Ok(json!({ "type": "tool", "name": name }))
}

fn chat_request_to_responses(payload: Value) -> Result<Value> {
    let mut obj = object(payload, "Chat Completions request")?;
    reject_fields(
        &obj,
        &[
            "audio",
            "frequency_penalty",
            "function_call",
            "functions",
            "logit_bias",
            "logprobs",
            "modalities",
            "n",
            "prediction",
            "presence_penalty",
            "seed",
            "stop",
            "top_logprobs",
            "user",
            "web_search_options",
        ],
        WireProtocol::Responses,
    )?;
    let messages = obj
        .remove("messages")
        .ok_or_else(|| invalid("Chat Completions request has no `messages` array"))?;
    obj.insert("input".to_string(), chat_messages_to_responses(messages)?);
    rename(&mut obj, "max_completion_tokens", "max_output_tokens");
    rename(&mut obj, "max_tokens", "max_output_tokens");
    if let Some(effort) = obj.remove("reasoning_effort") {
        obj.insert("reasoning".to_string(), json!({ "effort": effort }));
    }
    if let Some(format) = obj.remove("response_format") {
        obj.insert("text".to_string(), json!({ "format": format }));
    }
    obj.remove("n");
    obj.remove("frequency_penalty");
    obj.remove("presence_penalty");
    obj.remove("logit_bias");
    obj.remove("logprobs");
    obj.remove("top_logprobs");
    obj.remove("seed");
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let function = tool
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid("Chat Completions tool has no function"))?;
            let mut converted = json!({
                "type": "function",
                "name": function.get("name").cloned().unwrap_or_else(|| json!("")),
            });
            if let Some(description) = tool_description(function) {
                converted["description"] = description;
            }
            converted["parameters"] = function
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({}));
            converted["strict"] = function
                .get("strict")
                .cloned()
                .unwrap_or_else(|| json!(false));
            *tool = converted;
        }
    }
    if let Some(choice) = obj.remove("tool_choice") {
        obj.insert(
            "tool_choice".to_string(),
            chat_tool_choice_to_responses(choice)?,
        );
    }
    Ok(Value::Object(obj))
}

fn chat_tool_choice_to_responses(choice: Value) -> Result<Value> {
    if choice.is_string() {
        return Ok(choice);
    }
    let name = choice
        .pointer("/function/name")
        .cloned()
        .ok_or_else(|| invalid("Chat tool choice has no function name"))?;
    Ok(json!({ "type": "function", "name": name }))
}

fn chat_messages_to_responses(messages: Value) -> Result<Value> {
    let messages = messages
        .as_array()
        .ok_or_else(|| invalid("Chat Completions `messages` must be an array"))?;
    let mut output = Vec::new();
    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("message has no role"))?;
        if role == "tool" {
            output.push(json!({
                "type": "function_call_output",
                "call_id": message.get("tool_call_id").cloned().unwrap_or_else(|| json!("call")),
                "output": message.get("content").cloned().unwrap_or_else(|| json!(""))
            }));
            continue;
        }
        output.push(json!({
            "type": "message",
            "role": role,
            "content": chat_content_to_responses(message.get("content").cloned().unwrap_or_else(|| json!("")), role)?
        }));
        if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in tool_calls {
                output.push(json!({
                    "type": "function_call",
                    "call_id": call.get("id").cloned().unwrap_or_else(|| json!("call")),
                    "name": call.get("function").and_then(|v| v.get("name")).cloned().unwrap_or_else(|| json!("")),
                    "arguments": call.get("function").and_then(|v| v.get("arguments")).cloned().unwrap_or_else(|| json!("{}"))
                }));
            }
        }
    }
    Ok(Value::Array(output))
}

fn chat_content_to_responses(content: Value, role: &str) -> Result<Value> {
    let prefix = if role == "assistant" {
        "output"
    } else {
        "input"
    };
    match content {
        Value::Null => Ok(Value::Array(Vec::new())),
        Value::String(text) => Ok(json!([{ "type": format!("{prefix}_text"), "text": text }])),
        Value::Array(parts) => {
            let mut converted = Vec::new();
            for part in parts {
                let obj = object(part, "Chat content part")?;
                match obj.get("type").and_then(Value::as_str) {
                    Some("text") => converted.push(json!({ "type": format!("{prefix}_text"), "text": obj.get("text").cloned().unwrap_or_else(|| json!("")) })),
                    Some("image_url") if prefix == "input" => converted.push(json!({ "type": "input_image", "image_url": obj.get("image_url").and_then(|v| v.get("url")).cloned().unwrap_or_else(|| json!("")) })),
                    // Provider reasoning becomes a top-level Responses output item.
                    Some("reasoning") if prefix == "output" => {}
                    Some(kind) => return Err(invalid(format!("Chat content type `{kind}` is not portable to Responses"))),
                    None => return Err(invalid("Chat content part has no type")),
                }
            }
            Ok(Value::Array(converted))
        }
        _ => Err(invalid("Chat message content must be a string or array")),
    }
}

fn messages_response_to_chat(payload: Value, requested_model: &str) -> Result<Value> {
    let obj = object(payload, "Messages response")?;
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for block in obj
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("Messages response has no content array"))?
    {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => content.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
            Some("tool_use") => tool_calls.push(json!({
                "id": block.get("id").cloned().unwrap_or_else(|| json!("call")),
                "type": "function",
                "function": {
                    "name": block.get("name").cloned().unwrap_or_else(|| json!("")),
                    "arguments": serde_json::to_string(block.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".to_string())
                }
            })),
            Some("thinking") | Some("redacted_thinking") => {}
            Some(kind) => return Err(invalid(format!("Messages response content `{kind}` is not portable"))),
            None => return Err(invalid("Messages response content has no type")),
        }
    }
    let mut message = json!({ "role": "assistant", "content": content });
    let has_tool_calls = !tool_calls.is_empty();
    if has_tool_calls {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    let stop = match obj.get("stop_reason").and_then(Value::as_str) {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        _ => "stop",
    };
    let mut chat = json!({
        "id": obj.get("id").cloned().unwrap_or_else(|| json!("msg_translated")),
        "object": "chat.completion",
        "created": 0,
        "model": requested_model,
        "choices": [{ "index": 0, "message": message, "finish_reason": stop }]
    });
    let usage = obj.get("usage");
    if let (Some(input), Some(output)) = (
        usage
            .and_then(|usage| usage.get("input_tokens"))
            .and_then(Value::as_u64),
        usage
            .and_then(|usage| usage.get("output_tokens"))
            .and_then(Value::as_u64),
    ) {
        chat["usage"] = json!({ "prompt_tokens": input, "completion_tokens": output, "total_tokens": input.saturating_add(output) });
    }
    Ok(chat)
}

fn responses_response_to_chat(payload: Value, requested_model: &str) -> Result<Value> {
    let obj = object(payload, "Responses response")?;
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for item in obj
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("Responses response has no output array"))?
    {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => for part in item.get("content").and_then(Value::as_array).unwrap_or(&Vec::new()) {
                if matches!(part.get("type").and_then(Value::as_str), Some("output_text" | "text")) {
                    content.push_str(part.get("text").and_then(Value::as_str).unwrap_or(""));
                }
            },
            Some("function_call") => tool_calls.push(json!({
                "id": item.get("call_id").or_else(|| item.get("id")).cloned().unwrap_or_else(|| json!("call")),
                "type": "function",
                "function": { "name": item.get("name").cloned().unwrap_or_else(|| json!("")), "arguments": item.get("arguments").cloned().unwrap_or_else(|| json!("{}")) }
            })),
            Some("reasoning") => {}
            Some(kind) => return Err(invalid(format!("Responses output `{kind}` is not portable"))),
            None => return Err(invalid("Responses output item has no type")),
        }
    }
    let mut message = json!({ "role": "assistant", "content": content });
    let has_tool_calls = !tool_calls.is_empty();
    if has_tool_calls {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    let mut chat = json!({
        "id": obj.get("id").cloned().unwrap_or_else(|| json!("resp_translated")), "object": "chat.completion", "created": obj.get("created_at").cloned().unwrap_or_else(|| json!(0)), "model": requested_model,
        "choices": [{ "index": 0, "message": message, "finish_reason": if has_tool_calls { "tool_calls" } else { "stop" } }]
    });
    // Chat usage is optional, so an unknown count is left out rather than sent as zero.
    let usage = obj.get("usage");
    if let (Some(input), Some(output)) = (
        usage
            .and_then(|usage| usage.get("input_tokens"))
            .and_then(Value::as_u64),
        usage
            .and_then(|usage| usage.get("output_tokens"))
            .and_then(Value::as_u64),
    ) {
        chat["usage"] = json!({ "prompt_tokens": input, "completion_tokens": output, "total_tokens": input.saturating_add(output) });
    }
    Ok(chat)
}

fn chat_response_to_messages(payload: Value, requested_model: &str) -> Result<Value> {
    let obj = object(payload, "Chat Completions response")?;
    let choice = Value::Object(obj.clone())
        .pointer("/choices/0")
        .cloned()
        .ok_or_else(|| invalid("Chat response has no first choice"))?;
    let message = choice
        .get("message")
        .ok_or_else(|| invalid("Chat choice has no message"))?;
    let mut content =
        chat_content_to_anthropic(message.get("content").cloned().unwrap_or(Value::Null))?;
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(arguments)
                .map_err(|_| invalid("upstream tool arguments are not valid JSON"))?;
            content.push(json!({ "type": "tool_use", "id": call.get("id").cloned().unwrap_or_else(|| json!("call")), "name": call.pointer("/function/name").cloned().unwrap_or_else(|| json!("")), "input": input }));
        }
    }
    let input = Value::Object(obj.clone())
        .pointer("/usage/prompt_tokens")
        .cloned()
        .unwrap_or_else(|| json!(0));
    let output = Value::Object(obj.clone())
        .pointer("/usage/completion_tokens")
        .cloned()
        .unwrap_or_else(|| json!(0));
    let stop_reason = match choice.get("finish_reason").and_then(Value::as_str) {
        Some("length") => "max_tokens",
        Some("tool_calls") => "tool_use",
        _ => "end_turn",
    };
    Ok(
        json!({ "id": obj.get("id").cloned().unwrap_or_else(|| json!("msg_translated")), "type": "message", "role": "assistant", "model": requested_model, "content": content, "stop_reason": stop_reason, "stop_sequence": null, "usage": { "input_tokens": input, "output_tokens": output } }),
    )
}

/// `text_cut_last` says whether the answer's last item is its text, when the provider
/// kept that order (Messages). A Chat message carries its calls after its text.
fn chat_response_to_responses(
    payload: Value,
    requested_model: &str,
    text_cut_last: Option<bool>,
) -> Result<Value> {
    let obj = object(payload, "Chat Completions response")?;
    let choice = Value::Object(obj.clone())
        .pointer("/choices/0")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let message = choice.get("message").cloned().unwrap_or_else(|| json!({}));
    let content = chat_content_to_responses(
        message.get("content").cloned().unwrap_or(Value::Null),
        "assistant",
    )?;
    let mut output = message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("reasoning"))
        .map(|part| {
            json!({
                "type": "reasoning",
                "id": translated_item_id("rs"),
                "status": "completed",
                "summary": part.get("summary").cloned().unwrap_or_else(|| json!([]))
            })
        })
        .collect::<Vec<_>>();
    let incomplete = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .and_then(incomplete_reason);
    let cut_short = incomplete.is_some();
    let mut calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // An output limit, content filter or refusal cuts the last item. A cut call's
    // arguments may stop mid-JSON, and a client runs every call it is handed, so that
    // call is left out.
    let text_last = text_cut_last.unwrap_or(calls.is_empty());
    let message_cut = cut_short && (text_last || calls.pop().is_none());
    // As in the stream, a message item exists only for real text. Claude refuses
    // an empty `output_text` when a client sends it back in the next turn.
    let has_text = content.as_array().into_iter().flatten().any(|part| {
        part.get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
    });
    if has_text {
        output.push(responses_message_item(
            &translated_item_id("msg"),
            if message_cut {
                "incomplete"
            } else {
                "completed"
            },
            content,
        ));
    }
    output.extend(calls.iter().map(|call| {
        responses_function_call_item(
            &call
                .get("id")
                .cloned()
                .unwrap_or_else(|| json!(translated_item_id("call"))),
            &call
                .pointer("/function/name")
                .cloned()
                .unwrap_or_else(|| json!("")),
            &call
                .pointer("/function/arguments")
                .cloned()
                .unwrap_or_else(|| json!("{}")),
        )
    }));
    let mut response = json!({ "id": obj.get("id").cloned().unwrap_or_else(|| json!("resp_translated")), "object": "response", "created_at": obj.get("created").cloned().unwrap_or_else(|| json!(0)), "status": if cut_short { "incomplete" } else { "completed" }, "model": requested_model, "output": output });
    if let Some(reason) = incomplete {
        response["incomplete_details"] = json!({ "reason": reason });
    }
    // An unknown count must not be metered as zero, as in the stream.
    let usage = obj.get("usage");
    if let (Some(input), Some(output_tokens)) = (
        usage
            .and_then(|usage| usage.get("prompt_tokens"))
            .and_then(Value::as_u64),
        usage
            .and_then(|usage| usage.get("completion_tokens"))
            .and_then(Value::as_u64),
    ) {
        response["usage"] = json!({ "input_tokens": input, "output_tokens": output_tokens, "total_tokens": input.saturating_add(output_tokens) });
    }
    Ok(response)
}

fn responses_message_item(id: &str, status: &str, content: Value) -> Value {
    json!({ "type": "message", "id": id, "status": status, "role": "assistant", "content": content })
}

/// Clients keep output items by id across a conversation, so each needs its own.
fn translated_item_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

fn responses_function_call_item(call_id: &Value, name: &Value, arguments: &Value) -> Value {
    json!({ "type": "function_call", "id": call_id, "call_id": call_id, "name": name, "arguments": arguments, "status": "completed" })
}

fn rename(obj: &mut Map<String, Value>, from: &str, to: &str) {
    if from == to {
        return;
    }
    if let Some(value) = obj.remove(from) {
        obj.insert(to.to_string(), value);
    }
}

fn content_is_empty(content: &Value) -> bool {
    matches!(content, Value::Null)
        || matches!(content, Value::String(value) if value.is_empty())
        || matches!(content, Value::Array(value) if value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_tools_round_trip_through_messages() {
        let request = json!({
            "model": "model", "max_completion_tokens": 100,
            "messages": [
                { "role": "system", "content": "Be concise" },
                { "role": "assistant", "content": null, "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "weather", "arguments": "{\"city\":\"SF\"}" } }] },
                { "role": "tool", "tool_call_id": "call_1", "content": "sunny" }
            ],
            "tools": [{ "type": "function", "function": { "name": "weather", "parameters": { "type": "object" } } }]
        });
        let messages = translate_request(
            request,
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
        )
        .unwrap();
        assert_eq!(messages["system"][0]["text"], "Be concise");
        assert_eq!(messages["messages"][0]["content"][0]["type"], "tool_use");
        assert_eq!(messages["messages"][1]["content"][0]["type"], "tool_result");
        assert_eq!(messages["tools"][0]["input_schema"]["type"], "object");
    }

    #[test]
    fn responses_string_input_becomes_chat_message() {
        let translated = translate_request(
            json!({ "model": "model", "input": "hello", "max_output_tokens": 42 }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap();
        assert_eq!(
            translated["messages"][0],
            json!({ "role": "user", "content": "hello" })
        );
        assert_eq!(translated["max_completion_tokens"], 42);
    }

    #[test]
    fn named_tool_choice_translates_between_responses_and_chat() {
        let chat = translate_request(
            json!({
                "model": "model",
                "input": "use the tool",
                "tool_choice": {"type": "function", "name": "get_code"}
            }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap();
        assert_eq!(
            chat["tool_choice"],
            json!({"type": "function", "function": {"name": "get_code"}})
        );

        let responses = translate_request(
            json!({
                "model": "model",
                "messages": [],
                "tool_choice": {"type": "function", "function": {"name": "get_code"}}
            }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
        )
        .unwrap();
        assert_eq!(
            responses["tool_choice"],
            json!({"type": "function", "name": "get_code"})
        );
    }

    #[test]
    fn chat_reasoning_and_text_become_responses_output_items() {
        let translated = translate_response(
            json!({
                "id": "chatcmpl_1",
                "created": 1,
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "brief rationale"}]},
                            {"type": "text", "text": "ALIEN_OK"}
                        ]
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 2, "completion_tokens": 3}
            }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "gpt-oss-120b",
        )
        .unwrap();

        assert_eq!(translated["output"][0]["type"], "reasoning");
        assert_eq!(
            translated["output"][0]["summary"][0]["text"],
            "brief rationale"
        );
        assert_eq!(translated["output"][1]["content"][0]["text"], "ALIEN_OK");
    }

    #[test]
    fn unsigned_chat_reasoning_is_omitted_from_messages_but_text_is_preserved() {
        let translated = translate_response(
            json!({
                "id": "chatcmpl_1",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "brief rationale"}]},
                            {"type": "text", "text": "ALIEN_OK"}
                        ]
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 2, "completion_tokens": 3}
            }),
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
            "gpt-oss-120b",
        )
        .unwrap();

        assert_eq!(
            translated["content"],
            json!([{"type": "text", "text": "ALIEN_OK"}])
        );
    }

    #[test]
    fn optional_openai_output_limits_become_required_messages_limits() {
        for (source, request) in [
            (
                WireProtocol::ChatCompletions,
                json!({ "model": "model", "messages": [{ "role": "user", "content": "hello" }] }),
            ),
            (
                WireProtocol::ChatCompletions,
                json!({ "model": "model", "max_completion_tokens": null, "messages": [{ "role": "user", "content": "hello" }] }),
            ),
            (
                WireProtocol::Responses,
                json!({ "model": "model", "input": "hello" }),
            ),
            (
                WireProtocol::Responses,
                json!({ "model": "model", "max_output_tokens": null, "input": "hello" }),
            ),
        ] {
            let translated = translate_request(request, source, WireProtocol::Messages).unwrap();

            assert_eq!(translated["max_tokens"], DEFAULT_MAX_OUTPUT_TOKENS);
        }
    }

    #[test]
    fn explicit_openai_output_limits_are_preserved_for_messages() {
        for (source, request) in [
            (
                WireProtocol::ChatCompletions,
                json!({ "model": "model", "max_completion_tokens": 123, "messages": [] }),
            ),
            (
                WireProtocol::Responses,
                json!({ "model": "model", "max_output_tokens": 456, "input": "hello" }),
            ),
        ] {
            let expected = match source {
                WireProtocol::ChatCompletions => 123,
                WireProtocol::Responses => 456,
                WireProtocol::Messages => unreachable!(),
            };
            let translated = translate_request(request, source, WireProtocol::Messages).unwrap();

            assert_eq!(translated["max_tokens"], expected);
        }
    }

    #[test]
    fn stateful_responses_input_is_rejected_instead_of_losing_context() {
        let error = translate_request(
            json!({ "model": "model", "input": "continue", "previous_response_id": "resp_1" }),
            WireProtocol::Responses,
            WireProtocol::Messages,
        )
        .unwrap_err();
        assert!(error.to_string().contains("previous_response_id"));
    }

    #[test]
    fn explicitly_stateless_responses_options_are_accepted() {
        let translated = translate_request(
            json!({ "model": "model", "input": "hello", "store": false, "truncation": "disabled" }),
            WireProtocol::Responses,
            WireProtocol::Messages,
        )
        .unwrap();
        assert!(translated.get("store").is_none());
        assert!(translated.get("truncation").is_none());
    }

    #[test]
    fn reasoning_effort_none_needs_no_reasoning_in_messages() {
        let translated = translate_request(
            json!({ "model": "model", "input": "hello", "reasoning": { "effort": "none" } }),
            WireProtocol::Responses,
            WireProtocol::Messages,
        )
        .unwrap();
        assert!(translated.get("reasoning_effort").is_none());
        assert!(translated.get("thinking").is_none());

        let error = translate_request(
            json!({ "model": "model", "input": "hello", "reasoning": { "effort": "high" } }),
            WireProtocol::Responses,
            WireProtocol::Messages,
        )
        .unwrap_err();
        assert!(error.to_string().contains("reasoning_effort"));
    }

    #[test]
    fn response_verbosity_is_rejected_instead_of_silently_dropped() {
        let error = translate_request(
            json!({ "model": "model", "input": "hello", "text": { "verbosity": "low" } }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap_err();
        assert!(error.to_string().contains("verbosity"));
    }

    #[test]
    fn non_function_responses_tool_is_rejected() {
        let error = translate_request(
            json!({ "model": "model", "input": "search", "tools": [{ "type": "web_search_preview" }] }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        ).unwrap_err();
        assert!(error.to_string().contains("built-in Responses tools"));
    }

    #[test]
    fn malformed_tool_arguments_fail_before_upstream() {
        let error = translate_request(
            json!({ "model": "model", "messages": [{ "role": "assistant", "tool_calls": [{ "id": "call_1", "function": { "name": "x", "arguments": "not json" } }] }] }),
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
        ).unwrap_err();
        assert!(error.to_string().contains("not valid JSON"));
    }

    #[test]
    fn anthropic_usage_and_tool_call_become_chat_response() {
        let translated = translate_response(
            json!({ "id": "msg_1", "content": [{ "type": "tool_use", "id": "call_1", "name": "weather", "input": { "city": "SF" } }], "stop_reason": "tool_use", "usage": { "input_tokens": 7, "output_tokens": 3 } }),
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "byo/claude",
        ).unwrap();
        assert_eq!(translated["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            translated["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "weather"
        );
        assert_eq!(translated["usage"]["total_tokens"], 10);
        assert_eq!(translated["model"], "byo/claude");
    }

    #[test]
    fn fragmented_messages_sse_becomes_chat_completions_sse() {
        let mut translator = SseTranslator::new(
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "byo/claude",
        );
        assert!(translator
            .push(b"event: content_block_delta\ndata: {\"type\":\"content_block_")
            .unwrap()
            .is_empty());
        let output = translator
            .push(b"delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n")
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("chat.completion.chunk"));
        assert!(
            output.contains("\\\"content\\\":\\\"hi\\\"") || output.contains("\"content\":\"hi\"")
        );
        assert!(translator.finish().unwrap().is_empty());
    }

    #[test]
    fn crlf_delimited_sse_is_translated() {
        let mut translator = SseTranslator::new(
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "byo/claude",
        );
        let output = translator
            .push(b"event: content_block_delta\r\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\r\n\r\n")
            .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("chat.completion.chunk"));
        assert!(translator.finish().unwrap().is_empty());
    }

    /// Streaming Responses requests as Codex CLI 0.155 sends them. Turn 1 carries
    /// messages only, and turn 2 adds the model's `function_call` and its output.
    const CODEX_TURN_1: &str = include_str!("../tests/fixtures/codex-responses-turn-1.json");
    const CODEX_TURN_2: &str = include_str!("../tests/fixtures/codex-responses-turn-2.json");
    /// A Claude Sonnet 4.6 Messages stream from Bedrock: text, then two parallel tool calls.
    const CLAUDE_TOOL_USE_STREAM: &str =
        include_str!("../tests/fixtures/claude-tool-use-stream.sse");

    fn sse_events(bytes: &[u8]) -> Vec<Value> {
        String::from_utf8(bytes.to_vec())
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    fn sorted_keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn codex_responses_requests_translate_to_messages() {
        for (fixture, turn) in [(CODEX_TURN_1, 1), (CODEX_TURN_2, 2)] {
            let request: Value = serde_json::from_str(fixture).unwrap();
            let instructions = request["instructions"].clone();
            let developer_parts = request["input"][0]["content"].as_array().unwrap().len();

            let messages =
                translate_request(request, WireProtocol::Responses, WireProtocol::Messages)
                    .unwrap_or_else(|error| panic!("turn {turn} must translate: {error}"));

            assert_eq!(
                sorted_keys(&messages),
                [
                    "max_tokens",
                    "messages",
                    "model",
                    "stream",
                    "system",
                    "tool_choice",
                    "tools"
                ],
                "turn {turn}"
            );
            assert_eq!(messages["tool_choice"], json!({ "type": "auto" }));
            assert_eq!(messages["system"][0]["text"], instructions);
            assert_eq!(
                messages["system"].as_array().unwrap().len(),
                1 + developer_parts
            );
            let names: Vec<&str> = messages["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            assert_eq!(
                names,
                ["request_user_input", "search_logs", "read_deployment"]
            );
            let turns = messages["messages"].as_array().unwrap();
            assert!(turns
                .iter()
                .flat_map(|turn| turn["content"].as_array().unwrap())
                .all(|block| block.get("id").is_none() || block["type"] == "tool_use"));
            assert_eq!(
                turns[1]["content"][0]["text"],
                "Why did the deployment fail?"
            );
            if turn == 2 {
                assert_eq!(
                    turns[2],
                    json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "call_1", "name": "search_logs", "input": { "query": "error" } }] })
                );
                assert_eq!(
                    turns[3],
                    json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "call_1", "content": "3 errors found" }] })
                );
                assert_eq!(turns.len(), 4);
            } else {
                assert_eq!(turns.len(), 2);
            }
        }
    }

    #[test]
    fn parallel_tool_calls_false_disables_parallel_tool_use_in_messages() {
        let tools =
            json!([{ "type": "function", "function": { "name": "lookup", "parameters": {} } }]);
        for (parallel, tool_choice, expected) in [
            (
                json!(false),
                None,
                Some(json!({ "type": "auto", "disable_parallel_tool_use": true })),
            ),
            (
                json!(false),
                Some(json!("required")),
                Some(json!({ "type": "any", "disable_parallel_tool_use": true })),
            ),
            (
                json!(false),
                Some(json!({ "type": "function", "function": { "name": "lookup" } })),
                Some(
                    json!({ "type": "tool", "name": "lookup", "disable_parallel_tool_use": true }),
                ),
            ),
            (
                json!(false),
                Some(json!("none")),
                Some(json!({ "type": "none" })),
            ),
            (json!(true), None, None),
            (
                json!(true),
                Some(json!("auto")),
                Some(json!({ "type": "auto" })),
            ),
        ] {
            let mut request = json!({ "model": "model", "messages": [], "tools": tools, "parallel_tool_calls": parallel });
            if let Some(choice) = tool_choice.clone() {
                request["tool_choice"] = choice;
            }
            let translated = translate_request(
                request,
                WireProtocol::ChatCompletions,
                WireProtocol::Messages,
            )
            .unwrap();
            assert!(translated.get("parallel_tool_calls").is_none());
            assert_eq!(
                translated.get("tool_choice").cloned(),
                expected,
                "parallel_tool_calls {parallel} with tool_choice {tool_choice:?}"
            );
        }

        let without_tools = translate_request(
            json!({ "model": "model", "messages": [], "parallel_tool_calls": false }),
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
        )
        .unwrap();
        assert!(without_tools.get("tool_choice").is_none());
        assert!(without_tools.get("parallel_tool_calls").is_none());

        let error = translate_request(
            json!({ "model": "model", "messages": [], "parallel_tool_calls": "yes" }),
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
        )
        .unwrap_err();
        assert!(error.to_string().contains("parallel_tool_calls"));
    }

    #[test]
    fn responses_fields_beyond_the_hints_are_still_refused() {
        for (request, field) in [
            (
                json!({ "model": "model", "input": "hi", "store": false, "include": ["message.output_text.logprobs"] }),
                "include",
            ),
            (
                json!({ "model": "model", "input": "hi", "include": ["reasoning.encrypted_content"] }),
                "include",
            ),
            (
                json!({ "model": "model", "input": "hi", "reasoning": { "generate_summary": "auto" } }),
                "generate_summary",
            ),
            (
                json!({ "model": "model", "input": "hi", "metadata": { "team": "a" } }),
                "metadata",
            ),
            (
                json!({ "model": "model", "input": "hi", "context_management": [] }),
                "context_management",
            ),
        ] {
            let error = translate_request(request, WireProtocol::Responses, WireProtocol::Messages)
                .unwrap_err();
            assert!(
                error.to_string().contains(field),
                "`{field}` must be refused: {error}"
            );
        }
    }

    #[test]
    fn claude_tool_use_stream_becomes_responses_output_items() {
        let mut translator = SseTranslator::new(
            WireProtocol::Messages,
            WireProtocol::Responses,
            "claude-sonnet-4.6",
        );
        // Small transport chunks split SSE frames mid-JSON, as a real network does.
        let mut output = Vec::new();
        for chunk in CLAUDE_TOOL_USE_STREAM.as_bytes().chunks(7) {
            output.extend(translator.push(chunk).unwrap());
        }
        output.extend(translator.finish().unwrap());
        let events = sse_events(&output);

        let kinds: Vec<&str> = events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect();
        let mut expected = vec![
            "response.created",
            "response.output_item.added",
            "response.content_part.added",
        ];
        expected.extend(["response.output_text.delta"; 9]);
        expected.push("response.output_item.added");
        expected.extend(["response.function_call_arguments.delta"; 5]);
        expected.extend([
            "response.output_item.added",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.function_call_arguments.done",
            "response.output_item.done",
            "response.function_call_arguments.done",
            "response.output_item.done",
            "response.completed",
        ]);
        assert_eq!(kinds, expected);

        let text = "I'll search the logs and read the deployment simultaneously to investigate the failure!";
        let done: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .collect();
        assert_eq!(
            done.iter()
                .map(|event| event["output_index"].clone())
                .collect::<Vec<_>>(),
            [json!(0), json!(1), json!(2)]
        );
        assert_eq!(done[0]["item"]["type"], "message");
        assert_eq!(done[0]["item"]["content"][0]["text"], text);
        assert_eq!(
            done[1]["item"],
            json!({ "type": "function_call", "id": "toolu_bdrk_01AZoNUemW9mFnJkJp33vF1a", "call_id": "toolu_bdrk_01AZoNUemW9mFnJkJp33vF1a", "name": "search_logs", "arguments": "{\"query\": \"error failure failed\"}", "status": "completed" })
        );
        // Anthropic streams a tool with no input as an empty JSON fragment.
        assert_eq!(done[2]["item"]["name"], "read_deployment");
        assert_eq!(done[2]["item"]["arguments"], "{}");

        let completed = &events.last().unwrap()["response"];
        assert_eq!(
            completed["id"],
            "msg_bdrk_26fgz45zcbas5poz3xidbhak5nsfm5amda5v4kdinrskspiqsveq"
        );
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["model"], "claude-sonnet-4.6");
        assert_eq!(
            completed["output"],
            Value::Array(done.iter().map(|event| event["item"].clone()).collect())
        );
        assert_eq!(
            completed["usage"],
            json!({ "input_tokens": 615, "output_tokens": 90, "total_tokens": 705 })
        );

        let added_call = events
            .iter()
            .find(|event| {
                event["type"] == "response.output_item.added" && event["output_index"] == 1
            })
            .unwrap();
        assert_eq!(added_call["item"]["call_id"], done[1]["item"]["call_id"]);
        let arguments: String = events
            .iter()
            .filter(|event| {
                event["type"] == "response.function_call_arguments.delta"
                    && event["output_index"] == 1
            })
            .map(|event| event["delta"].as_str().unwrap())
            .collect();
        assert_eq!(arguments, done[1]["item"]["arguments"]);
    }

    #[test]
    fn claude_tool_only_stream_has_no_message_item() {
        // The captured stream without its text block (content block 0).
        let tool_only: String = CLAUDE_TOOL_USE_STREAM
            .split_inclusive("\n\n")
            .filter(|frame| !frame.contains("\"index\":0"))
            .collect();
        let mut translator = SseTranslator::new(
            WireProtocol::Messages,
            WireProtocol::Responses,
            "claude-sonnet-4.6",
        );
        let events = sse_events(&translator.push(tool_only.as_bytes()).unwrap());

        let added: Vec<(Value, Value)> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .map(|event| (event["output_index"].clone(), event["item"]["type"].clone()))
            .collect();
        assert_eq!(
            added,
            [
                (json!(0), json!("function_call")),
                (json!(1), json!("function_call"))
            ]
        );
        let completed = &events.last().unwrap()["response"];
        assert_eq!(
            completed["output"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["name"].clone())
                .collect::<Vec<_>>(),
            [json!("search_logs"), json!("read_deployment")]
        );
        assert!(!events.iter().any(|event| event["type"]
            .as_str()
            .unwrap()
            .starts_with("response.content_part")));
    }

    fn translate_stream(source: WireProtocol, stream: &str) -> Vec<Value> {
        let mut translator = SseTranslator::new(source, WireProtocol::Responses, "model");
        let mut output = translator.push(stream.as_bytes()).unwrap();
        output.extend(translator.finish().unwrap());
        sse_events(&output)
    }

    fn message_item_ids(events: &[Value]) -> Vec<Value> {
        events
            .iter()
            .flat_map(|event| {
                [
                    event.get("item_id").cloned(),
                    event.pointer("/item/id").cloned(),
                    event.pointer("/response/output/0/id").cloned(),
                ]
            })
            .flatten()
            .filter(|id| id.as_str().is_some_and(|id| id.starts_with("msg_")))
            .collect()
    }

    #[test]
    fn each_streamed_message_item_has_its_own_id() {
        let first = message_item_ids(&translate_stream(
            WireProtocol::Messages,
            CLAUDE_TOOL_USE_STREAM,
        ));
        let second = message_item_ids(&translate_stream(
            WireProtocol::Messages,
            CLAUDE_TOOL_USE_STREAM,
        ));
        // added, the content part, 9 deltas, the text and part done, item done, completed.
        assert_eq!(first.len(), 15);
        assert!(first.iter().all(|id| *id == first[0]));
        assert!(second.iter().all(|id| *id == second[0]));
        assert_ne!(first[0], second[0]);
    }

    #[test]
    fn each_translated_response_item_has_its_own_id() {
        let response = json!({
            "id": "chatcmpl_1",
            "choices": [{
                "message": { "role": "assistant", "content": [
                    { "type": "reasoning", "summary": [] },
                    { "type": "text", "text": "ok" }
                ] },
                "finish_reason": "stop"
            }]
        });
        let translate = || {
            translate_response(
                response.clone(),
                WireProtocol::ChatCompletions,
                WireProtocol::Responses,
                "model",
            )
            .unwrap()
        };
        let (first, second) = (translate(), translate());
        for index in [0, 1] {
            assert_ne!(
                first["output"][index]["id"], second["output"][index]["id"],
                "output item {index}"
            );
        }
        assert!(first["output"][1]["id"]
            .as_str()
            .unwrap()
            .starts_with("msg_"));
    }

    #[test]
    fn claude_max_tokens_inside_a_tool_call_ends_incomplete_without_the_cut_call() {
        // The captured stream, cut by the output limit while the first call's arguments
        // are still `{"query": "err`.
        let frames: Vec<&str> = CLAUDE_TOOL_USE_STREAM.split_inclusive("\n\n").collect();
        let cut = frames
            .iter()
            .position(|frame| frame.contains("\\\"err"))
            .unwrap();
        let mut stream: String = frames[..=cut].concat();
        stream.push_str(concat!(
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":40}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ));
        let events = translate_stream(WireProtocol::Messages, &stream);

        assert!(!events.iter().any(|event| {
            event["type"] == "response.function_call_arguments.done"
                || event.pointer("/item/type") == Some(&json!("function_call"))
                    && event["type"] == "response.output_item.done"
                || event["type"] == "response.completed"
        }));
        let done: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| &event["item"])
            .collect();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["type"], "message");
        assert_eq!(done[0]["status"], "completed");
        let last = events.last().unwrap();
        assert_eq!(last["type"], "response.incomplete");
        assert_eq!(last["response"]["status"], "incomplete");
        assert_eq!(
            last["response"]["incomplete_details"],
            json!({ "reason": "max_output_tokens" })
        );
        assert_eq!(last["response"]["output"], json!([done[0]]));
        assert_eq!(
            last["response"]["usage"],
            json!({ "input_tokens": 615, "output_tokens": 40, "total_tokens": 655 })
        );
    }

    #[test]
    fn chat_length_stop_inside_text_ends_incomplete() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"The deploy\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        let done = events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .unwrap();
        assert_eq!(done["item"]["status"], "incomplete");
        assert_eq!(done["item"]["content"][0]["text"], "The deploy");
        let last = events.last().unwrap();
        assert_eq!(last["type"], "response.incomplete");
        assert_eq!(
            last["response"]["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert_eq!(last["response"]["output"][0], done["item"]);
    }

    #[test]
    fn a_stream_without_provider_usage_completes_without_usage() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        let completed = events.last().unwrap();
        assert_eq!(completed["type"], "response.completed");
        assert!(completed["response"].get("usage").is_none());
    }

    #[test]
    fn tools_without_a_description_carry_none_across_protocols() {
        let responses_tools = json!([
            { "type": "function", "name": "search_logs", "parameters": { "type": "object" } },
            { "type": "function", "name": "read_deployment", "description": null, "parameters": { "type": "object" } }
        ]);
        let messages = translate_request(
            json!({ "model": "model", "input": "hi", "tools": responses_tools.clone() }),
            WireProtocol::Responses,
            WireProtocol::Messages,
        )
        .unwrap();
        for tool in messages["tools"].as_array().unwrap() {
            assert_eq!(sorted_keys(tool), ["input_schema", "name"]);
        }
        let chat_from_responses = translate_request(
            json!({ "model": "model", "input": "hi", "tools": responses_tools }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap();
        for tool in chat_from_responses["tools"].as_array().unwrap() {
            assert!(tool["function"].get("description").is_none());
        }

        let chat_tools = json!([
            { "type": "function", "function": { "name": "search_logs", "parameters": { "type": "object" } } },
            { "type": "function", "function": { "name": "read_deployment", "description": null, "parameters": { "type": "object" } } }
        ]);
        let messages_from_chat = translate_request(
            json!({ "model": "model", "messages": [{ "role": "user", "content": "hi" }], "tools": chat_tools.clone() }),
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
        )
        .unwrap();
        for tool in messages_from_chat["tools"].as_array().unwrap() {
            assert_eq!(sorted_keys(tool), ["input_schema", "name"]);
        }
        let responses = translate_request(
            json!({ "model": "model", "messages": [{ "role": "user", "content": "hi" }], "tools": chat_tools }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
        )
        .unwrap();
        for tool in responses["tools"].as_array().unwrap() {
            assert!(tool.get("description").is_none());
        }

        let chat = translate_request(
            json!({ "model": "model", "max_tokens": 10, "messages": [{ "role": "user", "content": "hi" }], "tools": [
                { "name": "search_logs", "input_schema": { "type": "object" } },
                { "name": "read_deployment", "description": null, "input_schema": { "type": "object" } }
            ] }),
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
        )
        .unwrap();
        for tool in chat["tools"].as_array().unwrap() {
            assert!(tool["function"].get("description").is_none());
        }
    }

    #[test]
    fn claude_max_tokens_response_is_incomplete_without_the_cut_call() {
        let response = json!({
            "id": "msg_1", "type": "message", "role": "assistant",
            "content": [
                { "type": "text", "text": "Searching." },
                { "type": "tool_use", "id": "toolu_1", "name": "read_deployment", "input": {} },
                { "type": "tool_use", "id": "toolu_2", "name": "search_logs", "input": {} }
            ],
            "stop_reason": "max_tokens",
            "usage": { "input_tokens": 615, "output_tokens": 50 }
        });
        let translated = translate_response(
            response,
            WireProtocol::Messages,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        assert_eq!(translated["status"], "incomplete");
        assert_eq!(
            translated["incomplete_details"],
            json!({ "reason": "max_output_tokens" })
        );
        let output = translated["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["type"], "message");
        assert_eq!(output[0]["status"], "completed");
        assert_eq!(output[1]["call_id"], "toolu_1");
        assert_eq!(translated["usage"]["total_tokens"], 665);
    }

    #[test]
    fn claude_max_tokens_in_text_after_a_call_keeps_the_call() {
        let response = json!({
            "id": "msg_1", "type": "message", "role": "assistant",
            "content": [
                { "type": "tool_use", "id": "toolu_1", "name": "read_deployment", "input": { "id": "dep_1" } },
                { "type": "text", "text": "While that runs, the deploy" }
            ],
            "stop_reason": "max_tokens",
            "usage": { "input_tokens": 615, "output_tokens": 50 }
        });
        let translated = translate_response(
            response,
            WireProtocol::Messages,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        assert_eq!(translated["status"], "incomplete");
        let output = translated["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["type"], "message");
        assert_eq!(output[0]["status"], "incomplete");
        assert_eq!(output[1]["call_id"], "toolu_1");
        assert_eq!(output[1]["arguments"], "{\"id\":\"dep_1\"}");
    }

    #[test]
    fn chat_length_stop_leaves_out_every_interleaved_call_it_cut() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"search_logs\",\"arguments\":\"{\\\"query\\\":\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"read_deployment\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"call_c\",\"type\":\"function\",\"function\":{\"name\":\"search_logs\",\"arguments\":\"{\\\"q\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        let done: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .collect();
        assert_eq!(done.len(), 1, "{events:#?}");
        assert_eq!(done[0]["item"]["call_id"], "call_b");
        let last = events.last().unwrap();
        assert_eq!(last["type"], "response.incomplete");
        assert_eq!(last["response"]["output"], json!([done[0]["item"]]));
    }

    #[test]
    fn chat_length_response_without_usage_is_incomplete_and_has_no_usage() {
        let translated = translate_response(
            json!({
                "id": "chatcmpl_1",
                "choices": [{ "message": { "role": "assistant", "content": "The deploy" }, "finish_reason": "length" }]
            }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        assert_eq!(translated["status"], "incomplete");
        assert_eq!(
            translated["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert_eq!(translated["output"][0]["status"], "incomplete");
        assert_eq!(translated["output"][0]["content"][0]["text"], "The deploy");
        assert!(translated.get("usage").is_none());
    }

    #[test]
    fn messages_response_without_usage_reaches_chat_without_usage() {
        let chat = translate_response(
            json!({ "id": "msg_1", "content": [{ "type": "text", "text": "ok" }], "stop_reason": "end_turn" }),
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "model",
        )
        .unwrap();
        assert_eq!(chat["choices"][0]["message"]["content"], "ok");
        assert!(chat.get("usage").is_none());
    }

    #[test]
    fn tool_only_response_has_no_message_item() {
        let translated = translate_response(
            json!({
                "id": "msg_1",
                "content": [{ "type": "tool_use", "id": "toolu_1", "name": "search_logs", "input": { "query": "error" } }],
                "stop_reason": "tool_use",
                "usage": { "input_tokens": 10, "output_tokens": 5 }
            }),
            WireProtocol::Messages,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        let output = translated["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[0]["arguments"], "{\"query\":\"error\"}");
    }

    /// How a translated Responses stream ended for its client.
    #[derive(Debug)]
    enum Ending {
        /// The body closed after the events, without `response.failed`.
        Clean,
        /// The translator returned an error, which aborts the client's body.
        Aborted(String),
        /// The client was sent `response.failed` with this error message.
        Failed(String),
    }

    /// Push `stream` one SSE frame at a time, as a provider sends it, and keep what the
    /// client receives and how its body ends.
    fn translate_to_end(source: WireProtocol, stream: &str) -> (Vec<Value>, Ending) {
        let mut translator = SseTranslator::new(source, WireProtocol::Responses, "model");
        let mut output = Vec::new();
        for frame in stream.split_inclusive("\n\n") {
            match translator.push(frame.as_bytes()) {
                Ok(bytes) => output.extend(bytes),
                Err(error) => return (sse_events(&output), Ending::Aborted(error.to_string())),
            }
        }
        if let Err(error) = translator.finish().map(|bytes| output.extend(bytes)) {
            return (sse_events(&output), Ending::Aborted(error.to_string()));
        }
        let events = sse_events(&output);
        let Some(failed) = events
            .iter()
            .position(|event| event["type"] == "response.failed")
        else {
            return (events, Ending::Clean);
        };
        assert_eq!(events[0]["type"], "response.created", "{events:?}");
        assert_eq!(failed, events.len() - 1, "{events:?}");
        let message = events[failed]["response"]["error"]["message"].to_string();
        (events, Ending::Failed(message))
    }

    fn assert_failed(ending: Ending, expected: &str) {
        let Ending::Failed(message) = ending else {
            panic!("the client must get response.failed, got {ending:?}");
        };
        assert!(message.contains(expected), "{message}");
    }

    fn assert_aborted(ending: Ending, expected: &str) {
        let Ending::Aborted(message) = ending else {
            panic!("the client body must abort, got {ending:?}");
        };
        assert!(message.contains(expected), "{message}");
    }

    const CHAT_HALF_TOOL_CALL: &str = "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"search_logs\",\"arguments\":\"{\\\"query\\\":\"}}]},\"finish_reason\":null}]}\n\n";

    fn hands_out_a_finished_call(events: &[Value]) -> bool {
        events.iter().any(|event| {
            event["type"] == "response.function_call_arguments.done"
                || event["type"] == "response.output_item.done"
                    && event.pointer("/item/type") == Some(&json!("function_call"))
        })
    }

    fn ends_the_response(events: &[Value]) -> bool {
        events.iter().any(|event| {
            event["type"] == "response.completed" || event["type"] == "response.incomplete"
        })
    }

    #[test]
    fn chat_error_chunk_fails_the_stream() {
        let stream = format!(
            "{CHAT_HALF_TOOL_CALL}{}{}",
            "data: {\"error\":{\"message\":\"upstream overloaded\",\"type\":\"server_error\"}}\n\n",
            "data: [DONE]\n\n",
        );
        let (events, failure) = translate_to_end(WireProtocol::ChatCompletions, &stream);
        assert_failed(failure, "reported an error in the middle of the stream");
        assert!(!hands_out_a_finished_call(&events));
        assert!(!ends_the_response(&events));
    }

    #[test]
    fn chat_done_without_a_stop_reason_fails_the_stream() {
        let stream = format!("{CHAT_HALF_TOOL_CALL}data: [DONE]\n\n");
        let (events, failure) = translate_to_end(WireProtocol::ChatCompletions, &stream);
        assert_failed(failure, "ended the stream before the answer finished");
        assert!(!hands_out_a_finished_call(&events));
        assert!(!ends_the_response(&events));
    }

    #[test]
    fn a_provider_body_that_just_stops_fails_the_stream() {
        for source in [WireProtocol::ChatCompletions, WireProtocol::Messages] {
            let (events, failure) = translate_to_end(source, "");
            assert_aborted(failure, "ended the stream before the answer finished");
            assert!(events.is_empty());
        }
        let (events, failure) =
            translate_to_end(WireProtocol::ChatCompletions, CHAT_HALF_TOOL_CALL);
        assert_failed(failure, "ended the stream before the answer finished");
        assert!(!hands_out_a_finished_call(&events));
        assert!(!ends_the_response(&events));
        let frames: Vec<&str> = CLAUDE_TOOL_USE_STREAM.split_inclusive("\n\n").collect();
        let cut = frames
            .iter()
            .position(|frame| frame.contains("\\\"err"))
            .unwrap();
        let (events, failure) = translate_to_end(WireProtocol::Messages, &frames[..=cut].concat());
        assert_failed(failure, "ended the stream before the answer finished");
        assert!(!hands_out_a_finished_call(&events));
    }

    #[test]
    fn chat_and_messages_clients_still_see_a_body_that_just_stops_as_before() {
        for (source, destination) in [
            (WireProtocol::Messages, WireProtocol::ChatCompletions),
            (WireProtocol::ChatCompletions, WireProtocol::Messages),
        ] {
            let mut translator = SseTranslator::new(source, destination, "model");
            assert!(translator.finish().unwrap().is_empty());
        }
    }

    #[test]
    fn messages_error_event_fails_a_responses_stream() {
        let frames: Vec<&str> = CLAUDE_TOOL_USE_STREAM.split_inclusive("\n\n").collect();
        let cut = frames
            .iter()
            .position(|frame| frame.contains("\\\"err"))
            .unwrap();
        let mut stream: String = frames[..=cut].concat();
        stream.push_str("event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"The customer model provider interrupted the response\"}}\n\n");
        let (events, failure) = translate_to_end(WireProtocol::Messages, &stream);
        assert_failed(failure, "reported an error in the middle of the stream");
        assert!(!hands_out_a_finished_call(&events));
    }

    #[test]
    fn index_less_tool_calls_in_one_chunk_stay_separate() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[",
                "{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"search_logs\",\"arguments\":\"{\\\"query\\\":\\\"a\\\"}\"}},",
                "{\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"read_deployment\",\"arguments\":\"{}\"}}",
                "]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        let calls: Vec<Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| {
                json!([
                    event["item"]["call_id"],
                    event["item"]["name"],
                    event["item"]["arguments"]
                ])
            })
            .collect();
        assert_eq!(
            calls,
            [
                json!(["call_a", "search_logs", "{\"query\":\"a\"}"]),
                json!(["call_b", "read_deployment", "{}"])
            ]
        );
    }

    #[test]
    fn a_named_tool_call_with_neither_index_nor_id_opens_a_call() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"type\":\"function\",\"function\":{\"name\":\"search_logs\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        assert_eq!(
            calls_with_generated_ids(&events),
            [json!(["search_logs", "{}"])]
        );
    }

    #[test]
    fn content_filter_and_refusal_end_incomplete() {
        let chat = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Part\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        let claude = translate_stream(
            WireProtocol::Messages,
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Part\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":2}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ),
        );
        for events in [chat, claude] {
            let last = events.last().unwrap();
            assert_eq!(last["type"], "response.incomplete");
            assert_eq!(
                last["response"]["incomplete_details"],
                json!({ "reason": "content_filter" })
            );
        }

        let chat_response = translate_response(
            json!({ "id": "chatcmpl_1", "choices": [{ "message": { "role": "assistant", "content": "Part" }, "finish_reason": "content_filter" }] }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        let claude_response = translate_response(
            json!({ "id": "msg_1", "content": [{ "type": "text", "text": "Part" }], "stop_reason": "refusal", "usage": { "input_tokens": 5, "output_tokens": 2 } }),
            WireProtocol::Messages,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        for response in [chat_response, claude_response] {
            assert_eq!(response["status"], "incomplete");
            assert_eq!(
                response["incomplete_details"],
                json!({ "reason": "content_filter" })
            );
        }
    }

    #[test]
    fn a_reasoning_summary_is_dropped_only_when_nothing_reasons() {
        for reasoning in [
            json!({ "summary": "auto" }),
            json!({ "effort": "none", "summary": "auto" }),
        ] {
            translate_request(
                json!({ "model": "model", "input": "hi", "reasoning": reasoning }),
                WireProtocol::Responses,
                WireProtocol::ChatCompletions,
            )
            .unwrap();
        }
        let error = translate_request(
            json!({ "model": "model", "input": "hi", "reasoning": { "effort": "high", "summary": "auto" } }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap_err();
        assert!(error.to_string().contains("`summary`"), "{error}");
    }

    #[test]
    fn non_integer_usage_counts_are_omitted_from_answers() {
        let responses = translate_response(
            json!({ "id": "chatcmpl_1", "choices": [{ "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }], "usage": { "prompt_tokens": null, "completion_tokens": 3 } }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        assert!(responses.get("usage").is_none());
        let chat = translate_response(
            json!({ "id": "msg_1", "content": [{ "type": "text", "text": "ok" }], "stop_reason": "end_turn", "usage": { "input_tokens": null, "output_tokens": 3 } }),
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "model",
        )
        .unwrap();
        assert!(chat.get("usage").is_none());
    }

    fn function_calls_done(events: &[Value]) -> Vec<Value> {
        events
            .iter()
            .filter(|event| {
                event["type"] == "response.output_item.done"
                    && event["item"]["type"] == "function_call"
            })
            .map(|event| {
                json!([
                    event["item"]["call_id"],
                    event["item"]["name"],
                    event["item"]["arguments"]
                ])
            })
            .collect()
    }

    /// The `[name, arguments]` of each finished call, after checking every call has its
    /// own generated id.
    fn calls_with_generated_ids(events: &[Value]) -> Vec<Value> {
        let calls = function_calls_done(events);
        let ids: Vec<&str> = calls.iter().map(|call| call[0].as_str().unwrap()).collect();
        assert!(ids.iter().all(|id| id.starts_with("call_")), "{ids:?}");
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        calls.iter().map(|call| json!([call[1], call[2]])).collect()
    }

    fn chat_tool_chunk(call: &str) -> String {
        format!("data: {{\"id\":\"chatcmpl_1\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{call}]}},\"finish_reason\":null}}]}}\n\n")
    }

    const CHAT_TOOL_CALLS_END: &str = concat!(
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    #[test]
    fn two_ids_at_one_index_are_two_calls() {
        let stream = [
            chat_tool_chunk(r#"{"index":0,"id":"call_a","type":"function","function":{"name":"a","arguments":"{}"}}"#),
            chat_tool_chunk(r#"{"index":0,"id":"call_b","type":"function","function":{"name":"b","arguments":"{}"}}"#),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        let events = translate_stream(WireProtocol::ChatCompletions, &stream);
        assert_eq!(
            function_calls_done(&events),
            [json!(["call_a", "a", "{}"]), json!(["call_b", "b", "{}"])]
        );
    }

    #[test]
    fn one_id_under_two_indexes_is_one_call() {
        let stream = [
            chat_tool_chunk(r#"{"index":0,"id":"call_1","type":"function","function":{"name":"a","arguments":"{\"q\":"}}"#),
            chat_tool_chunk(r#"{"index":1,"id":"call_1","function":{"arguments":"1}"}}"#),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        let events = translate_stream(WireProtocol::ChatCompletions, &stream);
        assert_eq!(
            function_calls_done(&events),
            [json!(["call_1", "a", "{\"q\":1}"])]
        );
    }

    #[test]
    fn a_continuation_by_an_index_no_call_was_given_is_refused() {
        // `call_1` opened without an index, so index 0 names no call it knows.
        let stream = [
            chat_tool_chunk(r#"{"id":"call_1","type":"function","function":{"name":"a","arguments":"{\"q\":"}}"#),
            chat_tool_chunk(r#"{"index":0,"function":{"arguments":"1}"}}"#),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        let (events, failure) = translate_to_end(WireProtocol::ChatCompletions, &stream);
        assert_failed(
            failure,
            "the model provider continued a tool call it never opened",
        );
        assert!(!hands_out_a_finished_call(&events));
    }

    #[test]
    fn an_unnamed_tool_call_with_an_empty_id_and_no_index_is_refused() {
        let stream = [
            chat_tool_chunk(r#"{"id":"","function":{"arguments":"{}"}}"#),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        // Refused in the chunk that would have sent `response.created`, so there is no
        // response to fail and the body aborts with nothing sent.
        let (events, failure) = translate_to_end(WireProtocol::ChatCompletions, &stream);
        assert_aborted(
            failure,
            "the model provider continued a tool call it never opened",
        );
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn an_unnamed_delta_continues_the_newest_call_at_its_index() {
        let stream = [
            chat_tool_chunk(r#"{"index":0,"id":"call_a","type":"function","function":{"name":"a","arguments":""}}"#),
            chat_tool_chunk(r#"{"index":0,"function":{"arguments":"{\"x\":1}"}}"#),
            chat_tool_chunk(r#"{"index":0,"id":"call_b","type":"function","function":{"name":"b","arguments":""}}"#),
            chat_tool_chunk(r#"{"index":0,"function":{"arguments":"{\"y\":2}"}}"#),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        let events = translate_stream(WireProtocol::ChatCompletions, &stream);
        assert_eq!(
            function_calls_done(&events),
            [
                json!(["call_a", "a", "{\"x\":1}"]),
                json!(["call_b", "b", "{\"y\":2}"])
            ]
        );
    }

    #[test]
    fn a_new_id_without_a_name_is_refused() {
        let stream = [
            chat_tool_chunk(r#"{"index":0,"id":"call_1","type":"function","function":{"name":"a","arguments":"{\"q\":"}}"#),
            chat_tool_chunk(r#"{"index":0,"id":"call_2","function":{"arguments":"1}"}}"#),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        let (events, failure) = translate_to_end(WireProtocol::ChatCompletions, &stream);
        assert_failed(
            failure,
            "the model provider continued a tool call it never opened",
        );
        assert!(!hands_out_a_finished_call(&events));
    }

    #[test]
    fn two_named_calls_without_ids_at_one_index_are_two_calls() {
        let stream = [
            chat_tool_chunk(
                r#"{"index":0,"id":"","type":"function","function":{"name":"a","arguments":"{}"}}"#,
            ),
            chat_tool_chunk(
                r#"{"index":0,"id":"","type":"function","function":{"name":"b","arguments":"{}"}}"#,
            ),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        let events = translate_stream(WireProtocol::ChatCompletions, &stream);
        assert_eq!(
            calls_with_generated_ids(&events),
            [json!(["a", "{}"]), json!(["b", "{}"])]
        );
    }

    #[test]
    fn arguments_after_a_second_call_at_one_index_go_to_that_call() {
        let stream = [
            chat_tool_chunk(r#"{"index":0,"id":"call_a","type":"function","function":{"name":"a","arguments":"{}"}}"#),
            chat_tool_chunk(r#"{"index":0,"id":"call_b","type":"function","function":{"name":"b","arguments":""}}"#),
            chat_tool_chunk(r#"{"index":0,"function":{"arguments":"{\"x\":1}"}}"#),
            CHAT_TOOL_CALLS_END.to_string(),
        ]
        .concat();
        let events = translate_stream(WireProtocol::ChatCompletions, &stream);
        assert_eq!(
            function_calls_done(&events),
            [
                json!(["call_a", "a", "{}"]),
                json!(["call_b", "b", "{\"x\":1}"])
            ]
        );
    }

    const CLAUDE_TEXT_START: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Checking\"}}\n\n",
    );

    fn response_failed(events: &[Value]) -> &Value {
        let last = events.last().unwrap();
        assert_eq!(last["type"], "response.failed", "{events:?}");
        assert_eq!(last["response"]["status"], "failed");
        assert!(!events
            .iter()
            .any(|event| event["type"] == "response.completed"));
        assert!(!hands_out_a_finished_call(events));
        &last["response"]["error"]
    }

    #[test]
    fn an_overloaded_provider_fails_the_response() {
        let stream = format!("{CLAUDE_TEXT_START}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}}}\n\n");
        let events = translate_stream(WireProtocol::Messages, &stream);
        let error = response_failed(&events);
        assert_eq!(error["code"], "server_error");
        assert!(!error["message"].as_str().unwrap().contains("Overloaded"));
    }

    #[test]
    fn a_rate_limited_chat_provider_fails_the_response() {
        let stream = format!(
            "{CHAT_HALF_TOOL_CALL}data: {{\"error\":{{\"message\":\"secret detail\",\"type\":\"requests\",\"code\":\"rate_limit_exceeded\"}}}}\n\n"
        );
        let events = translate_stream(WireProtocol::ChatCompletions, &stream);
        let error = response_failed(&events);
        assert_eq!(error["code"], "rate_limit_exceeded");
        assert!(!error["message"].as_str().unwrap().contains("secret"));
    }

    #[test]
    fn a_stream_without_a_stop_reason_fails_the_response() {
        for stream in [
            format!("{CHAT_HALF_TOOL_CALL}data: [DONE]\n\n"),
            CHAT_HALF_TOOL_CALL.to_string(),
        ] {
            let events = translate_stream(WireProtocol::ChatCompletions, &stream);
            let error = response_failed(&events);
            assert_eq!(error["code"], "server_error");
        }
    }

    #[test]
    fn a_last_error_frame_without_its_blank_line_keeps_its_error() {
        let stream = format!("{CLAUDE_TEXT_START}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"api_error\",\"message\":\"x\"}}}}");
        let (_, failure) = translate_to_end(WireProtocol::Messages, &stream);
        assert_failed(failure, "reported an error in the middle of the stream");
    }

    /// A Codex request, captured as Codex sent it, that replays the model's text and
    /// the tool call it wrote right after it as two input items.
    const CODEX_TEXT_BEFORE_CALL: &str =
        include_str!("../tests/fixtures/codex-responses-text-before-call.json");

    #[test]
    fn text_before_a_tool_call_stays_in_the_same_assistant_message() {
        // Nemotron on Bedrock ends its turn without the next call when the text and the
        // call arrive as two assistant messages in a row, and makes it when they arrive
        // as one.
        let request: Value = serde_json::from_str(CODEX_TEXT_BEFORE_CALL).unwrap();
        let chat = translate_request(
            request.clone(),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap();
        let messages = chat["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            ["system", "system", "user", "user", "assistant", "tool"]
        );
        assert_eq!(
            messages[4]["content"],
            json!([{ "type": "text", "text": "I'll make the first search_logs call with query \"one\".\n" }])
        );
        assert_eq!(
            messages[4]["tool_calls"],
            json!([{
                "id": "call_626de9f43b6c4204b4066580",
                "type": "function",
                "function": { "name": "search_logs", "arguments": "{\"query\": \"one\"}" }
            }])
        );

        let messages =
            translate_request(request, WireProtocol::Responses, WireProtocol::Messages).unwrap();
        let turns = messages["messages"].as_array().unwrap();
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[2]["role"], "assistant");
        let blocks: Vec<&str> = turns[2]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["type"].as_str().unwrap())
            .collect();
        assert_eq!(blocks, ["text", "tool_use"]);
    }

    #[test]
    fn consecutive_tool_calls_reach_chat_providers_as_one_assistant_turn() {
        let text = json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "x" }] });
        for (leading, content) in [
            (Some(text), json!([{ "type": "text", "text": "x" }])),
            (None, Value::Null),
        ] {
            let mut input = vec![json!({ "type": "message", "role": "user", "content": "hi" })];
            input.extend(leading);
            input.extend([
                json!({ "type": "function_call", "call_id": "c1", "name": "a", "arguments": "{}" }),
                json!({ "type": "function_call", "call_id": "c2", "name": "b", "arguments": "{}" }),
                json!({ "type": "function_call_output", "call_id": "c1", "output": "1" }),
                json!({ "type": "function_call_output", "call_id": "c2", "output": "2" }),
            ]);
            let chat = translate_request(
                json!({ "model": "model", "input": input }),
                WireProtocol::Responses,
                WireProtocol::ChatCompletions,
            )
            .unwrap();
            assert_eq!(
                chat["messages"],
                json!([
                    { "role": "user", "content": "hi" },
                    { "role": "assistant", "content": content, "tool_calls": [
                        { "id": "c1", "type": "function", "function": { "name": "a", "arguments": "{}" } },
                        { "id": "c2", "type": "function", "function": { "name": "b", "arguments": "{}" } }
                    ] },
                    { "role": "tool", "tool_call_id": "c1", "content": "1" },
                    { "role": "tool", "tool_call_id": "c2", "content": "2" }
                ])
            );
        }
    }

    fn call(id: &str) -> Value {
        json!({ "type": "function_call", "call_id": id, "name": "run", "arguments": "{}" })
    }

    fn output(id: &str) -> Value {
        json!({ "type": "function_call_output", "call_id": id, "output": "ok" })
    }

    fn assistant_text(text: &str) -> Value {
        json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": text }] })
    }

    fn translated_messages(input: Vec<Value>, destination: WireProtocol) -> Vec<Value> {
        let translated = translate_request(
            json!({ "model": "model", "input": input }),
            WireProtocol::Responses,
            destination,
        )
        .unwrap();
        translated["messages"].as_array().unwrap().clone()
    }

    #[test]
    fn text_between_tool_calls_stays_in_their_assistant_turn() {
        let input = vec![
            json!({ "type": "message", "role": "user", "content": "hi" }),
            call("c1"),
            assistant_text("t"),
            call("c2"),
            output("c1"),
            output("c2"),
        ];
        let messages = translated_messages(input, WireProtocol::ChatCompletions);
        let chat_call = |id: &str| json!({ "id": id, "type": "function", "function": { "name": "run", "arguments": "{}" } });
        assert_eq!(
            messages,
            [
                json!({ "role": "user", "content": "hi" }),
                json!({ "role": "assistant", "content": [{ "type": "text", "text": "t" }], "tool_calls": [chat_call("c1"), chat_call("c2")] }),
                json!({ "role": "tool", "tool_call_id": "c1", "content": "ok" }),
                json!({ "role": "tool", "tool_call_id": "c2", "content": "ok" }),
            ]
        );
        for (index, message) in messages.iter().enumerate() {
            if message["tool_calls"].is_array() {
                assert_eq!(messages[index + 1]["role"], "tool", "message {index}");
            }
        }
    }

    #[test]
    fn tool_calls_separated_by_their_outputs_stay_separate_turns() {
        let input = vec![call("c1"), output("c1"), call("c2"), output("c2")];
        let messages = translated_messages(input, WireProtocol::ChatCompletions);
        let shape: Vec<(&str, usize)> = messages
            .iter()
            .map(|message| {
                let calls = message["tool_calls"].as_array().map_or(0, Vec::len);
                (message["role"].as_str().unwrap(), calls)
            })
            .collect();
        assert_eq!(
            shape,
            [("assistant", 1), ("tool", 0), ("assistant", 1), ("tool", 0)]
        );
    }

    #[test]
    fn a_two_call_turn_reaches_messages_providers_as_one_assistant_message() {
        let input = vec![
            json!({ "type": "message", "role": "user", "content": "hi" }),
            assistant_text("t"),
            call("c1"),
            call("c2"),
            output("c1"),
            output("c2"),
        ];
        let messages = translated_messages(input, WireProtocol::Messages);
        let assistant: Vec<&Value> = messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .collect();
        assert_eq!(assistant.len(), 1);
        let blocks: Vec<&str> = assistant[0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["type"].as_str().unwrap())
            .collect();
        assert_eq!(blocks, ["text", "tool_use", "tool_use"]);
    }

    #[test]
    fn developer_messages_reach_chat_providers_as_leading_system_messages() {
        let request = json!({ "model": "model", "instructions": "Be brief.", "input": [
            { "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": "Use the tools." }] },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Run it." }] },
            { "type": "function_call", "call_id": "call_1", "name": "run", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "call_1", "output": "ok" },
            { "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": "Answer now." }] },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Done?" }] }
        ] });
        let chat = translate_request(
            request.clone(),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap();
        let roles: Vec<&str> = chat["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            [
                "system",
                "system",
                "system",
                "user",
                "assistant",
                "tool",
                "user"
            ]
        );
        assert_eq!(chat["messages"][0]["content"], "Be brief.");
        assert_eq!(chat["messages"][1]["content"][0]["text"], "Use the tools.");
        assert_eq!(chat["messages"][2]["content"][0]["text"], "Answer now.");
        // Messages folds every system message into its system prompt, in the same order.
        let messages =
            translate_request(request, WireProtocol::Responses, WireProtocol::Messages).unwrap();
        let system: Vec<&Value> = messages["system"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| &block["text"])
            .collect();
        assert_eq!(system, ["Be brief.", "Use the tools.", "Answer now."]);
    }

    #[test]
    fn a_missing_null_or_untyped_tool_schema_becomes_an_object() {
        let messages = translate_request(
            json!({ "model": "model", "messages": [{ "role": "user", "content": "hi" }], "tools": [
                { "type": "function", "function": { "name": "a" } },
                { "type": "function", "function": { "name": "b", "parameters": { "properties": { "x": { "type": "string" } } } } },
                { "type": "function", "function": { "name": "c", "parameters": null } }
            ] }),
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
        )
        .unwrap();
        assert_eq!(
            messages["tools"][2]["input_schema"],
            json!({ "type": "object" })
        );
        let chat = translate_request(
            json!({ "model": "model", "input": "hi", "tools": [
                { "type": "function", "name": "c", "parameters": null }
            ] }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
        )
        .unwrap();
        assert_eq!(chat["tools"][0]["function"]["parameters"], json!({}));
        assert_eq!(
            messages["tools"][0]["input_schema"],
            json!({ "type": "object" })
        );
        assert_eq!(
            messages["tools"][1]["input_schema"],
            json!({ "properties": { "x": { "type": "string" } }, "type": "object" })
        );
    }

    #[test]
    fn a_tool_call_delta_naming_the_call_only_by_id_joins_that_call() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"search_logs\",\"arguments\":\"{\\\"query\\\":\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"call_1\",\"function\":{\"arguments\":\"\\\"a\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        assert_eq!(
            function_calls_done(&events),
            [json!(["call_1", "search_logs", "{\"query\":\"a\"}"])]
        );
    }

    #[test]
    fn a_non_streamed_call_without_an_id_gets_its_own() {
        let translated = translate_response(
            json!({ "id": "chatcmpl_1", "choices": [{ "message": { "role": "assistant", "content": null, "tool_calls": [
                { "type": "function", "function": { "name": "search_logs", "arguments": "{}" } },
                { "type": "function", "function": { "name": "read_deployment", "arguments": "{}" } }
            ] }, "finish_reason": "tool_calls" }] }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        let ids: Vec<&str> = translated["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["call_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().all(|id| id.starts_with("call_")));
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn a_refusal_reaches_chat_clients_as_stop_and_responses_clients_as_content_filter() {
        let refusal = json!({ "id": "msg_1", "content": [{ "type": "text", "text": "Part" }], "stop_reason": "refusal", "usage": { "input_tokens": 5, "output_tokens": 2 } });
        let chat = translate_response(
            refusal.clone(),
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "model",
        )
        .unwrap();
        assert_eq!(chat["choices"][0]["finish_reason"], "stop");
        let responses = translate_response(
            refusal,
            WireProtocol::Messages,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        assert_eq!(responses["incomplete_details"]["reason"], "content_filter");
    }

    #[test]
    fn a_full_context_window_cuts_the_answer_like_the_output_limit() {
        let frames: Vec<&str> = CLAUDE_TOOL_USE_STREAM.split_inclusive("\n\n").collect();
        let cut = frames
            .iter()
            .position(|frame| frame.contains("\\\"err"))
            .unwrap();
        let mut stream: String = frames[..=cut].concat();
        stream.push_str(concat!(
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":40}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ));
        let events = translate_stream(WireProtocol::Messages, &stream);
        assert!(!hands_out_a_finished_call(&events));
        let last = events.last().unwrap();
        assert_eq!(last["type"], "response.incomplete");
        assert_eq!(
            last["response"]["incomplete_details"]["reason"],
            "max_output_tokens"
        );

        let full = json!({ "id": "msg_1", "content": [
            { "type": "text", "text": "Searching." },
            { "type": "tool_use", "id": "toolu_1", "name": "search_logs", "input": {} }
        ], "stop_reason": "model_context_window_exceeded", "usage": { "input_tokens": 5, "output_tokens": 2 } });
        let responses = translate_response(
            full.clone(),
            WireProtocol::Messages,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        assert_eq!(responses["status"], "incomplete");
        assert_eq!(
            responses["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert!(responses["output"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "function_call"));
        let chat = translate_response(
            full,
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "model",
        )
        .unwrap();
        assert_eq!(chat["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn responses_answer_without_usage_reaches_chat_without_usage() {
        let chat = translate_response(
            json!({ "id": "resp_1", "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "ok" }] }] }),
            WireProtocol::Responses,
            WireProtocol::ChatCompletions,
            "model",
        )
        .unwrap();
        assert_eq!(chat["choices"][0]["message"]["content"], "ok");
        assert!(chat.get("usage").is_none());
    }

    #[test]
    fn token_totals_saturate_instead_of_overflowing() {
        let max = u64::MAX;
        let responses = translate_response(
            json!({ "id": "chatcmpl_1", "choices": [{ "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }], "usage": { "prompt_tokens": max, "completion_tokens": 1 } }),
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "model",
        )
        .unwrap();
        assert_eq!(responses["usage"]["total_tokens"], max);
        let chat = translate_response(
            json!({ "id": "msg_1", "content": [{ "type": "text", "text": "ok" }], "stop_reason": "end_turn", "usage": { "input_tokens": max, "output_tokens": 1 } }),
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "model",
        )
        .unwrap();
        assert_eq!(chat["usage"]["total_tokens"], max);
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            &format!(
                "data: {{\"id\":\"chatcmpl_1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"ok\"}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":{max},\"completion_tokens\":1}}}}\n\ndata: [DONE]\n\n"
            ),
        );
        assert_eq!(
            events.last().unwrap()["response"]["usage"]["total_tokens"],
            max
        );
    }

    #[test]
    fn chat_calls_with_their_own_index_and_an_empty_id_stay_separate() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\",\"type\":\"function\",\"function\":{\"name\":\"a\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"\",\"type\":\"function\",\"function\":{\"name\":\"b\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        );
        assert_eq!(
            calls_with_generated_ids(&events),
            [json!(["a", "{}"]), json!(["b", "{}"])]
        );
    }

    #[test]
    fn claude_tool_use_blocks_without_an_id_stay_separate() {
        let events = translate_stream(
            WireProtocol::Messages,
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"name\":\"a\",\"input\":{}}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":1}\"}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"name\":\"b\",\"input\":{}}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"y\\\":2}\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ),
        );
        assert_eq!(
            calls_with_generated_ids(&events),
            [json!(["a", "{\"x\":1}"]), json!(["b", "{\"y\":2}"])]
        );
    }

    #[test]
    fn a_responses_stream_whose_last_frame_has_no_blank_line_still_ends() {
        let events = translate_stream(
            WireProtocol::ChatCompletions,
            concat!(
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\n",
                "data: [DONE]",
            ),
        );
        let completed = events.last().unwrap();
        assert_eq!(completed["type"], "response.completed");
        assert_eq!(completed["response"]["usage"]["total_tokens"], 4);
        let (_, failure) = translate_to_end(
            WireProtocol::ChatCompletions,
            "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"o",
        );
        assert_aborted(
            failure,
            "provider stream ended in the middle of an SSE event",
        );
    }

    #[test]
    fn chat_and_messages_clients_still_refuse_an_unterminated_last_frame() {
        let mut translator = SseTranslator::new(
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "model",
        );
        translator
            .push(b"event: message_stop\ndata: {\"type\":\"message_stop\"}")
            .unwrap();
        assert!(translator.finish().is_err());
    }

    #[test]
    fn a_push_after_a_refused_first_chunk_still_opens_the_response() {
        let mut translator = SseTranslator::new(
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "model",
        );
        let refused = chat_tool_chunk(r#"{"id":"","function":{"arguments":"{}"}}"#);
        assert!(translator.push(refused.as_bytes()).is_err());
        let opened = sse_events(&translator.push(CHAT_HALF_TOOL_CALL.as_bytes()).unwrap());
        assert_eq!(opened[0]["type"], "response.created", "{opened:?}");
        let refused = chat_tool_chunk(r#"{"index":5,"function":{"arguments":"1}"}}"#);
        let failed = sse_events(&translator.push(refused.as_bytes()).unwrap());
        assert_eq!(
            failed.last().unwrap()["type"],
            "response.failed",
            "{failed:?}"
        );
        // A Messages client whose `message_start` was dropped with an error gets it on
        // the next push.
        let mut translator = SseTranslator::new(
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
            "model",
        );
        let broken = format!("{CHAT_HALF_TOOL_CALL}data: {{not json}}\n\n");
        assert!(translator.push(broken.as_bytes()).is_err());
        let opened = sse_events(&translator.push(CHAT_HALF_TOOL_CALL.as_bytes()).unwrap());
        assert_eq!(opened[0]["type"], "message_start", "{opened:?}");
    }

    #[test]
    fn nothing_follows_the_end_of_a_responses_stream() {
        let stream = format!("{CHAT_TOOL_CALL_STREAM}data: [DONE]\n\ndata: {{");
        let (events, ending) = translate_to_end(WireProtocol::ChatCompletions, &stream);
        assert!(matches!(ending, Ending::Clean), "{ending:?}");
        let ends = events
            .iter()
            .filter(|event| {
                matches!(
                    event["type"].as_str(),
                    Some("response.completed" | "response.incomplete" | "response.failed")
                )
            })
            .count();
        assert_eq!(ends, 1, "{events:?}");
        assert_eq!(events.last().unwrap()["type"], "response.completed");
    }

    #[test]
    fn a_broken_provider_stream_fails_with_a_gateway_upstream_message() {
        let stream = format!("{CHAT_HALF_TOOL_CALL}data: {{not json}}\n\n");
        let (events, _) = translate_to_end(WireProtocol::ChatCompletions, &stream);
        // The client reads only the gateway's message; the parse error stays its source.
        assert_eq!(
            events.last().unwrap()["response"]["error"]["message"],
            "Upstream AI endpoint request failed: provider stream contains an invalid JSON event"
        );
        for frame in [&b"data: {not json}\n\n"[..], b"data: \xff\n\n"] {
            let error = parse_frame(frame).err().expect("the frame is refused");
            assert_eq!(error.code, "GATEWAY_UPSTREAM_FAILED");
            assert!(error.source.is_some(), "{}", error.message);
        }
        let (_, ending) = translate_to_end(
            WireProtocol::ChatCompletions,
            &format!("{CHAT_HALF_TOOL_CALL}data: {{"),
        );
        assert_failed(
            ending,
            "Upstream AI endpoint request failed: provider stream ended in the middle of an SSE event",
        );
    }

    const CHAT_TOOL_CALL_STREAM: &str = concat!(
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Checking.\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"search_logs\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"query\\\":\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"error\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7,\"total_tokens\":19}}\n\n",
    );

    fn assert_chat_tool_call_completed(completed: &Value) {
        assert_eq!(completed["type"], "response.completed");
        assert_eq!(completed["response"]["id"], "chatcmpl_1");
        let message_id = &completed["response"]["output"][0]["id"];
        assert!(message_id.as_str().unwrap().starts_with("msg_"));
        assert_eq!(
            completed["response"]["output"],
            json!([
                { "type": "message", "id": message_id, "status": "completed", "role": "assistant", "content": [{ "type": "output_text", "text": "Checking." }] },
                { "type": "function_call", "id": "call_1", "call_id": "call_1", "name": "search_logs", "arguments": "{\"query\":\"error\"}", "status": "completed" }
            ])
        );
        assert_eq!(
            completed["response"]["usage"],
            json!({ "input_tokens": 12, "output_tokens": 7, "total_tokens": 19 })
        );
    }

    #[test]
    fn chat_tool_call_stream_completes_after_its_trailing_usage() {
        let mut translator = SseTranslator::new(
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "gpt-oss-120b",
        );
        let before_done = sse_events(&translator.push(CHAT_TOOL_CALL_STREAM.as_bytes()).unwrap());
        assert!(!before_done
            .iter()
            .any(|event| event["type"] == "response.completed"));

        let at_done = sse_events(&translator.push(b"data: [DONE]\n\n").unwrap());
        assert_eq!(
            at_done
                .iter()
                .filter(|event| event["type"] == "response.output_item.done")
                .count(),
            2
        );
        assert_chat_tool_call_completed(at_done.last().unwrap());
        assert!(translator.finish().unwrap().is_empty());
    }

    #[test]
    fn chat_stream_without_done_still_completes_at_eof() {
        let mut translator = SseTranslator::new(
            WireProtocol::ChatCompletions,
            WireProtocol::Responses,
            "gpt-oss-120b",
        );
        translator.push(CHAT_TOOL_CALL_STREAM.as_bytes()).unwrap();
        let at_eof = sse_events(&translator.finish().unwrap());
        assert_chat_tool_call_completed(at_eof.last().unwrap());
    }

    #[test]
    fn text_only_messages_stream_to_chat_is_unchanged() {
        let mut translator = SseTranslator::new(
            WireProtocol::Messages,
            WireProtocol::ChatCompletions,
            "claude-sonnet-4.6",
        );
        let output = translator
            .push(TEXT_ONLY_MESSAGES_STREAM.as_bytes())
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "data: {\"id\":\"msg_1\",\"object\":\"chat.completion.chunk\",\"model\":\"claude-sonnet-4.6\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_translated\",\"object\":\"chat.completion.chunk\",\"model\":\"claude-sonnet-4.6\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"po\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_translated\",\"object\":\"chat.completion.chunk\",\"model\":\"claude-sonnet-4.6\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ng\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl_translated\",\"object\":\"chat.completion.chunk\",\"model\":\"claude-sonnet-4.6\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            )
        );
    }

    #[test]
    fn text_only_chat_stream_to_messages_is_unchanged() {
        let mut translator = SseTranslator::new(
            WireProtocol::ChatCompletions,
            WireProtocol::Messages,
            "gpt-oss-120b",
        );
        let output = translator.push(TEXT_ONLY_CHAT_STREAM.as_bytes()).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"chatcmpl_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"gpt-oss-120b\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"po\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ng\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            )
        );
    }

    const TEXT_ONLY_MESSAGES_STREAM: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"po\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ng\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );

    const TEXT_ONLY_CHAT_STREAM: &str = concat!(
        "data: {\"id\":\"chatcmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"po\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ng\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    );

    #[test]
    fn incomplete_sse_event_fails_loudly_at_eof() {
        let mut translator =
            SseTranslator::new(WireProtocol::Responses, WireProtocol::Messages, "byo/gpt");
        assert!(translator.push(b"data: {\"type\":").unwrap().is_empty());
        assert!(translator
            .finish()
            .unwrap_err()
            .to_string()
            .contains("middle of an SSE event"));
    }
}
