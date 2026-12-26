"""Plan, verify and package the native drivers belonging to one app release."""
import base64
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from plan import DRIVERS, MODULES

TARGETS = ("linux-x86_64", "linux-aarch64", "macos-aarch64", "windows-x86_64")
MAX_BINARY = 256 * 1024 * 1024
# Keep the same target set even when a release has no disposable cloud accounts.
CLOUD = {"snowflake", "databricks"}


def affected(path):
    # Default to all, including new inputs, the pinned toolchain, shared code,
    # dependencies, release jobs, test infrastructure and benchmark workloads.
    # Only the feature-gated implementation belongs to just one worker. The
    # sibling .rs file also defines the shared connection configuration.
    if path.startswith(("docs/", "assets/screenshots/", "src/workspace/",
                        "src/palette/", "src/settings_panel/")) or path in {
        "README.md", "CHANGELOG.md", "src/palette.rs", "src/ui.rs", "src/views.rs",
        "src/sidebar.rs", "src/settings_panel.rs", "src/users_view.rs",
    }:
        return ()
    for module, driver in MODULES.items():
        if path == f"src/db/{module}/native.rs":
            return (driver,)
    return DRIVERS


def fingerprints():
    # Git records the file mode, object ID and path. NUL delimiters cover
    # arbitrary file names and avoid platform-dependent checkout line endings.
    tree = subprocess.check_output(["git", "ls-tree", "-rz", "HEAD"])
    hashes = {driver: hashlib.sha256() for driver in DRIVERS}
    for entry in tree.rstrip(b"\0").split(b"\0"):
        path = os.fsdecode(entry.split(b"\t", 1)[1])
        for driver in affected(path):
            hashes[driver].update(entry + b"\0")
    return {driver: h.hexdigest() for driver, h in hashes.items()}


def filename(driver, target):
    return f"{driver}-{target}" + (".exe" if target.startswith("windows-") else "")


def payload(driver, target, build):
    return f"{driver}-{target}-{build}" + (".exe.gz" if target.startswith("windows-") else ".gz")


def verified(directory, driver, target, release, key):
    """Verify the same manifest, trusted filename and identity as the app."""
    name = f"{driver}-{target}"
    record = directory / f"{name}.signed.json"
    if not 0 < record.stat().st_size <= 16384:
        raise ValueError(f"Invalid size for {record}")
    fields = json.loads(record.read_bytes())
    signature = fields["signature"]
    with tempfile.TemporaryDirectory() as tmp:
        manifest = Path(tmp) / f"{name}.json"
        manifest.write_bytes(fields["manifest"].encode())
        manifest.with_suffix(".json.minisig").write_bytes(signature.encode())
        subprocess.run(["minisign", "-V", "-q", "-P", key, "-m", manifest], check=True)
    lines = signature.splitlines()
    data = json.loads(fields["manifest"])
    version, size = data["version"], data["size"]
    os_name, arch = target.split("-")
    if not (len(lines) == 4 and base64.b64decode(lines[1], validate=True)[:2] == b"ED"
            and f"file:{name}.json" in lines[2].split("\t")
            and type(data["protocol"]) is int and data["protocol"] == 1
            and data["driver"] == driver and data["os"] == os_name and data["arch"] == arch
            and data["release"] == release
            and type(size) is int and 0 < size <= MAX_BINARY
            and type(version) is int and 0 < version < 2**64
            and re.fullmatch("[a-f0-9]{64}", data["sha256"])
            and re.fullmatch("[a-f0-9]{64}", data["inputs"])):
        raise ValueError(f"Invalid signed manifest for {name}")
    return data


def unpack(archive, output, data):
    with gzip.open(archive, "rb") as stream:
        binary = stream.read(data["size"] + 1)
    if len(binary) != data["size"] or hashlib.sha256(binary).hexdigest() != data["sha256"]:
        raise ValueError(f"Incorrect worker bytes in {archive}")
    if output:
        output.write_bytes(binary)


def download(previous, directory, names):
    if names:
        args = ["gh", "release", "download", previous, "--dir", directory]
        for name in sorted(names):
            args.extend(["--pattern", name])
        subprocess.run(args, check=True)


