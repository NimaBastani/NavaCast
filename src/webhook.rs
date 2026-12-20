//! One owner-set URL. A silent mount or a dropped TeamSpeak bot posts a small
//! JSON event. The body is signed with HMAC-SHA256. The secret is never
//! returned and never written to the log.
//!
//! The POST runs on this module's thread, with a timeout and a few retries.
//! It does not run on the audio pump or on a desk request. Loopback, link-local,
//! and private addresses are rejected unless the owner turns on the private
//! switch. Every redirect is checked again before it is followed.

use crate::error::Error;
use crate::relay::is_blocked_ip;
use crate::store::Store;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TIMEOUT: Duration = Duration::from_secs(3);
const ATTEMPTS: u32 = 3;
const MAX_REDIRECTS: u8 = 3;

#[derive(Clone, Debug)]
pub enum Event {
    Mount { station: String, mount: String },
    Bot { station: String, bot: String },
}

struct Bus {
    tx: Mutex<Option<SyncSender<Event>>>,
}

fn bus() -> &'static Bus {
    static BUS: OnceLock<Bus> = OnceLock::new();
    BUS.get_or_init(|| Bus { tx: Mutex::new(None) })
}

pub fn bot_dropped(station: &str, bot: &str) {
    push(Event::Bot { station: clip(station), bot: clip(bot) });
}

pub fn mount_silent(station: &str, mount: &str) {
    push(Event::Mount { station: clip(station), mount: clip(mount) });
}

fn push(event: Event) {
    if let Some(tx) = bus().tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = tx.try_send(event);
    }
}

pub fn spawn(store: Arc<Store>, engine: Arc<crate::engine::Engine>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let (tx, rx) = mpsc::sync_channel(64);
    *bus().tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    thread::Builder::new().name("webhook".into()).spawn(move || {
        let mut hot = std::collections::HashSet::new();
        while !stop.load(Ordering::SeqCst) {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(event) => send_event(&store, event),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
            poll_silence(&store, &engine, &mut hot);
        }
    }).expect("webhook")
}

fn poll_silence(store: &Store, engine: &crate::engine::Engine, hot: &mut std::collections::HashSet<String>) {
    let rows = engine.silent_mounts(crate::engine::WATCHDOG);
    let now: std::collections::HashSet<String> = rows.iter().map(|row| row.path.clone()).collect();
    for row in rows {
        if hot.insert(row.path.clone()) {
            send_event(store, Event::Mount { station: row.station, mount: row.path });
        }
    }
    hot.retain(|path| now.contains(path));
}

fn send_event(store: &Store, event: Event) {
    let Some((url, secret, allow_private)) = settings(store) else { return };
    let body = event_json(&event);
    let kind = match &event {
        Event::Mount { .. } => "mount",
        Event::Bot { .. } => "bot",
    };
    if let Err(err) = post_with_retries(&url, &body, &secret, allow_private, ATTEMPTS, Duration::from_millis(200), TIMEOUT, &real_exchange) {
        eprintln!("navad: webhook gave up for {kind}: {err}");
    }
}

fn settings(store: &Store) -> Option<(String, String, bool)> {
    let url = store.setting("webhook_url").ok().flatten().unwrap_or_default();
    let secret = store.setting("webhook_secret").ok().flatten().unwrap_or_default();
    let allow = matches!(store.setting("webhook_allow_private").ok().flatten().as_deref(), Some("1") | Some("true"));
    if url.trim().is_empty() || secret.is_empty() {
        return None;
    }
    Some((url, secret, allow))
}

pub fn public_view(store: &Store) -> serde_json::Value {
    let url = store.setting("webhook_url").ok().flatten().unwrap_or_default();
    let allow = matches!(store.setting("webhook_allow_private").ok().flatten().as_deref(), Some("1") | Some("true"));
    let secret_set = store.setting("webhook_secret").ok().flatten().map(|s| !s.is_empty()).unwrap_or(false);
    serde_json::json!({
        "url": url,
        "allow_private": allow,
        "secret_set": secret_set,
    })
}

