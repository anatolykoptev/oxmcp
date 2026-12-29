"""Pack a release deterministically and add only missing assets on a rerun."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def checksum_text(archive, sha256):
    return f"{sha256}  {archive.name}\n".encode("ascii")


def check_glibc(folder):
    floor = json.loads(Path("npm/lib/platforms.json").read_text())["glibcFloor"]
    for binary in Path("scripts/release-packages").read_text().split():
        headers = subprocess.check_output(
            ["readelf", "--version-info", folder / binary],
            text=True, env={**os.environ, "LC_ALL": "C"},
        )
        needs = set(re.findall(r"\bName: GLIBC_(\S+)", headers))
        if not needs:
            sys.exit(f"Missing GLIBC requirements for {binary}")
        for need in needs:
            if (not re.fullmatch(r"\d+\.\d+(?:\.\d+)?", need)
                    or list(map(int, need.split("."))) > [*floor, 0]):
                sys.exit(f"{binary} requires GLIBC_{need} beyond the npm floor {floor}")


def pack(folder, archive, checksum):
    if folder.name.endswith("-linux-gnu"):
        check_glibc(folder)
    # Repeated packaging of identical files must not change a checksum just
    # because tar, gzip or the runner recorded another time, owner or order.
    with gzip.GzipFile(archive, "wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tar:
            for path in [folder, *sorted(folder.rglob("*"))]:
                entry = tar.gettarinfo(path, arcname=str(path.relative_to(folder.parent)))
                entry.mtime = entry.uid = entry.gid = 0
                entry.uname = entry.gname = ""
                if entry.isdir():
                    entry.mode = 0o755
                    tar.addfile(entry)
                elif entry.isfile():
                    entry.mode = 0o755 if entry.mode & 0o111 else 0o644
                    with path.open("rb") as data:
                        tar.addfile(entry, data)
                else:
                    sys.exit(f"Unexpected release entry {path}")
    checksum.write_bytes(checksum_text(archive, digest(archive)))


def missing(repo, release, expected):
    pages = json.loads(subprocess.check_output([
        "gh", "api", f"repos/{repo}/releases/{release}/assets", "--paginate", "--slurp",
    ]))
    remaining = expected.copy()
    for page in pages:
        for asset in page:
            name = asset["name"]
            if name not in expected:
                continue
            if (name not in remaining or asset["state"] != "uploaded"
                    or asset.get("digest") != expected[name]):
                sys.exit(f"Cannot verify existing release asset {name}. Refusing to replace it.")
            del remaining[name]
    return list(remaining)


def upload(archive, checksum):
    repo = os.environ["GITHUB_REPOSITORY"]
    release = int(os.environ["RELEASE_ID"])
    actual = digest(archive)
    if checksum.read_bytes() != checksum_text(archive, actual):
        sys.exit(f"Checksum file does not match {archive.name}")
    expected = {archive.name: f"sha256:{actual}", checksum.name: f"sha256:{digest(checksum)}"}
    # Check both members before publishing either one. A concurrent uploader
    # cannot overwrite a name, even between this read and the upload.
    pending = missing(repo, release, expected)
    if pending:
        subprocess.run([
            "gh", "release", "upload", os.environ["TAG"],
            *(archive.parent / name for name in pending), "--repo", repo,
        ], check=True)
        if missing(repo, release, expected):
            sys.exit("Incomplete release asset pair after upload")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["pack", "upload"])
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    archive = args.folder.with_name(f"{args.folder.name}.tar.gz")
    checksum = archive.with_name(f"{archive.name}.sha256")
    if args.action == "pack":
        pack(args.folder, archive, checksum)
    else:
        upload(archive, checksum)
