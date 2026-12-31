use super::*;
use std::fs::File;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn config() -> UploadConfig {
    UploadConfig {
        connect_timeout: Duration::from_secs(2),
        overall_timeout: Some(Duration::from_secs(5)),
        progress_interval: Duration::from_millis(25),
        low_speed_window: Duration::from_millis(200),
        min_bytes_per_second: 1_000_000,
        average_rate_grace: None,
        response_timeout: Duration::from_millis(200),
    }
}

async fn server<F, Fut>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: FnOnce(TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        handler(stream).await;
    });
    (format!("http://{address}/assets?name=a%20b.zip"), task)
}

async fn headers(stream: &mut TcpStream) -> String {
    let mut data = Vec::new();
    while !data.ends_with(b"\r\n\r\n") {
        data.push(stream.read_u8().await.expect("request headers"));
    }
    String::from_utf8(data).expect("headers utf8")
}

fn request(url: String, path: PathBuf) -> UploadRequest {
    UploadRequest {
        url,
        source: path,
        auth_token: "test-token".to_owned(),
        config: config(),
    }
}

#[tokio::test]
async fn streams_exact_bytes_and_headers_without_waiting_for_unused_response_body() {
    let payload: Vec<_> = (0..256 * 1024).map(|value| (value % 251) as u8).collect();
    let expected = payload.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (url, task) = server(move |mut stream| async move {
        let head = headers(&mut stream).await;
        let mut bytes = vec![0; expected.len()];
        stream.read_exact(&mut bytes).await.expect("body");
        tx.send((head, bytes)).expect("observed request");
        stream
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 100\r\n\r\n")
            .await
            .expect("response");
        tokio::time::sleep(Duration::from_secs(10)).await;
    })
    .await;
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("asset");
    std::fs::write(&path, &payload).expect("asset");
    transfer(&request(url, path))
        .await
        .expect("upload confirmed by response headers");
    let (head, bytes) = rx.await.expect("observed request");
    let head = head.to_lowercase();
    assert!(head.starts_with("post /assets?name=a%20b.zip http/1.1\r\n"), "{head}");
    assert!(head.contains("authorization: bearer test-token\r\n"));
    assert!(head.contains("content-length: 262144\r\n"));
    assert!(head.contains("content-type: application/octet-stream\r\n"));
    assert!(!head.contains("transfer-encoding"));
    assert_eq!(bytes, payload);
    task.abort();
}

#[tokio::test]
async fn http_errors_and_redirects_are_returned_without_replaying_the_post() {
    for status in [
        "403 Forbidden",
        "422 Unprocessable Entity",
        "502 Bad Gateway",
        "307 Temporary Redirect",
    ] {
        let (url, task) = server(move |mut stream| async move {
            headers(&mut stream).await;
            let mut body = [0; 4];
            stream.read_exact(&mut body).await.expect("body");
            let reply = format!("HTTP/1.1 {status}\r\nLocation: http://127.0.0.1:1/other\r\nContent-Length: 0\r\n\r\n");
            stream.write_all(reply.as_bytes()).await.expect("response");
        })
        .await;
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("asset");
        std::fs::write(&path, b"body").expect("asset");
        let error = transfer(&request(url, path)).await.expect_err("non-201 response");
        assert!(error.contains(&format!("HTTP {status}")), "{error}");
        assert!(!error.contains("test-token"));
        task.await.expect("server");
    }
}

#[tokio::test]
async fn reports_stall_waiting_for_confirmation_after_sending_all_bytes() {
    let (url, task) = server(|mut stream| async move {
        headers(&mut stream).await;
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes).await.expect("body");
        tokio::time::sleep(Duration::from_secs(10)).await;
    })
    .await;
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("asset");
    std::fs::write(&path, b"body").expect("asset");
    let error = transfer(&request(url, path)).await.expect_err("missing confirmation");
    assert!(error.contains("stalled: awaiting server response"), "{error}");
    task.abort();
}

async fn blocked_body(config: UploadConfig) -> String {
    let (url, task) = server(|mut stream| async move {
        headers(&mut stream).await;
        // More data than both sockets can buffer: transport backpressure
        // must stop reading the file rather than counting the whole asset.
        tokio::time::sleep(Duration::from_secs(10)).await;
    })
    .await;
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("asset");
    File::create(&path)
        .expect("asset")
        .set_len(64 * 1024 * 1024)
        .expect("size");
    let mut request = request(url, path);
    request.config = config;
    let error = transfer(&request).await.expect_err("server never consumes body");
    task.abort();
    error
}

