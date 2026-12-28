//! Reaching a Steady over a WebSocket, directly or through an HTTP CONNECT proxy.

mod proxy;

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConnection, RootCertStore};
use stead_protocol::codec::{Frame, MAX_FRAME_LEN, ProtocolError, websocket};
use tungstenite::error::CapacityError;
use tungstenite::http::Uri;
use tungstenite::http::uri::PathAndQuery;
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

use crate::{Connection, Decode, Encode, End, lock};
use proxy::Proxy;

/// Where Steady serves its WebSocket, for a Route whose URL has no path.
const DEFAULT_PATH: &str = "/ws";

/// How long one address may take to accept a connection. Later steps have no limit of their own:
/// the client closes a connection that brings no frame, whatever it is waiting for.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest HTTP response head that is read.
const MAX_HEAD_LEN: usize = 64 * 1024;

/// How much is read from the socket at a time.
const READ_LEN: usize = 64 * 1024;

/// A Route to a Steady over a WebSocket.
///
/// `wss://` goes through the HTTP CONNECT proxy that `HTTPS_PROXY` names, or else `ALL_PROXY`,
/// unless `NO_PROXY` lists the host. Each also counts in lower case, which goes first. The server's
/// certificate must be one that the system trusts.
///
/// `ws://` isn't encrypted, and nothing ties a Device's authentication to one connection, so it is
/// refused except to loopback and the tailnet's own addresses, `100.64.0.0/10` and
/// `fd7a:115c:a1e0::/48`. Of a host name's addresses, it only tries those. It takes no proxy from
/// the environment, and one that the Route has must be at such an address too.
#[derive(Clone, PartialEq, Eq)]
pub struct WebSocketRoute {
    url: String,
    proxy: Option<String>,
}

impl fmt::Debug for WebSocketRoute {
    /// Without the proxy's URL, which can hold a password.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocketRoute")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl WebSocketRoute {
    /// A Route to `url`, such as `wss://steady.example.com`. Without a path, that is `/ws`.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            proxy: None,
        }
    }

    /// The WebSocket URL this Route connects to.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The per-Route `proxy` override (`"none"` or an `http://` proxy URL), if set.
    ///
    /// A proxy URL can contain credentials, so avoid logging or displaying it raw.
    pub fn proxy(&self) -> Option<&str> {
        self.proxy.as_deref()
    }

    /// Whether this Route uses TLS (`wss://`).
    pub fn is_tls(&self) -> bool {
        self.url.starts_with("wss://")
    }

    /// The same Route through `proxy`, such as `http://proxy.example.com:3128`, whatever the
    /// environment says. With `none`, it goes through no proxy.
    #[must_use]
    pub fn with_proxy(self, proxy: impl Into<String>) -> Self {
        Self {
            proxy: Some(proxy.into()),
            ..self
        }
    }

    /// Checks this Route's URL and per-Route `proxy` without doing DNS or network I/O.
    ///
    /// Error messages never repeat the `proxy` URL, which can hold a password.
    pub(crate) fn validate_config(&self) -> Result<(), String> {
        let target = Target::parse(&self.url).map_err(Failure::into_message)?;
        if !target.tls
            && let Ok(address) = without_brackets(&target.host).parse::<IpAddr>()
            && !may_go_unencrypted(address)
        {
            return Err(format!(
                "`ws://` isn't encrypted, so it only goes to loopback and tailnet addresses, and \
                 {} isn't one: use `wss://`",
                target.host
            ));
        }
        match self.proxy.as_deref() {
            None | Some("none") => Ok(()),
            Some(url) => {
                let proxy =
                    Proxy::parse(url).map_err(|why| format!("this Route's `proxy` {why}"))?;
                if !target.tls
                    && let Ok(address) = without_brackets(&proxy.host).parse::<IpAddr>()
                    && !may_go_unencrypted(address)
                {
                    return Err(
                        "`ws://` isn't encrypted, so it only goes to loopback and tailnet \
                         addresses, and this Route's `proxy` isn't one: use `wss://`"
                            .to_owned(),
                    );
                }
                Ok(())
            }
        }
    }

    /// Starts to connect. That happens where the connection is read, so this returns at once, and
    /// a connection that can't be opened drops.
    ///
    /// The client stops with [`ClientEvent::Unreachable`](crate::ClientEvent::Unreachable) when it
    /// is the Route or the environment that must change: the URL or the proxy is wrong, `ws://` is
    /// refused at the address in it, or the proxy refuses the user name and password.
    pub fn connect(&self) -> Connection {
        let link = Arc::new(Link::default());
        let reader = Reader {
            unopened: Some(self.clone()),
            incoming: None,
            link: Arc::clone(&link),
        };
        let to_shut_down = Arc::clone(&link);
        let connection = Connection::new(reader, Writer(Arc::clone(&link)), move || {
            to_shut_down.close();
        });
        Connection {
            encode: encoder(),
            decoder: Box::new(Decoder::new()),
            why_final: Box::new(move |_| lock(&link.refusal).take()),
            ..connection
        }
    }

    /// Connects as far as the first frame.
    fn open(&self, link: &Link) -> Result<(Incoming, Outgoing), Failure> {
        let target = Target::parse(&self.url)?;
        let proxy = match self.proxy.as_deref() {
            Some("none") => None,
            Some(url) => Some(
                Proxy::parse(url)
                    .map_err(|why| Failure::Final(format!("this Route's `proxy` {why}")))?,
            ),
            // It would carry what `ws://` sends in the clear to a machine that nobody vouched for.
            None if !target.tls => None,
            None => Proxy::from_env(|name| std::env::var_os(name), &target.host, target.port)
                .map_err(Failure::Final)?,
        };
        let mut tcp = match &proxy {
            None => link.connect(&target.addresses()?)?,
            Some(proxy) => {
                let destinations = if target.tls {
                    // The proxy looks the name up. This machine may not be able to.
                    vec![format!("{}:{}", target.host, target.port)]
                } else {
                    // The proxy could find another address than the ones that were checked.
                    let addresses = target.addresses()?;
                    addresses.iter().map(ToString::to_string).collect()
                };
                let proxy_addresses = addresses(&proxy.host, proxy.port, target.tls)?;
                through(proxy, &proxy_addresses, &destinations, link)?
            }
        };
        let tls = if target.tls {
            let mut tls = tls_session(&target.host)?;
            tls.complete_io(&mut tcp)?;
            Some(Arc::new(Mutex::new(tls)))
        } else {
            None
        };
        let mut incoming = Incoming {
            tcp: BufReader::with_capacity(READ_LEN, tcp.try_clone()?),
            tls: tls.clone(),
        };
        let mut outgoing = Outgoing { tcp, tls };
        let upgrade = Upgrade {
            incoming: &mut incoming,
            outgoing: &mut outgoing,
            head: VecDeque::new(),
        };
        // Such as a reverse proxy's answer that Steady is down, which can change.
        tungstenite::client(target.uri, upgrade).map_err(|_| Failure::Passing)?;
        Ok((incoming, outgoing))
    }
}

