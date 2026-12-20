//! YouTube and Spotify library import.
//!
//! yt-dlp runs on a thread named `source-import`. The audio pump and the
//! desk never wait on it. A proxy, when the owner turns one on, is passed
//! only to that process and to the Spotify title request. A cookies file or
//! a browser name, when the owner sets one, is passed on every yt-dlp call
//! in that job, including a Spotify `ytsearch`. The cookies file is not read
//! here, and its contents never enter a job error.

use crate::auth;
use crate::error::Error;
use crate::media::{self, Kind};
use crate::store::{self, Media, Store};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_ITEMS: usize = 500;
const MAX_URLS: usize = 200;
const LIST_TIMEOUT: Duration = Duration::from_secs(90);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(45);
const TOOL_TIMEOUT: Duration = Duration::from_secs(3);
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const AUDIO_FORMAT: &str = "bestaudio[ext=m4a]/bestaudio[ext=mp4]/bestaudio[ext=mp3]/bestaudio[ext=ogg]/bestaudio[ext=aac]/bestaudio/best";
const YOUTUBE_SIGN_IN: &str = "YouTube asked for a sign-in. Set a cookies file.";
const COOKIES_MISSING: &str = "The YouTube cookies file is missing.";
const COOKIES_NOT_FILE: &str = "The YouTube cookies path is not a file.";

/// Where an outbound connection is allowed to pick up the import proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetKind {
    YtDlp,
    Spotify,
    Relay,
    Hls,
    Icecast,
    TeamSpeak,
}

impl NetKind {
    pub fn uses_import_proxy(self) -> bool {
        matches!(self, NetKind::YtDlp | NetKind::Spotify)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyMode {
    Off,
    Http,
    Https,
    Socks5,
}

impl ProxyMode {
    fn parse(raw: &str) -> Result<Self, Error> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "" => Ok(ProxyMode::Off),
            "http" => Ok(ProxyMode::Http),
            "https" => Ok(ProxyMode::Https),
            "socks5" => Ok(ProxyMode::Socks5),
            _ => Err(Error::Invalid("proxy must be off, http, https, or socks5".into())),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            ProxyMode::Off => "off",
            ProxyMode::Http => "http",
            ProxyMode::Https => "https",
            ProxyMode::Socks5 => "socks5",
        }
    }

    fn scheme(self) -> Option<&'static str> {
        match self {
            ProxyMode::Off => None,
            ProxyMode::Http => Some("http"),
            ProxyMode::Https => Some("https"),
            ProxyMode::Socks5 => Some("socks5"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Proxy {
    pub mode: ProxyMode,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl Default for Proxy {
    fn default() -> Self {
        Self { mode: ProxyMode::Off, host: String::new(), port: 0, username: String::new(), password: String::new() }
    }
}

impl Proxy {
    pub fn enabled(&self) -> bool {
        self.mode != ProxyMode::Off
    }

    pub fn socket(&self) -> Option<(String, u16)> {
        if self.enabled() && !self.host.is_empty() && self.port > 0 {
            Some((self.host.clone(), self.port))
        } else {
            None
        }
    }

    /// URL passed as one yt-dlp argument. Empty when the proxy is off.
    pub fn proxy_url(&self) -> Option<String> {
        let scheme = self.mode.scheme()?;
        let (host, port) = self.socket()?;
        if self.username.is_empty() && self.password.is_empty() {
            return Some(format!("{scheme}://{host}:{port}"));
        }
        Some(format!(
            "{scheme}://{}:{}@{host}:{port}",
            percent(&self.username),
            percent(&self.password)
        ))
    }

    pub fn password_set(&self) -> bool {
        !self.password.is_empty()
    }

    /// Audit and error text. The password is not included.
    pub fn audit_detail(&self, ytdlp_path: &str) -> String {
        format!(
            "proxy={} host={} port={} password_set={} ytdlp={}",
            self.mode.as_str(),
            self.host,
            self.port,
            self.password_set(),
            ytdlp_path
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Browser {
    Chrome,
    Edge,
    Firefox,
    Brave,
}

impl Browser {
    fn parse(raw: &str) -> Result<Option<Self>, Error> {
        let name = raw.trim();
        if name.is_empty() {
            return Ok(None);
        }
        Self::known(name).map(Some).ok_or_else(|| Error::Invalid("browser must be chrome, edge, firefox, or brave".into()))
    }

    fn parse_stored(raw: &str) -> Option<Self> {
        Self::known(raw.trim())
    }

    fn known(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "chrome" => Some(Browser::Chrome),
            "edge" => Some(Browser::Edge),
            "firefox" => Some(Browser::Firefox),
            "brave" => Some(Browser::Brave),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Browser::Chrome => "chrome",
            Browser::Edge => "edge",
            Browser::Firefox => "firefox",
            Browser::Brave => "brave",
        }
    }
}

/// Cookies passed to yt-dlp. The file path is an argument, never shell text.
/// The file contents are not stored here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct YtCookies {
    pub file: String,
    pub browser: Option<Browser>,
}

impl YtCookies {
    fn push(&self, args: &mut Vec<String>) {
        if !self.file.is_empty() {
            args.push("--cookies".into());
            args.push(self.file.clone());
            return;
        }
        if let Some(browser) = self.browser {
            args.push("--cookies-from-browser".into());
            args.push(browser.as_str().into());
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub ytdlp_path: String,
    pub proxy: Proxy,
    pub cookies_file: String,
    pub cookies_browser: Option<Browser>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ytdlp_path: "yt-dlp".into(),
            proxy: Proxy::default(),
            cookies_file: String::new(),
            cookies_browser: None,
        }
    }
}

impl Settings {
    pub fn public_json(&self, ytdlp_found: bool) -> Value {
        json!({
            "ytdlp_path": self.ytdlp_path,
            "ytdlp_found": ytdlp_found,
            "cookies_file_set": !self.cookies_file.is_empty(),
            "cookies_browser": self.cookies_browser.map(Browser::as_str).unwrap_or(""),
            "proxy": {
                "mode": self.proxy.mode.as_str(),
                "host": self.proxy.host,
                "port": self.proxy.port,
                "username": self.proxy.username,
                "password_set": self.proxy.password_set(),
            }
        })
    }

    fn yt_cookies(&self) -> YtCookies {
        YtCookies { file: self.cookies_file.clone(), browser: self.cookies_browser }
    }

    fn audit_detail(&self) -> String {
        format!(
            "{} cookies_file_set={} browser={}",
            self.proxy.audit_detail(&self.ytdlp_path),
            !self.cookies_file.is_empty(),
            self.cookies_browser.map(Browser::as_str).unwrap_or("")
        )
    }
}

pub fn load_settings(store: &Store) -> Result<Settings, Error> {
    let mut settings = Settings::default();
    if let Some(path) = store.setting(KEY_PATH)? {
        if !path.trim().is_empty() {
            settings.ytdlp_path = clean_tool_path(&path)?;
        }
    }
    if let Some(mode) = store.setting(KEY_MODE)? {
        settings.proxy.mode = ProxyMode::parse(&mode)?;
    }
    if let Some(host) = store.setting(KEY_HOST)? {
        settings.proxy.host = clean_host(&host, true)?;
    }
    if let Some(port) = store.setting(KEY_PORT)? {
        settings.proxy.port = port.parse().unwrap_or(0);
    }
    if let Some(user) = store.setting(KEY_USER)? {
        settings.proxy.username = clean_field(&user)?;
    }
    if let Some(pass) = store.setting(KEY_PASS)? {
        settings.proxy.password = clean_field(&pass)?;
    }
    if let Some(path) = store.setting(KEY_COOKIES)? {
        if !path.trim().is_empty() {
            settings.cookies_file = clean_cookies_path(&path)?;
        }
    }
    if let Some(browser) = store.setting(KEY_BROWSER)? {
        settings.cookies_browser = Browser::parse_stored(&browser);
    }
    Ok(settings)
}

pub fn update_settings(store: &Store, body: &Value) -> Result<(Value, String), Error> {
    let mut settings = load_settings(store)?;
    if let Some(path) = body.get("ytdlp_path").and_then(|v| v.as_str()) {
        settings.ytdlp_path = clean_tool_path(path)?;
    }
    if let Some(proxy) = body.get("proxy").filter(|v| v.is_object()) {
        if let Some(mode) = proxy.get("mode").and_then(|v| v.as_str()) {
            settings.proxy.mode = ProxyMode::parse(mode)?;
        }
        if let Some(host) = proxy.get("host").and_then(|v| v.as_str()) {
            settings.proxy.host = clean_host(host, true)?;
        }
        if proxy.get("port").is_some() {
            settings.proxy.port = json_port(proxy.get("port"))?;
        }
        if let Some(user) = proxy.get("username").and_then(|v| v.as_str()) {
            settings.proxy.username = clean_field(user)?;
        }
        let clear = proxy.get("clear_password").and_then(|v| v.as_bool()).unwrap_or(false);
        if clear {
            settings.proxy.password.clear();
        } else if let Some(pass) = proxy.get("password").and_then(|v| v.as_str()) {
            if !pass.is_empty() {
                settings.proxy.password = clean_field(pass)?;
            }
        }
        if settings.proxy.enabled() && settings.proxy.socket().is_none() {
            return Err(Error::Invalid("proxy host and port are required".into()));
        }
    }
    if body.get("clear_cookies_file").and_then(|v| v.as_bool()).unwrap_or(false) {
        settings.cookies_file.clear();
    } else if let Some(path) = body.get("cookies_file").and_then(|v| v.as_str()) {
        if !path.trim().is_empty() {
            settings.cookies_file = clean_cookies_path(path)?;
        }
    }
    if let Some(browser) = body.get("cookies_browser").and_then(|v| v.as_str()) {
        settings.cookies_browser = Browser::parse(browser)?;
    }
    store.set_setting(KEY_PATH, &settings.ytdlp_path)?;
    store.set_setting(KEY_MODE, settings.proxy.mode.as_str())?;
    store.set_setting(KEY_HOST, &settings.proxy.host)?;
    store.set_setting(KEY_PORT, &settings.proxy.port.to_string())?;
    store.set_setting(KEY_USER, &settings.proxy.username)?;
    store.set_setting(KEY_PASS, &settings.proxy.password)?;
    store.set_setting(KEY_COOKIES, &settings.cookies_file)?;
    store.set_setting(KEY_BROWSER, settings.cookies_browser.map(Browser::as_str).unwrap_or(""))?;
    let detail = settings.audit_detail();
    Ok((settings.public_json(false), detail))
}

const KEY_PATH: &str = "sources.ytdlp_path";
const KEY_MODE: &str = "sources.proxy.mode";
const KEY_HOST: &str = "sources.proxy.host";
const KEY_PORT: &str = "sources.proxy.port";
const KEY_USER: &str = "sources.proxy.user";
const KEY_PASS: &str = "sources.proxy.pass";
const KEY_COOKIES: &str = "sources.cookies_file";
const KEY_BROWSER: &str = "sources.cookies_browser";

/// Host a socket should dial. Non-import kinds ignore `proxy`.
pub fn connect_host(kind: NetKind, dest_host: &str, dest_port: u16, proxy: &Proxy) -> (String, u16) {
    if kind.uses_import_proxy() {
        if let Some((host, port)) = proxy.socket() {
            return (host, port);
        }
    }
    (dest_host.to_string(), dest_port)
}

/// Request bytes for relay, HLS, Icecast, and TeamSpeak. The proxy is not written.
pub fn non_import_request(kind: NetKind, url: &str, proxy: &Proxy) -> Result<String, Error> {
    if kind.uses_import_proxy() {
        return Err(Error::Invalid("import requests are separate".into()));
    }
    let _ = proxy.password.as_str();
    let _ = proxy.host.as_str();
    match kind {
        NetKind::Relay => crate::relay::request_bytes(url),
        NetKind::Hls | NetKind::Icecast | NetKind::TeamSpeak => direct_request(url),
        NetKind::YtDlp | NetKind::Spotify => unreachable!("import kinds are rejected above"),
    }
}

fn direct_request(url: &str) -> Result<String, Error> {
    let http = split_http(url)?;
    Ok(format!(
        "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: navad\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        http.path, http.host
    ))
}

/// CONNECT line actually written when Spotify metadata uses an HTTP(S) proxy.
pub fn http_connect_request(proxy: &Proxy, host: &str, port: u16) -> String {
    let mut req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if !proxy.username.is_empty() || !proxy.password.is_empty() {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", proxy.username, proxy.password));
        req.push_str("Proxy-Authorization: Basic ");
        req.push_str(&token);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    req
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpotKind {
    Track,
    Album,
    Playlist,
}

impl SpotKind {
    fn as_str(&self) -> &'static str {
        match self {
            SpotKind::Track => "track",
            SpotKind::Album => "album",
            SpotKind::Playlist => "playlist",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Classified {
    YouTube { page: String, playlist: bool },
    SoundCloud { page: String, playlist: bool },
    Spotify { kind: SpotKind, id: String },
}

impl Classified {
    fn is_playlist(&self) -> bool {
        match self {
            Classified::YouTube { playlist, .. } | Classified::SoundCloud { playlist, .. } => *playlist,
            Classified::Spotify { kind, .. } => !matches!(kind, SpotKind::Track),
        }
    }

    fn family_name(&self) -> &'static str {
        match self {
            Classified::YouTube { .. } => "youtube",
            Classified::SoundCloud { .. } => "soundcloud",
            Classified::Spotify { .. } => "spotify",
        }
    }
}

/// One URL per line. A playlist or set link stays one line and expands later.
pub fn parse_import_urls(text: &str) -> Result<Vec<String>, Error> {
    let lines: Vec<String> = text.lines().map(|line| line.trim().to_string()).filter(|line| !line.is_empty()).collect();
    if lines.is_empty() {
        return Err(Error::Invalid("url required".into()));
    }
    if lines.len() > MAX_URLS {
        return Err(Error::Invalid(format!("at most {MAX_URLS} URLs")));
    }
    for (index, line) in lines.iter().enumerate() {
        classify(line).map_err(|err| Error::Invalid(format!("line {}: {err}", index + 1)))?;
    }
    Ok(lines)
}

pub fn classify(raw: &str) -> Result<Classified, Error> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(Error::Invalid("url required".into()));
    }
    if raw.to_ascii_lowercase().starts_with("file:") {
        return Err(Error::Invalid("file URLs are not allowed".into()));
    }
    let url = split_http(raw)?;
    if is_youtube_host(&url.host) {
        return classify_youtube(&url);
    }
    if is_soundcloud_host(&url.host) {
        return classify_soundcloud(&url);
    }
    if url.host == "open.spotify.com" {
        return classify_spotify(&url);
    }
    Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()))
}

/// Next hop after a redirect. A different family, a file URL, or any other host is refused.
pub fn redirect_stays(current: &str, location: &str) -> Result<String, Error> {
    let location = location.trim();
    if location.to_ascii_lowercase().starts_with("file:") {
        return Err(Error::Invalid("file URLs are not allowed".into()));
    }
    let next = if location.to_ascii_lowercase().starts_with("http://") || location.to_ascii_lowercase().starts_with("https://") {
        location.to_string()
    } else if let Some(path) = location.strip_prefix('/') {
        if path.starts_with('/') {
            return Err(Error::Invalid("that URL redirects off YouTube, SoundCloud, or Spotify".into()));
        }
        let base = split_http(current).map_err(|_| Error::Invalid("that URL redirects off YouTube, SoundCloud, or Spotify".into()))?;
        format!("https://{}/{}", base.host, path)
    } else {
        return Err(Error::Invalid("that URL redirects off YouTube, SoundCloud, or Spotify".into()));
    };
    let cur = split_http(current).map_err(|_| Error::Invalid("that URL redirects off YouTube, SoundCloud, or Spotify".into()))?;
    let nxt = match split_http(&next) {
        Ok(url) => url,
        Err(Error::Invalid(msg)) if msg == "file URLs are not allowed" => return Err(Error::Invalid(msg)),
        Err(_) => return Err(Error::Invalid("that URL redirects off YouTube, SoundCloud, or Spotify".into())),
    };
    if host_family(&cur.host) != host_family(&nxt.host) || host_family(&cur.host).is_none() {
        return Err(Error::Invalid("that URL redirects off YouTube, SoundCloud, or Spotify".into()));
    }
    Ok(format!("https://{}{}", nxt.host, nxt.path))
}

#[derive(Clone, Debug)]
struct HttpUrl {
    host: String,
    path: String,
}

fn split_http(raw: &str) -> Result<HttpUrl, Error> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 2048 || raw.chars().any(|c| c.is_control() || c == ' ' || c == '\\') {
        return Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()));
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("file:") {
        return Err(Error::Invalid("file URLs are not allowed".into()));
    }
    let rest = if let Some(rest) = strip_prefix(raw, &lower, "https://") {
        rest
    } else if let Some(rest) = strip_prefix(raw, &lower, "http://") {
        rest
    } else {
        return Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()));
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    if rest.is_empty() || rest.contains('@') {
        return Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()));
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".into()),
    };
    if authority.is_empty() || authority.starts_with('[') {
        return Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|c| c.is_ascii_digit()) && !host.contains(':') => {
            let port: u16 = port.parse().map_err(|_| Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()))?;
            if port != 80 && port != 443 {
                return Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()));
            }
            (host, Some(port))
        }
        _ => (authority, None),
    };
    let _ = port;
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if !valid_hostname(&host) {
        return Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()));
    }
    Ok(HttpUrl { host, path })
}

