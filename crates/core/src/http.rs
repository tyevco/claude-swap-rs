//! The HTTP client behind every request cswap sends: the OAuth token refresh,
//! the profile lookup, the usage endpoint and the header probe.
//!
//! Synchronous, over `ureq` with rustls. Certificates are verified against the
//! operating system's trust store (`rustls-platform-verifier`), as the Python
//! version does by injecting `truststore`: a corporate CA installed in the
//! Keychain or the Windows store is trusted without any setting. When
//! `SSL_CERT_FILE` names a readable PEM bundle, the certificates in it are the
//! trust store instead (on Linux the platform verifier already reads it). That
//! file replaces the OS store rather than adding to it, which is how OpenSSL
//! reads the variable.
//!
//! Proxies come from the [`Env`]'s `https_proxy`/`http_proxy`/`all_proxy`
//! (either case) and `no_proxy`, as `urllib` reads them. A loopback-only
//! [`Env`] (every test `Env`) refuses any host that is not loopback before a
//! byte is sent, and never uses a proxy.
//!
//! A reply of any status is a [`Response`]: callers decide what a status
//! means. Failures before a reply are a [`TransportError`] that says how far
//! the request got, because a refresh whose request may have reached the server
//! may have spent its grant.
//!
//! `ureq` and `rustls` log the exchange under their own targets at debug and
//! trace, response bytes included. A logger that writes to a file users paste
//! into issues must keep only cswap's own targets at those levels.

use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use ureq::tls::{Certificate, RootCerts, TlsConfig};
use ureq::{Agent, Proxy, Timeout};

use crate::{Env, NetworkPolicy};

/// Responses are read whole; nothing cswap asks for comes near this, except a
/// release download, which raises it with [`Request::max_body`].
const MAX_BODY_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout: Duration,
    /// The most body bytes read; a longer body is cut off at this length.
    pub max_body: u64,
}

impl Request {
    pub fn get(url: impl Into<String>, timeout: Duration) -> Self {
        Request {
            method: Method::Get,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            timeout,
            max_body: MAX_BODY_BYTES,
        }
    }

