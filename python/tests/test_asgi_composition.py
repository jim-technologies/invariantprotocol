"""Tests for pure-ASGI composition, lifespan, mounting, middleware, and zero FastAPI/Starlette imports."""

from __future__ import annotations

import json
import sys
from contextlib import asynccontextmanager

import grpc
import httpx
import pytest
from conftest import DESCRIPTOR_PATH, GreetServicer, register_greet

from invariant import (
    ASGIApp,
    ASGIMount,
    ASGIRoute,
    HTTPErrorResponse,
    InvariantError,
    Server,
    validation,
)


async def _send_json_response(send, status: int, payload: dict) -> None:
    body = json.dumps(payload).encode("utf-8")
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [
                (b"content-type", b"application/json"),
                (b"content-length", str(len(body)).encode("ascii")),
            ],
        }
    )
    await send({"type": "http.response.body", "body": body})


def test_invariant_has_zero_fastapi_or_starlette_dependency():
    for module_name in list(sys.modules):
        assert not module_name.startswith(("fastapi", "starlette")), f"unexpected import: {module_name}"


async def test_asgi_routes_mounts_middleware_and_rpc_prefixes():
    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    srv.use(validation())
    register_greet(srv, GreetServicer())

    events: list[str] = []

    async def version_handler(scope, receive, send):
        del scope, receive
        await _send_json_response(send, 200, {"service": "demo", "version": "1.2.3"})

    async def readyz_handler(scope, receive, send):
        del scope, receive
        await _send_json_response(send, 200, {"status": "ready", "db": "ok"})

    async def media_handler(scope, receive, send):
        del receive
        await _send_json_response(send, 200, {"params": scope["path_params"]})

    async def stripped_sub_app(scope, receive, send):
        del receive
        await _send_json_response(
            send,
            200,
            {"sub": "stripped", "path": scope["path"], "root_path": scope.get("root_path", "")},
        )

    async def unstripped_rpc_sub_app(scope, receive, send):
        del receive
        await _send_json_response(
            send,
            200,
            {"sub": "unstripped", "path": scope["path"]},
        )

    def outer_middleware(inner: ASGIApp) -> ASGIApp:
        async def wrapped(scope, receive, send):
            if scope["type"] == "http":
                events.append("outer:before")

                async def send_with_hdr(message):
                    if message["type"] == "http.response.start":
                        headers = [*message.get("headers", []), (b"x-outer", b"1")]
                        message = {**message, "headers": headers}
                    await send(message)

                await inner(scope, receive, send_with_hdr)
                events.append("outer:after")
                return
            await inner(scope, receive, send)

        return wrapped

    def inner_middleware(inner: ASGIApp) -> ASGIApp:
        async def wrapped(scope, receive, send):
            if scope["type"] == "http":
                events.append("inner:before")
                await inner(scope, receive, send)
                events.append("inner:after")
                return
            await inner(scope, receive, send)

        return wrapped

    app = srv.asgi_app(
        routes=[
            ASGIRoute("/version", version_handler, methods=("GET",)),
            ASGIRoute("/readyz", readyz_handler, methods=("GET",)),
            ASGIRoute("/v1/media/{bucket}/{object_id}", media_handler, methods=("GET", "PUT")),
        ],
        mounts=[
            ASGIMount("/admin", stripped_sub_app, strip_prefix=True),
            ASGIMount("/external.v1.StoreService", unstripped_rpc_sub_app, strip_prefix=False),
        ],
        middleware=[outer_middleware, inner_middleware],
        default_response_headers=(("x-content-type-options", "nosniff"),),
        rpc_prefixes=("/rpc",),
    )

    transport = httpx.ASGITransport(app=app)
    async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
        # Custom route + middleware ordering + default response headers
        r_ver = await client.get("/version")
        assert r_ver.status_code == 200
        assert r_ver.json() == {"service": "demo", "version": "1.2.3"}
        assert r_ver.headers["x-outer"] == "1"
        assert r_ver.headers["x-content-type-options"] == "nosniff"
        assert events == ["outer:before", "inner:before", "inner:after", "outer:after"]

        # Custom route overrides built-in /readyz while /healthz keeps default
        assert (await client.get("/readyz")).json() == {"status": "ready", "db": "ok"}
        assert (await client.get("/healthz")).json() == {"status": "ok"}

        # Parameterized custom route populates scope["path_params"] and returns 405 on wrong verb
        r_media = await client.put("/v1/media/b1/obj%201")
        assert r_media.status_code == 200
        assert r_media.json() == {"params": {"bucket": "b1", "object_id": "obj 1"}}
        r_media_405 = await client.delete("/v1/media/b1/obj1")
        assert r_media_405.status_code == 405
        assert set(r_media_405.headers["allow"].split(", ")) == {"GET", "PUT"}

        # Stripped prefix mount adjusts path and root_path; boundary-safe
        r_admin = await client.get("/admin/stats")
        assert r_admin.status_code == 200
        assert r_admin.json() == {"sub": "stripped", "path": "/stats", "root_path": "/admin"}
        assert (await client.get("/administrator")).status_code == 404

        # Unstripped mount preserves full wire path for mounted RPC sub-apps
        r_ext = await client.post("/external.v1.StoreService/PutRecord", json={})
        assert r_ext.status_code == 200
        assert r_ext.json() == {"sub": "unstripped", "path": "/external.v1.StoreService/PutRecord"}

        # rpc_prefixes alias serves ConnectRPC and catalog
        r_rpc = await client.post("/rpc/greet.v1.GreetService/Greet", json={"name": "Prefix"})
        assert r_rpc.status_code == 200
        assert r_rpc.json()["message"] == "Hi Prefix"
        assert (await client.get("/rpc/__invariant/tools")).status_code == 200

    await srv.stop()


