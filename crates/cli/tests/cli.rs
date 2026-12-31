//! Phase 6 blocking tests for the CLI (ADR-015, ADR-016): the `onepack` binary
//! against a real in-process `onepackd`.

use std::io::{Cursor, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use onepack_core::{FeedName, PrincipalKind, PrincipalName, Role};
use onepack_server::{Limits, app};
use onepack_storage::{Store, migrate};
use serde_json::{Value, json};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;

struct Server {
    url: String,
    _dir: TempDir,
    admin: String,
    reader: String,
}

/// `onepackd` with an `internal` feed, an administrator, and a reader for that feed.
fn server() -> Server {
    server_with_ttl(3600)
}

fn server_with_ttl(ttl: i64) -> Server {
    let dir = TempDir::new().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (store, admin, reader) = rt.block_on(async {
        migrate(dir.path()).await.unwrap();
        let store = Arc::new(Store::open(dir.path()).await.unwrap());
        let feed = store
            .create_feed(&FeedName::parse("internal").unwrap(), "test")
            .await
            .unwrap();
        let mut tokens = Vec::new();
        for (name, admin) in [("admin", true), ("reader", false)] {
            let p = store
                .create_principal(
                    &PrincipalName::parse(name).unwrap(),
                    PrincipalKind::User,
                    admin,
                    "test",
                )
                .await
                .unwrap();
            if !admin {
                store
                    .set_grant(&p, &feed, Role::Reader, &[], "test")
                    .await
                    .unwrap();
            }
            tokens.push(
                store
                    .create_token(&p, None, ttl, "test")
                    .await
                    .unwrap()
                    .token,
            );
        }
        let reader = tokens.pop().unwrap();
        (store, tokens.pop().unwrap(), reader)
    });
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = app(store, &url, Limits::default());
    std::thread::spawn(move || {
        rt.block_on(async {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
    });
    Server {
        url,
        _dir: dir,
        admin,
        reader,
    }
}

/// Isolated CLI environment: its own configuration, no keychain, and no inherited variables.
struct Cli {
    config: TempDir,
    cwd: TempDir,
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", self.stdout))
    }

    fn error_json(&self) -> Value {
        serde_json::from_str(&self.stderr)
            .unwrap_or_else(|e| panic!("stderr is not JSON ({e}): {}", self.stderr))
    }
}

impl Cli {
    fn new() -> Self {
        Self {
            config: TempDir::new().unwrap(),
            cwd: TempDir::new().unwrap(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_onepack"));
        cmd.args(args)
            .current_dir(self.cwd.path())
            .env("ONEPACK_CONFIG_DIR", self.config.path())
            .env("ONEPACK_KEYRING", "off")
            .env_remove("ONEPACK_TOKEN")
            .env_remove("ONEPACK_URL")
            .env_remove("ONEPACK_CONTEXT")
            .env_remove("ONEPACK_NO_INPUT")
            .env_remove("ONEPACK_TIMEOUT")
            .env_remove("ONEPACK_CA_CERT")
            .env_remove("PIP_CONFIG_FILE")
            .env_remove("PIP_INDEX_URL")
            .env_remove("PIP_EXTRA_INDEX_URL")
            .env_remove("PIP_FIND_LINKS")
            .env_remove("PIP_NO_INDEX")
            .env_remove("PIP_TRUSTED_HOST")
            .env_remove("TWINE_REPOSITORY")
            .env_remove("TWINE_REPOSITORY_URL")
            .stdin(Stdio::null());
        cmd
    }

    fn run_with(&self, args: &[&str], token: Option<&str>, stdin: Option<&str>) -> Run {
        let mut cmd = self.command(args);
        if let Some(t) = token {
            cmd.env("ONEPACK_TOKEN", t);
        }
        let output: Output = match stdin {
            None => cmd.output().unwrap(),
            Some(input) => {
                let mut child = cmd
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(input.as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            }
        };
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn run(&self, args: &[&str], token: &str) -> Run {
        self.run_with(args, Some(token), None)
    }

    fn ok(&self, args: &[&str], token: &str) -> Run {
        let r = self.run(args, token);
        assert_eq!(
            r.code, 0,
            "{args:?}\nstdout: {}\nstderr: {}",
            r.stdout, r.stderr
        );
        r
    }

    fn files_contain(&self, needle: &str) -> bool {
        fn walk(dir: &Path, needle: &str) -> bool {
            std::fs::read_dir(dir).unwrap().flatten().any(|e| {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, needle)
                } else {
                    std::fs::read(&p)
                        .map(|b| String::from_utf8_lossy(&b).contains(needle))
                        .unwrap_or(false)
                }
            })
        }
        walk(self.config.path(), needle) || walk(self.cwd.path(), needle)
    }
}

fn nupkg(dir: &Path, id: &str, version: &str, extra: &str) -> PathBuf {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(format!("{id}.nuspec"), SimpleFileOptions::default())
        .unwrap();
    zip.write_all(
        format!(
            "<package><metadata><id>{id}</id><version>{version}</version><description>{extra}</description></metadata></package>"
        )
        .as_bytes(),
    )
    .unwrap();
    let path = dir.join(format!("{id}.{version}.{}.nupkg", extra.len()));
    std::fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
    path
}

fn context(cli: &Cli, s: &Server) {
    let r = cli.run_with(&["context", "add", "local", "--url", &s.url], None, None);
    assert_eq!(r.code, 0, "{}", r.stderr);
}

#[test]
fn full_flow_without_ui() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    let a = s.admin.as_str();

    cli.ok(&["feed", "create", "payments"], a);
    cli.ok(
        &["principal", "create", "ci-payments", "--kind", "service"],
        a,
    );
    let issued = cli
        .ok(
            &[
                "token",
                "create",
                "--principal",
                "ci-payments",
                "--expires-in-days",
                "7",
                "--json",
            ],
            a,
        )
        .json();
    let ci = issued["token"].as_str().unwrap().to_owned();
    // In text mode, only the token goes to stdout.
    let plain = cli.ok(&["token", "create", "--principal", "ci-payments"], a);
    assert!(plain.stdout.trim().starts_with("opk_"));
    assert_eq!(plain.stdout.trim().lines().count(), 1);

    cli.ok(
        &[
            "grant",
            "add",
            "--principal",
            "ci-payments",
            "--feed",
            "payments",
            "--role",
            "publisher",
            "--publish-pattern",
            "Hemia.Payments.*",
        ],
        a,
    );

    let pkgs = TempDir::new().unwrap();
    let first = nupkg(pkgs.path(), "Hemia.Payments.Core", "1.0.0", "a");
    let pushed = cli
        .ok(
            &[
                "package",
                "push",
                "--feed",
                "payments",
                first.to_str().unwrap(),
                "--json",
            ],
            &ci,
        )
        .json();
    assert_eq!(pushed[0]["status"], "pushed");

    // The same file again: error without the option, success with it.
    let dup = cli.run(
        &[
            "package",
            "push",
            "--feed",
            "payments",
            first.to_str().unwrap(),
        ],
        &ci,
    );
    assert_eq!(dup.code, 6, "{}", dup.stderr);
    assert!(dup.stderr.contains("PACKAGE_VERSION_EXISTS"));
    let skipped = cli
        .ok(
            &[
                "package",
                "push",
                "--feed",
                "payments",
                first.to_str().unwrap(),
                "--skip-existing-identical",
                "--json",
            ],
            &ci,
        )
        .json();
    assert_eq!(skipped[0]["status"], "skipped");
    // Same version, different content: conflict also with the option.
    let other = nupkg(pkgs.path(), "Hemia.Payments.Core", "1.0.0", "different");
    let conflict = cli.run(
        &[
            "package",
            "push",
            "--feed",
            "payments",
            other.to_str().unwrap(),
            "--skip-existing-identical",
        ],
        &ci,
    );
    assert_eq!(conflict.code, 6);
    assert!(conflict.stderr.contains("different content"));
    // Outside its patterns: no permission.
    let foreign = nupkg(pkgs.path(), "Acme.Other", "1.0.0", "a");
    let denied = cli.run(
        &[
            "package",
            "push",
            "--feed",
            "payments",
            foreign.to_str().unwrap(),
        ],
        &ci,
    );
    assert_eq!(denied.code, 4, "{}", denied.stderr);
    assert!(denied.stderr.contains("AUTH_PREFIX_DENIED"));

    let list = cli
        .ok(&["package", "list", "--feed", "payments", "--json"], &ci)
        .json();
    assert_eq!(list[0]["id"], "Hemia.Payments.Core");
    let state = cli
        .ok(
            &[
                "package",
                "unlist",
                "--feed",
                "payments",
                "Hemia.Payments.Core",
                "1.0.0",
                "--json",
            ],
            &ci,
        )
        .json();
    assert_eq!(state["listed"], false);
    let blocked = cli.run(
        &[
            "package",
            "block",
            "--feed",
            "payments",
            "Hemia.Payments.Core",
            "1.0.0",
            "--reason",
            "incident",
        ],
        a,
    );
    assert_eq!(
        blocked.code, 2,
        "without --yes and without a terminal: {}",
        blocked.stderr
    );
    assert!(blocked.stderr.contains("CONFIRMATION_REQUIRED"));
    cli.ok(
        &[
            "package",
            "block",
            "--feed",
            "payments",
            "Hemia.Payments.Core",
            "1.0.0",
            "--reason",
            "incident",
            "--yes",
        ],
        a,
    );
    let inspect = cli
        .ok(
            &[
                "package",
                "inspect",
                "--feed",
                "payments",
                "Hemia.Payments.Core",
                "1.0.0",
                "--json",
            ],
            a,
        )
        .json();
    assert_eq!(inspect["availability"], "blocked");
    assert_eq!(inspect["blocked_reason"], "incident");

    let audit = cli
        .ok(&["audit", "list", "--action", "package.", "--json"], a)
        .json();
    let actions: Vec<&str> = audit
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"package.block") && actions.contains(&"package.unlist"));

    let revoke = cli.ok(
        &["token", "revoke", issued["id"].as_str().unwrap(), "--yes"],
        a,
    );
    assert!(revoke.stdout.contains("revoked"));
    let after = cli.run(&["whoami"], &ci);
    assert_eq!(after.code, 3, "revoked token: {}", after.stderr);

    // No secrets in CLI files.
    assert!(!cli.files_contain(&ci));
    assert!(!cli.files_contain(a));
}

#[test]
fn exit_codes_and_error_format() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);

    let no_token = cli.run_with(&["whoami"], None, None);
    assert_eq!(no_token.code, 3);
    assert!(no_token.stderr.contains("AUTH_REQUIRED"));
    assert!(no_token.stderr.contains("action:"));

    let bad = cli.run(&["whoami"], "opk_0000000000000000_bad");
    assert_eq!(bad.code, 3);

    let forbidden = cli.run(&["principal", "list", "--json"], &s.reader);
    assert_eq!(forbidden.code, 4);
    let err = forbidden.error_json();
    assert_eq!(err["error"]["code"], "AUTH_ADMIN_REQUIRED");
    assert_eq!(err["error"]["request_id"].as_str().map(str::len), Some(16));
    assert!(forbidden.stdout.is_empty(), "errors go to stderr");

    let missing = cli.run(&["feed", "show", "nope"], &s.admin);
    assert_eq!(missing.code, 5);

    let exists = cli.run(&["feed", "create", "internal"], &s.admin);
    assert_eq!(exists.code, 6);

    let invalid = cli.run(&["feed", "create", "Bad Name"], &s.admin);
    assert_eq!(invalid.code, 2);

    let env_missing = cli.run_with(
        &["whoami", "--token-env", "NO_SUCH_VAR_ONEPACK"],
        None,
        None,
    );
    assert_eq!(env_missing.code, 3);
    assert!(env_missing.stderr.contains("NO_SUCH_VAR_ONEPACK"));

    let unreachable = cli.run(&["whoami", "--url", "http://127.0.0.1:9"], &s.admin);
    assert_eq!(unreachable.code, 7, "{}", unreachable.stderr);
    assert!(unreachable.stderr.contains("CONNECT_FAILED"));

    let no_context = Cli::new().run(&["whoami"], &s.admin);
    assert_eq!(no_context.code, 2);
    assert!(no_context.stderr.contains("CONTEXT_MISSING"));
}

