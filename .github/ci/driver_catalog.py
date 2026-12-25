"""Select the same native drivers for every platform of a release."""
import base64
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from plan import DRIVERS

TARGETS = ("linux-x86_64", "linux-aarch64", "macos-aarch64", "windows-x86_64")


def catalog(directory):
    repo = os.environ["GITHUB_REPOSITORY"]
    release = subprocess.check_output(
        ["gh", "api", f"repos/{repo}/releases/tags/drivers-v1", "--jq", ".id"],
        text=True).strip()
    assets = subprocess.check_output(
        ["gh", "api", "--paginate", f"repos/{repo}/releases/{release}/assets?per_page=100",
         "--jq", '.[] | select(.state == "uploaded" and .size > 0) | .name'], text=True)
    subprocess.run(["gh", "release", "download", "drivers-v1", "--pattern", "*.signed.json",
                    "--dir", directory], check=True)
    return set(assets.splitlines())


def verified(driver, target, directory, assets, key):
    name = f"{driver}-{target}"
    record = directory / f"{name}.signed.json"
    if not record.is_file() or record.stat().st_size > 16384:
        return False
    fields = json.loads(record.read_bytes())
    manifest = directory / f"{name}.json"
    signature = fields["signature"]
    manifest.write_bytes(fields["manifest"].encode())
    (directory / f"{name}.json.minisig").write_bytes(signature.encode())
    subprocess.run(["minisign", "-V", "-q", "-P", key, "-m", manifest], check=True)
    lines = signature.splitlines()
    if (len(lines) != 4 or base64.b64decode(lines[1], validate=True)[:2] != b"ED"
            or f"file:{manifest.name}" not in lines[2].split("\t")):
        return False
    data = json.loads(fields["manifest"])
    version, size = data["version"], data["size"]
    suffix = ".exe" if target.startswith("windows-") else ""
    return (type(data["protocol"]) is int and data["protocol"] == 1
            and data["driver"] == driver and f'{data["os"]}-{data["arch"]}' == target
            and type(size) is int and 0 < size <= 256 * 1024 * 1024
            and type(version) is int and 0 < version < 2**64
            and re.fullmatch("[a-f0-9]{64}", data["sha256"])
            and f"{name}-{version}{suffix}.gz" in assets)


def features(channel, directory, key):
    try:
        assets = catalog(directory)
    except subprocess.CalledProcessError:
        if channel != "nightly":
            raise
        assets = set()
    bundled = []
    for driver in sorted(DRIVERS):
        try:
            ready = bool(assets) and all(verified(driver, target, directory, assets, key)
                                         for target in TARGETS)
        except (ValueError, AttributeError, TypeError, KeyError, subprocess.CalledProcessError):
            ready = False
        if not ready:
            if channel != "nightly":
                raise RuntimeError(f"Incomplete or invalid signed driver catalog for {driver}")
            print(f"::warning::Bundling {driver} until all signed downloads are available.")
            bundled.append(f"native-{driver}")
    return ",".join(bundled)


if __name__ == "__main__":
    source = Path("src/update/download.rs").read_text()
    key, = re.findall(r'^const RELEASE_PUBLIC_KEY: &str = "([^"]+)";$', source, re.M)
    with tempfile.TemporaryDirectory() as tmp:
        result = features(sys.argv[1], Path(tmp), key)
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print(f"bundled={result}", file=output)
