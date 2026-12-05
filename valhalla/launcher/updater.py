"""Stable GitHub release discovery and verified AppImage replacement."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import tempfile
from urllib.request import Request, urlopen

API = "https://api.github.com/repos/DekompileDisDih/vice-xmem/releases/latest"
ASSET = "Valhalla-x86_64.AppImage"


def fetch(url):
    request = Request(url, headers={"Accept": "application/vnd.github+json", "User-Agent": "Valhalla-launcher"})
    with urlopen(request, timeout=30) as response:
        return response.read()


def latest():
    release = json.loads(fetch(API))
    assets = {asset["name"]: asset for asset in release.get("assets", [])}
    if ASSET not in assets or ASSET + ".sha256" not in assets:
        raise ValueError("The latest release does not contain an AppImage and checksum.")
    return {"version": release["tag_name"], "notes": release.get("body") or "No release notes.",
            "url": assets[ASSET]["browser_download_url"],
            "checksum_url": assets[ASSET + ".sha256"]["browser_download_url"]}


def install(release, target):
    target = Path(target)
    checksum = fetch(release["checksum_url"]).decode("ascii").split()[0].lower()
    if len(checksum) != 64 or any(c not in "0123456789abcdef" for c in checksum):
        raise ValueError("Invalid update checksum")
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, name = tempfile.mkstemp(prefix=".valhalla-update-", dir=target.parent)
    try:
        digest = hashlib.sha256()
        request = Request(release["url"], headers={"User-Agent": "Valhalla-launcher"})
        with os.fdopen(fd, "wb") as out, urlopen(request, timeout=60) as response:
            while True:
                chunk = response.read(1024 * 1024)
                if not chunk:
                    break
                digest.update(chunk)
                out.write(chunk)
            out.flush()
            os.fsync(out.fileno())
        if digest.hexdigest() != checksum:
            raise ValueError("Update checksum does not match")
        os.chmod(name, 0o755)
        if target.exists():
            backup_fd, backup_name = tempfile.mkstemp(prefix=target.name + ".previous-", dir=target.parent)
            os.close(backup_fd)
            try:
                shutil.copy2(target, backup_name)
            except OSError:
                os.unlink(backup_name)
                raise
        os.replace(name, target)
    finally:
        if os.path.exists(name):
            os.unlink(name)