    pub fn post(url: impl Into<String>, body: Vec<u8>, timeout: Duration) -> Self {
        Request {
            method: Method::Post,
            url: url.into(),
            headers: Vec::new(),
            body: Some(body),
            timeout,
            max_body: MAX_BODY_BYTES,
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    /// Read up to `bytes` of the body instead of the default limit.
    pub fn max_body(mut self, bytes: u64) -> Self {
        self.max_body = bytes;
        self
    }
}

/// Response headers in arrival order; lookups ignore case and return the first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers(pub Vec<(String, String)>);

impl Headers {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    pub fn from_pairs<K: Into<String>, V: Into<String>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Headers(
            pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Headers,
    /// The body, or how reading it failed (a connection dropped mid-body).
    pub body: Result<Vec<u8>, TransportError>,
}

/// How far a failed request got before it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Nothing was written: the name did not resolve, the connection was
    /// refused, the certificate was rejected, or the policy refused the host.
    NotSent,
    /// Connecting or writing the request; whether it reached the server is unknown.
    Sending,
    /// The request was written and no usable reply came back.
    AwaitingReply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Timeout,
    /// A certificate the client refused: untrusted chain, wrong name, expired.
    TlsCert,
    Network,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub stage: Stage,
    pub cause: Cause,
    /// A short name for logs (an error class, never a message that could
    /// carry reply bytes).
    pub name: String,
}

impl TransportError {
    fn new(stage: Stage, cause: Cause, name: impl Into<String>) -> Self {
        TransportError {
            stage,
            cause,
            name: name.into(),
        }
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({:?}, {:?})", self.name, self.cause, self.stage)
    }
}

/// Redirects followed by hand in a loopback-only `Env`, as ureq's default.
const MAX_REDIRECTS: u32 = 10;

/// Send one request. Any status is a [`Response`]; a failure before a status
/// line arrives is a [`TransportError`].
///
/// A loopback-only `Env` follows redirects itself, checking every hop, so a
/// redirect can never carry a test's request off the machine.
pub fn send(env: &Env, req: &Request) -> Result<Response, TransportError> {
    #[cfg(feature = "test-api-origin")]
    let redirected = test_api_origin::redirect(env, req)?;
    #[cfg(feature = "test-api-origin")]
    let req = redirected.as_ref().unwrap_or(req);
    if env.network != NetworkPolicy::LoopbackOnly {
        return send_once(env, req);
    }
    let mut req = req.clone();
    for _ in 0..MAX_REDIRECTS {
        let resp = send_once(env, &req)?;
        let location = match resp.status {
            301 | 302 | 303 | 307 | 308 => resp.headers.get("location").map(str::to_owned),
            _ => None,
        };
        let Some(location) = location else {
            return Ok(resp);
        };
        req.url = resolve_location(&req.url, &location);
        if matches!(resp.status, 301..=303) {
            req.method = Method::Get;
            req.body = None;
        }
    }
    Err(TransportError::new(
        Stage::AwaitingReply,
        Cause::Network,
        "TooManyRedirects",
    ))
}

/// A `Location` against the URL it answered: absolute as is, an absolute path
/// on the same origin.
fn resolve_location(base: &str, location: &str) -> String {
    if location.contains("://") {
        return location.to_owned();
    }
    let origin_end = base
        .find("://")
        .and_then(|i| base[i + 3..].find('/').map(|j| i + 3 + j))
        .unwrap_or(base.len());
    format!(
        "{}/{}",
        &base[..origin_end],
        location.trim_start_matches('/')
    )
}

fn send_once(env: &Env, req: &Request) -> Result<Response, TransportError> {
    let uri: ureq::http::Uri = req
        .url
        .parse()
        .map_err(|_| TransportError::new(Stage::NotSent, Cause::Network, "InvalidUrl"))?;
    let host = uri.host().unwrap_or_default().to_owned();
    if env.network == NetworkPolicy::LoopbackOnly && !is_loopback(&host) {
        return Err(TransportError::new(
            Stage::NotSent,
            Cause::Network,
            "NonLoopbackRefused",
        ));
    }
    let https = uri.scheme_str() == Some("https");
    let agent = agent(env, &host, https, req.timeout);
    let result = match (req.method, &req.body) {
        (Method::Get, _) => {
            let mut r = agent.get(&req.url);
            for (k, v) in &req.headers {
                r = r.header(k.as_str(), v.as_str());
            }
            r.call()
        }
        (Method::Post, body) => {
            let mut r = agent.post(&req.url);
            for (k, v) in &req.headers {
                r = r.header(k.as_str(), v.as_str());
            }
            r.send(body.as_deref().unwrap_or_default())
        }
    };
    let mut resp = result.map_err(|e| classify(&e))?;
    let status = resp.status().as_u16();
    let headers = Headers(
        resp.headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect(),
    );
    let mut buf = Vec::new();
    let body = match resp
        .body_mut()
        .as_reader()
        .take(req.max_body)
        .read_to_end(&mut buf)
    {
        Ok(_) => Ok(buf),
        Err(e) => Err(classify_io(&e, Stage::AwaitingReply)),
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}

fn agent(env: &Env, host: &str, https: bool, timeout: Duration) -> Agent {
    let t = Some(timeout);
    let mut tls = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier);
    if let Some(certs) = ssl_cert_file(env) {
        tls = tls.root_certs(RootCerts::Specific(Arc::new(certs)));
    }
    let redirects = if env.network == NetworkPolicy::LoopbackOnly {
        0
    } else {
        MAX_REDIRECTS
    };
    Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(redirects)
        .tls_config(tls.build())
        .proxy(proxy_for(env, host, https))
        .timeout_resolve(t)
        .timeout_connect(t)
        .timeout_send_request(t)
        .timeout_send_body(t)
        .timeout_recv_response(t)
        .timeout_recv_body(t)
        .build()
        .into()
}

/// The certificates in `SSL_CERT_FILE`, when it names a readable bundle with at
/// least one.
fn ssl_cert_file(env: &Env) -> Option<Vec<Certificate<'static>>> {
    let path = env.var_nonempty("SSL_CERT_FILE")?;
    let pem = std::fs::read(path).ok()?;
    let certs: Vec<_> = ureq::tls::parse_pem(&pem)
        .filter_map(|item| match item {
            Ok(ureq::tls::PemItem::Certificate(c)) => Some(c),
            _ => None,
        })
        .collect();
    (!certs.is_empty()).then_some(certs)
}

fn proxy_for(env: &Env, host: &str, https: bool) -> Option<Proxy> {
    if env.network == NetworkPolicy::LoopbackOnly {
        return None;
    }
    let var = |name: &str| {
        env.var_nonempty(name)
            .or_else(|| env.var_nonempty(&name.to_ascii_uppercase()))
            .map(|v| v.to_string_lossy().into_owned())
    };
    let url = var(if https { "https_proxy" } else { "http_proxy" }).or_else(|| var("all_proxy"))?;
    if let Some(no_proxy) = var("no_proxy")
        && bypasses_proxy(&no_proxy, host)
    {
        return None;
    }
    let url = if url.contains("://") {
        url
    } else {
        format!("http://{url}")
    };
    Proxy::new(&url).ok()
}

/// `no_proxy` matching as `urllib.request.proxy_bypass_environment` does it:
/// `*` matches everything, and an entry matches the host itself or any name
/// under it (a leading dot is ignored).
fn bypasses_proxy(no_proxy: &str, host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    no_proxy
        .split(',')
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .any(|e| e == "*" || host == e || host.ends_with(&format!(".{e}")))
}

/// The `test-api-origin` feature, for the differential tests in
/// `tests/differential/`: when `CSWAP_TEST_API_ORIGIN` names a loopback
/// `http://host:port`, requests to Anthropic's origins go there instead. Off
/// in every release build; with the feature on, a non-loopback value refuses
/// the request rather than sending it anywhere real.
#[cfg(feature = "test-api-origin")]
mod test_api_origin {
    use super::{Cause, Env, Request, Stage, TransportError, is_loopback};