#[test]
fn login_requires_a_keychain_and_never_falls_back_to_plain_text() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    let r = cli.run_with(&["login", "--token-stdin"], None, Some(&s.admin));
    assert_eq!(r.code, 9, "{}", r.stderr);
    assert!(r.stderr.contains("KEYCHAIN_UNAVAILABLE"));
    assert!(r.stderr.contains("--token-env"));
    assert!(!cli.files_contain(&s.admin));
}

#[test]
fn contexts() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    cli.run_with(
        &[
            "context",
            "add",
            "other",
            "--url",
            "https://p.example.test/",
        ],
        None,
        None,
    );
    let list = cli
        .run_with(&["context", "list", "--json"], None, None)
        .json();
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["name"], "local");
    assert_eq!(list[0]["current"], true);
    assert_eq!(list[1]["url"], "https://p.example.test");
    cli.run_with(&["context", "use", "other"], None, None);
    let me = cli.run(&["whoami", "--context", "local", "--json"], &s.admin);
    assert_eq!(me.json()["principal"], "admin");
    let removed = cli.run_with(&["context", "remove", "other", "--yes"], None, None);
    assert_eq!(removed.code, 0, "{}", removed.stderr);
    let list = cli
        .run_with(&["context", "list", "--json"], None, None)
        .json();
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn exec_injects_credentials_only_into_the_child() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    // An administrator can access any feed: one variable per feed.
    let r = cli.ok(
        &[
            "exec", "--feed", "internal", "--feed", "customer-a", "--", "sh", "-c",
            "printf '%s\\n%s' \"$NuGetPackageSourceCredentials_onepack_internal\" \"$NuGetPackageSourceCredentials_onepack_customer_a\"",
        ],
        &s.admin,
    );
    let lines: Vec<&str> = r.stdout.lines().collect();
    let as_admin = format!("Username=onepack;Password={}", s.admin);
    assert_eq!(lines, [as_admin.as_str(), as_admin.as_str()]);
    // The parent process receives nothing and nothing is written to disk.
    assert!(std::env::var("NuGetPackageSourceCredentials_onepack_internal").is_err());
    assert!(!cli.files_contain(&s.admin));

    let r = cli.ok(
        &[
            "exec",
            "--feed",
            "internal",
            "--",
            "sh",
            "-c",
            "printf %s \"$NuGetPackageSourceCredentials_onepack_internal\"",
        ],
        &s.reader,
    );
    let expected = format!("Username=onepack;Password={}", s.reader);
    assert_eq!(r.stdout, expected);

    // The child's exit code is propagated.
    let failing = cli.run(
        &["exec", "--feed", "internal", "--", "sh", "-c", "exit 42"],
        &s.reader,
    );
    assert_eq!(failing.code, 42);
    let custom = cli.ok(
        &[
            "exec",
            "--feed",
            "internal",
            "--source-name",
            "corp",
            "--",
            "sh",
            "-c",
            "printf %s \"$NuGetPackageSourceCredentials_corp\"",
        ],
        &s.reader,
    );
    assert_eq!(custom.stdout, expected);
}

