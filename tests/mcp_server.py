# Modified in mcpmount, a project based on openai/mcpfs.
# Modified in OxMCP.
"""A deterministic MCP server for stdio, Streamable HTTP and mounted filesystem tests."""

import base64
import hashlib
import json
import os
import secrets
import socket
import sys
import threading
import time
from collections import Counter
import socketserver
import subprocess
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import ClassVar

DOC = "---\nname: demo\ndescription: Fixture skill\n---\n# Demo\n"
SKILL = "skill://org/demo/SKILL.md"
NATIVE = "repo://team/manual/SKILL.md"
DYNAMIC = "skill://live/SKILL.md"
WATCHED = "cache://fixture/shared"
OTHER_WATCHED = "cache://fixture/default"
WATCH_READY = "cache://fixture/watch_ready"
WATCH_UPDATE = "cache://fixture/watch_update"
WATCH_SCAN = [f"cache://fixture/scan{n}" for n in range(12)]
FILES = {SKILL: DOC, "skill://org/demo/ref/a.txt": "support\n", NATIVE: "# Native\n"}
FIXTURE_NAME = (
    sys.argv[sys.argv.index("--fixture-name") + 1] if "--fixture-name" in sys.argv else ""
)
WRITABLE_LOOKUP = (
    Path(sys.argv[sys.argv.index("--writable-lookup") + 1])
    if "--writable-lookup" in sys.argv
    else None
)
UNIQUE_SKILL = f"skill://org/{FIXTURE_NAME}_only/SKILL.md"
if FIXTURE_NAME:
    FILES[SKILL] += f"Server: {FIXTURE_NAME}\n"
    FILES["skill://org/demo/ref/a.txt"] = f"Support: {FIXTURE_NAME}\n"
    FILES[UNIQUE_SKILL] = f"---\nname: {FIXTURE_NAME}_only\ndescription: Fixture skill\n---\n"

SCHEMA = {
    "type": "object",
    "properties": {
        "value": {"type": "string"},
        "foo": {"type": "integer", "description": "An item count."},
        "enabled": {"type": "boolean"},
        "pretty": {"type": "boolean"},
    },
}
RESULTS = {
    "null": {"structuredContent": None, "content": [{"type": "text", "text": "fallback"}]},
    "string": {
        "structuredContent": "first\nsecond",
        "content": [{"type": "text", "text": "fallback"}],
    },
    "text": {"content": [{"type": "text", "text": "first\nsecond\r\nlast"}]},
    "annotated": {
        "content": [{"type": "text", "text": "note", "annotations": {"audience": ["user"]}}],
    },
    "mixed": {
        "content": [
            {"type": "text", "text": "first\nsecond"},
            {"type": "image", "data": "AQI=", "mimeType": "image/png"},
        ],
    },
    "large": {"content": [{"type": "text", "text": "x" * 65536}]},
    "error_text": {
        "isError": True,
        "content": [{"type": "text", "text": "boom\nsecond"}],
    },
    "image_large": {
        "content": [
            {
                "type": "image",
                "data": base64.b64encode(bytes(range(256)) * 16).decode(),
                "mimeType": "image/png",
            }
        ],
    },
}
CAPS = {
    "resources": {},
    "tools": {},
    "extensions": {"io.modelcontextprotocol/skills": {"directoryRead": True}},
}
if "--empty-skills-extension" in sys.argv:
    CAPS["extensions"] = {"io.modelcontextprotocol/skills": {}}
elif "--tools-only" in sys.argv:
    CAPS = {"tools": {}}
elif "--resources-only" in sys.argv:
    CAPS = {"resources": {}}
if "--watch" in sys.argv:
    CAPS["resources"]["subscribe"] = True
if "--watch-tools" in sys.argv:
    CAPS["tools"]["listChanged"] = True
