//! Authenticated mobile / fleet HTTP API for paired companion devices.
//!
//! `xqcd` does not depend on `axum`, so this is a deliberately tiny, strict HTTP/1.1 server on
//! top of `tokio::net::TcpListener`: one request per connection (`Connection: close`), bounded
//! header/body sizes, I/O deadlines, a concurrency cap, and no chunked transfer encoding.
//!
//! Routes:
//! * `POST /api/v1/pair/redeem` — `{ token, device_name, platform }` -> `{ device, bearer_token }`
//!   (401 on invalid / replayed / expired pairing tokens).
//! * `GET  /api/v1/sessions` — `Authorization: Bearer <token>` -> `{ sessions }`.
//! * `POST /api/v1/rpc` — `Authorization: Bearer <token>`; body is a `DaemonRequest`
//!   (-> `DaemonResponse`) or an `RpcEnvelope` (-> `RpcResponseEnvelope`).
//!
//! The server always listens on `127.0.0.1`. A second listener on the local Tailscale IP is only
//! opened on demand, when the user explicitly creates a pairing ticket and Tailscale is running.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use xqcode_proto::{DaemonRequest, DaemonResponse, RpcEnvelope, RpcResponseEnvelope};

use crate::remote::LocalAdvertHost;
use crate::session_mgr::DaemonState;

/// Maximum bytes accepted for the HTTP request line + headers.
pub const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
/// Maximum bytes accepted for an HTTP request body (matches the NDJSON RPC line cap).
pub const MAX_HTTP_BODY_BYTES: usize = crate::server::MAX_RPC_LINE_BYTES;
/// Per-connection deadline for reading a full request and writing the response.
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum concurrently served HTTP connections per listener.
const MAX_CONCURRENT_HTTP_CONNECTIONS: usize = 64;

pub const ROUTE_PAIR_REDEEM: &str = "/api/v1/pair/redeem";
pub const ROUTE_SESSIONS: &str = "/api/v1/sessions";
pub const ROUTE_RPC: &str = "/api/v1/rpc";

/// Handle to the running mobile/fleet HTTP listeners.
pub struct MobileHttpServer {
    loopback_addr: SocketAddr,
    tailnet_base_url: tokio::sync::Mutex<Option<String>>,
    shutdown_tx: watch::Sender<bool>,
}

impl MobileHttpServer {
    /// Binds the loopback listener. Call [`Self::serve`] once the owning `DaemonState` exists.
    pub async fn bind_loopback() -> std::io::Result<(Self, TcpListener)> {
        let listener = TcpListener::bind((IpAddr::from([127, 0, 0, 1]), 0)).await?;
        let loopback_addr = listener.local_addr()?;
        let (shutdown_tx, _) = watch::channel(false);
        Ok((
            Self {
                loopback_addr,
                tailnet_base_url: tokio::sync::Mutex::new(None),
                shutdown_tx,
            },
            listener,
        ))
    }

    /// Spawns the accept loop for `listener`, holding only a `Weak` daemon reference.
    pub fn serve(&self, listener: TcpListener, state: Weak<DaemonState>) {
        spawn_accept_loop(listener, state, self.shutdown_tx.subscribe());
    }

    pub fn loopback_addr(&self) -> SocketAddr {
        self.loopback_addr
    }

    pub fn loopback_base_url(&self) -> String {
        format!("http://{}", self.loopback_addr)
    }

