//! End-to-end tests for the Overpay-backed CLI subcommands.
//!
//! Each test spins up a `wiremock` server that pretends to be the Rails
//! app, points `OVERPAY_RAILS_URL` at it, and drives the compiled binary
//! via `assert_cmd`.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

use assert_cmd::cargo::cargo_bin;
use assert_cmd::Command;
use predicates::str::contains;
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ABANDON_12: &str = "abandon abandon abandon abandon abandon abandon \
     abandon abandon abandon abandon abandon about";

fn init_and_import(db_path: &Path) {
    // `init` scaffolds prod/dev/staging.owallet files; point OWALLET_CONFIG_DIR
    // at the per-test tempdir so they land there instead of next to the
    // binary (target/debug), where a stray prod.owallet would clobber other
    // tests' OVERPAY_RAILS_URL with the production default.
    let config_dir = db_path.parent().unwrap();
    Command::cargo_bin("owallet")
        .unwrap()
        .env("OWALLET_DB_PATH", db_path)
        .env("OWALLET_PASSWORD", "pw")
        .env("OWALLET_CONFIG_DIR", config_dir)
        .arg("init")
        .assert()
        .success();
    Command::cargo_bin("owallet")
        .unwrap()
        .env("OWALLET_DB_PATH", db_path)
        .env("OWALLET_PASSWORD", "pw")
        .env("OWALLET_CONFIG_DIR", config_dir)
        // `import` now prompts for a per-wallet password; supply it
        // non-interactively for the test harness.
        .env("OWALLET_WALLET_PASSWORD", "wallet-pw")
        .arg("import")
        .arg("--mnemonic")
        .arg(ABANDON_12)
        .assert()
        .success();
}

/// Write a `test.owallet` config carrying the wiremock Rails URL and return
/// its path. Passing `--config <path>` makes the binary read this file and
/// ignore any scaffolded `prod.owallet` (which would otherwise clobber
/// OVERPAY_RAILS_URL with the production default), so the command talks to
/// the mock server rather than the real overpay.com.
fn write_test_config(dir: &Path, rails_url: &str) -> std::path::PathBuf {
    let path = dir.join("test.owallet");
    std::fs::write(&path, format!("OVERPAY_RAILS_URL={rails_url}\n")).unwrap();
    path
}

// ---------------------------------------------------------------------------
// list marketplace
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_marketplace_pretty_prints_response() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/listings"))
        .and(query_param("category", "books"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "L1", "title": "Hello World", "seller_slug": "alice", "price_usd": 9.99},
                {"id": "L2", "title": "Another",     "seller_slug": "bob",   "price_usd": 19.00},
            ],
            "next_cursor": "cur_next"
        })))
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let server_uri = server.uri();
    let db_path = tmp.path().join("test.db");
    let config = write_test_config(tmp.path(), &server_uri);
    tokio::task::spawn_blocking(move || {
        Command::cargo_bin("owallet")
            .unwrap()
            .env("OWALLET_DB_PATH", &db_path)
            .env("OWALLET_PASSWORD", "pw")
            .arg("--config")
            .arg(&config)
            .arg("list")
            .arg("marketplace")
            .arg("--category")
            .arg("books")
            .arg("--limit")
            .arg("10")
            .assert()
            .success()
            .stdout(contains("Hello World"))
            .stdout(contains("Another"))
            .stdout(contains("Next page: --cursor cur_next"));
    })
    .await
    .unwrap();
}