    const ORIGINS: &[&str] = &["https://api.anthropic.com", "https://platform.claude.com"];

    pub(super) fn redirect(env: &Env, req: &Request) -> Result<Option<Request>, TransportError> {
        let Some(origin) = env.var_nonempty("CSWAP_TEST_API_ORIGIN") else {
            return Ok(None);
        };
        let origin = origin.to_string_lossy().trim_end_matches('/').to_owned();
        let host = origin
            .strip_prefix("http://")
            .and_then(|rest| rest.rsplit_once(':'))
            .map(|(host, _port)| host.to_owned());
        if !host.is_some_and(|h| is_loopback(&h)) {
            return Err(TransportError::new(
                Stage::NotSent,
                Cause::Network,
                "NonLoopbackRefused",
            ));
        }
        Ok(ORIGINS.iter().find_map(|o| {
            req.url.strip_prefix(o).map(|path| Request {
                url: format!("{origin}{path}"),
                ..req.clone()
            })
        }))
    }
}

/// Whether `host` is a loopback address, or a name resolving only to loopback.
pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    if !host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    match (host, 0).to_socket_addrs() {
        Ok(addrs) => {
            let addrs: Vec<_> = addrs.collect();
            !addrs.is_empty() && addrs.iter().all(|a| a.ip().is_loopback())
        }
        Err(_) => false,
    }
}

/// Map a `ureq` failure to how far the request got and what went wrong.
fn classify(e: &ureq::Error) -> TransportError {
    use Stage::*;
    match e {
        ureq::Error::Timeout(t) => {
            let stage = match t {
                Timeout::Resolve => NotSent,
                Timeout::Connect | Timeout::SendRequest | Timeout::SendBody | Timeout::PerWrite => {
                    Sending
                }
                _ => AwaitingReply,
            };
            TransportError::new(stage, Cause::Timeout, "TimeoutError")
        }
        ureq::Error::HostNotFound => TransportError::new(NotSent, Cause::Network, "HostNotFound"),
        // An I/O failure does not say which phase it hit; once connected, assume
        // the request may have gone out (the conservative reading for a refresh).
        ureq::Error::Io(io) => classify_io(io, AwaitingReply),
        ureq::Error::Rustls(r) => {
            if is_cert_rejection(&r.to_string()) {
                TransportError::new(NotSent, Cause::TlsCert, "SSLCertVerificationError")
            } else {
                TransportError::new(Sending, Cause::Network, "SSLError")
            }
        }
        ureq::Error::Tls(_) => TransportError::new(Sending, Cause::Network, "SSLError"),
        ureq::Error::Protocol(_) => {
            TransportError::new(AwaitingReply, Cause::Network, "ProtocolError")
        }
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => {
            TransportError::new(NotSent, Cause::Network, "InvalidRequest")
        }
        ureq::Error::ConnectionFailed => {
            TransportError::new(NotSent, Cause::Network, "ConnectionFailed")
        }
        _ => TransportError::new(Sending, Cause::Network, "HTTPError"),
    }
}