fn strip_prefix<'a>(raw: &'a str, lower: &str, prefix: &str) -> Option<&'a str> {
    if lower.starts_with(prefix) { Some(&raw[prefix.len()..]) } else { None }
}

fn valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.is_ascii()
        && host.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
        && !host.starts_with('-')
        && !host.contains("..")
        && host.parse::<std::net::IpAddr>().is_err()
}

fn is_youtube_host(host: &str) -> bool {
    matches!(host, "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be" | "www.youtu.be")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    YouTube,
    SoundCloud,
    Spotify,
}

fn host_family(host: &str) -> Option<Family> {
    if host == "open.spotify.com" {
        Some(Family::Spotify)
    } else if is_soundcloud_host(host) {
        Some(Family::SoundCloud)
    } else if is_youtube_host(host) {
        Some(Family::YouTube)
    } else {
        None
    }
}

fn is_soundcloud_host(host: &str) -> bool {
    matches!(host, "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com")
}

fn classify_soundcloud(url: &HttpUrl) -> Result<Classified, Error> {
    let path_only = url.path.split('?').next().unwrap_or("/");
    if path_only.split('/').any(|seg| seg == "..") {
        return Err(Error::Invalid("not a SoundCloud track or set URL".into()));
    }
    let segs: Vec<&str> = path_only.split('/').filter(|s| !s.is_empty()).collect();
    let (page, playlist) = match segs.as_slice() {
        [user, "sets", set] if is_soundcloud_slug(user) && is_soundcloud_slug(set) => {
            (format!("https://soundcloud.com/{user}/sets/{set}"), true)
        }
        [user, track]
            if is_soundcloud_slug(user)
                && is_soundcloud_slug(track)
                && !is_soundcloud_reserved(user)
                && !is_soundcloud_reserved(track) =>
        {
            (format!("https://soundcloud.com/{user}/{track}"), false)
        }
        _ => return Err(Error::Invalid("not a SoundCloud track or set URL".into())),
    };
    Ok(Classified::SoundCloud { page, playlist })
}

fn is_soundcloud_slug(seg: &str) -> bool {
    (1..=200).contains(&seg.len())
        && seg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
        && seg != "."
        && !seg.starts_with('.')
}

fn is_soundcloud_reserved(seg: &str) -> bool {
    matches!(
        seg,
        "discover" | "search" | "you" | "stream" | "upload" | "messages" | "settings"
            | "pages" | "tags" | "groups" | "stations" | "charts" | "feed" | "popular"
            | "explore" | "likes" | "reposts" | "albums" | "tracks" | "comments"
            | "popular-tracks" | "followers" | "following" | "sets"
    )
}

fn classify_youtube(url: &HttpUrl) -> Result<Classified, Error> {
    let path_only = url.path.split('?').next().unwrap_or("/");
    if path_only.split('/').any(|seg| seg == "..") {
        return Err(Error::Invalid("only YouTube, SoundCloud, and Spotify URLs are allowed".into()));
    }
    let list = query_one(&url.path, "list").filter(|id| is_list_id(id) && !id.starts_with("RD"));
    if url.host == "youtu.be" || url.host == "www.youtu.be" {
        let id = path_only.trim_matches('/');
        if id.contains('/') || !is_video_id(id) {
            return Err(Error::Invalid("not a YouTube video or playlist URL".into()));
        }
        if let Some(list) = list {
            return Ok(Classified::YouTube { page: format!("https://www.youtube.com/playlist?list={list}"), playlist: true });
        }
        return Ok(Classified::YouTube { page: format!("https://www.youtube.com/watch?v={id}"), playlist: false });
    }
    let music = url.host == "music.youtube.com";
    let segs: Vec<&str> = path_only.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["playlist"] => {
            let list = list.ok_or_else(|| Error::Invalid("not a YouTube video or playlist URL".into()))?;
            let host = if music { "music.youtube.com" } else { "www.youtube.com" };
            Ok(Classified::YouTube { page: format!("https://{host}/playlist?list={list}"), playlist: true })
        }
        ["watch"] => {
            if let Some(list) = list {
                let host = if music { "music.youtube.com" } else { "www.youtube.com" };
                return Ok(Classified::YouTube { page: format!("https://{host}/playlist?list={list}"), playlist: true });
            }
            let id = query_one(&url.path, "v").filter(|id| is_video_id(id)).ok_or_else(|| Error::Invalid("not a YouTube video or playlist URL".into()))?;
            Ok(Classified::YouTube { page: format!("https://www.youtube.com/watch?v={id}"), playlist: false })
        }
        ["shorts", id] | ["embed", id] | ["live", id] | ["v", id] if is_video_id(id) => {
            if let Some(list) = list {
                return Ok(Classified::YouTube { page: format!("https://www.youtube.com/playlist?list={list}"), playlist: true });
            }
            Ok(Classified::YouTube { page: format!("https://www.youtube.com/watch?v={id}"), playlist: false })
        }
        ["browse", id] if music && is_browse_id(id) => {
            Ok(Classified::YouTube { page: format!("https://music.youtube.com/browse/{id}"), playlist: true })
        }
        _ => Err(Error::Invalid("not a YouTube video or playlist URL".into())),
    }
}

fn classify_spotify(url: &HttpUrl) -> Result<Classified, Error> {
    let path_only = url.path.split('?').next().unwrap_or("/");
    let segs: Vec<&str> = path_only.split('/').filter(|s| !s.is_empty()).collect();
    let mut i = 0;
    if segs.get(i).copied() == Some("embed") {
        i += 1;
    }
    if segs.get(i).is_some_and(|s| s.starts_with("intl-")) {
        i += 1;
    }
    let kind = match segs.get(i).copied() {
        Some("track") => SpotKind::Track,
        Some("album") => SpotKind::Album,
        Some("playlist") => SpotKind::Playlist,
        _ => return Err(Error::Invalid("only a Spotify track, album, or playlist URL is allowed".into())),
    };
    let id = segs.get(i + 1).copied().unwrap_or("");
    if segs.len() != i + 2 || !is_spotify_id(id) {
        return Err(Error::Invalid("only a Spotify track, album, or playlist URL is allowed".into()));
    }
    Ok(Classified::Spotify { kind, id: id.to_string() })
}

fn is_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn is_list_id(id: &str) -> bool {
    (10..=80).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn is_browse_id(id: &str) -> bool {
    (8..=80).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn is_spotify_id(id: &str) -> bool {
    (10..=40).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric())
}

fn query_one(path: &str, key: &str) -> Option<String> {
    let query = path.split_once('?')?.1;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Program plus argument vector. `command` never invokes a shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Argv {
    pub program: String,
    pub args: Vec<String>,
}

impl Argv {
    pub fn command(&self) -> Command {
        // An empty path and the default name look beside this executable, then on PATH.
        // A path the owner set is passed through unchanged.
        let program = crate::toolpath::resolve(&self.program, "yt-dlp");
        let mut cmd = Command::new(&program);
        cmd.args(&self.args);
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "NO_PROXY", "no_proxy"] {
            cmd.env_remove(key);
        }
        cmd
    }
}

fn base_args(proxy: Option<&Proxy>, cookies: &YtCookies) -> Vec<String> {
    let mut args = vec![
        "--ignore-config".into(),
        "--no-warnings".into(),
        "--no-progress".into(),
        "--no-cache-dir".into(),
        "--socket-timeout".into(),
        "15".into(),
        "--retries".into(),
        "1".into(),
        "--fragment-retries".into(),
        "1".into(),
    ];
    if let Some(url) = proxy.and_then(|p| p.proxy_url()) {
        args.push("--proxy".into());
        args.push(url);
    }
    cookies.push(&mut args);
    args
}

pub fn list_argv(program: &str, url: &str, proxy: Option<&Proxy>, cookies: &YtCookies) -> Argv {
    let mut args = base_args(proxy, cookies);
    args.extend([
        "--flat-playlist".into(),
        "--dump-single-json".into(),
        "--skip-download".into(),
        "--".into(),
        url.to_string(),
    ]);
    Argv { program: program.to_string(), args }
}

pub fn download_argv(program: &str, url: &str, output: &str, max_bytes: u64, proxy: Option<&Proxy>, cookies: &YtCookies) -> Argv {
    let mut args = base_args(proxy, cookies);
    args.extend([
        "--no-playlist".into(),
        "--no-mtime".into(),
        "--no-write-thumbnail".into(),
        "--restrict-filenames".into(),
        "-f".into(),
        AUDIO_FORMAT.into(),
        "--max-filesize".into(),
        max_bytes.to_string(),
        "-o".into(),
        output.to_string(),
        "--".into(),
        url.to_string(),
    ]);
    Argv { program: program.to_string(), args }
}

pub fn search_query(artist: &str, title: &str) -> String {
    format!("ytsearch5:{}", title_query(artist, title))
}

pub fn soundcloud_search_query(artist: &str, title: &str) -> String {
    format!("scsearch5:{}", title_query(artist, title))
}

fn title_query(artist: &str, title: &str) -> String {
    let artist = clean_query(artist);
    let title = clean_query(title);
    if artist.is_empty() { title } else { format!("{artist} {title}") }
}

pub fn search_argv(program: &str, query: &str, proxy: Option<&Proxy>, cookies: &YtCookies) -> Argv {
    list_argv(program, query, proxy, cookies)
}

fn clean_query(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !matches!(*c, '"' | '\\' | '$' | '`' | ';' | '|' | '&' | '<' | '>' | '!'))
        .take(120)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Debug)]
