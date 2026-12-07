//! Execute a real, host-pinned NativeLink health action without changing any
//! Bazel cache setting. REAPI's do_not_cache is intrinsic to this operational
//! probe: a previous result cannot attest that a newly started worker works.
mod wire;

use prost::Message;
use sha2::{Digest as _, Sha256};
use std::time::Duration;
use tonic::codegen::http::uri::PathAndQuery;
use wire::{Action, Blob, Command, Digest, Execute, ExecuteResponse, Operation, Platform, Property};

type Error = Box<dyn std::error::Error + Send + Sync>;
const PAYLOAD: &[u8] = b"nativelink-release-health";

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

fn request(host: &str, os: &str) -> (wire::Upload, Execute) {
    let platform = Platform {
        properties: [("OSFamily", os), ("cpu_count", "1"), ("worker-host", host)]
            .map(|(name, value)| Property {
                name: name.into(),
                value: value.into(),
            })
            .to_vec(),
    };
    // The action exercises input-root staging, the configured action wrapper,
    // shell execution and output upload. Its worker identity is checked below.
    let command = blob(
        Command {
            arguments: [
                "/bin/sh",
                "-c",
                "test \"$(/bin/cat input)\" = nativelink-release-health && /bin/cp input health",
            ]
            .map(str::to_owned)
            .to_vec(),
            platform: Some(platform.clone()),
            output_paths: vec!["health".into()],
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
            timeout: Some(prost_types::Duration { seconds: 30, nanos: 0 }),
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

fn verify(operation: Operation, worker_id: &str) -> Result<(), Error> {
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
    if !result
        .output_files
        .iter()
        .any(|file| file.path == "health" && file.digest == blob(PAYLOAD.to_vec()).digest)
    {
        return Err("health action did not stage and upload the expected content".into());
    }
    Ok(())
}

async fn probe(endpoint: String, host: &str, os: &str, worker_id: &str) -> Result<(), Error> {
    let channel = tonic::transport::Endpoint::from_shared(endpoint)?
        .connect_timeout(Duration::from_secs(10))
        .connect()
        .await?;
    let mut client = tonic::client::Grpc::new(channel);
    let (upload, execute) = request(host, os);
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
            return verify(operation, worker_id);
        }
    }
    Err("execution stream ended without a completed action".into())
}

fn main() -> Result<(), Error> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 4 || !matches!(args[2].as_str(), "macos" | "linux") {
        return Err("usage: release-probe http://hub:50051 host macos|linux exact-worker-id".into());
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(180),
                probe(args[0].clone(), &args[1], &args[2], &args[3]),
            )
            .await?
        })?;
    println!("Verified action executed by {}", args[3]);
    Ok(())
}

#[cfg(test)]
mod tests;
