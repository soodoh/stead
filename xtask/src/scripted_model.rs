//! A model on localhost that gives scripted replies, for what a real model can't be made to do
//! on demand. It speaks OpenAI's Chat Completions and, for text and errors, Gemini's API. It
//! streams a reply to a call that asks for it.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

/// What one call of the model gets.
#[derive(Default)]
pub struct Reply {
    /// Routes this reply only to a Gemini conversation whose first message contains `to`.
    to: Option<&'static str>,
    /// The reasoning and the text, as the pieces a streamed reply has them in.
    reasoning: Vec<&'static str>,
    text: Vec<&'static str>,
    tools: Vec<(&'static str, Value)>,
    /// What it says was used, if not the usual.
    usage: Option<Usage>,
    /// Whether the output limit cut it off.
    cut_off: bool,
    /// An HTTP error, instead of a reply.
    refusal: Option<Refusal>,
    /// The error that breaks a streamed reply off, in place of its end.
    broken_off: Option<&'static str>,
    /// Optional delay before sending the response.
    delay: Option<Duration>,
    /// What it waits for before it is sent.
    held: Option<Receiver<()>>,
    /// Whether it never comes.
    silent: bool,
    /// Whether a streamed reply holds the connection open after its text deltas, so an abort
    /// cancels it before `[DONE]` and its final usage.
    hold_end: bool,
}

#[derive(Clone, Copy)]
struct Usage {
    /// All of the prompt, what was read from or written to the cache included.
    prompt: u32,
    cached: u32,
    cache_write: u32,
    completion: u32,
}

struct Refusal {
    status: u16,
    /// The API's code for the error: OpenAI's, such as `context_length_exceeded`, or Gemini's
    /// status, such as `INVALID_ARGUMENT`.
    code: Option<&'static str>,
    message: &'static str,
}

/// How many seconds a 503 asks the client to wait before it calls again: longer than any scenario
/// takes, so that a client is still waiting when it is stopped.
const RETRY_AFTER: u32 = 3600;

/// The size of a prompt, as Gemini's API gives it. Gemini CLI takes it for the size of its history,
/// and drops a compression that doesn't make that smaller.
const GEMINI_PROMPT_TOKENS: u32 = 10_000;

/// The API that a call was made to.
enum Api {
    ChatCompletions,
    AnthropicMessages,
    Gemini,
}

impl Reply {
    pub fn text(text: &'static str) -> Self {
        Self::default().and_text(text)
    }

    pub fn reasoning(reasoning: &'static str) -> Self {
        Self::default().and_reasoning(reasoning)
    }

    pub fn tool_call(name: &'static str, arguments: Value) -> Self {
        Self::default().and_tool_call(name, arguments)
    }

    /// The same reply, with another piece of text.
    pub fn and_text(mut self, text: &'static str) -> Self {
        self.text.push(text);
        self
    }

    /// The same reply, with another piece of reasoning.
    pub fn and_reasoning(mut self, reasoning: &'static str) -> Self {
        self.reasoning.push(reasoning);
        self
    }

    /// The same reply, with another tool call after those it has.
    pub fn and_tool_call(mut self, name: &'static str, arguments: Value) -> Self {
        self.tools.push((name, arguments));
        self
    }

    /// The same reply to a Chat Completions or Anthropic call, saying it used these tokens.
    /// `cached` of the `prompt` were read from the cache.
    pub fn usage(self, prompt: u32, cached: u32, completion: u32) -> Self {
        Self {
            usage: Some(Usage {
                prompt,
                cached,
                cache_write: 0,
                completion,
            }),
            ..self
        }
    }

    /// Sets cache-write tokens on a reply that already has [`usage`](Self::usage).
    pub fn cache_write(mut self, cache_write: u32) -> Self {
        if let Some(usage) = &mut self.usage {
            usage.cache_write = cache_write;
        }
        self
    }

    /// Routes this reply only to a Gemini conversation whose first message contains `needle`.
    pub fn to(mut self, needle: &'static str) -> Self {
        self.to = Some(needle);
        self
    }

    /// Waits `delay` before sending this reply.
    #[allow(dead_code)]
    pub fn delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    /// An HTTP error. A client retries a 503, but not a 400.
    pub fn refusal(status: u16, code: Option<&'static str>, message: &'static str) -> Self {
        Self {
            refusal: Some(Refusal {
                status,
                code,
                message,
            }),
            ..Self::default()
        }
    }

    /// No reply, for as long as the client waits for one.
    pub fn silence() -> Self {
        Self {
            silent: true,
            ..Self::default()
        }
    }

    /// Holds a streamed Chat Completions reply open after sending its deltas until the client
    /// disconnects (e.g. on abort).
    pub fn hold_end(mut self) -> Self {
        self.hold_end = true;
        self
    }

    /// The same reply, held until `release` is sent to.
    pub fn held(self, release: Receiver<()>) -> Self {
        Self {
            held: Some(release),
            ..self
        }
    }

    /// The same reply to a call that streams, broken off by an error before it ends.
    pub fn broken_off(self, message: &'static str) -> Self {
        Self {
            broken_off: Some(message),
            ..self
        }
    }

