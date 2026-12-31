"""Exercise Twine and pip against an isolated registry and fresh install targets."""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from urllib import request, error
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from registry_fixture import Registry


def exercise(server, binary):
    root = server.root
    base = server.url
    dest = base + "/pypi/python/"
    admin = (server.data / "initial-admin-token").read_text().strip()
    secrets = [admin]
    env = dict(PATH=os.environ["PATH"], HOME=str(root), ONEPACK_KEYRING="off",
               ONEPACK_CONFIG_DIR=str(root / "contexts"), ONEPACK_NO_INPUT="1",
               PIP_CONFIG_FILE=os.devnull, PIP_DISABLE_PIP_VERSION_CHECK="1",
               PIP_NO_INPUT="1", PYTHON_KEYRING_BACKEND="keyring.backends.null.Keyring",
               NO_COLOR="1", COLUMNS="160")

    def run(cmd, cwd=root, fail=None, **extra):
        p = subprocess.run(cmd, cwd=cwd, env={**env, **extra}, text=True,
                           capture_output=True, timeout=90)
        output = p.stdout + p.stderr
        if any(t in output for t in secrets):
            raise AssertionError("credential in client output")
        if (fail is None and p.returncode) or (fail and (not p.returncode or fail not in output)):
            raise AssertionError(f"exit {p.returncode}, expected {fail}: {output}")
        return p.stdout.strip()

    def cli(*args):
        return run([binary / "onepack", "--url", base, *args], ONEPACK_TOKEN=admin)

    def account(name, role, *args):
        cli("principal", "create", name, "--kind", "service")
        cli("grant", "add", "--principal", name, "--feed", "python", "--role", role, *args)
        token = cli("token", "create", "--principal", name, "--name", "client", "--expires-in-days", "1")
        assert token.startswith("opk_")
        secrets.append(token)
        return token

    py = [sys.executable, "-m"]
    print(sys.version.split()[0], run([*py, "pip", "--version"]).split(" from")[0],
          run([*py, "twine", "--version"]).split(" (")[0], flush=True)
    # Run the actual four shell blocks from the published guide on a separate
    # feed. No persisted credentials or CLI context are inherited by these jobs.
    guide = (Path(__file__).resolve().parents[2] / "docs/cli.md").read_text()
    section = guide.split("## Private Python feeds\n", 1)[1].split("\n## ", 1)[0]
    setup, build_demo, publish_demo, install_demo = re.findall(r"```sh\n(.*?)```", section, re.S)
    guide_env = dict(PATH=str(binary) + os.pathsep + env["PATH"], ONEPACK_URL=base,
                     PIP_CONFIG_FILE="")
    # Capture the two newly issued secrets in memory, never in the test log.
    setup_result = subprocess.run(
        ["bash", "-ec", setup + 'printf "%s\\n%s\\n" "$PUBLISH_TOKEN" "$READ_TOKEN"'],
        cwd=root, env={**env, **guide_env, "ONEPACK_TOKEN": admin},
        text=True, capture_output=True, timeout=45)
    assert setup_result.returncode == 0, "Python guide provisioning failed"
    writer, consumer = setup_result.stdout.splitlines()[-2:]
    assert writer.startswith("opk_") and consumer.startswith("opk_")
    secrets.extend([writer, consumer])
    release = root / "release"
    install_dir = root / "consumer"
    release.mkdir()
    install_dir.mkdir()
    run(["bash", "-ec", build_demo], cwd=release, **guide_env)
    run(["bash", "-ec", publish_demo], cwd=release, ONEPACK_TOKEN=writer, **guide_env)
    run(["bash", "-ec", install_demo], cwd=install_dir, ONEPACK_TOKEN=consumer, **guide_env)
    report = json.loads((install_dir / "install.json").read_text())["install"]
    assert {item["metadata"]["name"] for item in report} == {"hemia-core", "hemia-app"}
    assert all(item["download_info"]["url"].startswith(base + "/pypi/demo-python/packages/")
               for item in report)
    for folder in (release, install_dir):
        for path in folder.rglob("*"):
            if path.is_file() and any(secret.encode() in path.read_bytes() for secret in secrets):
                raise AssertionError("credential in Python guide artifact")
    print("Python guide: all four blocks, separate roles, clean install and both private origins OK", flush=True)

    doctor = [binary / "onepack", "doctor", "--feed", "demo-python", "--config", ".onepack-python"]
    run(doctor, cwd=install_dir, ONEPACK_TOKEN=consumer, PIP_EXTRA_INDEX_URL="https://other.invalid/simple/",
        fail="PYTHON_SOURCE_OVERRIDE", **guide_env)
    run([*doctor, "--require", "publish"], cwd=install_dir, ONEPACK_TOKEN=consumer,
        fail="AUTH_SCOPE_MISSING", **guide_env)
    reader_id = json.loads(cli("token", "list", "--principal", "py-read", "--json"))[0]["id"]
    cli("token", "revoke", reader_id, "--yes")
    run(doctor, cwd=install_dir, ONEPACK_TOKEN=consumer, fail="AUTH_REQUIRED", **guide_env)
    run([binary / "onepack", "python", "init", "--feed", "demo-python", "--yes", "--config", "revoked"],
        cwd=install_dir, ONEPACK_TOKEN=consumer, fail="AUTH_REQUIRED", **guide_env)
    assert not (install_dir / "revoked").exists()
    print("Python guide: source override, insufficient role and revoked CLI credential rejected", flush=True)

    cli("feed", "create", "python", "--format", "pypi")
    cli("feed", "create", "other", "--format", "pypi")
    publisher = account("publish", "publisher", "--publish-pattern", "Hemia._*")
    reader = account("consume", "reader")
    netrc = root / ".netrc"
    netrc.touch(mode=0o600)
    netrc.write_text(f"machine 127.0.0.1 login __token__ password {reader}\n")

    def fetch(path, token=reader, status=200, code=None, method="GET", html=False):
        req = request.Request(base + path, method=method)
        if token:
            encoded = base64.b64encode(f"__token__:{token}".encode()).decode()
            req.add_header("Authorization", "Basic " + encoded)
        req.add_header("Accept", "text/html" if html else "application/vnd.pypi.simple.v1+json")
        try:
            with request.urlopen(req, timeout=10) as response:
                assert response.status == status
                return response.read()
        except error.HTTPError as exc:
            assert exc.code == status and json.load(exc)["code"] == code, (exc.code, path)
            if status == 401:
                assert exc.headers["WWW-Authenticate"] == 'Basic realm="onepack"'

    def versions(token):
        req = request.Request(base + "/api/v1/feeds/python/packages/Hemia.Core")
        req.add_header("Authorization", "Bearer " + token)
        with request.urlopen(req, timeout=10) as response:
            return json.load(response)

    def build(name, version, deps=()):
        folder = Path(tempfile.mkdtemp(dir=root))
        module = name.replace("-", "_")
        (folder / "pyproject.toml").write_text(f"""
[build-system]
requires = ["setuptools", "wheel"]
build-backend = "setuptools.build_meta"
[project]
name = "{name}"
version = "{version}"
requires-python = ">=3.10"
dependencies = {json.dumps(deps)}
[tool.setuptools]
py-modules = ["{module}"]
""")
        (folder / (module + ".py")).write_text(f'VERSION = "{version}"\n')
        run([*py, "build", "--no-isolation", "--sdist", "--wheel"], cwd=folder)
        return next((folder / "dist").glob("*.tar.gz")), next((folder / "dist").glob("*.whl"))

    def upload(file, token=publisher, fail=None, url=dest):
        run([*py, "twine", "upload", "--non-interactive", "--disable-progress-bar",
             "--repository-url", url, file], TWINE_USERNAME="__token__", TWINE_PASSWORD=token, fail=fail)

    def install(*args, fail=None):
        target = Path(tempfile.mkdtemp(dir=root))
        run([*py, "pip", "install", "--no-cache-dir", "--no-build-isolation", "--ignore-installed",
             "--retries", "0", "--index-url", dest + "simple/", "--target", target, *args], fail=fail)
        return target

    def sha(file):
        return hashlib.sha256(file.read_bytes()).hexdigest()

    sdist, wheel = build("hemia-core", "1.0.0")
    upload(sdist, url=dest.rstrip("/"))
    page = "/pypi/python/simple/Hemia._Core/"
    assert len(json.loads(fetch(page))["files"]) == 1
    upload(wheel)
    links = json.loads(fetch(page))["files"]
    assert {f["filename"]: f["hashes"]["sha256"] for f in links} == {
        f.name: sha(f) for f in [sdist, wheel]}
    assert all(f["requires-python"] == ">=3.10" for f in links)
    assert json.loads(fetch("/pypi/python/simple"))["projects"] == [{"name": "hemia-core"}]
    assert b"hemia-core/" in fetch("/pypi/python/simple/", html=True)
    html = fetch(page.rstrip("/"), html=True)
    assert b'data-requires-python="&gt;=3.10"' in html and sha(wheel).encode() in html
    file = "/pypi/python/packages/" + wheel.name
    assert fetch(file, method="HEAD") == b"" and fetch(file) == wheel.read_bytes()
    print("F1-F4 sdist, wheel, additional file, JSON, HTML, HEAD and hashes OK", flush=True)
    assert (install("--only-binary", ":all:", "hemia-core") / "hemia_core.py").exists()
    assert (install("--no-binary", ":all:", "hemia-core") / "hemia_core.py").exists()
    app = build("hemia-app", "1.0.0", ["hemia-core==1.0.0"])[1]
    upload(app)
    app_dir = install("hemia-app")
    assert all((app_dir / f"hemia_{pkg}.py").exists() for pkg in ["app", "core"])
    reqs = root / "pinned.txt"
    reqs.write_text(f"hemia-core==1.0.0 --hash=sha256:{sha(wheel)}\n")
    install("--require-hashes", "-r", reqs)
    upload(build("hemia-core", "1.1rc1")[1])
    assert "1.1rc1" in (install("--pre", "hemia-core") / "hemia_core.py").read_text()
    assert "1.0.0" in (install("hemia-core") / "hemia_core.py").read_text()
    print("F5-F9 clean installs, client-side build, private dependency, hash pin, prerelease OK", flush=True)
    upload(wheel)
    other = root / wheel.name
    shutil.copyfile(wheel, other)
    with zipfile.ZipFile(other, "a") as archive:
        archive.writestr("changed.txt", "different")
    upload(other, fail="409")
    assert fetch(file) == wheel.read_bytes()
    with zipfile.ZipFile(other, "a") as archive:
        archive.writestr("../unsafe", "rejected")
    upload(other, fail="400")
    # Send an otherwise valid sdist with a forbidden link through Twine itself.
    linked = root / sdist.name
    with tarfile.open(sdist) as src, tarfile.open(linked, "w:gz") as dst:
        for member in src:
            dst.addfile(member, src.extractfile(member) if member.isfile() else None)
        link = tarfile.TarInfo("hemia_core-1.0.0/link")
        link.type = tarfile.SYMTYPE
        link.linkname = "PKG-INFO"
        dst.addfile(link)
    upload(linked, fail="400")
    assert fetch("/pypi/python/packages/" + sdist.name) == sdist.read_bytes()
    upload(app, token=reader, fail="403")
    upload(build("foreign", "1.0")[1], fail="403")
    for path in ["/pypi/python/simple/", page, file]:
        fetch(path, None, 401, "AUTH_REQUIRED")
        fetch(path.replace("/python/", "/other/"), reader, 404, "FEED_NOT_FOUND")
    print("F10-F13 retry, conflict, unsafe wheel and sdist, roles, prefix and isolation OK", flush=True)
    cli("package", "block", "--feed", "python", "Hemia.Core", "1.0.0", "--reason", "test", "--yes")
    assert len(json.loads(fetch(page))["files"]) == 1
    listing = versions(reader)
    assert [v["version"] for v in listing] == ["1.0.0", "1.1rc1"]
    assert listing[0]["availability"] == "blocked" and not listing[0].get("blocked_reason")
    assert versions(admin)[0]["blocked_reason"] == "test"
    fetch(file, reader, 410, "PACKAGE_BLOCKED")
    fetch("/pypi/python/packages/" + sdist.name, reader, 410, "PACKAGE_BLOCKED")
    install("hemia-core==1.0.0", fail="No matching distribution")
    cli("package", "unblock", "--feed", "python", "hemia-core", "1.0.0", "--reason", "test")
    server.recover()
    assert fetch(file) == wheel.read_bytes()
    assert fetch("/pypi/python/packages/" + sdist.name) == sdist.read_bytes()
    install("hemia-app")
    token_id = json.loads(cli("token", "list", "--principal", "consume", "--json"))[0]["id"]
    cli("token", "revoke", token_id, "--yes")
    for path in ["/pypi/python/simple/", page, file]:
        fetch(path, reader, 401, "AUTH_REQUIRED")
    install("hemia-core", fail="No matching distribution")
    assert not any(t.encode() in (root / "server.log").read_bytes() for t in secrets)
    print("F14 block, restore, reinstallation, revocation and log checks OK", flush=True)


binary = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as work:
    registry = Registry(Path(work), binary)
    try:
        registry.start()
        exercise(registry, binary)
    finally:
        registry.stop()
