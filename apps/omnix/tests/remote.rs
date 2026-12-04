//! Remote control (`docs/omnix.md` 4.10 "Remote"):
//! `omnix serve --remote --bind 127.0.0.1` beside its loopback listener,
//! driven by a test phone that speaks TLS pinned to the certificate's
//! sha256, the way the QR's `fp` pins it: pairing end to end, a wrong, an
//! expired and a reused code, each scope against the routes it covers, the
//! desktop's own routes refused to any phone, the lockout, a revoke closing
//! an open stream, a phone idle 30 days, and plain HTTP off a tunnel.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use httpmock::MockServer;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// How long a poll or a read on the server runs before the test fails as
/// hung; each returns as soon as its answer is there, so the bound only
/// guards a hang and a loaded machine stays well inside it.
const POLL_BOUND: Duration = Duration::from_secs(120);

struct Server {
    child: Child,
    home: tempfile::TempDir,
    loopback: SocketAddr,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn isolate_user_home() {
    static ONCE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = ONCE.get_or_init(|| tempfile::tempdir().unwrap());
    // SAFETY: set before any server starts, never changed after.
    unsafe { std::env::set_var("OMNIX_USER_HOME", dir.path()) };
    // SAFETY: as above.
    unsafe { std::env::set_var("OMNIX_TRUST_ALL", "1") };
    #[cfg(windows)]
    // SAFETY: as above.
    unsafe {
        std::env::set_var("OMNIX_SANDBOX", "unconfined")
    };
}

fn write_config(home: &Path, local: &str, remote: &str) {
    std::fs::write(
        home.join("config.toml"),
        format!(
            r#"
            [providers.local]
            base_url = "{local}"

            [routes.default]
            candidates = [{{ provider = "local", model = "test-model" }}]

            [server.remote]
            port = 0
            {remote}
            "#
        ),
    )
    .unwrap();
}

fn spawn(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_omnix"));
    cmd.args(args)
        .env("OMNIX_HOME", home)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.spawn().unwrap()
}

fn wait_for_boot(home: &Path) -> (u16, String) {
    let path = home.join("serve.json");
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            return (
                v["port"].as_u64().unwrap() as u16,
                v["token"].as_str().unwrap().to_string(),
            );
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "omnix serve never wrote serve.json"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `omnix serve --remote --bind 127.0.0.1 --port 0`, the remote listener on
/// a port of its own (`[server.remote] port = 0`).
fn start(local: &str, env: &[(&str, &str)]) -> Server {
    isolate_user_home();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), local, "");
    let child = spawn(
        home.path(),
        &["serve", "--port", "0", "--remote", "--bind", "127.0.0.1"],
        env,
    );
    let (port, token) = wait_for_boot(home.path());
    Server {
        child,
        home,
        loopback: SocketAddr::from(([127, 0, 0, 1], port)),
        token,
    }
}