    /// The same reply, cut off by the output limit.
    pub fn cut_off(self) -> Self {
        Self {
            cut_off: true,
            ..self
        }
    }

    /// The whole HTTP response. `number` tells the ids of one reply from another's.
    fn response(&self, number: usize, streams: bool) -> String {
        if let Some(refusal) = &self.refusal {
            let mut error = json!({"message": refusal.message, "type": "invalid_request_error"});
            if let Some(code) = refusal.code {
                error["code"] = json!(code);
            }
            return json_response(refusal.status, &json!({"error": error}));
        }
        let tool_calls: Vec<Value> = self
            .tools
            .iter()
            .enumerate()
            .map(|(index, (name, arguments))| {
                let id = match index {
                    0 => format!("call_{number}"),
                    _ => format!("call_{number}_{index}"),
                };
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()},
                })
            })
            .collect();
        let finish_reason = match (self.tools.is_empty(), self.cut_off) {
            (_, true) => "length",
            (false, false) => "tool_calls",
            (true, false) => "stop",
        };
        let usage = match self.usage {
            Some(Usage {
                prompt,
                cached,
                cache_write: _,
                completion,
            }) => json!({
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "total_tokens": prompt + completion,
                "prompt_tokens_details": {"cached_tokens": cached},
            }),
            None => json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}),
        };
        if !streams {
            let text = (!self.text.is_empty()).then(|| self.text.concat());
            let mut message = json!({"role": "assistant", "content": text});
            if !self.reasoning.is_empty() {
                message["reasoning_content"] = json!(self.reasoning.concat());
            }
            if !tool_calls.is_empty() {
                message["tool_calls"] = json!(tool_calls);
            }
            let body = json!({
                "id": format!("chatcmpl-{number}"),
                "object": "chat.completion",
                "created": 0,
                "model": "scripted",
                "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
                "usage": usage,
            });
            return json_response(200, &body);
        }

        let chunk = |delta: Value, finish_reason: Option<&str>| {
            json!({
                "id": format!("chatcmpl-{number}"),
                "object": "chat.completion.chunk",
                "created": 0,
                "model": "scripted",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
            })
        };
        // One delta for each piece, and one for all the tool calls.
        let reasoning = self.reasoning.iter();
        let mut deltas: Vec<Value> = reasoning
            .map(|piece| json!({"reasoning_content": piece}))
            .chain(self.text.iter().map(|piece| json!({"content": piece})))
            .collect();
        if !tool_calls.is_empty() {
            let indexed = tool_calls.into_iter().enumerate().map(|(index, mut call)| {
                call["index"] = json!(index);
                call
            });
            deltas.push(json!({"tool_calls": indexed.collect::<Vec<_>>()}));
        }
        if let Some(first) = deltas.first_mut() {
            first["role"] = json!("assistant");
        }
        let mut events: String = deltas
            .into_iter()
            .map(|delta| format!("data: {}\n\n", chunk(delta, None)))
            .collect();
        if self.hold_end {
            return event_stream(&events);
        }
        let end = if let Some(message) = self.broken_off {
            json!({"error": {"message": message, "type": "server_error"}})
        } else {
            let mut end = chunk(json!({}), Some(finish_reason));
            end["usage"] = usage;
            end
        };
        events.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
        event_stream(&events)
    }

    /// The whole HTTP response for Anthropic's `/v1/messages` API.
    fn anthropic_response(&self, number: usize, model: &str, streams: bool) -> String {
        if let Some(refusal) = &self.refusal {
            let error = json!({
                "type": refusal.code.unwrap_or("api_error"),
                "message": refusal.message,
            });
            return json_response(refusal.status, &json!({"type": "error", "error": error}));
        }
        let usage = self.usage.unwrap_or(Usage {
            prompt: 10,
            cached: 0,
            cache_write: 0,
            completion: 5,
        });
        let uncached = usage
            .prompt
            .saturating_sub(usage.cached)
            .saturating_sub(usage.cache_write);
        let stop_reason = match (self.tools.is_empty(), self.cut_off) {
            (_, true) => "max_tokens",
            (false, false) => "tool_use",
            (true, false) => "end_turn",
        };
        let id = format!("msg_scripted_{number}");
        if !streams {
            let mut content = Vec::new();
            if !self.reasoning.is_empty() {
                content.push(json!({
                    "type": "thinking",
                    "thinking": self.reasoning.concat(),
                    "signature": "sig",
                }));
            }
            if !self.text.is_empty() {
                content.push(json!({"type": "text", "text": self.text.concat()}));
            }
            for (index, (name, input)) in self.tools.iter().enumerate() {
                content.push(json!({
                    "type": "tool_use",
                    "id": format!("toolu_{number}_{}", index + 1),
                    "name": name,
                    "input": input,
                }));
            }
            let body = json!({
                "id": id,
                "type": "message",
                "role": "assistant",
                "content": content,
                "model": model,
                "stop_reason": stop_reason,
                "stop_sequence": Value::Null,
                "usage": {
                    "input_tokens": uncached,
                    "cache_read_input_tokens": usage.cached,
                    "cache_creation_input_tokens": usage.cache_write,
                    "output_tokens": usage.completion,
                },
            });
            return json_response(200, &body);
        }
        let sse = |event: &str, data: Value| format!("event: {event}\ndata: {data}\n\n");
        let mut events = sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": model,
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {
                        "input_tokens": uncached,
                        "cache_read_input_tokens": usage.cached,
                        "cache_creation_input_tokens": usage.cache_write,
                        "output_tokens": 0,
                    },
                },
            }),
        );
        let mut index = 0usize;
        if !self.reasoning.is_empty() {
            events.push_str(&sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {"type": "thinking", "thinking": "", "signature": ""},
                }),
            ));
            for piece in &self.reasoning {
                events.push_str(&sse(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": {"type": "thinking_delta", "thinking": piece},
                    }),
                ));
            }
            events.push_str(&sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "signature_delta", "signature": "sig"},
                }),
            ));
            events.push_str(&sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": index}),
            ));
            index += 1;
        }
        if !self.text.is_empty() {
            events.push_str(&sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {"type": "text", "text": ""},
                }),
            ));
            for piece in &self.text {
                events.push_str(&sse(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": {"type": "text_delta", "text": piece},
                    }),
                ));
            }
            events.push_str(&sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": index}),
            ));
            index += 1;
        }
        for (tool_idx, (name, input)) in self.tools.iter().enumerate() {
            let tool_id = format!("toolu_{number}_{}", tool_idx + 1);
            events.push_str(&sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {"type": "tool_use", "id": tool_id, "name": name, "input": {}},
                }),
            ));
            events.push_str(&sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": input.to_string()},
                }),
            ));
            events.push_str(&sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": index}),
            ));
            index += 1;
        }
        if let Some(message) = self.broken_off {
            events.push_str(&sse(
                "error",
                json!({"type": "error", "error": {"type": "overloaded_error", "message": message}}),
            ));
        } else {
            events.push_str(&sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": stop_reason, "stop_sequence": Value::Null},
                    "usage": {"output_tokens": usage.completion},
                }),
            ));
            events.push_str(&sse("message_stop", json!({"type": "message_stop"})));
        }
        event_stream(&events)
    }

    /// The same for a call of Gemini's API, or `None` for a reply that isn't written in its format
    /// here. When `agent` is false, only whole text and errors are allowed (for Gemini CLI).
    fn gemini_response(
        &self,
        number: usize,
        streams: bool,
        agent: bool,
        tasks: &BTreeMap<String, String>,
    ) -> Option<Result<String, String>> {
        if let Some(refusal) = &self.refusal {
            let error = json!({
                "code": refusal.status,
                "message": refusal.message,
                "status": refusal.code,
            });
            return Some(Ok(json_response(refusal.status, &json!({"error": error}))));
        }
        if !agent {
            if self.text.is_empty()
                || !self.reasoning.is_empty()
                || !self.tools.is_empty()
                || self.cut_off
                || self.broken_off.is_some()
            {
                return None;
            }
            let text = self.text.concat();
            let body = json!({
                "candidates": [{
                    "index": 0,
                    "content": {"role": "model", "parts": [{"text": text}]},
                    "finishReason": "STOP",
                }],
                "usageMetadata": {
                    "promptTokenCount": GEMINI_PROMPT_TOKENS,
                    "candidatesTokenCount": 5,
                    "totalTokenCount": GEMINI_PROMPT_TOKENS + 5,
                },
            });
            return Some(Ok(if streams {
                event_stream(&format!("data: {body}\n\n"))
            } else {
                json_response(200, &body)
            }));
        }
        if self.cut_off || self.broken_off.is_some() {
            return None;
        }
        let usage = match self.usage {
            Some(u) => json!({
                "promptTokenCount": u.prompt,
                "cachedContentTokenCount": u.cached,
                "candidatesTokenCount": u.completion,
                "totalTokenCount": u.prompt + u.completion,
            }),
            None => {
                // Vary counts between requests: agy omits a trailing usage_update whose total
                // did not change.
                let prompt = 100 * (number as u32);
                json!({
                    "promptTokenCount": prompt,
                    "candidatesTokenCount": 5,
                    "totalTokenCount": prompt + 5,
                })
            }
        };
        let chunk = |parts: Vec<Value>, finish: Option<&str>, with_usage: bool| {
            let mut candidate = json!({
                "index": 0,
                "content": {"role": "model", "parts": parts},
            });
            if let Some(reason) = finish {
                candidate["finishReason"] = json!(reason);
            }
            let mut body = json!({
                "candidates": [candidate],
                "modelVersion": "scripted",
                "responseId": format!("scripted-{number}"),
            });
            if with_usage {
                body["usageMetadata"] = usage.clone();
            }
            body
        };
        if !streams {
            let mut parts = Vec::new();
            for piece in &self.reasoning {
                parts.push(json!({"text": piece, "thought": true}));
            }
            for piece in &self.text {
                parts.push(json!({"text": piece}));
            }
            for (name, args) in &self.tools {
                let args = match fill_gemini_ids(args, tasks) {
                    Ok(args) => args,
                    Err(err) => return Some(Err(err)),
                };
                parts.push(json!({"functionCall": {"name": name, "args": args}}));
            }
            return Some(Ok(json_response(200, &chunk(parts, Some("STOP"), true))));
        }
        let mut events = String::new();
        for piece in &self.reasoning {
            let body = chunk(vec![json!({"text": piece, "thought": true})], None, false);
            events.push_str(&format!("data: {body}\r\n\r\n"));
        }
        for piece in &self.text {
            let body = chunk(vec![json!({"text": piece})], None, false);
            events.push_str(&format!("data: {body}\r\n\r\n"));
        }
        for (name, args) in &self.tools {
            let args = match fill_gemini_ids(args, tasks) {
                Ok(args) => args,
                Err(err) => return Some(Err(err)),
            };
            let body = chunk(
                vec![json!({"functionCall": {"name": name, "args": args}})],
                None,
                false,
            );
            events.push_str(&format!("data: {body}\r\n\r\n"));
        }
        let end = chunk(Vec::new(), Some("STOP"), true);
        events.push_str(&format!("data: {end}\r\n\r\n"));
        Some(Ok(event_stream(&events)))
    }
}

