//! Same-account trust.
//!
//! The controlled device accepts a connection when a server-signed token says
//! the controller is logged into the same account. The token is checked locally
//! against the public key pinned at login, then checked again with the API,
//! which remembers the token id so it can be used once. A failed or unreachable
//! check leaves the existing password and click flow unchanged.

use std::{
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use hbb_common::{
    base64::{
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
        Engine,
    },
    config::Config,
    log,
    sodiumoxide::crypto::sign,
};
use serde::Deserialize;

pub use base::config::keys::{
    OPTION_ACCOUNT_ACCESS_TOKEN as OPTION_TOKEN, OPTION_ACCOUNT_TRUST_PUBKEY as OPTION_PUBKEY,
    OPTION_ENABLE_ACCOUNT_TRUST as OPTION_ENABLE,
};

const CLOCK_SKEW_SECS: i64 = 30;
const TRUST_TTL_SECS: i64 = 60;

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

pub async fn fetch_token(peer_id: &str) -> String {
    if peer_id.is_empty() {
        return String::new();
    }
    // The server also refuses a controller whose device flag is off. This
    // device must stop asking before that round trip: login resets the server
    // flag to on, and the push below can fail.
    if !hbb_common::config::option2bool(OPTION_ENABLE, &Config::get_option(OPTION_ENABLE)) {
        return String::new();
    }
    let access = Config::get_option(OPTION_TOKEN);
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
    if !hbb_common::config::option2bool(OPTION_ENABLE, &Config::get_option(OPTION_ENABLE)) {
        return false;
    }
    let pubkey = Config::get_option(OPTION_PUBKEY);
    let access = Config::get_option(OPTION_TOKEN);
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
    let enabled = hbb_common::config::option2bool(OPTION_ENABLE, &Config::get_option(OPTION_ENABLE));
    spawn_push_enabled(enabled);
}

async fn push_enabled(enabled: bool) {
    let access = Config::get_option(OPTION_TOKEN);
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
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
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
    let header = format!("Authorization: Bearer {access}");
    match hbb_common::tokio::time::timeout(
        Duration::from_secs(3),
        crate::common::post_request_http(url, &body, &header),
    )
    .await
    {
        Ok(Ok(response)) => Some(response),
        _ => None,
    }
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
