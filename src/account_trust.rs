//! Same-account trust.
//!
//! The controlled device accepts a connection when a server-signed token says
//! the controller is logged into the same account. The token is checked locally
//! against the public key pinned at login, then checked again with the API,
//! which remembers the token id so it can be used once. A failed or unreachable
//! check leaves the existing password and click flow unchanged.

use std::{
    collections::HashMap,
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use hbb_common::{
    base64::{
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
        Engine,
    },
    config::Config,
    log,
    sodiumoxide::crypto::sign,
    tls::TlsType,
    tokio,
};
use serde::Deserialize;

pub use base::config::keys::{
    OPTION_ACCOUNT_ACCESS_TOKEN as OPTION_TOKEN, OPTION_ACCOUNT_TRUST_PUBKEY as OPTION_PUBKEY,
    OPTION_ENABLE_ACCOUNT_TRUST as OPTION_ENABLE,
};

const CLOCK_SKEW_SECS: i64 = 30;
const TRUST_TTL_SECS: i64 = 60;

// Every call to the API server is bounded by this, so a slow or unreachable
// server costs at most this much before the password flow takes over.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
// A token asked for at the start of a connection is used if the login comes
// within this. It is issued for TRUST_TTL_SECS, so at least that much less
// this is left when the controlled side checks it.
const PREFETCH_FRESH: Duration = Duration::from_secs(30);
// The pooled connection to the API server stays open for 90 seconds idle, so
// one warm-up per this long keeps it open while connections keep coming.
const WARM_UP_INTERVAL: Duration = Duration::from_secs(20);

lazy_static::lazy_static! {
    // Trust tokens asked for when a connection to that peer started.
    static ref PREFETCHED: Mutex<HashMap<String, Prefetched>> = Default::default();
    // One client for all trust calls, so they share a kept-alive connection.
    // Each API call used to build a client of its own, and paid a TCP and a TLS
    // handshake, two to three round trips, before the request itself.
    static ref CLIENT: Mutex<Option<(ClientKey, reqwest::Client)>> = Default::default();
    // The validating TLS backend that last reached the API server.
    static ref TLS_BACKEND: Mutex<Option<u8>> = Default::default();
    static ref LAST_WARM_UP: Mutex<Option<Instant>> = Default::default();
}

struct Prefetched {
    started: Instant,
    handle: tokio::task::JoinHandle<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct ClientKey {
    tls: u8,
    proxy: String,
}

const TLS_PLAIN: u8 = 0;
const TLS_RUSTLS: u8 = 1;
const TLS_NATIVE: u8 = 2;

fn tls_type(code: u8) -> TlsType {
    match code {
        TLS_PLAIN => TlsType::Plain,
        TLS_NATIVE => TlsType::NativeTls,
        _ => TlsType::Rustls,
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Claims {
    v: u8,
    from: String,
    to: String,
    exp: i64,
    jti: String,
}

pub struct ParsedToken {
    pub from: String,
}

pub fn verify_token(
    token: &str,
    pubkey_b64: &str,
    my_id: &str,
    peer_id: &str,
    now: i64,
) -> Option<ParsedToken> {
    let _ = hbb_common::sodiumoxide::init();
    let (payload_b64, sig_b64) = token.split_once('.')?;
    if payload_b64.is_empty() || sig_b64.is_empty() || sig_b64.contains('.') {
        return None;
    }
    let payload = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let signature = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
    if payload.len() > 1024 || signature.len() != sign::SIGNATUREBYTES {
        return None;
    }
    let pk_bytes = STANDARD.decode(pubkey_b64.trim()).ok()?;
    let public_key = sign::PublicKey::from_slice(&pk_bytes)?;
    let signature = sign::Signature::from_bytes(&signature).ok()?;
    if !sign::verify_detached(&signature, &payload, &public_key) {
        return None;
    }
    let claims: Claims = serde_json::from_slice(&payload).ok()?;
    if claims.v != 1 || claims.jti.is_empty() || claims.from.is_empty() || claims.to.is_empty() {
        return None;
    }
    if claims.to != my_id || claims.from != peer_id {
        return None;
    }
    if claims.exp < now.saturating_sub(CLOCK_SKEW_SECS) {
        return None;
    }
    if claims.exp > now.saturating_add(TRUST_TTL_SECS + CLOCK_SKEW_SECS) {
        return None;
    }
    Some(ParsedToken { from: claims.from })
}

pub fn decide(local_ok: bool, server_ok: bool, server_from: &str, local_from: &str) -> bool {
    local_ok && server_ok && !server_from.is_empty() && server_from == local_from
}

pub fn pubkey_from_user_info(value: &str) -> String {
    serde_json::from_str::<serde_json::Value>(value)
        .ok()
        .and_then(|parsed| {
            parsed
                .get("trust_pubkey")
                .and_then(|item| item.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// Starts asking for a trust token to `peer_id` while the connection to it is
/// being made. The request used to start only once the peer had answered, so
/// its whole round trip came on top of the connection time. `fetch_token`
/// takes the answer. Asking costs nothing on the peer's side: the token is only
/// sent on a connection encrypted to the peer, see `client::send_login`.
pub fn prefetch_token(peer_id: &str) {
    if peer_id.is_empty()
        || !trust_enabled()
        || option(OPTION_TOKEN).is_empty()
        || api_url("account-trust/token").is_none()
    {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let id = peer_id.to_owned();
    let handle = runtime.spawn(async move { request_token(&id).await });
    let mut prefetched = PREFETCHED.lock().unwrap();
    // A session that ended before its login never took its token. A stale one
    // is not used anyway, so it goes here rather than staying for good.
    prefetched.retain(|_, p| {
        let fresh = p.started.elapsed() < PREFETCH_FRESH;
        if !fresh {
            p.handle.abort();
        }
        fresh
    });
    let previous = prefetched.insert(
        peer_id.to_owned(),
        Prefetched {
            started: Instant::now(),
            handle,
        },
    );
    if let Some(previous) = previous {
        previous.handle.abort();
    }
}

/// Drops a token asked for in advance that will not be sent.
pub fn discard_prefetched(peer_id: &str) {
    if let Some(prefetched) = PREFETCHED.lock().unwrap().remove(peer_id) {
        prefetched.handle.abort();
    }
}

/// The trust token for a connection to `peer_id`, or empty. Uses the one asked
/// for when the connection started, once: a token is single use.
pub async fn fetch_token(peer_id: &str) -> String {
    if peer_id.is_empty() {
        return String::new();
    }
    let prefetched = PREFETCHED.lock().unwrap().remove(peer_id);
    if let Some(prefetched) = prefetched {
        if prefetched.started.elapsed() < PREFETCH_FRESH {
            match tokio::time::timeout(REQUEST_TIMEOUT, prefetched.handle).await {
                // An empty answer is the server's: no trust for this pair.
                // Asking again would only add another round trip.
                Ok(Ok(token)) => return token,
                Ok(Err(_)) => {} // cancelled with the runtime that started it
                Err(_) => return String::new(),
            }
        } else {
            prefetched.handle.abort();
        }
    }
    request_token(peer_id).await
}

/// An option as this process sees it. The server process owns the config. A
/// desktop UI process, which asks for tokens and pushes the setting, gets the
/// server's options over IPC: its own `Config` is the copy read at startup and
/// misses a sign-in, a new API server, or the switch turned off since then.
fn option(key: &str) -> String {
    #[cfg(not(any(target_os = "android", target_os = "ios", test)))]
    if !crate::is_server() {
        return crate::ui_interface::get_option(key);
    }
    Config::get_option(key)
}

pub fn signed_in() -> bool {
    !option(OPTION_TOKEN).is_empty()
}

fn trust_switch_allows(private_policy: bool, stored: &str) -> bool {
    private_policy || hbb_common::config::option2bool(OPTION_ENABLE, stored)
}

fn trust_enabled() -> bool {
    trust_switch_allows(
        crate::common::private_server_enabled(),
        &option(OPTION_ENABLE),
    )
}

/// Private clients have no password fallback, so a stored "N" must not keep
/// same-account connections out. Correct it once and tell the API server.
async fn align_private_trust() {
    if !crate::common::private_server_enabled() {
        return;
    }
    static ONCE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    ONCE.get_or_init(align_private_trust_once).await;
}

async fn align_private_trust_once() {
    if !hbb_common::config::option2bool(OPTION_ENABLE, &option(OPTION_ENABLE)) {
        if crate::is_server() {
            Config::set_option(OPTION_ENABLE.to_owned(), "Y".to_owned());
        } else {
            let _ = tokio::task::spawn_blocking(|| {
                crate::ipc::set_option(OPTION_ENABLE, "Y");
            })
            .await;
        }
    }
    push_enabled(true).await;
}

/// Opens the connection to the API server ahead of a login that will need it.
/// Called when the rendezvous server announces an incoming connection, so the
/// TCP and TLS handshakes are done by the time the peer's login arrives and the
/// trust check costs one round trip.
pub fn warm_up() {
    if !trust_enabled()
        || option(OPTION_TOKEN).is_empty()
        || option(OPTION_PUBKEY).is_empty()
    {
        return;
    }
    let Some(url) = api_url("health") else {
        return;
    };
    {
        let mut last = LAST_WARM_UP.lock().unwrap();
        if last.is_some_and(|at| at.elapsed() < WARM_UP_INTERVAL) {
            return;
        }
        *last = Some(Instant::now());
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        let _ = tokio::time::timeout(REQUEST_TIMEOUT, send(&url, None, "")).await;
    });
}

async fn request_token(peer_id: &str) -> String {
    if peer_id.is_empty() {
        return String::new();
    }
    // Publish this device before asking. The API refuses the token when either
    // device has account trust turned off, and login alone may already have
    // published the off state.
    align_private_trust().await;
    // The server also refuses a controller whose device flag is off. This
    // device must stop asking before that round trip: login resets the server
    // flag to on, and the push below can fail.
    if !trust_enabled() {
        return String::new();
    }
    let access = option(OPTION_TOKEN);
    if access.is_empty() {
        return String::new();
    }
    let Some(url) = api_url("account-trust/token") else {
        return String::new();
    };
    let Ok(body) = serde_json::to_string(&serde_json::json!({ "peer_id": peer_id })) else {
        return String::new();
    };
    let text = match post_json(&url, body, &access).await {
        Some((200, text)) => text,
        _ => return String::new(),
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|parsed| {
            parsed
                .get("token")
                .and_then(|item| item.as_str())
                .map(str::to_owned)
        })
        .filter(|token| !token.is_empty())
        .unwrap_or_default()
}

pub async fn presented_token_authorizes(token: &str, my_id: &str, peer_id: &str) -> bool {
    if token.is_empty() || my_id.is_empty() || peer_id.is_empty() {
        return false;
    }
    align_private_trust().await;
    if !trust_enabled() {
        return false;
    }
    let pubkey = option(OPTION_PUBKEY);
    let access = option(OPTION_TOKEN);
    if pubkey.is_empty() || access.is_empty() {
        return false;
    }
    let Some(parsed) = verify_token(token, &pubkey, my_id, peer_id, unix_now()) else {
        return false;
    };
    let Some(url) = api_url("account-trust/verify") else {
        return false;
    };
    let Ok(body) = serde_json::to_string(&serde_json::json!({ "token": token })) else {
        return false;
    };
    let Some((200, text)) = post_json(&url, body, &access).await else {
        return false;
    };
    let Ok(parsed_body) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let server_ok = parsed_body
        .get("ok")
        .and_then(|item| item.as_bool())
        .unwrap_or(false);
    let server_from = parsed_body
        .get("from")
        .and_then(|item| item.as_str())
        .unwrap_or("");
    decide(true, server_ok, server_from, &parsed.from)
}

pub fn spawn_push_enabled(enabled: bool) {
    if let Ok(handle) = hbb_common::tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            push_enabled(enabled).await;
        });
        return;
    }
    // main_set_option runs on the Flutter thread, which has no runtime.
    // try_current() failing there used to drop the push, so the server kept
    // the login default (trust enabled) after the switch was turned off.
    thread::spawn(move || {
        let runtime = match hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(err) => {
                log::warn!("account trust setting was not sent to the server: {err}");
                return;
            }
        };
        runtime.block_on(push_enabled(enabled));
    });
}

pub fn spawn_push_current() {
    let enabled = hbb_common::config::option2bool(OPTION_ENABLE, &option(OPTION_ENABLE));
    spawn_push_enabled(enabled);
}

async fn push_enabled(enabled: bool) {
    let access = option(OPTION_TOKEN);
    if access.is_empty() {
        return;
    }
    let Some(url) = api_url("account-trust/setting") else {
        return;
    };
    let Ok(body) = serde_json::to_string(&serde_json::json!({ "enabled": enabled })) else {
        return;
    };
    if post_json(&url, body, &access).await.is_none() {
        log::warn!("account trust setting was not accepted by the server");
    }
}

fn api_url(path: &str) -> Option<String> {
    let base = crate::common::get_api_server(
        option("api-server"),
        option("custom-rendezvous-server"),
    );
    if base.is_empty() {
        return None;
    }
    if !transport_is_trusted(&base) {
        log::warn!("same-account trust is off: the API server must be reached over https");
        return None;
    }
    Some(format!("{base}/api/{path}"))
}

/// The account token goes out on this URL and the answer decides whether a
/// connection gets in without a password, so the transport has to be one a
/// machine on the path cannot read or rewrite. That is https. Plain http is
/// accepted only for a literal loopback or private address, which is how a
/// server on the same machine or the same LAN is reached. With no API server
/// set, the client derives `http://<id-server>:21114`; for a public name that
/// is refused here and trust stays off until an https API server is set.
fn transport_is_trusted(base: &str) -> bool {
    if base.starts_with("https://") {
        return true;
    }
    let Some(rest) = base.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority
            .rsplit_once(':')
            .map(|(host, _port)| host)
            .unwrap_or(authority),
    };
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

/// Straight to the API server and nowhere else. The general helper retries a
/// failed request through the rendezvous server's raw TCP proxy, which would
/// carry the Authorization header over a connection that may not be encrypted.
async fn post_json(url: &str, body: String, access: &str) -> Option<(u16, String)> {
    tokio::time::timeout(REQUEST_TIMEOUT, send(url, Some(body), access))
        .await
        .ok()
        .flatten()
}

/// One request on the shared client. The certificate is always checked: the
/// general helper falls back to accepting an invalid one, which for these calls
/// would let anyone on the path answer for the API server and decide who gets in
/// without a password. If the TLS backend in use fails, the other validating
/// one is tried once.
async fn send(url: &str, body: Option<String>, access: &str) -> Option<(u16, String)> {
    let first = if url.starts_with("http://") {
        TLS_PLAIN
    } else {
        TLS_BACKEND.lock().unwrap().unwrap_or(TLS_RUSTLS)
    };
    let second = match first {
        TLS_RUSTLS => TLS_NATIVE,
        TLS_NATIVE => TLS_RUSTLS,
        other => other,
    };
    for tls in [first, second] {
        let client = shared_client(tls);
        let mut request = match &body {
            Some(body) => client
                .post(url)
                .header("Content-Type", "application/json")
                .body(body.clone()),
            None => client.get(url),
        };
        if !access.is_empty() {
            request = request.bearer_auth(access);
        }
        match request.send().await {
            Ok(response) => {
                if tls != TLS_PLAIN {
                    *TLS_BACKEND.lock().unwrap() = Some(tls);
                }
                let status = response.status().as_u16();
                let text = response.text().await.ok()?;
                return Some((status, text));
            }
            Err(err) => {
                log::debug!("account trust request failed: {err}");
                // A client whose connection broke is not handed out again.
                *CLIENT.lock().unwrap() = None;
            }
        }
    }
    None
}

fn shared_client(tls: u8) -> reqwest::Client {
    let key = ClientKey {
        tls,
        proxy: Config::get_socks()
            .and_then(|conf| serde_json::to_string(&conf).ok())
            .unwrap_or_default(),
    };
    let mut cached = CLIENT.lock().unwrap();
    if let Some((cached_key, client)) = cached.as_ref() {
        if *cached_key == key {
            return client.clone();
        }
    }
    let client = crate::hbbs_http::create_http_client_async(tls_type(tls), false);
    *cached = Some((key, client.clone()));
    client
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::Mutex,
        time::Instant,
    };

    use super::*;
    use hbb_common::{config::Config, sodiumoxide::crypto::sign};

    static CONFIG_TEST: Mutex<()> = Mutex::new(());

    struct Restore(Vec<(String, String)>);

    impl Drop for Restore {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                Config::set_option(key, value);
            }
        }
    }

    fn set_trust_config(api: &str, enabled: &str, token: &str) -> Restore {
        let keys = ["api-server", OPTION_ENABLE, OPTION_TOKEN];
        let previous = keys
            .iter()
            .map(|key| ((*key).to_owned(), Config::get_option(key)))
            .collect();
        Config::set_option("api-server".into(), api.into());
        Config::set_option(OPTION_ENABLE.into(), enabled.into());
        Config::set_option(OPTION_TOKEN.into(), token.into());
        Restore(previous)
    }

    fn read_http(stream: &mut std::net::TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    fn signed(payload: &[u8], secret: &sign::SecretKey, public: &sign::PublicKey) -> (String, String) {
        let signature = sign::sign_detached(payload, secret);
        let token = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(payload),
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        );
        (token, STANDARD.encode(public.as_ref()))
    }

    #[test]
    fn verifies_canonical_token_and_rejects_tampering() {
        let _ = hbb_common::sodiumoxide::init();
        let (public, secret) = sign::gen_keypair();
        let payload = br#"{"v":1,"from":"100","to":"200","exp":1000,"jti":"abc"}"#;
        let (token, pubkey) = signed(payload, &secret, &public);
        let parsed = verify_token(&token, &pubkey, "200", "100", 1000).unwrap();
        assert_eq!(parsed.from, "100");
        assert!(verify_token(&token, &pubkey, "201", "100", 1000).is_none());
        assert!(verify_token(&token, &pubkey, "200", "101", 1000).is_none());
        assert!(verify_token(
            &token,
            &pubkey,
            "200",
            "100",
            1000 + TRUST_TTL_SECS + CLOCK_SKEW_SECS + 1
        )
        .is_none());

        let mut with_name = payload.to_vec();
        with_name.pop();
        with_name.extend_from_slice(br#","username":"alice"}"#);
        let (bad, _) = signed(&with_name, &secret, &public);
        assert!(verify_token(&bad, &pubkey, "200", "100", 1000).is_none());
    }

    #[test]
    fn private_policy_keeps_account_trust_on_when_the_switch_is_off() {
        assert!(trust_switch_allows(true, "N"));
        assert!(trust_switch_allows(true, ""));
        assert!(trust_switch_allows(false, ""));
        assert!(!trust_switch_allows(false, "N"));
    }

    #[test]
    fn decide_requires_the_server_and_the_local_check() {
        assert!(decide(true, true, "100", "100"));
        assert!(!decide(true, false, "100", "100"));
        assert!(!decide(false, true, "100", "100"));
        assert!(!decide(true, true, "100", "101"));
        assert!(!decide(true, true, "", ""));
    }

    #[tokio::test]
    async fn disabled_trust_does_not_request_a_token() {
        let _lock = CONFIG_TEST.lock().unwrap_or_else(|err| err.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _restore = set_trust_config(&format!("http://127.0.0.1:{port}"), "N", "token");
        let started = Instant::now();
        let token = fetch_token("100000001").await;
        assert!(token.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(listener);
    }

    /// An HTTP/1.1 server that keeps connections open. It counts the
    /// connections it accepted and the requests it answered, and answers each
    /// request with `respond(request_number)`.
    struct KeepAliveServer {
        port: u16,
        accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl KeepAliveServer {
        fn start(respond: fn(usize) -> (u16, String)) -> Self {
            use std::sync::{atomic::Ordering, Arc};
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (acc, req) = (accepted.clone(), requests.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    acc.fetch_add(1, Ordering::SeqCst);
                    let req = req.clone();
                    thread::spawn(move || loop {
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            match stream.read(&mut byte) {
                                Ok(1) => head.push(byte[0]),
                                _ => return,
                            }
                        }
                        let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
                        let length = text
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        let mut body = vec![0u8; length];
                        if stream.read_exact(&mut body).is_err() {
                            return;
                        }
                        let n = req.fetch_add(1, Ordering::SeqCst) + 1;
                        let (status, answer) = respond(n);
                        let reply = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{answer}",
                            answer.len()
                        );
                        if stream.write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    });
                }
            });
            Self { port, accepted, requests }
        }

        fn accepted(&self) -> usize {
            self.accepted.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn requests(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn a_token_asked_for_at_connect_is_used_once() {
        let _lock = CONFIG_TEST.lock().unwrap_or_else(|err| err.into_inner());
        let server = KeepAliveServer::start(|n| (200, format!("{{\"token\":\"tok-{n}\"}}")));
        let _restore = set_trust_config(&format!("http://127.0.0.1:{}", server.port), "Y", "access");

        prefetch_token("222000222");
        // The request goes out before the login asks for it.
        let started = Instant::now();
        while server.requests() == 0 && started.elapsed() < Duration::from_secs(2) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(server.requests(), 1);
        assert_eq!(fetch_token("222000222").await, "tok-1");
        assert_eq!(server.requests(), 1, "the login asked the server again");
        // Single use: the next login asks for a new one.
        assert_eq!(fetch_token("222000222").await, "tok-2");
        assert_eq!(server.requests(), 2);
        // The calls shared one kept-alive connection.
        assert_eq!(server.accepted(), 1);
    }

    #[tokio::test]
    async fn a_refused_token_is_not_asked_for_twice() {
        let _lock = CONFIG_TEST.lock().unwrap_or_else(|err| err.into_inner());
        let server = KeepAliveServer::start(|_| (404, "{\"error\":\"Not found\"}".to_owned()));
        let _restore = set_trust_config(&format!("http://127.0.0.1:{}", server.port), "Y", "access");
        prefetch_token("333000333");
        assert_eq!(fetch_token("333000333").await, "");
        assert_eq!(server.requests(), 1);
    }

    #[tokio::test]
    async fn a_discarded_token_is_not_used() {
        let _lock = CONFIG_TEST.lock().unwrap_or_else(|err| err.into_inner());
        let server = KeepAliveServer::start(|n| (200, format!("{{\"token\":\"tok-{n}\"}}")));
        let _restore = set_trust_config(&format!("http://127.0.0.1:{}", server.port), "Y", "access");
        prefetch_token("444000444");
        discard_prefetched("444000444");
        let token = fetch_token("444000444").await;
        // Either the discarded request never reached the server, or it did and
        // its token was thrown away: the login gets a token of its own.
        assert_eq!(token, format!("tok-{}", server.requests()));
    }

    #[tokio::test]
    async fn a_token_no_login_took_does_not_stay() {
        let _lock = CONFIG_TEST.lock().unwrap_or_else(|err| err.into_inner());
        let server = KeepAliveServer::start(|n| (200, format!("{{\"token\":\"tok-{n}\"}}")));
        let _restore = set_trust_config(&format!("http://127.0.0.1:{}", server.port), "Y", "access");
        PREFETCHED.lock().unwrap().insert(
            "555000555".to_owned(),
            Prefetched {
                started: Instant::now() - PREFETCH_FRESH,
                handle: tokio::spawn(async { "tok-stale".to_owned() }),
            },
        );
        prefetch_token("666000666");
        assert!(!PREFETCHED.lock().unwrap().contains_key("555000555"));
        discard_prefetched("666000666");
    }

    #[test]
    fn plain_http_is_trusted_only_on_this_machine_or_the_lan() {
        assert!(transport_is_trusted("https://rd.example.net"));
        assert!(transport_is_trusted("http://127.0.0.1:21114"));
        assert!(transport_is_trusted("http://192.168.1.20:21114"));
        assert!(transport_is_trusted("http://localhost:21114"));
        assert!(transport_is_trusted("http://[::1]:21114"));
        assert!(!transport_is_trusted("http://rd.example.net:21114"));
        assert!(!transport_is_trusted("http://8.8.8.8:21114"));
        assert!(!transport_is_trusted("ftp://127.0.0.1"));
    }

    #[test]
    fn setting_push_runs_without_an_ambient_runtime() {
        let _lock = CONFIG_TEST.lock().unwrap_or_else(|err| err.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let _restore = set_trust_config(&format!("http://127.0.0.1:{port}"), "N", "token");
        spawn_push_enabled(false);
        let started = Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if started.elapsed() > Duration::from_secs(2) {
                        panic!("account trust setting was not posted");
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("{err}"),
            }
        };
        let text = read_http(&mut stream);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
        );
        let _ = stream.flush();
        let lower = text.to_ascii_lowercase();
        assert!(
            lower.starts_with("post /api/account-trust/setting "),
            "{text}"
        );
        assert!(lower.contains("content-type: application/json"), "{text}");
        assert!(text.contains("\"enabled\":false"), "{text}");
        thread::sleep(Duration::from_millis(200));
    }
}