/// With an invalid token or without access to the feed, NuGet would only say NU1301: `exec` detects it before
/// launching the command. If the server does not respond, it warns and runs (the cache may suffice).
#[cfg(unix)]
#[test]
fn exec_checks_the_credential_before_running_the_command() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    let marker = cli.cwd.path().join("ran");
    let touch = format!("touch {}", marker.display());

    let bad = cli.run(
        &[
            "--json", "exec", "--feed", "internal", "--", "sh", "-c", &touch,
        ],
        "opk_0000000000000000_invalid",
    );
    assert_eq!(bad.code, 3, "{}", bad.stderr);
    assert!(
        bad.error_json()["error"]["action"]
            .as_str()
            .unwrap()
            .contains("new token")
    );
    assert!(!marker.exists(), "it must not run the command");

    let scope = cli.run(
        &[
            "--json",
            "exec",
            "--feed",
            "customer-a",
            "--",
            "sh",
            "-c",
            &touch,
        ],
        &s.reader,
    );
    assert_eq!(scope.code, 4, "{}", scope.stderr);
    let e = &scope.error_json()["error"];
    assert_eq!(e["code"], "AUTH_SCOPE_MISSING");
    assert!(
        e["action"]
            .as_str()
            .unwrap()
            .contains("--feed customer-a --role reader")
    );
    assert!(!marker.exists());

    // Server down: warning and the command runs.
    let down = cli
        .command(&[
            "--url",
            "http://127.0.0.1:9",
            "--token-env",
            "T",
            "exec",
            "--feed",
            "internal",
            "--",
            "sh",
            "-c",
            &touch,
        ])
        .env("T", &s.reader)
        .output()
        .unwrap();
    assert_eq!(down.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&down.stderr).contains("could not check the credential"));
    assert!(marker.exists());
}