    /// Returns the base URL companions should use. When `advert` carries a Tailscale IP, lazily
    /// opens (once) a tailnet listener and returns `http://<tailnet-host>:<port>`; otherwise (or if
    /// binding fails) returns the loopback base URL.
    pub async fn advertised_base_url(
        &self,
        advert: &LocalAdvertHost,
        state: Weak<DaemonState>,
    ) -> String {
        let Some(ip) = advert.tailscale_ip else {
            return self.loopback_base_url();
        };

        let mut guard = self.tailnet_base_url.lock().await;
        if let Some(url) = guard.as_ref() {
            return url.clone();
        }

        let preferred = SocketAddr::new(ip, self.loopback_addr.port());
        let listener = match TcpListener::bind(preferred).await {
            Ok(l) => Ok(l),
            Err(_) => TcpListener::bind(SocketAddr::new(ip, 0)).await,
        };
        match listener.and_then(|l| l.local_addr().map(|addr| (l, addr))) {
            Ok((listener, addr)) => {
                let url = format!("http://{}:{}", advert.url_host, addr.port());
                tracing::info!(%addr, %url, "xqcd mobile API listening on tailnet");
                spawn_accept_loop(listener, state, self.shutdown_tx.subscribe());
                *guard = Some(url.clone());
                url
            }
            Err(err) => {
                tracing::warn!(%ip, "failed binding tailnet mobile API listener: {err}");
                self.loopback_base_url()
            }
        }
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for MobileHttpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_accept_loop(
    listener: TcpListener,
    state: Weak<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_CONNECTIONS));
    tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let accepted = tokio::select! {
                res = listener.accept() => res,
                _ = shutdown_rx.changed() => break,
            };
            let Ok((stream, _peer)) = accepted else {
                continue;
            };
            let Ok(permit) = semaphore.clone().try_acquire_owned() else {
                // Over capacity: drop the connection immediately rather than queueing unbounded.
                drop(stream);
                continue;
            };
            let Some(state) = state.upgrade() else {
                break;
            };
            tokio::spawn(async move {
                let _permit = permit;
                serve_connection(stream, state).await;
            });
        }
    });
}

/// Serve exactly one HTTP request on `stream`, then close it.
///
/// Socket reads and writes are bounded by `HTTP_IO_TIMEOUT`; request handling itself is not, so
/// slow RPCs (e.g. Whisper transcription) are never cancelled midway and always clean up.
pub async fn serve_connection<S>(mut stream: S, state: Arc<DaemonState>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = match tokio::time::timeout(HTTP_IO_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(req)) => route(&state, req).await,
        Ok(Err(resp)) => resp,
        Err(_) => return,
    };
    let _ = tokio::time::timeout(HTTP_IO_TIMEOUT, async {
        stream.write_all(&response.to_bytes()).await?;
        stream.flush().await?;
        stream.shutdown().await
    })
    .await;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: serde_json::Value,
}

impl HttpResponse {
    pub fn json(status: u16, body: serde_json::Value) -> Self {
        Self { status, body }
    }

    fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, serde_json::json!({ "error": message.into() }))
    }

    fn unauthorized() -> Self {
        Self::error(401, "missing, invalid, or revoked bearer token")
    }

    fn reason(&self) -> &'static str {
        match self.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            411 => "Length Required",
            413 => "Payload Too Large",
            431 => "Request Header Fields Too Large",
            501 => "Not Implemented",
            _ => "Internal Server Error",
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let body = serde_json::to_vec(&self.body).unwrap_or_else(|_| b"{}".to_vec());
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
            self.status,
            self.reason(),
            body.len()
        );
        if self.status == 401 {
            head.push_str("WWW-Authenticate: Bearer realm=\"xqcd\"\r\n");
        }
        head.push_str("\r\n");
        let mut out = head.into_bytes();
        out.extend_from_slice(&body);
        out
    }
}

