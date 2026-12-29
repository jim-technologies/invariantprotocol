"""Tests for native server-side google.api.http REST transcoding."""

from __future__ import annotations

import base64
import json
from typing import Any

import grpc
import httpx
import pytest
from conftest import DESCRIPTOR_PATH, GreetServicer, register_greet
from google.api import annotations_pb2, http_pb2, httpbody_pb2
from google.protobuf import (
    descriptor_pb2,
    descriptor_pool,
    duration_pb2,
    field_mask_pb2,
    message_factory,
    timestamp_pb2,
    wrappers_pb2,
)

from buf.validate import validate_pb2
from invariant import MethodConfig, PathTemplate, Server, validation

_TRANS_PACKAGE = "acme.transcode.v1"
_TRANS_FILE_NAME = "acme/transcode/v1/catalog.proto"


def _add_file_to_fds(fds: descriptor_pb2.FileDescriptorSet, file_desc: Any, seen: set[str]) -> None:
    if file_desc.name in seen:
        return
    seen.add(file_desc.name)
    for dep in file_desc.dependencies:
        _add_file_to_fds(fds, dep, seen)
    file_proto = descriptor_pb2.FileDescriptorProto()
    file_desc.CopyToProto(file_proto)
    fds.file.add().CopyFrom(file_proto)


def _set_http_rule(method_proto: descriptor_pb2.MethodDescriptorProto, rule: http_pb2.HttpRule) -> None:
    opts = descriptor_pb2.MethodOptions()
    opts.Extensions[annotations_pb2.http].CopyFrom(rule)
    method_proto.options.CopyFrom(opts)


def _set_string_min_len(field_proto: descriptor_pb2.FieldDescriptorProto, min_len: int) -> None:
    opts = descriptor_pb2.FieldOptions()
    rules = validate_pb2.FieldRules()
    rules.string.min_len = min_len
    opts.Extensions[validate_pb2.field].CopyFrom(rules)
    field_proto.options.CopyFrom(opts)


