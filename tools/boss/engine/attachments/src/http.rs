//! The evidence surface: a loopback HTTP server that renders stored
//! attachments for a worker's own verification and local inspection.
//!
//! ## Why HTTP at all
//!
//! Storing evidence that nobody can inspect locally solves nothing. A loopback
//! HTTP URL lets a browser on the capturing machine render stored bytes after
//! the engine restarts, without exposing the store off-host. This is more
//! useful than a `file:` URL because it is stable under the engine state root
//! rather than the ephemeral workspace that produced the image.
//!
//! Inline `![](…)` embedding deliberately is not attempted: GitHub proxies
//! image sources through camo, which fetches from GitHub's servers and cannot
//! reach anyone's loopback. A link is the honest shape.
//!
//! ## Why it is safe to run
//!
//! It binds `127.0.0.1` only, so nothing off-host can reach it. Two further
//! gates handle the browser-based attacker: the `Host` header must name
//! loopback (a page at `evil.com` whose DNS answers `127.0.0.1` sends
//! `Host: evil.com`, which is refused — the standard DNS-rebinding defence),
//! and no CORS headers are ever emitted, so cross-origin script cannot read a
//! response even if it elicits one. Ids are unguessable (`atc_` + a monotonic
//! id, images additionally content-addressed), the surface is read-only, and
//! `GET`/`HEAD` are the only accepted methods.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use boss_engine_utils::format_local::{format_local_exact, format_local_friendly};
use boss_protocol::{WorkAttachment, attachment_gallery_path, attachment_image_path};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;

use crate::store::AttachmentStore;

/// Port the evidence surface listens on by default.
///
/// Fixed rather than ephemeral, and that is load-bearing: a stored local URL
/// an operator follows after the engine restarts must still resolve, so the
/// port cannot be rolled per boot.
pub const DEFAULT_PORT: u16 = 8419;

/// Env var overriding [`DEFAULT_PORT`]. `0` disables the surface entirely.
pub const PORT_ENV: &str = "BOSS_ATTACHMENT_PORT";

/// Largest request head the server accepts. A browser's `GET` with cookies and
/// `Accept-*` is well under this; anything larger is rejected.
const MAX_REQUEST_HEAD_BYTES: usize = 8 * 1024;

const CSP: &str = "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'";

/// What the engine needs to look up to render a page. Implemented over the
/// work database by `boss-engine-core`; kept as a trait here so this crate
/// never depends on the crate that consumes it.
pub trait EvidenceCatalog: Send + Sync + 'static {
    /// One attachment by id, including reclaimed tombstones.
    fn attachment(&self, attachment_id: &str) -> Option<WorkAttachment>;
    /// Every attachment for a work item, newest first, including tombstones.
    fn attachments_for_work_item(&self, work_item_id: &str) -> Vec<WorkAttachment>;
    /// Human-facing name of the work item, and its PR URL when one is bound.
    /// Both are cosmetic — the gallery renders without them.
    fn work_item_label(&self, work_item_id: &str) -> Option<WorkItemLabel>;
}

/// Cosmetic header material for a gallery page.
#[derive(Debug, Clone, Default)]
pub struct WorkItemLabel {
    pub name: String,
    pub pr_url: Option<String>,
}

#[derive(Clone)]
struct AppState {
    catalog: Arc<dyn EvidenceCatalog>,
    store: AttachmentStore,
}

/// Resolve the configured port. `None` when the surface is disabled.
pub fn configured_port() -> Option<u16> {
    match std::env::var(PORT_ENV) {
        Ok(raw) => match raw.trim().parse::<u16>() {
            Ok(0) => None,
            Ok(port) => Some(port),
            Err(_) => {
                tracing::warn!(
                    value = %raw,
                    "attachment evidence server: {PORT_ENV} is not a port number; using the default"
                );
                Some(DEFAULT_PORT)
            }
        },
        Err(_) => Some(DEFAULT_PORT),
    }
}

/// The origin links are minted against, e.g. `http://127.0.0.1:8419`.
pub fn base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// The loopback gallery URL for one work item.
pub fn gallery_url_for(port: u16, work_item_id: &str) -> String {
    format!("{}{}", base_url(port), attachment_gallery_path(work_item_id))
}