// ---------------------------------------------------------------------------
// account with a stored token
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_fetches_overpay_info_when_token_present() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "username": "alice",
            "account_number": "1234567890123456",
            "email": "alice@example.com",
        })))
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let server_uri = server.uri();
    let config = write_test_config(tmp.path(), &server_uri);

    let db_path2 = db_path.clone();
    let server_uri2 = server_uri.clone();
    tokio::task::spawn_blocking(move || {
        init_and_import(&db_path2);

        // Inject a bearer token directly via the DB API. host_key() is the
        // trimmed OVERPAY_RAILS_URL, which --config sets to the mock server.
        let mut db = owallet_db::Database::open(&db_path2).unwrap();
        assert!(db.unlock("pw").unwrap());
        let npub = db.read_default_npub().unwrap().unwrap();
        let host = server_uri2.trim_end_matches('/').to_string();
        db.write_token(&npub, &host, "tok_abc", "overpay-oauth")
            .unwrap();
    })
    .await
    .unwrap();

    let db_path3 = db_path.clone();
    tokio::task::spawn_blocking(move || {
        Command::cargo_bin("owallet")
            .unwrap()
            .env("OWALLET_DB_PATH", &db_path3)
            .env("OWALLET_PASSWORD", "pw")
            // Dead RPC endpoint: the on-chain balance lookups fail fast and
            // render as "(error: …)" rows instead of hanging on the public
            // Base RPC. The Overpay account fields are what this test asserts.
            .env("EVM_RPC_URL", "http://127.0.0.1:1")
            .arg("--config")
            .arg(&config)
            .arg("account")
            .assert()
            .success()
            // `account` now prints a Field/Value table (#307); assert the
            // Overpay identity the mock returns is surfaced.
            .stdout(contains("Username"))
            .stdout(contains("alice"))
            .stdout(contains("Account Number"))
            .stdout(contains("1234567890123456"));
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_falls_back_to_nip98_when_no_token() {
    // No Bearer stored → the `account` command must sign the live fetch
    // with a NIP-98 envelope using the wallet key.
    let server = MockServer::start().await;
    use wiremock::matchers::header_regex;
    Mock::given(method("GET"))
        .and(path("/api/v1/account"))
        .and(header_regex("authorization", r"^Nostr .+$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "username": "alice-via-nip98",
            "account_number": "1234567890123456",
        })))
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let db_path2 = db_path.clone();
    let server_uri = server.uri();
    let config = write_test_config(tmp.path(), &server_uri);
    tokio::task::spawn_blocking(move || {
        init_and_import(&db_path2);
        Command::cargo_bin("owallet")
            .unwrap()
            .env("OWALLET_DB_PATH", &db_path2)
            .env("OWALLET_PASSWORD", "pw")
            // Dead RPC endpoint so balance lookups fail fast instead of
            // hanging on the public Base RPC (see the token-present test).
            .env("EVM_RPC_URL", "http://127.0.0.1:1")
            .arg("--config")
            .arg(&config)
            .arg("account")
            .assert()
            .success()
            // No stored bearer → the account fetch is signed with NIP-98, which
            // the mock requires via its `authorization: ^Nostr ` matcher. The
            // username it returns proves the NIP-98-authed call succeeded.
            .stdout(contains("Username"))
            .stdout(contains("alice-via-nip98"));
    })
    .await
    .unwrap();
}

// ---------------------------------------------------------------------------
// authorize (device sign-in end-to-end against a fake Rails, issue #442)
// ---------------------------------------------------------------------------

/// Mount the device authorization start and the account lookup. `interval`
/// is how often the CLI polls.
async fn mount_device_start(server: &MockServer, interval: u64) {
    Mock::given(method("POST"))
        .and(path("/oauth/device_authorization"))
        .and(body_string_contains("code_challenge_method=S256"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "dev_code_test_0123456789",
            "user_code": "BCDF-GHJK",
            "verification_uri": format!("{}/device", server.uri()),
            "verification_uri_complete": format!("{}/device?code=BCDF-GHJK", server.uri()),
            "expires_in": 900,
            "interval": interval,
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "username": "alice",
            "account_number": "1234567890123456",
        })))
        .mount(server)
        .await;
}

/// Start `owallet authorize` against the mock and read stdout until the
/// sign-in code is printed. Returns the child, the reader and what it read.
async fn start_authorize(
    db_path: &Path,
    config: &Path,
) -> (
    std::process::Child,
    BufReader<std::process::ChildStdout>,
    String,
) {
    let mut child = std::process::Command::new(cargo_bin("owallet"))
        .env("OWALLET_DB_PATH", db_path)
        .env("OWALLET_PASSWORD", "pw")
        // Suppress any actual browser opening.
        .env("BROWSER", "/bin/true")
        .arg("--config")
        .arg(config)
        .arg("authorize")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut accum = String::new();
    // Generous: in a debug build, init + unlock (PBKDF2) for several tests
    // running in parallel can take well over 20s before the link prints.
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    while std::time::Instant::now() < deadline && !accum.contains("BCDF-GHJK.") {
        let mut line = String::new();
        let n = tokio::task::block_in_place(|| reader.read_line(&mut line)).unwrap_or(0);
        if n == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        accum.push_str(&line);
    }
    assert!(
        accum.contains("/device?code=BCDF-GHJK"),
        "link not printed; stdout so far:\n{accum}"
    );
    (child, reader, accum)
}

