//! The network listener: HTTP on the address in `listen`, and the protocol's WebSocket at `/ws`.
//! It is off by default.
//!
//! It follows the settings by itself. When `listen` changes, it moves to the new address, and the
//! connections that are open stay so. `listen.public_url` and `web.allowed_origins` count from the
//! next request. An address it can't have, such as Tailscale's while that is off, is tried
//! again until it can, and never keeps Steady from starting.
//!
//! It speaks no TLS, which is up to a proxy in front of it. Anyone who can reach it can ask it
//! for things, so a [session](crate::connections) on it takes no `local` auth, and a request from a
//! web page has to come from an [origin] that is allowed.
//!
//! Each request has a thread and a connection of its own. The one for `/ws` turns into a session,
//! and what every other path gets is up to [`page`].

use std::borrow::Cow;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tungstenite::error::ProtocolError;
use tungstenite::handshake::machine::TryParse;
use tungstenite::handshake::server::{Request, create_response_with_body, write_response};
use tungstenite::http::header::{
    ALLOW, CACHE_CONTROL, CONNECTION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
    REFERRER_POLICY, SEC_WEBSOCKET_VERSION, X_CONTENT_TYPE_OPTIONS,
};
use tungstenite::http::{HeaderValue, Response, StatusCode};

use crate::connections::Sessions;
use crate::listener::is_transient;
use crate::settings::sections::Listen;
use crate::settings::watch::LiveSettings;
use crate::upgrade::Upgrader;

mod origin;

/// How long a client may take to send its request, and then to take the answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long Steady waits for a client to close a connection that is done with.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// The longest head of a request that is read.
const MAX_HEAD_LEN: usize = 32 * 1024;
/// How long until an address that couldn't be bound is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(2);

/// The page at `/pair`, where the links that pair a Device lead.
const PAIR_PAGE: &str = include_str!("web/pair.html");

/// Where Steady listens on the network now, if it does. Its clones share it.
#[derive(Clone, Default)]
pub struct BoundAddress(Arc<Mutex<Option<SocketAddr>>>);

impl BoundAddress {
    /// The address, with the port that the system picked if the settings say 0.
    pub fn get(&self) -> Option<SocketAddr> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, address: Option<SocketAddr>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = address;
    }
}

/// Listens on the network whenever the settings say so. Dropping it stops that, and returns once
/// it starts no more sessions. Those that it started go on.
pub struct WebListener {
    address: BoundAddress,
    stopping: Arc<AtomicBool>,
    wake: Arc<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl WebListener {
    /// Listens as `settings` say, now and after every change, and hands the connections to `/ws`
    /// over to `sessions`.
    pub fn start(
        settings: &LiveSettings,
        sessions: Arc<Sessions>,
        upgrader: Arc<Upgrader>,
    ) -> io::Result<Self> {
        let (wake, woken) = UnixStream::pair()?;
        // A full socket wakes it as well as one more byte would.
        wake.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        let wake = Arc::new(wake);
        let stopping = Arc::new(AtomicBool::new(false));
        let address = BoundAddress::default();
        let mut acceptor = Acceptor {
            settings: settings.clone(),
            sessions,
            upgrader,
            address: address.clone(),
            stopping: Arc::clone(&stopping),
            woken,
            wanted: None,
            listener: None,
            requests: Vec::new(),
        };
        // Here, so that it listens by the time that Steady says it has started.
        acceptor.follow_settings();
        settings.subscribe({
            let wake = Arc::clone(&wake);
            move |_| wake_up(&wake)
        });
        let thread = thread::Builder::new()
            .name("steady-web".to_owned())
            .spawn(move || acceptor.run())?;
        Ok(Self {
            address,
            stopping,
            wake,
            thread: Some(thread),
        })
    }

    /// Where it listens, now and later.
    pub fn address(&self) -> BoundAddress {
        self.address.clone()
    }
}

impl Drop for WebListener {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        wake_up(&self.wake);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Wakes the acceptor. It fails only when the acceptor is gone, or has yet to notice an earlier call.
fn wake_up(mut wake: &UnixStream) {
    let _ = wake.write(&[0]);
}

/// The thread that listens.
struct Acceptor {
    settings: LiveSettings,
    sessions: Arc<Sessions>,
    upgrader: Arc<Upgrader>,
    address: BoundAddress,
    stopping: Arc<AtomicBool>,
    /// Has something to read once the settings have changed, or Steady stops.
    woken: UnixStream,
    /// The address in the settings that were followed last.
    wanted: Option<SocketAddr>,
    /// Listens on that address, unless that failed.
    listener: Option<TcpListener>,
    /// The connections whose request isn't answered yet.
    requests: Vec<(Weak<TcpStream>, JoinHandle<()>)>,
}

impl Acceptor {
    fn run(mut self) {
        loop {
            let has_connection = self.wait();
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            self.follow_settings();
            if has_connection {
                self.accept();
            }
        }
        for (stream, thread) in self.requests.drain(..) {
            if let Some(stream) = stream.upgrade() {
                // It fails only when the client has gone already.
                let _ = stream.shutdown(Shutdown::Both);
            }
            let _ = thread.join();
        }
    }

