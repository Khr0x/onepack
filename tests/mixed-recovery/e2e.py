"""Upgrade, crash and recover a single three-format registry on a Linux VM."""
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

import requests

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from registry_fixture import Registry

NAME = "mixed-lib"
FORMATS = {"net": "nuget", "js": "npm", "py": "pypi"}
INDEX = {"net": "/nuget/net/v3/flat/mixed-lib/index.json", "js": "/npm/js/mixed-lib",
         "py": "/pypi/py/simple/Mixed.Lib/"}
LEGACY = "/nuget/net/v3/flat/mixed-lib/0.9.0/mixed-lib.0.9.0.nupkg"
LIMIT = {"net": 2, "js": 1, "py": 1}


def digest(data):
    return sha256(data).hexdigest()


def paths(files):
    return {"net": "/nuget/net/v3/flat/mixed-lib/1.0.0/mixed-lib.1.0.0.nupkg",
            "js": "/npm/js/mixed-lib/-/mixed-lib-1.0.0.tgz",
            "wheel": "/pypi/py/packages/" + files["wheel"].name,
            "sdist": "/pypi/py/packages/" + files["sdist"].name}


def feed_for(key):
    return key if key in FORMATS else "py"


def check_integrity(output, orphans=()):
    report = json.loads(output)
    assert report["versions"] == 4 and report["blobs_checked"] == 5
    assert report["hashes_verified"] and not report["missing"] and not report["corrupt"]
    assert report["orphan_files"] == list(orphans) and not report["staging_files"]