def reuse(previous, workers, inputs, key):
    """Reuse only complete sets of authenticated workers from this channel."""
    if not previous:
        return set()
    if not re.fullmatch(r"v\d+\.\d+\.\d+(-nightly\.\d{8}\.\d+)?", previous):
        raise ValueError("Invalid previous tag")
    assets = set(subprocess.check_output(
        ["gh", "release", "view", previous, "--json", "assets", "--jq", ".assets[].name"],
        text=True).splitlines())
    candidates = {}
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        records = {f"{d}-{t}.signed.json" for d in DRIVERS for t in TARGETS}
        download(previous, directory, records & assets)
        for driver in sorted(DRIVERS):
            if not all(f"{driver}-{target}.signed.json" in assets for target in TARGETS):
                continue
            manifests = {target: verified(directory, driver, target, previous[1:], key)
                         for target in TARGETS}
            if all(m["inputs"] == inputs[driver] for m in manifests.values()):
                candidates[driver] = manifests
        names = {payload(driver, target, m["version"])
                 for driver, targets in candidates.items() for target, m in targets.items()}
        download(previous, directory, names)
        for driver, targets in candidates.items():
            for target, m in targets.items():
                archive = directory / payload(driver, target, m["version"])
                unpack(archive, workers / filename(driver, target), m)
    return set(candidates)


def selection(reused, available):
    bundled = CLOUD - available - reused
    return DRIVERS - reused - bundled, bundled


def plan(key):
    workers = Path("reused")
    workers.mkdir()
    reused = reuse(os.environ["PREVIOUS"], workers, fingerprints(), key)
    available = {d for d in CLOUD if os.environ[f"HAS_{d.upper()}"] == "true"}
    rebuild, bundled = selection(reused, available)
    for driver in sorted(bundled):
        print(f"::warning::Bundling {driver}: disposable test credentials unavailable")
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print("rebuild=" + " ".join(sorted(rebuild)), file=output)
        print("bundled=" + ",".join(f"native-{d}" for d in sorted(bundled)), file=output)
        print("reuse=" + " ".join(sorted(reused)), file=output)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
        for label, ids in (("Rebuilding", rebuild), ("Reusing", reused), ("Bundled", bundled)):
            print(f"- {label} — {', '.join(sorted(ids)) or 'none'}", file=summary)


def sign(workers, dist, release, build, drivers, inputs, secret, key):
    expected = {filename(d, t) for d in drivers for t in TARGETS}
    if {path.name for path in workers.iterdir()} != expected:
        raise ValueError("Candidate driver set does not match the app release")
    for driver in sorted(drivers):
        for target in TARGETS:
            worker = workers / filename(driver, target)
            if not 0 < worker.stat().st_size <= MAX_BINARY:
                raise ValueError(f"Invalid size for {worker}")
            binary = worker.read_bytes()
            os_name, arch = target.split("-")
            data = dict(protocol=1, release=release, driver=driver, os=os_name,
                        arch=arch, version=build, size=len(binary), inputs=inputs[driver],
                        sha256=hashlib.sha256(binary).hexdigest())
            archive = dist / payload(driver, target, build)
            archive.write_bytes(gzip.compress(binary, compresslevel=6, mtime=0))
            del binary
            name = f"{driver}-{target}"
            with tempfile.TemporaryDirectory() as tmp:
                manifest = Path(tmp) / f"{name}.json"
                manifest.write_text(json.dumps(data, sort_keys=True))
                subprocess.run(["minisign", "-S", "-s", secret, "-m", manifest],
                               check=True, stdin=subprocess.DEVNULL)
                record = dict(manifest=manifest.read_text(),
                              signature=manifest.with_suffix(".json.minisig").read_text())
                (dist / f"{name}.signed.json").write_text(json.dumps(record))
            if verified(dist, driver, target, release, key) != data:
                raise ValueError(f"Signed metadata differs for {name}")
            unpack(archive, None, data)


def separate(bundled):
    features = set(bundled.split(",")) if bundled else set()
    if not features <= {f"native-{driver}" for driver in DRIVERS}:
        raise ValueError("Unexpected native driver feature in the release build")
    return {driver for driver in DRIVERS if f"native-{driver}" not in features}


if __name__ == "__main__":
    source = Path("src/update/download.rs").read_text()
    key, = re.findall(r'^const RELEASE_PUBLIC_KEY: &str = "([^"]+)";$', source, re.M)
    if sys.argv[1] == "plan":
        plan(key)
    elif sys.argv[1] == "sign":
        sign(Path("workers"), Path("dist"), os.environ["VERSION"],
             int(os.environ["GITHUB_RUN_NUMBER"]), separate(os.environ["BUNDLED"]),
             fingerprints(), Path(sys.argv[2]), key)
    else:
        sys.exit("Expected plan or sign")