/// A tunnel through `proxy` to the first of `destinations` that it reaches.
fn through(
    proxy: &Proxy,
    proxy_addresses: &[SocketAddr],
    destinations: &[String],
    link: &Link,
) -> Result<TcpStream, Failure> {
    for destination in destinations {
        let tcp = link.connect(proxy_addresses)?;
        match proxy.tunnel(&tcp, destination) {
            Ok(()) => return Ok(tcp),
            Err(Failure::Passing) => {}
            Err(failure) => return Err(failure),
        }
    }
    Err(Failure::Passing)
}

/// Why a connection couldn't be opened.
enum Failure {
    /// Another try might work.
    Passing,
    /// No other try would, for this reason.
    Final(String),
}

impl Failure {
    fn into_message(self) -> String {
        match self {
            Self::Final(message) => message,
            Self::Passing => "connection failed".to_owned(),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Self {
        Self::Passing
    }
}

/// Where a Route's URL leads.
struct Target {
    tls: bool,
    /// An IPv6 address is in brackets, as in the URL.
    host: String,
    port: u16,
    /// The URL with the path to ask for.
    uri: Uri,
}

impl Target {
    fn parse(url: &str) -> Result<Self, Failure> {
        let invalid = || Failure::Final(format!("`{url}` isn't a `wss://` or `ws://` URL"));
        let mut parts = url.parse::<Uri>().map_err(|_| invalid())?.into_parts();
        let tls = match parts.scheme.as_ref().map(|scheme| scheme.as_str()) {
            Some("wss") => true,
            Some("ws") => false,
            _ => return Err(invalid()),
        };
        if matches!(&parts.path_and_query, Some(path) if path == "/") {
            parts.path_and_query = Some(PathAndQuery::from_static(DEFAULT_PATH));
        }
        let uri = Uri::from_parts(parts).map_err(|_| invalid())?;
        let default_port = if tls { 443 } else { 80 };
        let (host, port) = host_and_port(&uri, default_port).ok_or_else(invalid)?;
        Ok(Self {
            tls,
            host,
            port,
            uri,
        })
    }

    fn addresses(&self) -> Result<Vec<SocketAddr>, Failure> {
        addresses(&self.host, self.port, self.tls)
    }
}

/// The host and port of a URL, or `None` when one of them makes no sense.
fn host_and_port(uri: &Uri, default_port: u16) -> Option<(String, u16)> {
    let host = uri.host()?;
    let authority = uri.authority()?.as_str();
    let address = authority.rsplit_once('@').map_or(authority, |(_, it)| it);
    let port = match address.strip_prefix(host)?.strip_prefix(':') {
        Some(port) => port.parse().ok()?,
        None => default_port,
    };
    (!host.is_empty()).then(|| (host.to_owned(), port))
}

/// The addresses of `host`: all of them if it may be `anywhere`, and otherwise only those that
/// `ws://` may reach.
fn addresses(host: &str, port: u16, anywhere: bool) -> Result<Vec<SocketAddr>, Failure> {
    let bare_host = without_brackets(host);
    let mut addresses: Vec<_> = (bare_host, port).to_socket_addrs()?.collect();
    if !anywhere {
        addresses.retain(|address| may_go_unencrypted(address.ip()));
    }
    if !addresses.is_empty() {
        return Ok(addresses);
    }
    // A name can lead elsewhere for a while, such as when Tailscale is off.
    if bare_host.parse::<IpAddr>().is_err() {
        return Err(Failure::Passing);
    }
    Err(Failure::Final(format!(
        "`ws://` isn't encrypted, so it only goes to loopback and tailnet addresses, and {host} \
         isn't one: use `wss://`"
    )))
}

/// The host of a URL as the address or name that it is.
fn without_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

/// Whether `address` is loopback or in a tailnet, whose traffic Tailscale encrypts.
fn may_go_unencrypted(address: IpAddr) -> bool {
    let address = address.to_canonical();
    address.is_loopback()
        || in_network(address, Ipv4Addr::new(100, 64, 0, 0).into(), 10)
        || in_network(
            address,
            Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0).into(),
            48,
        )
}

/// Whether the first `prefix_len` bits of `address` are those of `network`.
fn in_network(address: IpAddr, network: IpAddr, prefix_len: u32) -> bool {
    // A shift by all the bits, for a prefix of none, leaves no difference.
    match (address, network) {
        (IpAddr::V4(address), IpAddr::V4(network)) => {
            let differs = address.to_bits() ^ network.to_bits();
            prefix_len <= 32 && differs.checked_shr(32 - prefix_len).unwrap_or(0) == 0
        }
        (IpAddr::V6(address), IpAddr::V6(network)) => {
            let differs = address.to_bits() ^ network.to_bits();
            prefix_len <= 128 && differs.checked_shr(128 - prefix_len).unwrap_or(0) == 0
        }
        _ => false,
    }
}

/// A TLS session with the server called `host`, which trusts what the system does. It reads that
/// anew each time, so a certificate the user adds counts from the next try.
fn tls_session(host: &str) -> io::Result<ClientConnection> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(without_brackets(host).to_owned()).map_err(io::Error::other)?;
    ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)
}