struct YtItem {
    id: String,
    title: String,
    channel: String,
    page: String,
}

pub fn accept_match(title: &str, artist: &str, candidate_title: &str, candidate_channel: &str) -> bool {
    let want = norm(title);
    if want.chars().count() < 2 {
        return false;
    }
    let got = norm(candidate_title);
    let title_ok = got.contains(&want) || (want.contains(&got) && got.chars().count() >= 4);
    if !title_ok {
        return false;
    }
    let artist = norm(artist);
    if artist.is_empty() || artist == "various artists" || artist == "unknown" {
        return true;
    }
    let hay = format!("{got} {}", norm(candidate_channel));
    if hay.contains(&artist) {
        return true;
    }
    artist.split_whitespace().any(|word| word.chars().count() >= 3 && hay.contains(word))
}

fn pick_candidate(entries: &[YtItem], title: &str, artist: &str) -> Option<String> {
    entries.iter().find(|e| is_video_id(&e.id) && accept_match(title, artist, &e.title, &e.channel)).map(|e| e.id.clone())
}

fn pick_soundcloud(entries: &[YtItem], title: &str, artist: &str) -> Option<String> {
    entries.iter().find_map(|entry| {
        let page = soundcloud_track_url(&entry.page)?;
        if accept_match(title, artist, &entry.title, &entry.channel) {
            Some(page)
        } else {
            None
        }
    })
}

fn norm(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::new();
    let mut space = false;
    for c in lower.chars() {
        if c.is_alphanumeric() {
            out.push(c);
            space = false;
        } else if !space && !out.is_empty() {
            out.push(' ');
            space = true;
        }
    }
    out.trim().to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpotTrack {
    pub title: String,
    pub artist: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpotDoc {
    pub name: String,
    pub tracks: Vec<SpotTrack>,
}

pub fn parse_spotify_body(body: &str) -> Result<SpotDoc, Error> {
    let json_text = json_slice(body)?;
    let value: Value = serde_json::from_str(json_text).map_err(|_| Error::Invalid("Spotify did not return public track names".into()))?;
    from_spotify_json(&value).ok_or_else(|| Error::Invalid("Spotify did not return public track names".into()))
}

fn json_slice(body: &str) -> Result<&str, Error> {
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(trimmed.trim());
    }
    let marker = "id=\"__NEXT_DATA__\"";
    let i = body.find(marker).ok_or_else(|| Error::Invalid("Spotify did not return public track names".into()))?;
    let after = &body[i..];
    let start = after.find('>').ok_or_else(|| Error::Invalid("Spotify did not return public track names".into()))? + 1;
    let rest = &after[start..];
    let end = rest.find("</script>").ok_or_else(|| Error::Invalid("Spotify did not return public track names".into()))?;
    Ok(rest[..end].trim())
}

fn from_spotify_json(v: &Value) -> Option<SpotDoc> {
    if let Some(entity) = find_object(v, "entity") {
        if let Some(list) = entity.get("trackList").and_then(|x| x.as_array()) {
            let tracks: Vec<SpotTrack> = list.iter().filter_map(embed_track).collect();
            if !tracks.is_empty() {
                let name = entity.get("name").and_then(|n| n.as_str()).unwrap_or("").trim().to_string();
                return Some(SpotDoc { name, tracks });
            }
        }
        if let Some(track) = embed_track(entity) {
            let name = track.title.clone();
            return Some(SpotDoc { name, tracks: vec![track] });
        }
    }
    if v.get("provider_name").and_then(|p| p.as_str()) == Some("Spotify") {
        let title = v.get("title")?.as_str()?.trim();
        if title.is_empty() {
            return None;
        }
        let artist = v.get("author_name").and_then(|a| a.as_str()).unwrap_or("").trim().to_string();
        return Some(SpotDoc { name: title.to_string(), tracks: vec![SpotTrack { title: title.to_string(), artist }] });
    }
    None
}

fn find_object<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(map) => {
            if let Some(found) = map.get(key).filter(|child| child.is_object()) {
                return Some(found);
            }
            for child in map.values() {
                if let Some(found) = find_object(child, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = find_object(child, key) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn embed_track(v: &Value) -> Option<SpotTrack> {
    if v.get("trackList").is_some() {
        return None;
    }
    let title = v.get("title").and_then(|t| t.as_str()).or_else(|| v.get("name").and_then(|t| t.as_str()))?.trim();
    if title.is_empty() {
        return None;
    }
    let artist = if let Some(sub) = v.get("subtitle").and_then(|s| s.as_str()) {
        sub.trim().to_string()
    } else if let Some(arr) = v.get("artists").and_then(|a| a.as_array()) {
        arr.iter().filter_map(|a| a.get("name").and_then(|n| n.as_str()).map(str::trim)).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
    } else {
        String::new()
    };
    Some(SpotTrack { title: title.to_string(), artist })
}

/// A yt-dlp invocation. The program and each argument stay separate.
pub fn ytdlp_found(path: &str) -> bool {
    if clean_tool_path(path).is_err() {
        return false;
    }
    let argv = Argv { program: path.to_string(), args: vec!["--version".into()] };
    match run_argv(&argv, TOOL_TIMEOUT, 4096) {
        Ok((code, _, _)) => code == 0,
        Err(_) => false,
    }
}

fn run_argv(argv: &Argv, timeout: Duration, cap: usize) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    let mut child = argv.command().stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|err| format!("yt-dlp was not found: {err}"))?;
    let stdout = child.stdout.take().ok_or_else(|| "yt-dlp stdout missing".to_string())?;
    let stderr = child.stderr.take().ok_or_else(|| "yt-dlp stderr missing".to_string())?;
    let out_h = thread::spawn(move || drain(stdout, cap));
    let err_h = thread::spawn(move || drain(stderr, 64 * 1024));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_h.join();
                let _ = err_h.join();
                return Err("yt-dlp timed out".into());
            }
            Ok(None) => thread::sleep(Duration::from_millis(40)),
            Err(err) => return Err(err.to_string()),
        }
    };
    let (out, overflow) = out_h.join().unwrap_or_else(|_| (Vec::new(), false));
    let (err, _) = err_h.join().unwrap_or_else(|_| (Vec::new(), false));
    if overflow {
        return Err("playlist listing is too large".into());
    }
    Ok((status.code().unwrap_or(1), out, err))
}

fn drain(mut reader: impl Read, cap: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut overflow = false;
    loop {
        match reader.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let room = cap - buf.len();
                    buf.extend_from_slice(&tmp[..n.min(room)]);
                }
                if n > 0 && buf.len() >= cap {
                    overflow = true;
                }
            }
        }
    }
    (buf, overflow)
}