#[tokio::test]
async fn socket_backpressure_stalls_before_the_overall_deadline() {
    let error = blocked_body(UploadConfig {
        min_bytes_per_second: 0,
        ..config()
    })
    .await;
    assert!(error.contains("stalled: sending body"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn fast_initial_burst_does_not_hide_a_progressing_slow_body() {
    let request = request("http://example.test/asset".to_owned(), PathBuf::new());
    let burst = 1024 * 1024;
    let sent = AtomicU64::new(burst);
    // Drive transport progress directly: a non-reading TCP peer can trigger
    // either the speed floor or the inactivity deadline, depending on when
    // the OS buffers fill. Here bytes keep moving throughout each window.
    let error = async {
        let send = async {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                sent.fetch_add(64, Ordering::Relaxed);
            }
        };
        observe::<()>(
            &request.url,
            &request.config,
            &sent,
            64 * 1024 * 1024,
            Instant::now(),
            send,
        )
        .await
        .expect_err("slow ongoing progress must reconnect")
    }
    .await;
    assert!(error.contains("slow upload:"), "{error}");
    assert!(sent.load(Ordering::Relaxed) > burst);
}

/// Runs `observe` with an average-rate floor over a body that sends `burst`
/// bytes at once, then trickles far below the floor for `trickle`.
async fn average_floor_after_trickle(burst: u64, trickle: Duration) -> Result<(), String> {
    let mut request = request("http://example.test/asset".to_owned(), PathBuf::new());
    request.config.low_speed_window = Duration::from_millis(300);
    request.config.average_rate_grace = Some(Duration::from_millis(600));
    let total = 64 * 1024 * 1024;
    let sent = AtomicU64::new(burst);
    async {
        let send = async {
            let started = Instant::now();
            while started.elapsed() < trickle {
                tokio::time::sleep(Duration::from_millis(20)).await;
                sent.fetch_add(64, Ordering::Relaxed);
            }
            sent.store(total, Ordering::Relaxed);
            Ok(())
        };
        observe(&request.url, &request.config, &sent, total, Instant::now(), send).await
    }
    .await
}

#[tokio::test(start_paused = true)]
async fn average_floor_tolerates_a_brief_dip() {
    // The burst keeps the average above the floor through several slow windows.
    average_floor_after_trickle(16 * 1024 * 1024, Duration::from_millis(1200))
        .await
        .expect("dip is tolerated");
}

#[tokio::test(start_paused = true)]
async fn average_floor_ends_a_sustained_trickle() {
    let error = average_floor_after_trickle(256 * 1024, Duration::from_secs(30))
        .await
        .expect_err("trickle is bounded");
    assert!(error.contains("slow upload:"), "{error}");
}

#[tokio::test]
async fn overall_deadline_still_bounds_a_transfer() {
    let error = blocked_body(UploadConfig {
        overall_timeout: Some(Duration::from_millis(100)),
        low_speed_window: Duration::from_secs(2),
        ..config()
    })
    .await;
    assert!(error.contains("deadline") || error.contains("timed out"), "{error}");
}

#[test]
fn invalid_progress_interval_fails_before_opening_the_file() {
    let mut request = request("http://127.0.0.1:1".to_owned(), PathBuf::from("missing"));
    request.config.progress_interval = Duration::ZERO;
    assert!(
        upload_once(&request)
            .expect_err("invalid config")
            .contains("must be positive")
    );
}

#[tokio::test]
async fn progress_only_upload_keeps_a_paced_connection_across_windows() {
    let (url, task) = server(|mut stream| async move {
        headers(&mut stream).await;
        let mut chunk = [0; 64 * 1024];
        for _ in 0..256 {
            stream.read_exact(&mut chunk).await.expect("body chunk");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stream
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("response");
    })
    .await;
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("asset");
    File::create(&path)
        .expect("asset")
        .set_len(16 * 1024 * 1024)
        .expect("size");
    let mut request = request(url, path);
    request.config.overall_timeout = None;
    request.config.min_bytes_per_second = 0;
    // The transport can enqueue the tail before the paced server reads it.
    // Give that separate phase time to drain; the body window stays 200ms.
    request.config.response_timeout = Duration::from_secs(1);
    transfer(&request)
        .await
        .expect("progressing upload completes across windows");
    task.await.expect("server");
}

#[tokio::test]
async fn progress_only_upload_still_aborts_a_dead_connection() {
    let error = blocked_body(UploadConfig {
        overall_timeout: None,
        min_bytes_per_second: 0,
        ..config()
    })
    .await;
    assert!(error.contains("stalled: sending body"), "{error}");
}