fn router(catalog: Arc<dyn EvidenceCatalog>, store: AttachmentStore) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/w/:work_item_id", get(gallery_handler))
        .route("/a/:attachment_id", get(image_handler))
        .fallback(not_found)
        .layer(middleware::from_fn(guard_and_headers))
        .with_state(AppState { catalog, store })
}

/// Whether `host` names loopback. The DNS-rebinding gate: a browser fetching
/// `http://evil.com:8419/…` that resolves to 127.0.0.1 still sends
/// `Host: evil.com:8419`, and is refused here.
fn host_is_loopback(host: Option<&str>) -> bool {
    let Some(host) = host else {
        // HTTP/1.1 requires Host. A request without one is not a browser
        // following a link, so it gets nothing.
        return false;
    };
    let hostname = host.rsplit_once(':').map(|(name, _)| name).unwrap_or(host);
    let hostname = hostname.trim_start_matches('[').trim_end_matches(']');
    matches!(hostname, "127.0.0.1" | "localhost" | "::1")
}

async fn guard_and_headers(req: Request, next: Next) -> Response {
    let mut response = if !matches!(*req.method(), Method::GET | Method::HEAD) {
        html_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method not allowed",
            "<p>This surface is read-only.</p>".to_owned(),
        )
    } else if !host_is_loopback(req.headers().get(header::HOST).and_then(|v| v.to_str().ok())) {
        html_response(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "<p>Boss evidence is served to loopback only. Open the link as \
             <code>127.0.0.1</code>.</p>"
                .to_owned(),
        )
    } else {
        next.run(req).await
    };

    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

fn html_response(status: StatusCode, title: &str, body: String) -> Response {
    (status, Html(page(title, body))).into_response()
}

async fn index_handler() -> Response {
    html_response(
        StatusCode::OK,
        "Boss evidence",
        "<h1>Boss evidence</h1>\
         <p class=\"sub\">Screenshots workers attached for their own verification and local inspection, served to loopback only.</p>\
         <p>There is no global index by design. Open a work item's gallery directly \
         (<code>/w/&lt;work-item-id&gt;</code>), or list \
         what is stored with <code>bossctl attachments list</code>.</p>"
            .to_owned(),
    )
}

async fn not_found() -> Response {
    html_response(
        StatusCode::NOT_FOUND,
        "Not found",
        "<p>No such evidence.</p>".to_owned(),
    )
}

async fn gallery_handler(State(state): State<AppState>, Path(work_item_id): Path<String>) -> Response {
    if !is_plausible_id(&work_item_id) {
        return not_found().await;
    }
    let attachments = state.catalog.attachments_for_work_item(&work_item_id);
    if attachments.is_empty() {
        return html_response(
            StatusCode::NOT_FOUND,
            "No evidence",
            format!(
                "<p>No attachments are stored for <code>{}</code>.</p>",
                escape(&work_item_id)
            ),
        );
    }
    let label = state.catalog.work_item_label(&work_item_id).unwrap_or_default();
    (StatusCode::OK, Html(gallery_page(&work_item_id, &label, &attachments))).into_response()
}

async fn image_handler(State(state): State<AppState>, Path(attachment_id): Path<String>) -> Response {
    if !is_plausible_id(&attachment_id) {
        return not_found().await;
    }
    let Some(attachment) = state.catalog.attachment(&attachment_id) else {
        return not_found().await;
    };
    if let Some(reclaimed_at) = attachment.reclaimed_at.as_deref() {
        return reclaimed_response(&attachment, reclaimed_at);
    }
    match state.store.read_blob(&attachment.content_digest, attachment.media_type) {
        Ok(Some(bytes)) => {
            let mut response = Response::new(Body::from(bytes));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(attachment.media_type.mime()),
            );
            response
        }
        // The row says the blob should be here and it is not. That is a
        // retention/store inconsistency, not a caller error, and saying so
        // beats a bare 404 that reads like a bad link.
        Ok(None) => html_response(
            StatusCode::GONE,
            "Evidence missing",
            "<p>This attachment's row exists but its bytes are gone from the store. \
             Run <code>bossctl attachments sweep</code> to reconcile.</p>"
                .to_owned(),
        ),
        Err(err) => {
            tracing::warn!(attachment_id, error = %format!("{err:#}"), "evidence server: failed to read blob");
            html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Read failed",
                "<p>The stored image could not be read.</p>".to_owned(),
            )
        }
    }
}

