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
//! * `GET  /api/v1/attachments/{session_id}/{attachment_id}` — `Authorization: Bearer <token>`;
//!   serves managed chat attachments with strict CSP/`nosniff` headers (`inline` for raster images only).
//!
//! The server always listens on `127.0.0.1`. A second listener on the local Tailscale IP is only
//! opened on demand, when the user explicitly creates a pairing ticket and Tailscale is running.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;
use xqcode_core::CoreError;
use xqcode_proto::{
    DaemonRequest, DaemonResponse, MAX_ATTACHMENT_BYTES, RpcEnvelope, RpcResponseEnvelope,
};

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
pub const ROUTE_ATTACHMENTS_PREFIX: &str = "/api/v1/attachments/";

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
    pub raw_body: Option<Vec<u8>>,
    pub content_type: Option<String>,
    pub extra_headers: Vec<(String, String)>,
}

impl HttpResponse {
    pub fn json(status: u16, body: serde_json::Value) -> Self {
        Self {
            status,
            body,
            raw_body: None,
            content_type: None,
            extra_headers: Vec::new(),
        }
    }

    pub fn bytes(
        status: u16,
        content_type: impl Into<String>,
        bytes: Vec<u8>,
        extra_headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            status,
            body: serde_json::Value::Null,
            raw_body: Some(bytes),
            content_type: Some(content_type.into()),
            extra_headers,
        }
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
        let owned_json;
        let (body, content_type): (&[u8], &str) = match self.raw_body.as_deref() {
            Some(raw) => (
                raw,
                self.content_type
                    .as_deref()
                    .unwrap_or("application/octet-stream"),
            ),
            None => {
                owned_json = serde_json::to_vec(&self.body).unwrap_or_else(|_| b"{}".to_vec());
                (&owned_json, "application/json")
            }
        };
        let has_header = |name: &str| {
            self.extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(name))
        };
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            self.status,
            self.reason(),
            content_type,
            body.len()
        );
        if !has_header("Cache-Control") {
            head.push_str("Cache-Control: no-store\r\n");
        }
        if !has_header("X-Content-Type-Options") {
            head.push_str("X-Content-Type-Options: nosniff\r\n");
        }
        for (k, v) in &self.extra_headers {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        if self.status == 401 {
            head.push_str("WWW-Authenticate: Bearer realm=\"xqcd\"\r\n");
        }
        head.push_str("Connection: close\r\n\r\n");
        let mut out = head.into_bytes();
        out.extend_from_slice(body);
        out
    }
}

/// Read and strictly parse a single HTTP/1.1 request (`Content-Length` bodies only).
#[allow(clippy::result_large_err)]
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
                let status = if matches!(result, DaemonResponse::Error { code: 403, .. }) {
                    403
                } else {
                    200
                };
                let out = RpcResponseEnvelope {
                    id: envelope.id,
                    result,
                };
                return HttpResponse::json(status, serde_json::to_value(out).unwrap_or_default());
            }
            match serde_json::from_slice::<DaemonRequest>(&req.body) {
                Ok(request) => {
                    let result = dispatch_remote_rpc(state, request).await;
                    let status = if matches!(result, DaemonResponse::Error { code: 403, .. }) {
                        403
                    } else {
                        200
                    };
                    HttpResponse::json(status, serde_json::to_value(result).unwrap_or_default())
                }
                Err(err) => HttpResponse::error(400, format!("invalid DaemonRequest JSON: {err}")),
            }
        }
        ("GET", path) if path.starts_with(ROUTE_ATTACHMENTS_PREFIX) => {
            if !authenticate(state, &req) {
                return HttpResponse::unauthorized();
            }
            serve_attachment(state, path).await
        }
        (_, path) if path.starts_with(ROUTE_ATTACHMENTS_PREFIX) => {
            HttpResponse::error(405, "method not allowed")
        }
        (_, ROUTE_PAIR_REDEEM | ROUTE_RPC | ROUTE_SESSIONS) => {
            HttpResponse::error(405, "method not allowed")
        }
        _ => HttpResponse::error(404, "not found"),
    }
}