def _build_transcode_descriptor() -> tuple[bytes, dict[str, Any]]:
    """Build a synthetic FileDescriptorSet covering every AIP-127 transcoding pattern."""
    pool = descriptor_pool.Default()
    try:
        pool.FindFileByName(_TRANS_FILE_NAME)
        already_loaded = True
    except KeyError:
        already_loaded = False

    file_proto = descriptor_pb2.FileDescriptorProto(
        name=_TRANS_FILE_NAME,
        package=_TRANS_PACKAGE,
        syntax="proto3",
        dependency=[
            "google/api/annotations.proto",
            "google/api/httpbody.proto",
            "google/protobuf/timestamp.proto",
            "google/protobuf/duration.proto",
            "google/protobuf/field_mask.proto",
            "google/protobuf/wrappers.proto",
            "buf/validate/validate.proto",
        ],
    )

    # Enum ItemState
    enum_proto = file_proto.enum_type.add(name="ItemState")
    enum_proto.value.add(name="ITEM_STATE_UNSPECIFIED", number=0)
    enum_proto.value.add(name="ITEM_STATE_ACTIVE", number=1)
    enum_proto.value.add(name="ITEM_STATE_ARCHIVED", number=2)

    # Nested Filter message
    filter_msg = file_proto.message_type.add(name="ItemFilter")
    filter_msg.field.add(
        name="region",
        number=1,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    filter_msg.field.add(
        name="min_score",
        number=2,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_DOUBLE,
    )

    # Table resource message
    table_msg = file_proto.message_type.add(name="Table")
    name_f = table_msg.field.add(
        name="name",
        number=1,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    _set_string_min_len(name_f, 3)
    table_msg.field.add(
        name="display_name",
        number=2,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )

    # GetTableRequest { name }
    get_table_req = file_proto.message_type.add(name="GetTableRequest")
    get_table_req.field.add(
        name="name",
        number=1,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    get_table_req.field.add(
        name="include_schema",
        number=2,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_BOOL,
    )
    get_table_req.field.add(
        name="page_size",
        number=3,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_INT32,
    )
    get_table_req.field.add(
        name="limit_u32",
        number=4,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_UINT32,
    )
    get_table_req.field.add(
        name="offset_i64",
        number=5,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_INT64,
    )
    get_table_req.field.add(
        name="cursor_u64",
        number=6,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_UINT64,
    )
    get_table_req.field.add(
        name="weight",
        number=7,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_FLOAT,
    )
    get_table_req.field.add(
        name="state",
        number=8,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_ENUM,
        type_name=f".{_TRANS_PACKAGE}.ItemState",
    )
    get_table_req.field.add(
        name="labels",
        number=9,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_REPEATED,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    get_table_req.field.add(
        name="filter",
        number=10,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=f".{_TRANS_PACKAGE}.ItemFilter",
    )
    get_table_req.field.add(
        name="token",
        number=11,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_BYTES,
    )
    get_table_req.field.add(
        name="since",
        number=12,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=".google.protobuf.Timestamp",
    )
    get_table_req.field.add(
        name="timeout",
        number=13,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=".google.protobuf.Duration",
    )
    get_table_req.field.add(
        name="read_mask",
        number=14,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=".google.protobuf.FieldMask",
    )
    get_table_req.field.add(
        name="max_rows",
        number=15,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=".google.protobuf.Int32Value",
    )
    # map<string, string> attrs = 16;
    map_entry = get_table_req.nested_type.add(name="AttrsEntry")
    map_entry.options.map_entry = True
    map_entry.field.add(
        name="key",
        number=1,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    map_entry.field.add(
        name="value",
        number=2,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    get_table_req.field.add(
        name="attrs",
        number=16,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_REPEATED,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=f".{_TRANS_PACKAGE}.GetTableRequest.AttrsEntry",
    )

    # UpdateTableRequest { table, update_mask }
    update_req = file_proto.message_type.add(name="UpdateTableRequest")
    update_req.field.add(
        name="table",
        number=1,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=f".{_TRANS_PACKAGE}.Table",
    )
    update_req.field.add(
        name="update_mask",
        number=2,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=".google.protobuf.FieldMask",
    )

    # ActionRequest { action_name, target_id, path, payload }
    action_req = file_proto.message_type.add(name="ActionRequest")
    act_name = action_req.field.add(
        name="action_name",
        number=1,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    _set_string_min_len(act_name, 2)
    action_req.field.add(
        name="target_id",
        number=2,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    action_req.field.add(
        name="path",
        number=3,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )
    action_req.field.add(
        name="payload",
        number=4,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )

    # ActionResponse { table, items, status_text }
    action_resp = file_proto.message_type.add(name="ActionResponse")
    action_resp.field.add(
        name="table",
        number=1,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=f".{_TRANS_PACKAGE}.Table",
    )
    action_resp.field.add(
        name="items",
        number=2,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_REPEATED,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE,
        type_name=f".{_TRANS_PACKAGE}.Table",
    )
    action_resp.field.add(
        name="status_text",
        number=3,
        label=descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL,
        type=descriptor_pb2.FieldDescriptorProto.TYPE_STRING,
    )

    # Service CatalogService
    svc = file_proto.service.add(name="CatalogService")

    m_get = svc.method.add(
        name="GetTable",
        input_type=f".{_TRANS_PACKAGE}.GetTableRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(m_get, http_pb2.HttpRule(get="/v1/{name=tables/*}"))

    m_patch = svc.method.add(
        name="UpdateTable",
        input_type=f".{_TRANS_PACKAGE}.UpdateTableRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(
        m_patch,
        http_pb2.HttpRule(
            patch="/v1/{table.name=tables/*}",
            body="table",
            response_body="table",
        ),
    )

    m_put = svc.method.add(
        name="ReplaceTable",
        input_type=f".{_TRANS_PACKAGE}.UpdateTableRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(
        m_put,
        http_pb2.HttpRule(
            put="/v1/tables/{table.name}",
            body="table",
            response_body="status_text",
        ),
    )

    m_delete = svc.method.add(
        name="DeleteTable",
        input_type=f".{_TRANS_PACKAGE}.ActionRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(
        m_delete,
        http_pb2.HttpRule(
            delete="/v1/tables/{action_name}",
            response_body="items",
        ),
    )

    m_append = svc.method.add(
        name="AppendTable",
        input_type=f".{_TRANS_PACKAGE}.ActionRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(
        m_append,
        http_pb2.HttpRule(
            post="/v1/tables/{action_name}:append",
            body="*",
            additional_bindings=[
                http_pb2.HttpRule(post="/v1/{path=tables/*}:append", body="*"),
            ],
        ),
    )

    m_plan = svc.method.add(
        name="PlanAction",
        input_type=f".{_TRANS_PACKAGE}.ActionRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(
        m_plan,
        http_pb2.HttpRule(
            post="/v1/actions/{action_name}:plan",
            body="*",
            additional_bindings=[
                http_pb2.HttpRule(post="/v1/actions/{action_name}:execute", body="*"),
            ],
        ),
    )

    m_wildcard = svc.method.add(
        name="ReadBlobPath",
        input_type=f".{_TRANS_PACKAGE}.ActionRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(
        m_wildcard,
        http_pb2.HttpRule(
            get="/v1/files/{path=**}",
            additional_bindings=[
                http_pb2.HttpRule(post="/v1/{path=operations/**}:cancel", body="*"),
            ],
        ),
    )

    m_custom = svc.method.add(
        name="ReportTable",
        input_type=f".{_TRANS_PACKAGE}.ActionRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
    )
    _set_http_rule(
        m_custom,
        http_pb2.HttpRule(
            custom=http_pb2.CustomHttpPattern(kind="REPORT", path="/v1/tables/{action_name}"),
        ),
    )

    m_raw = svc.method.add(
        name="EchoRaw",
        input_type=".google.api.HttpBody",
        output_type=".google.api.HttpBody",
    )
    _set_http_rule(
        m_raw,
        http_pb2.HttpRule(post="/v1/raw", body="*"),
    )

    m_stream = svc.method.add(
        name="WatchTable",
        input_type=f".{_TRANS_PACKAGE}.ActionRequest",
        output_type=f".{_TRANS_PACKAGE}.ActionResponse",
        server_streaming=True,
    )
    _set_http_rule(
        m_stream,
        http_pb2.HttpRule(get="/v1/tables/{action_name}:watch"),
    )

    if not already_loaded:
        pool.Add(file_proto)

    fds = descriptor_pb2.FileDescriptorSet()
    seen: set[str] = set()
    for mod in (annotations_pb2, httpbody_pb2, timestamp_pb2, duration_pb2, field_mask_pb2, wrappers_pb2, validate_pb2):
        _add_file_to_fds(fds, mod.DESCRIPTOR, seen)
    _add_file_to_fds(fds, pool.FindFileByName(_TRANS_FILE_NAME), seen)

    msg_classes = {
        "Table": message_factory.GetMessageClass(pool.FindMessageTypeByName(f"{_TRANS_PACKAGE}.Table")),
        "GetTableRequest": message_factory.GetMessageClass(
            pool.FindMessageTypeByName(f"{_TRANS_PACKAGE}.GetTableRequest")
        ),
        "UpdateTableRequest": message_factory.GetMessageClass(
            pool.FindMessageTypeByName(f"{_TRANS_PACKAGE}.UpdateTableRequest")
        ),
        "ActionRequest": message_factory.GetMessageClass(pool.FindMessageTypeByName(f"{_TRANS_PACKAGE}.ActionRequest")),
        "ActionResponse": message_factory.GetMessageClass(
            pool.FindMessageTypeByName(f"{_TRANS_PACKAGE}.ActionResponse")
        ),
        "HttpBody": httpbody_pb2.HttpBody,
    }
    return fds.SerializeToString(), msg_classes


def _build_catalog_server() -> tuple[Server, dict[str, Any], list[Any]]:
    fds_bytes, msgs = _build_transcode_descriptor()
    server = Server.from_bytes(fds_bytes)
    server.use(validation())
    captured: list[Any] = []

    table_cls = msgs["Table"]
    action_resp_cls = msgs["ActionResponse"]

    async def get_table(req, ctx):
        del ctx
        captured.append(req)
        return action_resp_cls(
            table=table_cls(name=req.name, display_name=f"size={req.page_size},inc={req.include_schema}"),
            status_text=f"state={req.state},labels={list(req.labels)},region={req.filter.region}",
        )

    async def update_table(req, ctx):
        del ctx
        captured.append(req)
        mask = ",".join(req.update_mask.paths)
        return action_resp_cls(
            table=table_cls(name=req.table.name, display_name=f"{req.table.display_name}|{mask}"),
            status_text="updated",
        )

    async def replace_table(req, ctx):
        del ctx
        captured.append(req)
        return action_resp_cls(table=req.table, status_text=f"replaced:{req.table.name}:{req.table.display_name}")

    async def delete_table(req, ctx):
        del ctx
        captured.append(req)
        return action_resp_cls(items=[table_cls(name=req.action_name, display_name="deleted")])

    async def append_table(req, ctx):
        del ctx
        captured.append(req)
        return action_resp_cls(status_text=f"append:{req.action_name or req.path}:{req.payload}")

    async def plan_action(req, ctx):
        del ctx
        captured.append(req)
        return action_resp_cls(status_text=f"action:{req.action_name}:{req.target_id}:{req.payload}")

    async def read_blob_path(req, ctx):
        del ctx
        captured.append(req)
        return action_resp_cls(status_text=f"path:{req.path}:{req.payload}")

    async def report_table(req, ctx):
        del ctx
        captured.append(req)
        return action_resp_cls(status_text=f"report:{req.action_name}")

    async def echo_raw(req, ctx):
        del ctx
        return httpbody_pb2.HttpBody(content_type=req.content_type or "text/plain", data=b"echo:" + req.data)

    async def watch_table(req, ctx):
        del ctx
        for idx in range(2):
            yield action_resp_cls(status_text=f"watch:{req.action_name}:{idx}")

    handlers = {
        "GetTable": grpc.unary_unary_rpc_method_handler(
            get_table,
            request_deserializer=msgs["GetTableRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "UpdateTable": grpc.unary_unary_rpc_method_handler(
            update_table,
            request_deserializer=msgs["UpdateTableRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "ReplaceTable": grpc.unary_unary_rpc_method_handler(
            replace_table,
            request_deserializer=msgs["UpdateTableRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "DeleteTable": grpc.unary_unary_rpc_method_handler(
            delete_table,
            request_deserializer=msgs["ActionRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "AppendTable": grpc.unary_unary_rpc_method_handler(
            append_table,
            request_deserializer=msgs["ActionRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "PlanAction": grpc.unary_unary_rpc_method_handler(
            plan_action,
            request_deserializer=msgs["ActionRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "ReadBlobPath": grpc.unary_unary_rpc_method_handler(
            read_blob_path,
            request_deserializer=msgs["ActionRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "ReportTable": grpc.unary_unary_rpc_method_handler(
            report_table,
            request_deserializer=msgs["ActionRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
        "EchoRaw": grpc.unary_unary_rpc_method_handler(
            echo_raw,
            request_deserializer=httpbody_pb2.HttpBody.FromString,
            response_serializer=httpbody_pb2.HttpBody.SerializeToString,
        ),
        "WatchTable": grpc.unary_stream_rpc_method_handler(
            watch_table,
            request_deserializer=msgs["ActionRequest"].FromString,
            response_serializer=action_resp_cls.SerializeToString,
        ),
    }
    server.add_registered_method_handlers(f"{_TRANS_PACKAGE}.CatalogService", handlers)
    return server, msgs, captured


def test_path_template_validation_and_specificity():
    for bad in (
        "v1/no-leading-slash",
        "/v1/{unclosed",
        "/v1/unopened}",
        "/v1/{}",
        "/v1/{a{b}}",
        "/v1/foo{id}",
        "/v1/{id}bar",
        "/v1/{123invalid}",
        "/v1/{a}/{a}",
        "/v1/{a=tables//foo}",
        "/v1/{a=**}/more",
        "/v1/{a=foo*bar}",
    ):
        with pytest.raises(ValueError, match="HTTP path template"):
            PathTemplate.parse(bad)

    t_verb = PathTemplate.parse("/v1/tables/{table_id}:append")
    t_plain = PathTemplate.parse("/v1/tables/{table_id}")
    t_prefix = PathTemplate.parse("/v1/{name=tables/*}")
    t_multi = PathTemplate.parse("/v1/{path=**}")

    assert t_verb.specificity > t_plain.specificity > t_multi.specificity
    assert t_prefix.specificity > t_multi.specificity
    assert t_verb.match("/v1/tables/events:append") == {"table_id": "events"}
    assert t_prefix.match("/v1/tables/events") == {"name": "tables/events"}
    assert t_prefix.match("/v1/tables/events/extra") is None
    assert t_multi.match("/v1/a/b/c") == {"path": "a/b/c"}


async def test_greet_proto_google_api_http_transcoding_and_protovalidate():
    """Real greet.proto annotations: GET /v1/greet/{name}, POST /v1/greet:group, additional_bindings."""
    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    srv.use(validation())
    register_greet(srv, GreetServicer())

    rules = srv.http_rules()
    assert {(r.method, r.pattern) for r in rules} == {
        ("GET", "/v1/greet/{name}"),
        ("POST", "/v1/greet:group"),
        ("POST", "/v1/group:greet"),
    }

    app = srv.asgi_app()
    transport = httpx.ASGITransport(app=app)
    async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
        # GET with path param + enum/int64/map query params
        resp = await client.get(
            "/v1/greet/Alice%20Smith",
            params={"mood": "MOOD_HAPPY", "wireSequenceId": "9007199254740993", "tags.lang": "en"},
        )
        assert resp.status_code == 200
        assert resp.json() == {
            "message": "Hi Alice Smith",
            "mood": "MOOD_HAPPY",
            "tags": {"lang": "en"},
            "wireDisplayLabel": "Alice Smith",
            "wireResponseCount": "9007199254740993",
        }

        # Primary custom-verb POST binding
        r1 = await client.post("/v1/greet:group", json={"people": [{"name": "Ada"}, {"name": "Grace"}]})
        assert r1.status_code == 200
        assert r1.json() == {"messages": ["Hi Ada", "Hi Grace"], "count": 2}

        # additional_bindings custom-verb POST binding
        r2 = await client.post("/v1/group:greet", json={"people": [{"name": "Alan"}]})
        assert r2.status_code == 200
        assert r2.json() == {"messages": ["Hi Alan"], "count": 1}

        # Wrong HTTP method returns 405 with Allow header
        r405 = await client.delete("/v1/greet/Alice")
        assert r405.status_code == 405
        assert "GET" in r405.headers["allow"]

        # Backward compatibility: ConnectRPC POST and Connect GET still work
        r_connect = await client.post("/greet.v1.GreetService/Greet", json={"name": "Connect"})
        assert r_connect.status_code == 200
        assert r_connect.json()["message"] == "Hi Connect"

        r_connect_get = await client.get(
            "/greet.v1.GreetService/Greet",
            params={"connect": "v1", "encoding": "json", "message": json.dumps({"name": "ConnectGet"})},
        )
        assert r_connect_get.status_code == 200
        assert r_connect_get.json()["message"] == "Hi ConnectGet"

        # Bare GET on Connect route without encoding still returns 405
        r_bare_get = await client.get("/greet.v1.GreetService/Greet")
        assert r_bare_get.status_code == 405

    await srv.stop()


async def test_all_aip127_verbs_wildcards_query_body_response_body_and_protovalidate():
    srv, _msgs, captured = _build_catalog_server()
    interceptor_calls: list[str] = []

    class TraceInterceptor(grpc.aio.ServerInterceptor):
        async def intercept_service(self, continuation, handler_call_details):
            interceptor_calls.append(handler_call_details.method)
            return await continuation(handler_call_details)

    srv.use(TraceInterceptor())
    app = srv.asgi_app()
    transport = httpx.ASGITransport(app=app)

    async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
        # 1. Prefixed wildcard {name=tables/*} + every query parameter type
        raw_token = base64.urlsafe_b64encode(b"tok-bytes").decode().rstrip("=")
        r_get = await client.get(
            "/v1/tables/orders",
            params=[
                ("include_schema", "true"),
                ("page_size", "42"),
                ("limit_u32", "7"),
                ("offset_i64", "-1000"),
                ("cursor_u64", "9999999999"),
                ("weight", "2.5"),
                ("state", "ITEM_STATE_ACTIVE"),
                ("labels", "alpha"),
                ("labels", "beta"),
                ("filter.region", "us-east"),
                ("filter.min_score", "0.75"),
                ("token", raw_token),
                ("since", "2026-01-02T03:04:05Z"),
                ("timeout", "1.5s"),
                ("read_mask", "name,display_name"),
                ("max_rows", "50"),
                ("attrs.env", "prod"),
            ],
        )
        assert r_get.status_code == 200
        assert r_get.json()["table"] == {"name": "tables/orders", "displayName": "size=42,inc=True"}
        req0 = captured[-1]
        assert req0.name == "tables/orders"
        assert req0.include_schema is True
        assert req0.page_size == 42
        assert req0.limit_u32 == 7
        assert req0.offset_i64 == -1000
        assert req0.cursor_u64 == 9999999999
        assert req0.weight == pytest.approx(2.5)
        assert req0.state == 1
        assert list(req0.labels) == ["alpha", "beta"]
        assert req0.filter.region == "us-east"
        assert req0.filter.min_score == pytest.approx(0.75)
        assert req0.token == b"tok-bytes"
        assert req0.since.seconds > 0
        assert req0.timeout.seconds == 1
        assert req0.timeout.nanos == 500_000_000
        assert list(req0.read_mask.paths) == ["name", "display_name"]
        assert req0.max_rows.value == 50
        assert dict(req0.attrs) == {"env": "prod"}

        # 2. PATCH with nested path {table.name=tables/*}, named body="table", query update_mask, response_body="table"
        r_patch = await client.patch(
            "/v1/tables/events?update_mask=display_name",
            json={"displayName": "Events"},
        )
        assert r_patch.status_code == 200
        assert r_patch.json() == {"name": "tables/events", "displayName": "Events|display_name"}

        # 3. PUT with named body="table" and scalar response_body="status_text"
        r_put = await client.put("/v1/tables/metrics", json={"displayName": "Metrics"})
        assert r_put.status_code == 200
        assert r_put.json() == "replaced:metrics:Metrics"

        # 4. PUT violating protovalidate (table.name min_len=3) -> HTTP 400 with BadRequest details
        r_bad_put = await client.put("/v1/tables/ab", json={"displayName": "Short"})
        assert r_bad_put.status_code == 400
        bad_body = r_bad_put.json()
        assert bad_body["code"] == "invalid_argument"
        assert bad_body["details"][0]["fieldViolations"][0]["field"] == "table.name"

        # 5. DELETE with repeated message response_body="items"
        r_del = await client.delete("/v1/tables/old_table")
        assert r_del.status_code == 200
        assert r_del.json() == [{"name": "old_table", "displayName": "deleted"}]

        # 6. POST custom verb {action_name}:append + additional_bindings
        r_append = await client.post("/v1/tables/events:append", json={"payload": "rows"})
        assert r_append.status_code == 200
        assert r_append.json()["statusText"] == "append:events:rows"

        # 7. POST :plan and additional_bindings :execute + protovalidate rejection
        r_plan = await client.post("/v1/actions/restart:plan", json={"targetId": "n1", "payload": "go"})
        assert r_plan.status_code == 200
        assert r_plan.json()["statusText"] == "action:restart:n1:go"

        r_exec = await client.post("/v1/actions/restart:execute", json={"targetId": "n1"})
        assert r_exec.status_code == 200
        assert r_exec.json()["statusText"] == "action:restart:n1:"

        r_bad_plan = await client.post("/v1/actions/x:plan", json={"targetId": "n1"})
        assert r_bad_plan.status_code == 400
        assert r_bad_plan.json()["code"] == "invalid_argument"

        # 8. Multi-segment {path=**} and {path=operations/**}:cancel
        r_file = await client.get("/v1/files/dir/sub/file.parquet?action_name=read")
        assert r_file.status_code == 200
        assert r_file.json()["statusText"] == "path:dir/sub/file.parquet:"

        r_cancel = await client.post(
            "/v1/operations/ns/op-99:cancel",
            json={"actionName": "cancel", "payload": "abort"},
        )
        assert r_cancel.status_code == 200
        assert r_cancel.json()["statusText"] == "path:operations/ns/op-99:abort"

        # 9. Custom HTTP method (REPORT)
        r_report = await client.request("REPORT", "/v1/tables/events")
        assert r_report.status_code == 200
        assert r_report.json()["statusText"] == "report:events"

        # 10. google.api.HttpBody passthrough
        r_raw = await client.post(
            "/v1/raw", content=b"\x00\x01bin", headers={"Content-Type": "application/octet-stream"}
        )
        assert r_raw.status_code == 200
        assert r_raw.headers["content-type"] == "application/octet-stream"
        assert r_raw.content == b"echo:\x00\x01bin"

        # 11. Server-streaming over transcoded REST (NDJSON and SSE)
        r_ndjson = await client.get("/v1/tables/events:watch")
        assert r_ndjson.status_code == 200
        assert r_ndjson.headers["content-type"] == "application/x-ndjson"
        lines = [json.loads(line) for line in r_ndjson.text.strip().splitlines()]
        assert [line["statusText"] for line in lines] == ["watch:events:0", "watch:events:1"]

        r_sse = await client.get("/v1/tables/events:watch", headers={"Accept": "text/event-stream"})
        assert r_sse.status_code == 200
        assert r_sse.headers["content-type"] == "text/event-stream"
        assert 'data: {"statusText": "watch:events:0"}' in r_sse.text
        assert 'data: {"statusText": "watch:events:1"}' in r_sse.text

        # 12. Invalid query params & non-JSON Content-Type & unknown query params -> 400 / 415
        for bad_qs in (
            "unknown_param=1",
            "include_schema=maybe",
            "page_size=notanint",
            "page_size=9999999999999999",
            "state=INVALID_ENUM",
            "weight=nan",
            "token=!!!notbase64!!!",
            "since=not-a-timestamp",
        ):
            r_bad = await client.get(f"/v1/tables/orders?{bad_qs}")
            assert r_bad.status_code == 400, bad_qs
            assert r_bad.json()["code"] == "invalid_argument", bad_qs

        r_ct = await client.post(
            "/v1/actions/restart:plan",
            content=b'{"payload":"x"}',
            headers={"Content-Type": "text/plain"},
        )
        assert r_ct.status_code == 415

    # Interceptors executed for transcoded REST calls
    assert f"/{_TRANS_PACKAGE}.CatalogService/GetTable" in interceptor_calls
    assert f"/{_TRANS_PACKAGE}.CatalogService/PlanAction" in interceptor_calls
    await srv.stop()


async def test_transcoding_options_preserve_proto_field_names_ignore_unknown_and_exclude():
    srv, _msgs, _captured = _build_catalog_server()
    srv.configure_method(f"/{_TRANS_PACKAGE}.CatalogService/AppendTable", MethodConfig(max_unary_request_bytes=64))
    app = srv.asgi_app(preserve_proto_field_names=True, ignore_unknown_query_params=True)
    transport = httpx.ASGITransport(app=app)

    async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
        r = await client.get("/v1/tables/orders?ignored_extra=yes&page_size=3")
        assert r.status_code == 200
        body = r.json()
        assert body["table"]["display_name"] == "size=3,inc=False"
        assert "status_text" in body

        # Per-method byte limit applies to transcoded REST too
        r_big = await client.post("/v1/tables/events:append", json={"payload": "x" * 128})
        assert r_big.status_code == 429
        assert r_big.json()["code"] == "resource_exhausted"

    await srv.stop()

    # Excluded RPCs do not expose transcoded REST routes
    srv2 = Server.from_descriptor(DESCRIPTOR_PATH)
    srv2.exclude("*GreetGroup")
    register_greet(srv2, GreetServicer())
    app2 = srv2.asgi_app()
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app2), base_url="http://test") as client:
        assert (await client.get("/v1/greet/Alice")).status_code == 200
        assert (await client.post("/v1/greet:group", json={"people": []})).status_code == 404
    await srv2.stop()


async def test_transcoding_can_be_disabled():
    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    register_greet(srv, GreetServicer())
    app = srv.asgi_app(http_transcoding=False)
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        assert (await client.get("/v1/greet/Alice")).status_code == 404
        assert (await client.post("/greet.v1.GreetService/Greet", json={"name": "StillWorks"})).status_code == 200
    await srv.stop()