fn reclaimed_response(attachment: &WorkAttachment, reclaimed_at: &str) -> Response {
    html_response(
        StatusCode::GONE,
        "Evidence reclaimed",
        format!(
            "<p>This screenshot was captured by execution <code>{}</code> on {} and reclaimed \
             by retention on {}.</p><p>Retention is bounded on purpose; see \
             <code>BOSS_ATTACHMENT_RETENTION_DAYS</code>.</p>",
            escape(&attachment.execution_id),
            time_html(&attachment.created_at),
            time_html(reclaimed_at),
        ),
    )
}

/// Ids are engine-minted (`atc_…`, `task_…`); anything with a path separator
/// or `..` is not one, and rejecting the shape early keeps a traversal
/// attempt from ever reaching a lookup.
fn is_plausible_id(candidate: &str) -> bool {
    !candidate.is_empty()
        && candidate.len() <= 128
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

// ── Rendering ───────────────────────────────────────────────────────────────

fn escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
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

/// Epoch-seconds string → markup showing a friendly local time with the exact
/// instant on hover. Falls back to the (escaped) raw value rather than
/// inventing one when the column holds something unexpected.
fn time_html(raw: &str) -> String {
    let Ok(secs) = raw.parse::<i64>() else {
        return escape(raw);
    };
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    format!(
        "<span title=\"{}\">{}</span>",
        escape(&format_local_exact(secs)),
        escape(&format_local_friendly(secs, now)),
    )
}

fn human_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} kB", bytes.div_ceil(1024))
    }
}

const STYLE: &str = "\
:root{color-scheme:light dark}\
body{font:14px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;margin:0 auto;max-width:1100px;padding:2rem 1.25rem}\
h1{font-size:1.3rem;margin:0 0 .25rem}\
.sub{opacity:.7;margin:0 0 2rem}\
h2{font-size:1rem;margin:2rem 0 .25rem;border-top:1px solid rgba(128,128,128,.35);padding-top:1rem}\
figure{margin:1.25rem 0}\
figcaption{margin-top:.5rem}\
img{max-width:100%;height:auto;border:1px solid rgba(128,128,128,.35);border-radius:6px;display:block}\
code{font-size:.9em;opacity:.85}\
.meta{opacity:.65;font-size:.85em}";

fn page(title: &str, body: String) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{}</title><style>{STYLE}</style></head><body>{body}</body></html>",
        escape(title)
    )
}

fn gallery_page(work_item_id: &str, label: &WorkItemLabel, attachments: &[WorkAttachment]) -> String {
    let mut body = String::new();
    body.push_str(&format!(
        "<h1>{}</h1><p class=\"sub\">Evidence for <code>{}</code>",
        escape(if label.name.is_empty() {
            "Stored evidence"
        } else {
            &label.name
        }),
        escape(work_item_id),
    ));
    if let Some(pr_url) = label.pr_url.as_deref() {
        body.push_str(&format!(" · <a href=\"{}\">PR</a>", escape(pr_url)));
    }
    body.push_str("</p>");

    // Grouped by execution, newest run first — someone inspecting a revision
    // chain locally needs to know which run produced which image, and wants the latest at
    // the top. `attachments` arrives newest-first, so first-seen order is
    // already the order to render.
    let mut execution_order: Vec<&str> = Vec::new();
    for attachment in attachments {
        if !execution_order.contains(&attachment.execution_id.as_str()) {
            execution_order.push(&attachment.execution_id);
        }
    }

    for (index, execution_id) in execution_order.iter().enumerate() {
        let latest = if index == 0 { " · latest run" } else { "" };
        body.push_str(&format!("<h2>Run <code>{}</code>{latest}</h2>", escape(execution_id)));
        for attachment in attachments.iter().filter(|a| a.execution_id == **execution_id) {
            body.push_str(&figure(attachment));
        }
    }
    page("Stored evidence", body)
}