fn parse(buf: &[u8]) -> (u16, String) {
    let text = String::from_utf8_lossy(buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

fn raw(method: &str, path: &str, token: Option<&str>, body: Option<&Value>) -> Vec<u8> {
    let body = body.map(Value::to_string).unwrap_or_default();
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

impl Server {
    /// The desktop's call on the loopback listener.
    fn desk(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let mut s = TcpStream::connect(self.loopback).unwrap();
        s.set_read_timeout(Some(POLL_BOUND)).unwrap();
        s.write_all(&raw(method, path, Some(&self.token), body))
            .unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        let (status, body) = parse(&buf);
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    fn remote(&self) -> Value {
        let (status, v) = self.desk("GET", "/remote", None);
        assert_eq!(status, 200, "{v}");
        v
    }

    fn phone(&self) -> Phone {
        let v = self.remote();
        Phone {
            addr: SocketAddr::from(([127, 0, 0, 1], v["port"].as_u64().unwrap() as u16)),
            fingerprint: v["fingerprint"].as_str().unwrap().to_string(),
        }
    }

    /// Pairs a phone named `name` end to end, `approve` the desktop's
    /// checkbox; its token and device id.
    fn pair(&self, phone: &Phone, name: &str, approve: bool) -> (String, String) {
        let (status, started) = self.desk("POST", "/remote/pair/start", None);
        assert_eq!(status, 200, "{started}");
        let code = started["code"].as_str().unwrap();
        let (status, posted) = phone.call(
            "POST",
            "/pair",
            None,
            Some(&json!({"code": code, "name": name})),
        );
        assert_eq!(status, 200, "{posted}");
        let pending = posted["pending"].as_str().unwrap().to_string();
        let waiter = {
            let (phone, pending) = (phone.clone(), pending.clone());
            std::thread::spawn(move || phone.call("GET", &format!("/pair/{pending}"), None, None))
        };
        std::thread::sleep(Duration::from_millis(200));
        let (status, confirmed) = self.desk(
            "POST",
            &format!("/remote/pair/{pending}/confirm"),
            Some(&json!({"allow": true, "approve": approve})),
        );
        assert_eq!(status, 200, "{confirmed}");
        let (status, answer) = waiter.join().unwrap();
        assert_eq!(status, 200, "{answer}");
        (
            answer["token"].as_str().unwrap().to_string(),
            answer["device"].as_str().unwrap().to_string(),
        )
    }

    fn new_session(&self, cwd: &Path) -> String {
        let (status, v) = self.desk(
            "POST",
            "/sessions",
            Some(&json!({"capability": "default", "cwd": cwd.to_str().unwrap()})),
        );
        assert_eq!(status, 200, "{v}");
        v["id"].as_str().unwrap().to_string()
    }
}

/// Accepts the server's certificate only when its sha256 is the one the QR
/// carried.
#[derive(Debug)]
struct Pin {
    fingerprint: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if hex(&Sha256::digest(end_entity.as_ref())) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the certificate is not the pinned one".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// The test phone: TLS to the remote listener, pinned.
#[derive(Clone)]
struct Phone {
    addr: SocketAddr,
    fingerprint: String,
}

impl Phone {
    fn connect(&self) -> Result<Tls, String> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pin {
                fingerprint: self.fingerprint.clone(),
                provider,
            }))
            .with_no_client_auth();
        let conn = rustls::ClientConnection::new(
            Arc::new(config),
            ServerName::try_from("localhost").unwrap(),
        )
        .map_err(|e| e.to_string())?;
        let tcp = TcpStream::connect(self.addr).map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(POLL_BOUND)).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        // Finish the handshake before anything is sent, so a refused
        // certificate is an error here.
        while tls.conn.is_handshaking() {
            tls.conn
                .complete_io(&mut tls.sock)
                .map_err(|e| e.to_string())?;
        }
        Ok(tls)
    }

    fn send(&self, bytes: &[u8]) -> (u16, String) {
        let mut tls = self.connect().expect("the pinned handshake succeeds");
        tls.write_all(bytes).unwrap();
        tls.flush().unwrap();
        let mut buf = Vec::new();
        // A close without close_notify reads as an error after the bytes.
        let _ = tls.read_to_end(&mut buf);
        parse(&buf)
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let (status, body) = self.send(&raw(method, path, token, body));
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }
}

fn tool_call_sse(id: &str, name: &str, input: &Value) -> String {
    let chunk1 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":""}}]}}]});
    let chunk2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":input.to_string()}}]}}]});
    let chunk3 = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let chunk4 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!(
        "data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: {chunk4}\n\ndata: [DONE]\n\n"
    )
}

#[test]
fn a_phone_pairs_over_tls_pinned_to_the_fingerprint_and_reads_with_its_token() {
    let server = start("http://127.0.0.1:1", &[]);
    let v = server.remote();
    assert_eq!(v["enabled"], true, "{v}");
    assert_eq!(v["bind"], "127.0.0.1");
    assert_ne!(
        v["port"].as_u64().unwrap(),
        u64::from(server.loopback.port())
    );

    // The fingerprint is the certificate's own, kept under the home.
    let pem = std::fs::read(server.home.path().join("remote/cert.pem")).unwrap();
    let der = {
        use rustls::pki_types::pem::PemObject;
        CertificateDer::from_pem_slice(&pem).unwrap()
    };
    let phone = server.phone();
    assert_eq!(hex(&Sha256::digest(der.as_ref())), phone.fingerprint);

    // A client pinned to another fingerprint never completes the handshake.
    let stranger = Phone {
        fingerprint: "00".repeat(32),
        ..phone.clone()
    };
    assert!(stranger.connect().is_err());

    let (status, started) = server.desk("POST", "/remote/pair/start", None);
    assert_eq!(status, 200, "{started}");
    let code = started["code"].as_str().unwrap();
    assert_eq!(code.len(), 32, "128 bits of code");
    assert_eq!(
        started["url"],
        format!(
            "https://127.0.0.1:{}/pair#fp={}&code={code}",
            phone.addr.port(),
            phone.fingerprint
        )
    );

    let (status, posted) = phone.call(
        "POST",
        "/pair",
        None,
        Some(&json!({"code": code, "name": "Pixel 8"})),
    );
    assert_eq!(status, 200, "{posted}");
    let pending = posted["pending"].as_str().unwrap().to_string();
    let listed = server.remote();
    assert_eq!(listed["pending"][0]["name"], "Pixel 8", "{listed}");
    assert_eq!(listed["pending"][0]["id"], pending.as_str());

    let waiter = {
        let (phone, pending) = (phone.clone(), pending.clone());
        std::thread::spawn(move || phone.call("GET", &format!("/pair/{pending}"), None, None))
    };
    std::thread::sleep(Duration::from_millis(300));
    let (status, confirmed) = server.desk(
        "POST",
        &format!("/remote/pair/{pending}/confirm"),
        Some(&json!({"allow": true, "approve": false})),
    );
    assert_eq!(status, 200, "{confirmed}");
    assert_eq!(confirmed["device"]["scope"], json!(["read", "steer"]));
    assert!(
        confirmed["device"].get("token").is_none() && confirmed["device"].get("sha256").is_none()
    );
    let (status, answer) = waiter.join().unwrap();
    assert_eq!(status, 200, "{answer}");
    let token = answer["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);
    assert_eq!(answer["scope"], json!(["read", "steer"]));

    // Handed over once.
    let (status, _) = phone.call("GET", &format!("/pair/{pending}"), None, None);
    assert_eq!(status, 404);

    // Only the token's hash is kept.
    let devices = std::fs::read_to_string(server.home.path().join("remote/devices.json")).unwrap();
    assert!(!devices.contains(&token));
    assert!(devices.contains(&hex(&Sha256::digest(token.as_bytes()))));
    assert!(devices.contains("Pixel 8"));

    // Scoped reads work through the front; no token is a 401.
    let (status, rows) = phone.call("GET", "/sessions", Some(&token), None);
    assert_eq!(status, 200, "{rows}");
    assert!(rows.is_array());
    let (status, _) = phone.call("GET", "/sessions", None, None);
    assert_eq!(status, 401);
    let (status, _) = phone.call("GET", "/sessions", Some(&server.token), None);
    assert_eq!(status, 401, "the loopback token is no phone token");

    // The page itself is the desktop's, served with no token.
    let (status, page) = phone.send(b"GET /pair HTTP/1.1\r\nHost: x\r\n\r\n");
    assert_eq!(status, 200);
    assert!(page.contains("id=\"app\""), "{page}");
    let (status, _) = phone.send(b"GET /js/app.js HTTP/1.1\r\nHost: x\r\n\r\n");
    assert_eq!(status, 200);
    // A browser that takes gzip gets it gzipped, as the binary keeps it.
    let (status, page) =
        phone.send(b"GET /pair HTTP/1.1\r\nHost: x\r\nAccept-Encoding: gzip, br\r\n\r\n");
    assert_eq!(status, 200);
    assert!(page.starts_with('\u{1f}'), "{page}");
    assert!(!page.contains("id=\"app\""));

    // A browser call from any other origin is refused.
    let (status, _) = phone.send(
        format!("GET /sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {token}\r\n\r\n").as_bytes(),
    );
    assert_eq!(status, 403);
}

#[test]
fn a_wrong_an_expired_and_a_reused_code_are_each_refused() {
    let server = start("http://127.0.0.1:1", &[("OMNIX_REMOTE_CODE_SECS", "1")]);
    let phone = server.phone();
    let body = |code: &str| json!({"code": code, "name": "Pixel"});

    let (_, started) = server.desk("POST", "/remote/pair/start", None);
    let code = started["code"].as_str().unwrap().to_string();
    let (status, wrong) = phone.call("POST", "/pair", None, Some(&body(&"0".repeat(32))));
    assert_eq!(status, 401, "{wrong}");
    assert!(wrong["error"].as_str().unwrap().contains("wrong"));

    let (status, _) = phone.call("POST", "/pair", None, Some(&body(&code)));
    assert_eq!(status, 200, "a wrong code never spends the right one");
    let (status, reused) = phone.call("POST", "/pair", None, Some(&body(&code)));
    assert_eq!(status, 401, "{reused}");

    let (_, started) = server.desk("POST", "/remote/pair/start", None);
    let late = started["code"].as_str().unwrap().to_string();
    std::thread::sleep(Duration::from_millis(1300));
    let (status, expired) = phone.call("POST", "/pair", None, Some(&body(&late)));
    assert_eq!(status, 401, "{expired}");
    assert!(
        expired["error"].as_str().unwrap().contains("expired"),
        "{expired}"
    );
}

#[test]
fn each_scope_reaches_only_its_own_routes() {
    let mock = MockServer::start();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    let server = start(&mock.base_url(), &[]);
    let phone = server.phone();
    let (token, device) = server.pair(&phone, "Pixel", false);
    let cwd = tempfile::tempdir().unwrap();
    let id = server.new_session(cwd.path());

    // Read only: the log yes, a turn no.
    let (status, scoped) = server.desk(
        "POST",
        &format!("/remote/devices/{device}/scope"),
        Some(&json!({"scope": ["read"]})),
    );
    assert_eq!(status, 200, "{scoped}");
    assert_eq!(scoped["device"]["scope"], json!(["read"]));
    let (status, _) = phone.call("GET", &format!("/sessions/{id}"), Some(&token), None);
    assert_eq!(status, 200);
    let (status, refused) = phone.call(
        "POST",
        &format!("/sessions/{id}/turns"),
        Some(&token),
        Some(&json!({"text": "add a file"})),
    );
    assert_eq!(status, 403, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("steer"));

    // Steer: the turn starts and parks, but its decision is refused.
    server.desk(
        "POST",
        &format!("/remote/devices/{device}/scope"),
        Some(&json!({"scope": ["read", "steer"]})),
    );
    let (status, started) = phone.call(
        "POST",
        &format!("/sessions/{id}/turns"),
        Some(&token),
        Some(&json!({"text": "add a file"})),
    );
    assert_eq!(status, 202, "{started}");
    let tool_call_id = wait_for_park(&server, &id);
    let decision =
        json!({"turn": "", "tool_call_id": tool_call_id, "allow": false, "remember": false});
    let path = format!("/sessions/{id}/decisions");
    let (status, refused) = phone.call("POST", &path, Some(&token), Some(&decision));
    assert_eq!(status, 403, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("approve"));

    // Approve: the same decision goes through.
    server.desk(
        "POST",
        &format!("/remote/devices/{device}/scope"),
        Some(&json!({"scope": ["read", "steer", "approve"]})),
    );
    let (status, answered) = phone.call("POST", &path, Some(&token), Some(&decision));
    assert_eq!(status, 204, "{answered}");
    // The decision item lands as the parked turn resumes, a moment later.
    wait_items(&server, &id, |items| {
        items
            .iter()
            .any(|i| i["item"] == "decision" && i["data"]["allow"] == false)
    });
}

fn wait_for_park(server: &Server, id: &str) -> String {
    let start = Instant::now();
    loop {
        let (_, items) = server.desk("GET", &format!("/sessions/{id}"), None);
        if let Some(item) = items
            .as_array()
            .and_then(|a| a.iter().rev().find(|i| i["item"] == "approval.needed"))
            && server
                .desk(
                    "GET",
                    &format!("/sessions/{id}/wait?until=parked&timeout=1"),
                    None,
                )
                .0
                == 200
        {
            return item["data"]["tool_call_id"].as_str().unwrap().to_string();
        }
        assert!(start.elapsed() < POLL_BOUND, "the session never parked");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn every_desktop_route_is_refused_to_a_phone_holding_every_scope() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, _) = server.pair(&phone, "Pixel", true);
    let cwd = tempfile::tempdir().unwrap();
    let id = server.new_session(cwd.path());
    let routes = [
        ("POST", "/shutdown".to_string()),
        ("POST", format!("/sessions/{id}/sandbox")),
        ("POST", format!("/sessions/{id}/tool")),
        ("POST", format!("/sessions/{id}/permission")),
        ("POST", format!("/sessions/{id}/terminals")),
        ("POST", "/login/claude_code".to_string()),
        ("GET", "/login/x".to_string()),
        ("POST", "/login/claude_code/token".to_string()),
        ("POST", "/logout/claude_code".to_string()),
        ("POST", "/setup/key".to_string()),
        ("POST", "/setup/dictation".to_string()),
        ("POST", "/doctor/probe".to_string()),
        ("POST", "/dictation/test".to_string()),
        ("GET", "/remote".to_string()),
        ("POST", "/remote".to_string()),
        ("POST", "/remote/pair/start".to_string()),
        ("DELETE", "/remote/devices".to_string()),
        ("POST", "/plugins/bots/enable".to_string()),
        ("POST", "/plugins/bots/disable".to_string()),
        ("POST", "/plugins/bots/settings".to_string()),
    ];
    for (method, path) in &routes {
        let (status, body) = phone.call(method, path, Some(&token), Some(&json!({})));
        assert_eq!(status, 403, "{method} {path}: {body}");
    }
    // Still served: the server did not stop, and the phone still reads.
    let (status, _) = phone.call("GET", "/sessions", Some(&token), None);
    assert_eq!(status, 200);
    assert_eq!(server.remote()["devices"].as_array().unwrap().len(), 1);
}

#[test]
fn ten_failures_lock_the_address_out() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, _) = server.pair(&phone, "Pixel", false);
    // A request with no token at all (a browser's own favicon fetch) is a
    // 401 that counts for nothing.
    for _ in 0..12 {
        assert_eq!(phone.call("GET", "/favicon.ico", None, None).0, 401);
    }
    assert_eq!(phone.call("GET", "/sessions", Some(&token), None).0, 200);
    for _ in 0..10 {
        let (status, _) = phone.call(
            "POST",
            "/pair",
            None,
            Some(&json!({"code": "0".repeat(32), "name": "Mallory"})),
        );
        assert_eq!(status, 401);
    }
    let (status, locked) = phone.call("GET", "/sessions", Some(&token), None);
    assert_eq!(status, 429, "{locked}");
    assert!(
        locked["error"].as_str().unwrap().contains("10 minutes"),
        "{locked}"
    );
}