pub fn save(store: &Store, url: &str, secret: Option<&str>, allow_private: Option<bool>) -> Result<serde_json::Value, Error> {
    let mut url = url.trim().to_string();
    if url.len() > 2048 {
        return Err(Error::Invalid("webhook url is too long".into()));
    }
    let allow = allow_private.unwrap_or_else(|| {
        matches!(store.setting("webhook_allow_private").ok().flatten().as_deref(), Some("1") | Some("true"))
    });
    if !url.is_empty() {
        screen(&url, allow)?;
    }
    if let Some(secret) = secret {
        let secret = secret.trim();
        if !secret.is_empty() {
            if secret.len() > 256 || secret.chars().any(|c| c.is_control()) {
                return Err(Error::Invalid("webhook secret was rejected".into()));
            }
            store.set_setting("webhook_secret", secret)?;
        }
    }
    if url.is_empty() {
        let _ = store.set_setting("webhook_url", "");
    } else {
        store.set_setting("webhook_url", &url)?;
    }
    if allow_private.is_some() {
        store.set_setting("webhook_allow_private", if allow { "1" } else { "0" })?;
    }
    if !url.is_empty() {
        let stored_allow = matches!(store.setting("webhook_allow_private").ok().flatten().as_deref(), Some("1") | Some("true"));
        if let Err(err) = screen(&url, stored_allow) {
            let _ = store.set_setting("webhook_url", "");
            url.clear();
            return Err(err);
        }
    }
    Ok(public_view(store))
}

fn event_json(event: &Event) -> Vec<u8> {
    let time = utc_rfc3339();
    let value = match event {
        Event::Mount { station, mount } => serde_json::json!({"station": station, "mount": mount, "time": time}),
        Event::Bot { station, bot } => serde_json::json!({"station": station, "bot": bot, "time": time}),
    };
    serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec())
}

fn clip(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(80).collect()
}

pub fn screen(url: &str, allow_private: bool) -> Result<(), Error> {
    let _ = resolve_screen(url, allow_private)?;
    Ok(())
}

fn resolve_screen(url: &str, allow_private: bool) -> Result<(Parts, Vec<SocketAddr>), Error> {
    let parts = parse_url(url)?;
    let addrs = lookup(&parts)?;
    for addr in &addrs {
        if !allow_private && is_blocked_ip(addr.ip()) {
            return Err(Error::Invalid("webhook address is private, link-local, or loopback".into()));
        }
    }
    Ok((parts, addrs))
}

struct Hop {
    status: u16,
    location: Option<String>,
}

fn post_with_retries(
    url: &str,
    body: &[u8],
    secret: &str,
    allow_private: bool,
    attempts: u32,
    pause: Duration,
    timeout: Duration,
    exchange: &dyn Fn(&Parts, SocketAddr, &[u8], &str, Duration) -> Result<Hop, Error>,
) -> Result<(), Error> {
    let mut last = Error::Invalid("webhook failed".into());
    for attempt in 0..attempts.max(1) {
        match deliver_inner(url, body, secret, allow_private, 0, timeout, exchange) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last = err;
                if attempt + 1 < attempts {
                    thread::sleep(pause);
                }
            }
        }
    }
    Err(last)
}

