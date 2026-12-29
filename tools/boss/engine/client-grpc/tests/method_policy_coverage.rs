//! Walks the Bazel-generated `FileDescriptorSet` for `client_v1_proto` and
//! fails when any RPC has no caller-policy entry or when a policy entry no
//! longer matches a declared RPC.

use std::collections::BTreeSet;

use boss_client_grpc::{MethodPolicyTable, core_policies};
use prost::Message;
use prost_types::FileDescriptorSet;

fn descriptor_methods(env_var: &str) -> BTreeSet<String> {
    let path = std::env::var(env_var).expect("descriptor runfile env var");
    let bytes = std::fs::read(path).expect("read descriptor set");
    let set = FileDescriptorSet::decode(bytes.as_slice()).expect("decode FileDescriptorSet");
    let mut methods = BTreeSet::new();
    for file in &set.file {
        let package = file.package();
        for service in &file.service {
            for method in &service.method {
                methods.insert(format!("/{package}.{}/{}", service.name(), method.name()));
            }
        }
    }
    methods
}

#[test]
fn every_client_v1_rpc_has_a_unique_caller_policy() {
    let descriptor_paths = descriptor_methods("CLIENT_V1_DESCRIPTOR");
    assert!(!descriptor_paths.is_empty(), "expected client_v1_proto services");

    let policies = core_policies();
    let table = MethodPolicyTable::from_policies(policies.iter().copied());
    let policy_paths: BTreeSet<String> = policies.iter().map(|p| p.path.to_owned()).collect();
    assert_eq!(table.len(), policy_paths.len(), "duplicate policy paths detected");

    let missing: Vec<_> = descriptor_paths.difference(&policy_paths).collect();
    let stale: Vec<_> = policy_paths.difference(&descriptor_paths).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "method policy mismatch: missing={missing:?}, stale={stale:?}"
    );
}