#[test]
fn a_revoked_phones_open_stream_closes_within_a_second() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, device) = server.pair(&phone, "Pixel", false);
    let mut stream = phone.connect().unwrap();
    stream
        .write_all(&raw("GET", "/events", Some(&token), None))
        .unwrap();
    stream.flush().unwrap();
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).contains("200"),
        "the stream opened"
    );
    // Drain the first frames, then revoke.
    stream
        .sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (status, revoked) = server.desk("DELETE", &format!("/remote/devices/{device}"), None);
    assert_eq!(status, 200, "{revoked}");
    assert_eq!(revoked["revoked"], json!([device]));
    let since = Instant::now();
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => assert!(
                since.elapsed() < Duration::from_secs(5),
                "the stream stayed open"
            ),
        }
    }
    assert!(
        since.elapsed() < Duration::from_secs(1),
        "closed after {:?}",
        since.elapsed()
    );
    let (status, _) = phone.call("GET", "/sessions", Some(&token), None);
    assert_eq!(status, 401, "a revoked token is refused");
}

#[test]
fn a_phone_unused_for_thirty_days_is_refused_and_dropped() {
    let mut server = start("http://127.0.0.1:1", &[]);
    let (token, _) = server.pair(&server.phone(), "Pixel", false);
    // Stop the server, age the phone's `last_seen` by 31 days, start again
    // on the same home.
    let _ = server.child.kill();
    let _ = server.child.wait();
    let _ = std::fs::remove_file(server.home.path().join("serve.json"));
    let path = server.home.path().join("remote/devices.json");
    let mut file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let old = file["devices"][0]["last_seen"].as_u64().unwrap() - 31 * 24 * 3600;
    file["devices"][0]["last_seen"] = json!(old);
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    server.child = spawn(
        server.home.path(),
        &["serve", "--port", "0", "--remote", "--bind", "127.0.0.1"],
        &[],
    );
    let (port, loopback_token) = wait_for_boot(server.home.path());
    server.loopback = SocketAddr::from(([127, 0, 0, 1], port));
    server.token = loopback_token;
    let (status, refused) = server.phone().call("GET", "/sessions", Some(&token), None);
    assert_eq!(status, 401, "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains("30 days"),
        "{refused}"
    );
    assert!(server.remote()["devices"].as_array().unwrap().is_empty());
}

