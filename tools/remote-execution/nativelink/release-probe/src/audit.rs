//! Read-only correlation of CAS availability and complete ByteStream reads.
//! The retained TSV manifest starts with hash and uncompressed size; additional
//! columns can retain backing-file path, size and timestamps from the hub.
use crate::{Error, wire};
use sha2::{Digest as _, Sha256};
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tonic::codegen::http::uri::PathAndQuery;

/// Snapshot the physical files in explicitly selected filesystem-store content
/// directories. NativeLink's final filename component is an entry counter, not
/// a compression identifier. The logical size precedes it even for zstd files.
pub fn manifest(directories: &[String]) -> Result<(), Error> {
    let mut paths = Vec::new();
    for directory in directories {
        for entry in std::fs::read_dir(std::path::Path::new(directory).join("d2"))? {
            paths.push(entry?.path());
        }
    }
    paths.sort();
    if paths.is_empty() {
        return Err("CAS content directories are empty".into());
    }
    for path in paths {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("non-UTF8 CAS filename")?;
        let mut parts = name.rsplitn(3, '-');
        let _: u64 = parts.next().ok_or("missing entry counter")?.parse()?;
        let size = parts.next().ok_or("missing logical size")?;
        let hash = parts.next().ok_or("missing digest hash")?;
        let digest = parse_digest(&format!("{hash}\t{size}"))?;
        let display = path.to_str().ok_or("non-UTF8 backing path")?;
        if display.contains(['\t', '\n', '\r']) {
            return Err("backing path cannot be represented in TSV".into());
        }
        let mut file = std::fs::File::open(&path)?;
        let before = file.metadata()?;
        let mut physical_hash = Sha256::new();
        let mut buffer = [0_u8; 65536];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            physical_hash.update(&buffer[..count]);
        }
        let after = path.metadata()?;
        if before.len() != after.len() || before.modified()? != after.modified()? {
            return Err(format!("backing file changed while taking manifest: {display}").into());
        }
        println!(
            "{}\t{}\t{}\t{}\t{}\t{:x}",
            digest.hash,
            digest.size_bytes,
            display,
            before.len(),
            before.modified()?.duration_since(UNIX_EPOCH)?.as_nanos(),
            physical_hash.finalize()
        );
    }
    Ok(())
}

fn parse_digest(line: &str) -> Result<wire::Digest, Error> {
    let mut columns = line.split('\t');
    let hash = columns.next().ok_or("missing hash")?;
    let size_bytes: i64 = columns.next().ok_or("missing size")?.parse()?;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || size_bytes < 0 {
        return Err("expected SHA256 hash and nonnegative uncompressed size".into());
    }
    Ok(wire::Digest {
        hash: hash.to_ascii_lowercase(),
        size_bytes,
    })
}

fn verify(digest: &wire::Digest, bytes: i64, hash: Sha256) -> Result<(), Error> {
    let actual = format!("{:x}", hash.finalize());
    if bytes != digest.size_bytes || actual != digest.hash {
        return Err(format!("read content mismatch: bytes={bytes} sha256={actual}").into());
    }
    Ok(())
}

pub async fn run(endpoint: &str, manifest: &str) -> Result<(), Error> {
    // Validate the entire input before issuing requests. Never upload, repair,
    // remove or retry a blob: an audit must preserve the state under test.
    let input = std::fs::read_to_string(manifest)?;
    let rows = input
        .lines()
        .map(|line| Ok((line, parse_digest(line)?)))
        .collect::<Result<Vec<_>, Error>>()?;
    if rows.is_empty() {
        return Err("CAS audit manifest is empty".into());
    }
    let channel = tonic::transport::Endpoint::from_shared(endpoint.to_owned())?
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .connect()
        .await?;
    let mut failures = 0;
    // Bound parallel reads; each digest still has its own availability/read
    // sequence and timestamps. No writes or repair operations run here.
    for batch in rows.chunks(16) {
        let mut tasks = tokio::task::JoinSet::new();
        for (row, digest) in batch {
            let row = (*row).to_owned();
            let digest = digest.clone();
            let client = tonic::client::Grpc::new(channel.clone());
            tasks.spawn(async move { audit_digest(client, &row, &digest).await });
        }
        while let Some(result) = tasks.join_next().await {
            failures += usize::from(!result??);
        }
    }
    eprintln!("CAS audit: {} digests, {failures} failures", rows.len());
    if failures > 0 {
        return Err("CAS availability/read audit failed".into());
    }
    Ok(())
}