pub fn keep_audio(store: &Store, media_root: &Path, station_id: &str, station_user: &str, max_upload: u64, bytes: &[u8], title: &str, artist: &str) -> Result<String, Error> {
    if bytes.is_empty() {
        return Err(Error::Invalid("empty download".into()));
    }
    if bytes.len() as u64 > max_upload {
        return Err(Error::TooLarge);
    }
    let kind: Kind = media::probe(bytes).map_err(|_| Error::Invalid("downloaded audio is not a library format".into()))?;
    store.allow_track(station_user, bytes.len() as i64, 1)?;
    let id = auth::new_id();
    std::fs::create_dir_all(media_root)?;
    let path = media::media_path(media_root, &id)?;
    if std::fs::write(&path, bytes).is_err() {
        return Err(Error::Invalid("could not store the download".into()));
    }
    let title = clip_text(title, 180);
    let artist = clip_text(artist, 180);
    let filename = media::display_name(&format!("{}.{}", if title.is_empty() { "track" } else { title.as_str() }, kind.ext));
    let row = Media {
        id: id.clone(),
        station_id: station_id.into(),
        filename,
        mime: kind.mime.into(),
        bytes: bytes.len() as i64,
        title: if title.is_empty() { "track".into() } else { title },
        artist,
        created_at: store::now_ms(),
    };
    if let Err(err) = store.create_media(&row) {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(id)
}

fn clip_text(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect::<String>().trim().to_string()
}

struct Item {
    title: String,
    artist: String,
    status: String,
    error: String,
    media_id: String,
    /// Which download worked: `youtube` or `soundcloud`. Empty until then.
    from: String,
}

struct Job {
    id: String,
    user_id: String,
    station_id: String,
    url: String,
    source: String,
    status: String,
    current: String,
    error: String,
    note: String,
    playlist_id: String,
    playlist_name: String,
    items: Vec<Item>,
}

fn job_json(job: &Job) -> Value {
    let done = job.items.iter().filter(|item| matches!(item.status.as_str(), "ok" | "error" | "skipped")).count();
    json!({
        "id": job.id,
        "station_id": job.station_id,
        "url": job.url,
        "source": job.source,
        "status": job.status,
        "total": job.items.len(),
        "done": done,
        "current": job.current,
        "error": job.error,
        "note": job.note,
        "playlist_id": job.playlist_id,
        "playlist_name": job.playlist_name,
        "items": job.items.iter().map(|item| json!({
            "title": item.title,
            "artist": item.artist,
            "status": item.status,
            "error": item.error,
            "media_id": item.media_id,
            "from": item.from,
        })).collect::<Vec<_>>(),
    })
}

struct Probe {
    path: String,
    found: bool,
    at: Instant,
}

struct HubInner {
    jobs: HashMap<String, Job>,
    order: VecDeque<String>,
    probe: Option<Probe>,
}

pub struct Hub {
    inner: Mutex<HubInner>,
}

impl Hub {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new(HubInner { jobs: HashMap::new(), order: VecDeque::new(), probe: None }) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubInner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn ytdlp_found(&self, path: &str) -> bool {
        {
            let guard = self.lock();
            if let Some(probe) = &guard.probe {
                if probe.path == path && probe.at.elapsed() < Duration::from_secs(30) {
                    return probe.found;
                }
            }
        }
        let found = ytdlp_found(path);
        let mut guard = self.lock();
        guard.probe = Some(Probe { path: path.to_string(), found, at: Instant::now() });
        found
    }

    pub fn list_for(&self, user_id: &str) -> Vec<Value> {
        let guard = self.lock();
        guard.order.iter().rev().filter_map(|id| {
            let job = guard.jobs.get(id)?;
            if job.user_id != user_id {
                return None;
            }
            Some(job_json(job))
        }).collect()
    }

    pub fn get_for(&self, user_id: &str, id: &str) -> Option<Value> {
        let guard = self.lock();
        let job = guard.jobs.get(id)?;
        if job.user_id != user_id {
            return None;
        }
        Some(job_json(job))
    }

    pub fn begin(self: &Arc<Self>, req: Begin) -> Result<Value, Error> {
        if req.urls.is_empty() {
            return Err(Error::Invalid("url required".into()));
        }
        let mut family = String::new();
        for url in &req.urls {
            let name = classify(url)?.family_name();
            if family.is_empty() {
                family = name.to_string();
            } else if family != name {
                family = "mixed".into();
            }
        }
        let settings = load_settings(&req.store)?;
        if !self.ytdlp_found(&settings.ytdlp_path) {
            return Err(Error::Invalid("yt-dlp was not found".into()));
        }
        if settings.proxy.enabled() && settings.proxy.socket().is_none() {
            return Err(Error::Invalid("proxy host and port are required".into()));
        }
        // A stat on the request path. The audio pump does not wait on it, and the file is not read.
        cookies_file_ready(&settings.cookies_file)?;
        let id = auth::new_id();
        let source = family;
        let shown = if req.urls.len() == 1 { req.urls[0].clone() } else { format!("{} URLs", req.urls.len()) };
        let job = Job {
            id: id.clone(),
            user_id: req.actor_id.clone(),
            station_id: req.station_id.clone(),
            url: shown,
            source,
            status: "running".into(),
            current: String::new(),
            error: String::new(),
            note: String::new(),
            playlist_id: req.playlist_id.clone(),
            playlist_name: req.playlist_name.clone(),
            items: Vec::new(),
        };
        {
            let mut guard = self.lock();
            guard.order.push_back(id.clone());
            guard.jobs.insert(id.clone(), job);
            trim_jobs(&mut guard, &req.actor_id);
        }
        let hub = Arc::clone(self);
        let job_id = id.clone();
        let actor_id = req.actor_id.clone();
        thread::Builder::new().name("source-import".into()).spawn(move || {
            if let Err(err) = import_job(&hub, &job_id, req, settings) {
                hub.fail(&job_id, &err);
            }
        }).map_err(|_| Error::Other("could not start import".into()))?;
        self.get_for(&actor_id, &id).ok_or_else(|| Error::Other("could not start import".into()))
    }

    fn fail(&self, id: &str, message: &str) {
        let message = present_job_error(message);
        let mut guard = self.lock();
        if let Some(job) = guard.jobs.get_mut(id) {
            if job.status == "running" {
                job.status = "failed".into();
                job.error = message;
                job.current.clear();
            }
        }
    }

    fn touch(&self, id: &str, f: impl FnOnce(&mut Job)) {
        let mut guard = self.lock();
        if let Some(job) = guard.jobs.get_mut(id) {
            f(job);
        }
    }
}

fn trim_jobs(inner: &mut HubInner, user_id: &str) {
    let finished: Vec<String> = inner.order.iter().filter(|id| {
        inner.jobs.get(*id).is_some_and(|job| job.user_id == user_id && job.status != "running")
    }).cloned().collect();
    let mut finished = finished;
    while finished.len() > 30 {
        let id = finished.remove(0);
        inner.jobs.remove(&id);
        inner.order.retain(|item| item != &id);
    }
}

pub struct Begin {
    pub store: Arc<Store>,
    pub media_root: PathBuf,
    pub max_upload: u64,
    pub actor_id: String,
    pub actor_name: String,
    pub station_id: String,
    pub station_user: String,
    pub can_playlist: bool,
    pub urls: Vec<String>,
    pub playlist_id: String,
    pub playlist_name: String,
}

struct Piece {
    saved: Vec<String>,
    title: String,
    playlist: bool,
    label: &'static str,
}

fn import_job(hub: &Hub, job_id: &str, req: Begin, settings: Settings) -> Result<(), String> {
    let proxy = settings.proxy.clone();
    let cookies = settings.yt_cookies();
    let single = req.urls.len() == 1;
    let mut saved = Vec::new();
    let mut legacy = Piece { saved: Vec::new(), title: String::new(), playlist: false, label: "YouTube" };
    for url in req.urls.clone() {
        if item_count(hub, job_id) >= MAX_ITEMS {
            remember_note(hub, job_id, &format!("Stopped after {MAX_ITEMS} tracks."));
            break;
        }
        let classified = match classify(&url) {
            Ok(classified) => classified,
            Err(err) => {
                push_error(hub, job_id, &url, &err.to_string());
                continue;
            }
        };
        let outcome = match &classified {
            Classified::YouTube { page, .. } => ytdlp_job(hub, job_id, &req, &settings, page, classified.is_playlist(), DownloadAs::YouTube),
            Classified::SoundCloud { page, .. } => ytdlp_job(hub, job_id, &req, &settings, page, classified.is_playlist(), DownloadAs::SoundCloud),
            Classified::Spotify { kind, id } => spotify_job(hub, job_id, &req, &settings, kind, id),
        };
        match outcome {
            Ok(piece) => {
                if single {
                    legacy = Piece { saved: Vec::new(), title: piece.title.clone(), playlist: piece.playlist, label: piece.label };
                }
                saved.extend(piece.saved);
            }
            Err(err) => {
                let err = explain(&scrub(&err, &proxy, &cookies), proxy.enabled());
                push_error(hub, job_id, &url, &err);
            }
        }
    }
    let source_playlist = single && legacy.playlist && req.playlist_id.is_empty() && req.playlist_name.is_empty();
    finish_job(hub, job_id, &req, source_playlist, &legacy.title, legacy.label, saved)
}

fn explain(err: &str, proxy_on: bool) -> String {
    if proxy_on && is_proxy_failure(err) {
        format!("proxy failed: {err}")
    } else {
        err.to_string()
    }
}

fn is_proxy_failure(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("proxy")
        || m.contains("timed out")
        || m.contains("timeout")
        || m.contains("connection refused")
        || m.contains("could not connect")
        || m.contains("unable to connect")
        || m.contains("network is unreachable")
        || m.contains("no route to host")
        || m.contains("socks")
}

fn scrub(text: &str, proxy: &Proxy, cookies: &YtCookies) -> String {
    if youtube_signin(text) {
        return YOUTUBE_SIGN_IN.into();
    }
    if cookie_dump(text) {
        return "yt-dlp failed".into();
    }
    let mut out = text.to_string();
    if let Some(url) = proxy.proxy_url() {
        out = out.replace(&url, &format!("{}://{}:{}", proxy.mode.scheme().unwrap_or("proxy"), proxy.host, proxy.port));
    }
    if proxy.password.len() >= 4 {
        out = out.replace(&proxy.password, "********");
    }
    let encoded = percent(&proxy.password);
    if encoded.contains('%') {
        out = out.replace(&encoded, "********");
    }
    redact_secret(&mut out, &cookies.file);
    out
}

fn redact_secret(out: &mut String, secret: &str) {
    if secret.len() < 4 {
        return;
    }
    *out = out.replace(secret, "cookies-file");
    let encoded = percent(secret);
    if encoded != secret && encoded.len() >= 4 {
        *out = out.replace(&encoded, "cookies-file");
    }
}

fn youtube_signin(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("sign in to confirm")
        || lower.contains("not a bot")
        || lower.contains("cookies-from-browser")
        || lower.contains("how-do-i-pass-cookies")
        || lower.contains("exporting-youtube-cookies")
}

fn cookie_dump(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("netscape http cookie") || lower.contains("#httponly_") {
        return true;
    }
    text.lines().any(|line| line.split('\t').count() >= 7 && line.contains('.'))
}

fn present_job_error(message: &str) -> String {
    if youtube_signin(message) {
        return YOUTUBE_SIGN_IN.into();
    }
    if cookie_dump(message) {
        return "yt-dlp failed".into();
    }
    clip_text(message, 300)
}

#[derive(Clone, Copy)]
enum DownloadAs {
    YouTube,
    SoundCloud,
}

fn ytdlp_job(hub: &Hub, job_id: &str, req: &Begin, settings: &Settings, page: &str, playlist: bool, kind: DownloadAs) -> Result<Piece, String> {
    let cookies = settings.yt_cookies();
    let argv = list_argv(&settings.ytdlp_path, page, Some(&settings.proxy), &cookies);
    let (code, out, err) = run_argv(&argv, LIST_TIMEOUT, 4 * 1024 * 1024).map_err(|e| scrub(&e, &settings.proxy, &cookies))?;
    if code != 0 {
        return Err(ytdlp_error(code, &err, &settings.proxy, &cookies));
    }
    let value: Value = serde_json::from_slice(&out).map_err(|_| "yt-dlp did not return a track list".to_string())?;
    let mut items = Vec::new();
    collect_entries(&value, &mut items);
    if items.is_empty() {
        return Err("that playlist has no tracks".into());
    }
    let room = MAX_ITEMS.saturating_sub(item_count(hub, job_id));
    let mut note = String::new();
    if items.len() > room {
        items.truncate(room);
        note = format!("Stopped after {MAX_ITEMS} tracks.");
    }
    if items.is_empty() {
        return Err("that playlist has no tracks".into());
    }
    let playlist_name = value.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let start = append_rows(hub, job_id, &note, items.iter().map(|item| (clip_text(&item.title, 180), clip_text(&item.channel, 180))).collect());
    let mut saved = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let title = clip_text(&item.title, 180);
        let artist = clip_text(&item.channel, 180);
        let at = start + index;
        let youtube_result = match kind {
            DownloadAs::YouTube => match download_page(kind, item, page, playlist) {
                Ok(download_page) => download_and_keep(hub, job_id, at, req, settings, &download_page, &title, &artist),
                Err(message) => Err(message.to_string()),
            },
            DownloadAs::SoundCloud => search_download(hub, job_id, at, req, settings, &title, &artist, AudioHost::YouTube),
        };
        if let Some(id) = keep_or_soundcloud(hub, job_id, at, req, settings, &title, &artist, youtube_result) {
            saved.push(id);
        }
    }
    Ok(Piece { saved, title: playlist_name, playlist, label: match kind { DownloadAs::YouTube => "YouTube", DownloadAs::SoundCloud => "SoundCloud" } })
}

fn download_page(kind: DownloadAs, item: &YtItem, job_page: &str, playlist: bool) -> Result<String, &'static str> {
    match kind {
        DownloadAs::YouTube => {
            if is_video_id(&item.id) {
                Ok(format!("https://www.youtube.com/watch?v={}", item.id))
            } else {
                Err("not a YouTube video")
            }
        }
        DownloadAs::SoundCloud => {
            if let Some(page) = soundcloud_track_url(&item.page) {
                return Ok(page);
            }
            if !playlist {
                if let Some(page) = soundcloud_track_url(job_page) {
                    return Ok(page);
                }
            }
            Err("not a SoundCloud track")
        }
    }
}

fn soundcloud_track_url(raw: &str) -> Option<String> {
    match classify(raw).ok()? {
        Classified::SoundCloud { page, playlist: false } => Some(page),
        _ => None,
    }
}

/// Where one item's audio is downloaded. SoundCloud is only reached after YouTube failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioHost {
    YouTube,
    SoundCloud,
}

fn next_host(previous: Option<AudioHost>, previous_ok: bool) -> Option<AudioHost> {
    match (previous, previous_ok) {
        (None, _) => Some(AudioHost::YouTube),
        (Some(AudioHost::YouTube), false) => Some(AudioHost::SoundCloud),
        _ => None,
    }
}

fn host_key(host: AudioHost) -> &'static str {
    match host {
        AudioHost::YouTube => "youtube",
        AudioHost::SoundCloud => "soundcloud",
    }
}

/// YouTube result is already known. SoundCloud runs only when that result failed.
/// A failure here marks the item and does not stop the rest of the playlist.
fn keep_or_soundcloud(hub: &Hub, job_id: &str, index: usize, req: &Begin, settings: &Settings, title: &str, artist: &str, youtube_result: Result<String, String>) -> Option<String> {
    let mut previous = None;
    let mut previous_ok = false;
    let mut youtube_result = Some(youtube_result);
    let mut saved = None;
    let mut last_err = String::new();
    while let Some(host) = next_host(previous, previous_ok) {
        let result = match host {
            AudioHost::YouTube => youtube_result.take().unwrap_or_else(|| Err("no YouTube match".into())),
            AudioHost::SoundCloud => search_download(hub, job_id, index, req, settings, title, artist, AudioHost::SoundCloud),
        };
        match result {
            Ok(id) => {
                mark_saved(hub, job_id, index, host, &id);
                saved = Some(id);
                previous = Some(host);
                previous_ok = true;
            }
            Err(err) => {
                last_err = err;
                previous = Some(host);
                previous_ok = false;
            }
        }
    }
    if saved.is_none() {
        let message = if last_err.is_empty() { "import failed".to_string() } else { last_err };
        mark(hub, job_id, index, "error", &message, "");
    }
    saved
}

fn search_download(hub: &Hub, job_id: &str, index: usize, req: &Begin, settings: &Settings, title: &str, artist: &str, host: AudioHost) -> Result<String, String> {
    let query = match host {
        AudioHost::YouTube => search_query(artist, title),
        AudioHost::SoundCloud => soundcloud_search_query(artist, title),
    };
    let bare = query.split_once(':').map(|(_, rest)| rest.trim()).unwrap_or("");
    if bare.is_empty() {
        return Err(match host {
            AudioHost::YouTube => "no YouTube match".into(),
            AudioHost::SoundCloud => "no SoundCloud match".into(),
        });
    }
    let cookies = settings.yt_cookies();
    let argv = search_argv(&settings.ytdlp_path, &query, Some(&settings.proxy), &cookies);
    let found = match run_argv(&argv, SEARCH_TIMEOUT, 1024 * 1024) {
        Ok((code, out, _)) if code == 0 => out,
        Ok((_, _, err)) => return Err(ytdlp_error(1, &err, &settings.proxy, &cookies)),
        Err(err) => return Err(scrub(&err, &settings.proxy, &cookies)),
    };
    let value: Value = serde_json::from_slice(&found).map_err(|_| match host {
        AudioHost::YouTube => "no YouTube match".to_string(),
        AudioHost::SoundCloud => "no SoundCloud match".to_string(),
    })?;
    let mut entries = Vec::new();
    collect_entries(&value, &mut entries);
    let page = match host {
        AudioHost::YouTube => {
            let video = pick_candidate(&entries, title, artist).ok_or_else(|| "no YouTube match".to_string())?;
            format!("https://www.youtube.com/watch?v={video}")
        }
        AudioHost::SoundCloud => pick_soundcloud(&entries, title, artist).ok_or_else(|| "no SoundCloud match".to_string())?,
    };
    download_and_keep(hub, job_id, index, req, settings, &page, title, artist)
}

fn mark_saved(hub: &Hub, job_id: &str, index: usize, host: AudioHost, media_id: &str) {
    hub.touch(job_id, |job| {
        if let Some(item) = job.items.get_mut(index) {
            item.status = "ok".into();
            item.error.clear();
            item.media_id = media_id.into();
            item.from = host_key(host).into();
        }
        job.current.clear();
    });
}

fn spotify_job(hub: &Hub, job_id: &str, req: &Begin, settings: &Settings, kind: &SpotKind, id: &str) -> Result<Piece, String> {
    let doc = fetch_spotify(kind, id, &settings.proxy)?;
    if doc.tracks.is_empty() {
        return Err("that playlist has no tracks".into());
    }
    let room = MAX_ITEMS.saturating_sub(item_count(hub, job_id));
    let mut tracks = doc.tracks;
    let mut note = String::new();
    if tracks.len() > room {
        tracks.truncate(room);
        note = format!("Stopped after {MAX_ITEMS} tracks.");
    }
    if tracks.is_empty() {
        return Err("that playlist has no tracks".into());
    }
    let playlist = !matches!(kind, SpotKind::Track);
    let start = append_rows(hub, job_id, &note, tracks.iter().map(|track| (clip_text(&track.title, 180), clip_text(&track.artist, 180))).collect());
    let mut saved = Vec::new();
    for (index, track) in tracks.iter().enumerate() {
        let title = clip_text(&track.title, 180);
        let artist = clip_text(&track.artist, 180);
        let at = start + index;
        let youtube_result = search_download(hub, job_id, at, req, settings, &title, &artist, AudioHost::YouTube);
        if let Some(id) = keep_or_soundcloud(hub, job_id, at, req, settings, &title, &artist, youtube_result) {
            saved.push(id);
        }
    }
    Ok(Piece { saved, title: doc.name, playlist, label: "Spotify" })
}

