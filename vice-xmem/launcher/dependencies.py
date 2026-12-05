"""Fetch pinned upstream runtime components into the user's data directory."""
import hashlib
import io
import os
from pathlib import Path
import tarfile
import tempfile
from urllib.request import Request, urlopen
import zipfile

SOURCES = (
    ("DXVK", "https://github.com/doitsujin/dxvk/releases/download/v3.1.1/dxvk-3.1.1.tar.gz", "40565b4a724aadc4433fa4e010b4b23916d9b1f1baeee64e17186db94f54e608", "dxgi.dll"),
    ("DXIL", "https://github.com/microsoft/DirectXShaderCompiler/releases/download/v1.9.2609/dxc_2026_09_29.zip", "ad31b1fc8443175d204f77a611fdb3ef2ec42759bdc2f1167368de24a4a7e7f1", "dxil.dll"),
    ("D3DCompiler 47", "https://raw.githubusercontent.com/mozilla/fxc2/9aba9b11079303d5577e0e3eb455f4d00f3b5946/dll/d3dcompiler_47.dll", "4432bbd1a390874f3f0a503d45cc48d346abc3a8c0213c289f4b615bf0ee84f3", "d3dcompiler_47.dll"),
    ("FidelityFX upscaler", "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.4.0/Kits/FidelityFX/signedbin/amd_fidelityfx_upscaler_dx12.dll", "aad4fccccb29084a655f9a4f9f613bd22c8c03fb4a0f8840148cc6543b4ccace", "fidelityfx/amd_fidelityfx_upscaler_dx12.dll"),
    ("FidelityFX frame generation", "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.4.0/Kits/FidelityFX/signedbin/amd_fidelityfx_framegeneration_dx12.dll", "e6843252f58b0341a0d80f6a20bc0d840643ee95bc48c22cac08745344577bb6", "fidelityfx/amd_fidelityfx_framegeneration_dx12.dll"),
)


class DownloadCancelled(Exception):
    pass


def check_cancel(cancelled):
    if cancelled():
        raise DownloadCancelled()


def download(url, checksum, progress=lambda _received, _total: None, cancelled=lambda: False):
    check_cancel(cancelled)
    request = Request(url, headers={"User-Agent": "Vice-xmem-launcher"})
    with urlopen(request, timeout=10) as response:
        check_cancel(cancelled)
        try:
            total = max(0, int(response.headers.get("Content-Length", "0")))
        except (ValueError, TypeError):
            total = 0
        limit = 200 * 1024 * 1024
        if total > limit:
            raise ValueError("Download exceeds the size limit")
        output = io.BytesIO()
        digest = hashlib.sha256()
        received = 0
        progress(0, total)
        while chunk := response.read(256 * 1024):
            check_cancel(cancelled)
            received += len(chunk)
            if received > limit:
                raise ValueError("Download exceeds the size limit")
            digest.update(chunk)
            output.write(chunk)
            progress(received, total)
        data = output.getvalue()
    check_cancel(cancelled)
    if (total and received != total) or digest.hexdigest() != checksum:
        raise ValueError("Download size or SHA-256 checksum did not match")
    return data


def extract(data, dest):
    if dest == "dxgi.dll":
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
            matches = [m for m in archive.getmembers() if m.name.endswith("/x64/dxgi.dll") and m.isfile()]
            if len(matches) != 1 or matches[0].size > 32 * 1024 * 1024:
                raise ValueError("DXVK archive does not contain the expected x64 DLL")
            return archive.extractfile(matches[0]).read()
    if dest == "dxil.dll":
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            matches = [n for n in archive.namelist() if n.replace("\\", "/").lower() == "bin/x64/dxil.dll"]
            if len(matches) != 1 or archive.getinfo(matches[0]).file_size > 32 * 1024 * 1024:
                raise ValueError("DXC archive does not contain the expected x64 DXIL DLL")
            return archive.read(matches[0])
    return data


def install_file(target, content):
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=".vice-dll-", dir=target.parent)
    try:
        with os.fdopen(fd, "wb") as output:
            output.write(content)
        try:
            os.link(temporary, target)
        except FileExistsError:
            pass  # A user-provided file appeared while preparing this one.
    finally:
        os.unlink(temporary)


def install_missing(root, report=lambda _: None, proton=None, transfer=lambda _name, _received, _total: None,
                    cancelled=lambda: False):
    root = Path(root)
    for name, url, checksum, relative in SOURCES:
        check_cancel(cancelled)
        target = root / relative
        if target.exists():
            report(f"{name}: already present")
            continue
        report(f"Downloading {name}…")
        content = extract(download(url, checksum, lambda received, total: transfer(name, received, total), cancelled), relative)
        check_cancel(cancelled)
        install_file(target, content)
        report(f"{name}: ready")
    if proton:
        proton = Path(proton)
        for source, relative in ((proton / "files/lib/wine/x86_64-windows/amdxc64.dll", "fsr4/amdxc64.dll"),
                                 (proton / "contrib/amdxcffx64.dll", "fsr4/amdxcffx64.dll")):
            check_cancel(cancelled)
            target = root / relative
            if source.is_file() and not target.exists():
                install_file(target, source.read_bytes())
                report(f"{source.name}: copied from selected Proton")
