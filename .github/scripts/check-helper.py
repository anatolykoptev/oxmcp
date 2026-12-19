import json
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

binary, old, new = (Path(arg).resolve() for arg in sys.argv[1:])
with tempfile.TemporaryDirectory(dir="/tmp") as root:
    for label, helper, expected in [("legacy",old, "#!/bin/bash"),("current",new," script"),("long path",new,"#!/bin/bash")]:
        base = Path(root) / label
        base.mkdir()
        cli = base / "oxmcp"
        shutil.copy2(binary, cli)
        shutil.copy2(helper, base / "oxmcp-tool")
        target = base / "mount"
        process = subprocess.Popen([cli, "mount", "--cache-dir", base/"cache", "stdio://", target, "--", "python3", Path("tests/mcp_server.py").resolve(), "--tools-only"], stdin=subprocess.DEVNULL)
        try:
            tool = target / "tools/do_stuff"
            for _ in range(300):
                assert process.poll() is None
                if tool.is_file(): break
                time.sleep(.1)
            header = tool.read_bytes().splitlines()[0].decode()
            assert header.endswith(expected), header
            assert b"SYNOPSIS" in subprocess.check_output([tool,"--help"], timeout=20)
            assert json.loads(subprocess.check_output([tool,"--foo=37"], timeout=20))["foo"] == 37
            print("PASS: mounted helper",label)
        finally:
            process.terminate()
            assert process.wait(timeout=30) == 0