#[test]
fn plain_http_off_a_tunnel_is_refused_at_start() {
    isolate_user_home();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1", "");
    let mut child = spawn(
        home.path(),
        &[
            "serve",
            "--port",
            "0",
            "--remote",
            "--bind",
            "0.0.0.0",
            "--remote-plain",
        ],
        &[],
    );
    let deadline = Instant::now() + POLL_BOUND;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("omnix serve kept running with plain HTTP on 0.0.0.0");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(1));
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        stderr.contains("plain HTTP on 0.0.0.0 is refused"),
        "{stderr}"
    );
    assert!(!home.path().join("serve.json").exists());
}

#[test]
fn plain_http_on_a_tunnels_address_is_accepted() {
    // 127.0.0.1 is the end of an `ssh -L` tunnel; Tailscale's and a named
    // WireGuard address are pinned by `remote.rs`'s own unit test, since a
    // test machine has no such interface to bind.
    isolate_user_home();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1", "");
    let child = spawn(
        home.path(),
        &[
            "serve",
            "--port",
            "0",
            "--remote",
            "--bind",
            "127.0.0.1",
            "--remote-plain",
        ],
        &[],
    );
    let (port, token) = wait_for_boot(home.path());
    let server = Server {
        child,
        home,
        loopback: SocketAddr::from(([127, 0, 0, 1], port)),
        token,
    };
    let v = server.remote();
    assert_eq!(v["plain"], true, "{v}");
    assert!(v["fingerprint"].is_null());
    let (_, started) = server.desk("POST", "/remote/pair/start", None);
    assert!(
        started["url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:"),
        "{started}"
    );
    let addr = SocketAddr::from(([127, 0, 0, 1], v["port"].as_u64().unwrap() as u16));
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(POLL_BOUND)).unwrap();
    s.write_all(&raw(
        "POST",
        "/pair",
        None,
        Some(&json!({"code": started["code"], "name": "Laptop"})),
    ))
    .unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    assert_eq!(parse(&buf).0, 200, "{}", String::from_utf8_lossy(&buf));
}