/// A response that streams `events`, which the end of the connection ends.
fn event_stream(events: &str) -> String {
    format!(
        "HTTP/1.1 200 Scripted\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
         {events}"
    )
}

fn json_response(status: u16, body: &Value) -> String {
    let body = body.to_string();
    let retry_after = match status {
        503 => format!("Retry-After: {RETRY_AFTER}\r\n"),
        _ => String::new(),
    };
    format!(
        "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\n{retry_after}\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    served: usize,
    gemini_agent: bool,
    /// First user message seen per Gemini conversation id, for `Reply::to` and `{{id:...}}`.
    gemini_tasks: BTreeMap<String, String>,
    /// What the client did that the script doesn't allow for.
    unexpected: Vec<String>,
}

pub struct ScriptedModel {
    /// The base URL of the Chat Completions. Gemini's is [`ScriptedModel::gemini_url`].
    pub url: String,
    script: Arc<Mutex<Script>>,
}

impl ScriptedModel {
    /// Gives `replies` in order, one to each call. It serves until the process exits.
    pub fn start(replies: Vec<Reply>) -> std::io::Result<Self> {
        Self::start_with(replies, false)
    }

    /// Starts a Gemini agent server (`agy`): answers title requests (without `tools`) without
    /// consuming scripted replies, supports thoughts and tool calls, varies `usageMetadata`
    /// between requests, and routes [`Reply::to`] and `{{id:<text>}}` by conversation.
    pub fn start_gemini(replies: Vec<Reply>) -> std::io::Result<Self> {
        Self::start_with(replies, true)
    }

    fn start_with(replies: Vec<Reply>, gemini_agent: bool) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/v1", listener.local_addr()?);
        let script = Arc::new(Mutex::new(Script {
            replies: replies.into(),
            gemini_agent,
            ..Script::default()
        }));
        let serving = Arc::clone(&script);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let script = Arc::clone(&serving);
                std::thread::spawn(move || {
                    if let Err(err) = serve(stream, &script) {
                        lock(&script).unexpected.push(format!("a request: {err}"));
                    }
                });
            }
        });
        Ok(Self { url, script })
    }

    /// The base URL of Gemini's API, whose clients add the version themselves.
    pub fn gemini_url(&self) -> &str {
        self.url.trim_end_matches("/v1")
    }

    /// Adds replies to the calls after those it already has replies for.
    pub fn add(&self, replies: impl IntoIterator<Item = Reply>) {
        lock(&self.script).replies.extend(replies);
    }

    /// Whether a call has come in for every reply.
    pub fn is_spent(&self) -> bool {
        lock(&self.script).replies.is_empty()
    }

    /// Checks that the client made exactly the calls the script has replies for.
    pub fn finish(&self) -> Result<(), String> {
        let script = lock(&self.script);
        if !script.unexpected.is_empty() {
            return Err(format!(
                "the scripted model got {}",
                script.unexpected.join(", ")
            ));
        }
        match script.replies.len() {
            0 => Ok(()),
            unused => Err(format!("the scripted model had {unused} replies left")),
        }
    }
}

