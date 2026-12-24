use invariant_protocol_codegen::configure;
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet, MessageOptions,
    MethodDescriptorProto, ServiceDescriptorProto, field_descriptor_proto,
};
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn custom_builder_emits_tonic_and_invariant_surfaces_for_every_cardinality() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is before the Unix epoch")
        .as_nanos();
    let out_dir =
        std::env::temp_dir().join(format!("invariant-codegen-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&out_dir).expect("create codegen output directory");

    let method = |name: &str, client_streaming, server_streaming| MethodDescriptorProto {
        name: Some(name.to_string()),
        input_type: Some(".audit.v1.Request".to_string()),
        output_type: Some(".audit.v1.Response".to_string()),
        client_streaming: Some(client_streaming),
        server_streaming: Some(server_streaming),
        ..Default::default()
    };
    let descriptor = FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("audit.proto".to_string()),
            package: Some("audit.v1".to_string()),
            syntax: Some("proto3".to_string()),
            message_type: vec![
                DescriptorProto {
                    name: Some("Request".to_string()),
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("Response".to_string()),
                    ..Default::default()
                },
            ],
            service: vec![ServiceDescriptorProto {
                name: Some("AuditService".to_string()),
                method: vec![
                    method("Check", false, false),
                    method("Watch", false, true),
                    method("Upload", true, false),
                    method("Chat", true, true),
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };

    configure()
        .out_dir(&out_dir)
        .runtime_path("::renamed_invariant")
        .compile_fds(descriptor)
        .expect("generate services from the descriptor image");

    let generated =
        fs::read_to_string(out_dir.join("audit.v1.rs")).expect("read generated Rust source");
    assert!(generated.contains("pub mod audit_service_client"));
    assert!(generated.contains("pub mod audit_service_server"));
    assert!(generated.contains("pub fn register_audit_service_server<"));
    assert!(generated.contains("pub fn register_audit_service_server_with<"));
    assert!(generated.contains("server: ::renamed_invariant::Server"));
    assert!(generated.contains("::renamed_invariant::ServerCallInfo::new"));
    assert!(generated.contains("invoke_typed_unary"));
    assert!(generated.contains("invoke_typed_server_stream"));
    assert!(generated.contains("invoke_typed_stream("));
    assert!(generated.contains("invoke_typed_stream_call"));
    assert_eq!(generated.matches(".unary::<").count(), 1);
    assert_eq!(generated.matches(".server_streaming::<").count(), 1);

    fs::remove_dir_all(out_dir).expect("remove codegen output directory");
}

#[test]
fn map_fields_default_to_btree_map_and_allow_hash_map_opt_out() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is before the Unix epoch")
        .as_nanos();
    let btree_dir = std::env::temp_dir().join(format!(
        "invariant-codegen-btree-{}-{nonce}",
        std::process::id()
    ));
    let hash_dir = std::env::temp_dir().join(format!(
        "invariant-codegen-hash-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&btree_dir).expect("create btree codegen output directory");
    fs::create_dir_all(&hash_dir).expect("create hash codegen output directory");

    let descriptor = FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("labels.proto".to_string()),
            package: Some("labels.v1".to_string()),
            syntax: Some("proto3".to_string()),
            message_type: vec![DescriptorProto {
                name: Some("Envelope".to_string()),
                field: vec![FieldDescriptorProto {
                    name: Some("labels".to_string()),
                    number: Some(1),
                    label: Some(field_descriptor_proto::Label::Repeated as i32),
                    r#type: Some(field_descriptor_proto::Type::Message as i32),
                    type_name: Some(".labels.v1.Envelope.LabelsEntry".to_string()),
                    json_name: Some("labels".to_string()),
                    ..Default::default()
                }],
                nested_type: vec![DescriptorProto {
                    name: Some("LabelsEntry".to_string()),
                    options: Some(MessageOptions {
                        map_entry: Some(true),
                        ..Default::default()
                    }),
                    field: vec![
                        FieldDescriptorProto {
                            name: Some("key".to_string()),
                            number: Some(1),
                            label: Some(field_descriptor_proto::Label::Optional as i32),
                            r#type: Some(field_descriptor_proto::Type::String as i32),
                            json_name: Some("key".to_string()),
                            ..Default::default()
                        },
                        FieldDescriptorProto {
                            name: Some("value".to_string()),
                            number: Some(2),
                            label: Some(field_descriptor_proto::Label::Optional as i32),
                            r#type: Some(field_descriptor_proto::Type::String as i32),
                            json_name: Some("value".to_string()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };

    configure()
        .out_dir(&btree_dir)
        .compile_fds(descriptor.clone())
        .expect("generate BTreeMap message from descriptor");
    let btree_generated = fs::read_to_string(btree_dir.join("labels.v1.rs"))
        .expect("read generated BTreeMap Rust source");
    assert!(
        btree_generated.contains(r#"#[prost(btree_map = "string, string", tag = "1")]"#),
        "expected prost btree_map attribute in generated source:\n{btree_generated}"
    );
    assert!(
        btree_generated.contains("pub labels: ::prost::alloc::collections::BTreeMap<"),
        "expected BTreeMap field in generated source:\n{btree_generated}"
    );
    assert!(!btree_generated.contains("HashMap"));

    configure()
        .out_dir(&hash_dir)
        .use_hash_map()
        .compile_fds(descriptor)
        .expect("generate HashMap message from descriptor");
    let hash_generated = fs::read_to_string(hash_dir.join("labels.v1.rs"))
        .expect("read generated HashMap Rust source");
    assert!(
        hash_generated.contains(r#"#[prost(map = "string, string", tag = "1")]"#),
        "expected prost map attribute in generated source:\n{hash_generated}"
    );
    assert!(
        hash_generated.contains("pub labels: ::std::collections::HashMap<"),
        "expected HashMap field in generated source:\n{hash_generated}"
    );
    assert!(!hash_generated.contains("BTreeMap"));

    fs::remove_dir_all(btree_dir).expect("remove btree codegen output directory");
    fs::remove_dir_all(hash_dir).expect("remove hash codegen output directory");
}
