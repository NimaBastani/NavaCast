//! Public stream port. Sources use SOURCE or PUT with the Icecast source
//! protocol. Listeners receive the encoded stream or HLS.
//! Admin routes are rejected here.
//!
//! The accept thread only accepts. Header bytes are read without blocking
//! that thread, and a listener socket is handed to the fanout writer pool
//! before this code waits on the client again.

use crate::engine::{Engine, SourceMeta};
use crate::error::Error;
use crate::httputil::{header_safe, status_text};
use crate::icy::{self, Head};
use crate::ignore_sigpipe;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const HANDSHAKE_QUEUE: usize = 1024;
const HANDSHAKE_PENDING: usize = 1024;
const HTTP_WORKERS: usize = 32;
const JOB_QUEUE: usize = 512;
const MAX_SOURCE_THREADS: usize = 64;
const DEFAULT_BACKLOG: i32 = 4096;

pub struct StreamCfg {
    pub source_timeout: Duration,
    pub header_timeout: Duration,
    pub backlog: i32,
}

pub struct StreamHandle {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    reactor: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
}

impl StreamHandle {
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.accept.take() {
            let _ = crate::join_timeout(t, Duration::from_secs(2));
        }
        if let Some(t) = self.reactor.take() {
            let _ = crate::join_timeout(t, Duration::from_secs(2));
        }
        for t in self.workers.drain(..) {
            let _ = crate::join_timeout(t, Duration::from_secs(2));
        }
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) { self.shutdown(); }
}

pub fn spawn(addr: &str, engine: Arc<Engine>, source_timeout: Duration) -> std::io::Result<StreamHandle> {
    spawn_with(addr, engine, StreamCfg {
        source_timeout,
        header_timeout: Duration::from_secs(15),
        backlog: DEFAULT_BACKLOG,
    })
}

pub fn spawn_with(addr: &str, engine: Arc<Engine>, cfg: StreamCfg) -> std::io::Result<StreamHandle> {
    ignore_sigpipe();
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    raise_backlog(&listener, cfg.backlog);
    let local = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let (accept_tx, accept_rx) = mpsc::sync_channel(HANDSHAKE_QUEUE);
    let (job_tx, job_rx) = mpsc::sync_channel(JOB_QUEUE);
    let sources = Arc::new(AtomicUsize::new(0));
    let job_rx = Arc::new(std::sync::Mutex::new(job_rx));
    let mut workers = Vec::with_capacity(HTTP_WORKERS);
    for _ in 0..HTTP_WORKERS {
        let rx = Arc::clone(&job_rx);
        let engine = Arc::clone(&engine);
        let sources = Arc::clone(&sources);
        let source_timeout = cfg.source_timeout;
        let handle = thread::Builder::new()
            .name("stream-http".into())
            .stack_size(256 * 1024)
            .spawn(move || worker_loop(rx, engine, source_timeout, sources))?;
        workers.push(handle);
    }
    let stop_r = Arc::clone(&stop);
    let header_timeout = cfg.header_timeout;
    let reactor = thread::Builder::new().name("stream-read".into()).spawn(move || {
        header_reactor(accept_rx, job_tx, stop_r, header_timeout);
    })?;
    let stop_a = Arc::clone(&stop);
    let accept = thread::Builder::new().name("stream-accept".into()).spawn(move || {
        accept_loop(listener, accept_tx, stop_a);
    })?;
    Ok(StreamHandle { addr: local, stop, accept: Some(accept), reactor: Some(reactor), workers })
}

fn raise_backlog(listener: &TcpListener, backlog: i32) {
    let backlog = if backlog <= 0 { DEFAULT_BACKLOG } else { backlog.clamp(128, 65535) };
    #[cfg(unix)]
    unsafe {
        let _ = libc::listen(std::os::fd::AsRawFd::as_raw_fd(listener), backlog);
    }
    #[cfg(windows)]
    unsafe {
        use std::os::windows::io::AsRawSocket;
        extern "system" {
            fn listen(s: usize, backlog: i32) -> i32;
        }
        let _ = listen(listener.as_raw_socket() as usize, backlog);
    }
}

