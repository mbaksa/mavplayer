//! An opt-in HTTP remote for a single player window on the local network.

use futures::{channel::mpsc, future};
use http_body_util::Full;
use hyper::body::{Body, Bytes, Incoming};
use hyper::header;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use if_addrs::{IfAddr, IfOperStatus, Ifv4Addr};
use serde::Serialize;
use socket2::{Domain, Protocol, Socket, Type};
use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::sync::{Semaphore, oneshot};
use url::Url;

mod thumbnail;
pub use thumbnail::encode_thumbnail;

pub const PAGE_SIZE: usize = 100;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

pub enum Command {
    State(usize),
    Pair,
    Fullscreen,
    Thumbnail(u64),
    Toggle,
    Previous,
    Next,
    Skip(i8),
    Seek(u64, f64),
    Play(u64),
    Volume(i8),
}

pub struct Message {
    pub command: Command,
    pub reply: oneshot::Sender<Reply>,
}

pub enum Reply {
    State(State),
    Thumbnail(Bytes),
    Applied,
    Unavailable,
}

#[derive(Serialize)]
pub struct State {
    pub current: Option<String>,
    pub title: Option<String>,
    pub thumbnail: Option<String>,
    pub fullscreen: bool,
    pub playing: bool,
    pub seekable: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: u32,
    pub page: usize,
    pub pages: usize,
    pub offset: usize,
    pub total: usize,
    pub items: Vec<Item>,
}

#[derive(Serialize)]
pub struct Item {
    pub id: String,
    pub title: String,
}

pub struct Remote {
    pub addresses: Vec<String>,
    pub loopback_only: bool,
    pub has_custom_url: bool,
    token: Arc<str>,
    worker: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
}

impl Remote {
    pub fn start(port: u16, url: Option<Url>, key: &str) -> io::Result<(Self, mpsc::Receiver<Message>)> {
        let token: Arc<str> = pairing_key(key)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
            .map_or_else(|| Arc::from(generate_pairing_key()), Arc::from);
        let interfaces = interfaces();
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        // A fixed port should be reusable while closed connections are in TIME_WAIT.
        #[cfg(unix)]
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
        socket.listen(64)?;
        let listener = TcpListener::from(socket);
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let mut addresses: Vec<_> = interfaces.iter().map(|addr| format!("http://{}:{port}", addr.ip)).collect();
        let loopback_only = addresses.is_empty();
        if loopback_only {
            addresses.push(format!("http://127.0.0.1:{port}"));
        }
        let has_custom_url = url.is_some();
        let proxy = url.map(|url| {
            addresses.insert(0, url.to_string());
            Arc::new(url)
        });
        let (stop, stopped) = oneshot::channel();
        let (tx, rx) = mpsc::channel(16);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let listener = {
            let _guard = runtime.enter();
            tokio::net::TcpListener::from_std(listener)?
        };
        let server_token = token.clone();
        let worker = std::thread::Builder::new().name("web-remote".into()).spawn(move || {
            runtime.block_on(future::select(stopped, Box::pin(serve(&listener, interfaces, proxy, server_token, &tx))));
            drop(listener);
            drop(runtime);
        })?;
        Ok((Self { addresses, loopback_only, has_custom_url, token, worker: Some((stop, worker)) }, rx))
    }

    pub fn link(&self, address: usize) -> String {
        format!("{}#{}", self.addresses[address], self.token)
    }
}

pub fn generate_pairing_key() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn pairing_key(input: &str) -> Result<Option<&str>, &'static str> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    if (4..=128).contains(&input.len())
        && input.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(Some(input))
    } else {
        Err("Use 4–128 characters: letters, digits, hyphens or underscores.")
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        if let Some((stop, worker)) = self.worker.take() {
            let _ = stop.send(());
            // Release the listening socket before returning, so Start can bind the same port again.
            let _ = worker.join();
        }
    }
}

pub fn pairing_url(input: &str) -> Result<Option<Url>, &'static str> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    let invalid = "Enter a full URL, such as https://remote.example.com/.";
    if !input.contains("://") {
        return Err(invalid);
    }
    let mut url = Url::parse(input).map_err(|_| invalid)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Use an HTTP or HTTPS URL without credentials, a query, or a fragment.");
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    if url.as_str().len() > 512 {
        return Err("The URL is too long for the pairing QR code.");
    }
    Ok(Some(url))
}