#[test]
fn nuget_init_preserves_existing_config_and_shows_a_diff() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    let existing = r#"<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <!-- do not touch -->
  <packageSources>
    <add key="nuget.org" value="https://api.nuget.org/v3/index.json" protocolVersion="3" />
  </packageSources>
</configuration>
"#;
    let config = cli.cwd.path().join("NuGet.Config");
    std::fs::write(&config, existing).unwrap();

    let dry = cli.run_with(
        &[
            "nuget",
            "init",
            "--feed",
            "internal",
            "--pattern",
            "Hemia.*",
            "--dry-run",
        ],
        None,
        None,
    );
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    assert!(
        dry.stdout.contains("+    <add key=\"onepack_internal\""),
        "{}",
        dry.stdout
    );
    assert!(
        dry.stdout
            .contains("+      <package pattern=\"Hemia.*\" />")
    );
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        existing,
        "--dry-run does not write"
    );

    let no_yes = cli.run_with(
        &[
            "nuget",
            "init",
            "--feed",
            "internal",
            "--pattern",
            "Hemia.*",
        ],
        None,
        None,
    );
    assert_eq!(no_yes.code, 2, "without a terminal --yes is required");

    let applied = cli
        .run_with(
            &[
                "nuget",
                "init",
                "--feed",
                "internal",
                "--pattern",
                "Hemia.*",
                "--yes",
                "--json",
            ],
            None,
            None,
        )
        .json();
    assert_eq!(applied["written"], true);
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(written.contains("<!-- do not touch -->"));
    assert!(written.contains("https://api.nuget.org/v3/index.json"));
    assert!(written.contains(&format!("{}/nuget/internal/v3/index.json", s.url)));
    assert!(written.contains("<packageSource key=\"nuget.org\">"));
    assert!(!written.contains("Password"), "no secrets");

    let again = cli
        .run_with(
            &[
                "nuget",
                "init",
                "--feed",
                "internal",
                "--pattern",
                "Hemia.*",
                "--json",
            ],
            None,
            None,
        )
        .json();
    assert_eq!(again["changed"], false, "idempotent");
}

#[test]
fn doctor_reports_missing_publish_scope_without_leaking_the_token() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    cli.run_with(
        &[
            "nuget",
            "init",
            "--feed",
            "internal",
            "--pattern",
            "Hemia.*",
            "--yes",
        ],
        None,
        None,
    );
    let r = cli.run(
        &[
            "doctor",
            "--feed",
            "internal",
            "--require",
            "publish",
            "--json",
        ],
        &s.reader,
    );
    assert_eq!(r.code, 10, "{}", r.stdout);
    let report = r.json();
    assert_eq!(report["ok"], false);
    let check = |name: &str| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("missing {name}: {report}"))
            .clone()
    };
    let permissions = check("permissions");
    assert_eq!(permissions["status"], "fail");
    assert_eq!(permissions["code"], "AUTH_SCOPE_MISSING");
    assert!(
        permissions["action"]
            .as_str()
            .unwrap()
            .contains("--role publisher")
    );
    for ok in [
        "dns",
        "tcp",
        "tls",
        "credentials",
        "auth",
        "server",
        "service-index",
        "nuget-config",
        "source-mapping",
    ] {
        assert_eq!(check(ok)["status"], "ok", "{ok}: {}", check(ok));
    }
    let secret = s.reader.rsplit('_').next().unwrap();
    assert!(!r.stdout.contains(secret) && !r.stderr.contains(secret));

    // Read access is enough: no failures.
    let fine = cli.run(&["doctor", "--feed", "internal"], &s.reader);
    assert_eq!(fine.code, 0, "{}", fine.stdout);
    assert!(fine.stdout.contains("No failures."));

    // An unreachable server is diagnosed at the network check, before the credential.
    let down = cli.run(
        &["doctor", "--url", "http://127.0.0.1:9", "--json"],
        &s.reader,
    );
    assert_eq!(down.code, 10);
    assert!(down.stdout.contains("CONNECT_FAILED"));
}

/// Minimal server that mimics an older version of onepackd.
fn old_server(capabilities: Option<Value>) -> String {
    use axum::Json;
    use axum::routing::get;
    let mut router = axum::Router::new().route(
        "/api/v1/feeds",
        get(|| async { Json(json!({ "items": [], "next_cursor": null })) }),
    );
    if let Some(caps) = capabilities {
        router = router.route(
            "/api/v1/capabilities",
            get(move || async move { Json(caps) }),
        );
    }
    serve_fixture(router)
}

fn serve_fixture(router: axum::Router) -> String {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        rt.block_on(async { axum::serve(listener, router).await.unwrap() });
    });
    url
}

