//! Execute a real, host-pinned NativeLink health action without changing any
//! Bazel cache setting. REAPI's do_not_cache is intrinsic to this operational
//! probe: a previous result cannot attest that a newly started worker works.
//!
//! `--fresh-executables N` runs a different action on a Mac: the worker writes
//! and executes N new, uniquely signed executables, which is the workload the
//! Developer Tools privacy grant exempts from macOS's first-run assessment. The
//! caller measures the assessment daemons' CPU time around this invocation.
mod wire;

use prost::Message;
use sha2::{Digest as _, Sha256};
use std::time::Duration;
use tonic::codegen::http::uri::PathAndQuery;
use wire::{
    Action, BatchReadBlobsRequest, BatchReadBlobsResponse, Blob, Command, Digest, Execute, ExecuteResponse,
    FindMissingBlobsRequest, FindMissingBlobsResponse, Operation, Platform, Property, ReadResponse,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
const PAYLOAD: &[u8] = b"nativelink-release-health";
const BATCH_OUTPUT: &str = "batch-done";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Health,
    FreshExecutables(u32),
}

/// Writes `count` copies of an Apple binary, gives each its own ad-hoc
/// identity (so each has a new code directory hash, like a freshly linked
/// binary), and runs each from the action directory. `set -e` makes any
/// failure fail the action; the output file records the completed count.
fn fresh_executables_script(count: u32) -> String {
    format!(
        "set -eu; d=dtcheck.$$; trap '/bin/rm -rf \"$d\"' EXIT; /bin/mkdir \"$d\"; \
         nonce=$$.$(/bin/date +%s); i=0; \
         while [ \"$i\" -lt {count} ]; do \
         /bin/cp /usr/bin/true \"$d/x$i\"; \
         /usr/bin/codesign -f -s - -i \"dev.nativelink.dtcheck.$nonce.$i\" \"$d/x$i\" 2>/dev/null; \
         \"$d/x$i\"; i=$((i + 1)); done; echo {count} > {BATCH_OUTPUT}"
    )
}

/// The file the action must upload, and the digest of its exact content.
fn expected_output(kind: Kind) -> (&'static str, Option<Digest>) {
    match kind {
        Kind::Health => ("health", blob(PAYLOAD.to_vec()).digest),
        Kind::FreshExecutables(count) => (BATCH_OUTPUT, blob(format!("{count}\n").into_bytes()).digest),
    }
}

fn blob(data: Vec<u8>) -> Blob {
    let digest = Digest {
        hash: format!("{:x}", Sha256::digest(&data)),
        size_bytes: i64::try_from(data.len()).expect("probe blobs fit in i64"),
    };
    Blob {
        digest: Some(digest),
        data,
    }
}

fn request(host: &str, os: &str, kind: Kind) -> (wire::Upload, Execute) {
    let platform = Platform {
        properties: [("OSFamily", os), ("cpu_count", "1"), ("worker-host", host)]
            .map(|(name, value)| Property {
                name: name.into(),
                value: value.into(),
            })
            .to_vec(),
    };
    // The health action exercises input-root staging, the configured action
    // wrapper, shell execution and output upload. Its worker identity is
    // checked below.
    let script = match kind {
        Kind::Health => "test \"$(/bin/cat input)\" = nativelink-release-health && /bin/cp input health".to_owned(),
        Kind::FreshExecutables(count) => fresh_executables_script(count),
    };
    let command = blob(
        Command {
            arguments: vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
            platform: Some(platform.clone()),
            output_paths: vec![expected_output(kind).0.into()],
        }
        .encode_to_vec(),
    );
    let payload = blob(PAYLOAD.to_vec());
    let directory = blob(
        wire::Directory {
            files: vec![wire::FileNode {
                name: "input".into(),
                digest: payload.digest.clone(),
            }],
        }
        .encode_to_vec(),
    );
    let action = blob(
        Action {
            command_digest: command.digest.clone(),
            input_root_digest: directory.digest.clone(),
            timeout: Some(prost_types::Duration {
                seconds: if kind == Kind::Health { 30 } else { 240 },
                nanos: 0,
            }),
            do_not_cache: true,
            platform: Some(platform),
        }
        .encode_to_vec(),
    );
    let execute = Execute {
        skip_cache_lookup: true,
        action_digest: action.digest.clone(),
        digest_function: 1, // SHA256
    };
    (
        wire::Upload {
            requests: vec![command, directory, action, payload],
            digest_function: 1,
        },
        execute,
    )
}