fn download_and_keep(hub: &Hub, job_id: &str, index: usize, req: &Begin, settings: &Settings, page: &str, title: &str, artist: &str) -> Result<String, String> {
    hub.touch(job_id, |job| {
        job.current = label(title, artist);
        if let Some(item) = job.items.get_mut(index) {
            item.status = "downloading".into();
            item.error.clear();
        }
    });
    let dir = req.media_root.join(".incoming").join(job_id).join(index.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let guard = TempDir(dir.clone());
    let template = dir.join("audio.%(ext)s");
    let template = template.to_string_lossy().to_string();
    let cookies = settings.yt_cookies();
    let argv = download_argv(&settings.ytdlp_path, page, &template, req.max_upload, Some(&settings.proxy), &cookies);
    let (code, _, err) = run_argv(&argv, DOWNLOAD_TIMEOUT, 1024 * 1024).map_err(|e| scrub(&e, &settings.proxy, &cookies))?;
    if code != 0 {
        let message = ytdlp_error(code, &err, &settings.proxy, &cookies);
        mark(hub, job_id, index, "error", &message, "");
        return Err(message);
    }
    let file = match only_file(&guard.0) {
        Ok(file) => file,
        Err(err) => {
            let message = err.to_string();
            mark(hub, job_id, index, "error", &message, "");
            return Err(message);
        }
    };
    let bytes = match read_capped(&file, req.max_upload) {
        Ok(bytes) => bytes,
        Err(err) => {
            let message = item_message(&err);
            mark(hub, job_id, index, "error", &message, "");
            return Err(message);
        }
    };
    match keep_audio(&req.store, &req.media_root, &req.station_id, &req.station_user, req.max_upload, &bytes, title, artist) {
        Ok(id) => {
            mark(hub, job_id, index, "ok", "", &id);
            Ok(id)
        }
        Err(err) => {
            let message = item_message(&err);
            mark(hub, job_id, index, "error", &message, "");
            Err(message)
        }
    }
}

fn finish_job(hub: &Hub, job_id: &str, req: &Begin, playlist: bool, name: &str, fallback: &str, saved: Vec<String>) -> Result<(), String> {
    let (playlist_id, playlist_name, note) = if !req.playlist_id.is_empty() {
        add_existing(req, &saved)
    } else if !req.playlist_name.is_empty() {
        make_playlist(req, &req.playlist_name, "Playlist", &saved)
    } else if playlist {
        make_playlist(req, name, fallback, &saved)
    } else {
        (String::new(), String::new(), String::new())
    };
    let ok = saved.len();
    hub.touch(job_id, |job| {
        let skipped = job.items.iter().filter(|item| item.status == "skipped").count();
        let failed = job.items.iter().filter(|item| item.status == "error").count();
        job.status = "done".into();
        job.current.clear();
        if !playlist_id.is_empty() {
            job.playlist_id = playlist_id.clone();
            job.playlist_name = playlist_name.clone();
        }
        if !note.is_empty() {
            if job.note.is_empty() {
                job.note = note.clone();
            } else {
                job.note = format!("{} {note}", job.note);
            }
        }
        let _ = (ok, skipped, failed);
    });
    let detail = {
        let guard = hub.lock();
        let job = guard.jobs.get(job_id);
        let skipped = job.map(|j| j.items.iter().filter(|i| i.status == "skipped").count()).unwrap_or(0);
        let failed = job.map(|j| j.items.iter().filter(|i| i.status == "error").count()).unwrap_or(0);
        let source = job.map(|j| j.source.clone()).unwrap_or_default();
        format!("ok={ok} skipped={skipped} failed={failed} source={source} playlist={playlist_id}")
    };
    let _ = req.store.audit(&req.actor_name, "source_import", &detail);
    Ok(())
}

fn add_existing(req: &Begin, saved: &[String]) -> (String, String, String) {
    if saved.is_empty() {
        return (req.playlist_id.clone(), req.playlist_name.clone(), String::new());
    }
    let mut failed = 0;
    for id in saved {
        if req.store.add_playlist_item(&req.playlist_id, id).is_err() {
            failed += 1;
        }
    }
    let note = if failed > 0 { format!("{failed} tracks were not added to the playlist") } else { String::new() };
    (req.playlist_id.clone(), req.playlist_name.clone(), note)
}

fn item_count(hub: &Hub, job_id: &str) -> usize {
    hub.lock().jobs.get(job_id).map(|job| job.items.len()).unwrap_or(0)
}

fn remember_note(hub: &Hub, job_id: &str, note: &str) {
    if note.is_empty() {
        return;
    }
    hub.touch(job_id, |job| {
        if job.note.is_empty() {
            job.note = note.to_string();
        } else if !job.note.contains(note) {
            job.note = format!("{} {note}", job.note);
        }
    });
}

fn append_rows(hub: &Hub, job_id: &str, note: &str, rows: Vec<(String, String)>) -> usize {
    let mut start = 0;
    hub.touch(job_id, |job| {
        start = job.items.len();
        if !note.is_empty() {
            if job.note.is_empty() {
                job.note = note.to_string();
            } else if !job.note.contains(note) {
                job.note = format!("{} {note}", job.note);
            }
        }
        for (title, artist) in rows {
            job.items.push(Item {
                title,
                artist,
                status: "pending".into(),
                error: String::new(),
                media_id: String::new(),
                from: String::new(),
            });
        }
    });
    start
}

fn push_error(hub: &Hub, job_id: &str, url: &str, message: &str) {
    let message = present_job_error(message);
    hub.touch(job_id, |job| {
        job.items.push(Item {
            title: clip_text(url, 180),
            artist: String::new(),
            status: "error".into(),
            error: message,
            media_id: String::new(),
            from: String::new(),
        });
    });
}

fn make_playlist(req: &Begin, name: &str, fallback: &str, saved: &[String]) -> (String, String, String) {
    if saved.is_empty() {
        return (String::new(), String::new(), String::new());
    }
    if !req.can_playlist {
        return (String::new(), String::new(), "playlist permission is off".into());
    }
    if let Err(err) = playlist_room(&req.store, &req.station_user) {
        return (String::new(), String::new(), item_message(&err));
    }
    let mut title = clip_text(name, 80);
    if title.is_empty() {
        title = fallback.into();
    }
    let playlist = match req.store.create_playlist(&req.station_id, &title) {
        Ok(playlist) => playlist,
        Err(err) => return (String::new(), String::new(), item_message(&err)),
    };
    for id in saved {
        let _ = req.store.add_playlist_item(&playlist.id, id);
    }
    let _ = req.store.audit(&req.actor_name, "playlist_create", &playlist.id);
    (playlist.id, title, String::new())
}

fn playlist_room(store: &Store, owner_id: &str) -> Result<(), Error> {
    if owner_id.is_empty() {
        return Ok(());
    }
    let Some(user) = store.user_by_id(owner_id)? else { return Ok(()) };
    if user.is_owner() {
        return Ok(());
    }
    if let Some(max) = user.max_playlists {
        let usage = store.usage(owner_id)?;
        if usage.playlists >= max {
            return Err(Error::Forbidden(format!("playlist limit reached: {} of {max}", usage.playlists)));
        }
    }
    Ok(())
}

fn mark(hub: &Hub, job_id: &str, index: usize, status: &str, error: &str, media_id: &str) {
    let error = present_job_error(error);
    hub.touch(job_id, |job| {
        if let Some(item) = job.items.get_mut(index) {
            item.status = status.into();
            item.error = error;
            if status != "ok" {
                item.from.clear();
            }
            if !media_id.is_empty() {
                item.media_id = media_id.into();
            }
        }
        if status != "downloading" {
            job.current.clear();
        }
    });
}

fn label(title: &str, artist: &str) -> String {
    if artist.is_empty() { title.to_string() } else { format!("{artist} — {title}") }
}

fn ytdlp_error(code: i32, err: &[u8], proxy: &Proxy, cookies: &YtCookies) -> String {
    let text = String::from_utf8_lossy(err);
    if youtube_signin(&text) {
        return YOUTUBE_SIGN_IN.into();
    }
    if cookie_dump(&text) {
        return "yt-dlp failed".into();
    }
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let message = if line.is_empty() {
        format!("yt-dlp failed ({code})")
    } else {
        format!("yt-dlp failed ({code}): {line}")
    };
    clip_text(&scrub(&message, proxy, cookies), 300)
}

fn item_message(err: &Error) -> String {
    match err {
        Error::TooLarge => "file is larger than the upload limit".into(),
        Error::BadType => "downloaded audio is not a library format".into(),
        other => clip_text(&other.to_string(), 300),
    }
}

fn collect_entries(value: &Value, out: &mut Vec<YtItem>) {
    if let Some(entries) = value.get("entries").and_then(|v| v.as_array()) {
        for entry in entries {
            if entry.is_null() {
                continue;
            }
            if entry.get("entries").is_some() {
                collect_entries(entry, out);
            } else if let Some(item) = yt_item(entry) {
                out.push(item);
            }
        }
        return;
    }
    if let Some(item) = yt_item(value) {
        out.push(item);
    }
}

fn yt_item(value: &Value) -> Option<YtItem> {
    let id = value.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if id.is_empty() {
        return None;
    }
    let title = value.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let channel = value.get("artist").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
        .or_else(|| value.get("uploader").and_then(|v| v.as_str()))
        .or_else(|| value.get("channel").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    let page = value.get("webpage_url").and_then(|v| v.as_str())
        .or_else(|| value.get("url").and_then(|v| v.as_str()))
        .filter(|s| {
            let lower = s.to_ascii_lowercase();
            lower.starts_with("https://") || lower.starts_with("http://")
        })
        .unwrap_or("")
        .to_string();
    Some(YtItem { id, title, channel, page })
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn only_file(dir: &Path) -> Result<PathBuf, Error> {
    let mut files = Vec::new();
    for ent in std::fs::read_dir(dir).map_err(|e| Error::Invalid(e.to_string()))? {
        let ent = ent.map_err(|e| Error::Invalid(e.to_string()))?;
        let name = ent.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") || name.ends_with(".ytdl") || name.ends_with(".temp") {
            continue;
        }
        if ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
            files.push(ent.path());
        }
    }
    if files.len() == 1 {
        Ok(files.remove(0))
    } else {
        Err(Error::Invalid("yt-dlp did not produce one audio file".into()))
    }
}

fn read_capped(path: &Path, max: u64) -> Result<Vec<u8>, Error> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > max {
        return Err(Error::TooLarge);
    }
    let mut file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    Read::by_ref(&mut file).take(max.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(Error::TooLarge);
    }
    Ok(buf)
}

fn fetch_spotify(kind: &SpotKind, id: &str, proxy: &Proxy) -> Result<SpotDoc, String> {
    let embed = format!("https://open.spotify.com/embed/{}/{}", kind.as_str(), id);
    match fetch_spotify_url(&embed, proxy) {
        Ok(body) => {
            if let Ok(doc) = parse_spotify_body(&body) {
                return Ok(doc);
            }
        }
        Err(err) if proxy.enabled() && is_proxy_failure(&err) => return Err(err),
        Err(_) => {}
    }
    if matches!(kind, SpotKind::Track) {
        let oembed = format!("https://open.spotify.com/oembed?url=https%3A%2F%2Fopen.spotify.com%2Ftrack%2F{id}");
        let body = fetch_spotify_url(&oembed, proxy)?;
        return parse_spotify_body(&body).map_err(|e| e.to_string());
    }
    Err("Spotify did not return public track names".into())
}

fn fetch_spotify_url(url: &str, proxy: &Proxy) -> Result<String, String> {
    let mut current = url.to_string();
    for _ in 0..4 {
        let http = split_http(&current).map_err(|e| e.to_string())?;
        if http.host != "open.spotify.com" {
            return Err("that URL redirects off YouTube, SoundCloud, or Spotify".into());
        }
        let (status, headers, body) = https_exchange(&http.path, proxy)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = header_value(&headers, "location").ok_or_else(|| "Spotify redirect is missing a location".to_string())?;
            current = redirect_stays(&current, &loc).map_err(|e| e.to_string())?;
            continue;
        }
        if status == 407 {
            return Err("proxy failed: authentication required".into());
        }
        if status != 200 {
            return Err(format!("Spotify metadata request failed: {status}"));
        }
        let ctype = header_value(&headers, "content-type").unwrap_or_default().to_ascii_lowercase();
        if ctype.starts_with("audio/") || ctype.starts_with("video/") || ctype.contains("octet-stream") {
            return Err("refusing Spotify audio".into());
        }
        return Ok(body);
    }
    Err("Spotify redirected too many times".into())
}

fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
}

fn https_exchange(path: &str, proxy: &Proxy) -> Result<(u16, Vec<(String, String)>, String), String> {
    let mut stream = dial_spotify(proxy)?;
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: open.spotify.com\r\nUser-Agent: NavaCast\r\nAccept: text/html,application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).map_err(|e| proxy_io(e, proxy))?;
    read_http(&mut stream, proxy)
}