    /// Waits until there is a connection to accept, which it returns, or something else to do.
    fn wait(&self) -> bool {
        let readable = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // `poll` skips a negative descriptor.
        let listener = self.listener.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        let mut polls = [readable(self.woken.as_raw_fd()), readable(listener)];
        let timeout = if self.listener.is_none() && self.wanted.is_some() {
            RETRY_AFTER.as_millis() as libc::c_int
        } else {
            -1
        };
        // SAFETY: `polls` is an array of two valid pollfds.
        if unsafe { libc::poll(polls.as_mut_ptr(), 2, timeout) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != ErrorKind::Interrupted {
                tracing::warn!(%error, "cannot wait for connections from the network");
                thread::sleep(Duration::from_millis(10));
            }
            return false;
        }
        while matches!((&self.woken).read(&mut [0; 64]), Ok(1..)) {}
        polls[1].revents != 0
    }

    /// Moves to the address in the settings, if it isn't there.
    fn follow_settings(&mut self) {
        let wanted = self.settings.current().get::<Listen>().listen.address;
        let is_retry = wanted == self.wanted;
        if is_retry && (self.listener.is_some() || wanted.is_none()) {
            return;
        }
        // First, because the new address can be another way to say the old one, such as
        // `0.0.0.0` for `127.0.0.1`.
        self.listener = None;
        self.wanted = wanted;
        let mut bound = None;
        match wanted.map(bind) {
            None => tracing::info!("no longer listening on the network"),
            Some(Ok((listener, address))) => {
                tracing::info!(%address, "listening on the network");
                self.listener = Some(listener);
                bound = Some(address);
            }
            Some(Err(_)) if is_retry => {}
            Some(Err(error)) => {
                let address = wanted.map(tracing::field::display);
                tracing::error!(address, %error, "cannot listen on the network; trying again until it works");
            }
        }
        self.address.set(bound);
    }

    /// Takes the next connection, and answers its request on a thread of its own.
    fn accept(&mut self) {
        let Some(listener) = &self.listener else {
            return;
        };
        let accepted = {
            let _accepting = self.upgrader.hold_off();
            listener.accept()
        };
        let stream = match accepted {
            Ok((stream, _)) => Arc::new(stream),
            // The client left before its turn came, or the listener has only just been bound.
            Err(error) if error.kind() == ErrorKind::WouldBlock => return,
            Err(error) if is_transient(&error) => {
                tracing::warn!(%error, "accept failed");
                // Out of descriptors or memory would otherwise spin.
                thread::sleep(Duration::from_millis(10));
                return;
            }
            Err(error) => {
                tracing::error!(%error, "the network listener failed; binding it again");
                self.listener = None;
                self.address.set(None);
                return;
            }
        };
        self.requests.retain(|(_, thread)| !thread.is_finished());
        let connection = Arc::downgrade(&stream);
        let (settings, sessions) = (self.settings.clone(), Arc::clone(&self.sessions));
        let thread = thread::Builder::new()
            .name("steady-http".to_owned())
            .spawn(move || {
                // It fails when the client leaves or takes too long, as a health check may.
                if let Err(error) = serve(stream, &settings, &sessions) {
                    tracing::debug!(%error, "a request from the network came to nothing");
                }
            });
        match thread {
            Ok(thread) => self.requests.push((connection, thread)),
            Err(error) => tracing::error!(%error, "cannot serve a connection from the network"),
        }
    }
}

/// Listens on `address`, and returns where that is.
fn bind(address: SocketAddr) -> io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(address)?;
    // Accepting must not block, because it holds off upgrades.
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    Ok((listener, address))
}

/// Answers the one request on `stream`, and starts a session on it if that was for `/ws`.
fn serve(stream: Arc<TcpStream>, settings: &LiveSettings, sessions: &Sessions) -> io::Result<()> {
    // On macOS a connection starts out as its listener is.
    stream.set_nonblocking(false)?;
    // Output comes in small pieces, and each should arrive at once.
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    let response = match read_request(&stream)? {
        Ok(request) => answer(&request, settings),
        Err(refusal) => refusal,
    };
    let mut bytes = Vec::new();
    write_response(&mut bytes, &response).map_err(io::Error::other)?;
    bytes.extend_from_slice(response.body());
    (&*stream).write_all(&bytes)?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return finish(&stream);
    }
    // The session has its own ways to tell that a client is gone.
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    // Unless Steady is stopping, and just now closing it.
    if let Some(stream) = Arc::into_inner(stream) {
        tracing::debug!("connection from the network admitted");
        sessions.start_web_socket(stream)?;
    }
    Ok(())
}

