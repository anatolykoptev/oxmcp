from http.client import HTTPConnection
from pathlib import Path
from tempfile import TemporaryDirectory
import json, os, secrets, socket, subprocess, sys, time

binary = str(Path(sys.argv[1]).resolve())
fixture = str(Path("tests/mcp_server.py").resolve())
with TemporaryDirectory() as tmp:
    root = Path(tmp)
    cache = root / "catalog"
    cache.mkdir(mode=0o700)
    helper = root / "helper"
    helper.write_text('#!/bin/sh\nIFS= read -r value < "' + str(root / "test-token") + '"\nprintf "%s\\n" "$value"\n')
    helper.chmod(0o700)
    token = secrets.token_hex(32)
    with (root / "test-token").open("x", opener=lambda p, f: os.open(p, f, 0o600)) as out:
        out.write(token + "\n")
    starts = root / "starts"
    server = root / "backend"
    server.write_text('#!/bin/sh\necho $$ >> "' + str(starts) + '"\nexec python3 "' + fixture + '" --tools-only\n')
    server.chmod(0o700)

    def pids():
        return [int(s) for s in starts.read_text().splitlines()] if starts.exists() else []

    def rpc(method, params):
        connection = HTTPConnection("127.0.0.1", port, timeout=15)
        try:
            connection.request("POST", "/servers/docs/mcp", json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)),
                               {"Authorization": "Bearer " + token, "Content-Type": "application/json"})
            response = connection.getresponse()
            assert response.status == 200, response.status
            return json.loads(response.read())["result"]
        finally:
            connection.close()

    for cycle in range(2):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        proc = subprocess.Popen([binary, "local", str(port), str(helper), str(cache),
                                 "--idle-timeout", "2", "--server", "docs", "--command", str(server)])
        try:
            for _ in range(150):
                assert proc.poll() is None
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=1):
                        break
                except ConnectionRefusedError:
                    time.sleep(0.1)
            tools = rpc("tools/list", {})["tools"]
            assert len(tools) == 6 and len(pids()) == 1, (len(tools), len(pids()))
            if cycle == 0:
                continue
            for n in [1, 2, 3]:
                reply = rpc("tools/call", {"name": "lookup", "arguments": {"foo": n}})
                assert reply["structuredContent"]["foo"] == n
                assert len(pids()) == (3 if n == 3 else 2)
                if n == 2:
                    for _ in range(100):
                        try:
                            os.kill(pids()[-1], 0)
                        except ProcessLookupError:
                            break
                        time.sleep(0.1)
                    else:
                        raise AssertionError("backend remained after idle timeout")
        finally:
            proc.terminate()
            assert proc.wait(timeout=10) == 0
    print("PASS: cold list, cached list without start, lazy start, reuse, idle exit and restart")