fn deliver_inner(
    url: &str,
    body: &[u8],
    secret: &str,
    allow_private: bool,
    depth: u8,
    timeout: Duration,
    exchange: &dyn Fn(&Parts, SocketAddr, &[u8], &str, Duration) -> Result<Hop, Error>,
) -> Result<(), Error> {
    if depth > MAX_REDIRECTS {
        return Err(Error::Invalid("webhook redirected too many times".into()));
    }
    let (parts, addrs) = resolve_screen(url, allow_private)?;
    let sig = signature(secret, body);
    let mut last = Error::Invalid("webhook failed".into());
    for addr in addrs {
        if !allow_private && is_blocked_ip(addr.ip()) {
            return Err(Error::Invalid("webhook address is private, link-local, or loopback".into()));
        }
        match exchange(&parts, addr, body, &sig, timeout) {
            Ok(hop) => {
                if matches!(hop.status, 301 | 302 | 303 | 307 | 308) {
                    let loc = hop.location.ok_or_else(|| Error::Invalid("webhook redirect is missing a location".into()))?;
                    let next = resolve_redirect(&parts.origin, &loc)?;
                    return deliver_inner(&next, body, secret, allow_private, depth + 1, timeout, exchange);
                }
                if (200..300).contains(&hop.status) {
                    return Ok(());
                }
                last = Error::Invalid(format!("webhook responded {}", hop.status));
            }
            Err(err) => last = err,
        }
    }
    Err(last)
}

fn real_exchange(parts: &Parts, addr: SocketAddr, body: &[u8], sig: &str, timeout: Duration) -> Result<Hop, Error> {
    let tcp = TcpStream::connect_timeout(&addr, timeout).map_err(|_| Error::Invalid("webhook timed out".into()))?;
    tcp.set_read_timeout(Some(timeout)).map_err(|e| Error::Invalid(format!("webhook failed: {e}")))?;
    tcp.set_write_timeout(Some(timeout)).map_err(|e| Error::Invalid(format!("webhook failed: {e}")))?;
    let _ = tcp.set_nodelay(true);
    let mut io = if parts.https {
        Wire::Tls(tls_wrap(tcp, &parts.host).map_err(|_| Error::Invalid("webhook tls failed".into()))?)
    } else {
        Wire::Plain(tcp)
    };
    let req = format!(
        "POST {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: navad\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Nava-Signature: {}\r\nConnection: close\r\n\r\n",
        parts.path,
        host_header(parts),
        body.len(),
        sig,
    );
    io.write_all(req.as_bytes()).map_err(|_| Error::Invalid("webhook timed out".into()))?;
    io.write_all(body).map_err(|_| Error::Invalid("webhook timed out".into()))?;
    let (status, headers) = read_status(&mut io).map_err(|_| Error::Invalid("webhook timed out".into()))?;
    let _ = match &mut io {
        Wire::Plain(s) => s.shutdown(Shutdown::Both),
        Wire::Tls(s) => s.sock.shutdown(Shutdown::Both),
    };
    Ok(Hop { status, location: headers.get("location").cloned() })
}

fn signature(secret: &str, body: &[u8]) -> String {
    let mac = hmac_sha256(secret.as_bytes(), body);
    let mut hex = String::from("sha256=");
    for byte in mac {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = if key.len() > 64 { Sha256::digest(key).to_vec() } else { key.to_vec() };
    k.resize(64, 0);
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

struct Parts {
    https: bool,
    host: String,
    port: u16,
    path: String,
    origin: String,
}

enum Wire {
    Plain(TcpStream),
    Tls(TlsWire),
}

struct TlsWire {
    stream: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    sock: TcpStream,
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Wire::Plain(s) => s.write(buf),
            Wire::Tls(s) => s.stream.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Wire::Plain(s) => s.flush(),
            Wire::Tls(s) => s.stream.flush(),
        }
    }
}

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Wire::Plain(s) => s.read(buf),
            Wire::Tls(s) => s.stream.read(buf),
        }
    }
}

fn tls_wrap(tcp: TcpStream, host: &str) -> std::io::Result<TlsWire> {
    install_ring();
    let sock = tcp.try_clone()?;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "webhook tls name rejected"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|err| std::io::Error::other(err.to_string()))?;
    Ok(TlsWire { stream: rustls::StreamOwned::new(conn, tcp), sock })
}