TOOL_CHANGE = Path(sys.argv[sys.argv.index("--tool-change") + 1]) if "--tool-change" in sys.argv else None
CACHE = {"resultType": "complete", "ttlMs": 0, "cacheScope": "private"}
EXTENSION_META = (
    {"_meta": {"fixture.example/discovery": True}} if "--extension-meta" in sys.argv else {}
)
READS = Counter()


def resource(uri, **extra):
    return {"uri": uri, "name": uri.rsplit("/", 1)[-1], **extra}


def skill(uri, files):
    manifest = []
    for file in files:
        data = FILES[file].encode()
        manifest.append(
            {"uri": file, "size": len(data), "digest": "sha256:" + hashlib.sha256(data).hexdigest()}
        )
    return {
        "uri": uri,
        "frontmatter": {"name": uri.split("/")[-2], "description": "Fixture skill"},
        "resources": manifest,
    }


def dispatch(method, params):
    if "--empty-lists" in sys.argv and method in {"resources/list", "tools/list", "skills/list"}:
        return {**CACHE, method.split("/")[0]: []}
    guide = {"instructions": flag_value("--instructions")} if "--instructions" in sys.argv else {}
    if method == "server/discover":
        if "--legacy" in sys.argv:
            raise KeyError(method)
        versions = flag_value("--discover-supports").split(",") if "--discover-supports" in sys.argv else ["2026-07-28"]
        return {**CACHE, "supportedVersions": versions, "capabilities": CAPS, **guide}
    if method == "initialize":
        version = "2025-11-25"
        if "--protocol-ceiling" in sys.argv:
            # A server answers the offered version when it knows it, else its newest.
            version = min(params["protocolVersion"], flag_value("--protocol-ceiling"))
        return {
            "protocolVersion": version,
            "capabilities": CAPS,
            "serverInfo": {"name": "fixture", "version": "1"},
            **guide,
        }
    if method == "resources/list":
        if not params.get("cursor"):
            return {
                **CACHE,
                "resources": [
                    resource(
                        "foo://a/b/c",
                        name="Nested guide",
                        description="Paginated resource note",
                        mimeType="text/plain",
                    )
                ],
                "nextCursor": "r2",
            }
        assert params["cursor"] == "r2"
        uris = [
            "foo://a/b",
            "foo://a/blob",
            "foo://a/multi",
            "foo://a/../odd?x/a",
            "foo://a/unreadable",
            WATCHED,
            "cache://fixture/zero",
            "cache://fixture/short",
            OTHER_WATCHED,
        ]
        if "--watch" in sys.argv:
            uris.extend([WATCH_READY, WATCH_UPDATE, *WATCH_SCAN])
        if "--large-resource" in sys.argv:
            uris.append("foo://a/large")
        if "--wide-directory" in sys.argv:
            uris.extend(f"foo://wide/entry_{n:04d}_{'x' * 72}" for n in range(520))
        return {**CACHE, "resources": [resource(uri) for uri in uris]}
    if method == "skills/list":
        if params.get("cursor") is None:
            return {
                **CACHE,
                **EXTENSION_META,
                "skills": [skill(SKILL, [SKILL, "skill://org/demo/ref/a.txt"])],
                "nextCursor": 2 if "--invalid-skills-cursor" in sys.argv else "s2",
            }
        assert params["cursor"] == "s2"
        dynamic = {
            "uri": DYNAMIC,
            "frontmatter": {"name": "live", "description": "dynamic"},
            "resources": "dynamic",
        }
        skills = [skill(NATIVE, [NATIVE]), dynamic]
        if FIXTURE_NAME:
            skills.append(skill(UNIQUE_SKILL, [UNIQUE_SKILL]))
        return {**CACHE, **EXTENSION_META, "skills": skills}
    if method == "resources/directory/read":
        if params["uri"] == "skill://live":
            if EXTENSION_META:
                if params.get("cursor") is None:
                    digest = hashlib.sha256((DYNAMIC + "\n").encode()).hexdigest()
                    return {
                        **CACHE,
                        **EXTENSION_META,
                        "resources": [resource(DYNAMIC, digest="sha256:" + digest)],
                        "nextCursor": "d2",
                    }
                assert params["cursor"] == "d2"
                return {
                    **CACHE,
                    **EXTENSION_META,
                    "resources": [{"uri": "skill://live/refs", "mimeType": "inode/directory"}],
                }
            return {
                **CACHE,
                "resources": [
                    resource(DYNAMIC),
                    resource("skill://live/refs", mimeType="inode/directory"),
                ],
            }
        assert params["uri"] == "skill://live/refs"
        return {**CACHE, "resources": [resource("skill://live/refs/today", mimeType="text/plain")]}
    if method == "tools/list":
        if "--empty-tools-while" in sys.argv and Path(flag_value("--empty-tools-while")).exists():
            return {**CACHE, "tools": []}
        if "--fail-tools-page-2" in sys.argv and params.get("cursor"):
            raise KeyError("tools page 2")
        names = (
            ["do_stuff"]
            if not params.get("cursor")
            else ["bad/tool", "lookup", "fail", "rpc_error", "result_format"]
        )
        if "--guide-collision" in sys.argv:
            names.append("oxmcp_guide")
        if TOOL_CHANGE and TOOL_CHANGE.exists():
            if params.get("cursor"):
                names.append("blocked")
            else:
                names[names.index("do_stuff")] = "new_tool"
        if FIXTURE_NAME and params.get("cursor"):
            names.append(f"{FIXTURE_NAME}_only")
        result = {
            **CACHE,
            "tools": [
                {
                    "name": name,
                    "description": "Return the arguments",
                    "inputSchema": {"type": "object", "properties": {}}
                    if name == "bad/tool"
                    else SCHEMA,
                    **({"outputSchema": SCHEMA} if name != "result_format" else {}),
                    **(
                        {"annotations": {"readOnlyHint": True}}
                        if name in {"lookup", "fail", "rpc_error"}
                        and not (name == "lookup" and WRITABLE_LOOKUP and WRITABLE_LOOKUP.exists())
                        else {}
                    ),
                }
                for name in names
            ],
        }
        if "--changed-input" in sys.argv and Path(flag_value("--changed-input")).exists():
            for tool in result["tools"]:
                if tool["name"] == "lookup":
                    tool["inputSchema"] = {**SCHEMA, "required": ["foo"]}
        if "--changed-description" in sys.argv and Path(flag_value("--changed-description")).exists():
            for tool in result["tools"]:
                if tool["name"] == "lookup":
                    tool["description"] = "Look up a record"
        if "--route-options" in sys.argv and params.get("cursor"):
            for i in range(9):
                result["tools"].append({
                    "name": f"read{i}", "inputSchema": {"type": "object", "properties": {}},
                    "annotations": {"readOnlyHint": True},
                })
        if "--session-options" in sys.argv and params.get("cursor"):
            for name, fields in (
                ("explicit_session", {"properties": {"session": {"type": "boolean"}}}),
                ("extra_session", {"additionalProperties": {"type": ["boolean", "string"]}}),
                ("string_session", {"properties": {"session": {"type": "string"}}}),
            ):
                result["tools"].append({"name": name, "inputSchema": {"type": "object", **fields}})
        if names in (["do_stuff"], ["new_tool"]):
            result["nextCursor"] = "t2"
        return result
    if method == "resources/read":
        uri = params["uri"]
        if "--slow-requests" in sys.argv and uri == "cache://fixture/default":
            time.sleep(0.6)
        if uri.startswith("cache://"):
            READS[uri] += 1
            count = str(READS[uri])
            text = f"{FIXTURE_NAME}:{count}" if FIXTURE_NAME else count
            hints = dict(CACHE, ttlMs=30000)
            if uri.endswith("/zero"):
                hints["ttlMs"] = 0
            elif uri.endswith("/short"):
                hints["ttlMs"] = 40
            elif uri.endswith("/default"):
                del hints["ttlMs"]
            return {
                **hints,
                "contents": [{"uri": uri, "text": text, "mimeType": "text/plain"}],
            }
        if uri.endswith("unreadable"):
            raise KeyError(uri)
        if uri == "foo://a/large" and "--large-resource" in sys.argv:
            return {**CACHE, "contents": [{"uri": uri, "text": "x" * (8 * 1024 * 1024)}]}
        if uri.endswith("/blob"):
            part = {
                "blob": base64.b64encode(bytes(range(256)) * 40).decode(),
                "mimeType": "application/octet-stream",
            }
        elif uri.endswith("/multi"):
            return {**CACHE, "contents": [{"uri": uri, "text": "one"}, {"uri": uri, "text": "two"}]}
        else:
            text = FILES.get(uri, uri + "\n")
            if uri == SKILL and "--corrupt" in sys.argv:
                text = text.upper()
            part = {"text": text}
        return {**CACHE, "contents": [{"uri": uri, **part}]}
    if method == "tools/call":
        if "--call-log" in sys.argv:
            with open(sys.argv[sys.argv.index("--call-log") + 1], "a") as log:
                print(params["name"], file=log)
        name = params["name"]
        if name == "rpc_error":
            raise KeyError("tool rpc error")
        arguments = params["arguments"]
        if "--slow-requests" in sys.argv and name == "do_stuff":
            time.sleep(0.6)
        if name == "result_format":
            return {"resultType": "complete", **RESULTS[arguments["value"]]}
        text = f"{FIXTURE_NAME}:{name}" if FIXTURE_NAME else name
        return {
            "resultType": "complete",
            "isError": name == "fail",
            "content": [{"type": "text", "text": text}],
            "structuredContent": {**arguments, "fixture": text} if FIXTURE_NAME else arguments,
        }
    raise KeyError(method)


