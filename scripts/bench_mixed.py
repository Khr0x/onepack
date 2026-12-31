"""Populate the release benchmark server and verify private dependency resolution."""
import json
import os
from pathlib import Path
import subprocess
import sys


def exercise(work, base, onepack, admin, nupkg):
    root = Path(work) / "clients"
    root.mkdir()
    env = dict(PATH=os.environ["PATH"], HOME=str(root), ONEPACK_URL=base,
               ONEPACK_KEYRING="off", ONEPACK_CONFIG_DIR=str(root / "config"), ONEPACK_NO_INPUT="1",
               DOTNET_CLI_TELEMETRY_OPTOUT="1", DOTNET_NOLOGO="1",
               npm_config_ignore_scripts="true", npm_config_audit="false", npm_config_fund="false",
               npm_config_fetch_retries="0", npm_config_update_notifier="false",
               PIP_DISABLE_PIP_VERSION_CHECK="1", PIP_NO_INPUT="1", PIP_CONFIG_FILE=os.devnull,
               PYTHON_KEYRING_BACKEND="keyring.backends.null.Keyring")
    secrets = []

    def run(*args, cwd=root, **settings):
        result = subprocess.run(args, cwd=cwd, env={**env, **settings}, capture_output=True,
                                text=True, timeout=120)
        if any(t in result.stdout + result.stderr for t in secrets):
            raise RuntimeError("benchmark client exposed a test credential")
        if result.returncode:
            raise RuntimeError(f"{args[0]} failed: {(result.stderr or result.stdout)[-700:]}")
        return result.stdout.strip()

    def account(feed, role):
        name = f"{feed}-{role}"
        admin("principal", "create", name, "--kind", "service")
        admin("grant", "add", "--principal", name, "--feed", feed, "--role", role)
        token = admin("token", "create", "--principal", name, "--expires-in-days", "1").strip()
        if not token.startswith("opk_"):
            raise RuntimeError("test token issuance failed")
        secrets.append(token)
        return token

    if os.environ.get("GITHUB_ACTIONS"):
        (root / "global.json").write_text('{"sdk":{"version":"8.0.301","rollForward":"disable"}}')
    versions = dict(dotnet=run("dotnet", "--version"), node=run("node", "--version"),
                    npm=run("npm", "--version"), python=sys.version.split()[0],
                    pip=run(sys.executable, "-m", "pip", "--version").split()[1],
                    twine=run(sys.executable, "-m", "twine", "--version").split()[2])

    # Bench.Pkg0 is part of the 1,000-version NuGet reference corpus.
    net = root / "net"
    net.mkdir()
    app = net / "Bench.App.1.0.0.nupkg"
    nupkg(app, "Bench.App", "1.0.0", b"fixture",
          '<dependencies><dependency id="Bench.Pkg0" version="[1.0.0]"/></dependencies>')
    run(onepack, "package", "push", "--feed", "bench", app, ONEPACK_TOKEN=account("bench", "publisher"))
    reader = account("bench", "reader")
    (net / "NuGet.Config").write_text(
        "<configuration><packageSources><clear/></packageSources></configuration>")
    (net / "test.csproj").write_text(f"""<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup><TargetFramework>net{versions['dotnet'].split('.')[0]}.0</TargetFramework></PropertyGroup>
<ItemGroup><PackageReference Include="Bench.App" Version="[1.0.0]"/></ItemGroup></Project>""")
    run(onepack, "nuget", "init", "--feed", "bench", "--pattern", "*", "--yes",
        cwd=net, ONEPACK_TOKEN=reader)
    run(onepack, "exec", "--feed", "bench", "--", "dotnet", "restore", "-p:NuGetAudit=false",
        cwd=net, ONEPACK_TOKEN=reader, NUGET_PACKAGES=str(net / "packages"),
        NUGET_HTTP_CACHE_PATH=str(net / "http"))
    if {f.name for f in (net / "packages").rglob("*.nupkg")} != {
            "bench.app.1.0.0.nupkg", "bench.pkg0.1.0.0.nupkg"}:
        raise RuntimeError("unexpected NuGet dependency graph")

    admin("feed", "create", "js", "--format", "npm")
    writer, reader = account("js", "publisher"), account("js", "reader")
    registry = base + "/npm/js/"
    for name in ("bench-core", "bench-app", "consumer"):
        folder = root / name
        folder.mkdir()
        deps = {"bench-core": "1.0.0"} if name == "bench-app" else {}
        (folder / "package.json").write_text(json.dumps(dict(name=name, version="1.0.0", dependencies=deps)))
        run(onepack, "npm", "init", "--feed", "js", "--default-registry", "--yes", cwd=folder,
            ONEPACK_TOKEN=reader if name == "consumer" else writer)
        if name != "consumer":
            run("npm", "publish", "--registry", registry, cwd=folder, ONEPACK_TOKEN=writer)
    run("npm", "install", "bench-app@1.0.0", cwd=folder, ONEPACK_TOKEN=reader,
        npm_config_cache=str(root / "install-cache"))
    run("npm", "ci", cwd=folder, ONEPACK_TOKEN=reader, npm_config_cache=str(root / "ci-cache"))
    locked = json.loads((folder / "package-lock.json").read_text())["packages"]
    for name in ("bench-app", "bench-core"):
        key = "node_modules/" + name
        if not locked[key]["resolved"].startswith(registry) or not (folder / key / "package.json").is_file():
            raise RuntimeError("npm dependency did not come from the private feed")

    admin("feed", "create", "py", "--format", "pypi")
    writer, reader = account("py", "publisher"), account("py", "reader")
    py = [sys.executable, "-m"]
    for name in ("bench-core", "bench-app"):
        folder = root / ("py-" + name)
        folder.mkdir()
        module = name.replace("-", "_")
        deps = ["bench-core==1.0.0"] if name == "bench-app" else []
        (folder / "pyproject.toml").write_text(f"""[build-system]
requires = ["setuptools", "wheel"]
build-backend = "setuptools.build_meta"
[project]
name = "{name}"
version = "1.0.0"
dependencies = {json.dumps(deps)}
[tool.setuptools]
py-modules = ["{module}"]
""")
        (folder / (module + ".py")).write_text('VERSION = "1.0.0"\n')
        run(*py, "build", "--wheel", "--no-isolation", cwd=folder)
        run(*py, "twine", "upload", "--non-interactive", "--repository-url", base + "/pypi/py/",
            next((folder / "dist").glob("*.whl")), cwd=folder, TWINE_USERNAME="__token__",
            TWINE_PASSWORD=writer)
    run(onepack, "python", "init", "--feed", "py", "--yes", ONEPACK_TOKEN=reader)
    auth = root / "netrc"
    auth.touch(mode=0o600)
    try:
        auth.write_text(f"machine 127.0.0.1 login __token__ password {reader}\n")
        run(*py, "pip", "--isolated", "install", "--no-cache-dir", "--ignore-installed",
            "--only-binary=:all:", "--target", "installed", "--report", "report.json",
            "bench-app==1.0.0", NETRC=str(auth), PIP_CONFIG_FILE=str(root / ".onepack-python/pip.conf"))
    finally:
        auth.unlink()
    packages = json.loads((root / "report.json").read_text())["install"]
    if ({p["metadata"]["name"] for p in packages} != {"bench-core", "bench-app"}
            or not all(p["download_info"]["url"].startswith(base + "/pypi/py/packages/") for p in packages)):
        raise RuntimeError("unexpected Python dependency graph or source")
    print("Private dependencies OK: dotnet restore, npm install and ci, Twine upload and pip install",
          file=sys.stderr)
    return versions