/// Reads a request, which has no body, or returns what to answer to something else.
fn read_request(stream: &TcpStream) -> io::Result<Result<Request, Response<Body>>> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut head = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let read = read_before(deadline, stream, &mut buf)?;
        if read == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        head.extend_from_slice(&buf[..read]);
        let refusal = match Request::try_parse(&head) {
            Ok(Some((len, request))) if len == head.len() => return Ok(Ok(request)),
            Ok(None) if head.len() < MAX_HEAD_LEN => continue,
            Ok(None) => text(
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                "The request is too large.\n",
            ),
            Err(tungstenite::Error::Protocol(ProtocolError::WrongHttpMethod)) => {
                let mut response = text(StatusCode::METHOD_NOT_ALLOWED, "");
                let headers = response.headers_mut();
                headers.insert(ALLOW, HeaderValue::from_static("GET"));
                response
            }
            Ok(Some(_)) | Err(_) => text(StatusCode::BAD_REQUEST, "Not a request Steady takes.\n"),
        };
        return Ok(Err(refusal));
    }
}

/// Closes `stream` once the client has the answer. Closing it at once could take back an answer
/// that is still on its way, if the client had sent more than was read.
fn finish(stream: &TcpStream) -> io::Result<()> {
    stream.shutdown(Shutdown::Write)?;
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    while read_before(deadline, stream, &mut [0; 4096])? > 0 {}
    Ok(())
}

/// Reads what there is, and fails when nothing comes before `deadline`.
fn read_before(deadline: Instant, mut stream: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(buf) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

type Body = Cow<'static, [u8]>;

/// What a `GET` request is answered with. When that switches protocols, a session follows.
fn answer(request: &Request, settings: &LiveSettings) -> Response<Body> {
    if !origin::may_connect(request.headers(), &settings.current()) {
        let origin = request.headers().get("origin");
        tracing::warn!(
            ?origin,
            "refused a web page whose origin isn't in web.allowed_origins"
        );
        return text(
            StatusCode::FORBIDDEN,
            "This page's origin isn't in Steady's `web.allowed_origins`.\n",
        );
    }
    match request.uri().path() {
        "/ws" => create_response_with_body(request, Body::default).unwrap_or_else(|_| {
            let mut response = text(StatusCode::BAD_REQUEST, "This is for WebSockets only.\n");
            let headers = response.headers_mut();
            headers.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
            response
        }),
        path => page(path),
    }
}

/// What every path but `/ws` gets.
///
/// The web UI's files belong here, before the built-in answers: it has a `/pair` of its own, and
/// takes every path that nothing else does. While it is off, these are all there is.
fn page(path: &str) -> Response<Body> {
    match path {
        "/pair" => {
            let mut response = response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                PAIR_PAGE.as_bytes(),
            );
            let policy = "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; \
                          form-action 'none'; frame-ancestors 'none'";
            let headers = response.headers_mut();
            headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(policy));
            response
        }
        _ => text(StatusCode::NOT_FOUND, "Not found.\n"),
    }
}

fn text(status: StatusCode, body: &'static str) -> Response<Body> {
    response(status, "text/plain; charset=utf-8", body.as_bytes())
}

fn response(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<Body>,
) -> Response<Body> {
    let body = body.into();
    let len = body.len();
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_LENGTH, len.into());
    for (name, value) in [
        (CONTENT_TYPE, content_type),
        (CONNECTION, "close"),
        // The web UI can be turned on at any time, which changes the answer.
        (CACHE_CONTROL, "no-store"),
        (REFERRER_POLICY, "no-referrer"),
        (X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}