#[test]
fn the_cli_lists_and_revokes_phones_through_the_running_server() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, device) = server.pair(&phone, "Pixel 8", false);
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_omnix"))
            .args(args)
            .env("OMNIX_HOME", server.home.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let status = run(&["remote", "status"]);
    assert!(
        status.contains("remote control: on, https://127.0.0.1:"),
        "{status}"
    );
    assert!(
        status.contains(&format!("{device}  Pixel 8  read, steer")),
        "{status}"
    );
    assert!(status.contains("certificate sha256: "), "{status}");
    assert_eq!(
        run(&["remote", "revoke", &device]).trim(),
        format!("revoked {device}")
    );
    let (status, _) = phone.call("GET", "/sessions", Some(&token), None);
    assert_eq!(status, 401);
    assert_eq!(run(&["remote", "revoke-all"]).trim(), "no phone was paired");
}

#[test]
fn the_desktop_switch_starts_and_stops_the_listener_and_is_kept() {
    isolate_user_home();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1", "bind = \"127.0.0.1\"");
    let child = spawn(home.path(), &["serve", "--port", "0"], &[]);
    let (port, token) = wait_for_boot(home.path());
    let server = Server {
        child,
        home,
        loopback: SocketAddr::from(([127, 0, 0, 1], port)),
        token,
    };
    assert_eq!(server.remote()["enabled"], false);
    let (status, _) = server.desk("POST", "/remote/pair/start", None);
    assert_eq!(status, 409, "no pairing while off");
    let (status, on) = server.desk("POST", "/remote", Some(&json!({"enabled": true})));
    assert_eq!(status, 200, "{on}");
    assert_eq!(on["enabled"], true);
    let phone = server.phone();
    server.pair(&phone, "Pixel", false);
    let state = std::fs::read_to_string(server.home.path().join("remote/state.json")).unwrap();
    assert!(state.contains("true"));
    let (status, off) = server.desk("POST", "/remote", Some(&json!({"enabled": false})));
    assert_eq!(status, 200, "{off}");
    assert_eq!(off["enabled"], false);
    // The switch's answer comes before the accept loop has
    // seen the stop, so a connection made in that moment is still taken
    // and the next one refused: a check that does a handshake and then a call
    // that expects one fails `Connection refused` under load. The
    // listener must stop taking connections within a bounded wait.
    let start = Instant::now();
    while phone.connect().is_ok() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the listener still takes connections after the switch went off"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The desktop's call on the loopback listener carrying a phone header, as