/// What the two halves of a connection share.
#[derive(Default)]
struct Link {
    socket: Mutex<Socket>,
    /// The write half, once the connection is open.
    outgoing: Mutex<Option<Outgoing>>,
    /// Why no other try would work.
    refusal: Mutex<Option<String>>,
}

/// What closing a connection has to end.
#[derive(Default)]
enum Socket {
    #[default]
    NotConnected,
    Connected(TcpStream),
    Closed,
}

impl Link {
    /// Connects to the first of `addresses` that accepts.
    fn connect(&self, addresses: &[SocketAddr]) -> io::Result<TcpStream> {
        let mut result = Err(ErrorKind::NotConnected.into());
        for address in addresses {
            if matches!(*lock(&self.socket), Socket::Closed) {
                break;
            }
            result = TcpStream::connect_timeout(address, CONNECT_TIMEOUT);
            if result.is_ok() {
                break;
            }
        }
        let tcp = result?;
        // Keys go out one by one, and each should arrive at once.
        tcp.set_nodelay(true)?;
        let mut socket = lock(&self.socket);
        if matches!(*socket, Socket::Closed) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        *socket = Socket::Connected(tcp.try_clone()?);
        Ok(tcp)
    }

    /// Ends a blocked read and a blocked write, and any step of connecting but a wait for an
    /// address, after which it goes no further.
    fn close(&self) {
        let socket = std::mem::replace(&mut *lock(&self.socket), Socket::Closed);
        if let Socket::Connected(tcp) = socket {
            // It fails only when the socket is already shut down or gone.
            let _ = tcp.shutdown(Shutdown::Both);
        }
    }
}