fn accept_loop(listener: TcpListener, tx: SyncSender<(TcpStream, SocketAddr)>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((sock, peer)) => {
                let _ = sock.set_nodelay(true);
                if tx.try_send((sock, peer)).is_err() {
                    // Handshake queue is full. Drop the connection here so
                    // accept itself never waits on a slow reader.
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) if stop.load(Ordering::SeqCst) => break,
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

struct Pending {
    sock: TcpStream,
    peer: SocketAddr,
    buf: Vec<u8>,
    start: Instant,
}

struct Job {
    sock: TcpStream,
    peer: SocketAddr,
    head: Head,
    leftover: Vec<u8>,
}

fn header_reactor(rx: Receiver<(TcpStream, SocketAddr)>, jobs: SyncSender<Job>, stop: Arc<AtomicBool>, header_timeout: Duration) {
    let header_timeout = if header_timeout.is_zero() { Duration::from_secs(15) } else { header_timeout };
    let mut pending: Vec<Pending> = Vec::new();
    let mut rx_open = true;
    while !stop.load(Ordering::SeqCst) {
        if rx_open && pending.len() < HANDSHAKE_PENDING {
            loop {
                if pending.len() >= HANDSHAKE_PENDING {
                    break;
                }
                match rx.try_recv() {
                    Ok((sock, peer)) => {
                        let _ = sock.set_nonblocking(true);
                        let _ = sock.set_nodelay(true);
                        pending.push(Pending { sock, peer, buf: Vec::new(), start: Instant::now() });
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        rx_open = false;
                        break;
                    }
                }
            }
        }
        let mut i = 0;
        while i < pending.len() {
            if pending[i].start.elapsed() > header_timeout || pending[i].buf.len() > icy::MAX_HEAD {
                pending.swap_remove(i);
                continue;
            }
            let mut tmp = [0u8; 2048];
            match pending[i].sock.read(&mut tmp) {
                Ok(0) => {
                    pending.swap_remove(i);
                }
                Ok(n) => {
                    pending[i].buf.extend_from_slice(&tmp[..n]);
                    if let Some(end) = header_end(&pending[i].buf) {
                        let item = pending.swap_remove(i);
                        let head_bytes = item.buf[..end].to_vec();
                        let leftover = item.buf[end..].to_vec();
                        match icy::parse_head(&head_bytes) {
                            Ok(head) => {
                                let _ = jobs.try_send(Job { sock: item.sock, peer: item.peer, head, leftover });
                            }
                            Err(_) => reply_now(item.sock, 400, "bad request"),
                        }
                        continue;
                    }
                    i += 1;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => i += 1,
                Err(_) => {
                    pending.swap_remove(i);
                }
            }
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if !rx_open && pending.is_empty() {
            break;
        }
        if pending.is_empty() && rx_open {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok((sock, peer)) => {
                    let _ = sock.set_nonblocking(true);
                    let _ = sock.set_nodelay(true);
                    pending.push(Pending { sock, peer, buf: Vec::new(), start: Instant::now() });
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => rx_open = false,
            }
        } else if !pending.is_empty() {
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn header_end(buf: &[u8]) -> Option<usize> {
    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(i + 4);
    }
    buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2)
}

fn worker_loop(rx: Arc<std::sync::Mutex<Receiver<Job>>>, engine: Arc<Engine>, source_timeout: Duration, sources: Arc<AtomicUsize>) {
    loop {
        let job = {
            let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
            guard.recv()
        };
        let Ok(job) = job else { break };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch(job, &engine, source_timeout, &sources);
        }));
    }
}

fn dispatch(job: Job, engine: &Arc<Engine>, source_timeout: Duration, sources: &Arc<AtomicUsize>) {
    let mut conn = Conn { sock: job.sock, pending: job.leftover };
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_nodelay(true);
    if stream_closed(&job.head.path) {
        let _ = write_simple(&mut conn.sock, 404, "not found");
        return;
    }
    match job.head.method.as_str() {
        "SOURCE" | "PUT" => {
            let live = sources.fetch_add(1, Ordering::SeqCst);
            if live >= MAX_SOURCE_THREADS {
                sources.fetch_sub(1, Ordering::SeqCst);
                let _ = write_simple(&mut conn.sock, 503, "unavailable");
                return;
            }
            let engine = Arc::clone(engine);
            let sources_thread = Arc::clone(sources);
            let head = job.head;
            let peer = job.peer;
            if thread::Builder::new().name("stream-source".into()).stack_size(256 * 1024).spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = handle_source(conn, peer, head, engine, source_timeout);
                }));
                sources_thread.fetch_sub(1, Ordering::SeqCst);
            }).is_err() {
                sources.fetch_sub(1, Ordering::SeqCst);
            }
        }
        "GET" | "HEAD" => {
            let _ = handle_get(conn, job.peer, job.head, Arc::clone(engine));
        }
        "OPTIONS" => {
            let _ = write_simple(&mut conn.sock, 204, "");
        }
        _ => {
            let _ = write_simple(&mut conn.sock, 405, "method");
        }
    }
}