/// a forged request from a local token holder would.
fn desk_as(server: &Server, phone: &str, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let body = body.to_string();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nX-Omnix-Phone: {phone}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        server.token,
        body.len()
    );
    let mut s = TcpStream::connect(server.loopback).unwrap();
    s.set_read_timeout(Some(POLL_BOUND)).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let (status, body) = parse(&buf);
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

fn user_items(server: &Server, id: &str) -> usize {
    let (_, items) = server.desk("GET", &format!("/sessions/{id}"), None);
    items
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["item"] == "user")
        .count()
}

#[test]
fn a_steer_phone_runs_turns_only_in_ask_or_plan_and_an_approve_phone_never_in_bypass() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (steer, _) = server.pair(&phone, "Pixel", false);
    let (approve, _) = server.pair(&phone, "Tablet", true);
    let cwd = tempfile::tempdir().unwrap();
    let id = server.new_session(cwd.path());
    let turn = |token: &str, mode: &str| {
        phone.call(
            "POST",
            &format!("/sessions/{id}/turns"),
            Some(token),
            Some(&json!({"text": "run it", "mode": mode})),
        )
    };
    for mode in ["bypassPermissions", "dontAsk", "acceptEdits", "auto"] {
        let (status, refused) = turn(&steer, mode);
        assert_eq!(status, 403, "{mode}: {refused}");
        assert!(
            refused["error"].as_str().unwrap().contains(mode) || mode == "bypassPermissions",
            "{refused}"
        );
    }
    let (status, refused) = turn(&approve, "bypassPermissions");
    assert_eq!(status, 403, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("Bypass permissions")
    );
    assert_eq!(user_items(&server, &id), 0, "no refused turn started");
    // Plan is a steer phone's to ask for.
    let (status, started) = turn(&steer, "plan");
    assert_eq!(status, 202, "{started}");
}

#[test]
fn a_phone_opens_sessions_only_where_one_already_is_and_names_no_tools() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, _) = server.pair(&phone, "Pixel", false);
    let cwd = tempfile::tempdir().unwrap();
    let existing = server.new_session(cwd.path());
    let (_, rows) = server.desk("GET", "/sessions", None);
    let known = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == existing.as_str())
        .unwrap()["cwd"]
        .as_str()
        .unwrap()
        .to_string();
    let foreign = tempfile::tempdir().unwrap();
    let create = |body: Value| phone.call("POST", "/sessions", Some(&token), Some(&body));
    let (status, refused) =
        create(json!({"capability": "default", "cwd": foreign.path().to_str().unwrap()}));
    assert_eq!(status, 403, "{refused}");
    let (status, refused) =
        create(json!({"capability": "default", "cwd": known, "tools": ["run_command"]}));
    assert_eq!(status, 403, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("tools"));
    let (status, made) = create(json!({"capability": "default", "cwd": known}));
    assert_eq!(status, 200, "{made}");
}

#[test]
fn a_phone_header_on_the_loopback_listener_only_narrows() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (_, steer_id) = server.pair(&phone, "Pixel", false);
    let cwd = tempfile::tempdir().unwrap();
    let id = server.new_session(cwd.path());
    // Serve's own check, with no front in the way: the loopback token plus
    // a phone's header is that phone, never more.
    let (status, _) = desk_as(&server, &steer_id, "POST", "/shutdown", &json!({}));
    assert_eq!(status, 403);
    let (status, _) = desk_as(
        &server,
        &steer_id,
        "POST",
        &format!("/sessions/{id}/decisions"),
        &json!({"turn": "", "tool_call_id": "x", "allow": true, "remember": false}),
    );
    assert_eq!(status, 403, "a steer phone's header cannot decide");
    let (status, _) = desk_as(
        &server,
        &steer_id,
        "POST",
        &format!("/sessions/{id}/turns"),
        &json!({"text": "go", "mode": "bypassPermissions"}),
    );
    assert_eq!(status, 403);
    let (status, _) = desk_as(&server, "no-such-phone", "GET", "/sessions", &json!({}));
    assert_eq!(status, 403, "an unknown phone has no scope at all");
    assert_eq!(user_items(&server, &id), 0);
    // The server still runs.
    assert_eq!(server.remote()["enabled"], true);
}