/// The read half of a connection. The first read opens it, so that the client can be dropped
/// while a server is slow to answer.
struct Reader {
    unopened: Option<WebSocketRoute>,
    incoming: Option<Incoming>,
    link: Arc<Link>,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(route) = self.unopened.take() {
            match route.open(&self.link) {
                Ok((incoming, outgoing)) => {
                    self.incoming = Some(incoming);
                    *lock(&self.link.outgoing) = Some(outgoing);
                }
                Err(Failure::Passing) => {}
                Err(Failure::Final(reason)) => *lock(&self.link.refusal) = Some(reason),
            }
        }
        match &mut self.incoming {
            Some(incoming) => incoming.read(buf),
            None => Err(ErrorKind::NotConnected.into()),
        }
    }
}

/// The write half of a connection. Steady speaks first, so nothing is written before it is open.
struct Writer(Arc<Link>);

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut *lock(&self.0.outgoing) {
            Some(outgoing) => outgoing.write(buf),
            None => Err(ErrorKind::NotConnected.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What the server sends, decrypted.
struct Incoming {
    tcp: BufReader<TcpStream>,
    tls: Option<Arc<Mutex<ClientConnection>>>,
}

impl Read for Incoming {
    /// It never writes, which could block on a server that waits for this side to read. The one
    /// thing TLS may want to send in answer, a key update, goes out with the next write.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(tls) = &self.tls else {
            return self.tcp.read(buf);
        };
        loop {
            match lock(tls).reader().read(buf) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                result => return result,
            }
            // This is where it waits, without the lock that a write needs.
            self.tcp.fill_buf()?;
            let mut tls = lock(tls);
            tls.read_tls(&mut self.tcp)?;
            tls.process_new_packets().map_err(io::Error::other)?;
        }
    }
}

/// What the client sends, which this encrypts.
struct Outgoing {
    tcp: TcpStream,
    tls: Option<Arc<Mutex<ClientConnection>>>,
}

impl Write for Outgoing {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(tls) = &self.tls else {
            return self.tcp.write(buf);
        };
        let mut encrypted = Vec::new();
        let written = {
            let mut tls = lock(tls);
            let written = tls.writer().write(buf)?;
            while tls.wants_write() {
                tls.write_tls(&mut encrypted)?;
            }
            written
        };
        // Without the lock, so that a server that reads slowly doesn't stop this side reading.
        self.tcp.write_all(&encrypted)?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The stream of the opening handshake. It reads the response and nothing after it, because Steady
/// speaks first, and its frames are for the [`Decoder`].
struct Upgrade<'a> {
    incoming: &'a mut Incoming,
    outgoing: &'a mut Outgoing,
    head: VecDeque<u8>,
}

impl Read for Upgrade<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.head.is_empty() {
            self.head = read_head(&mut self.incoming)?.into();
        }
        self.head.read(buf)
    }
}

impl Write for Upgrade<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.outgoing.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.outgoing.flush()
    }
}

/// Reads the head of an HTTP response, up to and with its empty line, and nothing after it.
fn read_head(mut stream: impl Read) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() == MAX_HEAD_LEN {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    Ok(head)
}

/// Bytes on their way to and from the WebSocket protocol, which never sees the socket itself.
#[derive(Default)]
struct Buffers {
    incoming: VecDeque<u8>,
    outgoing: Vec<u8>,
}

impl Read for Buffers {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.incoming.is_empty() {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.incoming.read(buf)
    }
}

impl Write for Buffers {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.outgoing.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The client's side of the WebSocket protocol, after the opening handshake.
fn protocol() -> WebSocket<Buffers> {
    let config = WebSocketConfig::default()
        .write_buffer_size(0)
        .max_message_size(Some(MAX_FRAME_LEN))
        .max_frame_size(Some(MAX_FRAME_LEN));
    WebSocket::from_raw_socket(Buffers::default(), Role::Client, Some(config))
}

/// Puts each frame into a WebSocket message.
fn encoder() -> Encode {
    let mut protocol = protocol();
    Box::new(move |frame| {
        let message = match websocket::encode(frame)? {
            websocket::Message::Text(json) => Message::text(json),
            websocket::Message::Binary(bytes) => Message::binary(bytes),
        };
        protocol
            .write(message)
            .expect("a buffer in memory takes every message");
        Ok(std::mem::take(&mut protocol.get_mut().outgoing))
    })
}

/// Gets the frames out of WebSocket messages, and answers pings.
struct Decoder(WebSocket<Buffers>);

impl Decoder {
    fn new() -> Self {
        Self(protocol())
    }
}

impl Decode for Decoder {
    fn push(&mut self, bytes: &[u8]) {
        self.0.get_mut().incoming.extend(bytes);
    }