#[test]
fn newer_cli_against_older_server_fails_with_missing_capability() {
    let cli = Cli::new();
    // N-1 that announces capabilities, but not the audit one.
    let url = old_server(Some(json!({
        "server_version": "0.0.0-n1",
        "api_version": 1,
        "capabilities": ["feeds"]
    })));
    let feeds = cli.run(&["feed", "list", "--url", &url, "--json"], "opk_x_y");
    assert_eq!(feeds.code, 0, "{}", feeds.stderr);
    assert_eq!(feeds.json(), json!([]));
    let audit = cli.run(&["audit", "list", "--url", &url], "opk_x_y");
    assert_eq!(audit.code, 8, "{}", audit.stderr);
    assert!(audit.stderr.contains("CAPABILITY_MISSING"));
    assert!(audit.stderr.contains("0.0.0-n1"));

    // Server from before Phase 6: no capabilities endpoint.
    let url = old_server(None);
    let r = cli.run(&["feed", "list", "--url", &url], "opk_x_y");
    assert_eq!(r.code, 8, "{}", r.stderr);
    assert!(r.stderr.contains("CAPABILITY_MISSING"));
}

/// Shape of a JSON value: keys and types, without data.
fn shape(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
        }
        Value::Array(items) => Value::Array(items.first().map(shape).into_iter().collect()),
        Value::String(_) => json!("string"),
        Value::Number(_) => json!("number"),
        Value::Bool(_) => json!("bool"),
        Value::Null => json!("null"),
    }
}

#[test]
fn json_output_matches_schema_snapshot() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    let a = s.admin.as_str();
    let pkgs = TempDir::new().unwrap();
    let pkg = nupkg(pkgs.path(), "Hemia.Core", "1.0.0", "a");
    let pkg = pkg.to_str().unwrap();
    cli.ok(
        &[
            "nuget",
            "init",
            "--feed",
            "internal",
            "--pattern",
            "Hemia.*",
            "--yes",
        ],
        a,
    );

    cli.ok(&["feed", "create", "js", "--format", "npm"], a);
    cli.ok(&["feed", "create", "py", "--format", "pypi"], a);
    let commands: Vec<(&str, Vec<&str>)> = vec![
        (
            "python init",
            vec!["python", "init", "--feed", "py", "--dry-run"],
        ),
        (
            "npm init",
            vec![
                "npm",
                "init",
                "--feed",
                "js",
                "--scope",
                "@acme",
                "--dry-run",
            ],
        ),
        ("context list", vec!["context", "list"]),
        ("whoami", vec!["whoami"]),
        ("feed create", vec!["feed", "create", "snap"]),
        ("feed list", vec!["feed", "list"]),
        ("feed show", vec!["feed", "show", "internal"]),
        (
            "feed configure",
            vec!["feed", "configure", "snap", "--max-versions", "5"],
        ),
        (
            "principal create",
            vec!["principal", "create", "svc", "--kind", "service"],
        ),
        ("principal list", vec!["principal", "list"]),
        (
            "token create",
            vec!["token", "create", "--principal", "svc", "--name", "n"],
        ),
        ("token list", vec!["token", "list", "--principal", "svc"]),
        (
            "grant add",
            vec![
                "grant",
                "add",
                "--principal",
                "svc",
                "--feed",
                "snap",
                "--role",
                "reader",
            ],
        ),
        ("grant list", vec!["grant", "list", "--feed", "snap"]),
        (
            "package push",
            vec!["package", "push", "--feed", "internal", pkg],
        ),
        (
            "package list",
            vec!["package", "list", "--feed", "internal"],
        ),
        (
            "package inspect",
            vec!["package", "inspect", "--feed", "internal", "Hemia.Core"],
        ),
        (
            "package inspect version",
            vec![
                "package",
                "inspect",
                "--feed",
                "internal",
                "Hemia.Core",
                "1.0.0",
            ],
        ),
        (
            "package unlist",
            vec![
                "package",
                "unlist",
                "--feed",
                "internal",
                "Hemia.Core",
                "1.0.0",
            ],
        ),
        ("audit list", vec!["audit", "list", "--limit", "1"]),
        ("doctor", vec!["doctor", "--feed", "internal"]),
        (
            "nuget init",
            vec![
                "nuget",
                "init",
                "--feed",
                "internal",
                "--pattern",
                "Hemia.*",
                "--dry-run",
            ],
        ),
    ];
    let mut shapes = serde_json::Map::new();
    for (name, mut args) in commands {
        args.push("--json");
        let r = cli.ok(&args, a);
        shapes.insert(name.to_owned(), shape(&r.json()));
    }
    let error = cli.run(&["feed", "show", "nope", "--json"], a);
    shapes.insert("error".to_owned(), shape(&error.error_json()));
    let actual = Value::Object(shapes);

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/json-schema.json");
    if std::env::var_os("ONEPACK_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&actual).unwrap() + "\n").unwrap();
    }
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .expect("missing the snapshot; generate it with ONEPACK_UPDATE_SNAPSHOTS=1"),
    )
    .unwrap();
    assert_eq!(
        actual, expected,
        "the --json output changed shape: this is a contract change (ADR-015). \
         If intentional, regenerate with ONEPACK_UPDATE_SNAPSHOTS=1 and document the change."
    );
}