/// rustls reports a refused certificate as "invalid peer certificate: ...".
/// Matched on the message because the type is not part of `ureq`'s API.
fn is_cert_rejection(message: &str) -> bool {
    message.contains("invalid peer certificate")
}

/// An I/O failure, `default` being the stage it happened in when its kind
/// does not say (a refused connection is always before sending).
fn classify_io(e: &std::io::Error, default: Stage) -> TransportError {
    use std::io::ErrorKind as K;
    if let Some(inner) = e.get_ref()
        && is_cert_rejection(&inner.to_string())
    {
        return TransportError::new(Stage::NotSent, Cause::TlsCert, "SSLCertVerificationError");
    }
    match e.kind() {
        K::TimedOut | K::WouldBlock => TransportError::new(default, Cause::Timeout, "TimeoutError"),
        K::ConnectionRefused => {
            TransportError::new(Stage::NotSent, Cause::Network, "ConnectionRefusedError")
        }
        K::ConnectionReset => TransportError::new(default, Cause::Network, "ConnectionResetError"),
        K::ConnectionAborted => {
            TransportError::new(default, Cause::Network, "ConnectionAbortedError")
        }
        K::UnexpectedEof => TransportError::new(default, Cause::Network, "IncompleteRead"),
        K::BrokenPipe => TransportError::new(default, Cause::Network, "BrokenPipeError"),
        _ => TransportError::new(default, Cause::Network, "OSError"),
    }
}

/// A loopback HTTP/1.1 server for tests: each connection gets one reply from
/// the handler, then is closed. Requests are recorded in arrival order.
#[cfg(test)]
pub(crate) mod fake {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Duration;

