use crate::error::CoreResult;
use axum::{
    Router,
    body::Body,
    extract::{Path as AxumPath, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use parking_lot::{Mutex, RwLock};
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tokio::sync::oneshot;
use uuid::Uuid;
use xqcode_proto::{ArtifactKind, ArtifactRef, new_id};

#[derive(Debug, Clone)]
struct RegisteredArtifact {
    kind: ArtifactKind,
    root_path: PathBuf,
    title: String,
}

type ArtifactRegistry = Arc<RwLock<HashMap<Uuid, RegisteredArtifact>>>;

#[derive(Clone)]
pub struct ArtifactServer {
    base_url: String,
    port: u16,
    entries: ArtifactRegistry,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl ArtifactServer {
    pub async fn start() -> CoreResult<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let base_url = format!("http://127.0.0.1:{port}");
        let entries: ArtifactRegistry = Arc::new(RwLock::new(HashMap::new()));
        let (tx, rx) = oneshot::channel::<()>();

        let app = Router::new()
            .route("/artifacts/{id}", get(serve_root))
            .route("/artifacts/{id}/", get(serve_root))
            .route("/artifacts/{id}/{*rest}", get(serve_subpath))
            .with_state(entries.clone());

        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });

        Ok(Self {
            base_url,
            port,
            entries,
            shutdown_tx: Arc::new(Mutex::new(Some(tx))),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url_for(&self, id: Uuid) -> String {
        format!("{}/artifacts/{id}", self.base_url)
    }

    pub fn register(
        &self,
        id: Uuid,
        kind: ArtifactKind,
        path: impl AsRef<Path>,
        title: Option<String>,
    ) -> CoreResult<String> {
        let path_buf = path.as_ref().to_path_buf();
        let resolved_title = title.unwrap_or_else(|| {
            path_buf
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| id.to_string())
        });
        let entry = RegisteredArtifact {
            kind,
            root_path: path_buf,
            title: resolved_title,
        };
        self.entries.write().insert(id, entry);
        Ok(self.url_for(id))
    }

    pub fn register_new(
        &self,
        kind: ArtifactKind,
        path: impl AsRef<Path>,
        title: Option<String>,
    ) -> CoreResult<(Uuid, String)> {
        let id = new_id();
        let url = self.register(id, kind, path, title)?;
        Ok((id, url))
    }

    pub fn register_artifact(&self, artifact: &ArtifactRef) -> CoreResult<String> {
        self.register(
            artifact.id,
            artifact.kind,
            &artifact.path,
            Some(artifact.title.clone()),
        )
    }

    pub fn unregister(&self, id: Uuid) -> bool {
        self.entries.write().remove(&id).is_some()
    }

    pub fn shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }
    }
}

async fn serve_root(
    State(registry): State<ArtifactRegistry>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return (StatusCode::NOT_FOUND, "invalid artifact id").into_response();
    };
    let entry = {
        let guard = registry.read();
        guard.get(&uuid).cloned()
    };
    let Some(entry) = entry else {
        return (StatusCode::NOT_FOUND, "artifact not found").into_response();
    };

    match entry.kind {
        ArtifactKind::HtmlSingleFile => {
            serve_single_file(&entry.root_path, "text/html; charset=utf-8").await
        }
        ArtifactKind::Markdown | ArtifactKind::Diff | ArtifactKind::ReplaySeed => {
            serve_markdown_dark(&entry.root_path, &entry.title).await
        }
        ArtifactKind::Screenshot => {
            let mime = mime_for_path(&entry.root_path);
            serve_single_file(&entry.root_path, mime).await
        }
        ArtifactKind::WebAppDir => serve_webapp_path(&entry.root_path, "index.html").await,
    }
}

async fn serve_subpath(
    State(registry): State<ArtifactRegistry>,
    AxumPath((id, rest)): AxumPath<(String, String)>,
) -> Response {
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return (StatusCode::NOT_FOUND, "invalid artifact id").into_response();
    };

    if has_traversal_syntax(&rest) {
        return (StatusCode::FORBIDDEN, "path traversal forbidden").into_response();
    }

    let entry = {
        let guard = registry.read();
        guard.get(&uuid).cloned()
    };
    let Some(entry) = entry else {
        return (StatusCode::NOT_FOUND, "artifact not found").into_response();
    };

    match entry.kind {
        ArtifactKind::WebAppDir => serve_webapp_path(&entry.root_path, &rest).await,
        _ => (
            StatusCode::NOT_FOUND,
            "subpath only valid for web app directories",
        )
            .into_response(),
    }
}