struct Conn {
    sock: TcpStream,
    pending: Vec<u8>,
}

impl Conn {
    fn set_read_timeout(&self, t: Option<Duration>) -> std::io::Result<()> { self.sock.set_read_timeout(t) }
    fn set_write_timeout(&self, t: Option<Duration>) -> std::io::Result<()> { self.sock.set_write_timeout(t) }
    fn set_nodelay(&self, on: bool) -> std::io::Result<()> { self.sock.set_nodelay(on) }
    fn set_nonblocking(&self, on: bool) -> std::io::Result<()> { self.sock.set_nonblocking(on) }
    fn try_clone_sock(&self) -> std::io::Result<TcpStream> { self.sock.try_clone() }
    fn into_sock(self) -> TcpStream { self.sock }
}

impl Read for Conn {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if !self.pending.is_empty() {
            let n = self.pending.len().min(out.len());
            out[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            return Ok(n);
        }
        self.sock.read(out)
    }
}

fn handle_source(mut conn: Conn, peer: SocketAddr, head: Head, engine: Arc<Engine>, source_timeout: Duration) -> std::io::Result<()> {
    let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
    let (mount, _rest) = match resolve(&engine, &head.path) {
        Some((m, rest)) if rest.is_empty() => (m, rest),
        _ => {
            let _ = write_simple(&mut conn.sock, 404, "not found");
            return Ok(());
        }
    };
    let (user, pass) = icy::basic_auth(head.get("authorization").unwrap_or("")).unwrap_or_default();
    let meta = meta_from(&head);
    let kill = conn.try_clone_sock()?;
    let guard = match engine.open_source(&mount, &user, &pass, meta, Box::new(move || {
        let _ = kill.shutdown(Shutdown::Both);
    }), &peer.ip().to_string()) {
        Ok(g) => g,
        Err(Error::Limit) => {
            let _ = write_simple(&mut conn.sock, 429, "slow down");
            return Ok(());
        }
        Err(Error::Unauthorized) => {
            let _ = write_headers(&mut conn.sock, 401, &[("WWW-Authenticate", "Basic realm=\"NavaCast\"")], b"unauthorized");
            return Ok(());
        }
        Err(Error::Busy) => {
            let _ = write_simple(&mut conn.sock, 403, "mount busy");
            return Ok(());
        }
        Err(Error::Bitrate) => {
            let _ = write_simple(&mut conn.sock, 409, "bitrate");
            return Ok(());
        }
        Err(Error::NotFound) => {
            let _ = write_simple(&mut conn.sock, 404, "not found");
            return Ok(());
        }
        Err(_) => {
            let _ = write_simple(&mut conn.sock, 400, "bad request");
            return Ok(());
        }
    };
    if head.get("expect").unwrap_or("").eq_ignore_ascii_case("100-continue") {
        let _ = conn.sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    write_stream_ok(&mut conn.sock)?;
    conn.set_read_timeout(Some(source_timeout))?;
    let _ = guard.run(Box::new(conn));
    Ok(())
}

fn handle_get(mut conn: Conn, peer: SocketAddr, head: Head, engine: Arc<Engine>) -> std::io::Result<()> {
    let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
    let Some((mount, rest)) = resolve(&engine, &head.path) else {
        let _ = write_simple(&mut conn.sock, 404, "not found");
        return Ok(());
    };
    if !engine.path_public(&mount) {
        let _ = write_simple(&mut conn.sock, 404, "not found");
        return Ok(());
    }
    if rest == "/index.m3u8" || rest == "/playlist.m3u8" {
        let base = engine.stream_base(&peer.ip().to_string(), head.get("x-forwarded-host"), head.get("x-forwarded-proto"));
        let Some(body) = engine.hls_playlist_for(&mount, &base) else {
            let _ = write_simple(&mut conn.sock, 404, "not found");
            return Ok(());
        };
        return write_headers(&mut conn.sock, 200, &[
            ("Content-Type", "application/vnd.apple.mpegurl"),
            ("Cache-Control", "no-cache"),
            ("Access-Control-Allow-Origin", "*"),
        ], body.as_bytes());
    }
    let seg_name = rest.strip_prefix("/seg/").or_else(|| {
        let name = rest.trim_start_matches('/');
        if name.starts_with("seg") && name.ends_with(".ts") { Some(name) } else { None }
    });
    if let Some(name) = seg_name {
        let Some(body) = engine.hls_segment(&mount, name) else {
            let _ = write_simple(&mut conn.sock, 404, "not found");
            return Ok(());
        };
        return write_headers(&mut conn.sock, 200, &[
            ("Content-Type", "video/mp2t"),
            ("Cache-Control", "public, max-age=60"),
            ("Access-Control-Allow-Origin", "*"),
        ], &body);
    }
    if !rest.is_empty() {
        let _ = write_simple(&mut conn.sock, 404, "not found");
        return Ok(());
    }
    let ip = engine.listener_ip(&peer.to_string(), head.get("x-forwarded-for"));
    if let Err(err) = engine.listener_allowed(&mount, &ip) {
        let code = if matches!(err, Error::Limit) { 503 } else { 404 };
        let _ = write_simple(&mut conn.sock, code, "unavailable");
        return Ok(());
    }
    let meta = engine.stream_meta(&mount);
    let name = meta.as_ref().map(|s| s.station_name.clone()).unwrap_or_else(|| "NavaCast".into());
    let br = meta.as_ref().map(|s| s.bitrate).unwrap_or(128_000);
    let encoder = meta.as_ref().map(|s| s.encoder.as_str()).unwrap_or("native");
    let content_type = crate::encoder::content_type(encoder);
    let want_meta = head.get("icy-metadata").unwrap_or("0") == "1";
    let icy_name = header_safe(&name);
    let br_kbps = (br / 1000).max(1).to_string();
    let meta_int = engine.meta_int().to_string();
    let mut extra = format!(
        "Content-Type: {content_type}\r\nicy-name: {icy_name}\r\nicy-br: {br_kbps}\r\nicy-pub: 0\r\nServer: navad\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\n"
    );
    if want_meta {
        extra.push_str(&format!("icy-metaint: {meta_int}\r\n"));
    }
    let head_out = format!("HTTP/1.0 200 OK\r\n{extra}\r\n");
    conn.sock.write_all(head_out.as_bytes())?;
    if head.method == "HEAD" {
        return Ok(());
    }
    let ua = head.get("user-agent").unwrap_or("").to_string();
    let sock = conn.into_sock();
    let _ = engine.serve_socket(&mount, &ip, &ua, want_meta, sock);
    Ok(())
}

fn stream_closed(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if icy::is_admin_path(path) || lower.contains("/api") || lower.contains('\\') {
        return true;
    }
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") || lower.contains("%00") {
        return true;
    }
    let first = lower.trim_matches('/').split(['/', '?']).next().unwrap_or("");
    matches!(first, "admin" | "recordings" | "media" | "api")
}