    fn next_frame(&mut self) -> Result<Option<Frame>, End> {
        loop {
            let message = match self.0.read() {
                Ok(Message::Text(json)) => websocket::Message::Text(json.to_string()),
                Ok(Message::Binary(bytes)) => websocket::Message::Binary(bytes.into()),
                // The next read answers a ping.
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                Ok(Message::Close(_)) => {
                    // The answer to it, which can't fail to go into a buffer.
                    let _ = self.0.flush();
                    return Err(End::Closed);
                }
                Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                    return Ok(None);
                }
                Err(tungstenite::Error::Capacity(CapacityError::MessageTooLong {
                    size, ..
                })) => return Err(End::Broken(ProtocolError::FrameTooLarge { len: size })),
                Err(tungstenite::Error::Utf8(detail)) => {
                    return Err(End::Broken(ProtocolError::InvalidControlFrame { detail }));
                }
                Err(_) => return Err(End::Closed),
            };
            return websocket::decode(message).map(Some).map_err(End::Broken);
        }
    }

    fn take_reply(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0.get_mut().outgoing)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    use super::proxy::Proxy;
    use super::{Failure, Link, addresses, may_go_unencrypted, read_head, through};

    /// Such as `localhost`, when Steady listens on `127.0.0.1` alone.
    #[test]
    fn a_proxy_is_asked_for_each_address_until_one_works() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let asked = thread::spawn(move || {
            ["502 Bad Gateway", "200 OK"].map(|answer| {
                let (mut client, _) = listener.accept().unwrap();
                let request = read_head(&client).unwrap();
                write!(client, "HTTP/1.1 {answer}\r\n\r\n").unwrap();
                let request = String::from_utf8(request).unwrap();
                request.lines().next().unwrap().to_owned()
            })
        });
        let proxy = Proxy::parse(&address.to_string()).ok().unwrap();
        let destinations = ["[::1]:80", "127.0.0.1:80", "127.0.0.2:80"].map(str::to_owned);
        let tunnel = through(&proxy, &[address], &destinations, &Link::default());
        assert!(tunnel.is_ok());
        assert_eq!(
            asked.join().unwrap(),
            ["CONNECT [::1]:80 HTTP/1.1", "CONNECT 127.0.0.1:80 HTTP/1.1"]
        );
    }

    #[test]
    fn only_loopback_and_tailnet_addresses_may_go_unencrypted() {
        for (address, may) in [
            ("127.0.0.1", true),
            ("127.255.255.254", true),
            ("::1", true),
            ("::ffff:127.0.0.1", true),
            ("100.63.255.255", false),
            ("100.64.0.0", true),
            ("100.127.255.255", true),
            ("::ffff:100.100.1.2", true),
            ("100.128.0.0", false),
            ("fd7a:115c:a1df:ffff::1", false),
            ("fd7a:115c:a1e0::1", true),
            ("fd7a:115c:a1e0:ffff:ffff:ffff:ffff:ffff", true),
            ("fd7a:115c:a1e1::", false),
            ("0.0.0.0", false),
            ("10.0.0.1", false),
            ("192.168.1.1", false),
            ("203.0.113.7", false),
            ("::ffff:203.0.113.7", false),
            ("2001:db8::1", false),
        ] {
            assert_eq!(
                may_go_unencrypted(address.parse().unwrap()),
                may,
                "{address}"
            );
        }
    }
    /// Such as a name in a tailnet that the local network knows too, while Tailscale is off.
    #[test]
    fn a_name_that_leads_elsewhere_is_not_reached_but_can_be_tried_again() {
        // Every resolver knows this spelling of 203.0.113.7 by itself, without asking DNS.
        let name = "0xcb.0.113.7";
        let all = addresses(name, 80, true).ok().unwrap();
        assert_eq!(all, ["203.0.113.7:80".parse().unwrap()]);
        assert!(matches!(addresses(name, 80, false), Err(Failure::Passing)));
    }
}