/// Read and strictly parse a single HTTP/1.1 request (`Content-Length` bodies only).
pub async fn read_request<R>(stream: &mut R) -> Result<HttpRequest, HttpResponse>
where
    R: AsyncRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(HttpResponse::error(431, "request headers too large"));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HttpResponse::error(400, "failed reading request"))?;
        if n == 0 {
            return Err(HttpResponse::error(
                400,
                "connection closed before end of headers",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    if header_end > MAX_HTTP_HEADER_BYTES {
        return Err(HttpResponse::error(431, "request headers too large"));
    }

    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpResponse::error(400, "request headers must be UTF-8"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpResponse::error(400, "malformed request line"));
    };
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0")
        || method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || !target.starts_with('/')
    {
        return Err(HttpResponse::error(400, "malformed request line"));
    }
    let path = target
        .split(['?', '#'])
        .next()
        .unwrap_or(target)
        .to_string();

    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpResponse::error(400, "malformed header line"));
        };
        let name = name.trim();
        if name.is_empty()
            || name
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(HttpResponse::error(400, "malformed header name"));
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }

    let mut req = HttpRequest {
        method: method.to_string(),
        path,
        headers,
        body: Vec::new(),
    };

    if req.header("transfer-encoding").is_some() {
        return Err(HttpResponse::error(
            501,
            "Transfer-Encoding is not supported; send Content-Length",
        ));
    }
    let content_length = match req.header("content-length") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| HttpResponse::error(400, "invalid Content-Length"))?,
        None if req.method == "POST" => {
            return Err(HttpResponse::error(411, "Content-Length required"));
        }
        None => 0,
    };
    if content_length > MAX_HTTP_BODY_BYTES {
        return Err(HttpResponse::error(413, "request body too large"));
    }

    let mut body = buf.split_off(header_end + 4);
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let want = (content_length - body.len()).min(chunk.len());
        let n = stream
            .read(&mut chunk[..want])
            .await
            .map_err(|_| HttpResponse::error(400, "failed reading request body"))?;
        if n == 0 {
            return Err(HttpResponse::error(
                400,
                "connection closed before end of body",
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    req.body = body;
    Ok(req)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Extracts the bearer token from an `Authorization: Bearer <token>` header.
pub fn bearer_token(req: &HttpRequest) -> Option<&str> {
    let value = req.header("authorization")?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

fn authenticate(state: &DaemonState, req: &HttpRequest) -> bool {
    let Some(token) = bearer_token(req) else {
        return false;
    };
    match state.ledger().authenticate_device_token(token) {
        Ok(device) => device.is_some(),
        Err(err) => {
            tracing::warn!("mobile API bearer authentication failed: {err}");
            false
        }
    }
}

#[derive(serde::Deserialize)]
struct RedeemBody {
    token: String,
    device_name: String,
    platform: String,
}

/// Routes a parsed request. Exposed for in-process tests.
pub async fn route(state: &Arc<DaemonState>, req: HttpRequest) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", ROUTE_PAIR_REDEEM) => {
            let Ok(body) = serde_json::from_slice::<RedeemBody>(&req.body) else {
                return HttpResponse::error(
                    400,
                    "expected JSON body { token, device_name, platform }",
                );
            };
            match state.redeem_pairing_ticket(&body.token, &body.device_name, &body.platform) {
                Ok(data) => HttpResponse::json(200, data),
                Err((code, message)) => HttpResponse::error(code, message),
            }
        }
        ("GET", ROUTE_SESSIONS) => {
            if !authenticate(state, &req) {
                return HttpResponse::unauthorized();
            }
            match state.ledger().list_sessions() {
                Ok(sessions) => {
                    HttpResponse::json(200, serde_json::json!({ "sessions": sessions }))
                }
                Err(err) => HttpResponse::error(500, err.to_string()),
            }
        }
        ("POST", ROUTE_RPC) => {
            if !authenticate(state, &req) {
                return HttpResponse::unauthorized();
            }
            if let Ok(envelope) = serde_json::from_slice::<RpcEnvelope>(&req.body) {
                let result = dispatch_remote_rpc(state, envelope.request).await;
                let out = RpcResponseEnvelope {
                    id: envelope.id,
                    result,
                };
                return HttpResponse::json(200, serde_json::to_value(out).unwrap_or_default());
            }
            match serde_json::from_slice::<DaemonRequest>(&req.body) {
                Ok(request) => {
                    let result = dispatch_remote_rpc(state, request).await;
                    HttpResponse::json(200, serde_json::to_value(result).unwrap_or_default())
                }
                Err(err) => HttpResponse::error(400, format!("invalid DaemonRequest JSON: {err}")),
            }
        }
        (_, ROUTE_PAIR_REDEEM | ROUTE_RPC | ROUTE_SESSIONS) => {
            HttpResponse::error(405, "method not allowed")
        }
        _ => HttpResponse::error(404, "not found"),
    }
}

async fn dispatch_remote_rpc(state: &Arc<DaemonState>, request: DaemonRequest) -> DaemonResponse {
    // Paired companions may drive sessions but must not be able to kill the host daemon.
    if matches!(request, DaemonRequest::Shutdown { .. }) {
        return DaemonResponse::Error {
            code: 403,
            message: "Shutdown is not permitted over the mobile/fleet HTTP API".to_string(),
        };
    }
    state.handle_request(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parse(raw: &[u8]) -> Result<HttpRequest, HttpResponse> {
        let mut cursor = std::io::Cursor::new(raw.to_vec());
        read_request(&mut cursor).await
    }

    #[tokio::test]
    async fn parses_post_with_body_headers_and_query() {
        let req = parse(
            b"POST /api/v1/rpc?x=1 HTTP/1.1\r\nHost: a\r\nAuthorization: bearer  tok_1 \r\nContent-Length: 4\r\n\r\nPINGextra",
        )
        .await
        .unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, ROUTE_RPC);
        assert_eq!(req.body, b"PING");
        assert_eq!(bearer_token(&req), Some("tok_1"));
    }

    #[tokio::test]
    async fn rejects_malformed_oversized_and_chunked_requests() {
        assert_eq!(parse(b"GARBAGE\r\n\r\n").await.unwrap_err().status, 400);
        assert_eq!(
            parse(b"POST /api/v1/rpc HTTP/1.1\r\n\r\n")
                .await
                .unwrap_err()
                .status,
            411
        );
        assert_eq!(
            parse(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap_err()
                .status,
            501
        );
        let huge = format!(
            "POST /x HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_HTTP_BODY_BYTES + 1
        );
        assert_eq!(parse(huge.as_bytes()).await.unwrap_err().status, 413);
        let mut big_headers = b"GET / HTTP/1.1\r\nX: ".to_vec();
        big_headers.extend(std::iter::repeat_n(b'a', MAX_HTTP_HEADER_BYTES + 10));
        assert_eq!(parse(&big_headers).await.unwrap_err().status, 431);
        assert_eq!(
            parse(b"POST /x HTTP/1.1\r\nContent-Length: 10\r\n\r\nshort")
                .await
                .unwrap_err()
                .status,
            400
        );
    }

    #[test]
    fn bearer_parsing_requires_bearer_scheme() {
        let mk = |v: &str| HttpRequest {
            method: "GET".into(),
            path: "/".into(),
            headers: vec![("Authorization".into(), v.into())],
            body: Vec::new(),
        };
        assert_eq!(bearer_token(&mk("Bearer abc")), Some("abc"));
        assert_eq!(bearer_token(&mk("Basic abc")), None);
        assert_eq!(bearer_token(&mk("Bearer ")), None);
        assert_eq!(bearer_token(&mk("Bearer")), None);
    }

    #[test]
    fn response_serialization_includes_status_length_and_auth_challenge() {
        let resp = HttpResponse::unauthorized();
        let text = String::from_utf8(resp.to_bytes()).unwrap();
        assert!(text.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(text.contains("WWW-Authenticate: Bearer"));
        assert!(text.contains("Connection: close"));
        let body = text.split("\r\n\r\n").nth(1).unwrap();
        assert!(text.contains(&format!("Content-Length: {}", body.len())));
    }
}
