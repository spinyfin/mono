//! Check the actual descriptors passed to prost, including future nested types.
use prost::Message;
use prost_types::{DescriptorProto, EnumDescriptorProto, FileDescriptorSet, field_descriptor_proto::Label};

fn descriptors_from(var: &str) -> FileDescriptorSet {
    let path = std::env::var(var).expect("descriptor runfile");
    let bytes = std::fs::read(path).expect("read descriptor");
    FileDescriptorSet::decode(bytes.as_slice()).expect("valid descriptors")
}

fn descriptor_sets() -> Vec<FileDescriptorSet> {
    vec![
        descriptors_from("CLIENT_V1_DESCRIPTOR"),
        descriptors_from("CLIENT_OPERATOR_V1_DESCRIPTOR"),
    ]
}

fn descriptors() -> FileDescriptorSet {
    descriptors_from("CLIENT_V1_DESCRIPTOR")
}

fn check_enum(enumeration: &EnumDescriptorProto) {
    let first = enumeration.value.first().expect("nonempty enum");
    assert_eq!(first.number(), 0, "{}", enumeration.name());
    assert!(first.name().ends_with("_UNSPECIFIED"), "{}", first.name());
    let mut numbers = std::collections::BTreeSet::new();
    for value in &enumeration.value {
        assert!(value.number() >= 0);
        assert!(numbers.insert(value.number()), "no aliases: {}", enumeration.name());
    }
}

fn check_message(message: &DescriptorProto) {
    for field in &message.field {
        assert_ne!(field.label(), Label::Required);
    }
    for enumeration in &message.enum_type {
        check_enum(enumeration);
    }
    for nested in &message.nested_type {
        check_message(nested);
    }
}

#[test]
fn schemas_are_versioned_proto3_with_safe_defaults() {
    for set in descriptor_sets() {
        assert!(!set.file.is_empty());
        for file in &set.file {
            assert_eq!(file.package(), "boss.client.v1");
            assert_eq!(file.syntax(), "proto3");
            assert!(file.name().starts_with("boss/client/v1/"));
            for enumeration in &file.enum_type {
                check_enum(enumeration);
            }
            for message in &file.message_type {
                check_message(message);
            }
        }
    }
}

#[test]
fn every_rpc_is_grpc_web_compatible() {
    for set in descriptor_sets() {
        assert!(set.file.iter().any(|f| !f.service.is_empty()));
        for file in &set.file {
            for service in &file.service {
                for method in &service.method {
                    assert!(!method.client_streaming(), "{}.{}", service.name(), method.name());
                    // Watches remain server streams; all mutations are unary.
                    if method.name().starts_with("Watch") {
                        assert!(method.server_streaming(), "{}", method.name());
                    } else if !method.name().starts_with("Get") {
                        assert!(!method.server_streaming(), "{}", method.name());
                    }
                }
            }
        }
    }
}

#[test]
fn run_check_request_carries_no_terminal_text_or_exit_code() {
    for file in descriptors().file {
        for message in &file.message_type {
            if message.name() != "RunCheckRequest" {
                continue;
            }
            let names: Vec<&str> = message.field.iter().map(|f| f.name()).collect();
            for forbidden in ["exit_code", "terminal", "command", "output", "stdout", "stderr"] {
                assert!(
                    !names.iter().any(|name| name.contains(forbidden)),
                    "RunCheckRequest must not carry {forbidden}: {names:?}"
                );
            }
        }
    }
}

#[test]
fn handshake_low_tags_are_frozen_or_reserved() {
    for file in descriptors().file {
        for message in &file.message_type {
            if !message.name().starts_with("Handshake") {
                continue;
            }
            // All unallocated low tags must remain reserved, preventing new
            // epoch-specific semantics from entering the bootstrap envelope.
            for number in 1..=15 {
                assert!(
                    message.field.iter().any(|f| f.number() == number)
                        || message
                            .reserved_range
                            .iter()
                            .any(|r| r.start() <= number && number < r.end()),
                    "{}: unprotected bootstrap tag {number}",
                    message.name()
                );
            }
        }
    }
}