#[test]
fn ten_wrong_tokens_lock_the_address_out() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, _) = server.pair(&phone, "Pixel", false);
    for _ in 0..10 {
        assert_eq!(
            phone
                .call("GET", "/sessions", Some(&"0".repeat(64)), None)
                .0,
            401
        );
    }
    let (status, locked) = phone.call("GET", "/sessions", Some(&token), None);
    assert_eq!(status, 429, "{locked}");
}

#[test]
fn phones_hold_at_most_32_streams_and_the_desktop_still_gets_its_own() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, _) = server.pair(&phone, "Pixel", false);
    let mut open = Vec::new();
    for _ in 0..32 {
        let mut s = phone.connect().unwrap();
        s.write_all(&raw("GET", "/events", Some(&token), None))
            .unwrap();
        s.flush().unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains(" 200 "));
        open.push(s);
    }
    // Read only the head, so a regression that serves the 33rd stream
    // fails here rather than hanging on it.
    let mut extra = phone.connect().unwrap();
    extra
        .write_all(&raw("GET", "/events", Some(&token), None))
        .unwrap();
    extra.flush().unwrap();
    let mut head = [0u8; 512];
    let n = extra.read(&mut head).unwrap();
    let head = String::from_utf8_lossy(&head[..n]);
    assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    // The desktop's firehose still opens beside them.
    let mut s = TcpStream::connect(server.loopback).unwrap();
    s.set_read_timeout(Some(POLL_BOUND)).unwrap();
    s.write_all(&raw("GET", "/events", Some(&server.token), None))
        .unwrap();
    let mut buf = [0u8; 512];
    let n = s.read(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
    drop(open);
}

fn text_sse(text: &str) -> String {
    let chunk1 = json!({"choices":[{"delta":{"content":text}}]});
    let chunk2 = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let chunk3 = json!({"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}});
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {chunk3}\n\ndata: [DONE]\n\n")
}

/// Polls a session's items until `found` holds of them.
fn wait_items(server: &Server, id: &str, found: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let (_, items) = server.desk("GET", &format!("/sessions/{id}"), None);
        let items = items.as_array().cloned().unwrap_or_default();
        if found(&items) {
            return items;
        }
        assert!(start.elapsed() < POLL_BOUND, "never reached: {items:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn has(items: &[Value], kind: &str) -> bool {
    items.iter().any(|i| i["item"] == kind)
}

#[test]
fn a_steer_phones_turn_with_no_mode_parks_even_when_the_settings_default_accepts_edits() {
    let mock = MockServer::start();
    let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n";
    let body_of = |req: &httpmock::HttpMockRequest| {
        String::from_utf8_lossy(&req.body().to_vec()).into_owned()
    };
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req| !body_of(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(tool_call_sse("t1", "apply_patch", &json!({"patch": patch})));
    });
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions")
            .is_true(move |req| body_of(req).contains("\"role\":\"tool\""));
        then.status(200)
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    let server = start(&mock.base_url(), &[]);
    let phone = server.phone();
    let (steer, _) = server.pair(&phone, "Pixel", false);
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        r#"{"permissions": {"defaultMode": "acceptEdits"}}"#,
    )
    .unwrap();
    // The desktop's mode-less turn runs under the settings' default: the
    // patch applies with no card.
    let desk = server.new_session(cwd.path());
    let (status, _) = server.desk(
        "POST",
        &format!("/sessions/{desk}/turns"),
        Some(&json!({"text": "add a file"})),
    );
    assert_eq!(status, 202);
    let items = wait_items(&server, &desk, |i| has(i, "turn.done"));
    assert!(!has(&items, "approval.needed"), "{items:?}");
    std::fs::remove_file(cwd.path().join("new.txt")).unwrap();
    // A steer phone's mode-less turn runs under Ask: the same patch parks.
    let id = server.new_session(cwd.path());
    let (status, started) = phone.call(
        "POST",
        &format!("/sessions/{id}/turns"),
        Some(&steer),
        Some(&json!({"text": "add a file"})),
    );
    assert_eq!(status, 202, "{started}");
    wait_items(&server, &id, |i| has(i, "approval.needed"));
    assert!(!cwd.path().join("new.txt").exists());
}

#[test]
fn a_steer_phone_cannot_steer_a_turn_running_above_ask_or_plan() {
    let mock = MockServer::start();
    mock.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/v1/chat/completions");
        then.status(200)
            .delay(Duration::from_secs(4))
            .header("content-type", "text/event-stream")
            .body(text_sse("done"));
    });
    let server = start(&mock.base_url(), &[]);
    let phone = server.phone();
    let (steer, _) = server.pair(&phone, "Pixel", false);
    let (approve, _) = server.pair(&phone, "Tablet", true);
    let cwd = tempfile::tempdir().unwrap();
    let id = server.new_session(cwd.path());
    let (status, _) = server.desk(
        "POST",
        &format!("/sessions/{id}/turns"),
        Some(&json!({"text": "go", "mode": "acceptEdits"})),
    );
    assert_eq!(status, 202);
    let path = format!("/sessions/{id}/steer");
    let (status, refused) =
        phone.call("POST", &path, Some(&steer), Some(&json!({"text": "rm it"})));
    assert_eq!(status, 403, "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains("acceptEdits"),
        "{refused}"
    );
    let (status, taken) = phone.call(
        "POST",
        &path,
        Some(&approve),
        Some(&json!({"text": "and this"})),
    );
    assert_eq!(status, 202, "{taken}");
    wait_items(&server, &id, |i| has(i, "turn.done"));
}

