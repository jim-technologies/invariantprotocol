//! Server-side `google.api.http` REST transcoding integration tests.

#![allow(clippy::all)]
#![allow(dead_code, unused_imports)]

mod common;

use base64::Engine;
use common::{TestGreetService, registered_server};
use futures::StreamExt;
use invariant::{
    Code, DynamicResponseStream, HttpRouterOptions, Request, Response, Server, Status,
    projections::http::{http_router, http_router_with_options},
};
use prost::Message;
use prost_reflect::{DynamicMessage, ReflectMessage, Value as ReflectValue};
use prost_types::{
    DescriptorProto, EnumDescriptorProto, EnumValueDescriptorProto, FieldDescriptorProto,
    FileDescriptorProto, FileDescriptorSet, MessageOptions, MethodDescriptorProto, MethodOptions,
    ServiceDescriptorProto, field_descriptor_proto,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

#[derive(Clone, PartialEq, prost::Message)]
struct TestHttpRule {
    #[prost(string, tag = "1")]
    selector: String,
    #[prost(oneof = "test_http_rule::Pattern", tags = "2, 3, 4, 5, 6, 8")]
    pattern: Option<test_http_rule::Pattern>,
    #[prost(string, tag = "7")]
    body: String,
    #[prost(string, tag = "12")]
    response_body: String,
    #[prost(message, repeated, tag = "11")]
    additional_bindings: Vec<TestHttpRule>,
}

mod test_http_rule {
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Pattern {
        #[prost(string, tag = "2")]
        Get(String),
        #[prost(string, tag = "3")]
        Put(String),
        #[prost(string, tag = "4")]
        Post(String),
        #[prost(string, tag = "5")]
        Delete(String),
        #[prost(string, tag = "6")]
        Patch(String),
        #[prost(message, tag = "8")]
        Custom(super::TestCustomHttpPattern),
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct TestCustomHttpPattern {
    #[prost(string, tag = "1")]
    kind: String,
    #[prost(string, tag = "2")]
    path: String,
}

#[derive(prost::Message)]
struct HttpExtensionEnvelope {
    #[prost(message, optional, tag = "72295728")]
    http: Option<TestHttpRule>,
}

#[derive(prost::Message)]
struct RawServiceDescriptorProto {
    #[prost(string, optional, tag = "1")]
    name: Option<String>,
    #[prost(message, repeated, tag = "2")]
    method: Vec<RawMethodDescriptorProto>,
}

#[derive(prost::Message)]
struct RawMethodDescriptorProto {
    #[prost(string, optional, tag = "1")]
    name: Option<String>,
    #[prost(string, optional, tag = "2")]
    input_type: Option<String>,
    #[prost(string, optional, tag = "3")]
    output_type: Option<String>,
    #[prost(bytes = "vec", optional, tag = "4")]
    options: Option<Vec<u8>>,
    #[prost(bool, optional, tag = "5")]
    client_streaming: Option<bool>,
    #[prost(bool, optional, tag = "6")]
    server_streaming: Option<bool>,
}

#[derive(prost::Message)]
struct RawFileWithService {
    #[prost(message, repeated, tag = "6")]
    service: Vec<RawServiceDescriptorProto>,
}

fn encode_http_options_bytes(rule: TestHttpRule) -> Vec<u8> {
    let env = HttpExtensionEnvelope { http: Some(rule) };
    env.encode_to_vec()
}

fn build_transcode_descriptor() -> Vec<u8> {
    // Include google/protobuf/{timestamp,duration,field_mask,wrappers}.proto and
    // google/api/httpbody.proto from the existing greet descriptor when available,
    // or build minimal definitions directly in the synthetic FDS.
    let mut base_fds =
        FileDescriptorSet::decode(std::fs::read(common::DESCRIPTOR_PATH).unwrap().as_slice())
            .unwrap();
    // Keep only google/* files from greet descriptor so google.protobuf.* and
    // google.api.annotations/http are present cleanly.
    base_fds.file.retain(|f| f.name().starts_with("google/"));

    // Add google/api/httpbody.proto if missing.
    if !base_fds
        .file
        .iter()
        .any(|f| f.name() == "google/api/httpbody.proto")
    {
        base_fds.file.push(FileDescriptorProto {
            name: Some("google/api/httpbody.proto".into()),
            package: Some("google.api".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("HttpBody".into()),
                field: vec![
                    FieldDescriptorProto {
                        name: Some("content_type".into()),
                        number: Some(1),
                        label: Some(field_descriptor_proto::Label::Optional as i32),
                        r#type: Some(field_descriptor_proto::Type::String as i32),
                        json_name: Some("contentType".into()),
                        ..Default::default()
                    },
                    FieldDescriptorProto {
                        name: Some("data".into()),
                        number: Some(2),
                        label: Some(field_descriptor_proto::Label::Optional as i32),
                        r#type: Some(field_descriptor_proto::Type::Bytes as i32),
                        json_name: Some("data".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        });
    }

    // Add well-known proto files needed for query param tests if missing.
    let need_wkt = |name: &str, fds: &FileDescriptorSet| !fds.file.iter().any(|f| f.name() == name);
    if need_wkt("google/protobuf/timestamp.proto", &base_fds) {
        base_fds.file.push(FileDescriptorProto {
            name: Some("google/protobuf/timestamp.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Timestamp".into()),
                field: vec![
                    FieldDescriptorProto {
                        name: Some("seconds".into()),
                        number: Some(1),
                        label: Some(field_descriptor_proto::Label::Optional as i32),
                        r#type: Some(field_descriptor_proto::Type::Int64 as i32),
                        ..Default::default()
                    },
                    FieldDescriptorProto {
                        name: Some("nanos".into()),
                        number: Some(2),
                        label: Some(field_descriptor_proto::Label::Optional as i32),
                        r#type: Some(field_descriptor_proto::Type::Int32 as i32),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    if need_wkt("google/protobuf/duration.proto", &base_fds) {
        base_fds.file.push(FileDescriptorProto {
            name: Some("google/protobuf/duration.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Duration".into()),
                field: vec![
                    FieldDescriptorProto {
                        name: Some("seconds".into()),
                        number: Some(1),
                        label: Some(field_descriptor_proto::Label::Optional as i32),
                        r#type: Some(field_descriptor_proto::Type::Int64 as i32),
                        ..Default::default()
                    },
                    FieldDescriptorProto {
                        name: Some("nanos".into()),
                        number: Some(2),
                        label: Some(field_descriptor_proto::Label::Optional as i32),
                        r#type: Some(field_descriptor_proto::Type::Int32 as i32),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    if need_wkt("google/protobuf/field_mask.proto", &base_fds) {
        base_fds.file.push(FileDescriptorProto {
            name: Some("google/protobuf/field_mask.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("FieldMask".into()),
                field: vec![FieldDescriptorProto {
                    name: Some("paths".into()),
                    number: Some(1),
                    label: Some(field_descriptor_proto::Label::Repeated as i32),
                    r#type: Some(field_descriptor_proto::Type::String as i32),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    if need_wkt("google/protobuf/wrappers.proto", &base_fds) {
        base_fds.file.push(FileDescriptorProto {
            name: Some("google/protobuf/wrappers.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Int32Value".into()),
                field: vec![FieldDescriptorProto {
                    name: Some("value".into()),
                    number: Some(1),
                    label: Some(field_descriptor_proto::Label::Optional as i32),
                    r#type: Some(field_descriptor_proto::Type::Int32 as i32),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
    }

    let pkg = "acme.transcode.v1";
    let field = |name: &str,
                 number: i32,
                 label: field_descriptor_proto::Label,
                 ty: field_descriptor_proto::Type,
                 type_name: Option<&str>,
                 json_name: Option<&str>| FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        label: Some(label as i32),
        r#type: Some(ty as i32),
        type_name: type_name.map(str::to_string),
        json_name: json_name.map(str::to_string),
        ..Default::default()
    };
    let opt = field_descriptor_proto::Label::Optional;
    let rep = field_descriptor_proto::Label::Repeated;
    let t_str = field_descriptor_proto::Type::String;
    let t_bool = field_descriptor_proto::Type::Bool;
    let t_i32 = field_descriptor_proto::Type::Int32;
    let t_u32 = field_descriptor_proto::Type::Uint32;
    let t_i64 = field_descriptor_proto::Type::Int64;
    let t_u64 = field_descriptor_proto::Type::Uint64;
    let t_f32 = field_descriptor_proto::Type::Float;
    let t_f64 = field_descriptor_proto::Type::Double;
    let t_bytes = field_descriptor_proto::Type::Bytes;
    let t_enum = field_descriptor_proto::Type::Enum;
    let t_msg = field_descriptor_proto::Type::Message;

    let catalog_file = FileDescriptorProto {
        name: Some("acme/transcode/v1/catalog.proto".into()),
        package: Some(pkg.into()),
        syntax: Some("proto3".into()),
        dependency: vec![
            "google/api/annotations.proto".into(),
            "google/api/httpbody.proto".into(),
            "google/protobuf/timestamp.proto".into(),
            "google/protobuf/duration.proto".into(),
            "google/protobuf/field_mask.proto".into(),
            "google/protobuf/wrappers.proto".into(),
        ],
        enum_type: vec![EnumDescriptorProto {
            name: Some("ItemState".into()),
            value: vec![
                EnumValueDescriptorProto {
                    name: Some("ITEM_STATE_UNSPECIFIED".into()),
                    number: Some(0),
                    ..Default::default()
                },
                EnumValueDescriptorProto {
                    name: Some("ITEM_STATE_ACTIVE".into()),
                    number: Some(1),
                    ..Default::default()
                },
                EnumValueDescriptorProto {
                    name: Some("ITEM_STATE_ARCHIVED".into()),
                    number: Some(2),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        message_type: vec![
            DescriptorProto {
                name: Some("ItemFilter".into()),
                field: vec![
                    field("region", 1, opt, t_str, None, Some("region")),
                    field("min_score", 2, opt, t_f64, None, Some("minScore")),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("Table".into()),
                field: vec![
                    field("name", 1, opt, t_str, None, Some("name")),
                    field("display_name", 2, opt, t_str, None, Some("displayName")),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("GetTableRequest".into()),
                nested_type: vec![DescriptorProto {
                    name: Some("AttrsEntry".into()),
                    options: Some(MessageOptions {
                        map_entry: Some(true),
                        ..Default::default()
                    }),
                    field: vec![
                        field("key", 1, opt, t_str, None, Some("key")),
                        field("value", 2, opt, t_str, None, Some("value")),
                    ],
                    ..Default::default()
                }],
                field: vec![
                    field("name", 1, opt, t_str, None, Some("name")),
                    field(
                        "include_schema",
                        2,
                        opt,
                        t_bool,
                        None,
                        Some("includeSchema"),
                    ),
                    field("page_size", 3, opt, t_i32, None, Some("pageSize")),
                    field("limit_u32", 4, opt, t_u32, None, Some("limitU32")),
                    field("offset_i64", 5, opt, t_i64, None, Some("offsetI64")),
                    field("cursor_u64", 6, opt, t_u64, None, Some("cursorU64")),
                    field("weight", 7, opt, t_f32, None, Some("weight")),
                    field(
                        "state",
                        8,
                        opt,
                        t_enum,
                        Some(&format!(".{pkg}.ItemState")),
                        Some("state"),
                    ),
                    field("labels", 9, rep, t_str, None, Some("labels")),
                    field(
                        "filter",
                        10,
                        opt,
                        t_msg,
                        Some(&format!(".{pkg}.ItemFilter")),
                        Some("filter"),
                    ),
                    field("token", 11, opt, t_bytes, None, Some("token")),
                    field(
                        "since",
                        12,
                        opt,
                        t_msg,
                        Some(".google.protobuf.Timestamp"),
                        Some("since"),
                    ),
                    field(
                        "timeout",
                        13,
                        opt,
                        t_msg,
                        Some(".google.protobuf.Duration"),
                        Some("timeout"),
                    ),
                    field(
                        "read_mask",
                        14,
                        opt,
                        t_msg,
                        Some(".google.protobuf.FieldMask"),
                        Some("readMask"),
                    ),
                    field(
                        "max_rows",
                        15,
                        opt,
                        t_msg,
                        Some(".google.protobuf.Int32Value"),
                        Some("maxRows"),
                    ),
                    field(
                        "attrs",
                        16,
                        rep,
                        t_msg,
                        Some(&format!(".{pkg}.GetTableRequest.AttrsEntry")),
                        Some("attrs"),
                    ),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("UpdateTableRequest".into()),
                field: vec![
                    field(
                        "table",
                        1,
                        opt,
                        t_msg,
                        Some(&format!(".{pkg}.Table")),
                        Some("table"),
                    ),
                    field(
                        "update_mask",
                        2,
                        opt,
                        t_msg,
                        Some(".google.protobuf.FieldMask"),
                        Some("updateMask"),
                    ),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("ActionRequest".into()),
                field: vec![
                    field("action_name", 1, opt, t_str, None, Some("actionName")),
                    field("target_id", 2, opt, t_str, None, Some("targetId")),
                    field("path", 3, opt, t_str, None, Some("path")),
                    field("payload", 4, opt, t_str, None, Some("payload")),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("ActionResponse".into()),
                field: vec![
                    field(
                        "table",
                        1,
                        opt,
                        t_msg,
                        Some(&format!(".{pkg}.Table")),
                        Some("table"),
                    ),
                    field(
                        "items",
                        2,
                        rep,
                        t_msg,
                        Some(&format!(".{pkg}.Table")),
                        Some("items"),
                    ),
                    field("status_text", 3, opt, t_str, None, Some("statusText")),
                ],
                ..Default::default()
            },
        ],
        service: vec![],
        ..Default::default()
    };

    let raw_service = RawFileWithService {
        service: vec![RawServiceDescriptorProto {
            name: Some("CatalogService".into()),
            method: vec![
                RawMethodDescriptorProto {
                    name: Some("GetTable".into()),
                    input_type: Some(format!(".{pkg}.GetTableRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Get("/v1/{name=tables/*}".into())),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("UpdateTable".into()),
                    input_type: Some(format!(".{pkg}.UpdateTableRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Patch(
                            "/v1/{table.name=tables/*}".into(),
                        )),
                        body: "table".into(),
                        response_body: "table".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("ReplaceTable".into()),
                    input_type: Some(format!(".{pkg}.UpdateTableRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Put(
                            "/v1/tables/{table.name}".into(),
                        )),
                        body: "table".into(),
                        response_body: "status_text".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("DeleteTable".into()),
                    input_type: Some(format!(".{pkg}.ActionRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Delete(
                            "/v1/tables/{action_name}".into(),
                        )),
                        response_body: "items".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("AppendTable".into()),
                    input_type: Some(format!(".{pkg}.ActionRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Post(
                            "/v1/tables/{action_name}:append".into(),
                        )),
                        body: "*".into(),
                        additional_bindings: vec![TestHttpRule {
                            pattern: Some(test_http_rule::Pattern::Post(
                                "/v1/{path=tables/*}:append".into(),
                            )),
                            body: "*".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("ReadBlobPath".into()),
                    input_type: Some(format!(".{pkg}.ActionRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Get("/v1/files/{path=**}".into())),
                        additional_bindings: vec![TestHttpRule {
                            pattern: Some(test_http_rule::Pattern::Post(
                                "/v1/{path=operations/**}:cancel".into(),
                            )),
                            body: "*".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("ReportTable".into()),
                    input_type: Some(format!(".{pkg}.ActionRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Custom(TestCustomHttpPattern {
                            kind: "REPORT".into(),
                            path: "/v1/tables/{action_name}".into(),
                        })),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("EchoRaw".into()),
                    input_type: Some(".google.api.HttpBody".into()),
                    output_type: Some(".google.api.HttpBody".into()),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Post("/v1/raw".into())),
                        body: "*".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                RawMethodDescriptorProto {
                    name: Some("WatchTable".into()),
                    input_type: Some(format!(".{pkg}.ActionRequest")),
                    output_type: Some(format!(".{pkg}.ActionResponse")),
                    server_streaming: Some(true),
                    options: Some(encode_http_options_bytes(TestHttpRule {
                        pattern: Some(test_http_rule::Pattern::Get(
                            "/v1/tables/{action_name}:watch".into(),
                        )),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            ],
        }],
    };

    let mut file_bytes = catalog_file.encode_to_vec();
    file_bytes.extend_from_slice(&raw_service.encode_to_vec());

    #[derive(prost::Message)]
    struct RawFileSetAppend {
        #[prost(bytes = "vec", repeated, tag = "1")]
        file: Vec<Vec<u8>>,
    }

    let mut out = base_fds.encode_to_vec();
    out.extend_from_slice(
        &RawFileSetAppend {
            file: vec![file_bytes],
        }
        .encode_to_vec(),
    );
    out
}

fn build_catalog_server() -> (Arc<Server>, Arc<Mutex<Vec<DynamicMessage>>>, Arc<Server>) {
    let fds_bytes = build_transcode_descriptor();
    let backend = Arc::new(Server::from_bytes(&fds_bytes).unwrap());
    let captured: Arc<Mutex<Vec<DynamicMessage>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_mw = captured.clone();

    let table_desc = backend
        .parsed()
        .pool
        .get_message_by_name("acme.transcode.v1.Table")
        .unwrap();
    let resp_desc = backend
        .parsed()
        .pool
        .get_message_by_name("acme.transcode.v1.ActionResponse")
        .unwrap();
    let http_body_desc = backend
        .parsed()
        .pool
        .get_message_by_name("google.api.HttpBody")
        .unwrap();

    // Register dynamic gRPC service routes on `backend` and proxy via `connect_grpc`
    // or use a tower service directly! Using `tower::service_fn` with tonic::server::Grpc
    // via `connect_grpc` lets us serve dynamic methods with zero codegen!
    // Wait: let's build an in-process Tonic service implementing the dynamic CatalogService!
    let make_resp = move |method: &str, req: DynamicMessage| -> Result<DynamicMessage, Status> {
        captured_mw.lock().unwrap().push(req.clone());
        let mut resp = DynamicMessage::new(resp_desc.clone());
        match method {
            "GetTable" => {
                let name = req
                    .get_field_by_name("name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let page_size = req
                    .get_field_by_name("page_size")
                    .and_then(|v| v.as_i32())
                    .unwrap_or(0);
                let inc = req
                    .get_field_by_name("include_schema")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mut table = DynamicMessage::new(table_desc.clone());
                table.set_field_by_name("name", ReflectValue::String(name));
                table.set_field_by_name(
                    "display_name",
                    ReflectValue::String(format!("size={page_size},inc={inc}")),
                );
                resp.set_field_by_name("table", ReflectValue::Message(table));
                resp.set_field_by_name("status_text", ReflectValue::String("ok".into()));
            }
            "UpdateTable" => {
                let table_in = req
                    .get_field_by_name("table")
                    .and_then(|v| v.as_message().cloned())
                    .unwrap_or_else(|| DynamicMessage::new(table_desc.clone()));
                let name = table_in
                    .get_field_by_name("name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let display = table_in
                    .get_field_by_name("display_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let mask_paths: Vec<String> = req
                    .get_field_by_name("update_mask")
                    .and_then(|v| v.as_message().cloned())
                    .and_then(|m| {
                        m.get_field_by_name("paths").map(|p| {
                            p.as_list()
                                .unwrap_or_default()
                                .iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect()
                        })
                    })
                    .unwrap_or_default();
                let mut table = DynamicMessage::new(table_desc.clone());
                table.set_field_by_name("name", ReflectValue::String(name));
                table.set_field_by_name(
                    "display_name",
                    ReflectValue::String(format!("{display}|{}", mask_paths.join(","))),
                );
                resp.set_field_by_name("table", ReflectValue::Message(table));
                resp.set_field_by_name("status_text", ReflectValue::String("updated".into()));
            }
            "ReplaceTable" => {
                let table_in = req
                    .get_field_by_name("table")
                    .and_then(|v| v.as_message().cloned())
                    .unwrap_or_else(|| DynamicMessage::new(table_desc.clone()));
                let name = table_in
                    .get_field_by_name("name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let display = table_in
                    .get_field_by_name("display_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                resp.set_field_by_name(
                    "status_text",
                    ReflectValue::String(format!("replaced:{name}:{display}")),
                );
            }
            "DeleteTable" => {
                let action_name = req
                    .get_field_by_name("action_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let mut table = DynamicMessage::new(table_desc.clone());
                table.set_field_by_name("name", ReflectValue::String(action_name));
                table.set_field_by_name("display_name", ReflectValue::String("deleted".into()));
                resp.set_field_by_name(
                    "items",
                    ReflectValue::List(vec![ReflectValue::Message(table)]),
                );
            }
            "AppendTable" => {
                let action_name = req
                    .get_field_by_name("action_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let path = req
                    .get_field_by_name("path")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let payload = req
                    .get_field_by_name("payload")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let target = if action_name.is_empty() {
                    path
                } else {
                    action_name
                };
                resp.set_field_by_name(
                    "status_text",
                    ReflectValue::String(format!("append:{target}:{payload}")),
                );
            }
            "ReadBlobPath" => {
                let path = req
                    .get_field_by_name("path")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let payload = req
                    .get_field_by_name("payload")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                resp.set_field_by_name(
                    "status_text",
                    ReflectValue::String(format!("path:{path}:{payload}")),
                );
            }
            "ReportTable" => {
                let action_name = req
                    .get_field_by_name("action_name")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                resp.set_field_by_name(
                    "status_text",
                    ReflectValue::String(format!("report:{action_name}")),
                );
            }
            "EchoRaw" => {
                let ct = req
                    .get_field_by_name("content_type")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "text/plain".to_string());
                let data = req
                    .get_field_by_name("data")
                    .and_then(|v| v.as_bytes().map(|b| b.to_vec()))
                    .unwrap_or_default();
                let mut out = DynamicMessage::new(http_body_desc.clone());
                out.set_field_by_name("content_type", ReflectValue::String(ct));
                let mut prefixed = b"echo:".to_vec();
                prefixed.extend_from_slice(&data);
                out.set_field_by_name("data", ReflectValue::Bytes(prefixed.into()));
                return Ok(out);
            }
            _ => return Err(Status::unimplemented(format!("unknown {method}"))),
        }
        Ok(resp)
    };

    // Build an Axum/Tonic router serving dynamic gRPC endpoints and connect via `connect_grpc`!
    let pool = backend.parsed().pool.clone();
    let svc = tower::service_fn(move |http_req: http::Request<tonic::body::Body>| {
        let pool = pool.clone();
        let make_resp = make_resp.clone();
        async move {
            let path = http_req.uri().path().to_string();
            let method = path.rsplit('/').next().unwrap_or("").to_string();
            let method_desc = pool
                .get_service_by_name("acme.transcode.v1.CatalogService")
                .unwrap()
                .methods()
                .find(|m| m.name() == method)
                .unwrap();
            let input_desc = method_desc.input();
            let grpc_codec = TonicDynCodec { desc: input_desc };
            let handler = tower::service_fn(move |req: Request<DynamicMessage>| {
                let make_resp = make_resp.clone();
                let method = method.clone();
                async move { make_resp(&method, req.into_inner()).map(Response::new) }
            });
            Ok::<_, std::convert::Infallible>(
                tonic::server::Grpc::new(grpc_codec)
                    .unary(handler, http_req)
                    .await,
            )
        }
    });

    backend.connect_grpc(svc, |client| client).unwrap();
    (backend.clone(), captured, backend)
}

#[derive(Clone)]
struct TonicDynCodec {
    desc: prost_reflect::MessageDescriptor,
}

struct TonicDynEncoder;
impl tonic::codec::Encoder for TonicDynEncoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn encode(
        &mut self,
        item: Self::Item,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), Status> {
        item.encode(dst)
            .map_err(|e| Status::internal(format!("encode: {e}")))
    }
}

struct TonicDynDecoder(prost_reflect::MessageDescriptor);
impl tonic::codec::Decoder for TonicDynDecoder {
    type Item = DynamicMessage;
    type Error = Status;
    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Self::Item>, Status> {
        DynamicMessage::decode(self.0.clone(), src)
            .map(Some)
            .map_err(|e| Status::internal(format!("decode: {e}")))
    }
}

impl tonic::codec::Codec for TonicDynCodec {
    type Encode = DynamicMessage;
    type Decode = DynamicMessage;
    type Encoder = TonicDynEncoder;
    type Decoder = TonicDynDecoder;
    fn encoder(&mut self) -> Self::Encoder {
        TonicDynEncoder
    }
    fn decoder(&mut self) -> Self::Decoder {
        TonicDynDecoder(self.desc.clone())
    }
}

#[tokio::test]
async fn greet_proto_google_api_http_transcoding_and_protovalidate() {
    let server = registered_server(TestGreetService::default());
    #[cfg(feature = "protovalidate")]
    server.set_protovalidate(true).unwrap();

    let rules: BTreeSet<(String, String)> = server
        .http_rules()
        .unwrap()
        .into_iter()
        .map(|r| (r.method, r.pattern))
        .collect();
    assert_eq!(
        rules,
        BTreeSet::from([
            ("GET".into(), "/v1/greet/{name}".into()),
            ("POST".into(), "/v1/greet:group".into()),
            ("POST".into(), "/v1/group:greet".into()),
        ])
    );

    let app = http_router(server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // GET with percent-encoded path param + enum/int64/map query params.
    let resp = client
        .get(format!(
            "{base}/v1/greet/Alice%20Smith?mood=MOOD_HAPPY&wireSequenceId=9007199254740993&tags.lang=en"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({
            "message": "Hi Alice Smith",
            "mood": "MOOD_HAPPY",
            "tags": {"lang": "en"},
        })
    );

    // Primary custom-verb POST binding.
    let r1 = client
        .post(format!("{base}/v1/greet:group"))
        .json(&json!({"people": [{"name": "Ada"}, {"name": "Grace"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 200);
    assert_eq!(
        r1.json::<Value>().await.unwrap(),
        json!({"messages": ["Hi Ada", "Hi Grace"], "count": 2})
    );

    // additional_bindings custom-verb POST binding.
    let r2 = client
        .post(format!("{base}/v1/group:greet"))
        .json(&json!({"people": [{"name": "Alan"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), 200);
    assert_eq!(
        r2.json::<Value>().await.unwrap(),
        json!({"messages": ["Hi Alan"], "count": 1})
    );

    // Wrong HTTP method returns 405 with Allow header.
    let r405 = client
        .delete(format!("{base}/v1/greet/Alice"))
        .send()
        .await
        .unwrap();
    assert_eq!(r405.status(), 405);
    assert!(r405.headers()["allow"].to_str().unwrap().contains("GET"));

    // ConnectRPC POST remains intact alongside REST transcoding.
    let r_connect = client
        .post(format!("{base}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Connect"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_connect.status(), 200);
    assert_eq!(
        r_connect.json::<Value>().await.unwrap()["message"],
        "Hi Connect"
    );

    task.abort();
}

#[tokio::test]
async fn all_aip127_verbs_wildcards_query_body_response_body_and_snake_case() {
    let (server, captured, _) = build_catalog_server();

    // 1. Default camelCase mode.
    let app = http_router(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // Prefixed wildcard {name=tables/*} + every query parameter type.
    let raw_token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"tok-bytes");
    let r_get = client
        .get(format!(
            "{base}/v1/tables/orders?include_schema=true&page_size=42&limit_u32=7&offset_i64=-1000&cursor_u64=9999999999&weight=2.5&state=ITEM_STATE_ACTIVE&labels=alpha&labels=beta&filter.region=us-east&filter.min_score=0.75&token={raw_token}&since=2026-01-02T03:04:05Z&timeout=1.5s&read_mask=name,display_name&max_rows=50&attrs.env=prod"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_get.status(), 200);
    assert_eq!(
        r_get.json::<Value>().await.unwrap()["table"],
        json!({"name": "tables/orders", "displayName": "size=42,inc=true"})
    );
    {
        let msgs = captured.lock().unwrap();
        let req0 = msgs.last().unwrap();
        assert_eq!(
            req0.get_field_by_name("name").unwrap().as_str(),
            Some("tables/orders")
        );
        assert_eq!(
            req0.get_field_by_name("include_schema").unwrap().as_bool(),
            Some(true)
        );
        assert_eq!(
            req0.get_field_by_name("page_size").unwrap().as_i32(),
            Some(42)
        );
        assert_eq!(
            req0.get_field_by_name("limit_u32").unwrap().as_u32(),
            Some(7)
        );
        assert_eq!(
            req0.get_field_by_name("offset_i64").unwrap().as_i64(),
            Some(-1000)
        );
        assert_eq!(
            req0.get_field_by_name("cursor_u64").unwrap().as_u64(),
            Some(9_999_999_999)
        );
        assert_eq!(
            req0.get_field_by_name("state").unwrap().as_enum_number(),
            Some(1)
        );
        assert_eq!(
            req0.get_field_by_name("token")
                .unwrap()
                .as_bytes()
                .unwrap()
                .as_ref(),
            b"tok-bytes"
        );
        let labels_field = req0.get_field_by_name("labels").unwrap();
        let labels: Vec<&str> = labels_field
            .as_list()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(labels, ["alpha", "beta"]);
    }

    // PATCH with nested {table.name=tables/*}, named body="table", query update_mask, response_body="table".
    let r_patch = client
        .patch(format!("{base}/v1/tables/events?update_mask=display_name"))
        .json(&json!({"displayName": "Events"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_patch.status(), 200);
    assert_eq!(
        r_patch.json::<Value>().await.unwrap(),
        json!({"name": "tables/events", "displayName": "Events|display_name"})
    );

    // PUT with named body="table" and scalar response_body="status_text".
    let r_put = client
        .put(format!("{base}/v1/tables/metrics"))
        .json(&json!({"display_name": "Metrics"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_put.status(), 200);
    assert_eq!(
        r_put.json::<Value>().await.unwrap(),
        json!("replaced:metrics:Metrics")
    );

    // DELETE with repeated message response_body="items".
    let r_del = client
        .delete(format!("{base}/v1/tables/old_table"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_del.status(), 200);
    assert_eq!(
        r_del.json::<Value>().await.unwrap(),
        json!([{"name": "old_table", "displayName": "deleted"}])
    );

    // POST custom verb {action_name}:append + additional_bindings.
    let r_append = client
        .post(format!("{base}/v1/tables/events:append"))
        .json(&json!({"payload": "rows"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_append.status(), 200);
    assert_eq!(
        r_append.json::<Value>().await.unwrap()["statusText"],
        "append:events:rows"
    );

    let r_append_alt = client
        .post(format!("{base}/v1/tables/events_alt:append"))
        .json(&json!({"payload": "rows2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_append_alt.status(), 200);

    // Multi-segment {path=**} and {path=operations/**}:cancel.
    let r_file = client
        .get(format!(
            "{base}/v1/files/dir/sub/file.parquet?action_name=read"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_file.status(), 200);
    assert_eq!(
        r_file.json::<Value>().await.unwrap()["statusText"],
        "path:dir/sub/file.parquet:"
    );

    let r_cancel = client
        .post(format!("{base}/v1/operations/ns/op-99:cancel"))
        .json(&json!({"actionName": "cancel", "payload": "abort"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_cancel.status(), 200);
    assert_eq!(
        r_cancel.json::<Value>().await.unwrap()["statusText"],
        "path:operations/ns/op-99:abort"
    );

    // Custom HTTP method REPORT.
    let report_method = reqwest::Method::from_bytes(b"REPORT").unwrap();
    let r_report = client
        .request(report_method, format!("{base}/v1/tables/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_report.status(), 200);
    assert_eq!(
        r_report.json::<Value>().await.unwrap()["statusText"],
        "report:events"
    );

    // google.api.HttpBody passthrough.
    let r_raw = client
        .post(format!("{base}/v1/raw"))
        .header("content-type", "application/octet-stream")
        .body(b"\x00\x01bin".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r_raw.status(), 200);
    assert_eq!(r_raw.headers()["content-type"], "application/octet-stream");
    assert_eq!(r_raw.bytes().await.unwrap().as_ref(), b"echo:\x00\x01bin");

    // Non-JSON Content-Type on JSON body -> 415.
    let r_ct = client
        .post(format!("{base}/v1/tables/events:append"))
        .header("content-type", "text/plain")
        .body(r#"{"payload":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r_ct.status(), 415);

    // Unknown query parameter -> 400 invalid_argument.
    let r_unk = client
        .get(format!("{base}/v1/tables/orders?unknown_param=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_unk.status(), 400);
    assert_eq!(
        r_unk.json::<Value>().await.unwrap()["code"],
        "invalid_argument"
    );

    task.abort();

    // 2. preserve_proto_field_names: true emits snake_case JSON & ignore_unknown_query_params: true.
    let app_snake = http_router_with_options(
        server.clone(),
        HttpRouterOptions {
            preserve_proto_field_names: true,
            ignore_unknown_query_params: true,
            ..Default::default()
        },
    );
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let task2 = tokio::spawn(async move { axum::serve(listener2, app_snake).await.unwrap() });
    let base2 = format!("http://{addr2}");

    let r_snake = client
        .get(format!(
            "{base2}/v1/tables/orders?ignored_extra=yes&page_size=3"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r_snake.status(), 200);
    let snake_body: Value = r_snake.json().await.unwrap();
    assert_eq!(snake_body["table"]["display_name"], "size=3,inc=false");
    assert_eq!(snake_body["status_text"], "ok");
    assert!(snake_body.get("statusText").is_none());

    task2.abort();

    // 3. http_transcoding: false disables REST routes while preserving ConnectRPC.
    let app_no_rest = http_router_with_options(
        server,
        HttpRouterOptions {
            http_transcoding: false,
            ..Default::default()
        },
    );
    let listener3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr3 = listener3.local_addr().unwrap();
    let task3 = tokio::spawn(async move { axum::serve(listener3, app_no_rest).await.unwrap() });
    let base3 = format!("http://{addr3}");

    assert_eq!(
        client
            .get(format!("{base3}/v1/tables/orders"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        client
            .post(format!("{base3}/acme.transcode.v1.CatalogService/GetTable"))
            .json(&json!({"name": "tables/orders"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    task3.abort();
}