fn interfaces() -> Vec<Ifv4Addr> {
    let preferred = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|socket| {
            socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
            socket.local_addr()
        })
        .ok()
        .map(|addr| addr.ip());
    let mut addresses: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| {
            !interface.is_loopback()
                && !interface.is_p2p
                && matches!(interface.oper_status, IfOperStatus::Up | IfOperStatus::Unknown)
        })
        .filter_map(|interface| match interface.addr {
            IfAddr::V4(addr) if !addr.ip.is_unspecified() => Some(addr),
            _ => None,
        })
        .collect();
    addresses.sort_by_key(|addr| (Some(addr.ip.into()) != preferred, addr.ip, addr.netmask));
    addresses.dedup_by_key(|addr| addr.ip);
    addresses
}

fn on_local_network(peer: SocketAddr, local: SocketAddr, interfaces: &[Ifv4Addr]) -> bool {
    let (SocketAddr::V4(peer), SocketAddr::V4(local)) = (peer, local) else { return false };
    if local.ip().is_loopback() {
        return peer.ip().is_loopback();
    }
    interfaces.iter().any(|addr| {
        let mask = u32::from(addr.netmask);
        *local.ip() == addr.ip && mask != 0 && u32::from(*peer.ip()) & mask == u32::from(addr.ip) & mask
    })
}

async fn serve(
    listener: &tokio::net::TcpListener,
    interfaces: Vec<Ifv4Addr>,
    proxy: Option<Arc<Url>>,
    token: Arc<str>,
    tx: &mpsc::Sender<Message>,
) {
    let connections = Arc::new(Semaphore::new(16));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(connection) => connection,
            Err(err) => {
                log::debug!("web remote accept: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(local) = stream.local_addr() else { continue };
        if !on_local_network(peer, local, &interfaces) {
            continue;
        }
        let Ok(permit) = connections.clone().try_acquire_owned() else { continue };
        let proxy = proxy.clone();
        let token = token.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let service = service_fn(|request| handle(request, local, proxy.as_deref(), &token, tx.clone()));
            let connection = http1::Builder::new()
                .keep_alive(false)
                .header_read_timeout(None)
                .max_buf_size(8192)
                .serve_connection(TokioIo::new(stream), service);
            let _ = tokio::time::timeout(REQUEST_TIMEOUT + Duration::from_secs(2), connection).await;
        });
    }
}

fn valid_host(value: &header::HeaderValue, local: SocketAddr, proxy: Option<&Url>) -> bool {
    let Ok(value) = value.to_str() else { return false };
    if value == local.to_string() {
        return true;
    }
    if local.ip().is_loopback() && value.eq_ignore_ascii_case(&format!("localhost:{}", local.port())) {
        return true;
    }
    let Some(proxy) = proxy else { return false };
    let Ok(authority) = value.parse::<hyper::http::uri::Authority>() else { return false };
    proxy.host_str().is_some_and(|host| authority.host().eq_ignore_ascii_case(host))
        && authority.port_u16().or(proxy.port_or_known_default()) == proxy.port_or_known_default()
}