#[test]
fn feed_formats_are_visible_and_doctor_does_not_probe_nuget_for_other_feeds() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    for format in ["nuget", "npm", "pypi"] {
        let result = cli.ok(
            &["feed", "create", format, "--format", format, "--json"],
            &s.admin,
        );
        assert_eq!(result.json()["format"], format);
        let show = cli.ok(&["feed", "show", format], &s.admin);
        assert!(
            show.stdout
                .lines()
                .any(|line| line.starts_with("format:") && line.ends_with(format))
        );
        if format == "nuget" {
            continue;
        }
        let report = cli.run(&["doctor", "--feed", format, "--json"], &s.admin);
        assert_eq!(report.code, 0);
        let checks = report.json()["checks"].as_array().unwrap().clone();
        assert!(
            checks
                .iter()
                .any(|c| c["name"] == "format" && c["status"] == "ok")
        );
        assert!(
            checks
                .iter()
                .any(|c| c["name"] == "service-index" && c["status"] == "skip")
        );
        let push = cli.run(
            &[
                "package",
                "push",
                "--feed",
                format,
                "unused.nupkg",
                "--json",
            ],
            &s.admin,
        );
        assert_eq!(push.error_json()["error"]["code"], "FEED_FORMAT_MISMATCH");
        let exec = cli.run(
            &["exec", "--feed", format, "--", "should-never-run"],
            &s.admin,
        );
        assert_eq!(exec.code, 2);
        assert!(exec.stderr.contains("FEED_FORMAT_MISMATCH"));
    }
    let list = cli.ok(&["feed", "list"], &s.admin);
    assert!(list.stdout.contains("FORMAT"));
    assert!(list.stdout.contains("pypi"));
    assert_eq!(
        cli.run(
            &["feed", "create", "invalid", "--format", "maven"],
            &s.admin
        )
        .code,
        2
    );
}

#[test]
fn legacy_servers_never_receive_a_non_nuget_create() {
    let cli = Cli::new();
    let url = old_server(Some(json!({
        "server_version":"v1", "api_version":1, "capabilities":["feeds"]
    })));
    for format in ["npm", "pypi"] {
        let result = cli.run(
            &[
                "--url", &url, "feed", "create", "sample", "--format", format,
            ],
            "opk_x_y",
        );
        assert_eq!(result.code, 8, "{}", result.stderr);
        assert!(result.stderr.contains("CAPABILITY_MISSING") && result.stderr.contains("formats"));
    }
}