fn proxy_io(err: std::io::Error, proxy: &Proxy) -> String {
    let text = err.to_string();
    if proxy.enabled() { format!("proxy failed: {text}") } else { text }
}

enum Carrier {
    Tls(rustls::StreamOwned<rustls::ClientConnection, TcpStream>),
    TlsTls(rustls::StreamOwned<rustls::ClientConnection, rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Carrier {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Carrier::Tls(s) => s.read(buf),
            Carrier::TlsTls(s) => s.read(buf),
        }
    }
}

impl Write for Carrier {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Carrier::Tls(s) => s.write(buf),
            Carrier::TlsTls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Carrier::Tls(s) => s.flush(),
            Carrier::TlsTls(s) => s.flush(),
        }
    }
}

fn dial_spotify(proxy: &Proxy) -> Result<Carrier, String> {
    if proxy.enabled() && proxy.socket().is_none() {
        return Err("proxy host and port are required".into());
    }
    let (host, port) = connect_host(NetKind::Spotify, "open.spotify.com", 443, proxy);
    let addr = format!("{host}:{port}");
    let mut tcp = TcpStream::connect_timeout(
        &addr.to_socket_addrs_one().map_err(|e| proxy_io(e, proxy))?,
        CONNECT_TIMEOUT,
    ).map_err(|e| proxy_io(e, proxy))?;
    tcp.set_read_timeout(Some(HTTP_TIMEOUT)).map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(HTTP_TIMEOUT)).map_err(|e| e.to_string())?;
    match proxy.mode {
        ProxyMode::Off => tls_wrap(tcp, "open.spotify.com").map(Carrier::Tls).map_err(|e| e.to_string()),
        ProxyMode::Http => {
            let preface = http_connect_request(proxy, "open.spotify.com", 443);
            tcp.write_all(preface.as_bytes()).map_err(|e| proxy_io(e, proxy))?;
            let status = read_status_line(&mut tcp).map_err(|e| proxy_io(e, proxy))?;
            if status != 200 {
                return Err(format!("proxy failed: connect status {status}"));
            }
            tls_wrap(tcp, "open.spotify.com").map(Carrier::Tls).map_err(|e| proxy_io(e, proxy))
        }
        ProxyMode::Https => {
            let mut tls = tls_wrap(tcp, &proxy.host).map_err(|e| proxy_io(e, proxy))?;
            let preface = http_connect_request(proxy, "open.spotify.com", 443);
            tls.write_all(preface.as_bytes()).map_err(|e| proxy_io(e, proxy))?;
            let status = read_status_line(&mut tls).map_err(|e| proxy_io(e, proxy))?;
            if status != 200 {
                return Err(format!("proxy failed: connect status {status}"));
            }
            tls_wrap(tls, "open.spotify.com").map(Carrier::TlsTls).map_err(|e| proxy_io(e, proxy))
        }
        ProxyMode::Socks5 => {
            socks5(&mut tcp, "open.spotify.com", 443, &proxy.username, &proxy.password)?;
            tls_wrap(tcp, "open.spotify.com").map(Carrier::Tls).map_err(|e| proxy_io(e, proxy))
        }
    }
}

trait OneAddr {
    fn to_socket_addrs_one(&self) -> std::io::Result<std::net::SocketAddr>;
}

impl OneAddr for String {
    fn to_socket_addrs_one(&self) -> std::io::Result<std::net::SocketAddr> {
        use std::net::ToSocketAddrs;
        self.to_socket_addrs()?.next().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "host did not resolve"))
    }
}

fn socks5(sock: &mut TcpStream, host: &str, port: u16, user: &str, pass: &str) -> Result<(), String> {
    if host.len() > 255 || user.len() > 255 || pass.len() > 255 {
        return Err("proxy failed: name is too long".into());
    }
    if user.is_empty() && pass.is_empty() {
        sock.write_all(&[0x05, 0x01, 0x00]).map_err(|e| format!("proxy failed: {e}"))?;
    } else {
        sock.write_all(&[0x05, 0x01, 0x02]).map_err(|e| format!("proxy failed: {e}"))?;
    }
    let mut greet = [0u8; 2];
    sock.read_exact(&mut greet).map_err(|e| format!("proxy failed: {e}"))?;
    if greet[0] != 0x05 {
        return Err("proxy failed: not socks5".into());
    }
    if greet[1] == 0x02 {
        let mut req = Vec::new();
        req.push(0x01);
        req.push(user.len() as u8);
        req.extend(user.as_bytes());
        req.push(pass.len() as u8);
        req.extend(pass.as_bytes());
        sock.write_all(&req).map_err(|e| format!("proxy failed: {e}"))?;
        let mut auth = [0u8; 2];
        sock.read_exact(&mut auth).map_err(|e| format!("proxy failed: {e}"))?;
        if auth[1] != 0 {
            return Err("proxy failed: authentication required".into());
        }
    } else if greet[1] != 0x00 {
        return Err("proxy failed: authentication required".into());
    }
    let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    req.extend(host.as_bytes());
    req.push((port >> 8) as u8);
    req.push((port & 0xff) as u8);
    sock.write_all(&req).map_err(|e| format!("proxy failed: {e}"))?;
    let mut hdr = [0u8; 4];
    sock.read_exact(&mut hdr).map_err(|e| format!("proxy failed: {e}"))?;
    if hdr[1] != 0 {
        return Err(format!("proxy failed: socks {}", hdr[1]));
    }
    match hdr[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            sock.read_exact(&mut rest).map_err(|e| format!("proxy failed: {e}"))?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            sock.read_exact(&mut rest).map_err(|e| format!("proxy failed: {e}"))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            sock.read_exact(&mut len).map_err(|e| format!("proxy failed: {e}"))?;
            let mut rest = vec![0u8; len[0] as usize + 2];
            sock.read_exact(&mut rest).map_err(|e| format!("proxy failed: {e}"))?;
        }
        _ => return Err("proxy failed: bad socks reply".into()),
    }
    Ok(())
}

fn read_status_line(reader: &mut dyn Read) -> std::io::Result<u16> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() < 8192 {
        let n = reader.read(&mut byte)?;
        if n == 0 {
            break;
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return Ok(status_code(&buf).unwrap_or(0));
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "proxy response ended"))
}

fn status_code(buf: &[u8]) -> Option<u16> {
    let line = buf.split(|&b| b == b'\n').next()?;
    let text = String::from_utf8_lossy(line);
    text.split_whitespace().nth(1)?.parse().ok()
}

fn read_http(reader: &mut dyn Read, proxy: &Proxy) -> Result<(u16, Vec<(String, String)>, String), String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() < 16 * 1024 {
        let n = reader.read(&mut byte).map_err(|e| proxy_io(e, proxy))?;
        if n == 0 {
            break;
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !buf.ends_with(b"\r\n\r\n") {
        return Err(proxy_io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "response headers ended"), proxy));
    }
    let status = status_code(&buf).unwrap_or(0);
    let header_text = String::from_utf8_lossy(&buf);
    let mut headers = Vec::new();
    for line in header_text.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut body = Vec::new();
    let mut tmp = [0u8; 8192];
    while body.len() < 2_000_000 {
        match reader.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = 2_000_000 - body.len();
                body.extend_from_slice(&tmp[..n.min(room)]);
                if n > room {
                    break;
                }
            }
        }
    }
    Ok((status, headers, String::from_utf8_lossy(&body).into_owned()))
}

fn tls_wrap<S: Read + Write>(sock: S, host: &str) -> std::io::Result<rustls::StreamOwned<rustls::ClientConnection, S>> {
    install_ring();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "tls name rejected"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|err| std::io::Error::other(err.to_string()))?;
    Ok(rustls::StreamOwned::new(conn, sock))
}

fn install_ring() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Metadata only. Missing or not a regular file fails the import. The path is not part of the error, and the file is not opened.
fn cookies_file_ready(path: &str) -> Result<(), Error> {
    if path.is_empty() {
        return Ok(());
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(Error::Invalid(COOKIES_NOT_FILE.into())),
        Err(_) => Err(Error::Invalid(COOKIES_MISSING.into())),
    }
}

fn clean_cookies_path(path: &str) -> Result<String, Error> {
    let path = path.trim();
    if path.is_empty() || path.len() > 500 || path.starts_with('-') || path.chars().any(|c| c.is_control()) {
        return Err(Error::Invalid("cookies file path is not valid".into()));
    }
    Ok(path.to_string())
}

fn clean_tool_path(path: &str) -> Result<String, Error> {
    let path = path.trim();
    if path.is_empty() {
        return Ok("yt-dlp".into());
    }
    if path.len() > 400 || path.starts_with('-') || path.chars().any(|c| c.is_control()) {
        return Err(Error::Invalid("yt-dlp path is not valid".into()));
    }
    Ok(path.to_string())
}

fn clean_host(host: &str, allow_empty: bool) -> Result<String, Error> {
    let host = host.trim();
    if host.is_empty() && allow_empty {
        return Ok(String::new());
    }
    let host = host.to_ascii_lowercase();
    let ip = host.parse::<std::net::IpAddr>().is_ok();
    if !ip && !valid_hostname(&host) {
        return Err(Error::Invalid("proxy host is not valid".into()));
    }
    Ok(host.to_ascii_lowercase())
}

fn clean_field(value: &str) -> Result<String, Error> {
    if value.len() > 200 || value.chars().any(|c| c.is_control()) {
        return Err(Error::Invalid("proxy credential is not valid".into()));
    }
    Ok(value.to_string())
}