fn figure(attachment: &WorkAttachment) -> String {
    let caption = if attachment.caption.trim().is_empty() {
        attachment.source_name.clone()
    } else {
        attachment.caption.clone()
    };
    let meta = format!(
        "{}x{} · {} · {}",
        attachment.pixel_width,
        attachment.pixel_height,
        human_bytes(attachment.size_bytes),
        time_html(&attachment.created_at),
    );
    if attachment.is_reclaimed() {
        return format!(
            "<figure><figcaption>{}<br><span class=\"meta\">reclaimed by retention on {} — bytes \
             are gone, this row is the record that it existed</span></figcaption></figure>",
            escape(&caption),
            time_html(attachment.reclaimed_at.as_deref().unwrap_or("")),
        );
    }
    format!(
        "<figure><a href=\"{href}\"><img src=\"{href}\" alt=\"{alt}\" width=\"{w}\" height=\"{h}\"></a>\
         <figcaption>{caption}<br><span class=\"meta\">{meta}</span></figcaption></figure>",
        href = escape(&attachment_image_path(&attachment.id)),
        alt = escape(&caption),
        w = attachment.pixel_width,
        h = attachment.pixel_height,
        caption = escape(&caption),
        // Already markup: the parts are numbers and `time_html`'s escaped output.
        meta = meta,
    )
}

// ── Serving ─────────────────────────────────────────────────────────────────

/// Bind the evidence surface to loopback. `Err` when the port is taken (the
/// caller logs and carries on — a missing evidence surface must never stop the
/// engine booting).
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(("127.0.0.1", port)).await
}

