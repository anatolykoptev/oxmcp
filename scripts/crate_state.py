"""Report whether a crate is published, checking the contents of the vendored fork."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib


CURL = ["curl", "-q", "-sS", "--max-time", "30", "-A", "oxmcp-release-ci"]


def lookup(name, version, metadata):
    url = f"https://crates.io/api/v1/crates/{name}/{version}"
    for attempt in range(1, 6):
        reply = subprocess.run([*CURL, "-o", metadata, "-w", "%{http_code}", url],
                               stdout=subprocess.PIPE, text=True)
        if reply.returncode == 0:
            if reply.stdout == "404":
                return None
            if reply.stdout == "200":
                record = json.loads(metadata.read_bytes())["version"]
                if ((record["crate"], record["num"]) != (name, version)
                        or record["yanked"] is not False):
                    sys.exit(f"Unexpected or yanked crates.io record for {name} {version}")
                if not re.fullmatch(r"[0-9a-f]{64}", record["checksum"]):
                    sys.exit(f"Invalid checksum for {name} {version}")
                return record["checksum"]
        print(f"Lookup of {name} {version} failed on attempt {attempt} of 5", file=sys.stderr)
        if attempt < 5:
            time.sleep(attempt * 10)
    sys.exit(f"Cannot determine whether {name} {version} is published")


def contents(path, root):
    # Read regular files in place. Never extract registry paths onto the runner.
    files = {}
    with tarfile.open(path, "r:gz") as archive:
        for entry in archive:
            prefix, _, name = entry.name.partition("/")
            if (prefix != root or not entry.isfile() or name in files
                    or any(part in ("", ".", "..") for part in name.split("/"))):
                sys.exit(f"Unexpected package entry {entry.name!r}")
            data = archive.extractfile(entry).read()
            # Cargo regenerates this manifest. Compare every field and keep
            # Cargo.toml.orig, Cargo.lock and all other files byte-for-byte.
            files[name] = tomllib.loads(data.decode()) if name == "Cargo.toml" else data
    if not {"Cargo.toml", "Cargo.toml.orig", "Cargo.lock"} <= files.keys():
        sys.exit(f"Incomplete package {path.name}")
    files.pop(".cargo_vcs_info.json", None)
    return files


def compare_fork(manifest, name, version, checksum, work):
    root = f"{name}-{version}"
    published = work / "published.crate"
    subprocess.run([*CURL, "--fail", "--retry", "4", "-o", published,
                    f"https://static.crates.io/crates/{name}/{root}.crate"], check=True)
    if hashlib.sha256(published.read_bytes()).hexdigest() != checksum:
        sys.exit(f"Checksum mismatch for {root}.crate")
    if not manifest.with_name("Cargo.lock").is_file():
        sys.exit(f"Missing Cargo.lock next to {manifest}")
    subprocess.run(["cargo", "package", "--locked", "--no-verify",
                    "--manifest-path", manifest, "--target-dir", work], check=True, stdout=sys.stderr)
    remote = contents(published, root)
    local = contents(work / "package" / f"{root}.crate", root)
    changed = sorted(key for key in remote.keys() | local.keys()
                     if remote.get(key) != local.get(key))
    if changed:
        sys.exit(f"Files differ from {root}.crate: {changed!r}. Bump the {name} version.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--package", nargs=2, metavar=("NAME", "VERSION"))
    source.add_argument("--fork", type=Path, metavar="MANIFEST")
    args = parser.parse_args()
    if args.fork:
        package = tomllib.loads(args.fork.read_text(encoding="utf-8"))["package"]
        name, version = package["name"], package["version"]
    else:
        name, version = args.package
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        checksum = lookup(name, version, work / "version.json")
        if checksum is None:
            print("absent")
            return
        if args.fork:
            compare_fork(args.fork, name, version, checksum, work)
        print("published")


if __name__ == "__main__":
    main()
