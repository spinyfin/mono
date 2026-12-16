use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, atomic::AtomicU64};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, StatusCode};

use crate::{
    ClientConfig, RequestError, error, list,
    sigv4::{self, Signer},
    transfer::{self, Checksums, ObjectHead, Payload},
};

const METADATA_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Object {
    pub bytes: Vec<u8>,
    pub etag: String,
}
pub enum Condition<'a> {
    Absent,
    Matches(&'a str),
}
#[derive(Debug, PartialEq, Eq)]
pub enum PutResult {
    Written,
    Conflict,
}

/// The S3 operations R2 offers, as a trait so callers can substitute a fake.
pub trait Store {
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<Object>>>;
    fn head(&self, key: &str) -> impl Future<Output = Result<ObjectHead>>;
    fn put(
        &self,
        key: &str,
        payload: &Payload,
        sums: &Checksums,
        condition: Condition<'_>,
        cache: &str,
    ) -> impl Future<Output = Result<PutResult>>;
    /// Every object under `prefix`, with its size.
    fn list(&self, prefix: &str) -> impl Future<Output = Result<HashMap<String, u64>>>;
    fn delete(&self, key: &str) -> impl Future<Output = Result<()>>;
    /// Checks, without credentials, that `key` is served from the public origin.
    fn public_head(&self, key: &str, size: u64) -> impl Future<Output = Result<()>>;
}

pub struct Client {
    http: reqwest::Client,
    signer: Signer,
    config: ClientConfig,
}

impl Client {
    pub fn new(config: ClientConfig, access_key: String, secret_key: String) -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(20 * 60))
            .build()?;
        let signer = Signer {
            access_key,
            secret_key,
            region: config.region.clone(),
        };
        Ok(Self { http, signer, config })
    }

    fn request(
        &self,
        method: Method,
        key: &str,
        query: &str,
        mut headers: BTreeMap<String, String>,
    ) -> Result<reqwest::RequestBuilder> {
        let path = sigv4::encode(&format!("/{}/{}", self.config.bucket, key), true);
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.config.endpoint.trim_end_matches('/')))?;
        if !query.is_empty() {
            url.set_query(Some(query));
        }
        let host = url.host_str().context("R2 endpoint has no host")?;
        headers.insert(
            "host".into(),
            match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.into(),
            },
        );
        headers.insert("x-amz-date".into(), timestamp());
        headers
            .entry("x-amz-content-sha256".into())
            .or_insert_with(|| sigv4::hash(b""));
        let authorization = self.signer.authorization(method.as_str(), &path, query, &headers);
        let mut request = self.http.request(method, url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        Ok(request.header("authorization", authorization))
    }

    async fn simple(&self, method: Method, key: &str, query: &str, operation: &str) -> Result<reqwest::Response> {
        let headers = if method == Method::HEAD {
            BTreeMap::from([("x-amz-checksum-mode".into(), "ENABLED".into())])
        } else {
            BTreeMap::new()
        };
        transfer::send(
            self.request(method, key, query, headers)?.timeout(METADATA_TIMEOUT),
            None,
        )
        .await
        .with_context(|| format!("R2 {operation}"))
    }

    /// Passes a successful response through; otherwise names the operation,
    /// the status and the S3 error code and message. Headers, the signature
    /// and the rest of the error body are never included.
    async fn require_success(&self, response: reqwest::Response, operation: &str) -> Result<reqwest::Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let body = bounded(response, error::MAX_ERROR_BODY).await.unwrap_or_default();
        Err(RequestError::from_body(
            operation.into(),
            status,
            &body,
            &[&self.signer.access_key, &self.signer.secret_key],
        )
        .into())
    }
}

/// Names a conditional PUT without its ETag value.
fn put_operation(key: &str, condition: &Condition<'_>) -> String {
    match condition {
        Condition::Absent => format!("conditional PUT If-None-Match: * on {key}"),
        Condition::Matches(_) => format!("conditional PUT If-Match on {key}"),
    }
}