/// Accept and answer requests on loopback until the listener closes.
pub async fn serve(listener: TcpListener, catalog: Arc<dyn EvidenceCatalog>, store: AttachmentStore) {
    let app = router(catalog, store);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                tracing::warn!(error = %err, "evidence server: accept failed");
                continue;
            }
        };
        let service = TowerToHyperService::new(app.clone());
        boss_task_scope::spawn(async move {
            let io = TokioIo::new(stream);
            if let Err(err) = http1::Builder::new()
                .max_buf_size(MAX_REQUEST_HEAD_BYTES)
                .serve_connection(io, service)
                .await
            {
                tracing::debug!(error = %err, "evidence server: connection error");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::png_bytes;
    use boss_protocol::AttachmentMediaType;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    struct FakeCatalog {
        attachments: Vec<WorkAttachment>,
    }

    impl EvidenceCatalog for FakeCatalog {
        fn attachment(&self, attachment_id: &str) -> Option<WorkAttachment> {
            self.attachments.iter().find(|a| a.id == attachment_id).cloned()
        }
        fn attachments_for_work_item(&self, work_item_id: &str) -> Vec<WorkAttachment> {
            self.attachments
                .iter()
                .filter(|a| a.work_item_id == work_item_id)
                .cloned()
                .collect()
        }
        fn work_item_label(&self, _work_item_id: &str) -> Option<WorkItemLabel> {
            Some(WorkItemLabel {
                name: "Wide table layout".to_owned(),
                pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
            })
        }
    }

    fn attachment(id: &str, execution_id: &str, digest: &str) -> WorkAttachment {
        WorkAttachment::builder()
            .id(id)
            .execution_id(execution_id)
            .work_item_id("task_1")
            .caption("after the fix")
            .content_digest(digest)
            .created_at("1700000000")
            .media_type(AttachmentMediaType::Png)
            .pixel_width(800)
            .pixel_height(600)
            .size_bytes(4096)
            .source_name("after.png")
            .build()
    }

    fn fixture() -> (tempfile::TempDir, AttachmentStore, FakeCatalog, String) {
        let tmp = tempfile::tempdir().unwrap();
        let store = AttachmentStore::at(tmp.path().join("attachments"));
        let bytes = png_bytes(800, 600);
        let digest = crate::store::digest_hex(&bytes);
        store.write_blob(&digest, AttachmentMediaType::Png, &bytes).unwrap();
        let catalog = FakeCatalog {
            attachments: vec![
                attachment("atc_new", "exec_2", &digest),
                attachment("atc_old", "exec_1", &digest),
            ],
        };
        (tmp, store, catalog, digest)
    }

    async fn spawn_server(catalog: FakeCatalog, store: AttachmentStore) -> u16 {
        let listener = bind(0).await.expect("loopback bind");
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve(listener, Arc::new(catalog), store));
        port
    }

    async fn send_raw(port: u16, request: &str) -> (String, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8_lossy(&response[..split]).into_owned(),
            response[split + 4..].to_vec(),
        )
    }

    async fn send(port: u16, method: &str, target: &str, host: Option<&str>) -> (String, Vec<u8>) {
        let host_line = host.map(|h| format!("Host: {h}\r\n")).unwrap_or_default();
        send_raw(port, &format!("{method} {target} HTTP/1.1\r\n{host_line}\r\n")).await
    }

    async fn get(port: u16, target: &str) -> (String, Vec<u8>) {
        let host = format!("127.0.0.1:{port}");
        send(port, "GET", target, Some(&host)).await
    }

    #[tokio::test]
    async fn serves_the_image_bytes_end_to_end() {
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;

        let (head, body) = get(port, "/a/atc_new").await;
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        let head_lower = head.to_ascii_lowercase();
        assert!(head_lower.contains("content-type: image/png"), "{head}");
        assert!(head_lower.contains("x-content-type-options: nosniff"), "{head}");
        assert!(head_lower.contains("cache-control: no-store"), "{head}");
        assert!(head_lower.contains("referrer-policy: no-referrer"), "{head}");
        assert!(head_lower.contains("content-security-policy:"), "{head}");
        assert!(
            !head_lower.contains("access-control-allow"),
            "cross-origin script must never be able to read evidence bytes: {head}"
        );
        assert_eq!(
            body,
            png_bytes(800, 600),
            "the bytes a browser receives are the bytes that were stored"
        );
    }

    #[tokio::test]
    async fn gallery_groups_by_execution_newest_first() {
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;

        let (head, body) = get(port, "/w/task_1").await;
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        let html = String::from_utf8(body).unwrap();

        let newest = html.find("exec_2").expect("newest run must be rendered");
        let oldest = html.find("exec_1").expect("older run must be rendered");
        assert!(newest < oldest, "newest run heads the page");
        assert!(html.contains("latest run"), "the newest run is labelled");
        assert!(html.contains("src=\"/a/atc_new\""), "images are linked by id");
        assert!(html.contains("Wide table layout"), "the work item name titles the page");
        assert!(html.contains("<span title="), "{html}");
        assert!(!html.contains("&lt;span"), "{html}");
    }

    #[tokio::test]
    async fn reclaimed_attachment_explains_itself_instead_of_404ing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = AttachmentStore::at(tmp.path().join("attachments"));
        let mut gone = attachment("atc_gone", "exec_1", "deadbeef");
        gone.reclaimed_at = Some("1700086400".to_owned());
        let port = spawn_server(
            FakeCatalog {
                attachments: vec![gone],
            },
            store,
        )
        .await;

        let (head, body) = get(port, "/a/atc_gone").await;
        assert!(head.starts_with("HTTP/1.1 410 Gone"), "{head}");
        let html = String::from_utf8(body).unwrap();
        assert!(html.contains("reclaimed by retention"), "{html}");
        assert!(html.contains("exec_1"), "says which run captured it: {html}");
    }

    #[tokio::test]
    async fn rejects_a_non_loopback_host_header() {
        // DNS rebinding: evil.com resolves to 127.0.0.1, but the browser
        // still sends the attacker's hostname.
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;

        let (head, _) = send(port, "GET", "/a/atc_new", Some("evil.example.com:8419")).await;
        assert!(head.starts_with("HTTP/1.1 403 Forbidden"), "{head}");
        assert!(
            head.to_ascii_lowercase().contains("x-content-type-options: nosniff"),
            "{head}"
        );

        let (hostless, _) = send(port, "GET", "/a/atc_new", None).await;
        assert!(hostless.starts_with("HTTP/1.1 403 Forbidden"), "{hostless}");
    }

    #[tokio::test]
    async fn rejects_writes_and_traversal() {
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;
        let host = format!("127.0.0.1:{port}");

        let (post, _) = send(port, "POST", "/a/atc_new", Some(&host)).await;
        assert!(post.starts_with("HTTP/1.1 405 Method Not Allowed"), "{post}");

        for path in ["/a/../../etc/passwd", "/a/%2e%2e%2fsecret", "/nope"] {
            let (head, _) = get(port, path).await;
            assert!(head.starts_with("HTTP/1.1 404 Not Found"), "{path}: {head}");
        }
    }

    #[tokio::test]
    async fn unknown_work_item_says_so() {
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;

        let (head, body) = get(port, "/w/task_absent").await;
        assert!(head.starts_with("HTTP/1.1 404 Not Found"), "{head}");
        assert!(String::from_utf8(body).unwrap().contains("task_absent"));
    }

    #[tokio::test]
    async fn query_strings_do_not_defeat_routing() {
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;

        let (head, _) = get(port, "/a/atc_new?v=2").await;
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    }

    #[tokio::test]
    async fn captions_and_names_are_escaped() {
        let tmp = tempfile::tempdir().unwrap();
        let store = AttachmentStore::at(tmp.path().join("attachments"));
        let mut hostile = attachment("atc_x", "exec_1", "aa");
        hostile.caption = "<script>alert(1)</script>".to_owned();
        let port = spawn_server(
            FakeCatalog {
                attachments: vec![hostile],
            },
            store,
        )
        .await;

        let (_, body) = get(port, "/w/task_1").await;
        let html = String::from_utf8(body).unwrap();
        assert!(!html.contains("<script>"), "worker-supplied text must be escaped");
        assert!(html.contains("&lt;script&gt;"));
    }

    #[tokio::test]
    async fn head_response_omits_the_body_but_keeps_the_length() {
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;
        let host = format!("127.0.0.1:{port}");
        let expected_len = png_bytes(800, 600).len();

        let (head, body) = send(port, "HEAD", "/a/atc_new", Some(&host)).await;
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {expected_len}")),
            "{head}"
        );
        assert!(body.is_empty(), "HEAD must not include a body");
    }

    #[tokio::test]
    async fn scope_shutdown_cancels_partial_request_connection_and_releases_catalog() {
        let (_tmp, store, catalog, _digest) = fixture();
        let catalog: Arc<dyn EvidenceCatalog> = Arc::new(catalog);
        let weak_catalog = Arc::downgrade(&catalog);
        let listener = bind(0).await.expect("loopback bind");
        let port = listener.local_addr().unwrap().port();

        boss_task_scope::run(async move {
            boss_task_scope::spawn(serve(listener, catalog, store));

            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream
                .write_all(b"GET /a/atc_new HTTP/1.1\r\nHost: 127.0.0.1")
                .await
                .unwrap();

            // Wait until the accept loop has spawned the connection task,
            // which holds a cloned Router (and therefore a strong Arc to the catalog).
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while weak_catalog.strong_count() < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("accepted connection should hold a catalog reference");

            boss_task_scope::shutdown().await;

            assert!(
                weak_catalog.upgrade().is_none(),
                "scope shutdown must cancel and drain open connections and release the catalog"
            );

            let mut buf = [0u8; 64];
            let read = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
                .await
                .expect("client read should finish promptly after scope shutdown");
            match read {
                Ok(0) => {}
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("expected connection close (EOF or reset) on scope shutdown, got {other:?}"),
            }
        })
        .await;
    }

    async fn read_response_lossy(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let _ = stream.write_all(request.as_bytes()).await;
        let mut response = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => response.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        String::from_utf8_lossy(&response).into_owned()
    }

    #[tokio::test]
    async fn enforces_request_head_size_limit_at_transport() {
        let (_tmp, store, catalog, _digest) = fixture();
        let port = spawn_server(catalog, store).await;
        let host = format!("127.0.0.1:{port}");

        // Ordinary request within the limit still succeeds.
        let (ok, _) = get(port, "/a/atc_new").await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");

        // Incomplete oversized head (no trailing CRLFCRLF).
        let incomplete = format!(
            "GET /a/atc_new HTTP/1.1\r\nHost: {host}\r\nX-Pad: {}",
            "a".repeat(MAX_REQUEST_HEAD_BYTES)
        );
        let incomplete_head = read_response_lossy(port, &incomplete).await;
        assert!(
            incomplete_head.starts_with("HTTP/1.1 431"),
            "oversized incomplete head should be rejected: {incomplete_head}"
        );

        // Complete oversized head padded with header optional whitespace.
        let ws_padded = format!(
            "GET /a/atc_new HTTP/1.1\r\nHost: {host}\r\nX-Pad:{}v\r\n\r\n",
            " ".repeat(MAX_REQUEST_HEAD_BYTES)
        );
        let ws_head = read_response_lossy(port, &ws_padded).await;
        assert!(
            ws_head.starts_with("HTTP/1.1 431"),
            "whitespace-padded oversized head should be rejected: {ws_head}"
        );
    }

    #[test]
    fn port_config_reads_the_env_override() {
        assert_eq!(base_url(8419), "http://127.0.0.1:8419");
        assert_eq!(gallery_url_for(8419, "task_1"), "http://127.0.0.1:8419/w/task_1");
    }
}
