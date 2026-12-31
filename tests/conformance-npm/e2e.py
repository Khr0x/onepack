"""Run against local binaries only. Credentials and npm caches are temporary."""
import base64
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from urllib import request, error

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from registry_fixture import Registry


def exercise(root, base, admin_token, restart):
    registry = base + "/npm/js/"
    conf = root / "empty-user.npmrc"
    conf.touch()
    env = dict(PATH=os.environ["PATH"], HOME=str(root), ONEPACK_KEYRING="off",
               ONEPACK_CONFIG_DIR=str(root / "contexts"), ONEPACK_NO_INPUT="1",
               npm_config_userconfig=str(conf), npm_config_ignore_scripts="true",
               npm_config_audit="false", npm_config_fund="false",
               npm_config_fetch_retries="0", npm_config_update_notifier="false")
    secrets = [admin_token]

    def run(cmd, cwd=root, fail=None, **params):
        p = subprocess.run(cmd, cwd=cwd, env={**env, **params}, text=True,
                           capture_output=True, timeout=45)
        for secret in secrets:
            if secret in p.stderr or secret in p.stdout:
                raise AssertionError("credential leaked in command output")
        if (fail is None and p.returncode) or (fail and (not p.returncode or fail not in p.stderr)):
            message = p.stderr
            for secret in secrets:
                message = message.replace(secret, "[redacted]")
            raise AssertionError(f"{cmd[1:]} exit {p.returncode}: {message}")
        return p.stdout.strip()

    def admin(*args):
        return run([binary / "onepack", "--url", base, *args], ONEPACK_TOKEN=admin_token)

    def account(name, role, *patterns):
        admin("principal", "create", name, "--kind", "service")
        admin("grant", "add", "--principal", name, "--feed", "js", "--role", role,
              *(arg for pat in patterns for arg in ("--publish-pattern", pat)))
        token = admin("token", "create", "--principal", name, "--name", "test", "--expires-in-days", "1")
        assert token.startswith("opk_")
        secrets.append(token)
        return token

    admin("feed", "create", "js", "--format", "npm")
    admin("feed", "create", "other", "--format", "npm")
    publisher = account("web", "publisher", "@acme/*", "widgets")
    reader = account("consumer", "reader")
    app = root / "app"
    app.mkdir()
    (app / "package.json").write_text('{"name":"test-app","version":"1.0.0","private":true}')

    def configure(folder, token, *selection):
        cli = [binary / "onepack", "--url", base]
        args = [*cli, "npm", "init", "--feed", "js", *selection]
        preview = json.loads(run([*args, "--dry-run", "--json"], cwd=folder, ONEPACK_TOKEN=token))
        path = folder / ".npmrc"
        assert not path.exists() and not preview["written"] and preview["registry"] == registry
        run([*args, "--yes"], cwd=folder, ONEPACK_TOKEN=token)
        text = path.read_text()
        assert f"{registry[5:]}:_authToken=${{ONEPACK_TOKEN}}" in text
        assert (f"registry={registry}" in text.splitlines()) == ("--default-registry" in selection)
        assert (f"@acme:registry={registry}" in text.splitlines()) == ("--scope" in selection)
        repeat = json.loads(run([*args, "--json"], cwd=folder, ONEPACK_TOKEN=token))
        assert not repeat["changed"] and path.read_text() == text
        doctor = [*cli, "doctor", "--feed", "js", "--config", ".npmrc", "--json"]
        if "--scope" in selection:
            doctor.extend(["--scope", "@acme"])
        if token == publisher:
            doctor.extend(["--require", "publish"])
        report = json.loads(run(doctor, cwd=folder, ONEPACK_TOKEN=token))
        assert report["ok"]
        assert {"npm-whoami", "npm-config"} <= {
            c["name"] for c in report["checks"] if c["status"] == "ok"
        }
        return preview["registry"]

    configure(app, reader, "--scope", "@acme", "--default-registry")

    def npm(*args, cwd=app, token=reader, fail=None):
        cache = tempfile.mkdtemp(dir=root)
        return run(["npm", *args], cwd=cwd, fail=fail, ONEPACK_TOKEN=token, npm_config_cache=cache)

    def check(path, status, code, token=None, method="GET"):
        req = request.Request(base + path, method=method)
        if token:
            req.add_header("Authorization", "Bearer " + token)
        try:
            request.urlopen(req, timeout=5)
        except error.HTTPError as e:
            assert e.code == status and json.load(e)["code"] == code, (path, e.code)
        else:
            raise AssertionError(f"expected {status} on {path}")

    def publish(name, version, *opts, deps=None):
        folder = Path(tempfile.mkdtemp(dir=root))
        (folder / "package.json").write_text(json.dumps(dict(
            name=name, version=version, description="test package", dependencies=deps or {})))
        (folder / "index.js").write_text("module.exports = 42;\n")
        selection = ["--scope", "@acme"] if name.startswith("@") else ["--default-registry"]
        destination = configure(folder, publisher, *selection)
        npm("publish", "--registry", destination, *opts, cwd=folder, token=publisher)

    print("Node", run(["node", "-v"]), "npm", npm("-v"), flush=True)
    assert npm("whoami") == "consumer"
    npm("ping")
    publish("widgets", "1.0.0")
    publish("@acme/widgets", "1.2.3", deps={"widgets": "^1.0.0"})
    publish("@acme/widgets", "1.3.0-beta.1", "--tag", "next")
    print("F1 F2 publish OK", flush=True)
    name = "@acme/widgets"
    assert json.loads(npm("view", name, "dist-tags", "--json")) == {"latest": "1.2.3", "next": "1.3.0-beta.1"}
    assert "1.2.3" in npm("view", name, "versions")
    dist = json.loads(npm("view", name, "dist", "--json"))
    assert dist["tarball"] == registry + "@acme/widgets/-/widgets-1.2.3.tgz"
    req = request.Request(dist["tarball"], headers={"Authorization": "Bearer " + reader})
    with request.urlopen(req, timeout=5) as response:
        tarball = response.read()
    assert hashlib.sha1(tarball).hexdigest() == dist["shasum"]
    assert "sha512-" + base64.b64encode(hashlib.sha512(tarball).digest()).decode() == dist["integrity"]
    npm("dist-tag", "add", name + "@1.2.3", "next", token=publisher)
    assert "next: 1.2.3" in npm("dist-tag", "ls", name)
    npm("dist-tag", "rm", name, "next", token=publisher)
    assert "next" not in npm("dist-tag", "ls", name)
    print("F5 F6 view and tags OK", flush=True)
    npm("install", name)
    lock = app / "package-lock.json"
    original = lock.read_text()
    assert not any(t in original for t in secrets)
    packages = json.loads(original)["packages"]
    for p in ("widgets", name):
        dep = packages["node_modules/" + p]
        assert dep["resolved"].startswith(registry) and dep["integrity"].startswith("sha512-")
    npm("ci")
    assert (app / "node_modules/widgets/index.js").is_file()
    print("F3 F4 F11 install, ci and transitive dependency OK", flush=True)
    sri = packages["node_modules/widgets"]["integrity"]
    lock.write_text(original.replace(sri, "sha512-" + ("A" if sri[7] != "A" else "B") + sri[8:]))
    npm("ci", fail="EINTEGRITY")
    lock.write_text(original)
    print("F10 tampered integrity rejected", flush=True)
    check("/npm/js/widgets", 401, "AUTH_REQUIRED")
    check("/npm/js/widgets", 403, "AUTH_SCOPE_MISSING", reader, "PUT")
    check("/npm/js/@other%2fwidgets", 403, "AUTH_PREFIX_DENIED", publisher, "PUT")
    check("/npm/other/widgets", 404, "FEED_NOT_FOUND", reader)
    check("/npm/js/-/package/widgets/dist-tags/next", 403, "AUTH_SCOPE_MISSING", reader, "PUT")
    check("/npm/js/-/package/@other%2fwidgets/dist-tags/beta", 403, "AUTH_PREFIX_DENIED", publisher, "DELETE")
    check("/npm/other/widgets/-/widgets-1.0.0.tgz", 404, "FEED_NOT_FOUND", reader)
    admin("package", "block", "--feed", "js", name, "1.2.3", "--reason", "test", "--yes")
    check("/npm/js/@acme/widgets/-/widgets-1.2.3.tgz", 410, "PACKAGE_BLOCKED", reader)
    blocked = Path(tempfile.mkdtemp(dir=root))
    (blocked / "package.json").write_text('{"name":"blocked-test","version":"1.0.0","private":true}')
    configure(blocked, reader, "--scope", "@acme", "--default-registry")
    npm("install", name + "@1.2.3", cwd=blocked, fail="410")
    npm("ci", fail="410")
    admin("package", "unblock", "--feed", "js", name, "1.2.3", "--reason", "test")
    npm("ci")
    before = json.loads(npm("view", name, "dist-tags", "--json"))
    restart()
    assert json.loads(npm("view", name, "dist-tags", "--json")) == before
    check("/npm/other/widgets", 404, "FEED_NOT_FOUND", reader)
    check("/npm/js/widgets", 403, "AUTH_SCOPE_MISSING", reader, "PUT")
    publish("widgets", "1.1.0")
    assert npm("view", "widgets", "version") == "1.1.0"
    npm("ci")
    assert json.loads((app / "node_modules/widgets/package.json").read_text())["version"] == "1.0.0"
    print("Backup, restore, tags, permissions, new publication and locked npm ci OK", flush=True)
    token_id = json.loads(admin("token", "list", "--principal", "consumer", "--json"))[0]["id"]
    admin("token", "revoke", token_id, "--yes")
    check("/npm/js/widgets", 401, "AUTH_REQUIRED", reader)
    npm("view", "widgets", fail="401")
    run([binary / "onepack", "--url", base, "npm", "init", "--feed", "js",
         "--scope", "@other", "--yes"], cwd=app, ONEPACK_TOKEN=reader, fail="AUTH_REQUIRED")
    assert "@other" not in (app / ".npmrc").read_text()
    for pattern in (".npmrc", "package-lock.json", "*.log"):
        for path in root.rglob(pattern):
            content = path.read_bytes()
            if any(t.encode() in content for t in secrets):
                raise AssertionError("credential leaked in configuration, lockfile or logs")
    print("F7 F8 F9 permissions, isolation, revocation, block and recovery OK")
    print("npm init, doctor, scoped and default registry, configuration and log checks OK")


binary = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as work:
    registry = Registry(Path(work), binary)
    try:
        registry.start()
        token = (registry.data / "initial-admin-token").read_text().strip()
        exercise(registry.root, registry.url, token, registry.recover)
    finally:
        registry.stop()