fn has_traversal_syntax(rel: &str) -> bool {
    if rel.contains('\0') || rel.contains('\\') {
        return true;
    }
    if rel.split('/').any(|seg| seg == "..") {
        return true;
    }
    Path::new(rel).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

async fn serve_webapp_path(root_dir: &Path, rel: &str) -> Response {
    if has_traversal_syntax(rel) {
        return (StatusCode::FORBIDDEN, "path traversal forbidden").into_response();
    }

    let Ok(canonical_root) = tokio::fs::canonicalize(root_dir).await else {
        return (StatusCode::NOT_FOUND, "artifact directory not found").into_response();
    };

    let rel_trimmed = rel.trim_start_matches('/');
    let rel_path = if rel_trimmed.is_empty() {
        Path::new("index.html")
    } else {
        Path::new(rel_trimmed)
    };

    let candidate = canonical_root.join(rel_path);
    let canonical_target = match tokio::fs::canonicalize(&candidate).await {
        Ok(p) => p,
        Err(_) => return (StatusCode::NOT_FOUND, "file not found").into_response(),
    };

    if !canonical_target.starts_with(&canonical_root) {
        return (StatusCode::FORBIDDEN, "path traversal forbidden").into_response();
    }

    let final_path = if canonical_target.is_dir() {
        let idx = canonical_target.join("index.html");
        let Ok(canonical_idx) = tokio::fs::canonicalize(&idx).await else {
            return (StatusCode::NOT_FOUND, "index.html not found").into_response();
        };
        if !canonical_idx.starts_with(&canonical_root) {
            return (StatusCode::FORBIDDEN, "path traversal forbidden").into_response();
        }
        canonical_idx
    } else {
        canonical_target
    };

    let mime = mime_for_path(&final_path);
    serve_single_file(&final_path, mime).await
}

async fn serve_single_file(path: &Path, content_type: &str) -> Response {
    let Ok(bytes) = tokio::fs::read(path).await else {
        return (StatusCode::NOT_FOUND, "file not found").into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_markdown_dark(path: &Path, title: &str) -> Response {
    let Ok(raw) = tokio::fs::read_to_string(path).await else {
        return (StatusCode::NOT_FOUND, "markdown artifact not found").into_response();
    };
    let html = render_dark_markdown_html(title, &raw);
    Html(html).into_response()
}

pub fn render_dark_markdown_html(title: &str, markdown: &str) -> String {
    let escaped_title = escape_html(title);
    let escaped_body = escape_html(markdown);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{escaped_title}</title>
<style>
  :root {{ color-scheme: dark; }}
  body {{
    margin: 0;
    padding: 32px 24px;
    background: #0d1117;
    color: #e6edf3;
    font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    line-height: 1.6;
  }}
  main {{
    max-width: 920px;
    margin: 0 auto;
    background: #161b22;
    border: 1px solid #30363d;
    border-radius: 10px;
    padding: 24px 28px;
  }}
  h1 {{
    margin: 0 0 16px 0;
    font-size: 1.25rem;
    color: #f0f6fc;
    border-bottom: 1px solid #30363d;
    padding-bottom: 10px;
  }}
  pre {{
    margin: 0;
    white-space: pre-wrap;
    word-break: break-word;
    font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
    font-size: 0.92rem;
    color: #c9d1d9;
  }}
</style>
</head>
<body>
<main>
  <h1>{escaped_title}</h1>
  <pre>{escaped_body}</pre>
</main>
</body>
</html>
"#
    )
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("wasm") => "application/wasm",
        Some("txt" | "md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn http_get(port: u16, path: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status_line = head.lines().next().unwrap_or("");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, body.to_string())
    }

    #[tokio::test]
    async fn serves_html_markdown_webapp_and_blocks_traversal() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        let html_file = root.join("single.html");
        tokio::fs::write(&html_file, "<h1>Live Widget</h1>")
            .await
            .unwrap();

        let md_file = root.join("report.md");
        tokio::fs::write(&md_file, "# Proof\nAll invariants <green>.")
            .await
            .unwrap();

        let app_dir = root.join("webapp");
        tokio::fs::create_dir_all(app_dir.join("sub"))
            .await
            .unwrap();
        tokio::fs::write(app_dir.join("index.html"), "<html>app</html>")
            .await
            .unwrap();
        tokio::fs::write(app_dir.join("sub/app.js"), "console.log('ok');")
            .await
            .unwrap();

        let secret = root.join("secret.txt");
        tokio::fs::write(&secret, "TOP_SECRET").await.unwrap();

        let server = ArtifactServer::start().await.unwrap();
        assert!(server.base_url().starts_with("http://127.0.0.1:"));

        let (html_id, html_url) = server
            .register_new(ArtifactKind::HtmlSingleFile, &html_file, None)
            .unwrap();
        assert!(html_url.starts_with(server.base_url()));
        let (code, body) = http_get(server.port(), &format!("/artifacts/{html_id}")).await;
        assert_eq!(code, 200);
        assert_eq!(body, "<h1>Live Widget</h1>");

        let (md_id, _) = server
            .register_new(
                ArtifactKind::Markdown,
                &md_file,
                Some("Proof Report".into()),
            )
            .unwrap();
        let (code, body) = http_get(server.port(), &format!("/artifacts/{md_id}")).await;
        assert_eq!(code, 200);
        assert!(body.contains("#0d1117"));
        assert!(body.contains("Proof Report"));
        assert!(body.contains("&lt;green&gt;"));

        let (app_id, _) = server
            .register_new(ArtifactKind::WebAppDir, &app_dir, None)
            .unwrap();
        let (code, body) = http_get(server.port(), &format!("/artifacts/{app_id}")).await;
        assert_eq!(code, 200);
        assert_eq!(body, "<html>app</html>");

        let (code, body) =
            http_get(server.port(), &format!("/artifacts/{app_id}/sub/app.js")).await;
        assert_eq!(code, 200);
        assert_eq!(body, "console.log('ok');");

        // Path traversal attempts must be rejected (403) and never leak secret.txt
        let (code, body) =
            http_get(server.port(), &format!("/artifacts/{app_id}/../secret.txt")).await;
        assert!(code == 403 || code == 404);
        assert!(!body.contains("TOP_SECRET"));

        let (code, body) = http_get(
            server.port(),
            &format!("/artifacts/{app_id}/%2e%2e/secret.txt"),
        )
        .await;
        assert!(code == 403 || code == 404);
        assert!(!body.contains("TOP_SECRET"));

        let (code, body) = http_get(
            server.port(),
            &format!("/artifacts/{app_id}/sub/../../secret.txt"),
        )
        .await;
        assert!(code == 403 || code == 404);
        assert!(!body.contains("TOP_SECRET"));

        server.shutdown();
    }
}