fn verify(operation: Operation, worker_id: &str, kind: Kind) -> Result<(), Error> {
    if !operation.done || operation.error.is_some() {
        return Err(format!("operation did not complete successfully: {:?}", operation.error).into());
    }
    let response = operation.response.ok_or("missing ExecuteResponse")?;
    if response.type_url != "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse" {
        return Err("unexpected response type".into());
    }
    let response = ExecuteResponse::decode(response.value.as_slice())?;
    if response.cached_result || response.status.is_some_and(|s| s.code != 0) {
        return Err("execution failed or returned a cached result".into());
    }
    let result = response.result.ok_or("missing ActionResult")?;
    let metadata = result.execution_metadata.ok_or("missing executing worker identity")?;
    if result.exit_code != 0 || metadata.worker != worker_id {
        return Err(format!(
            "action exit={} worker={}, expected {worker_id}",
            result.exit_code, metadata.worker
        )
        .into());
    }
    let (path, digest) = expected_output(kind);
    if !result
        .output_files
        .iter()
        .any(|file| file.path == path && file.digest == digest)
    {
        return Err(format!("{kind:?} action did not upload the expected {path} content").into());
    }
    Ok(())
}

fn verify_cas_read(expected: &Blob, responses: &[ReadResponse]) -> Result<(), Error> {
    let response = responses
        .iter()
        .find(|response| response.digest.as_ref() == expected.digest.as_ref())
        .ok_or("CAS read did not return the probe blob")?;
    if response.status.as_ref().is_some_and(|s| s.code != 0) {
        return Err(format!("CAS read failed: {:?}", response.status).into());
    }
    if !response.compressor.is_empty() && response.compressor != "identity" {
        return Err(format!("unexpected CAS read compressor: {}", response.compressor).into());
    }
    if response.data != expected.data {
        return Err("CAS read returned different content".into());
    }
    Ok(())
}

fn verify_found(missing: &[Digest], expected: &Digest) -> Result<(), Error> {
    if missing.iter().any(|digest| digest == expected) {
        return Err("FindMissingBlobs reported the freshly written probe blob missing".into());
    }
    Ok(())
}

async fn probe(endpoint: String, host: &str, os: &str, worker_id: &str, kind: Kind) -> Result<(), Error> {
    let channel = tonic::transport::Endpoint::from_shared(endpoint)?
        .connect_timeout(Duration::from_secs(10))
        .connect()
        .await?;
    let mut client = tonic::client::Grpc::new(channel);
    let (upload, execute) = request(host, os, kind);
    let expected: Vec<_> = upload.requests.iter().map(|b| b.digest.clone()).collect();
    client.ready().await?;
    let uploaded: tonic::Response<wire::Uploaded> = client
        .unary(
            tonic::Request::new(upload),
            PathAndQuery::from_static("/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchUpdateBlobs"),
            tonic::codec::ProstCodec::default(),
        )
        .await?;
    let rows = uploaded.into_inner().responses;
    if rows.len() != expected.len()
        || expected.iter().any(|digest| {
            !rows
                .iter()
                .any(|row| &row.digest == digest && row.status.as_ref().is_some_and(|s| s.code == 0))
        })
    {
        return Err("CAS upload did not acknowledge every health-action input".into());
    }
    client.ready().await?;
    let response: tonic::Response<tonic::Streaming<Operation>> = client
        .server_streaming(
            tonic::Request::new(execute),
            PathAndQuery::from_static("/build.bazel.remote.execution.v2.Execution/Execute"),
            tonic::codec::ProstCodec::default(),
        )
        .await?;
    let mut stream = response.into_inner();
    while let Some(operation) = stream.message().await? {
        if operation.done {
            return verify(operation, worker_id, kind);
        }
    }
    Err("execution stream ended without a completed action".into())
}