async def test_asgi_lifespan_startup_shutdown_and_failure_signaling():
    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    register_greet(srv, GreetServicer())
    lifecycle: list[str] = []

    @asynccontextmanager
    async def good_lifespan():
        lifecycle.append("startup")
        try:
            yield
        finally:
            lifecycle.append("shutdown")

    app = srv.asgi_app(lifespan=good_lifespan)
    incoming = iter([{"type": "lifespan.startup"}, {"type": "lifespan.shutdown"}])
    sent: list[dict] = []

    async def receive():
        return next(incoming)

    async def send(msg):
        sent.append(msg)

    await app({"type": "lifespan"}, receive, send)
    assert lifecycle == ["startup", "shutdown"]
    assert sent == [
        {"type": "lifespan.startup.complete"},
        {"type": "lifespan.shutdown.complete"},
    ]

    # Startup failure emits lifespan.startup.failed
    @asynccontextmanager
    async def failing_startup():
        raise RuntimeError("db unreachable")
        yield

    app_fail = srv.asgi_app(lifespan=failing_startup)
    sent_fail: list[dict] = []
    inc_fail = iter([{"type": "lifespan.startup"}])
    await app_fail({"type": "lifespan"}, lambda: _anext(inc_fail), lambda m: _append_async(sent_fail, m))
    assert sent_fail == [{"type": "lifespan.startup.failed", "message": "db unreachable"}]

    # Shutdown failure emits lifespan.shutdown.failed
    @asynccontextmanager
    async def failing_shutdown():
        try:
            yield
        finally:
            raise RuntimeError("close failed")

    app_shut = srv.asgi_app(lifespan=failing_shutdown)
    sent_shut: list[dict] = []
    inc_shut = iter([{"type": "lifespan.startup"}, {"type": "lifespan.shutdown"}])
    await app_shut({"type": "lifespan"}, lambda: _anext(inc_shut), lambda m: _append_async(sent_shut, m))
    assert sent_shut == [
        {"type": "lifespan.startup.complete"},
        {"type": "lifespan.shutdown.failed", "message": "close failed"},
    ]

    await srv.stop()


async def _anext(it):
    return next(it)


async def _append_async(target: list, value):
    target.append(value)


async def test_context_factory_custom_context_and_error_handler_across_transports():
    """Verify context_factory + error_handler enforce auth on Connect, REST, catalog, and descriptor."""

    class AppContext:
        def __init__(self, principal: str):
            self.principal = principal

    seen_principals: list[str] = []

    class AuthServicer(GreetServicer):
        async def Greet(self, request, context):
            seen_principals.append(context.principal)
            return await super().Greet(request, context)

    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    register_greet(srv, AuthServicer())

    async def require_bearer(req_info, proj_ctx):
        del proj_ctx
        auth = req_info.headers.get("authorization", "")
        if not auth.startswith("Bearer "):
            raise InvariantError(grpc.StatusCode.UNAUTHENTICATED, "bearer required")
        return AppContext(auth.removeprefix("Bearer ").strip())

    def format_error(exc: Exception, req_info):
        del req_info
        if isinstance(exc, InvariantError) and exc.code == grpc.StatusCode.UNAUTHENTICATED:
            return HTTPErrorResponse(
                status_code=401,
                payload={"code": "unauthenticated", "message": exc.message},
                headers=(("www-authenticate", 'Bearer realm="example"'),),
            )
        return None

    app = srv.asgi_app(context_factory=require_bearer, error_handler=format_error)
    transport = httpx.ASGITransport(app=app)
    async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
        for method, path, kwargs in (
            ("GET", "/", {}),
            ("GET", "/__invariant/descriptor.binpb", {}),
            ("POST", "/greet.v1.GreetService/Greet", {"json": {"name": "A"}}),
            ("GET", "/v1/greet/A", {}),
        ):
            r = await client.request(method, path, **kwargs)
            assert r.status_code == 401, path
            assert r.headers["www-authenticate"] == 'Bearer realm="example"'

        headers = {"Authorization": "Bearer user-42"}
        assert (await client.get("/", headers=headers)).status_code == 200
        assert (await client.get("/__invariant/descriptor.binpb", headers=headers)).status_code == 200
        assert (
            await client.post("/greet.v1.GreetService/Greet", headers=headers, json={"name": "C"})
        ).status_code == 200
        assert (await client.get("/v1/greet/R", headers=headers)).status_code == 200
        assert seen_principals == ["user-42", "user-42"]

    await srv.stop()


def test_route_and_mount_validation():
    async def noop(scope, receive, send):
        del scope, receive, send

    with pytest.raises(ValueError, match="start with '/'"):
        ASGIRoute("no-slash", noop)
    with pytest.raises(ValueError, match="at least one"):
        ASGIRoute("/ok", noop, methods=())
    with pytest.raises(ValueError, match="start with '/'"):
        ASGIMount("no-slash", noop)
    assert ASGIMount("/sub/", noop).prefix == "/sub"