    #[derive(Debug, Clone)]
    pub struct Recorded {
        pub method: String,
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Recorded {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        pub fn json(&self) -> serde_json::Value {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    #[derive(Debug, Clone)]
    pub enum Reply {
        Respond {
            status: u16,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        },
        /// Send the status line and headers announcing `announced` body
        /// bytes, write `body`, then close.
        Truncated {
            status: u16,
            announced: usize,
            body: Vec<u8>,
        },
        /// Close the connection without replying.
        Hangup,
        /// Wait this long before replying (to exceed a client timeout).
        Stall(Duration),
    }

    impl Reply {
        pub fn json(status: u16, body: &serde_json::Value) -> Reply {
            Reply::Respond {
                status,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: serde_json::to_vec(body).unwrap(),
            }
        }

        pub fn raw(status: u16, body: &[u8]) -> Reply {
            Reply::Respond {
                status,
                headers: Vec::new(),
                body: body.to_vec(),
            }
        }

        pub fn with_headers<K: Into<String>, V: Into<String>>(
            status: u16,
            headers: impl IntoIterator<Item = (K, V)>,
            body: &[u8],
        ) -> Reply {
            Reply::Respond {
                status,
                headers: headers
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect(),
                body: body.to_vec(),
            }
        }
    }

    type Handler = dyn Fn(&Recorded) -> Reply + Send + Sync;

    pub struct FakeServer {
        pub origin: String,
        port: u16,
        requests: Arc<Mutex<Vec<Recorded>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl FakeServer {
        pub fn start(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let handler: Arc<Handler> = Arc::new(handler);
            let (reqs, stopping) = (requests.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let (reqs, handler) = (reqs.clone(), handler.clone());
                    std::thread::spawn(move || serve(stream, &reqs, &*handler));
                }
            });
            FakeServer {
                origin: format!("http://127.0.0.1:{port}"),
                port,
                requests,
                stop,
                thread: Some(thread),
            }
        }

        pub fn requests(&self) -> Vec<Recorded> {
            self.requests.lock().unwrap().clone()
        }

        pub fn paths(&self) -> Vec<String> {
            self.requests().into_iter().map(|r| r.path).collect()
        }
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn serve(stream: TcpStream, reqs: &Mutex<Vec<Recorded>>, handler: &Handler) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();
        let mut headers = Vec::new();
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.push((k.trim().to_owned(), v.trim().to_owned()));
            }
        }
        let len = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; len];
        let _ = reader.read_exact(&mut body);
        let rec = Recorded {
            method,
            path,
            headers,
            body,
        };
        reqs.lock().unwrap().push(rec.clone());
        let mut stream = stream;
        let mut reply = handler(&rec);
        if let Reply::Stall(d) = reply {
            std::thread::sleep(d);
            reply = Reply::raw(200, b"{}");
        }
        let write =
            |stream: &mut TcpStream, status: u16, hs: &[(String, String)], len, body: &[u8]| {
                let mut out = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {len}\r\nConnection: close\r\n"
                );
                for (k, v) in hs {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                let _ = stream.write_all(out.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            };
        match reply {
            Reply::Respond {
                status,
                headers,
                body,
            } => write(&mut stream, status, &headers, body.len(), &body),
            Reply::Truncated {
                status,
                announced,
                body,
            } => write(&mut stream, status, &[], announced, &body),
            Reply::Hangup | Reply::Stall(_) => {}
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeServer, Reply};
    use super::*;
    use crate::Platform;

    fn env() -> (tempfile::TempDir, Env) {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env::sandbox(tmp.path(), Platform::Linux);
        (tmp, env)
    }

    #[test]
    fn any_status_is_a_response_with_its_headers_and_body() {
        let (_t, env) = env();
        let server = FakeServer::start(|_| {
            Reply::with_headers(429, [("Retry-After", "30"), ("request-id", "r1")], b"slow")
        });
        let resp = send(
            &env,
            &Request::get(format!("{}/x", server.origin), Duration::from_secs(5))
                .header("User-Agent", "claude-swap/1.0"),
        )
        .unwrap();
        assert_eq!(resp.status, 429);
        assert_eq!(resp.headers.get("retry-after"), Some("30"));
        assert_eq!(resp.body.unwrap(), b"slow");
        let [req] = server.requests().try_into().unwrap();
        assert_eq!(req.header("user-agent"), Some("claude-swap/1.0"));
    }

    #[test]
    fn post_sends_its_body() {
        let (_t, env) = env();
        let server = FakeServer::start(|_| Reply::raw(200, b"{}"));
        send(
            &env,
            &Request::post(
                server.origin.clone(),
                b"{\"a\":1}".to_vec(),
                Duration::from_secs(5),
            ),
        )
        .unwrap();
        let [req] = server.requests().try_into().unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.body, b"{\"a\":1}");
    }

    #[cfg(feature = "test-api-origin")]
    #[test]
    fn the_test_api_origin_redirects_anthropic_requests_only_to_loopback() {
        let (_t, env) = env();
        let server = FakeServer::start(|_| Reply::raw(200, b"{}"));
        let redirected = env
            .clone()
            .with_var("CSWAP_TEST_API_ORIGIN", server.origin.clone());
        let usage = "https://api.anthropic.com/api/oauth/usage";
        let resp = send(&redirected, &Request::get(usage, Duration::from_secs(5))).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(server.paths(), ["/api/oauth/usage"]);

        let elsewhere = env.with_var("CSWAP_TEST_API_ORIGIN", "http://example.com:80");
        let err = send(&elsewhere, &Request::get(usage, Duration::from_secs(1))).unwrap_err();
        assert_eq!(err.name, "NonLoopbackRefused");
        assert_eq!(server.paths().len(), 1);
    }

    #[test]
    fn a_loopback_only_env_refuses_other_hosts_before_sending() {
        let (_t, env) = env();
        let err = send(
            &env,
            &Request::get(
                "https://api.anthropic.com/api/oauth/usage",
                Duration::from_secs(1),
            ),
        )
        .unwrap_err();
        assert_eq!(err.stage, Stage::NotSent);
        assert_eq!(err.cause, Cause::Network);
    }