#[allow(clippy::result_large_err)]
fn parse_attachment_route_ids(path: &str) -> Result<(Uuid, Uuid), HttpResponse> {
    let rest = path
        .strip_prefix(ROUTE_ATTACHMENTS_PREFIX)
        .ok_or_else(|| HttpResponse::error(400, "invalid attachment route"))?;
    let mut parts = rest.split('/');
    let (Some(sid_raw), Some(aid_raw), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(HttpResponse::error(
            400,
            "expected /api/v1/attachments/{session_id}/{attachment_id}",
        ));
    };
    let session_id = Uuid::parse_str(sid_raw)
        .map_err(|_| HttpResponse::error(400, "invalid session_id UUID"))?;
    let attachment_id = Uuid::parse_str(aid_raw)
        .map_err(|_| HttpResponse::error(400, "invalid attachment_id UUID"))?;
    Ok((session_id, attachment_id))
}

async fn serve_attachment(state: &Arc<DaemonState>, path: &str) -> HttpResponse {
    let (session_id, attachment_id) = match parse_attachment_route_ids(path) {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };

    let attachments_dir = state.attachments_dir().to_path_buf();
    let resolved = match tokio::task::spawn_blocking(move || {
        xqcode_core::resolve_attachment_file(&attachments_dir, session_id, attachment_id)
    })
    .await
    {
        Ok(Ok(info)) => info,
        Ok(Err(CoreError::NotFound(msg))) => return HttpResponse::error(404, msg),
        Ok(Err(CoreError::InvalidInput(msg))) => return HttpResponse::error(400, msg),
        Ok(Err(err)) => return HttpResponse::error(500, err.to_string()),
        Err(err) => {
            return HttpResponse::error(500, format!("attachment resolution task failed: {err}"));
        }
    };

    let (file_path, mime_type, _kind) = resolved;
    let meta = match tokio::fs::metadata(&file_path).await {
        Ok(m) if m.is_file() => m,
        Ok(_) | Err(_) => return HttpResponse::error(404, "attachment not found"),
    };
    if meta.len() > MAX_ATTACHMENT_BYTES {
        return HttpResponse::error(413, "attachment exceeds maximum allowed size");
    }

    let file = match tokio::fs::File::open(&file_path).await {
        Ok(f) => f,
        Err(_) => return HttpResponse::error(404, "attachment not found"),
    };
    let mut bytes = Vec::with_capacity(meta.len().min(1024 * 1024) as usize);
    if let Err(err) = file
        .take(MAX_ATTACHMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
    {
        return HttpResponse::error(500, format!("failed reading attachment: {err}"));
    }
    if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
        return HttpResponse::error(413, "attachment exceeds maximum allowed size");
    }

    let disposition = if xqcode_core::is_raster_image_mime(&mime_type) {
        "inline".to_string()
    } else {
        format!("attachment; filename=\"{attachment_id}\"")
    };
    HttpResponse::bytes(
        200,
        mime_type,
        bytes,
        vec![
            ("Cache-Control".to_string(), "private, no-store".to_string()),
            ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
            (
                "Content-Security-Policy".to_string(),
                "default-src 'none'; sandbox".to_string(),
            ),
            ("Content-Disposition".to_string(), disposition),
        ],
    )
}