async fn audit_digest(
    mut client: tonic::client::Grpc<tonic::transport::Channel>,
    row: &str,
    digest: &wire::Digest,
) -> Result<bool, Error> {
    let start = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    client.ready().await?;
    let response: tonic::Response<wire::Missing> = client
        .unary(
            tonic::Request::new(wire::FindMissing {
                blob_digests: vec![digest.clone()],
                digest_function: 1,
            }),
            PathAndQuery::from_static("/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs"),
            tonic::codec::ProstCodec::default(),
        )
        .await?;
    let missing = response.into_inner().missing_blob_digests;
    let availability = if missing.is_empty() { "available" } else { "missing" };
    // Read even when availability reports missing, retaining the distinction
    // between a cold miss and an advertised blob that cannot be read.
    // Hash incrementally so large blobs stay bounded.
    client.ready().await?;
    let read: Result<tonic::Response<tonic::Streaming<wire::ReadResponse>>, _> = client
        .server_streaming(
            tonic::Request::new(wire::Read {
                resource_name: format!("blobs/{}/{}", digest.hash, digest.size_bytes),
            }),
            PathAndQuery::from_static("/google.bytestream.ByteStream/Read"),
            tonic::codec::ProstCodec::default(),
        )
        .await;
    let result = async {
        let mut stream = read?.into_inner();
        let mut bytes = 0_i64;
        let mut hash = Sha256::new();
        while let Some(part) = stream.message().await? {
            bytes += i64::try_from(part.data.len())?;
            hash.update(&part.data);
        }
        verify(digest, bytes, hash)
    }
    .await;
    let finish = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    match result {
        Ok(()) => {
            println!("{start}\t{availability}/read-ok\t{row}\tfinish_ms={finish}");
            Ok(missing.is_empty())
        }
        Err(error) => {
            println!("{start}\t{availability}/read-failed\t{row}\tfinish_ms={finish}\t{error:?}");
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_reads_backing_files_with_arbitrary_entry_counters() {
        let root = std::env::temp_dir().join(format!("cas-manifest-{}", std::process::id()));
        let files = root.join("d2");
        std::fs::create_dir_all(&files).unwrap();
        let path = files.join(format!("{}-4096-1255", "ab".repeat(32)));
        std::fs::write(&path, b"compressed backing bytes").unwrap();
        let directories = [root.to_str().unwrap().to_owned()];
        assert!(manifest(&directories).is_ok());
        std::fs::rename(&path, files.join("invalid-digest-name")).unwrap();
        assert!(manifest(&directories).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn availability_alone_cannot_validate_content() {
        let bytes = b"persisted CAS input";
        let digest = wire::Digest {
            hash: format!("{:x}", Sha256::digest(bytes)),
            size_bytes: bytes.len() as i64,
        };
        assert!(verify(&digest, bytes.len() as i64, Sha256::new_with_prefix(bytes)).is_ok());
        assert!(
            verify(
                &digest,
                bytes.len() as i64,
                Sha256::new_with_prefix(b"different content")
            )
            .is_err()
        );
        assert!(verify(&digest, 0, Sha256::new_with_prefix(bytes)).is_err());
    }

    #[test]
    fn manifest_preserves_backing_evidence_and_rejects_bad_digests() {
        let hash = "ab".repeat(32);
        let digest = parse_digest(&format!("{hash}\t12\t/store/file\t34\t1700000000")).unwrap();
        assert_eq!(digest.hash, hash);
        assert_eq!(digest.size_bytes, 12);
        assert!(parse_digest("not-a-hash\t12").is_err());
        assert!(parse_digest(&format!("{hash}\t-1")).is_err());
    }
}