fn lock(script: &Mutex<Script>) -> std::sync::MutexGuard<'_, Script> {
    script.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answers one request and closes the connection.
fn serve(stream: TcpStream, script: &Mutex<Script>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    if reader.read_line(&mut request)? == 0 {
        return Ok(());
    }
    let mut length = 0;
    let mut chunked = false;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().map_err(std::io::Error::other)?;
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    let body = if chunked {
        read_chunked_body(&mut reader)?
    } else {
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        body
    };

    let api = if !request.starts_with("POST ") {
        None
    } else if request.contains("/chat/completions") {
        Some(Api::ChatCompletions)
    } else if request.contains("/v1/messages") {
        Some(Api::AnthropicMessages)
    } else if request.contains(":generateContent") || request.contains(":streamGenerateContent") {
        Some(Api::Gemini)
    } else {
        None
    };
    let response = if let Some(api) = api {
        let parsed = serde_json::from_slice::<Value>(&body).ok();
        let streams = match api {
            Api::ChatCompletions | Api::AnthropicMessages => {
                parsed.as_ref().is_some_and(|body| body["stream"] == true)
            }
            Api::Gemini => request.contains(":streamGenerateContent"),
        };
        if matches!(api, Api::AnthropicMessages)
            && let Some(body) = parsed.as_ref()
            && is_anthropic_background(body)
        {
            let model = body["model"].as_str().unwrap_or("claude-haiku-4-5");
            let reply = Reply::text("Scripted session");
            let response = reply.anthropic_response(0, model, streams);
            let mut stream = reader.into_inner();
            stream.write_all(response.as_bytes())?;
            return stream.flush();
        }
        let gemini_agent = lock(script).gemini_agent;
        if matches!(api, Api::Gemini)
            && gemini_agent
            && let Some(body) = parsed.as_ref()
        {
            let has_tools = body["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty());
            if !has_tools {
                let reply = Reply::text("Scripted session");
                let tasks = BTreeMap::new();
                let response = reply
                    .gemini_response(0, streams, true, &tasks)
                    .expect("text reply")
                    .expect("text reply has no placeholders");
                let mut stream = reader.into_inner();
                stream.write_all(response.as_bytes())?;
                return stream.flush();
            }
        }
        let next = {
            let mut script = lock(script);
            script.served += 1;
            let number = script.served;
            let reply = if matches!(api, Api::Gemini) && script.gemini_agent {
                let (id, task) = parsed
                    .as_ref()
                    .map(gemini_conversation)
                    .unwrap_or((None, String::new()));
                if let Some(id) = id {
                    script
                        .gemini_tasks
                        .entry(id)
                        .or_insert_with(|| task.clone());
                }
                take_gemini_reply(&mut script.replies, &task)
            } else {
                script.replies.pop_front()
            };
            if reply.is_none() {
                script.unexpected.push("more calls than replies".to_owned());
            }
            reply.map(|reply| (number, reply, script.gemini_agent))
        };
        match next {
            Some((_, reply, _)) if reply.silent => {
                // Until the client hangs up, however it does.
                let _ = std::io::copy(&mut reader, &mut std::io::sink());
                return Ok(());
            }
            Some((number, reply, gemini_agent)) => {
                if let Some(delay) = reply.delay {
                    std::thread::sleep(delay);
                }
                if let Some(held) = &reply.held {
                    // A sender that is gone releases it too.
                    let _ = held.recv();
                }
                // Snapshot after any delay/hold so sibling Gemini conversations that started in
                // the meantime are visible to `{{id:...}}`.
                let tasks = if matches!(api, Api::Gemini) && gemini_agent {
                    lock(script).gemini_tasks.clone()
                } else {
                    BTreeMap::new()
                };
                let hold_end = matches!(api, Api::ChatCompletions) && streams && reply.hold_end;
                let unexpected = match api {
                    Api::ChatCompletions => Ok(reply.response(number, streams)),
                    Api::AnthropicMessages => {
                        let model = parsed
                            .as_ref()
                            .and_then(|body| body["model"].as_str())
                            .unwrap_or("claude-haiku-4-5");
                        Ok(reply.anthropic_response(number, model, streams))
                    }
                    Api::Gemini => reply
                        .gemini_response(number, streams, gemini_agent, &tasks)
                        .ok_or_else(|| {
                            "a Gemini call for a reply that it can't give there".to_owned()
                        })
                        .and_then(|r| r),
                };
                let response = match unexpected {
                    Ok(response) => response,
                    Err(message) => {
                        lock(script).unexpected.push(message.clone());
                        json_response(400, &json!({"error": {"message": message}}))
                    }
                };
                if hold_end {
                    let mut stream = reader.into_inner();
                    stream.write_all(response.as_bytes())?;
                    stream.flush()?;
                    let mut sink = [0u8; 1];
                    while stream.read(&mut sink).unwrap_or(0) > 0 {}
                    return Ok(());
                }
                response
            }
            None => json_response(400, &json!({"error": {"message": "the script has ended"}})),
        }
    } else {
        json_response(404, &json!({}))
    };
    let mut stream = reader.into_inner();
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn read_chunked_body(reader: &mut BufReader<TcpStream>) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let size = line.trim().split(';').next().unwrap_or_default();
        let len = usize::from_str_radix(size, 16).map_err(std::io::Error::other)?;
        if len == 0 {
            // Drain optional trailer headers and the terminating empty line (RFC 9112 §7.1)
            // before replying and closing the socket.
            let mut trailer = String::new();
            loop {
                trailer.clear();
                if reader.read_line(&mut trailer)? == 0 || trailer == "\r\n" || trailer == "\n" {
                    break;
                }
            }
            break;
        }
        let mut chunk = vec![0; len];
        reader.read_exact(&mut chunk)?;
        body.extend_from_slice(&chunk);
        let mut crlf = String::new();
        reader.read_line(&mut crlf)?;
    }
    Ok(body)
}