class Drill:
    def __init__(self, root, origin, current):
        self.root = root
        self.server = Registry(root, origin)
        self.current = current
        self.url = self.server.url
        self.admin = (self.server.data / "initial-admin-token").read_text().strip()
        self.secrets = [self.admin]
        self.readers = {}
        self.writers = {}
        self.env = dict(PATH=os.environ["PATH"], HOME=str(root), ONEPACK_KEYRING="off",
                        ONEPACK_CONFIG_DIR=str(root / "contexts"), ONEPACK_NO_INPUT="1",
                        DOTNET_CLI_TELEMETRY_OPTOUT="1", DOTNET_NOLOGO="1",
                        NUGET_PACKAGES=str(root / "nuget"), NUGET_HTTP_CACHE_PATH=str(root / "http"),
                        npm_config_ignore_scripts="true", npm_config_audit="false",
                        npm_config_fund="false", npm_config_fetch_retries="0",
                        npm_config_update_notifier="false", PIP_CONFIG_FILE=os.devnull,
                        PIP_DISABLE_PIP_VERSION_CHECK="1", PIP_NO_INPUT="1")
        self.python = [sys.executable, "-m"]

    def clean(self, data):
        for token in self.secrets:
            encoded = base64.b64encode(f"__token__:{token}".encode())
            if token.encode() in data or encoded in data:
                raise AssertionError("test credential exposed")

    def run(self, *command, cwd=None, issue=False, **extra):
        result = subprocess.run(command, cwd=cwd or self.root, env={**self.env, **extra},
                                capture_output=True, timeout=120)
        self.clean(result.stderr)
        if issue:
            if result.returncode:
                raise AssertionError("test token issuance failed")
            token = result.stdout.decode().strip()
            assert token.startswith("opk_") and "\n" not in token
            self.secrets.append(token)
            return token
        self.clean(result.stdout)
        if result.returncode:
            raise AssertionError(f"{command[0]} failed: {(result.stderr or result.stdout)[-800:]!r}")
        return result.stdout.decode().strip()

    def cli(self, *args, token=None, **kwargs):
        return self.run(self.server.binary / "onepack", "--url", self.url, *args,
                        ONEPACK_TOKEN=token or self.admin, **kwargs)

    def provision(self, feed):
        fmt = [] if feed == "net" else ["--format", FORMATS[feed]]
        self.cli("feed", "create", feed, *fmt)
        self.cli("feed", "configure", feed, "--max-versions", str(LIMIT[feed]))
        for role, tokens in [("reader", self.readers), ("publisher", self.writers)]:
            principal = f"{feed}-{role}"
            self.cli("principal", "create", principal, "--kind", "service")
            self.cli("grant", "add", "--principal", principal, "--feed", feed, "--role", role)
            tokens[feed] = self.cli("token", "create", "--principal", principal,
                                    "--expires-in-days", "1", issue=True)

    def build(self):
        if os.environ.get("GITHUB_ACTIONS"):
            (self.root / "global.json").write_text('{"sdk":{"version":"8.0.301","rollForward":"disable"}}')
        sdk = self.run("dotnet", "--version")
        self.tfm = "net" + sdk.split(".")[0] + ".0"
        print("SDK", sdk, self.run("node", "--version"), "npm", self.run("npm", "--version"),
              "Python", sys.version.split()[0], self.run(*self.python, "pip", "--version").split(" from")[0])
        (self.root / "NuGet.Config").write_text(
            "<configuration><packageSources><clear/></packageSources></configuration>")
        (self.root / "fixture.csproj").write_text(f"""<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup><TargetFramework>{self.tfm}</TargetFramework><PackageId>{NAME}</PackageId>
</PropertyGroup></Project>""")
        (self.root / "Fixture.cs").write_text("public class MixedFixture {}")
        for version in ("0.9.0", "1.0.0", "1.1.0"):
            self.run("dotnet", "pack", "-p:Version=" + version, "-o", "dist")
        self.old = self.root / "dist/mixed-lib.0.9.0.nupkg"
        self.files = self.pack("1.0.0")
        self.extra = self.pack("1.1.0")
        self.download = paths(self.files)

    def pack(self, version):
        folder = self.root / version
        folder.mkdir()
        (folder / "package.json").write_text(json.dumps(dict(name=NAME, version=version)))
        self.run("npm", "pack", cwd=folder)
        (folder / "pyproject.toml").write_text(f"""[build-system]
requires = ["setuptools", "wheel"]
build-backend = "setuptools.build_meta"
[project]
name = "{NAME}"
version = "{version}"
[tool.setuptools]
py-modules = ["mixed_lib"]
""")
        (folder / "mixed_lib.py").write_text(f'VERSION = "{version}"\n')
        self.run(*self.python, "build", "--no-isolation", "--sdist", "--wheel", cwd=folder)
        return {"net": self.root / f"dist/{NAME}.{version}.nupkg",
                "js": folder / f"{NAME}-{version}.tgz",
                "wheel": next((folder / "dist").glob("*.whl")),
                "sdist": next((folder / "dist").glob("*.tar.gz"))}

    def http(self, path, token, status, method="GET", **kwargs):
        headers = {}
        if path.startswith("/pypi/"):
            headers["Accept"] = "application/vnd.pypi.simple.v1+json"
        if token:
            if path.startswith("/npm/"):
                headers["Authorization"] = "Bearer " + token
            else:
                kwargs["auth"] = ("__token__", token)
        with requests.Session() as session:
            session.trust_env = False
            reply = session.request(method, self.url + path, timeout=15, allow_redirects=False,
                                    headers=headers, **kwargs)
        self.clean(reply.content)
        assert reply.status_code == status, (method, path, reply.status_code, status)
        return reply

    def publish(self, key, version, token, status, barrier=None):
        file = (self.files if version == "1.0.0" else self.extra)[key]
        data = file.read_bytes()
        if key == "net":
            method, path = "PUT", "/nuget/net/v2/package"
            params = dict(files={"package": (file.name, data)})
        elif key == "js":
            method, path = "PUT", INDEX["js"]
            params = dict(json={"name": NAME, "versions": {version: dict(name=NAME, version=version)},
                                "_attachments": {file.name: dict(data=base64.b64encode(data).decode(),
                                                                 length=len(data),
                                                                 content_type="application/octet-stream")}})
        else:
            method, path = "POST", "/pypi/py/"
            fields = {":action": "file_upload", "protocol_version": "1", "name": NAME,
                      "version": version, "filetype": "sdist" if key == "sdist" else "bdist_wheel",
                      "pyversion": "source" if key == "sdist" else "py3", "sha256_digest": digest(data)}
            params = dict(data=fields, files={"content": (file.name, data)})
        if barrier:
            barrier.wait(timeout=10)
        return self.http(path, token, status, method, **params)

    def migrate(self):
        s = self.server
        s.start(env=self.env)
        self.provision("net")
        self.cli("package", "push", "--feed", "net", self.old, token=self.writers["net"])
        assert self.http(LEGACY, self.readers["net"], 200).content == self.old.read_bytes()
        legacy = self.root / "legacy"
        s.local("backup", "--output", legacy)
        s.stop()
        assert json.loads((legacy / "manifest.json").read_text())["schema_version"] == 5
        s.binary = self.current
        s.data = self.root / "upgraded"
        s.local("restore", "--from", legacy)
        s.local("check")
        s.start("--max-concurrent-inspections", "4", env=self.env)
        assert self.http(LEGACY, self.readers["net"], 200).content == self.old.read_bytes()
        feed = json.loads(self.cli("feed", "show", "net", "--json", token=self.readers["net"]))
        assert feed["format"] == "nuget" and feed["versions"] == 1 and feed["max_versions"] == 2
        print("v1 backup and upgrade: NuGet bytes, reader and quota OK")

    def concurrent(self):
        self.provision("js")
        self.provision("py")
        barrier = threading.Barrier(4)
        with ThreadPoolExecutor(max_workers=4) as pool:
            tasks = [pool.submit(self.publish, k, "1.0.0", self.writers[feed_for(k)],
                                 201 if k in FORMATS else 200, barrier) for k in self.files]
            for task in tasks:
                task.result()
        for key in ("net", "js", "wheel"):
            feed = feed_for(key)
            self.publish(key, "1.1.0", self.readers[feed], 403)
            denied = self.publish(key, "1.1.0", self.writers[feed], 403)
            assert "FEED_QUOTA_VERSIONS" in denied.text
        print("Concurrent 1.0.0 publications, reader write denials and three quotas OK")

    def verify(self):
        feeds = json.loads(self.cli("feed", "list", "--json"))
        assert {f["name"]: f["format"] for f in feeds} == FORMATS
        for row in feeds:
            feed = row["name"]
            files = [file for key, file in self.files.items() if feed_for(key) == feed]
            if feed == "net":
                files.append(self.old)
            assert row["versions"] == row["max_versions"] == LIMIT[feed]
            assert row["storage_bytes"] == sum(file.stat().st_size for file in files)
            visible = json.loads(self.cli("feed", "list", "--json", token=self.readers[feed]))
            assert [f["name"] for f in visible] == [feed]
            index = INDEX[feed]
            doc = self.http(index, self.readers[feed], 200).json()
            if feed == "net":
                assert doc["versions"] == ["0.9.0", "1.0.0"]
            elif feed == "js":
                assert doc["dist-tags"] == {"latest": "1.0.0"}
                assert doc["versions"]["1.0.0"]["dist"]["tarball"] == self.url + self.download["js"]
            else:
                assert {f["filename"]: f["hashes"]["sha256"] for f in doc["files"]} == {
                    f.name: digest(f.read_bytes()) for f in files}
            for path in [index, *(url for k, url in self.download.items() if feed_for(k) == feed)]:
                self.http(path, None, 401)
                missing = path.replace(f"/{feed}/", "/absent/")
                hidden = self.http(missing, self.admin, 404).content
                for other in FORMATS.keys() - {feed}:
                    assert self.http(path, self.readers[other], 404).content == hidden
                    wrong_format = path.replace(f"/{feed}/", f"/{other}/")
                    assert self.http(wrong_format, self.admin, 404).content == hidden
        for key, path in self.download.items():
            actual = self.http(path, self.readers[feed_for(key)], 200).content
            assert actual == self.files[key].read_bytes()
        print("Identities, usage, metadata, isolation and authorized downloads OK")

    def integrity(self, orphans=()):
        check_integrity(self.run(self.current / "onepackd", "check", "--data-dir",
                                 self.server.data, "--json"), orphans)

    def crash(self):
        # Allow the next write through preflight, then interrupt it after fsync
        # and before SQLite records the version. Never run zero-grace GC on live uploads.
        s = self.server
        self.cli("feed", "configure", "net", "--max-versions", "3")
        s.stop()
        s.start(env={**self.env, "ONEPACK_FAULT_ABORT_AFTER_BLOB_PERSIST": "1"})
        try:
            self.publish("net", "1.1.0", self.writers["net"], 201)
        except requests.ConnectionError:
            assert s.process.wait(timeout=10) == -signal.SIGABRT
        else:
            raise AssertionError("fault injection did not abort publication")
        s.stop()
        orphan = digest(self.extra["net"].read_bytes())
        self.integrity([orphan])
        s.start("--gc-grace-secs", "0", "--gc-interval-secs", "3600", env=self.env)
        for _ in range(100):
            if not (s.data / "blobs/sha256" / orphan[:2] / orphan[2:4] / orphan).exists():
                break
            time.sleep(.05)
        self.integrity()
        self.cli("feed", "configure", "net", "--max-versions", "2")
        self.http("/nuget/net/v3/flat/mixed-lib/1.1.0/mixed-lib.1.1.0.nupkg", self.readers["net"], 404)
        print("Crash after blob persistence: one orphan detected, GC removed only that blob")

    def controls(self):
        self.cli("package", "block", "--feed", "py", NAME, "1.0.0", "--reason", "drill", "--yes")
        for key, path in self.download.items():
            self.http(path, self.readers[feed_for(key)], 410 if feed_for(key) == "py" else 200)
        self.cli("package", "unblock", "--feed", "py", NAME, "1.0.0", "--reason", "drill")
        self.retired = self.cli("token", "create", "--principal", "js-reader", "--name", "retire",
                                "--expires-in-days", "1", issue=True)
        tokens = json.loads(self.cli("token", "list", "--principal", "js-reader", "--json"))
        self.revoke_id, = [t["id"] for t in tokens if t["name"] == "retire"]
        self.http(self.download["js"], self.retired, 200)
        self.http(LEGACY, self.readers["net"], 200)
        self.backup = self.root / "mixed"
        self.server.local("backup", "--output", self.backup)
        manifest = json.loads((self.backup / "manifest.json").read_text())
        assert (manifest["schema_version"], manifest["feeds"], manifest["versions"]) == (7, 3, 4)
        self.hashes = {f.name: digest(f.read_bytes()) for f in [self.old, *self.files.values()]}
        assert sorted(self.hashes.values()) == sorted(b["sha256"] for b in manifest["blobs"])
        self.cli("token", "revoke", self.revoke_id, "--yes")
        self.cli("package", "block", "--feed", "net", NAME, "0.9.0", "--reason", "drill", "--yes")
        self.incident()
        self.integrity()
        self.server.stop()
        print("Hot backup: schema 7, three feeds, four versions, five verified blobs")
        for name, sha in self.hashes.items():
            print(sha, name)

    def reject_corruption(self):
        damaged = self.root / "damaged"
        target = self.root / "rejected"
        shutil.copytree(self.backup, damaged)
        sha = self.hashes[self.files["sdist"].name]
        blob, = (damaged / "blobs").rglob(sha)
        data = bytearray(blob.read_bytes())
        data[-1] ^= 1
        blob.write_bytes(data)
        result = subprocess.run([self.current / "onepackd", "restore", "--from", damaged,
                                 "--data-dir", target], capture_output=True, timeout=45)
        self.clean(result.stdout + result.stderr)
        assert result.returncode and sha.encode() in result.stderr and b"corrupt" in result.stderr
        assert not target.exists() or not any(target.iterdir())
        print("Modified sdist rejected before restore, empty destination OK")

    def incident(self):
        self.http(LEGACY, self.readers["net"], 410)
        for path in (INDEX["js"], self.download["js"]):
            self.http(path, self.retired, 401)
        for action in ("package.block", "package.unblock", "token.revoke"):
            events = json.loads(self.cli("audit", "list", "--action", action, "--json"))
            assert any(event["action"] == action for event in events)

    def consume(self, stage):
        folder = self.root / stage
        folder.mkdir()
        (folder / "consumer.csproj").write_text(f"""<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup><TargetFramework>{self.tfm}</TargetFramework></PropertyGroup>
<ItemGroup><PackageReference Include="{NAME}" Version="[1.0.0]"/></ItemGroup></Project>""")
        self.cli("nuget", "init", "--feed", "net", "--pattern", "*", "--yes",
                 token=self.readers["net"], cwd=folder)
        self.cli("exec", "--feed", "net", "--", "dotnet", "restore", "--no-cache",
                 "-p:NuGetAudit=false", token=self.readers["net"], cwd=folder,
                 NUGET_PACKAGES=str(folder / "packages"), NUGET_HTTP_CACHE_PATH=str(folder / "cache"))
        package, = (folder / "packages").rglob("*.nupkg")
        assert package.read_bytes() == self.files["net"].read_bytes()

        (folder / "package.json").write_text('{"name":"consumer","private":true}')
        self.cli("npm", "init", "--feed", "js", "--default-registry", "--yes",
                 token=self.readers["js"], cwd=folder)
        self.run("npm", "install", "mixed-lib@1.0.0", cwd=folder, ONEPACK_TOKEN=self.readers["js"],
                 npm_config_cache=str(folder / "npm-cache"))
        entry = json.loads((folder / "package-lock.json").read_text())["packages"]["node_modules/mixed-lib"]
        assert entry["resolved"] == self.url + self.download["js"]
        assert (folder / "node_modules/mixed-lib/package.json").is_file()
        self.run("npm", "pack", "mixed-lib@1.0.0", cwd=folder, ONEPACK_TOKEN=self.readers["js"],
                 npm_config_cache=str(folder / "pack-cache"))
        assert (folder / self.files["js"].name).read_bytes() == self.files["js"].read_bytes()

        self.cli("python", "init", "--feed", "py", "--yes", token=self.readers["py"], cwd=folder)
        auth = folder / "netrc"
        auth.touch(mode=0o600)
        auth.write_text(f"machine 127.0.0.1 login __token__ password {self.readers['py']}\n")
        try:
            def pip(cmd, *args):
                self.run(*self.python, "pip", "--isolated", cmd, "--no-cache-dir", "--no-deps",
                         "--no-build-isolation", *args, "mixed-lib==1.0.0", cwd=folder,
                         PIP_CONFIG_FILE=str(folder / ".onepack-python/pip.conf"), NETRC=str(auth))

            pip("install", "--ignore-installed", "--target", "installed", "--only-binary=:all:")
            assert (folder / "installed/mixed_lib.py").read_text().strip() == 'VERSION = "1.0.0"'
            for key, option in [("wheel", "--only-binary=:all:"), ("sdist", "--no-binary=:all:")]:
                pip("download", option)
                assert (folder / self.files[key].name).read_bytes() == self.files[key].read_bytes()
        finally:
            auth.unlink()
        print(stage, "dotnet restore, npm install/pack and pip install/download: four exact files OK")

    @contextmanager
    def target(self, image):
        # Copy only the hot backup over stdin. No bind mount, inherited client
        # credentials, or access to the host's database in the target.
        def docker(*args, data=None):
            return subprocess.run(["docker", *args], input=data, stdout=subprocess.PIPE,
                                  timeout=60, check=True).stdout.strip()

        container = docker("run", "--rm", "-d", "-p", "127.0.0.1::8080", image, "sleep", "600").decode()
        try:
            endpoint = docker("port", container, "8080/tcp").decode()
            assert endpoint.startswith("127.0.0.1:") and self.url != "http://" + endpoint
            self.url = "http://" + endpoint
            stream = io.BytesIO()
            with tarfile.open(fileobj=stream, mode="w") as archive:
                archive.add(self.backup, arcname="mixed")
            self.clean(stream.getvalue())
            docker("exec", "-i", container, "tar", "-xf", "-", "-C", "/tmp", data=stream.getvalue())

            def local(*args):
                return docker("exec", container, "onepackd", *args, "--data-dir", "/tmp/data")

            local("restore", "--from", "/tmp/mixed")
            check_integrity(local("check", "--json"))
            # Replay the incident ledger offline. The older snapshot cannot
            # contain the later revocation and block.
            local("token", "revoke", self.revoke_id)
            local("package", "block", "--feed", "net", "--id", NAME, "--version", "0.9.0",
                  "--reason", "drill")
            docker("exec", "-d", container, "sh", "-c",
                   'exec onepackd serve --data-dir /tmp/data --listen 0.0.0.0:8080 '
                   '--public-url "$1" --min-free-space-mib 0 >/tmp/server.log 2>&1', "serve", self.url)
            for _ in range(100):
                try:
                    if requests.get(self.url + "/readyz", timeout=1).status_code == 200:
                        break
                except requests.ConnectionError:
                    pass
                time.sleep(.1)
            else:
                raise AssertionError("Linux target did not become ready")
            self.incident()
            print("Linux restore: offline replay verified by 410, 401 and audit trail")
            yield
            check_integrity(local("check", "--json"))
            self.clean(docker("exec", container, "cat", "/tmp/server.log"))
        finally:
            docker("rm", "-f", container)

    def exercise(self, image):
        try:
            self.build()
            self.migrate()
            self.concurrent()
            self.verify()
            self.crash()
            self.verify()
            self.consume("origin")
            self.controls()
            self.reject_corruption()
            with self.target(image):
                self.verify()
                self.consume("restored")
            for path in self.root.rglob("*.log"):
                self.clean(path.read_bytes())
            print("Mixed recovery OK: integrity, permissions, logs and backup secret checks passed")
        finally:
            self.server.stop()


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    with tempfile.TemporaryDirectory() as tmp:
        Drill(Path(tmp), Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()).exercise(sys.argv[3])
