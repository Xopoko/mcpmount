# Modified in mcpmount, a project based on openai/mcpfs.
"""A deterministic MCP server for stdio, Streamable HTTP and mounted filesystem tests."""

import base64
import hashlib
import json
import os
import sys
import threading
import time
from collections import Counter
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
    if method == "server/discover":
        if "--legacy" in sys.argv:
            raise KeyError(method)
        return {**CACHE, "supportedVersions": ["2026-07-28"], "capabilities": CAPS}
    if method == "initialize":
        return {
            "protocolVersion": "2025-11-25",
            "capabilities": CAPS,
            "serverInfo": {"name": "fixture", "version": "1"},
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
        names = (
            ["do_stuff"]
            if not params.get("cursor")
            else ["bad/tool", "lookup", "fail", "rpc_error", "result_format"]
        )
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
                        else {}
                    ),
                }
                for name in names
            ],
        }
        if names == ["do_stuff"]:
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


class Handler(BaseHTTPRequestHandler):
    """Serve stateful Streamable HTTP with JSON and event-stream responses."""

    replay: ClassVar[dict[str, bytes]] = {}
    replay_lock = threading.Lock()

    def log_message(self, *args):
        """Keep expected requests out of the test output."""

    def authorized(self):
        if "--require-token-file" not in sys.argv:
            return True
        token = Path(sys.argv[sys.argv.index("--require-token-file") + 1]).read_text().strip()
        if self.headers.get("Authorization") == f"Bearer {token}":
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
        if self.path == "/mcp" and self.headers.get("Mcp-Session-Id") == "fixture":
            with self.replay_lock:
                reply = self.replay.pop(self.headers.get("Last-Event-ID"), None)
            if reply is not None:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b"data: " + reply + b"\n\n")
                return
        self.send_error(405)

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
        if (
            method not in {"server/discover", "initialize"}
            and self.headers.get("Mcp-Session-Id") != "fixture"
        ):
            self.send_error(400)
            return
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
        if method == "server/discover":
            reply["error"] = {"code": -32601, "message": "use initialize"}
        else:
            reply["result"] = dispatch(method, params)
        encoded = json.dumps(reply).encode()
        self.send_response(200)
        if method == "initialize":
            self.send_header("Mcp-Session-Id", "fixture")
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
    reply_lock = threading.Lock()
    gate = Path(sys.argv[sys.argv.index("--hold-tool") + 1]) if "--hold-tool" in sys.argv else None
    request_log = (
        Path(sys.argv[sys.argv.index("--request-log") + 1]) if "--request-log" in sys.argv else None
    )
    startup = Path(sys.argv[sys.argv.index("--hold-discovery") + 1]) if "--hold-discovery" in sys.argv else None
    exit_marker = Path(sys.argv[sys.argv.index("--exit-marker") + 1]) if "--exit-marker" in sys.argv else None
    stalled = Path(sys.argv[sys.argv.index("--stall-on-call") + 1]) if "--stall-on-call" in sys.argv else None
    flooded = Path(sys.argv[sys.argv.index("--flood-stderr") + 1]) if "--flood-stderr" in sys.argv else None

    def send(message):
        with reply_lock:
            print(json.dumps(message), flush=True)

    def send_held(reply):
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
        if gate and method == "tools/call" and params["name"] == "do_stuff":
            threading.Thread(target=send_held, args=(reply,), daemon=True).start()
        else:
            send(reply)
        if flooded and method == "tools/list" and params.get("cursor"):
            threading.Thread(target=flood_stderr, daemon=True).start()
        if method == "tools/list" and "--stop-reading" in sys.argv:
            while True:
                time.sleep(20)
    if exit_marker:
        exit_marker.touch()


if __name__ == "__main__":
    if "--http" in sys.argv:
        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            print(server.server_port, flush=True)
            server.serve_forever()
    else:
        serve_stdio()
