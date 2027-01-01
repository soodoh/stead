//! A model on localhost that gives scripted replies, for what a real model can't be made to do
//! on demand. It speaks OpenAI's Chat Completions and, for text and errors, Gemini's API. It
//! streams a reply to a call that asks for it.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

/// What one call of the model gets.
#[derive(Default)]
pub struct Reply {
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
    /// What it waits for before it is sent.
    held: Option<Receiver<()>>,
    /// Whether it never comes.
    silent: bool,
}

#[derive(Clone, Copy)]
struct Usage {
    /// All of the prompt, what was read from the cache included.
    prompt: u32,
    cached: u32,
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

    /// The same reply to a Chat Completions call, saying it used these tokens. `cached` of the
    /// `prompt` were read from the cache.
    pub fn usage(self, prompt: u32, cached: u32, completion: u32) -> Self {
        Self {
            usage: Some(Usage {
                prompt,
                cached,
                completion,
            }),
            ..self
        }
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

    /// The same for a call of Gemini's API, or `None` for a reply that isn't written in its format
    /// here: any but a whole text and an error.
    fn gemini_response(&self, streams: bool) -> Option<String> {
        if let Some(refusal) = &self.refusal {
            let error = json!({
                "code": refusal.status,
                "message": refusal.message,
                "status": refusal.code,
            });
            return Some(json_response(refusal.status, &json!({"error": error})));
        }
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
        Some(if streams {
            event_stream(&format!("data: {body}\n\n"))
        } else {
            json_response(200, &body)
        })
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
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/v1", listener.local_addr()?);
        let script = Arc::new(Mutex::new(Script {
            replies: replies.into(),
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
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().map_err(std::io::Error::other)?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    let api = if !request.starts_with("POST ") {
        None
    } else if request.contains("/chat/completions") {
        Some(Api::ChatCompletions)
    } else if request.contains(":generateContent") || request.contains(":streamGenerateContent") {
        Some(Api::Gemini)
    } else {
        None
    };
    let response = if let Some(api) = api {
        let streams = match api {
            Api::ChatCompletions => {
                serde_json::from_slice::<Value>(&body).is_ok_and(|body| body["stream"] == true)
            }
            Api::Gemini => request.contains(":streamGenerateContent"),
        };
        let next = {
            let mut script = lock(script);
            script.served += 1;
            let number = script.served;
            let reply = script.replies.pop_front();
            if reply.is_none() {
                script.unexpected.push("more calls than replies".to_owned());
            }
            reply.map(|reply| (number, reply))
        };
        match next {
            Some((_, reply)) if reply.silent => {
                // Until the client hangs up, however it does.
                let _ = std::io::copy(&mut reader, &mut std::io::sink());
                return Ok(());
            }
            Some((number, reply)) => {
                if let Some(held) = &reply.held {
                    // A sender that is gone releases it too.
                    let _ = held.recv();
                }
                match api {
                    Api::ChatCompletions => reply.response(number, streams),
                    Api::Gemini => reply.gemini_response(streams).unwrap_or_else(|| {
                        let unexpected = "a Gemini call for a reply that it can't give there";
                        lock(script).unexpected.push(unexpected.to_owned());
                        json_response(400, &json!({"error": {"message": unexpected}}))
                    }),
                }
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
}