fn parse_args(args: &[String]) -> Result<(Kind, &[String]), Error> {
    let usage = "usage: release-probe [--fresh-executables N] http://hub:50051 host macos|linux exact-worker-id";
    let (kind, rest) = match args {
        [flag, count, rest @ ..] if flag == "--fresh-executables" => {
            let count: u32 = count.parse().map_err(|_| usage)?;
            if count == 0 {
                return Err(usage.into());
            }
            (Kind::FreshExecutables(count), rest)
        }
        _ => (Kind::Health, args),
    };
    if rest.len() != 4 || !matches!(rest[2].as_str(), "macos" | "linux") {
        return Err(usage.into());
    }
    if matches!(kind, Kind::FreshExecutables(_)) && rest[2] != "macos" {
        return Err("--fresh-executables measures a macOS grant and applies only to macos workers".into());
    }
    Ok((kind, rest))
}

async fn cas_probe(endpoint: String) -> Result<(), Error> {
    let channel = tonic::transport::Endpoint::from_shared(endpoint)?
        .connect_timeout(Duration::from_secs(10))
        .connect()
        .await?;
    let mut client = tonic::client::Grpc::new(channel);
    let expected = blob(PAYLOAD.to_vec());
    let digest = expected.digest.clone().ok_or("probe digest missing")?;

    // Write the blob through the same CAS API a shard serves.
    let upload = wire::Upload {
        requests: vec![expected.clone()],
        digest_function: 1, // SHA256
    };
    client.ready().await?;
    let uploaded: tonic::Response<wire::Uploaded> = client
        .unary(
            tonic::Request::new(upload),
            PathAndQuery::from_static("/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchUpdateBlobs"),
            tonic::codec::ProstCodec::default(),
        )
        .await?;
    let rows = uploaded.into_inner().responses;
    if rows.len() != 1
        || rows[0].digest.as_ref() != Some(&digest)
        || !rows[0].status.as_ref().is_some_and(|s| s.code == 0)
    {
        return Err("CAS did not acknowledge the health probe blob".into());
    }

    // Read it back. This is the path a cache hit takes through the shard.
    client.ready().await?;
    let read: tonic::Response<BatchReadBlobsResponse> = client
        .unary(
            tonic::Request::new(BatchReadBlobsRequest {
                instance_name: String::new(),
                digests: vec![digest.clone()],
                digest_function: 1, // SHA256
            }),
            PathAndQuery::from_static("/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchReadBlobs"),
            tonic::codec::ProstCodec::default(),
        )
        .await?;
    verify_cas_read(&expected, &read.into_inner().responses)?;

    // And the existence check the hub uses before it treats a shard as a hit.
    client.ready().await?;
    let found: tonic::Response<FindMissingBlobsResponse> = client
        .unary(
            tonic::Request::new(FindMissingBlobsRequest {
                instance_name: String::new(),
                blob_digests: vec![digest.clone()],
                digest_function: 1, // SHA256
            }),
            PathAndQuery::from_static("/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs"),
            tonic::codec::ProstCodec::default(),
        )
        .await?;
    verify_found(&found.into_inner().missing_blob_digests, &digest)
}

fn main() -> Result<(), Error> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("cas") {
        if args.len() != 2 {
            return Err("usage: release-probe cas http://cas-host:50051".into());
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { tokio::time::timeout(Duration::from_secs(60), cas_probe(args[1].clone())).await? })?;
        println!("Verified CAS write, read and FindMissingBlobs at {}", args[1]);
        return Ok(());
    }
    let (kind, args) = parse_args(&args)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(if kind == Kind::Health { 180 } else { 300 }),
                probe(args[0].clone(), &args[1], &args[2], &args[3], kind),
            )
            .await?
        })?;
    println!("Verified action executed by {}", args[3]);
    Ok(())
}

#[cfg(test)]
mod tests;