    #[test]
    fn a_refused_connection_was_never_sent() {
        let (_t, env) = env();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = send(
            &env,
            // Windows retries a refused connect for about 2 s before failing it.
            &Request::get(format!("http://127.0.0.1:{port}/"), Duration::from_secs(10)),
        )
        .unwrap_err();
        assert_eq!((err.stage, err.cause), (Stage::NotSent, Cause::Network));
    }

    #[test]
    fn a_stalled_reply_is_a_timeout_after_sending() {
        let (_t, env) = env();
        let server = FakeServer::start(|_| Reply::Stall(Duration::from_millis(1500)));
        let err = send(
            &env,
            &Request::get(server.origin.clone(), Duration::from_millis(200)),
        )
        .unwrap_err();
        assert_eq!(
            (err.stage, err.cause),
            (Stage::AwaitingReply, Cause::Timeout)
        );
    }

    #[test]
    fn a_hangup_is_a_failure_awaiting_the_reply() {
        let (_t, env) = env();
        let server = FakeServer::start(|_| Reply::Hangup);
        let err = send(
            &env,
            &Request::get(server.origin.clone(), Duration::from_secs(2)),
        )
        .unwrap_err();
        assert_eq!(err.cause, Cause::Network);
        assert_ne!(err.stage, Stage::NotSent);
    }

    #[test]
    fn a_body_cut_short_is_kept_as_a_read_failure() {
        let (_t, env) = env();
        let server = FakeServer::start(|_| Reply::Truncated {
            status: 502,
            announced: 100,
            body: b"par".to_vec(),
        });
        let resp = send(
            &env,
            &Request::get(server.origin.clone(), Duration::from_secs(2)),
        )
        .unwrap();
        assert_eq!(resp.status, 502);
        assert_eq!(resp.body.unwrap_err().name, "IncompleteRead");
    }

    #[test]
    fn a_loopback_only_env_follows_a_local_redirect() {
        let (_t, env) = env();
        let server = FakeServer::start(|r| {
            if r.path == "/start" {
                Reply::with_headers(302, [("Location", "/end")], b"")
            } else {
                Reply::with_headers(200, Vec::<(String, String)>::new(), b"done")
            }
        });
        let resp = send(
            &env,
            &Request::get(format!("{}/start", server.origin), Duration::from_secs(2)),
        )
        .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.unwrap(), b"done");
        assert_eq!(server.paths(), ["/start", "/end"]);
    }

    #[test]
    fn a_loopback_only_env_refuses_a_redirect_off_the_machine() {
        let (_t, env) = env();
        let server = FakeServer::start(|_| {
            Reply::with_headers(302, [("Location", "https://example.com/x")], b"")
        });
        let err = send(
            &env,
            &Request::get(server.origin.clone(), Duration::from_secs(2)),
        )
        .unwrap_err();
        assert_eq!(err.stage, Stage::NotSent);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn loopback_detection() {
        assert!(is_loopback("127.0.0.1"));
        assert!(is_loopback("[::1]"));
        assert!(!is_loopback("api.anthropic.com"));
        assert!(!is_loopback("10.0.0.1"));
    }

    #[test]
    fn no_proxy_matching() {
        assert!(bypasses_proxy("*", "api.anthropic.com"));
        assert!(bypasses_proxy(
            "example.com, .anthropic.com",
            "api.anthropic.com"
        ));
        assert!(bypasses_proxy("anthropic.com", "anthropic.com"));
        assert!(!bypasses_proxy("example.com", "api.anthropic.com"));
    }

    #[test]
    fn a_refused_certificate_is_told_apart() {
        let io = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid peer certificate: UnknownIssuer",
        );
        let e = classify(&ureq::Error::Io(io));
        assert_eq!((e.stage, e.cause), (Stage::NotSent, Cause::TlsCert));
        let io = std::io::Error::new(std::io::ErrorKind::InvalidData, "received corrupt message");
        assert_eq!(classify(&ureq::Error::Io(io)).cause, Cause::Network);
    }
}