fn resolve(engine: &Engine, path: &str) -> Option<(String, String)> {
    let path = path.split('?').next().unwrap_or(path);
    for mount in engine.paths() {
        if path == mount {
            return Some((mount, String::new()));
        }
        if let Some(rest) = path.strip_prefix(&mount) {
            if rest.starts_with('/') {
                return Some((mount, rest.to_string()));
            }
        }
    }
    None
}

fn meta_from(head: &Head) -> SourceMeta {
    let name = head.get("ice-name").or_else(|| head.get("icy-name")).unwrap_or("").to_string();
    let url = head.get("ice-url").or_else(|| head.get("icy-url")).unwrap_or("").to_string();
    let declared = head.get("ice-bitrate").or_else(|| head.get("icy-br")).and_then(|s| s.parse::<u32>().ok());
    let bitrate_bps = declared.map(|v| if v < 10_000 { v.saturating_mul(1000) } else { v });
    let inline_metaint = head.get("icy-metaint").and_then(|s| s.parse::<usize>().ok()).filter(|n| (16..=65536).contains(n));
    SourceMeta {
        content_type: head.get("content-type").unwrap_or("").to_string(),
        name,
        url,
        bitrate_bps,
        inline_metaint,
    }
}

fn write_stream_ok(sock: &mut TcpStream) -> std::io::Result<()> {
    sock.write_all(b"HTTP/1.0 200 OK\r\nServer: navad\r\n\r\n")
}