#[test]
fn a_dropped_phone_stream_frees_its_slot_within_a_second() {
    let server = start("http://127.0.0.1:1", &[]);
    let phone = server.phone();
    let (token, _) = server.pair(&phone, "Pixel", false);
    let open_one = || {
        let mut s = phone.connect().unwrap();
        s.write_all(&raw("GET", "/events", Some(&token), None))
            .unwrap();
        s.flush().unwrap();
        let mut head = [0u8; 512];
        let n = s.read(&mut head).unwrap();
        (String::from_utf8_lossy(&head[..n]).to_string(), s)
    };
    let mut held: Vec<_> = (0..32).map(|_| open_one().1).collect();
    assert!(open_one().0.starts_with("HTTP/1.1 503"));
    // Close one idle stream, both ways: its slot comes back well before
    // the 15 s keepalive.
    let mut dropped = held.pop().unwrap();
    dropped.conn.send_close_notify();
    let _ = dropped.conn.complete_io(&mut dropped.sock);
    let _ = dropped.sock.shutdown(std::net::Shutdown::Both);
    drop(dropped);
    let since = Instant::now();
    loop {
        let (head, s) = open_one();
        if head.starts_with("HTTP/1.1 200") {
            held.push(s);
            break;
        }
        assert!(
            since.elapsed() < Duration::from_secs(1),
            "the slot stayed taken: {head}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(held);
}

/// Starts a server whose remote listener binds `bind`, plain or not.
fn start_bound(bind: &str, plain: bool) -> Server {
    isolate_user_home();
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "http://127.0.0.1:1", "");
    let mut args = vec!["serve", "--port", "0", "--remote", "--bind", bind];
    if plain {
        args.push("--remote-plain");
    }
    let child = spawn(home.path(), &args, &[]);
    let (port, token) = wait_for_boot(home.path());
    Server {
        child,
        home,
        loopback: SocketAddr::from(([127, 0, 0, 1], port)),
        token,
    }
}

#[test]
fn a_client_that_half_closes_after_its_request_still_gets_the_answer() {
    let server = start_bound("127.0.0.1", true);
    let v = server.remote();
    let addr = SocketAddr::from(([127, 0, 0, 1], v["port"].as_u64().unwrap() as u16));
    let (_, started) = server.desk("POST", "/remote/pair/start", None);
    let send = |raw: &[u8]| {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(POLL_BOUND)).unwrap();
        s.write_all(raw).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        parse(&buf)
    };
    let (status, body) = send(&raw(
        "POST",
        "/pair",
        None,
        Some(&json!({"code": started["code"], "name": "Laptop"})),
    ));
    assert_eq!(status, 200, "{body}");
    let pending = serde_json::from_str::<Value>(&body).unwrap()["pending"]
        .as_str()
        .unwrap()
        .to_string();
    let waiter = std::thread::spawn(move || {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(POLL_BOUND)).unwrap();
        s.write_all(format!("GET /pair/{pending} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        parse(&buf)
    });
    std::thread::sleep(Duration::from_millis(300));
    let pid = server.remote()["pending"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    server.desk(
        "POST",
        &format!("/remote/pair/{pid}/confirm"),
        Some(&json!({"allow": true, "approve": false})),
    );
    let (status, answer) = waiter.join().unwrap();
    assert_eq!(status, 200, "{answer}");
    let token = serde_json::from_str::<Value>(&answer).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    // A forwarded request answered after the client half closed.
    let (status, rows) = send(&raw("GET", "/sessions", Some(&token), None));
    assert_eq!(status, 200, "{rows}");
    assert!(serde_json::from_str::<Value>(&rows).unwrap().is_array());
}

/// On a dual stack bind an IPv4 phone arrives as `::ffff:a.b.c.d`; the
/// pairing card names its IPv4 address. Linux binds `::` dual stack by
/// default; Windows does not, so the test runs there only.
#[cfg(target_os = "linux")]
#[test]
fn an_ipv4_phone_on_a_dual_stack_bind_is_named_by_its_ipv4_address() {
    let server = start_bound("::", false);
    let v = server.remote();
    let phone = Phone {
        addr: SocketAddr::from(([127, 0, 0, 1], v["port"].as_u64().unwrap() as u16)),
        fingerprint: v["fingerprint"].as_str().unwrap().to_string(),
    };
    let (_, started) = server.desk("POST", "/remote/pair/start", None);
    let (status, _) = phone.call(
        "POST",
        "/pair",
        None,
        Some(&json!({"code": started["code"], "name": "Pixel"})),
    );
    assert_eq!(status, 200);
    assert_eq!(server.remote()["pending"][0]["ip"], "127.0.0.1");
}