async fn handle(
    request: Request<Incoming>,
    local: SocketAddr,
    proxy: Option<&Url>,
    token: &str,
    mut tx: mpsc::Sender<Message>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let empty = |status| response(status, "text/plain", Bytes::new());
    if request.uri().authority().is_some()
        || request.headers().get(header::HOST).is_none_or(|value| !valid_host(value, local, proxy))
        || request.body().size_hint().exact() != Some(0)
    {
        return Ok(empty(StatusCode::BAD_REQUEST));
    }
    let path = request.uri().path();
    let path = proxy
        .and_then(|url| path.strip_prefix(url.path().trim_end_matches('/')))
        .filter(|path| path.starts_with('/'))
        .unwrap_or(path);
    if request.method() == Method::GET {
        let asset = match path {
            "/" => Some(("text/html; charset=utf-8", include_bytes!("web_remote/index.html").as_slice())),
            "/remote.css" => Some(("text/css; charset=utf-8", include_bytes!("web_remote/remote.css").as_slice())),
            "/remote.js" => Some(("text/javascript; charset=utf-8", include_bytes!("web_remote/remote.js").as_slice())),
            "/navp.png" => Some(("image/png", crate::app_icon::png_at_least(64))),
            _ => None,
        };
        if let Some((kind, body)) = asset {
            return Ok(response(StatusCode::OK, kind, Bytes::from_static(body)));
        }
    }
    let Some(command) = command(request.method(), path) else {
        return Ok(empty(StatusCode::NOT_FOUND));
    };
    let authorized = request.headers().get(header::AUTHORIZATION).is_some_and(|value| {
        value.as_bytes().strip_prefix(b"Bearer ").is_some_and(|key| bool::from(key.ct_eq(token.as_bytes())))
    });
    if !authorized {
        return Ok(empty(StatusCode::UNAUTHORIZED));
    }
    let (reply, received) = oneshot::channel();
    if tx.try_send(Message { command, reply }).is_err() {
        return Ok(empty(StatusCode::SERVICE_UNAVAILABLE));
    }
    Ok(match tokio::time::timeout(REQUEST_TIMEOUT, received).await {
        Ok(Ok(Reply::State(state))) => match serde_json::to_vec(&state) {
            Ok(json) => response(StatusCode::OK, "application/json", Bytes::from(json)),
            Err(_) => empty(StatusCode::INTERNAL_SERVER_ERROR),
        },
        Ok(Ok(Reply::Thumbnail(jpeg))) => response(StatusCode::OK, "image/jpeg", jpeg),
        Ok(Ok(Reply::Applied)) => empty(StatusCode::NO_CONTENT),
        Ok(Ok(Reply::Unavailable)) => empty(StatusCode::CONFLICT),
        _ => empty(StatusCode::SERVICE_UNAVAILABLE),
    })
}

fn command(method: &Method, path: &str) -> Option<Command> {
    if *method == Method::GET {
        return match path.strip_prefix("/api/")?.split_once('/')? {
            ("state", page) => Some(Command::State(page.parse().ok()?)),
            ("thumbnail", session) => Some(Command::Thumbnail(session.parse().ok()?)),
            _ => None,
        };
    }
    if *method != Method::POST {
        return None;
    }
    let action = path.strip_prefix("/api/")?;
    Some(match action {
        "toggle" => Command::Toggle,
        "pair" => Command::Pair,
        "fullscreen" => Command::Fullscreen,
        "previous" => Command::Previous,
        "next" => Command::Next,
        "back" => Command::Skip(-10),
        "forward" => Command::Skip(10),
        "volume-down" => Command::Volume(-1),
        "volume-up" => Command::Volume(1),
        _ => match action.split_once('/')? {
            ("play", id) => Command::Play(id.parse().ok()?),
            ("seek", target) => {
                let (id, fraction) = target.split_once('/')?;
                let fraction = fraction.parse::<f64>().ok()?;
                if !(0.0..=1.0).contains(&fraction) {
                    return None;
                }
                Command::Seek(id.parse().ok()?, fraction)
            }
            _ => return None,
        },
    })
}

fn response(status: StatusCode, kind: &str, body: Bytes) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, kind)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        )
        .body(Full::new(body))
        .expect("static HTTP response headers")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_key_allows_url_safe_secrets_and_empty_for_random_sessions() {
        assert_eq!(pairing_key("   "), Ok(None));
        assert_eq!(pairing_key("  Test-key_0123456789  "), Ok(Some("Test-key_0123456789")));
        assert_eq!(pairing_key("0427"), Ok(Some("0427")));
        assert!(pairing_key("427").is_err());
        assert!(pairing_key("not_a_valid_url#key").is_err());
        assert!(pairing_key(&"a".repeat(129)).is_err());
        let generated = generate_pairing_key();
        assert_eq!(pairing_key(&generated), Ok(Some(generated.as_str())));
    }

    #[test]
    fn pairing_url_accepts_local_mode_and_normalizes_the_proxy_directory() {
        assert_eq!(pairing_url("  "), Ok(None));
        let url = pairing_url(" https://Remote.Example:8443/player ").unwrap().unwrap();
        assert_eq!(url.as_str(), "https://remote.example:8443/player/");
        for invalid in ["remote.example", "https:remote.example", "ftp://remote.example", "https://remote.example/#key"]
        {
            assert!(pairing_url(invalid).is_err(), "{invalid}");
        }
    }
}
