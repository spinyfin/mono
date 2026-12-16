use anyhow::{Context, Result, ensure};

/// Where a bucket lives and where its objects are publicly served from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub public_url: String,
}

impl ClientConfig {
    /// Rejects settings that could send signed requests somewhere unintended.
    /// [`crate::Client::new`] does not call this, so tests can use a local server.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.region == "auto", "R2 region must be auto");
        ensure!(
            !self.bucket.is_empty()
                && self
                    .bucket
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid R2 bucket"
        );
        for value in [&self.endpoint, &self.public_url] {
            let url = reqwest::Url::parse(value).context("R2 endpoint or public_url is not a valid URL")?;
            ensure!(
                url.scheme() == "https"
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path() == "/",
                "R2 URLs must be HTTPS origins without credentials, paths or query strings"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_accepts_https_origins_only() {
        let valid = ClientConfig {
            endpoint: "https://account.r2.cloudflarestorage.com".into(),
            bucket: "downloads-1".into(),
            region: "auto".into(),
            public_url: "https://downloads.example.com".into(),
        };
        valid.validate().unwrap();
        for url in [
            "",
            "http://example.com",
            "https://user:secret@example.com",
            "https://example.com/path",
            "https://example.com/?query",
            "https://example.com/#fragment",
        ] {
            let mut invalid = valid.clone();
            invalid.endpoint = url.into();
            assert!(invalid.validate().is_err(), "{url}");
            let mut invalid = valid.clone();
            invalid.public_url = url.into();
            assert!(invalid.validate().is_err(), "{url}");
        }
        for (bucket, region) in [("", "auto"), ("Upper", "auto"), ("a/b", "auto"), ("ok", "us-east-1")] {
            let mut invalid = valid.clone();
            invalid.bucket = bucket.into();
            invalid.region = region.into();
            assert!(invalid.validate().is_err(), "{bucket} {region}");
        }
    }
}