impl Store for Client {
    async fn get(&self, key: &str) -> Result<Option<Object>> {
        let operation = format!("GET {key}");
        let response = self.simple(Method::GET, key, "", &operation).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = self.require_success(response, &operation).await?;
        let etag = header(&response, "etag").context("R2 GET omitted ETag")?;
        Ok(Some(Object {
            etag,
            bytes: bounded_body(response).await?,
        }))
    }

    async fn head(&self, key: &str) -> Result<ObjectHead> {
        let operation = format!("HEAD {key} with x-amz-checksum-mode: ENABLED");
        let response = self.simple(Method::HEAD, key, "", &operation).await?;
        let response = self.require_success(response, &operation).await?;
        Ok(ObjectHead {
            size: size(&response)?,
            sha256: header(&response, "x-amz-checksum-sha256"),
            etag: header(&response, "etag"),
        })
    }

    async fn put(
        &self,
        key: &str,
        payload: &Payload,
        sums: &Checksums,
        condition: Condition<'_>,
        cache: &str,
    ) -> Result<PutResult> {
        ensure!(sums.size <= 5 * 1024 * 1024 * 1024, "object exceeds single-PUT limit");
        let operation = put_operation(key, &condition);
        // Exactly one integrity checksum: R2 rejects a PUT that carries both
        // Content-MD5 and an x-amz-checksum-* header with 400 InvalidRequest
        // ("You can only specify one non-default checksum at a time").
        // x-amz-content-sha256 is the SigV4 payload hash, not a checksum header.
        let mut headers = BTreeMap::from([
            ("content-length".into(), sums.size.to_string()),
            ("x-amz-content-sha256".into(), sums.sha256.clone()),
            ("x-amz-checksum-sha256".into(), sums.sha256_base64.clone()),
            ("cache-control".into(), cache.into()),
            (
                "content-type".into(),
                if key.ends_with(".json") {
                    "application/json"
                } else {
                    "application/octet-stream"
                }
                .into(),
            ),
        ]);
        match condition {
            Condition::Absent => headers.insert("if-none-match".into(), "*".into()),
            Condition::Matches(etag) => headers.insert("if-match".into(), etag.into()),
        };
        let progress = Arc::new(AtomicU64::new(0));
        let request = self
            .request(Method::PUT, key, "", headers)?
            .body(payload.body(progress.clone()).await?);
        let response = transfer::send(request, Some((progress, sums.size)))
            .await
            .with_context(|| format!("R2 {operation}"))?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(PutResult::Conflict);
        }
        self.require_success(response, &operation).await?;
        Ok(PutResult::Written)
    }

    async fn list(&self, prefix: &str) -> Result<HashMap<String, u64>> {
        let mut objects = HashMap::new();
        let mut token = String::new();
        let mut seen = HashSet::new();
        loop {
            let mut pairs = vec![("list-type", "2"), ("prefix", prefix), ("encoding-type", "url")];
            if !token.is_empty() {
                pairs.push(("continuation-token", &token));
            }
            let operation = format!("LIST prefix {prefix}");
            let response = self.simple(Method::GET, "", &sigv4::query(&pairs), &operation).await?;
            let response = self.require_success(response, &operation).await?;
            let xml = String::from_utf8(bounded_body(response).await?)?;
            let (page, next) = list::parse_list(&xml)?;
            objects.extend(page);
            match next {
                None => return Ok(objects),
                Some(next) => {
                    ensure!(seen.insert(next.clone()), "R2 LIST repeated continuation token");
                    token = next;
                }
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let operation = format!("DELETE {key}");
        let response = self.simple(Method::DELETE, key, "", &operation).await?;
        self.require_success(response, &operation).await.map(drop)
    }

    async fn public_head(&self, key: &str, expected: u64) -> Result<()> {
        let response = self
            .http
            .head(format!(
                "{}/{}",
                self.config.public_url.trim_end_matches('/'),
                sigv4::encode(key, true)
            ))
            .timeout(METADATA_TIMEOUT)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("R2 public HEAD {key} transport failed"))?;
        ensure!(
            response.status() == StatusCode::OK,
            "R2 public HEAD {key} failed: HTTP {}",
            response.status().as_u16()
        );
        let actual = size(&response).with_context(|| format!("R2 public HEAD {key}"))?;
        ensure!(
            actual == expected,
            "R2 public HEAD {key} returned {actual} bytes, expected {expected}"
        );
        Ok(())
    }
}