fn stored_token(db_path: &Path, server_uri: &str) -> Option<String> {
    let host = server_uri.trim_end_matches('/').to_string();
    let mut db = owallet_db::Database::open(db_path).unwrap();
    assert!(db.unlock("pw").unwrap());
    let npub = db.read_default_npub().unwrap().unwrap();
    db.read_token(&npub, &host).unwrap()
}

/// The person approves on overpay.com from another device: polling picks
/// the approval up with nothing typed here and nothing listening locally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authorize_finishes_by_polling_after_approval() {
    let server = MockServer::start().await;
    mount_device_start(&server, 1).await;
    // Not decided yet on the first poll, approved on the next.
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("device_code=dev_code_test_0123456789"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(json!({"error": "authorization_pending"})),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("device_code=dev_code_test_0123456789"))
        .and(body_string_contains("code_verifier="))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok_test", "token_type": "Bearer",
        })))
        .with_priority(2)
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let server_uri = server.uri();
    let config = write_test_config(tmp.path(), &server_uri);
    let db_path2 = db_path.clone();
    tokio::task::spawn_blocking(move || init_and_import(&db_path2))
        .await
        .unwrap();

    let (child, mut reader, mut accum) = start_authorize(&db_path, &config).await;
    let mut rest = String::new();
    tokio::task::block_in_place(|| {
        let _ = reader.read_to_string(&mut rest);
    });
    accum.push_str(&rest);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "binary failed.\nstdout:\n{accum}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(accum.contains("Authorized"), "stdout: {accum}");
    assert!(accum.contains("alice"), "stdout: {accum}");
    assert_eq!(
        stored_token(&db_path, &server_uri).as_deref(),
        Some("tok_test")
    );
}

/// When polling can't hear the approval, the person pastes the code the
/// approval page shows. A wrong paste is refused without ending the
/// sign-in; the right one finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authorize_completes_from_a_pasted_code() {
    use std::io::Write;
    let server = MockServer::start().await;
    // Poll rarely, so the paste is what finishes it.
    mount_device_start(&server, 600).await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains("code=THE_PASTED_CODE_0123456789"))
        .and(body_string_contains(
            "redirect_uri=urn%3Aietf%3Awg%3Aoauth%3A2.0%3Aoob",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok_pasted", "token_type": "Bearer",
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .with_priority(5)
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let server_uri = server.uri();
    let config = write_test_config(tmp.path(), &server_uri);
    let db_path2 = db_path.clone();
    tokio::task::spawn_blocking(move || init_and_import(&db_path2))
        .await
        .unwrap();

    let (mut child, mut reader, mut accum) = start_authorize(&db_path, &config).await;
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "A_WRONG_CODE_FROM_ELSEWHERE").unwrap();
    stdin.flush().unwrap();
    // Give the wrong one time to be refused before the right one arrives.
    tokio::time::sleep(Duration::from_secs(2)).await;
    writeln!(stdin, "THE_PASTED_CODE_0123456789").unwrap();
    stdin.flush().unwrap();

    let mut rest = String::new();
    tokio::task::block_in_place(|| {
        let _ = reader.read_to_string(&mut rest);
    });
    accum.push_str(&rest);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "failed.\nstdout:\n{accum}\nstderr:\n{stderr}"
    );
    assert!(accum.contains("Authorized"), "stdout: {accum}");
    assert!(stderr.contains("That code didn't work"), "stderr: {stderr}");
    assert_eq!(
        stored_token(&db_path, &server_uri).as_deref(),
        Some("tok_pasted")
    );
}

// ---------------------------------------------------------------------------
// login (needs a stored token)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_errors_without_token() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let db_path2 = db_path.clone();
    tokio::task::spawn_blocking(move || {
        init_and_import(&db_path2);
        Command::cargo_bin("owallet")
            .unwrap()
            .env("OWALLET_DB_PATH", &db_path2)
            .env("OWALLET_PASSWORD", "pw")
            .arg("login")
            .assert()
            .failure()
            .stderr(contains("not authorized"));
    })
    .await
    .unwrap();
}

// Needed for the std::io::Read trait on BufReader's underlying stdout.
use std::io::Read as _;
