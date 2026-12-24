//! A model on localhost that gives scripted replies, for what a real model can't be made to do
//! on demand. It speaks OpenAI's Chat Completions without streaming.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

/// What one call of the model gets.
#[derive(Default)]
pub struct Reply {
    reasoning: Option<&'static str>,
    text: Option<&'static str>,
    tool: Option<(&'static str, Value)>,
    /// Whether the output limit cut it off.
    cut_off: bool,
    /// The HTTP status and message of a refusal, instead of a reply.
    refusal: Option<(u16, &'static str)>,
    /// What it waits for before it is sent.
    held: Option<Receiver<()>>,
}

impl Reply {
    pub fn text(text: &'static str) -> Self {
        Self {
            text: Some(text),
            ..Self::default()
        }
    }

    pub fn reasoning(reasoning: &'static str) -> Self {
        Self {
            reasoning: Some(reasoning),
            ..Self::default()
        }
    }

    pub fn tool_call(name: &'static str, arguments: Value) -> Self {
        Self {
            tool: Some((name, arguments)),
            ..Self::default()
        }
    }

    /// An HTTP 400, which a client doesn't retry. It is held until `release` is sent to.
    pub fn refusal(message: &'static str, release: Receiver<()>) -> Self {
        Self {
            refusal: Some((400, message)),
            held: Some(release),
            ..Self::default()
        }
    }

    /// The same reply, cut off by the output limit.
    pub fn cut_off(self) -> Self {
        Self {
            cut_off: true,
            ..self
        }
    }

    /// The HTTP status and body. `number` tells the ids of one reply from another's.
    fn response(&self, number: usize) -> (u16, Value) {
        if let Some((status, message)) = self.refusal {
            let error = json!({"message": message, "type": "invalid_request_error"});
            return (status, json!({"error": error}));
        }
        let mut message = json!({"role": "assistant", "content": self.text});
        if let Some(reasoning) = self.reasoning {
            message["reasoning_content"] = json!(reasoning);
        }
        if let Some((name, arguments)) = &self.tool {
            message["tool_calls"] = json!([{
                "id": format!("call_{number}"),
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            }]);
        }
        let finish_reason = match (&self.tool, self.cut_off) {
            (_, true) => "length",
            (Some(_), false) => "tool_calls",
            (None, false) => "stop",
        };
        let body = json!({
            "id": format!("chatcmpl-{number}"),
            "object": "chat.completion",
            "created": 0,
            "model": "scripted",
            "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
        });
        (200, body)
    }
}

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    served: usize,
    /// What the client did that the script doesn't allow for.
    unexpected: Vec<String>,
}

pub struct ScriptedModel {
    /// The base URL of the provider.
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

    let is_call = request.starts_with("POST ") && request.contains("/chat/completions");
    let (status, response) = if is_call {
        let next = {
            let mut script = lock(script);
            script.served += 1;
            let number = script.served;
            let reply = script.replies.pop_front();
            if reply.is_none() {
                script.unexpected.push("more calls than replies".to_owned());
            }
            let streams =
                serde_json::from_slice::<Value>(&body).is_ok_and(|body| body["stream"] == true);
            if streams {
                script.unexpected.push("a call that streams".to_owned());
            }
            reply.map(|reply| (number, reply))
        };
        match next {
            Some((number, reply)) => {
                if let Some(held) = &reply.held {
                    // A sender that is gone releases it too.
                    let _ = held.recv();
                }
                reply.response(number)
            }
            None => (400, json!({"error": {"message": "the script has ended"}})),
        }
    } else {
        (404, json!({}))
    };
    let response = response.to_string();
    let mut stream = reader.into_inner();
    write!(
        stream,
        "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    )?;
    stream.flush()
}