#[test]
fn npm_init_is_explicit_additive_and_idempotent() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    cli.ok(&["feed", "create", "js", "--format", "npm"], &s.admin);
    let path = cli.cwd.path().join(".npmrc");
    let old = "# project\r\nregistry=https://registry.npmjs.org/\r\n@other:registry=https://elsewhere.test/\r\n//elsewhere.test/:_authToken=${OTHER_TOKEN}\r\nfund=false";
    std::fs::write(&path, old).unwrap();
    let args = [
        "npm", "init", "--feed", "js", "--scope", "@acme", "--scope", "@acme", "--json",
    ];
    let run = |extra: &[&str]| cli.run(&[&args[..], extra].concat(), &s.admin);
    let preview = run(&["--dry-run"]);
    assert_eq!(preview.code, 0, "{}", preview.stderr);
    assert_eq!(preview.json()["written"], false);
    assert_eq!(preview.json()["additions"].as_array().unwrap().len(), 2);
    assert!(!preview.stdout.contains("OTHER_TOKEN"));
    assert_eq!(
        run(&["--no-input"]).error_json()["error"]["code"],
        "CONFIRMATION_REQUIRED"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
    let init = run(&["--yes"]);
    assert_eq!(init.json()["written"], true);
    assert_eq!(init.json()["created"], false);
    let registry = format!("{}/npm/js/", s.url);
    let expected = format!(
        "{old}\r\n@acme:registry={registry}\r\n{}:_authToken=${{ONEPACK_TOKEN}}\r\n",
        &registry[5..]
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    let again = run(&[]);
    assert_eq!(again.json()["changed"], false);
    assert_eq!(again.json()["written"], false);
    let conflict = run(&["--default-registry", "--yes"]);
    assert_eq!(conflict.error_json()["error"]["code"], "INVALID_NPM_CONFIG");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    let report = cli.ok(
        &["doctor", "--feed", "js", "--scope", "@acme", "--json"],
        &s.admin,
    );
    assert!(report.stdout.contains("npm-whoami") && report.stdout.contains("npm-config"));
    let missing = cli.run(
        &["doctor", "--feed", "js", "--scope", "@missing", "--json"],
        &s.admin,
    );
    assert_eq!(missing.code, 10);
    assert!(missing.stdout.contains("NPM_CONFIG_MISSING"));
    assert!(!cli.files_contain(&s.admin));
    for result in [preview, init, again, conflict, report, missing] {
        assert!(!result.stdout.contains(&s.admin) && !result.stderr.contains(&s.admin));
    }
}

#[test]
fn npm_init_and_doctor_keep_conflicts_and_secrets_private() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    cli.ok(&["feed", "create", "js", "--format", "npm"], &s.admin);
    let path = cli.cwd.path().join(".npmrc");
    for text in [
        format!("//other.example/:_authToken={}\n", s.reader),
        format!("registry=https://user:{}@example.test/\n", s.reader),
        "//other.example/:_authToken=${ONEPACK_TOKEN}\n".into(),
        "@acme:registry=https://elsewhere.test/\n".into(),
        "@acme:registry=x\n@acme:registry=y\n".into(),
    ] {
        std::fs::write(&path, &text).unwrap();
        for (args, code) in [
            (
                vec![
                    "npm", "init", "--feed", "js", "--scope", "@acme", "--yes", "--json",
                ],
                2,
            ),
            (
                vec!["doctor", "--feed", "js", "--scope", "@acme", "--json"],
                10,
            ),
        ] {
            let result = cli.run(&args, &s.admin);
            assert_eq!(result.code, code);
            for forbidden in [
                &s.reader[..],
                &s.admin[..],
                "other.example",
                "elsewhere.test",
            ] {
                assert!(!result.stdout.contains(forbidden) && !result.stderr.contains(forbidden));
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn npm_init_requires_a_server_with_the_right_protocol_and_a_live_token() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    cli.ok(&["feed", "create", "js", "--format", "npm"], &s.admin);
    let args = [
        "npm",
        "init",
        "--feed",
        "js",
        "--default-registry",
        "--yes",
        "--json",
    ];
    let old = old_server(Some(
        json!({"server_version":"v1","api_version":1,"capabilities":["feeds","formats","formats.nuget"]}),
    ));
    let expired = server_with_ttl(-1);
    for (base, token, expected, code) in [
        (&old, &s.admin, 8, "CAPABILITY_MISSING"),
        (&s.url, &s.reader, 5, "FEED_NOT_FOUND"),
        (&expired.url, &expired.admin, 3, "AUTH_REQUIRED"),
    ] {
        let result = cli.run(&[&args[..], &["--url", base]].concat(), token);
        assert_eq!(result.code, expected);
        assert_eq!(result.error_json()["error"]["code"], code);
        assert!(!result.stderr.contains(token) && !result.stdout.contains(token));
    }
    let wrong = cli.run(
        &[
            "npm",
            "init",
            "--feed",
            "internal",
            "--default-registry",
            "--yes",
            "--json",
        ],
        &s.admin,
    );
    assert_eq!(wrong.error_json()["error"]["code"], "FEED_FORMAT_MISMATCH");
    assert_eq!(
        cli.run(&["npm", "init", "--feed", "js", "--yes"], &s.admin)
            .code,
        2
    );
    assert!(!cli.cwd.path().join(".npmrc").exists());
    let result = cli
        .command(
            &[
                &args[..],
                &["--token-env", "WEB_TOKEN", "--config", "custom.npmrc"],
            ]
            .concat(),
        )
        .env("WEB_TOKEN", &s.admin)
        .output()
        .unwrap();
    assert!(result.status.success());
    let text = std::fs::read_to_string(cli.cwd.path().join("custom.npmrc")).unwrap();
    assert!(text.starts_with("registry=") && text.contains("${WEB_TOKEN}"));
    assert!(!cli.files_contain(&s.admin));
}

#[test]
fn python_pair_is_explicit_idempotent_and_secret_free() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    cli.ok(&["feed", "create", "py", "--format", "pypi"], &s.admin);
    let dir = cli.cwd.path().join(".onepack-python");
    let args = ["python", "init", "--feed", "py", "--json", "--no-input"];
    let preview = cli
        .ok(&[&args[..], &["--dry-run"]].concat(), &s.admin)
        .json();
    assert_eq!(preview["index_url"], format!("{}/pypi/py/simple/", s.url));
    assert_eq!(preview["repository_url"], format!("{}/pypi/py/", s.url));
    assert_eq!(preview["additions"], json!(["pip.conf", ".pypirc"]));
    assert_eq!(preview["written"], false);
    assert_eq!(
        cli.run(&args, &s.admin).error_json()["error"]["code"],
        "CONFIRMATION_REQUIRED"
    );
    assert!(!dir.exists());
    let apply = [&args[..], &["--yes"]].concat();
    let result = cli.ok(&apply, &s.admin);
    assert_eq!(result.json()["written"], true);
    assert!(!result.stdout.contains(&s.admin));
    assert_eq!(cli.ok(&args, &s.admin).json()["changed"], false);
    let pip = std::fs::read_to_string(dir.join("pip.conf")).unwrap();
    let twine = std::fs::read_to_string(dir.join(".pypirc")).unwrap();
    assert!(pip.contains(&format!("index-url = {}/pypi/py/simple/", s.url)));
    assert!(!pip.contains("pypi.org"));
    assert!(twine.contains(&format!("repository = {}/pypi/py/", s.url)));
    assert!(!twine.contains("password"));
    assert!(!cli.files_contain(&s.admin));
    let check = [
        "doctor",
        "--feed",
        "py",
        "--config",
        ".onepack-python",
        "--json",
    ];
    let report = cli.ok(&check, &s.admin).json();
    for name in ["pypi-index", "python-config", "python-sources"] {
        assert!(
            report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == name && c["status"] == "ok")
        )
    }
    std::fs::remove_file(dir.join("pip.conf")).unwrap();
    assert_eq!(cli.run(&check, &s.admin).code, 10);
    assert_eq!(
        cli.ok(&apply, &s.admin).json()["additions"],
        json!(["pip.conf"])
    );
    let custom = cli
        .command(
            &[
                &apply[..],
                &["--config", "custom", "--token-env", "PY_READER"],
            ]
            .concat(),
        )
        .env("PY_READER", &s.admin)
        .output()
        .unwrap();
    assert!(custom.status.success() && cli.cwd.path().join("custom/.pypirc").is_file());
}

#[test]
fn python_rejects_private_source_overrides_without_reporting_their_values() {
    let s = server();
    let cli = Cli::new();
    context(&cli, &s);
    cli.ok(&["feed", "create", "py", "--format", "pypi"], &s.admin);
    let dir = cli.cwd.path().join(".onepack-python");
    let init = ["python", "init", "--feed", "py", "--yes", "--json"];
    let check = ["doctor", "--feed", "py", "--json"];
    cli.ok(&init, &s.admin);
    let foreign = format!("https://user:{}@other.test/simple/", s.reader);
    for var in [
        "PIP_CONFIG_FILE",
        "PIP_INDEX_URL",
        "PIP_EXTRA_INDEX_URL",
        "PIP_FIND_LINKS",
        "PIP_TRUSTED_HOST",
        "TWINE_REPOSITORY_URL",
    ] {
        let out = cli
            .command(&check)
            .env("ONEPACK_TOKEN", &s.admin)
            .env(var, &foreign)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(10));
        let report = String::from_utf8(out.stdout).unwrap();
        assert!(report.contains("PYTHON_SOURCE_OVERRIDE") && report.contains(var));
        for secret in [&s.reader, &s.admin] {
            assert!(
                !report.contains(secret) && !String::from_utf8_lossy(&out.stderr).contains(secret)
            )
        }
    }
    for (file, contents) in [
        (
            "pip.conf",
            format!("[global]\nextra-index-url = {foreign}\n"),
        ),
        (".pypirc", format!("[onepack]\npassword = {}\n", s.reader)),
    ] {
        let path = dir.join(file);
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, &contents).unwrap();
        for (cmd, code) in [(&init[..], 2), (&check[..], 10)] {
            let result = cli.run(cmd, &s.admin);
            assert_eq!(result.code, code);
            let output = result.stdout + &result.stderr;
            assert!(output.contains("INVALID_PYTHON_CONFIG"));
            assert!(
                !output.contains(&s.admin)
                    && !output.contains(&s.reader)
                    && !output.contains("other.test")
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        std::fs::write(&path, original).unwrap();
    }
}

#[test]
fn python_requires_capability_access_format_and_live_credentials_before_writing() {
    let cli = Cli::new();
    let s = server();
    context(&cli, &s);
    cli.ok(&["feed", "create", "py", "--format", "pypi"], &s.admin);
    let old = old_server(Some(
        json!({"server_version":"old","api_version":1,"capabilities":["feeds","formats","formats.nuget"]}),
    ));
    let expired = server_with_ttl(-1);
    for (base, feed, token, exit, code) in [
        (&old, "py", &s.admin, 8, "CAPABILITY_MISSING"),
        (&s.url, "internal", &s.admin, 2, "FEED_FORMAT_MISMATCH"),
        (&s.url, "py", &s.reader, 5, "FEED_NOT_FOUND"),
        (&expired.url, "py", &expired.admin, 3, "AUTH_REQUIRED"),
    ] {
        let r = cli.run(
            &[
                "python", "init", "--feed", feed, "--yes", "--json", "--url", base,
            ],
            token,
        );
        assert_eq!(r.code, exit);
        assert_eq!(r.error_json()["error"]["code"], code);
        assert!(!r.stdout.contains(token) && !r.stderr.contains(token));
        if exit == 3 || exit == 8 {
            assert!(r.error_json()["error"]["action"].is_string())
        }
    }
    let r = cli.run(
        &["doctor", "--feed", "py", "--url", &expired.url, "--json"],
        &expired.admin,
    );
    assert_eq!(r.code, 10);
    assert!(r.stdout.contains("AUTH_REQUIRED") && !r.stdout.contains(&expired.admin));
    assert!(!cli.cwd.path().join(".onepack-python").exists());
}

#[test]
fn python_diagnoses_an_unavailable_or_invalid_index_without_exposing_proxy_text() {
    use axum::{Json, Router, response::Redirect, routing::get};
    let cli = Cli::new();
    let server = |enabled: bool| {
        let caps = if enabled {
            vec!["formats", "formats.pypi"]
        } else {
            vec!["formats"]
        };
        let router=Router::new()
            .route("/api/v1/capabilities",get(move ||async move{Json(json!({"api_version":1,"server_version":"fixture","capabilities":caps}))}))
            .route("/api/v1/whoami",get(||async{Json(json!({"principal":"admin","kind":"user","administrator":true,"token_id":"fixture","grants":[]}))}))
            .route("/api/v1/feeds/{name}",get(|axum::extract::Path(name):axum::extract::Path<String>|async move{
                Json(json!({"name":name,"format":"pypi","created_at":"today","versions":0,"storage_bytes":0}))
            }))
            .route("/pypi/invalid/simple/",get(||async{"<html>private proxy text</html>"}))
            .route("/pypi/denied/simple/",get(||async{(axum::http::StatusCode::UNAUTHORIZED,"private proxy text")}))
            .route("/pypi/redirect/simple/",get(||async{Redirect::temporary("/elsewhere")}))
            .route("/elsewhere",get(||async{Json(json!({"meta":{"api-version":"1.0"},"projects":[]}))}));
        serve_fixture(router)
    };
    let old = server(false);
    let broken = server(true);
    for (url, feed, code) in [
        (&old, "py", "CAPABILITY_MISSING"),
        (&broken, "invalid", "INVALID_RESPONSE"),
        (&broken, "denied", "AUTH_REQUIRED"),
        (&broken, "redirect", "PYPI_INDEX_UNAVAILABLE"),
    ] {
        for args in [vec!["doctor"], vec!["python", "init", "--yes"]] {
            let flags = ["--feed", feed, "--url", url, "--json"];
            let result = cli.run(&[&args[..], &flags].concat(), "opk_example_hidden");
            if args[0] == "doctor" {
                assert_eq!(result.code, 10)
            } else {
                assert_ne!(result.code, 0)
            }
            let output = result.stdout + &result.stderr;
            assert!(
                output.contains(code) && output.contains("action"),
                "{output}"
            );
            assert!(
                !output.contains("private proxy text") && !output.contains("opk_example_hidden")
            );
        }
    }
    assert!(!cli.cwd.path().join(".onepack-python").exists());
}
