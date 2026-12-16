//! Stateful S3 fake: verifies checksums and conditions and records publication order.
use anyhow::{Result, bail, ensure};
use r2_client::{Checksums, Condition, Object, ObjectHead, Payload, PutResult, RequestError, Store};
use std::{cell::RefCell, collections::HashMap};

#[derive(Default)]
pub(super) struct FakeStore {
    pub objects: RefCell<HashMap<String, Vec<u8>>>,
    pub events: RefCell<Vec<String>>,
    pub fail: Option<&'static str>,
    pub broken_probe: Option<&'static str>,
}
impl FakeStore {
    fn event(&self, op: &str, key: &str) -> Result<()> {
        self.events.borrow_mut().push(format!("{op} {key}"));
        ensure!(self.fail != Some(op), "injected {op} failure");
        Ok(())
    }
    pub fn manifest_written(&self) -> bool {
        self.events.borrow().iter().any(|e| e == "put boss/latest.json")
    }
}
impl Store for FakeStore {
    async fn get(&self, key: &str) -> Result<Option<Object>> {
        self.event("get", key)?;
        if self.fail == Some("hang") {
            std::future::pending::<()>().await;
        }
        Ok(self.objects.borrow().get(key).map(|bytes| Object {
            bytes: if self.broken_probe == Some("get") {
                vec![]
            } else {
                bytes.clone()
            },
            etag: Payload::Bytes(bytes.clone()).checksums().unwrap().md5,
        }))
    }
    async fn head(&self, key: &str) -> Result<ObjectHead> {
        self.event("head", key)?;
        let objects = self.objects.borrow();
        let bytes = objects.get(key).ok_or_else(|| anyhow::anyhow!("missing"))?;
        let sums = Payload::Bytes(bytes.clone()).checksums()?;
        Ok(ObjectHead {
            size: sums.size,
            sha256: Some(if self.fail == Some("verify") {
                "wrong".into()
            } else {
                sums.sha256_base64
            }),
            etag: None,
        })
    }
    async fn put(
        &self,
        key: &str,
        payload: &Payload,
        sums: &Checksums,
        condition: Condition<'_>,
        _: &str,
    ) -> Result<PutResult> {
        self.event("put", key)?;
        if self.fail == Some("slow_put") {
            tokio::time::sleep(std::time::Duration::from_secs(250)).await;
            bail!("slow upload");
        }
        let actual = payload.checksums()?;
        if self.broken_probe != Some("checksum") && actual.sha256_base64 != sums.sha256_base64 {
            return Err(RequestError {
                operation: format!("PUT {key}"),
                status: 400,
                code: Some("BadDigest".into()),
                message: None,
            }
            .into());
        }
        let mut objects = self.objects.borrow_mut();
        let exists = objects.get(key);
        let matches = match condition {
            Condition::Absent => exists.is_none() || self.broken_probe == Some("absent"),
            Condition::Matches(etag) => {
                self.broken_probe == Some("matches")
                    || exists.is_some_and(|b| Payload::Bytes(b.clone()).checksums().unwrap().md5 == etag)
            }
        };
        if !matches {
            return Ok(PutResult::Conflict);
        }
        let bytes = match payload {
            Payload::Bytes(bytes) => bytes.clone(),
            Payload::File(path) => std::fs::read(path)?,
        };
        objects.insert(key.into(), bytes);
        Ok(PutResult::Written)
    }
    async fn list(&self, prefix: &str) -> Result<HashMap<String, u64>> {
        self.event("list", prefix)?;
        Ok(self
            .objects
            .borrow()
            .iter()
            .filter(|(key, _)| key.starts_with(prefix) && self.broken_probe != Some("list"))
            .map(|(key, bytes)| (key.clone(), bytes.len() as u64))
            .collect())
    }
    async fn public_head(&self, key: &str, size: u64) -> Result<()> {
        self.event("public", key)?;
        ensure!(
            self.objects.borrow().get(key).map(|b| b.len() as u64) == Some(size),
            "public object missing"
        );
        Ok(())
    }
    async fn delete(&self, key: &str) -> Result<()> {
        self.event("delete", key)?;
        self.objects.borrow_mut().remove(key);
        Ok(())
    }
}