def flag_value(name):
    return sys.argv[sys.argv.index(name) + 1]


class Session:
    """The one HTTP session id this process accepts.

    Without --session per-process it is the constant "fixture" and a wrong id is 400. With it, the id is
    random per process, and a request carrying any other id is 404, as a restarted stateful server answers.
    """

    per_process = "--session" in sys.argv and flag_value("--session") == "per-process"
    lock = threading.Lock()
    current = secrets.token_hex(8) if per_process else "fixture"

    @classmethod
    def issue(cls):
        """The id `initialize` returns; a forgotten session gets a new one."""
        with cls.lock:
            if cls.current is None:
                cls.current = secrets.token_hex(8)
            return cls.current

    @classmethod
    def forget(cls):
        with cls.lock:
            cls.current = None

    @classmethod
    def accepts(cls, presented):
        with cls.lock:
            return cls.current is not None and presented == cls.current


class DropAfterDispatch:
    """--drop-after-dispatch sse|reset: break the response of the first tools/call, once."""

    mode = flag_value("--drop-after-dispatch") if "--drop-after-dispatch" in sys.argv else None
    lock = threading.Lock()

    @classmethod
    def take(cls):
        with cls.lock:
            mode, cls.mode = cls.mode, None
            return mode


class Handler(BaseHTTPRequestHandler):
    """Serve stateful Streamable HTTP with JSON and event-stream responses."""

    replay: ClassVar[dict[str, bytes]] = {}
    replay_lock = threading.Lock()

    def log_message(self, *args):
        """Keep expected requests out of the test output."""

    def authorized(self):
        if "--require-token-file" not in sys.argv:
            return True
        tokens = Path(sys.argv[sys.argv.index("--require-token-file") + 1]).read_text().split()
        if self.headers.get("Authorization") in {f"Bearer {token}" for token in tokens}:
            return True
        if "--auth-log" in sys.argv:
            with open(sys.argv[sys.argv.index("--auth-log") + 1], "a") as log:
                print(self.command, file=log)
        self.send_response(401)
        self.end_headers()
        return False

    def do_GET(self):
        if not self.authorized():
            return
        if (
            Session.per_process
            and self.path == "/mcp"
            and self.headers.get("Mcp-Session-Id")
            and not Session.accepts(self.headers.get("Mcp-Session-Id"))
        ):
            self.refuse_get(404)
            return
        if self.path == "/mcp" and Session.accepts(self.headers.get("Mcp-Session-Id")):
            with self.replay_lock:
                reply = self.replay.pop(self.headers.get("Last-Event-ID"), None)
            if reply is not None:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b"data: " + reply + b"\n\n")
                return
        self.refuse_get(405)

    def refuse_get(self, status):
        """Send the refusal; a Last-Event-ID resume GET also logs the status actually sent."""
        if "--request-log" in sys.argv and self.headers.get("Last-Event-ID"):
            with open(flag_value("--request-log"), "a") as log:
                print("GET Last-Event-ID", status, file=log)
        self.send_error(status)

    def do_DELETE(self):
        """Close the Streamable HTTP session."""
        if not self.authorized():
            return
        self.send_response(200)
        self.end_headers()

    def do_POST(self):
        """Require the negotiated session header on requests after initialization."""
        if not self.authorized():
            return
        if self.path != "/mcp":
            self.send_error(404)
            return
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        method = req["method"]
        if "--offline-while" in sys.argv:
            try:
                offline = open(flag_value("--offline-while"), "r+")
            except FileNotFoundError:
                pass
            else:
                with offline:
                    offline.write(self.path)
                self.send_error(503)
                return
        if "--token-log" in sys.argv:
            # The first 12 hex digits of the SHA-256 of the bearer token, never the token.
            sent = self.headers.get("Authorization", "").removeprefix("Bearer ")
            with open(flag_value("--token-log"), "a") as log:
                print(method, hashlib.sha256(sent.encode()).hexdigest()[:12], file=log)
        if (
            "--refuse" in sys.argv
            and method == flag_value("--refuse")
            and Path(sys.argv[sys.argv.index("--refuse") + 3]).exists()
        ):
            # --refuse METHOD STATUS MARKER: while MARKER exists, answer METHOD with STATUS and a
            # JSON-RPC error body, and no WWW-Authenticate header.
            status = int(sys.argv[sys.argv.index("--refuse") + 2])
            body = json.dumps(
                {"jsonrpc": "2.0", "id": req.get("id"), "error": {"code": -32001, "message": "refused"}}
            ).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if method not in {"server/discover", "initialize"} and not Session.accepts(
            self.headers.get("Mcp-Session-Id")
        ):
            self.send_error(404 if Session.per_process else 400)
            return
        if "--request-log" in sys.argv:
            with open(flag_value("--request-log"), "a") as log:
                print(method, file=log)
        if "id" not in req:
            self.send_response(202)
            self.end_headers()
            return
        params = req.get("params", {})
        if (
            "--stall-post" in sys.argv and method == "tools/call" and params["name"] == "do_stuff"
        ) or ("--stall-resource-post" in sys.argv and method == "resources/read"):
            print("stalled", flush=True)
            threading.Event().wait(30)
            return
        reply = {"jsonrpc": "2.0", "id": req["id"]}
        if method == "server/discover" and "--discover-supports" not in sys.argv:
            reply["error"] = {"code": -32601, "message": "use initialize"}
        else:
            reply["result"] = dispatch(method, params)
        drop = DropAfterDispatch.take() if method == "tools/call" else None
        if drop:
            if "--expire-session-after-drop" in sys.argv:
                Session.forget()
            if drop in {"sse", "sse-id"}:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                if drop == "sse-id":
                    # An event id with no result: the client resumes this request with a
                    # Last-Event-ID GET, which a forgotten session answers with 404.
                    self.wfile.write(b"id: dropped-1\nretry: 0\n\n")
                self.wfile.flush()
            self.close_connection = True
            self.connection.shutdown(socket.SHUT_RDWR)
            return
        if "--swap-after" in sys.argv and method == flag_value("--swap-after"):
            # Replace OLD with NEW before the reply, so the client's next request sees it.
            swap = sys.argv.index("--swap-after")
            os.replace(sys.argv[swap + 2], sys.argv[swap + 3])
        encoded = json.dumps(reply).encode()
        self.send_response(200)
        if method == "initialize":
            self.send_header("Mcp-Session-Id", Session.issue())
        if method == "initialize" or "--http-json" in sys.argv:
            self.send_header("Content-Type", "application/json")
        else:
            self.send_header("Content-Type", "text/event-stream")
            if (
                "--resume-extension" in sys.argv
                and method == "skills/list"
                and not params.get("cursor")
            ):
                event_id = f"skills-{req['id']}"
                with self.replay_lock:
                    self.replay[event_id] = encoded
                encoded = f"id: {event_id}\nretry: 0\n\n".encode()
            else:
                encoded = b"event: message\ndata: " + encoded + b"\n\n"
        self.end_headers()
        self.wfile.write(encoded)