fn reply_now(mut sock: TcpStream, code: u16, body: &str) {
    let _ = sock.set_nonblocking(false);
    let _ = sock.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = write_simple(&mut sock, code, body);
}

fn write_simple(sock: &mut TcpStream, code: u16, body: &str) -> std::io::Result<()> {
    write_headers(sock, code, &[("Content-Type", "text/plain"), ("Access-Control-Allow-Origin", "*")], body.as_bytes())
}

fn write_headers(sock: &mut TcpStream, code: u16, headers: &[(&str, &str)], body: &[u8]) -> std::io::Result<()> {
    let mut out = format!("HTTP/1.0 {code} {}\r\nContent-Length: {}\r\nConnection: close\r\n", status_text(code), body.len());
    for (k, v) in headers {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(&header_safe(v));
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    sock.write_all(out.as_bytes())?;
    sock.write_all(body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth;
    use crate::encoder::{IdentityFactory, PassthroughFactory};
    use crate::engine::{Engine, EngineOpts, MountSpec, NoTracks, Track, TrackSource};
    use std::io::Read;
    use std::path::PathBuf;
    use std::sync::Arc;

    struct OneFile(PathBuf);
    impl TrackSource for OneFile {
        fn next(&self, _: &str) -> Option<Track> {
            Some(Track {
                title: "Auto".into(), artist: String::new(), path: self.0.clone(), mime: "audio/mpeg".into(),
                media_id: String::new(), duration_ms: 0,
            })
        }
    }

    fn engine_pcm(dir: PathBuf, max_listeners: usize, takeover: bool, max_bitrate: u32) -> (Arc<Engine>, String) {
        let opts = EngineOpts {
            sample_rate: 8_000,
            channels: 2,
            frame: Duration::from_millis(5),
            fade: Duration::from_millis(15),
            meta_int: 800,
            max_conns_per_ip: 8,
            media_root: dir,
            fast: true,
        };
        let engine = Arc::new(Engine::new(Arc::new(IdentityFactory), Arc::new(NoTracks), opts));
        let hash = auth::hash_with("secret-pass", auth::HashParams::fast()).unwrap();
        engine.upsert(MountSpec {
            id: "m1".into(), station_id: "s".into(), station_name: "Night".into(), genre: "jazz".into(),
            path: "/live".into(), source_user: "source".into(), pass_hash: hash, format: "mp3".into(),
            bitrate: 128_000, max_listeners, max_bitrate, allow_takeover: takeover,
            crossfade_ms: 15, autodj: true, shuffle: false, repeat: crate::engine::RepeatMode::All, jingle_every: 0,
            gain_db: 0.0, sample_rate: 0, channels: 0, buffer_ms: 0, hls_segment_ms: 0,
            encoder: "ffmpeg".into(), relay_url: String::new(),
            jingle_media_id: None, intro_media_id: None,
        });
        (engine, "secret-pass".into())
    }

    fn read_http(sock: &mut TcpStream) -> (u16, Vec<u8>) {
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match sock.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() > 16 {
                        // For short responses with content-length, stop once the body arrived.
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let header = String::from_utf8_lossy(&buf[..pos]).to_string();
                            let cl = header.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                            });
                            if let Some(cl) = cl {
                                if buf.len() >= pos + 4 + cl {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let code = text.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        (code, buf)
    }

    fn connect_listener(addr: SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"GET /live HTTP/1.0\r\nIcy-MetaData: 1\r\n\r\n").unwrap();
        s
    }

    #[test]
    fn source_disconnect_does_not_drop_listener() {
        let dir = std::env::temp_dir().join(format!("radio-disc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (engine, pass) = engine_pcm(dir, 8, false, 320_000);
        let handle = spawn("127.0.0.1:0", Arc::clone(&engine), Duration::from_secs(3)).unwrap();
        let mut listener = connect_listener(handle.addr);
        listener.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut pre = [0u8; 64];
        let n = listener.read(&mut pre).unwrap();
        assert!(n > 0, "listener got nothing before source");

        let mut src = TcpStream::connect(handle.addr).unwrap();
        let basic = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("source:{pass}"));
        let req = format!("SOURCE /live ICE/1.0\r\nAuthorization: Basic {basic}\r\nContent-Type: audio/L16\r\nIce-Name: DJ Set\r\n\r\n");
        src.write_all(req.as_bytes()).unwrap();
        src.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (code, _) = read_http(&mut src);
        assert_eq!(code, 200, "source should be accepted");
        let mut tone = Vec::new();
        for _ in 0..(8_000 / 5) {
            tone.extend_from_slice(&20_000i16.to_le_bytes());
            tone.extend_from_slice(&20_000i16.to_le_bytes());
        }
        src.write_all(&tone).unwrap();

        let mut saw_live = false;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            let mut buf = [0u8; 512];
            listener.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let n = match listener.read(&mut buf) {
                Ok(0) => panic!("listener closed while source was connected"),
                Ok(n) => n,
                Err(_) => continue,
            };
            for sample in buf[..n].chunks_exact(2) {
                let v = i16::from_le_bytes([sample[0], sample[1]]);
                if v.unsigned_abs() > 2_000 {
                    saw_live = true;
                    break;
                }
            }
            if saw_live { break; }
        }
        assert!(saw_live, "listener never heard the live source");
        drop(src);

        listener.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut after = [0u8; 128];
        let n = listener.read(&mut after).expect("listener dropped when the source disconnected");
        assert!(n > 0, "listener returned EOF when the source disconnected");
    }

    #[test]
    fn stream_port_does_not_read_the_data_directory() {
        let dir = std::env::temp_dir().join(format!("radio-data-{}", uniq()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("recordings")).unwrap();
        std::fs::create_dir_all(dir.join("media")).unwrap();
        let secret = b"DATA-DIR-SECRET-BYTES";
        std::fs::write(dir.join("recordings").join("secret.mp3"), secret).unwrap();
        std::fs::write(dir.join("media").join("secret.mp3"), secret).unwrap();
        std::fs::write(dir.join("navad.db"), secret).unwrap();
        let (engine, _) = engine_pcm(dir.clone(), 4, false, 320_000);
        let handle = spawn("127.0.0.1:0", Arc::clone(&engine), Duration::from_secs(2)).unwrap();
        for path in [
            "/",
            "/index.html",
            "/admin",
            "/api/tokens",
            "/api/stations",
            "/recordings/secret.mp3",
            "/media/secret.mp3",
            "/navad.db",
            "/live/%2e%2e/recordings/secret.mp3",
            "/live/seg/../../secret.mp3",
        ] {
            let mut s = TcpStream::connect(handle.addr).unwrap();
            s.write_all(format!("GET {path} HTTP/1.0\r\nAuthorization: Bearer nv_secret\r\n\r\n").as_bytes()).unwrap();
            let (code, body) = read_http(&mut s);
            assert!(code == 400 || code == 404, "{path} -> {code}");
            assert!(!body.windows(secret.len()).any(|w| w == secret), "{path} returned a data file");
            let text = String::from_utf8_lossy(&body).to_ascii_lowercase();
            assert!(!text.contains("\"token\""), "{path}");
            assert!(!text.contains("access-control-allow-credentials"), "{path}");
            assert!(!text.contains("id=\"root\""), "{path}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admin_routes_stay_off_the_stream_port() {
        let dir = std::env::temp_dir().join(format!("radio-admin-off-{}", uniq()));
        let _ = std::fs::create_dir_all(&dir);
        let (engine, _) = engine_pcm(dir, 4, false, 320_000);
        let handle = spawn("127.0.0.1:0", Arc::clone(&engine), Duration::from_secs(2)).unwrap();
        for path in ["/api/stations", "/api/health", "/api/mounts", "/admin", "/API/live"] {
            let mut s = TcpStream::connect(handle.addr).unwrap();
            s.write_all(format!("GET {path} HTTP/1.0\r\n\r\n").as_bytes()).unwrap();
            let (code, body) = read_http(&mut s);
            assert!(code == 404 || code == 400, "{path} -> {code}");
            let text = String::from_utf8_lossy(&body).to_ascii_lowercase();
            assert!(!text.contains("\"token\""), "{path} leaked an admin payload");
            assert!(!text.contains("fallback_playlist"), "{path} leaked mount config");
        }
    }

    #[test]
    fn admin_routes_absent_and_limits() {
        let dir = std::env::temp_dir().join(format!("radio-sec-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (engine, pass) = engine_pcm(dir, 1, false, 8_000);
        let handle = spawn("127.0.0.1:0", Arc::clone(&engine), Duration::from_secs(2)).unwrap();

        for path in ["/api/health", "/admin/metadata", "/API/stations"] {
            let mut s = TcpStream::connect(handle.addr).unwrap();
            s.write_all(format!("GET {path} HTTP/1.0\r\n\r\n").as_bytes()).unwrap();
            let (code, body) = read_http(&mut s);
            assert!(code == 404 || code == 400, "{path} -> {code}");
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains("\"ok\""));
        }

        let mut first = connect_listener(handle.addr);
        let _ = read_http(&mut first);
        let mut second = connect_listener(handle.addr);
        let (code, _) = read_http(&mut second);
        assert_eq!(code, 503, "second listener should be refused");

        let basic = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "source:nope");
        let mut bad = TcpStream::connect(handle.addr).unwrap();
        bad.write_all(format!("SOURCE /live ICE/1.0\r\nAuthorization: Basic {basic}\r\n\r\n").as_bytes()).unwrap();
        let (code, _) = read_http(&mut bad);
        assert_eq!(code, 401);

        let basic = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("source:{pass}"));
        let mut held = TcpStream::connect(handle.addr).unwrap();
        held.write_all(format!("SOURCE /live ICE/1.0\r\nAuthorization: Basic {basic}\r\nicy-br: 8\r\nContent-Type: audio/L16\r\n\r\n").as_bytes()).unwrap();
        let (code, _) = read_http(&mut held);
        assert_eq!(code, 200);
        let mut other = TcpStream::connect(handle.addr).unwrap();
        other.write_all(format!("PUT /live HTTP/1.1\r\nAuthorization: Basic {basic}\r\nContent-Type: audio/L16\r\n\r\n").as_bytes()).unwrap();
        let (code, _) = read_http(&mut other);
        assert_eq!(code, 403, "second source rejected without takeover");

        // Over the configured bitrate: dump a large burst.
        let burst = vec![1u8; 400_000];
        let _ = held.write_all(&burst);
        // Listener from `first` is still the only allowed listener and must keep reading
        // after the source is dropped for bitrate.
        drop(held);
        first.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 32];
        let n = first.read(&mut buf).expect("listener died after source bitrate drop");
        assert!(n > 0);
    }

    #[test]
    fn passthrough_takeover_keeps_listener() {
        let dir = std::env::temp_dir().join(format!("radio-pass-{}", uniq()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("0123456789abcdef0123456789abcdef");
        std::fs::write(&file, b"AUTO-BYTES-AUTO-BYTES-AUTO-BYTES-").unwrap();
        let opts = EngineOpts {
            sample_rate: 8_000, channels: 2, frame: Duration::from_millis(20),
            fade: Duration::ZERO, meta_int: 16000, max_conns_per_ip: 8,
            media_root: dir.clone(), fast: true,
        };
        let engine = Arc::new(Engine::new(Arc::new(PassthroughFactory), Arc::new(OneFile(file)), opts));
        let hash = auth::hash_with("secret-pass", auth::HashParams::fast()).unwrap();
        engine.upsert(MountSpec {
            id: "m".into(), station_id: "s".into(), station_name: "Night".into(), genre: String::new(),
            path: "/live".into(), source_user: "source".into(), pass_hash: hash.clone(),
            format: "mp3".into(), bitrate: 1_000_000, max_listeners: 4, max_bitrate: 0, allow_takeover: true,
            crossfade_ms: 0, autodj: true, shuffle: false, repeat: crate::engine::RepeatMode::All, jingle_every: 0,
            gain_db: 0.0, sample_rate: 0, channels: 0, buffer_ms: 0, hls_segment_ms: 0,
            encoder: "ffmpeg".into(), relay_url: String::new(),
            jingle_media_id: None, intro_media_id: None,
        });
        let handle = spawn("127.0.0.1:0", Arc::clone(&engine), Duration::from_secs(2)).unwrap();
        let mut listener = TcpStream::connect(handle.addr).unwrap();
        listener.write_all(b"GET /live HTTP/1.0\r\n\r\n").unwrap();
        listener.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut acc = Vec::new();
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) && !acc.windows(9).any(|w| w == b"AUTO-BYTE") {
            let mut buf = [0u8; 256];
            match listener.read(&mut buf) {
                Ok(0) => panic!("eof before autodj"),
                Ok(n) => acc.extend_from_slice(&buf[..n]),
                Err(_) => {}
            }
        }
        assert!(acc.windows(9).any(|w| w == b"AUTO-BYTE"), "missing autodj bytes");

        let basic = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "source:secret-pass");
        let mut src = TcpStream::connect(handle.addr).unwrap();
        src.write_all(format!("SOURCE /live ICE/1.0\r\nAuthorization: Basic {basic}\r\nContent-Type: audio/mpeg\r\n\r\n").as_bytes()).unwrap();
        let (code, _) = read_http(&mut src);
        assert_eq!(code, 200);
        src.write_all(b"LIVE-BYTES-LIVE-BYTES-").unwrap();
        let start = std::time::Instant::now();
        let mut saw = false;
        while start.elapsed() < Duration::from_secs(2) {
            let mut buf = [0u8; 256];
            listener.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            match listener.read(&mut buf) {
                Ok(0) => panic!("listener dropped on takeover"),
                Ok(n) => {
                    acc.extend_from_slice(&buf[..n]);
                    if acc.windows(9).any(|w| w == b"LIVE-BYTE") { saw = true; break; }
                }
                Err(_) => {}
            }
        }
        assert!(saw, "live bytes did not replace autodj");
        drop(src);
        let start = std::time::Instant::now();
        let mark = acc.len();
        while start.elapsed() < Duration::from_secs(2) {
            let mut buf = [0u8; 256];
            match listener.read(&mut buf) {
                Ok(0) => panic!("listener dropped when source disconnected"),
                Ok(n) => {
                    acc.extend_from_slice(&buf[..n]);
                    if acc[mark..].windows(9).any(|w| w == b"AUTO-BYTE") {
                        return;
                    }
                }
                Err(_) => {}
            }
        }
        panic!("autodj did not resume");
    }

    #[test]
    fn proxied_listeners_have_separate_ip_limits() {
        let dir = std::env::temp_dir().join(format!("radio-proxy-{}", uniq()));
        let (engine, _) = engine_pcm(dir, 16, false, 320_000);
        engine.set_trusted(crate::limit::Trusted::parse(&["127.0.0.1".into()]));
        let handle = spawn("127.0.0.1:0", Arc::clone(&engine), Duration::from_secs(2)).unwrap();
        let connect = |ip: &str| {
            let mut socket = TcpStream::connect(handle.addr).unwrap();
            write!(socket, "GET /live HTTP/1.0\r\nX-Forwarded-For: {ip}\r\n\r\n").unwrap();
            let (code, _) = read_http(&mut socket);
            (code, socket)
        };
        let mut listeners = Vec::new();
        for _ in 0..8 {
            let (code, socket) = connect("203.0.113.10");
            assert_eq!(code, 200);
            listeners.push(socket);
        }
        let start = Instant::now();
        while engine.status()[0].listener_rows.len() < 8 {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(10));
        }
        let rows = &engine.status()[0].listener_rows;
        assert!(rows.iter().all(|row| row.ip == "203.0.113.xxx"));
        assert_eq!(connect("198.51.100.1, 203.0.113.10").0, 503);
        assert_eq!(connect("198.51.100.1").0, 200);
        engine.kick("/live", rows[0].id).unwrap();
        assert_eq!(connect("203.0.113.10").0, 200);
        drop(listeners);
        engine.shutdown();
    }

    #[test]
    fn half_open_sockets_do_not_stall_a_listener() {
        let dir = std::env::temp_dir().join(format!("radio-half-{}", uniq()));
        let _ = std::fs::create_dir_all(&dir);
        let (engine, _) = engine_pcm(dir, 8, false, 320_000);
        let handle = spawn("127.0.0.1:0", Arc::clone(&engine), Duration::from_secs(2)).unwrap();
        let mut stalled = Vec::new();
        for _ in 0..200 {
            let sock = TcpStream::connect(handle.addr).unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
            stalled.push(sock);
        }
        let mut listener = connect_listener(handle.addr);
        listener.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 128];
        let n = listener.read(&mut buf).expect("listener stalled behind half-open sockets");
        assert!(n > 0);
        assert!(buf.windows(4).any(|w| w == b"200 ") || buf.windows(12).any(|w| w == b"icy-name: Ni") || n > 16);
        drop(stalled);
        engine.shutdown();
    }

    fn uniq() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
    }
}