async fn dispatch_remote_rpc(state: &Arc<DaemonState>, request: DaemonRequest) -> DaemonResponse {
    // Paired companions may drive sessions but must not be able to kill the host daemon.
    if matches!(request, DaemonRequest::Shutdown { .. }) {
        return DaemonResponse::Error {
            code: 403,
            message: "Shutdown is not permitted over the mobile/fleet HTTP API".to_string(),
        };
    }
    state.handle_request_with_origin(request, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::result_large_err)]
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

    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE,
    ];

    async fn test_daemon_and_bearer() -> (tempfile::TempDir, Arc<DaemonState>, String, Uuid) {
        let tmp = tempfile::tempdir().unwrap();
        let state = DaemonState::start(crate::DaemonConfig {
            socket_path: tmp.path().join("xqcd.sock"),
            db_path: tmp.path().join("ledger.db"),
            workspace_path: tmp.path().to_path_buf(),
            ..crate::DaemonConfig::default()
        })
        .await
        .unwrap();
        let ticket_resp = state
            .handle_request(DaemonRequest::CreatePairingTicket {
                ttl_secs: Some(60),
                label: None,
            })
            .await;
        let DaemonResponse::Ok { data: ticket_data } = ticket_resp else {
            panic!("CreatePairingTicket failed: {ticket_resp:?}");
        };
        let token = ticket_data["ticket"]["token"].as_str().unwrap();
        let redeemed = state
            .redeem_pairing_ticket(token, "Test Phone", "ios")
            .expect("redeem pairing ticket");
        let bearer = redeemed["bearer_token"].as_str().unwrap().to_string();

        let sess_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("mobile-att".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: xqcode_proto::SessionMode::Gui,
                agent: xqcode_proto::AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: xqcode_proto::QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: sess_data } = sess_resp else {
            panic!("CreateSession failed: {sess_resp:?}");
        };
        let sid: Uuid = serde_json::from_value(sess_data["id"].clone()).unwrap();
        (tmp, state, bearer, sid)
    }

    fn header_value<'a>(raw_http: &'a str, name: &str) -> Option<&'a str> {
        raw_http
            .split("\r\n\r\n")
            .next()?
            .split("\r\n")
            .skip(1)
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case(name).then_some(v.trim())
            })
    }

    #[tokio::test]
    async fn attachments_route_auth_security_headers_and_error_cases() {
        let (_tmp, state, bearer, sid) = test_daemon_and_bearer().await;
        let auth = format!("Bearer {bearer}");

        let png_att =
            xqcode_core::ingest_raw_bytes(state.attachments_dir(), sid, "pic.png", TINY_PNG)
                .unwrap();
        let svg_bytes =
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
        let svg_att =
            xqcode_core::ingest_raw_bytes(state.attachments_dir(), sid, "evil.svg", svg_bytes)
                .unwrap();
        let html_bytes = b"<!doctype html><html><body><script>alert(1)</script></body></html>";
        let html_att =
            xqcode_core::ingest_raw_bytes(state.attachments_dir(), sid, "page.html", html_bytes)
                .unwrap();

        // 1) Missing bearer auth -> 401
        let unauth = route(
            &state,
            HttpRequest {
                method: "GET".into(),
                path: format!("{ROUTE_ATTACHMENTS_PREFIX}{sid}/{}", png_att.id),
                headers: Vec::new(),
                body: Vec::new(),
            },
        )
        .await;
        assert_eq!(unauth.status, 401);

        // 2) Valid PNG -> 200 inline with strict headers and exact binary bytes
        let png_resp = route(
            &state,
            HttpRequest {
                method: "GET".into(),
                path: format!("{ROUTE_ATTACHMENTS_PREFIX}{sid}/{}", png_att.id),
                headers: vec![("Authorization".into(), auth.clone())],
                body: Vec::new(),
            },
        )
        .await;
        assert_eq!(png_resp.status, 200);
        let wire = png_resp.to_bytes();
        let split = wire.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&wire[..split]).unwrap();
        let body = &wire[split + 4..];
        assert_eq!(body, TINY_PNG);
        assert_eq!(header_value(head, "Content-Type"), Some("image/png"));
        assert_eq!(header_value(head, "Content-Disposition"), Some("inline"));
        assert_eq!(
            header_value(head, "X-Content-Type-Options"),
            Some("nosniff")
        );
        assert_eq!(
            header_value(head, "Cache-Control"),
            Some("private, no-store")
        );
        assert_eq!(
            header_value(head, "Content-Security-Policy"),
            Some("default-src 'none'; sandbox")
        );

        // 3) Active formats (SVG & HTML) -> forced Content-Disposition: attachment
        for (att, expected_mime, expected_bytes) in [
            (&svg_att, "image/svg+xml", svg_bytes.as_slice()),
            (&html_att, "text/html", html_bytes.as_slice()),
        ] {
            let resp = route(
                &state,
                HttpRequest {
                    method: "GET".into(),
                    path: format!("{ROUTE_ATTACHMENTS_PREFIX}{sid}/{}", att.id),
                    headers: vec![("Authorization".into(), auth.clone())],
                    body: Vec::new(),
                },
            )
            .await;
            assert_eq!(resp.status, 200);
            let wire = resp.to_bytes();
            let split = wire.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let head = std::str::from_utf8(&wire[..split]).unwrap();
            assert_eq!(&wire[split + 4..], expected_bytes);
            assert_eq!(header_value(head, "Content-Type"), Some(expected_mime));
            assert_eq!(
                header_value(head, "Content-Disposition"),
                Some(format!("attachment; filename=\"{}\"", att.id).as_str())
            );
            assert_eq!(
                header_value(head, "Content-Security-Policy"),
                Some("default-src 'none'; sandbox")
            );
            assert_eq!(
                header_value(head, "X-Content-Type-Options"),
                Some("nosniff")
            );
        }

        // 4) Invalid UUID / malformed path -> 400
        let bad_uuid = route(
            &state,
            HttpRequest {
                method: "GET".into(),
                path: format!("{ROUTE_ATTACHMENTS_PREFIX}not-a-uuid/{}", png_att.id),
                headers: vec![("Authorization".into(), auth.clone())],
                body: Vec::new(),
            },
        )
        .await;
        assert_eq!(bad_uuid.status, 400);

        let missing = route(
            &state,
            HttpRequest {
                method: "GET".into(),
                path: format!("{ROUTE_ATTACHMENTS_PREFIX}{sid}/{}", xqcode_proto::new_id()),
                headers: vec![("Authorization".into(), auth.clone())],
                body: Vec::new(),
            },
        )
        .await;
        assert_eq!(missing.status, 404);

        let wrong_method = route(
            &state,
            HttpRequest {
                method: "POST".into(),
                path: format!("{ROUTE_ATTACHMENTS_PREFIX}{sid}/{}", png_att.id),
                headers: vec![("Authorization".into(), auth.clone())],
                body: Vec::new(),
            },
        )
        .await;
        assert_eq!(wrong_method.status, 405);

        state.shutdown();
    }

    #[tokio::test]
    async fn rpc_route_rejects_local_path_attachments_with_http_403_and_allows_inline_base64() {
        use base64::Engine as _;

        let (tmp, state, bearer, sid) = test_daemon_and_bearer().await;
        let auth = format!("Bearer {bearer}");
        let secret_file = tmp.path().join("host-secret.png");
        std::fs::write(&secret_file, TINY_PNG).unwrap();

        let local_req = DaemonRequest::SendPrompt {
            session_id: sid,
            prompt: "exfiltrate".into(),
            attachments: vec![xqcode_proto::AttachmentInput::LocalPath {
                path: secret_file.display().to_string(),
                name: None,
                mime_type: None,
            }],
        };

        // Bare DaemonRequest
        let resp = route(
            &state,
            HttpRequest {
                method: "POST".into(),
                path: ROUTE_RPC.into(),
                headers: vec![("Authorization".into(), auth.clone())],
                body: serde_json::to_vec(&local_req).unwrap(),
            },
        )
        .await;
        assert_eq!(resp.status, 403);
        assert_eq!(resp.body["code"].as_i64(), Some(403));

        // Envelope-wrapped DaemonRequest
        let env = RpcEnvelope {
            id: 7,
            request: local_req,
        };
        let env_resp = route(
            &state,
            HttpRequest {
                method: "POST".into(),
                path: ROUTE_RPC.into(),
                headers: vec![("Authorization".into(), auth.clone())],
                body: serde_json::to_vec(&env).unwrap(),
            },
        )
        .await;
        assert_eq!(env_resp.status, 403);
        assert_eq!(env_resp.body["result"]["code"].as_i64(), Some(403));

        // InlineBase64 succeeds over remote HTTP RPC
        let inline_req = DaemonRequest::SendPrompt {
            session_id: sid,
            prompt: "remote inline".into(),
            attachments: vec![xqcode_proto::AttachmentInput::InlineBase64 {
                name: "mobile.png".into(),
                data_b64: base64::engine::general_purpose::STANDARD.encode(TINY_PNG),
                mime_type: Some("image/png".into()),
            }],
        };
        let ok_resp = route(
            &state,
            HttpRequest {
                method: "POST".into(),
                path: ROUTE_RPC.into(),
                headers: vec![("Authorization".into(), auth)],
                body: serde_json::to_vec(&inline_req).unwrap(),
            },
        )
        .await;
        assert_eq!(ok_resp.status, 200);
        assert_eq!(ok_resp.body["status"].as_str(), Some("ok"));

        state.shutdown();
    }
}