fn json_port(value: Option<&Value>) -> Result<u16, Error> {
    let port = match value {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) if s.trim().is_empty() => Some(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        Some(Value::Null) | None => Some(0),
        _ => None,
    };
    match port {
        Some(0) => Ok(0),
        Some(p) if (1..=65535).contains(&p) => Ok(p as u16),
        _ => Err(Error::Invalid("proxy port is not valid".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn url_allowlist() {
        let video = classify("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap();
        assert_eq!(video, Classified::YouTube { page: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(), playlist: false });
        assert!(matches!(classify("https://youtube.com/watch?v=dQw4w9WgXcQ").unwrap(), Classified::YouTube { playlist: false, .. }));
        assert!(matches!(classify("https://m.youtube.com/watch?v=dQw4w9WgXcQ").unwrap(), Classified::YouTube { playlist: false, .. }));
        assert!(matches!(classify("http://music.youtube.com/watch?v=dQw4w9WgXcQ").unwrap(), Classified::YouTube { playlist: false, .. }));
        assert_eq!(
            classify("https://youtu.be/dQw4w9WgXcQ").unwrap(),
            Classified::YouTube { page: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(), playlist: false }
        );
        assert_eq!(
            classify("https://www.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx").unwrap(),
            Classified::YouTube { page: "https://www.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx".into(), playlist: true }
        );
        assert_eq!(
            classify("https://music.youtube.com/playlist?list=OLAK5uy_abcdefghij").unwrap(),
            Classified::YouTube { page: "https://music.youtube.com/playlist?list=OLAK5uy_abcdefghij".into(), playlist: true }
        );
        assert!(matches!(classify("https://music.youtube.com/browse/MPREb_abc12345").unwrap(), Classified::YouTube { playlist: true, .. }));
        assert_eq!(
            classify("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabcdefghijklmnopqrstuvwx").unwrap(),
            Classified::YouTube { page: "https://www.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx".into(), playlist: true }
        );
        assert!(matches!(classify("https://www.youtube.com/shorts/dQw4w9WgXcQ").unwrap(), Classified::YouTube { playlist: false, .. }));
        assert_eq!(
            classify("https://open.spotify.com/track/1111111111111111111111?si=abc").unwrap(),
            Classified::Spotify { kind: SpotKind::Track, id: "1111111111111111111111".into() }
        );
        assert_eq!(
            classify("https://open.spotify.com/intl-en/album/2222222222222222222222").unwrap(),
            Classified::Spotify { kind: SpotKind::Album, id: "2222222222222222222222".into() }
        );
        assert_eq!(
            classify("https://open.spotify.com/embed/playlist/3333333333333333333333").unwrap(),
            Classified::Spotify { kind: SpotKind::Playlist, id: "3333333333333333333333".into() }
        );

        assert_eq!(classify("file:///etc/passwd").unwrap_err(), Error::Invalid("file URLs are not allowed".into()));
        assert_eq!(classify("file://youtube.com/watch?v=dQw4w9WgXcQ").unwrap_err(), Error::Invalid("file URLs are not allowed".into()));
        for bad in [
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "https://notyoutube.com/watch?v=dQw4w9WgXcQ",
            "https://open.spotify.com.evil.com/track/1111111111111111111111",
            "https://spotify.com/track/1111111111111111111111",
            "https://accounts.spotify.com/track/1111111111111111111111",
            "https://user:pass@www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com:8080/watch?v=dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/redirect?q=https://evil.example/x",
            "javascript:alert(1)",
            "https://open.spotify.com/user/someone",
            "https://example.com/artist/track",
            "https://soundcloud.com.evil.com/artist/track",
            "https://api.soundcloud.com/tracks/123",
        ] {
            assert!(classify(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn soundcloud_is_allowed_and_a_random_host_is_not() {
        let track = classify("https://soundcloud.com/ada/my-track").unwrap();
        assert_eq!(
            track,
            Classified::SoundCloud { page: "https://soundcloud.com/ada/my-track".into(), playlist: false }
        );
        assert!(!track.is_playlist());
        assert_eq!(track.family_name(), "soundcloud");
        assert_eq!(
            classify("https://www.soundcloud.com/ada/my-track?si=abc").unwrap(),
            Classified::SoundCloud { page: "https://soundcloud.com/ada/my-track".into(), playlist: false }
        );
        let set = classify("https://m.soundcloud.com/ada/sets/night-drive").unwrap();
        assert_eq!(
            set,
            Classified::SoundCloud { page: "https://soundcloud.com/ada/sets/night-drive".into(), playlist: true }
        );
        assert!(set.is_playlist());
        assert_eq!(set.family_name(), "soundcloud");
        assert!(classify("https://soundcloud.com/ada").is_err());
        assert!(classify("https://example.com/ada/my-track").is_err());
        assert!(classify("https://notsoundcloud.com/ada/my-track").is_err());
        assert!(redirect_stays("https://soundcloud.com/ada/my-track", "https://example.com/steal").is_err());
        assert_eq!(
            redirect_stays("https://soundcloud.com/ada/sets/night-drive", "https://www.soundcloud.com/ada/sets/night-drive").unwrap(),
            "https://www.soundcloud.com/ada/sets/night-drive"
        );

        let proxy = Proxy {
            mode: ProxyMode::Http,
            host: "proxy.example".into(),
            port: 8888,
            username: String::new(),
            password: String::new(),
        };
        let cookies = YtCookies { file: "/var/lib/navacast/cookies.txt".into(), browser: Some(Browser::Chrome) };
        let page = "https://soundcloud.com/ada/my-track";
        for argv in [
            list_argv("yt-dlp", page, Some(&proxy), &cookies),
            download_argv("yt-dlp", page, "/tmp/audio.%(ext)s", 1024, Some(&proxy), &cookies),
        ] {
            assert_not_shell(&argv);
            assert!(argv.args.windows(2).any(|w| w[0] == "--cookies" && w[1] == "/var/lib/navacast/cookies.txt"));
            assert!(argv.args.windows(2).any(|w| w[0] == "--proxy" && w[1] == "http://proxy.example:8888"));
            assert!(argv.args.iter().any(|arg| arg == page));
            assert!(!argv.args.iter().any(|arg| arg == "--cookies-from-browser"));
        }
        let item = YtItem {
            id: "999".into(),
            title: "My Track".into(),
            channel: "Ada".into(),
            page: "https://soundcloud.com/ada/my-track".into(),
        };
        assert_eq!(download_page(DownloadAs::SoundCloud, &item, page, true).unwrap(), page);
        let set_page = "https://soundcloud.com/ada/sets/night-drive";
        assert!(download_page(DownloadAs::SoundCloud, &item, set_page, true).is_ok());
        let bare = YtItem { page: String::new(), ..item };
        assert!(download_page(DownloadAs::SoundCloud, &bare, set_page, true).is_err());
        assert_eq!(download_page(DownloadAs::SoundCloud, &bare, page, false).unwrap(), page);
    }

    #[test]
    fn youtube_is_tried_before_soundcloud() {
        assert_eq!(next_host(None, false), Some(AudioHost::YouTube));
        assert_eq!(next_host(Some(AudioHost::YouTube), true), None);
        assert_eq!(next_host(Some(AudioHost::YouTube), false), Some(AudioHost::SoundCloud));
        assert_eq!(next_host(Some(AudioHost::SoundCloud), false), None);
        assert_eq!(next_host(Some(AudioHost::SoundCloud), true), None);

        let youtube = search_query("Ada", "Silver");
        let soundcloud = soundcloud_search_query("Ada", "Silver");
        assert!(youtube.starts_with("ytsearch5:Ada Silver"));
        assert!(soundcloud.starts_with("scsearch5:Ada Silver"));
        assert!(!youtube.contains("scsearch"));
        assert!(!soundcloud.contains("ytsearch"));

        let mut hosts = Vec::new();
        let mut previous = None;
        let mut previous_ok = false;
        let youtube_ok = false;
        while let Some(host) = next_host(previous, previous_ok) {
            hosts.push(host);
            previous = Some(host);
            previous_ok = host == AudioHost::YouTube && youtube_ok;
        }
        assert_eq!(hosts, vec![AudioHost::YouTube, AudioHost::SoundCloud]);

        let mut hosts = Vec::new();
        let mut previous = None;
        let mut previous_ok = false;
        while let Some(host) = next_host(previous, previous_ok) {
            hosts.push(host);
            previous = Some(host);
            previous_ok = true;
        }
        assert_eq!(hosts, vec![AudioHost::YouTube]);

        let proxy = Proxy {
            mode: ProxyMode::Http,
            host: "proxy.example".into(),
            port: 8888,
            username: String::new(),
            password: String::new(),
        };
        let cookies = YtCookies { file: "/var/lib/navacast/cookies.txt".into(), browser: None };
        let argv = search_argv("yt-dlp", &soundcloud, Some(&proxy), &cookies);
        assert_not_shell(&argv);
        assert!(argv.args.windows(2).any(|w| w[0] == "--cookies" && w[1] == "/var/lib/navacast/cookies.txt"));
        assert!(argv.args.windows(2).any(|w| w[0] == "--proxy" && w[1] == "http://proxy.example:8888"));
        assert!(argv.args.iter().any(|arg| arg == &soundcloud));
        let youtube_argv = search_argv("yt-dlp", &youtube, Some(&proxy), &cookies);
        assert!(youtube_argv.args.iter().any(|arg| arg == &youtube));
        assert!(!youtube_argv.args.iter().any(|arg| arg.contains("scsearch")));
    }

    #[test]
    fn many_urls_are_one_list_and_land_in_one_playlist() {
        let text = "https://www.youtube.com/watch?v=dQw4w9WgXcQ\nhttps://soundcloud.com/ada/my-track\n\nhttps://open.spotify.com/track/1111111111111111111111\nhttps://www.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx";
        let urls = parse_import_urls(text).unwrap();
        assert_eq!(urls.len(), 4);
        assert!(urls[1].contains("soundcloud.com"));
        assert!(parse_import_urls("https://example.com/nope").is_err());
        assert!(parse_import_urls("   \n").is_err());
        let big = std::iter::repeat("https://www.youtube.com/watch?v=dQw4w9WgXcQ").take(201).collect::<Vec<_>>().join("\n");
        assert!(parse_import_urls(&big).unwrap_err().to_string().contains("200"));

        let dir = scratch("batch");
        let store = Arc::new(Store::open(&dir.join("r.db")).unwrap());
        let user = store.create_user("ada", "x", "user").unwrap();
        let station = store.create_station(&user.id, "Night", "night", "", "").unwrap();
        let root = dir.join("media");
        fs::create_dir_all(&root).unwrap();
        let bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00TRACK!!";
        let first = keep_audio(&store, &root, &station.id, &user.id, 1024, bytes, "Silver", "Ada").unwrap();
        let second = keep_audio(&store, &root, &station.id, &user.id, 1024, bytes, "Gold", "Bea").unwrap();
        let req = Begin {
            store: Arc::clone(&store),
            media_root: root.clone(),
            max_upload: 1024,
            actor_id: user.id.clone(),
            actor_name: "ada".into(),
            station_id: station.id.clone(),
            station_user: user.id.clone(),
            can_playlist: true,
            urls: urls.clone(),
            playlist_id: String::new(),
            playlist_name: "Drive".into(),
        };
        let (id, name, note) = make_playlist(&req, "Drive", "Playlist", &[first.clone(), second.clone()]);
        assert!(note.is_empty());
        assert_eq!(name, "Drive");
        let filed: Vec<_> = store.playlist_items(&id).unwrap().into_iter().map(|item| item.media_id).collect();
        assert_eq!(filed, vec![first.clone(), second.clone()]);
        let third = keep_audio(&store, &root, &station.id, &user.id, 1024, bytes, "Night", "Ada").unwrap();
        let again = Begin { playlist_id: id.clone(), playlist_name: name, ..req };
        let (same, _, note) = add_existing(&again, &[third.clone()]);
        assert_eq!(same, id);
        assert!(note.is_empty());
        let filed: Vec<_> = store.playlist_items(&id).unwrap().into_iter().map(|item| item.media_id).collect();
        assert_eq!(filed, vec![first, second, third]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redirects_cannot_leave_the_allowlist() {
        let next = redirect_stays("https://open.spotify.com/playlist/3333333333333333333333", "https://open.spotify.com/embed/playlist/3333333333333333333333").unwrap();
        assert!(next.starts_with("https://open.spotify.com/"));
        assert!(redirect_stays("https://open.spotify.com/playlist/3333333333333333333333", "/embed/playlist/3333333333333333333333").unwrap().contains("open.spotify.com/embed/"));
        assert_eq!(
            redirect_stays("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "https://music.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx").unwrap(),
            "https://music.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx"
        );
        assert!(redirect_stays("https://open.spotify.com/track/1111111111111111111111", "https://evil.example/x").is_err());
        assert!(redirect_stays("https://open.spotify.com/track/1111111111111111111111", "https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_err());
        assert_eq!(
            redirect_stays("https://www.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx", "file:///etc/passwd").unwrap_err(),
            Error::Invalid("file URLs are not allowed".into())
        );
        assert!(redirect_stays("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "https://evil.example/steal").is_err());
    }

    #[test]
    fn proxy_is_absent_from_a_non_import_request() {
        let proxy = Proxy {
            mode: ProxyMode::Http,
            host: "proxy.example".into(),
            port: 8888,
            username: "alice".into(),
            password: "s3cret-pass".into(),
        };
        let token = base64::engine::general_purpose::STANDARD.encode("alice:s3cret-pass");
        for kind in [NetKind::Relay, NetKind::Hls, NetKind::Icecast, NetKind::TeamSpeak] {
            let host = if kind == NetKind::TeamSpeak { "voice.example" } else { "radio.example" };
            let port = if kind == NetKind::TeamSpeak { 9987 } else { 80 };
            assert_eq!(connect_host(kind, host, port, &proxy), (host.to_string(), port));
            assert!(!kind.uses_import_proxy());
        }
        assert_eq!(connect_host(NetKind::Spotify, "open.spotify.com", 443, &proxy), ("proxy.example".into(), 8888));
        assert_eq!(connect_host(NetKind::YtDlp, "www.youtube.com", 443, &proxy), ("proxy.example".into(), 8888));

        let relay = non_import_request(NetKind::Relay, "http://radio.example/live", &proxy).unwrap();
        let hls = non_import_request(NetKind::Hls, "http://radio.example/live/index.m3u8", &proxy).unwrap();
        let icecast = non_import_request(NetKind::Icecast, "http://radio.example:80/live", &proxy).unwrap();
        let voice = non_import_request(NetKind::TeamSpeak, "http://voice.example/channel", &proxy).unwrap();
        for req in [&relay, &hls, &icecast, &voice] {
            assert!(!req.contains("proxy.example"), "{req}");
            assert!(!req.contains("s3cret-pass"), "{req}");
            assert!(!req.contains(&token), "{req}");
            assert!(!req.to_ascii_lowercase().contains("proxy"), "{req}");
        }
        assert!(relay.starts_with("GET /live HTTP/1.0\r\n"));
        let preface = http_connect_request(&proxy, "open.spotify.com", 443);
        assert!(preface.contains("CONNECT open.spotify.com:443"));
        assert!(preface.contains(&token));
        assert!(!relay.contains("CONNECT"));
    }

    #[test]
    fn ytdlp_argument_list_is_not_a_shell() {
        let proxy = Proxy {
            mode: ProxyMode::Socks5,
            host: "proxy.example".into(),
            port: 1080,
            username: "alice".into(),
            password: "s3cret-pass".into(),
        };
        let url = "https://music.youtube.com/playlist?list=PLabcdefghijklmnopqrstuvwx";
        let argv = list_argv("yt-dlp", url, Some(&proxy), &YtCookies::default());
        assert_not_shell(&argv);
        assert!(argv.args.iter().any(|arg| arg == url));
        assert!(argv.args.windows(2).any(|w| w[0] == "--" && w[1] == url));
        let proxy_arg = argv.args.windows(2).find(|w| w[0] == "--proxy").unwrap();
        assert_eq!(proxy_arg[1], "socks5://alice:s3cret-pass@proxy.example:1080");
        assert!(!proxy_arg[1].contains(' '));
        assert!(!argv.args.iter().any(|arg| arg == "--cookies" || arg == "--cookies-from-browser"));

        let nasty = "/tmp/a b/$(rm).%(ext)s";
        let download = download_argv("yt-dlp", "https://www.youtube.com/watch?v=dQw4w9WgXcQ", nasty, 1024, None, &YtCookies::default());
        assert_not_shell(&download);
        assert!(download.args.iter().any(|arg| arg == nasty));
        assert!(download.args.iter().any(|arg| arg == "https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(!download.args.windows(2).any(|w| w[0] == "--proxy"));
        assert!(!download.args.iter().any(|arg| arg == "--cookies" || arg == "--cookies-from-browser"));

        let query = search_query("Ada; rm -rf /", "Silver $(id)");
        assert!(query.starts_with("ytsearch5:"));
        assert!(!query.contains('$'));
        let search = search_argv("/opt/yt dl/yt-dlp", &query, Some(&proxy), &YtCookies::default());
        assert_eq!(search.program, "/opt/yt dl/yt-dlp");
        assert_not_shell(&search);
        assert!(search.args.iter().any(|arg| arg == &query));
        let rendered = format!("{:?}", search.command());
        assert!(rendered.contains("yt-dlp") || rendered.contains("yt dl"));
        assert!(!rendered.contains("sh -c") && !rendered.contains("cmd /c"));
    }

    #[test]
    fn cookies_are_on_every_ytdlp_call_and_not_a_shell() {
        let proxy = Proxy {
            mode: ProxyMode::Http,
            host: "proxy.example".into(),
            port: 8888,
            username: String::new(),
            password: String::new(),
        };
        let page = "https://www.youtube.com/watch?v=ePsqyPMIg6I";
        let query = "ytsearch5:Chappell Roan My Kink Is Karma";
        let output = "/tmp/a b/audio.%(ext)s";
        let none = YtCookies::default();
        for argv in [
            list_argv("yt-dlp", page, Some(&proxy), &none),
            download_argv("yt-dlp", page, output, 1024, Some(&proxy), &none),
            search_argv("yt-dlp", query, Some(&proxy), &none),
        ] {
            assert_not_shell(&argv);
            assert!(argv.args.windows(2).any(|w| w[0] == "--proxy"));
            assert!(!argv.args.iter().any(|arg| arg == "--cookies" || arg == "--cookies-from-browser"));
            let joined = argv.args.join(" ");
            assert!(!joined.contains("sh ") && !joined.contains("cmd /c"));
        }

        let file = YtCookies { file: "/var/lib/navacast/my cookies/$(id).txt".into(), browser: Some(Browser::Chrome) };
        for argv in [
            list_argv("yt-dlp", page, Some(&proxy), &file),
            download_argv("yt-dlp", page, output, 1024, None, &file),
            search_argv("yt-dlp", query, Some(&proxy), &file),
        ] {
            assert_not_shell(&argv);
            let pair = argv.args.windows(2).find(|w| w[0] == "--cookies").unwrap();
            assert_eq!(pair[1], "/var/lib/navacast/my cookies/$(id).txt");
            assert!(!argv.args.iter().any(|arg| arg == "--cookies-from-browser"));
            assert_eq!(argv.args.iter().filter(|arg| *arg == "--cookies").count(), 1);
            let rendered = format!("{:?}", argv.command());
            assert!(!rendered.contains("sh -c") && !rendered.contains("cmd /c"));
            assert!(rendered.contains("yt-dlp"));
        }

        let browser = YtCookies { file: String::new(), browser: Some(Browser::Firefox) };
        for argv in [
            list_argv("yt-dlp", page, None, &browser),
            download_argv("yt-dlp", page, output, 1024, None, &browser),
            search_argv("yt-dlp", query, None, &browser),
        ] {
            assert_not_shell(&argv);
            let pair = argv.args.windows(2).find(|w| w[0] == "--cookies-from-browser").unwrap();
            assert_eq!(pair[1], "firefox");
            assert!(!argv.args.iter().any(|arg| arg == "--cookies"));
        }
    }

    #[test]
    fn youtube_signin_stays_one_line_and_hides_the_cookies_file() {
        let cookies = YtCookies { file: "/var/lib/navacast/youtube-cookies.txt".into(), browser: None };
        let faq = "ERROR: [youtube] ePsqyPMIg6I: Sign in to confirm you’re not a bot. Use --cookies-from-browser or --cookies for the authentication. See https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp for how to manually pass cookies. Also see https://github.com/yt-dlp/yt-dlp/wiki/Extractors#exporting-youtube-cookies for tips on effectively exporting YouTube cookies";
        let msg = ytdlp_error(1, faq.as_bytes(), &Proxy::default(), &cookies);
        assert_eq!(msg, YOUTUBE_SIGN_IN);
        assert!(!msg.contains("github.com"));
        assert!(!msg.contains("FAQ"));
        assert!(!msg.contains("youtube-cookies"));
        assert!(!msg.contains("--cookies"));
        assert_eq!(present_job_error(faq), YOUTUBE_SIGN_IN);

        let leaked = ytdlp_error(1, b"ERROR: unable to read /var/lib/navacast/youtube-cookies.txt", &Proxy::default(), &cookies);
        assert!(!leaked.contains("youtube-cookies"));
        assert!(!leaked.contains("/var/lib"));
        let dump = ".youtube.com\tTRUE\t/\tTRUE\t1700000000\tSID\tsecret-cookie-value\n";
        let hidden = ytdlp_error(1, dump.as_bytes(), &Proxy::default(), &cookies);
        assert!(!hidden.contains("secret-cookie-value"));
        assert!(!hidden.contains("SID"));
        assert_eq!(hidden, "yt-dlp failed");
    }

    #[test]
    fn cookies_file_is_not_returned_and_must_be_a_file() {
        let dir = scratch("cookies");
        let store = Store::open(&dir.join("r.db")).unwrap();
        let cookie = dir.join("cookies.txt");
        std::fs::write(&cookie, b"# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tsecret-cookie-value\n").unwrap();
        let body = json!({
            "ytdlp_path": "yt-dlp",
            "cookies_file": cookie,
            "cookies_browser": "Chrome",
            "proxy": {"mode": "off"}
        });
        let (public, detail) = update_settings(&store, &body).unwrap();
        let text = public.to_string();
        assert!(public["cookies_file_set"].as_bool().unwrap());
        assert_eq!(public["cookies_browser"], "chrome");
        assert!(!text.contains("secret-cookie-value"));
        assert!(!text.contains("cookies.txt"));
        assert!(!text.contains("Netscape"));
        assert!(!detail.contains("secret-cookie-value"));
        assert!(!detail.contains("cookies.txt"));
        assert!(detail.contains("cookies_file_set=true"));
        assert!(detail.contains("browser=chrome"));
        let loaded = load_settings(&store).unwrap();
        assert_eq!(loaded.cookies_file, cookie.to_string_lossy());
        assert_eq!(loaded.cookies_browser, Some(Browser::Chrome));
        assert!(cookies_file_ready(&loaded.cookies_file).is_ok());

        let (kept, _) = update_settings(&store, &json!({"cookies_file": ""})).unwrap();
        assert!(kept["cookies_file_set"].as_bool().unwrap());
        assert_eq!(load_settings(&store).unwrap().cookies_file, cookie.to_string_lossy());
        update_settings(&store, &json!({"clear_cookies_file": true, "cookies_browser": ""})).unwrap();
        let cleared = load_settings(&store).unwrap();
        assert!(cleared.cookies_file.is_empty());
        assert!(cleared.cookies_browser.is_none());
        assert!(cookies_file_ready("").is_ok());

        let missing = dir.join("no-such-cookies.txt");
        let err = cookies_file_ready(&missing.to_string_lossy()).unwrap_err();
        let err = err.to_string();
        assert_eq!(err, COOKIES_MISSING);
        assert!(!err.contains("no-such-cookies"));
        let err = cookies_file_ready(&dir.to_string_lossy()).unwrap_err();
        assert_eq!(err.to_string(), COOKIES_NOT_FILE);
        assert!(update_settings(&store, &json!({"cookies_file": "-cookies.txt"})).is_err());
        assert!(update_settings(&store, &json!({"cookies_browser": "safari"})).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    fn assert_not_shell(argv: &Argv) {
        for shell in ["sh", "bash", "cmd", "cmd.exe", "powershell", "powershell.exe", "pwsh", "pwsh.exe"] {
            assert!(!argv.program.eq_ignore_ascii_case(shell));
        }
        assert!(!argv.args.iter().any(|arg| arg == "-c" || arg == "/c" || arg == "-Command"));
        assert!(argv.args.len() > 3);
        let cmd = argv.command();
        let rendered = format!("{cmd:?}");
        assert!(rendered.contains(&argv.program) || rendered.contains("yt-dlp") || rendered.contains("yt dl"));
    }

    #[test]
    fn spotify_metadata_is_title_and_artist_only() {
        let body = r#"{"props":{"pageProps":{"state":{"data":{"entity":{"type":"playlist","name":"Night Drive","trackList":[{"title":"Silver","subtitle":"Ada"},{"title":"Gold","subtitle":"Bea"}]}}}}}}"#;
        let doc = parse_spotify_body(body).unwrap();
        assert_eq!(doc.name, "Night Drive");
        assert_eq!(doc.tracks, vec![
            SpotTrack { title: "Silver".into(), artist: "Ada".into() },
            SpotTrack { title: "Gold".into(), artist: "Bea".into() },
        ]);
        let html = format!(r#"<html><script id="__NEXT_DATA__" type="application/json">{body}</script></html>"#);
        assert_eq!(parse_spotify_body(&html).unwrap().tracks.len(), 2);
        let track = r#"{"provider_name":"Spotify","type":"rich","title":"Silver","author_name":"Ada"}"#;
        assert_eq!(parse_spotify_body(track).unwrap().tracks, vec![SpotTrack { title: "Silver".into(), artist: "Ada".into() }]);
        assert!(parse_spotify_body("<html>sign in</html>").is_err());
    }

    #[test]
    fn missing_youtube_match_is_skipped() {
        let entries = vec![
            YtItem { id: "aaaaaaaaaaa".into(), title: "Something else".into(), channel: "Other".into(), page: String::new() },
            YtItem { id: "not-an-id".into(), title: "Silver".into(), channel: "Ada".into(), page: String::new() },
        ];
        assert!(pick_candidate(&entries, "Silver", "Ada").is_none());
        let entries = vec![YtItem { id: "abcdefghijk".into(), title: "Silver (audio)".into(), channel: "Ada".into(), page: String::new() }];
        assert_eq!(pick_candidate(&entries, "Silver", "Ada").as_deref(), Some("abcdefghijk"));
    }

    #[test]
    fn proxy_password_is_stored_and_not_returned() {
        let dir = scratch("proxy");
        let store = Store::open(&dir.join("r.db")).unwrap();
        let body = json!({
            "ytdlp_path": "yt-dlp",
            "proxy": {"mode": "socks5", "host": "proxy.example", "port": 1080, "username": "alice", "password": "s3cret-pass"}
        });
        let (public, detail) = update_settings(&store, &body).unwrap();
        let text = public.to_string();
        assert!(!text.contains("s3cret-pass"));
        assert!(text.contains("\"password_set\":true"));
        assert!(!detail.contains("s3cret-pass"));
        assert!(detail.contains("password_set=true"));
        assert!(detail.contains("proxy=socks5"));
        let loaded = load_settings(&store).unwrap();
        assert_eq!(loaded.proxy.password, "s3cret-pass");
        let (kept, _) = update_settings(&store, &json!({"proxy": {"mode": "socks5", "host": "proxy.example", "port": 1080, "password": ""}})).unwrap();
        assert!(!kept.to_string().contains("s3cret-pass"));
        assert_eq!(load_settings(&store).unwrap().proxy.password, "s3cret-pass");
        update_settings(&store, &json!({"proxy": {"clear_password": true, "mode": "off"}})).unwrap();
        assert!(load_settings(&store).unwrap().proxy.password.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_users_import_is_hidden() {
        let hub = Hub::shared();
        let mut guard = hub.lock();
        for (id, user) in [("job-a", "user-a"), ("job-b", "user-b")] {
            guard.order.push_back(id.into());
            guard.jobs.insert(id.into(), Job {
                id: id.into(),
                user_id: user.into(),
                station_id: "station".into(),
                url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                source: "youtube".into(),
                status: "running".into(),
                current: String::new(),
                error: String::new(),
                note: String::new(),
                playlist_id: String::new(),
                playlist_name: String::new(),
                items: Vec::new(),
            });
        }
        drop(guard);
        let visible: Vec<_> = hub.list_for("user-a").iter().map(|job| job["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(visible, vec!["job-a".to_string()]);
        assert!(hub.get_for("user-a", "job-b").is_none());
        assert!(hub.get_for("user-b", "job-a").is_none());
    }

    #[test]
    fn library_quota_blocks_the_next_track() {
        let dir = scratch("quota");
        let store = Store::open(&dir.join("r.db")).unwrap();
        let user = store.create_user("ada", "x", "user").unwrap();
        let mut account = store.user_by_id(&user.id).unwrap().unwrap();
        account.max_tracks = Some(1);
        store.save_account(&account).unwrap();
        let station = store.create_station(&user.id, "Night", "night", "", "").unwrap();
        let root = dir.join("media");
        fs::create_dir_all(&root).unwrap();
        let bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00TRACK!!";
        let id = keep_audio(&store, &root, &station.id, &user.id, 1024, bytes, "Silver", "Ada").unwrap();
        assert!(media::valid_id(&id));
        let err = keep_audio(&store, &root, &station.id, &user.id, 1024, bytes, "Gold", "Bea").unwrap_err();
        assert!(matches!(err, Error::Forbidden(_)), "{err}");
        assert_eq!(store.search_media(&station.id, "").unwrap().len(), 1);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        account.max_tracks = None;
        account.max_library_bytes = Some(8);
        store.save_account(&account).unwrap();
        let err = keep_audio(&store, &root, &station.id, &user.id, 1024, bytes, "Gold", "Bea").unwrap_err();
        assert!(matches!(err, Error::Forbidden(_)), "{err}");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    fn scratch(label: &str) -> PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("navacast-sources-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