fn extract_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().or_else(|| item["text"].as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn is_anthropic_background(body: &Value) -> bool {
    let Some(messages) = body["messages"].as_array() else {
        return false;
    };
    if messages.is_empty() || messages.iter().all(|m| m["role"] == "system") {
        return true;
    }
    let has_tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    if has_tools {
        return false;
    }
    let mut text = extract_text(&body["system"]).to_ascii_lowercase();
    for msg in messages {
        if msg["role"] == "user" {
            text.push('\n');
            text.push_str(&extract_text(&msg["content"]).to_ascii_lowercase());
        }
    }
    [
        "title",
        "session name",
        "naming a coding session",
        "kebab-case name",
        "<tools-used-before-summary>",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn gemini_conversation(body: &Value) -> (Option<String>, String) {
    let system_node = &body["systemInstruction"];
    let system = extract_text(system_node.get("parts").unwrap_or(system_node));
    let id = system.lines().find_map(|line| {
        line.strip_prefix("Conversation ID: ")
            .map(|rest| rest.trim().to_owned())
    });
    let task = body["contents"]
        .as_array()
        .and_then(|contents| contents.first())
        .map(|first| extract_text(&first["parts"]))
        .unwrap_or_default();
    (id, task)
}

fn take_gemini_reply(replies: &mut VecDeque<Reply>, task: &str) -> Option<Reply> {
    let targets_task = replies
        .iter()
        .any(|reply| reply.to.is_some_and(|needle| task.contains(needle)));
    let pos = replies.iter().position(|reply| match reply.to {
        Some(needle) => targets_task && task.contains(needle),
        None => !targets_task,
    })?;
    replies.remove(pos)
}

fn fill_gemini_ids(value: &Value, tasks: &BTreeMap<String, String>) -> Result<Value, String> {
    match value {
        Value::String(text) => {
            let mut out = text.clone();
            while let Some(start) = out.find("{{id:") {
                let rest = &out[start + 5..];
                let end = rest
                    .find("}}")
                    .ok_or_else(|| format!("unclosed {{{{id: in {text:?}"))?;
                let needle = &rest[..end];
                let id = tasks
                    .iter()
                    .find(|(_, task)| task.contains(needle))
                    .map(|(id, _)| id.as_str())
                    .ok_or_else(|| {
                        let known: Vec<&str> = tasks.values().map(String::as_str).collect();
                        format!(
                            "no Gemini conversation matching {{{{id:{needle}}}}} (known: {known:?})"
                        )
                    })?;
                out.replace_range(start..start + 5 + end + 2, id);
            }
            Ok(Value::String(out))
        }
        Value::Array(items) => items
            .iter()
            .map(|item| fill_gemini_ids(item, tasks))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), fill_gemini_ids(v, tasks)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use serde_json::{Value, json};

    use super::{Reply, ScriptedModel};

    /// What the model answers a call with, as its headers and its body.
    fn call(model: &ScriptedModel, streams: bool) -> (String, String) {
        post(model, "/v1/chat/completions", &json!({"stream": streams}))
    }

    /// The same for a call of Gemini's API, whose path says whether it streams.
    fn call_gemini(model: &ScriptedModel, method: &str) -> (String, String) {
        let path = format!("/v1beta/models/gemini-2.5-flash:{method}");
        post(model, &path, &json!({"contents": []}))
    }

    fn post(model: &ScriptedModel, path: &str, body: &Value) -> (String, String) {
        let host = model.gemini_url().strip_prefix("http://").unwrap();
        let body = body.to_string();
        let mut stream = TcpStream::connect(host).unwrap();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (headers, body) = answer.split_once("\r\n\r\n").unwrap();
        (headers.to_owned(), body.to_owned())
    }

    fn events(body: &str) -> Vec<Value> {
        body.lines()
            .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
            .collect()
    }

    #[test]
    fn a_reply_is_streamed_only_to_a_call_that_asks_for_it() {
        let hello = || Reply::text("Hello.");
        let model = ScriptedModel::start(vec![hello(), hello()]).unwrap();

        let (headers, body) = call(&model, false);
        assert!(headers.contains("application/json"), "{headers}");
        let whole: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(whole["choices"][0]["message"]["content"], "Hello.");

        assert!(!model.is_spent());
        let (headers, body) = call(&model, true);
        assert!(headers.contains("text/event-stream"), "{headers}");
        assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
        let events = events(&body);
        assert_eq!(events[0]["choices"][0]["delta"]["content"], "Hello.");
        assert_eq!(events[1]["choices"][0]["finish_reason"], "stop");
        assert!(model.is_spent());
        model.finish().unwrap();
    }

    #[test]
    fn one_reply_can_stream_in_pieces_and_call_several_tools_with_its_own_usage() {
        let reply = Reply::reasoning("I need ")
            .and_reasoning("two tools.")
            .and_text("Running them.")
            .and_tool_call("bash", json!({"command": "ls"}))
            .and_tool_call("read", json!({"path": "a.txt"}))
            .usage(1000, 600, 20);
        let model = ScriptedModel::start(vec![reply]).unwrap();

        let events = events(&call(&model, true).1);

        let deltas: Vec<&Value> = events
            .iter()
            .map(|event| &event["choices"][0]["delta"])
            .collect();
        assert_eq!(deltas[0]["role"], "assistant");
        assert_eq!(deltas[0]["reasoning_content"], "I need ");
        assert_eq!(deltas[1]["reasoning_content"], "two tools.");
        assert_eq!(deltas[2]["content"], "Running them.");
        let calls = &deltas[3]["tool_calls"];
        assert_eq!(calls[0]["index"], 0);
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["function"]["name"], "bash");
        assert_eq!(calls[1]["index"], 1);
        assert_eq!(calls[1]["id"], "call_1_1");
        assert_eq!(calls[1]["function"]["arguments"], r#"{"path":"a.txt"}"#);
        let end = &events[4];
        assert_eq!(end["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            end["usage"],
            json!({
                "prompt_tokens": 1000,
                "completion_tokens": 20,
                "total_tokens": 1020,
                "prompt_tokens_details": {"cached_tokens": 600},
            })
        );
        assert_eq!(events.len(), 5);
        model.finish().unwrap();
    }

    #[test]
    fn a_refusal_has_its_status_and_code_and_a_503_says_to_wait() {
        let model = ScriptedModel::start(Vec::new()).unwrap();
        model.add([
            Reply::refusal(503, None, "Overloaded."),
            Reply::refusal(400, Some("context_length_exceeded"), "Too long."),
        ]);

        let (headers, _) = call(&model, true);
        assert!(headers.starts_with("HTTP/1.1 503 "), "{headers}");
        assert!(headers.contains("Retry-After: "), "{headers}");
        let (headers, body) = call(&model, true);
        assert!(headers.starts_with("HTTP/1.1 400 "), "{headers}");
        assert!(!headers.contains("Retry-After: "), "{headers}");
        let error: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(error["error"]["code"], "context_length_exceeded");
        model.finish().unwrap();
    }

    #[test]
    fn a_stream_that_breaks_off_says_its_error_instead_of_its_end() {
        let reply = Reply::tool_call("bash", json!({"command": "ls"})).broken_off("Overloaded.");
        let model = ScriptedModel::start(vec![reply]).unwrap();

        let events = events(&call(&model, true).1);
        let called = &events[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(called["function"]["name"], "bash");
        assert_eq!(events[1]["error"]["message"], "Overloaded.");
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn a_gemini_call_gets_its_reply_in_geminis_format() {
        let hello = || Reply::text("Hello.");
        let model = ScriptedModel::start(vec![hello(), hello()]).unwrap();

        let (headers, body) = call_gemini(&model, "streamGenerateContent?alt=sse");
        assert!(headers.contains("text/event-stream"), "{headers}");
        let events = events(&body);
        assert_eq!(events.len(), 1, "{body}");
        let (headers, body) = call_gemini(&model, "generateContent");
        assert!(headers.contains("application/json"), "{headers}");
        let whole: Value = serde_json::from_str(&body).unwrap();

        for reply in [&events[0], &whole] {
            let candidate = &reply["candidates"][0];
            assert_eq!(
                candidate["content"],
                json!({"role": "model", "parts": [{"text": "Hello."}]})
            );
            assert_eq!(candidate["finishReason"], "STOP");
            assert!(reply["usageMetadata"]["promptTokenCount"].is_u64());
        }
        model.finish().unwrap();
    }

    #[test]
    fn a_gemini_call_is_refused_with_geminis_status() {
        let refusal = Reply::refusal(400, Some("INVALID_ARGUMENT"), "No.");
        let model = ScriptedModel::start(vec![refusal]).unwrap();

        let (headers, body) = call_gemini(&model, "streamGenerateContent?alt=sse");

        assert!(headers.starts_with("HTTP/1.1 400 "), "{headers}");
        let error: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            error["error"],
            json!({"code": 400, "message": "No.", "status": "INVALID_ARGUMENT"})
        );
        model.finish().unwrap();
    }

    #[test]
    fn a_reply_that_the_script_cannot_give_in_geminis_format_is_reported() {
        let reply = Reply::tool_call("bash", json!({"command": "ls"}));
        let model = ScriptedModel::start(vec![reply]).unwrap();

        let (headers, _) = call_gemini(&model, "generateContent");

        assert!(headers.starts_with("HTTP/1.1 400 "), "{headers}");
        let error = model.finish().unwrap_err();
        assert!(error.contains("Gemini"), "{error}");
    }

    #[test]
    fn an_anthropic_call_streams_thinking_text_tools_and_skips_naming() {
        let reply = Reply::reasoning("Let me check.")
            .and_text("Running.")
            .and_tool_call("Bash", json!({"command": "echo hi"}))
            .usage(150, 40, 12)
            .cache_write(10);
        let model = ScriptedModel::start(vec![reply]).unwrap();

        let (_, naming) = post(
            &model,
            "/v1/messages",
            &json!({
                "model": "claude-haiku-4-5",
                "messages": [{"role": "user", "content": "Give a short title for this session"}],
                "stream": true,
            }),
        );
        assert!(naming.contains("Scripted session"), "{naming}");
        assert!(!model.is_spent());

        let (headers, body) = post(
            &model,
            "/v1/messages",
            &json!({
                "model": "claude-haiku-4-5",
                "tools": [{"name": "Bash"}],
                "messages": [{"role": "user", "content": "Run echo"}],
                "stream": true,
            }),
        );
        assert!(headers.contains("text/event-stream"), "{headers}");
        assert!(body.contains("thinking_delta"), "{body}");
        assert!(body.contains("text_delta"), "{body}");
        assert!(body.contains("input_json_delta"), "{body}");
        assert!(body.contains(r#""input_tokens":100"#), "{body}");
        assert!(body.contains(r#""cache_read_input_tokens":40"#), "{body}");
        assert!(
            body.contains(r#""cache_creation_input_tokens":10"#),
            "{body}"
        );
        assert!(body.contains(r#""stop_reason":"tool_use""#), "{body}");
        assert!(body.contains("message_stop"), "{body}");
        model.finish().unwrap();
    }

    #[test]
    fn a_gemini_agent_answers_titles_separately_and_streams_tools_and_thoughts() {
        let replies = vec![
            Reply::reasoning("Plan.")
                .and_text("Calling.")
                .and_tool_call(
                    "run_command",
                    json!({"CommandLine": "echo hi", "toolSummary": "Echo hi"}),
                ),
            Reply::text("Child reply.").to("child task"),
            Reply::text("Done."),
        ];
        let model = ScriptedModel::start_gemini(replies).unwrap();

        let (_, title) = post(
            &model,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            &json!({"contents": [{"parts": [{"text": "Title?"}]}]}),
        );
        assert!(title.contains("Scripted session"), "{title}");

        let (_, first) = post(
            &model,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            &json!({
                "systemInstruction": {"parts": [{"text": "Conversation ID: conv-root"}]},
                "tools": [{"functionDeclarations": [{"name": "run_command"}]}],
                "contents": [{"parts": [{"text": "Main task"}]}],
            }),
        );
        assert!(first.contains(r#""thought":true"#), "{first}");
        assert!(first.contains(r#""functionCall""#), "{first}");
        assert!(first.contains(r#""toolSummary":"Echo hi""#), "{first}");

        let (_, child) = post(
            &model,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            &json!({
                "systemInstruction": {"parts": [{"text": "Conversation ID: conv-child"}]},
                "tools": [{"functionDeclarations": [{"name": "read_file"}]}],
                "contents": [{"parts": [{"text": "Please do the child task"}]}],
            }),
        );
        assert!(child.contains("Child reply."), "{child}");

        let (_, third) = post(
            &model,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            &json!({
                "systemInstruction": {"parts": [{"text": "Conversation ID: conv-root"}]},
                "tools": [{"functionDeclarations": [{"name": "run_command"}]}],
                "contents": [{"parts": [{"text": "Main task"}]}],
            }),
        );
        assert!(third.contains("Done."), "{third}");
        let first_total = events(&first).last().unwrap()["usageMetadata"]["totalTokenCount"]
            .as_u64()
            .unwrap();
        let third_total = events(&third).last().unwrap()["usageMetadata"]["totalTokenCount"]
            .as_u64()
            .unwrap();
        assert_ne!(first_total, third_total);
        model.finish().unwrap();
    }

    #[test]
    fn a_gemini_agent_fills_subagent_ids_from_system_instruction_parts() {
        let replies = vec![
            Reply::text("Child reply.").to("child task"),
            Reply::tool_call(
                "manage_subagents",
                json!({"Action": "kill", "ConversationIds": ["{{id:child task}}"]}),
            ),
        ];
        let model = ScriptedModel::start_gemini(replies).unwrap();

        let _ = post(
            &model,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            &json!({
                "systemInstruction": {"parts": [{"text": "Preamble\nConversation ID: conv-child\nMore"}]},
                "tools": [{"functionDeclarations": [{"name": "read_file"}]}],
                "contents": [{"parts": [{"text": "Please do the child task"}]}],
            }),
        );
        let (_, kill) = post(
            &model,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            &json!({
                "systemInstruction": {"parts": [{"text": "Conversation ID: conv-root"}]},
                "tools": [{"functionDeclarations": [{"name": "manage_subagents"}]}],
                "contents": [{"parts": [{"text": "Main task"}]}],
            }),
        );
        assert!(
            kill.contains(r#""ConversationIds":["conv-child"]"#),
            "{kill}"
        );
        model.finish().unwrap();
    }

    #[test]
    fn chunked_request_drains_trailers_and_terminating_crlf() {
        let model = ScriptedModel::start(vec![Reply::text("one"), Reply::text("two")]).unwrap();
        let host = model.gemini_url().strip_prefix("http://").unwrap();
        for trailer in ["", "X-Checksum: abc\r\n"] {
            let payload = r#"{"stream":false}"#;
            let mut stream = TcpStream::connect(host).unwrap();
            write!(
                stream,
                "POST /v1/chat/completions HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
                 {:x}\r\n{payload}\r\n0\r\n{trailer}\r\n",
                payload.len()
            )
            .unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        }
        model.finish().unwrap();
    }
}