fn timestamp() -> String {
    let now: chrono::DateTime<chrono::Utc> = std::time::SystemTime::now().into();
    now.format("%Y%m%dT%H%M%SZ").to_string()
}

fn header(response: &reqwest::Response, name: &str) -> Option<String> {
    response.headers().get(name)?.to_str().ok().map(str::to_owned)
}
fn size(response: &reqwest::Response) -> Result<u64> {
    header(response, "content-length")
        .context("R2 HEAD omitted size")?
        .parse()
        .context("invalid R2 size")
}
async fn bounded_body(response: reqwest::Response) -> Result<Vec<u8>> {
    bounded(response, 4 * 1024 * 1024).await
}
async fn bounded(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("R2 response interrupted"))?
    {
        if bytes.len() + chunk.len() > limit {
            bail!("R2 response exceeds {} KiB", limit / 1024);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[tokio::test]
    async fn streams_single_put_and_exercises_s3_requests_and_public_head() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let file = tempfile::NamedTempFile::new().unwrap();
        let content = vec![73; 200_000];
        std::fs::write(file.path(), &content).unwrap();
        let payload = Payload::File(file.path().into());
        let sums = payload.checksums().unwrap();
        let expected = sums.clone();
        let server = std::thread::spawn(move || {
            let list = |truncated: bool, suffix: &str| {
                format!(
                    "<ListBucketResult><EncodingType>url</EncodingType><IsTruncated>{truncated}</IsTruncated>{suffix}</ListBucketResult>"
                )
            };
            let first = list(
                true,
                "<NextContinuationToken>abc+/=</NextContinuationToken><Contents><Key>app%2Ftest.zip</Key><Size>200000</Size></Contents>",
            );
            let second = list(false, "<Contents><Key>app%2Fother</Key><Size>4</Size></Contents>");
            for (index, (method, path, status, body)) in [
                ("PUT", "/bucket/app/test.zip", 200, ""),
                ("PUT", "/bucket/app/test.zip", 412, ""),
                ("HEAD", "/bucket/app/test.zip", 200, ""),
                ("GET", "/bucket/app/latest.json", 200, "{}"),
                (
                    "GET",
                    "/bucket/?encoding-type=url&list-type=2&prefix=app%2F",
                    200,
                    first.as_str(),
                ),
                (
                    "GET",
                    "/bucket/?continuation-token=abc%2B%2F%3D&encoding-type=url&list-type=2&prefix=app%2F",
                    200,
                    second.as_str(),
                ),
                ("HEAD", "/app/test.zip", 200, ""),
                ("DELETE", "/bucket/app/test.zip", 204, ""),
            ]
            .iter()
            .enumerate()
            {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, format!("{method} {path} HTTP/1.1\r\n"));
                let mut headers = HashMap::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.trim_end().split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                }
                if index == 6 {
                    assert!(!headers.contains_key("authorization"));
                } else {
                    assert!(headers["authorization"].starts_with("AWS4-HMAC-SHA256 Credential=test/"));
                }
                if *method == "PUT" {
                    assert!(!headers.contains_key("transfer-encoding"));
                    assert_eq!(headers["if-none-match"], "*");
                    // R2 accepts only one integrity checksum per PUT.
                    assert!(!headers.contains_key("content-md5"));
                    let checksums: Vec<_> = headers.keys().filter(|k| k.starts_with("x-amz-checksum-")).collect();
                    assert_eq!(checksums, ["x-amz-checksum-sha256"]);
                    assert_eq!(headers["x-amz-content-sha256"], expected.sha256);
                    assert_eq!(headers["x-amz-checksum-sha256"], expected.sha256_base64);
                    let mut uploaded = vec![0; headers["content-length"].parse().unwrap()];
                    reader.read_exact(&mut uploaded).unwrap();
                    assert_eq!(uploaded, content);
                }
                let length = if *method == "HEAD" {
                    expected.size as usize
                } else {
                    body.len()
                };
                let extra = if index == 2 {
                    format!("x-amz-checksum-sha256: {}\r\n", expected.sha256_base64)
                } else {
                    String::new()
                };
                write!(reader.get_mut(), "HTTP/1.1 {status} Test\r\nContent-Length: {length}\r\nETag: \"{}\"\r\n{extra}Connection: close\r\n\r\n{body}", expected.md5).unwrap();
            }
        });
        let client = Client::new(
            ClientConfig {
                endpoint: endpoint.clone(),
                bucket: "bucket".into(),
                region: "auto".into(),
                public_url: endpoint,
            },
            "test".into(),
            "test-secret".into(),
        )
        .unwrap();
        assert_eq!(
            client
                .put("app/test.zip", &payload, &sums, Condition::Absent, "immutable")
                .await
                .unwrap(),
            PutResult::Written
        );
        assert_eq!(
            client
                .put("app/test.zip", &payload, &sums, Condition::Absent, "immutable")
                .await
                .unwrap(),
            PutResult::Conflict
        );
        sums.verify(&client.head("app/test.zip").await.unwrap()).unwrap();
        assert_eq!(client.get("app/latest.json").await.unwrap().unwrap().bytes, b"{}");
        let objects = client.list("app/").await.unwrap();
        assert_eq!(objects.get("app/test.zip"), Some(&sums.size));
        assert_eq!(objects.get("app/other"), Some(&4));
        client.public_head("app/test.zip", sums.size).await.unwrap();
        client.delete("app/test.zip").await.unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn failed_requests_name_the_operation_and_s3_error_without_secrets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InvalidRequest</Code><Message>You can only specify one non-default checksum at a time.</Message><AWSAccessKeyId>test-access</AWSAccessKeyId><StringToSign>AWS4-HMAC-SHA256 scope</StringToSign></Error>";
            let mut authorizations = Vec::new();
            for status in [400, 400, 412] {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if let Some(value) = line.strip_prefix("authorization:") {
                        authorizations.push(value.trim().to_string());
                    }
                }
                let mut uploaded = vec![0; length];
                reader.read_exact(&mut uploaded).unwrap();
                let body = if status == 400 { body } else { "" };
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            authorizations
        });
        let client = Client::new(
            ClientConfig {
                endpoint: endpoint.clone(),
                bucket: "bucket".into(),
                region: "auto".into(),
                public_url: endpoint,
            },
            "test-access".into(),
            "test-secret".into(),
        )
        .unwrap();
        let payload = Payload::Bytes(b"preflight".to_vec());
        let sums = payload.checksums().unwrap();
        let absent = client
            .put("boss/preflight/1", &payload, &sums, Condition::Absent, "no-store")
            .await
            .unwrap_err();
        let matches = client
            .put(
                "boss/preflight/1",
                &payload,
                &sums,
                Condition::Matches("\"etag\""),
                "no-store",
            )
            .await
            .unwrap_err();
        assert_eq!(
            client
                .put(
                    "boss/preflight/1",
                    &payload,
                    &sums,
                    Condition::Matches("\"etag\""),
                    "no-store"
                )
                .await
                .unwrap(),
            PutResult::Conflict
        );
        let authorizations = server.join().unwrap();
        assert_eq!(
            format!("{absent:#}"),
            "R2 conditional PUT If-None-Match: * on boss/preflight/1 failed: HTTP 400 InvalidRequest: You can only specify one non-default checksum at a time."
        );
        assert_eq!(
            absent.downcast_ref::<RequestError>().unwrap().code.as_deref(),
            Some("InvalidRequest")
        );
        assert!(
            format!("{matches:#}")
                .starts_with("R2 conditional PUT If-Match on boss/preflight/1 failed: HTTP 400 InvalidRequest")
        );
        let signature = authorizations[0].rsplit_once("Signature=").unwrap().1;
        for error in [&absent, &matches] {
            let text = format!("{error:#} {error:?}");
            for leaked in [
                "test-access",
                "test-secret",
                "StringToSign",
                "etag",
                "AWS4-HMAC-SHA256",
                signature,
            ] {
                assert!(!text.contains(leaked), "{leaked} leaked into {text}");
            }
        }
    }
}