fn install_ring() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn parse_url(raw: &str) -> Result<Parts, Error> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 2048 {
        return Err(Error::Invalid("webhook url must be http or https".into()));
    }
    if raw.chars().any(|c| c.is_control() || c == ' ' || c == '\\') {
        return Err(Error::Invalid("webhook url must be http or https".into()));
    }
    let lower = raw.to_ascii_lowercase();
    let (https, rest) = if let Some(rest) = strip_prefix(raw, &lower, "https://") {
        (true, rest)
    } else if let Some(rest) = strip_prefix(raw, &lower, "http://") {
        (false, rest)
    } else {
        return Err(Error::Invalid("webhook url must be http or https".into()));
    };
    if rest.is_empty() || rest.contains('@') {
        return Err(Error::Invalid("webhook url must be http or https without user info".into()));
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() {
        return Err(Error::Invalid("webhook url is missing a host".into()));
    }
    let (host, port) = split_host(authority, if https { 443 } else { 80 })?;
    if host.eq_ignore_ascii_case("localhost") {
        return Err(Error::Invalid("webhook address is private, link-local, or loopback".into()));
    }
    let origin = format!("{}://{authority}", if https { "https" } else { "http" });
    Ok(Parts { https, host, port, path, origin })
}

fn strip_prefix<'a>(raw: &'a str, lower: &str, prefix: &str) -> Option<&'a str> {
    if lower.starts_with(prefix) { Some(&raw[prefix.len()..]) } else { None }
}

fn split_host(authority: &str, default_port: u16) -> Result<(String, u16), Error> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(Error::Invalid("webhook url has a bad host".into()));
        };
        let port = if let Some(p) = tail.strip_prefix(':') {
            parse_port(p)?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err(Error::Invalid("webhook url has a bad host".into()));
        };
        return Ok((host.to_string(), port));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if !port.is_empty() && port.bytes().all(|c| c.is_ascii_digit()) && !host.contains(':') {
            return Ok((host.to_string(), parse_port(port)?));
        }
    }
    Ok((authority.to_string(), default_port))
}

fn parse_port(port: &str) -> Result<u16, Error> {
    let n: u16 = port.parse().map_err(|_| Error::Invalid("webhook url has a bad port".into()))?;
    if n == 0 { Err(Error::Invalid("webhook url has a bad port".into())) } else { Ok(n) }
}

fn lookup(parts: &Parts) -> Result<Vec<SocketAddr>, Error> {
    if let Ok(ip) = parts.host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, parts.port)]);
    }
    let hostport = if parts.host.contains(':') {
        format!("[{}]:{}", parts.host, parts.port)
    } else {
        format!("{}:{}", parts.host, parts.port)
    };
    let addrs: Vec<SocketAddr> = hostport.to_socket_addrs()
        .map_err(|_| Error::Invalid("webhook host did not resolve".into()))?
        .collect();
    if addrs.is_empty() {
        return Err(Error::Invalid("webhook host did not resolve".into()));
    }
    Ok(addrs)
}

fn host_header(parts: &Parts) -> String {
    let default = if parts.https { 443 } else { 80 };
    if parts.port == default {
        if parts.host.contains(':') { format!("[{}]", parts.host) } else { parts.host.clone() }
    } else if parts.host.contains(':') {
        format!("[{}]:{}", parts.host, parts.port)
    } else {
        format!("{}:{}", parts.host, parts.port)
    }
}

fn resolve_redirect(origin: &str, location: &str) -> Result<String, Error> {
    let location = location.trim();
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(location.to_string());
    }
    if let Some(path) = location.strip_prefix('/') {
        return Ok(format!("{origin}/{path}"));
    }
    Err(Error::Invalid("webhook redirect is not an http(s) url".into()))
}

fn read_status(reader: &mut dyn Read) -> std::io::Result<(u16, HashMap<String, String>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            buf.truncate(end);
            break;
        }
        if buf.len() > 8 * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "webhook headers are too large"));
        }
        let n = reader.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "webhook headers were incomplete"));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line.split_whitespace().nth(1).and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "webhook status"))?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((status, headers))
}

