use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, atomic::AtomicU64};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, StatusCode};

use super::{
    R2Config,
    sigv4::{self, Signer},
    transfer::{self, Checksums, ObjectHead, Payload},
};

const METADATA_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Object {
    pub bytes: Vec<u8>,
    pub etag: String,
}
pub(super) enum Condition<'a> {
    Absent,
    Matches(&'a str),
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PutResult {
    Written,
    Conflict,
}

pub(super) trait Store {
    async fn get(&self, key: &str) -> Result<Option<Object>>;
    async fn head(&self, key: &str) -> Result<ObjectHead>;
    async fn put(
        &self,
        key: &str,
        payload: &Payload,
        sums: &Checksums,
        condition: Condition<'_>,
        cache: &str,
    ) -> Result<PutResult>;
    async fn list(&self) -> Result<HashMap<String, u64>>;
    async fn delete(&self, key: &str) -> Result<()>;
    async fn public_head(&self, key: &str, size: u64) -> Result<()>;
}

pub(super) struct Client {
    http: reqwest::Client,
    signer: Signer,
    config: R2Config,
}

impl Client {
    pub fn from_env(config: R2Config) -> Result<Self> {
        let secret = |name| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .with_context(|| format!("missing {name}"))
        };
        Self::new(
            config,
            secret("BOSS_R2_ACCESS_KEY_ID")?,
            secret("BOSS_R2_SECRET_ACCESS_KEY")?,
        )
    }

    fn new(config: R2Config, access_key: String, secret_key: String) -> Result<Self> {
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
        headers.insert("x-amz-date".into(), super::now().format("%Y%m%dT%H%M%SZ").to_string());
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

    async fn simple(&self, method: Method, key: &str, query: &str) -> Result<reqwest::Response> {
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
    }
}

impl Store for Client {
    async fn get(&self, key: &str) -> Result<Option<Object>> {
        let response = self.simple(Method::GET, key, "").await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        require_success(&response)?;
        let etag = header(&response, "etag").context("R2 GET omitted ETag")?;
        Ok(Some(Object {
            etag,
            bytes: bounded_body(response).await?,
        }))
    }

    async fn head(&self, key: &str) -> Result<ObjectHead> {
        let response = self.simple(Method::HEAD, key, "").await?;
        require_success(&response)?;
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
        let mut headers = BTreeMap::from([
            ("content-length".into(), sums.size.to_string()),
            ("content-md5".into(), sums.md5_base64.clone()),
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
        let response = transfer::send(request, Some((progress, sums.size))).await?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(PutResult::Conflict);
        }
        require_success(&response)?;
        Ok(PutResult::Written)
    }

    async fn list(&self) -> Result<HashMap<String, u64>> {
        let mut objects = HashMap::new();
        let mut token = String::new();
        let mut seen = HashSet::new();
        loop {
            let mut pairs = vec![("list-type", "2"), ("prefix", "boss/"), ("encoding-type", "url")];
            if !token.is_empty() {
                pairs.push(("continuation-token", &token));
            }
            let response = self.simple(Method::GET, "", &sigv4::query(&pairs)).await?;
            require_success(&response)?;
            let xml = String::from_utf8(bounded_body(response).await?)?;
            let (page, next) = super::retention::parse_list(&xml)?;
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
        require_success(&self.simple(Method::DELETE, key, "").await?)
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
            .map_err(|_| anyhow::anyhow!("R2 public HEAD transport failed"))?;
        ensure!(
            response.status() == StatusCode::OK && size(&response)? == expected,
            "public R2 object unavailable or wrong size"
        );
        Ok(())
    }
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
fn require_success(response: &reqwest::Response) -> Result<()> {
    // Do not include headers or server error bodies: signature errors can echo credentials.
    ensure!(
        response.status().is_success(),
        "R2 request failed: HTTP {}",
        response.status().as_u16()
    );
    Ok(())
}
async fn bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("R2 response interrupted"))?
    {
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            bail!("R2 metadata response exceeds 4 MiB");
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
                "<NextContinuationToken>abc+/=</NextContinuationToken><Contents><Key>boss%2Ftest.zip</Key><Size>200000</Size></Contents>",
            );
            let second = list(false, "<Contents><Key>boss%2Fother</Key><Size>4</Size></Contents>");
            for (index, (method, path, status, body)) in [
                ("PUT", "/bucket/boss/test.zip", 200, ""),
                ("PUT", "/bucket/boss/test.zip", 412, ""),
                ("HEAD", "/bucket/boss/test.zip", 200, ""),
                ("GET", "/bucket/boss/latest.json", 200, "{}"),
                (
                    "GET",
                    "/bucket/?encoding-type=url&list-type=2&prefix=boss%2F",
                    200,
                    first.as_str(),
                ),
                (
                    "GET",
                    "/bucket/?continuation-token=abc%2B%2F%3D&encoding-type=url&list-type=2&prefix=boss%2F",
                    200,
                    second.as_str(),
                ),
                ("HEAD", "/boss/test.zip", 200, ""),
                ("DELETE", "/bucket/boss/test.zip", 204, ""),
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
                    assert_eq!(headers["content-md5"], expected.md5_base64);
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
            R2Config {
                endpoint: endpoint.clone(),
                bucket: "bucket".into(),
                region: "auto".into(),
                public_url: endpoint,
                keep: 20,
            },
            "test".into(),
            "test-secret".into(),
        )
        .unwrap();
        assert_eq!(
            client
                .put("boss/test.zip", &payload, &sums, Condition::Absent, "immutable")
                .await
                .unwrap(),
            PutResult::Written
        );
        assert_eq!(
            client
                .put("boss/test.zip", &payload, &sums, Condition::Absent, "immutable")
                .await
                .unwrap(),
            PutResult::Conflict
        );
        sums.verify(&client.head("boss/test.zip").await.unwrap()).unwrap();
        assert_eq!(client.get("boss/latest.json").await.unwrap().unwrap().bytes, b"{}");
        let objects = client.list().await.unwrap();
        assert_eq!(objects.get("boss/test.zip"), Some(&sums.size));
        assert_eq!(objects.get("boss/other"), Some(&4));
        client.public_head("boss/test.zip", sums.size).await.unwrap();
        client.delete("boss/test.zip").await.unwrap();
        server.join().unwrap();
    }
}