def serve_stdio():
    subscriptions = {}
    tool_subscription = None
    reply_lock = threading.Lock()
    gate = Path(sys.argv[sys.argv.index("--hold-tool") + 1]) if "--hold-tool" in sys.argv else None
    list_gate = Path(flag_value("--hold-list")) if "--hold-list" in sys.argv else None
    page_gate = Path(flag_value("--hold-next-page")) if "--hold-next-page" in sys.argv else None
    request_log = (
        Path(sys.argv[sys.argv.index("--request-log") + 1]) if "--request-log" in sys.argv else None
    )
    startup = Path(sys.argv[sys.argv.index("--hold-discovery") + 1]) if "--hold-discovery" in sys.argv else None
    exit_marker = Path(sys.argv[sys.argv.index("--exit-marker") + 1]) if "--exit-marker" in sys.argv else None
    stalled = Path(sys.argv[sys.argv.index("--stall-on-call") + 1]) if "--stall-on-call" in sys.argv else None
    flooded = Path(sys.argv[sys.argv.index("--flood-stderr") + 1]) if "--flood-stderr" in sys.argv else None
    if "--spawn-child" in sys.argv:
        # Everything after the flag is the child's command. The child stays in this server's
        # process group, and its PID goes next to the exit marker.
        child = subprocess.Popen(
            sys.argv[sys.argv.index("--spawn-child") + 1 :],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        Path(f"{exit_marker}.child").write_text(str(child.pid))

    def send(message):
        with reply_lock:
            print(json.dumps(message), flush=True)

    def send_held(reply, gate):
        (gate / "started").touch()
        deadline = time.monotonic() + 20
        while not (gate / "release").exists():
            if time.monotonic() >= deadline:
                return
            time.sleep(0.01)
        send(reply)

    def flood_stderr():
        flooded.touch()
        sys.stderr.buffer.write(b"x" * (1024 * 1024))
        sys.stderr.buffer.flush()

    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        if request_log:
            with request_log.open("a") as log:
                print(method, file=log)
        if method == "resources/list" and "--hold-resources" in sys.argv:
            Path(flag_value("--hold-resources")).touch()
            continue
        if startup and method == "tools/list":
            startup.touch()
            continue
        params = request.get("params", {})
        if stalled and method == "tools/call":
            stalled.write_text(str(os.getpid()))
            while True:
                time.sleep(20)
        if "id" not in request:
            if method == "notifications/cancelled":
                subscriptions = {
                    uri: meta
                    for uri, meta in subscriptions.items()
                    if meta.get("io.modelcontextprotocol/subscriptionId") != params["requestId"]
                }
            continue
        reply = {"jsonrpc": "2.0", "id": request["id"]}
        if "--watch-tools" in sys.argv and method == "subscriptions/listen":
            requested = params["notifications"]
            assert requested["toolsListChanged"]
            tool_subscription = {"io.modelcontextprotocol/subscriptionId": request["id"]}
            send({
                "jsonrpc": "2.0",
                "method": "notifications/subscriptions/acknowledged",
                "params": {"notifications": requested, "_meta": tool_subscription},
            })
            continue
        if "--watch" in sys.argv:
            if method == "subscriptions/listen":
                requested = params["notifications"]
                meta = {"io.modelcontextprotocol/subscriptionId": request["id"]}
                subscriptions.update(
                    (uri, meta) for uri in requested.get("resourceSubscriptions", [])
                )
                assert len(subscriptions) <= 8
                send(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/subscriptions/acknowledged",
                        "params": {"notifications": requested, "_meta": meta},
                    }
                )
                continue
            if method == "resources/subscribe":
                subscriptions[params["uri"]] = {}
                assert len(subscriptions) <= 8
                send({**reply, "result": {}})
                continue
            if method == "resources/unsubscribe":
                subscriptions.pop(params["uri"], None)
                send({**reply, "result": {}})
                continue
            if method == "resources/read" and params["uri"] in {WATCH_READY, WATCH_UPDATE}:
                uri = params["uri"]
                subscribed = WATCHED in subscriptions
                if subscribed and uri == WATCH_UPDATE:
                    send(
                        {
                            "jsonrpc": "2.0",
                            "method": "notifications/resources/updated",
                            "params": {"uri": WATCHED, "_meta": subscriptions[WATCHED]},
                        }
                    )
                status = "subscribed" if subscribed else "waiting"
                if uri == WATCH_READY:
                    status = json.dumps(sorted(subscriptions))
                reply["result"] = {**CACHE, "contents": [{"uri": uri, "text": status}]}
                send(reply)
                continue
        try:
            reply["result"] = dispatch(method, params)
        except KeyError as exc:
            reply["error"] = {"code": -32601, "message": str(exc)}
        if TOOL_CHANGE and method == "tools/call" and params["name"] == "do_stuff":
            TOOL_CHANGE.touch()
            if "--watch-tools" in sys.argv and ("--legacy" in sys.argv or tool_subscription):
                send({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed",
                    "params": {"_meta": tool_subscription} if tool_subscription else {},
                })
        if page_gate and method == "tools/list" and params.get("cursor") and (page_gate / "armed").exists():
            threading.Thread(target=send_held, args=(reply, page_gate), daemon=True).start()
            page_gate = None
        elif list_gate and method == "tools/list":
            send_held(reply, list_gate)
        elif gate and method == "tools/call" and params["name"] == "do_stuff":
            threading.Thread(target=send_held, args=(reply, gate), daemon=True).start()
        else:
            send(reply)
        if tool_subscription and TOOL_CHANGE and method == "tools/list" and params.get("cursor"):
            TOOL_CHANGE.with_suffix(".subscribed").touch()
        if flooded and method == "tools/list" and params.get("cursor"):
            threading.Thread(target=flood_stderr, daemon=True).start()
        if (method == "tools/list" and "--stop-reading" in sys.argv) or (
            method == "resources/list" and "--stop-after-resources" in sys.argv
        ):
            while True:
                time.sleep(20)
    if exit_marker:
        exit_marker.touch()


class LoopbackHTTPServer(ThreadingHTTPServer):
    """HTTPServer.server_bind calls socket.getfqdn(), a reverse-DNS lookup that
    can stall for many seconds on hosted macOS runners. The fixture only ever
    binds 127.0.0.1, so it skips the lookup."""

    # A restart on the same --port binds while the old socket is in TIME_WAIT.
    allow_reuse_address = True

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = host
        self.server_port = port


if __name__ == "__main__":
    if "--http" in sys.argv:
        with LoopbackHTTPServer(
            ("127.0.0.1", int(flag_value("--port")) if "--port" in sys.argv else 0), Handler
        ) as server:
            print(server.server_port, flush=True)
            server.serve_forever()
    else:
        serve_stdio()