fn utc_rfc3339() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = secs / 86_400;
    let tod = secs % 86_400;
    let (y, m, d) = civil(days);
    let hh = tod / 3600;
    let mm = (tod % 3600) / 60;
    let ss = tod % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn civil(days: u64) -> (i32, u32, u32) {
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn webhook_is_not_followed_to_a_private_address() {
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits2 = Arc::clone(&hits);
        thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        hits2.fetch_add(1, Ordering::SeqCst);
                        let _ = sock.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });
        let secret = "super-secret-value";
        let loc = format!("http://127.0.0.1:{port}/steal");
        let calls = AtomicUsize::new(0);
        let body = br#"{"station":"Night","mount":"/live","time":"2026-01-01T00:00:00Z"}"#;
        let err = deliver_inner(
            "http://93.184.216.34/hook",
            body,
            secret,
            false,
            0,
            Duration::from_millis(300),
            &|parts, dialed, _body, sig, _timeout| {
                calls.fetch_add(1, Ordering::SeqCst);
                assert!(!is_blocked_ip(dialed.ip()), "webhook followed a private address");
                assert_eq!(parts.host, "93.184.216.34");
                assert!(!sig.contains(secret));
                Ok(Hop { status: 302, location: Some(loc.clone()) })
            },
        ).unwrap_err();
        assert!(err.to_string().contains("private"), "{err}");
        assert!(!err.to_string().contains(secret), "{err}");
        thread::sleep(Duration::from_millis(80));
        assert_eq!(hits.load(Ordering::SeqCst), 0, "the private address received the webhook");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let direct = screen("http://127.0.0.1:9/hook", false).unwrap_err();
        assert!(direct.to_string().contains("private"), "{direct}");
        let direct = screen("http://10.1.2.3/hook", false).unwrap_err();
        assert!(direct.to_string().contains("private"), "{direct}");
        let direct = screen("http://169.254.1.1/hook", false).unwrap_err();
        assert!(direct.to_string().contains("private"), "{direct}");
        assert!(screen("http://93.184.216.34/hook", false).is_ok());
        assert!(screen("file:///tmp/x", false).is_err());
    }

    #[test]
    fn webhook_times_out_and_retries_then_gives_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                thread::sleep(Duration::from_secs(2));
            }
        });
        let started = std::time::Instant::now();
        let err = post_with_retries(
            &format!("http://{addr}/hook"),
            b"{}",
            "s",
            true,
            1,
            Duration::ZERO,
            Duration::from_millis(200),
            &real_exchange,
        ).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2), "webhook did not time out: {err}");
        assert!(err.to_string().contains("timed out") || err.to_string().contains("failed"), "{err}");

        let tries = AtomicUsize::new(0);
        let err = post_with_retries(
            "http://93.184.216.34/hook",
            b"{}",
            "secret-value",
            false,
            3,
            Duration::ZERO,
            TIMEOUT,
            &|_parts, _addr, _body, sig, _timeout| {
                tries.fetch_add(1, Ordering::SeqCst);
                assert!(sig.starts_with("sha256="));
                assert!(!sig.contains("secret-value"));
                Err(Error::Invalid("webhook failed".into()))
            },
        ).unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 3);
        assert!(!err.to_string().contains("secret-value"));
    }

    #[test]
    fn public_view_hides_the_secret() {
        let dir = std::env::temp_dir().join(format!("nava-hook-{}", crate::store::now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("navad.db")).unwrap();
        let view = save(&store, "https://93.184.216.34/hook", Some("hidden-secret"), Some(false)).unwrap();
        let text = view.to_string();
        assert!(!text.contains("hidden-secret"), "{text}");
        assert_eq!(view["secret_set"], true);
        assert_eq!(view["url"], "https://93.184.216.34/hook");
        let err = save(&store, "http://127.0.0.1/hook", Some("hidden-secret"), Some(false)).unwrap_err();
        assert!(err.to_string().contains("private"), "{err}");
        assert!(!err.to_string().contains("hidden-secret"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
