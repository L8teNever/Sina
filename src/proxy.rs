//! Reicht Streams (HLS-Playlists, Segmente, MP4) und Cover über den Server weiter.
//! Nötig, wenn der Hoster nur mit passendem Referer oder nur von der Server-Adresse aus antwortet.
//! Schutz: es werden nur öffentliche Adressen angesprochen (kein Zugriff aufs interne Netz).
//!
//! Server-Puffer: HLS-Segmente werden im Arbeitsspeicher des Servers zwischengespeichert und die
//! nächsten Segmente einer Playlist automatisch im Hintergrund übers VPN vorgeladen (Prefetch).
//! Dadurch kommen Segmente im Heimnetz sofort aus dem RAM des HomeServers, ohne jedes Mal auf das VPN zu warten.

use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::{Query, State},
    http::{header, HeaderMap, HeaderName, StatusCode},
    response::{IntoResponse, Response},
};
use regex::{Captures, Regex};
use serde::Deserialize;
use tokio::sync::Notify;
use url::Url;

use crate::{AppState, UA};

static URI_ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"URI="([^"]+)""#).unwrap());

/// Höchstens so viel RAM für vorgeladene/gepufferte Segmente auf dem Server (~320 MB).
const SEG_CACHE_MAX_BYTES: usize = 320 * 1024 * 1024;
/// Einzelnes Segment nur puffern, wenn es höchstens 20 MB groß ist ( keine ganzen MP4-Filme in den RAM ziehen).
const SEG_MAX_BYTES: usize = 20 * 1024 * 1024;
/// So lange bleibt ein Segment im Server-Puffer gültig.
const SEG_TTL: Duration = Duration::from_secs(180);
/// Wie viele folgende Segmente einer Playlist der Server im Voraus übers VPN in den RAM lädt.
/// Mehrere Segmente parallel gleichen die hohe Latenz des VPN aus (eine einzelne Verbindung schafft dort nur einen Bruchteil).
const PREFETCH_AHEAD: usize = 10;
/// Höchstens so viele Hintergrund-Prefetches gleichzeitig.
const PREFETCH_CONCURRENCY: usize = 6;
/// So viele Segmente lädt der Server direkt nach dem Abruf einer Medien-Playlist vor (schneller Start).
const PREFETCH_START: usize = 6;

#[derive(Clone)]
struct CachedSeg {
    at: Instant,
    ctype: String,
    bytes: Bytes,
}

#[derive(Default)]
struct SegStore {
    map: HashMap<String, CachedSeg>,
    order: VecDeque<String>,
    total_bytes: usize,
    inflight: HashMap<String, Arc<Notify>>,
    last_playlist: HashMap<String, (Instant, Vec<String>)>,
}

static SEG_STORE: LazyLock<Mutex<SegStore>> = LazyLock::new(Default::default);
static PREFETCH_SEM: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(PREFETCH_CONCURRENCY));

fn seg_key(url: &str, referer: &str) -> String {
    format!("{referer}\n{url}")
}

fn cache_get(key: &str) -> Option<CachedSeg> {
    let mut s = SEG_STORE.lock().ok()?;
    if let Some(c) = s.map.get(key) {
        if c.at.elapsed() < SEG_TTL {
            return Some(c.clone());
        }
    }
    if let Some(old) = s.map.remove(key) {
        s.total_bytes = s.total_bytes.saturating_sub(old.bytes.len());
    }
    None
}

fn cache_put(key: String, ctype: String, bytes: Bytes) {
    if bytes.is_empty() || bytes.len() > SEG_MAX_BYTES {
        return;
    }
    let Ok(mut s) = SEG_STORE.lock() else { return };
    if let Some(old) = s.map.remove(&key) {
        s.total_bytes = s.total_bytes.saturating_sub(old.bytes.len());
    }
    while s.total_bytes + bytes.len() > SEG_CACHE_MAX_BYTES {
        let Some(k) = s.order.pop_front() else { break };
        if let Some(old) = s.map.remove(&k) {
            s.total_bytes = s.total_bytes.saturating_sub(old.bytes.len());
        }
    }
    s.total_bytes += bytes.len();
    s.order.push_back(key.clone());
    s.map.insert(key, CachedSeg { at: Instant::now(), ctype, bytes });
}

/// Merkt sich die Segment-Reihenfolge einer Medien-Playlist, damit beim Abruf von Segment N
/// automatisch Segment N+1 .. N+PREFETCH_AHEAD im Hintergrund geladen werden.
fn remember_playlist_segments(text: &str, base: &Url, referer: &str) {
    // Master-Playlists (#EXT-X-STREAM-INF) überspringen – wir wollen nur echte Segment-Listen
    if text.contains("#EXT-X-STREAM-INF") {
        return;
    }
    let mut urls = Vec::new();
    for l in text.lines() {
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Ok(u) = base.join(t) {
            if matches!(u.scheme(), "http" | "https") {
                urls.push(u.to_string());
            }
        }
    }
    if urls.len() < 2 {
        return;
    }
    let Ok(mut s) = SEG_STORE.lock() else { return };
    s.last_playlist.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(600));
    if s.last_playlist.len() > 24 {
        s.last_playlist.clear();
    }
    s.last_playlist.insert(format!("{referer}\n{}", base.as_str()), (Instant::now(), urls));
}

/// Sucht die nächsten Segmente nach `current_url` in den bekannten Playlists heraus.
fn next_segments_to_prefetch(current_url: &str, referer: &str) -> Vec<String> {
    let Ok(s) = SEG_STORE.lock() else { return Vec::new() };
    for (k, (at, list)) in s.last_playlist.iter() {
        if at.elapsed() >= Duration::from_secs(600) || !k.starts_with(&format!("{referer}\n")) {
            continue;
        }
        if let Some(pos) = list.iter().position(|u| u == current_url) {
            return list
                .iter()
                .skip(pos + 1)
                .take(PREFETCH_AHEAD)
                .filter(|u| {
                    let key = seg_key(u, referer);
                    !s.map.contains_key(&key) && !s.inflight.contains_key(&key)
                })
                .cloned()
                .collect();
        }
    }
    Vec::new()
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_documentation()
                || o[0] == 0
                || o[0] >= 240
                || (o[0] == 100 && (o[1] & 0xc0) == 64))
        }
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return is_public(IpAddr::V4(m));
            }
            let s0 = v.segments()[0];
            !(v.is_loopback() || v.is_unspecified() || (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80)
        }
    }
}

/// Prüft, dass die Adresse http(s) ist und nur auf öffentliche IPs zeigt.
/// Ist ein ausgehender Proxy (VPN) eingestellt?
pub fn proxy_active() -> bool {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.trim().is_empty()).unwrap_or(false))
}

/// Eigener Client für DNS-over-HTTPS (geht wie alles andere über den Proxy aus der Umgebung).
static DOH: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder().timeout(std::time::Duration::from_secs(8)).build().expect("DoH-Client")
});
type DnsCache = std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Vec<IpAddr>)>>;
static DNS_CACHE: LazyLock<DnsCache> = LazyLock::new(Default::default);

async fn doh_lookup(host: &str) -> Result<Vec<IpAddr>, String> {
    if let Some((at, ips)) = DNS_CACHE.lock().ok().and_then(|m| m.get(host).cloned()) {
        if at.elapsed() < std::time::Duration::from_secs(900) {
            return Ok(ips);
        }
    }
    let (v4, v6) = tokio::join!(
        async {
            let url = format!("https://cloudflare-dns.com/dns-query?name={host}&type=A");
            let r = DOH.get(&url).header(header::ACCEPT, "application/dns-json").send().await.ok()?;
            r.json::<serde_json::Value>().await.ok()
        },
        async {
            let url = format!("https://cloudflare-dns.com/dns-query?name={host}&type=AAAA");
            let r = DOH.get(&url).header(header::ACCEPT, "application/dns-json").send().await.ok()?;
            r.json::<serde_json::Value>().await.ok()
        }
    );
    let mut ips = Vec::new();
    for v in [v4, v6].into_iter().flatten() {
        for a in v["Answer"].as_array().into_iter().flatten() {
            if let Some(ip) = a["data"].as_str().and_then(|d| d.parse::<IpAddr>().ok()) {
                ips.push(ip);
            }
        }
    }
    if ips.is_empty() {
        return Err(format!("Name nicht auflösbar: {host}"));
    }
    if let Ok(mut m) = DNS_CACHE.lock() {
        if m.len() > 500 {
            m.clear();
        }
        m.insert(host.to_string(), (std::time::Instant::now(), ips.clone()));
    }
    Ok(ips)
}

pub async fn check_public(url: &str) -> Result<(), String> {
    let u = Url::parse(url).map_err(|_| "Ungültige Adresse".to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("Nur http(s) erlaubt".into());
    }
    let host = u.host_str().ok_or("Adresse ohne Host")?;
    let port = u.port_or_known_default().unwrap_or(443);
    let ips: Vec<IpAddr> = if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        vec![ip]
    } else if proxy_active() {
        // Mit VPN: Namen über DNS-over-HTTPS durch den Proxy auflösen, damit auch DNS nicht am VPN vorbei geht.
        doh_lookup(host).await?
    } else {
        tokio::net::lookup_host((host, port))
            .await
            .map_err(|e| format!("Name nicht auflösbar: {e}"))?
            .map(|a| a.ip())
            .collect()
    };
    if ips.is_empty() || ips.iter().any(|ip| !is_public(*ip)) {
        return Err("Diese Adresse ist nicht erlaubt".into());
    }
    Ok(())
}

fn plain(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, msg.into()).into_response()
}

fn prox(base: &Url, target: &str, referer: &str) -> String {
    match base.join(target) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => format!(
            "/api/hls?u={}&r={}",
            urlencoding::encode(u.as_str()),
            urlencoding::encode(referer)
        ),
        _ => target.to_string(),
    }
}

/// Alle Adressen in der Playlist so umschreiben, dass sie wieder über /api/hls laufen.
pub fn rewrite_playlist(text: &str, base: &Url, referer: &str) -> String {
    text.lines()
        .map(|l| {
            let t = l.trim();
            if t.is_empty() {
                String::new()
            } else if t.starts_with('#') {
                URI_ATTR
                    .replace_all(t, |c: &Captures| format!("URI=\"{}\"", prox(base, &c[1], referer)))
                    .to_string()
            } else {
                prox(base, t, referer)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Deserialize)]
pub struct HlsQ {
    u: String,
    r: Option<String>,
}

async fn send_upstream(
    st: &AppState,
    orig_url: &str,
    referer: &str,
    range: Option<&axum::http::HeaderValue>,
) -> Result<(reqwest::Response, String), (StatusCode, String)> {
    let mut url = orig_url.to_string();
    for _ in 0..5 {
        if let Err(e) = check_public(&url).await {
            return Err((StatusCode::FORBIDDEN, e));
        }
        let mut rq = st.raw.get(&url).header(header::USER_AGENT, UA).header(header::ACCEPT, "*/*");
        if !referer.is_empty() {
            rq = rq.header(header::REFERER, referer);
            if let Ok(o) = Url::parse(referer) {
                rq = rq.header(header::ORIGIN, o.origin().ascii_serialization());
            }
        }
        if let Some(r) = range {
            rq = rq.header(header::RANGE, r.clone());
        }
        let resp = match rq.send().await {
            Ok(r) => r,
            Err(e) => return Err((StatusCode::BAD_GATEWAY, format!("Stream nicht erreichbar: {e}"))),
        };
        if resp.status().is_redirection() {
            let Some(loc) = resp.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err((StatusCode::BAD_GATEWAY, "Weiterleitung ohne Ziel".into()));
            };
            let Ok(next) = Url::parse(&url).and_then(|b| b.join(loc)) else {
                return Err((StatusCode::BAD_GATEWAY, "Ungültige Weiterleitung".into()));
            };
            url = next.to_string();
            continue;
        }
        return Ok((resp, url));
    }
    Err((StatusCode::BAD_GATEWAY, "Zu viele Weiterleitungen".into()))
}

struct InflightGuard {
    key: String,
    notify: Arc<Notify>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = SEG_STORE.lock() {
            s.inflight.remove(&self.key);
        }
        self.notify.notify_waiters();
    }
}

/// Lädt ein Segment im Hintergrund in den Server-RAM-Puffer.
async fn prefetch_one(st: Arc<AppState>, url: String, referer: String) {
    let key = seg_key(&url, &referer);
    if cache_get(&key).is_some() {
        return;
    }
    let Ok(_permit) = PREFETCH_SEM.acquire().await else { return };
    let guard = {
        let Ok(mut s) = SEG_STORE.lock() else { return };
        if s.map.contains_key(&key) || s.inflight.contains_key(&key) {
            return;
        }
        let n = Arc::new(Notify::new());
        s.inflight.insert(key.clone(), n.clone());
        InflightGuard { key: key.clone(), notify: n }
    };
    let Ok((resp, final_url)) = send_upstream(&st, &url, &referer, None).await else { return };
    if !resp.status().is_success() {
        return;
    }
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp2t")
        .to_string();
    let path_is_m3u8 = Url::parse(&final_url).map(|u| u.path().ends_with(".m3u8")).unwrap_or(false);
    if ctype.contains("mpegurl") || path_is_m3u8 {
        return;
    }
    if resp.content_length().is_some_and(|l| l as usize > SEG_MAX_BYTES) {
        return;
    }
    if let Ok(bytes) = resp.bytes().await {
        if bytes.len() <= SEG_MAX_BYTES && !bytes.trim_ascii_start().starts_with(b"#EXTM3U") {
            cache_put(key, ctype, bytes);
        }
    }
    drop(guard);
}

fn spawn_prefetch(st: &Arc<AppState>, current_url: &str, referer: &str) {
    for next_url in next_segments_to_prefetch(current_url, referer) {
        let st = st.clone();
        let r = referer.to_string();
        tokio::spawn(async move {
            prefetch_one(st, next_url, r).await;
        });
    }
}

fn cached_response(c: CachedSeg) -> Response {
    let mut b = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, c.bytes.len())
        .header("x-sina-cache", "HIT");
    if !c.ctype.is_empty() {
        b = b.header(header::CONTENT_TYPE, c.ctype);
    }
    b.body(Body::from(c.bytes))
        .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "Fehler"))
}

pub async fn hls(State(st): State<Arc<AppState>>, headers: HeaderMap, Query(q): Query<HlsQ>) -> Response {
    let referer = q.r.clone().unwrap_or_default();
    let range = headers.get(header::RANGE);
    let key = seg_key(&q.u, &referer);

    // 1. Ohne Range-Header: direkt aus dem Server-RAM liefern, falls schon gepuffert (oder gerade im Prefetch)
    if range.is_none() {
        if let Some(c) = cache_get(&key) {
            spawn_prefetch(&st, &q.u, &referer);
            return cached_response(c);
        }
        // Läuft für genau dieses Segment schon ein Prefetch, kurz darauf warten statt doppelt übers VPN zu laden
        let wait_notify = SEG_STORE.lock().ok().and_then(|s| s.inflight.get(&key).cloned());
        if let Some(n) = wait_notify {
            let _ = tokio::time::timeout(Duration::from_secs(6), n.notified()).await;
            if let Some(c) = cache_get(&key) {
                spawn_prefetch(&st, &q.u, &referer);
                return cached_response(c);
            }
        }
    }

    let (resp, final_url) = match send_upstream(&st, &q.u, &referer, range).await {
        Ok(x) => x,
        Err((code, msg)) => return plain(code, msg),
    };
    forward(st, resp, &q.u, &final_url, &referer, range.is_some()).await
}

async fn forward(
    st: Arc<AppState>,
    resp: reqwest::Response,
    orig_url: &str,
    url: &str,
    referer: &str,
    has_range: bool,
) -> Response {
    let status = resp.status();
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let path_is_m3u8 = Url::parse(url).map(|u| u.path().ends_with(".m3u8")).unwrap_or(false);
    let looks_playlist = ctype.contains("mpegurl") || path_is_m3u8;
    let small = resp.content_length().map(|l| l < 2_000_000).unwrap_or(false);
    let maybe = !looks_playlist
        && small
        && (ctype.is_empty() || ctype.starts_with("text/") || ctype.contains("octet-stream"));

    if status.is_success() && (looks_playlist || maybe) {
        let Ok(bytes) = resp.bytes().await else {
            return plain(StatusCode::BAD_GATEWAY, "Antwort abgebrochen");
        };
        let is_list = bytes.iter().find(|b| !b.is_ascii_whitespace()).is_some() && bytes.trim_ascii_start().starts_with(b"#EXTM3U");
        if is_list {
            let text = String::from_utf8_lossy(&bytes).to_string();
            let base = Url::parse(url).unwrap_or_else(|_| Url::parse("https://invalid.invalid/").unwrap());
            remember_playlist_segments(&text, &base, referer);
            // Erste Segmente einer frisch geladenen Medien-Playlist sofort im Hintergrund vorladen
            if let Ok(s) = SEG_STORE.lock() {
                if let Some((_, list)) = s.last_playlist.get(&format!("{referer}\n{}", base.as_str())) {
                    let first_few: Vec<String> = list.iter().take(PREFETCH_START).cloned().collect();
                    drop(s);
                    for u in first_few {
                        let st = st.clone();
                        let r = referer.to_string();
                        tokio::spawn(async move {
                            prefetch_one(st, u, r).await;
                        });
                    }
                }
            }
            let body = rewrite_playlist(&text, &base, referer);
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                .header(header::CACHE_CONTROL, "no-store")
                .body(Body::from(body))
                .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "Fehler"));
        }
        if !has_range && bytes.len() <= SEG_MAX_BYTES {
            cache_put(seg_key(orig_url, referer), ctype.clone(), bytes.clone());
            spawn_prefetch(&st, orig_url, referer);
        }
        let mut b = Response::builder().status(status);
        if !ctype.is_empty() {
            b = b.header(header::CONTENT_TYPE, ctype);
        }
        return b
            .body(Body::from(bytes))
            .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "Fehler"));
    }

    // Normales HLS-Segment (kein Range, <= 20 MB): auf dem Server puffern + nächste Segmente vorladen
    let can_cache_seg = !has_range
        && status == StatusCode::OK
        && resp.content_length().map(|l| (l as usize) <= SEG_MAX_BYTES).unwrap_or(true);
    if can_cache_seg {
        spawn_prefetch(&st, orig_url, referer);
        return stream_and_cache(resp, seg_key(orig_url, referer), ctype);
    }

    let mut b = Response::builder().status(status);
    let names: [HeaderName; 4] = [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES];
    for name in names {
        if let Some(v) = resp.headers().get(&name) {
            b = b.header(name, v.clone());
        }
    }
    b.body(Body::from_stream(resp.bytes_stream()))
        .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "Fehler"))
}

/// Reicht ein Segment sofort Stück für Stück an den Browser weiter (das erste Byte kommt ohne Warten aufs ganze
/// Segment) und legt es nebenbei im RAM-Puffer ab. Bricht der Browser ab, lädt der Server trotzdem fertig,
/// damit der nächste Versuch aus dem Puffer kommt.
fn stream_and_cache(resp: reqwest::Response, key: String, ctype: String) -> Response {
    use futures_util::StreamExt;
    let len = resp.content_length();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let cache_ctype = ctype.clone();
    tokio::spawn(async move {
        let mut upstream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::with_capacity(len.unwrap_or(0).min(SEG_MAX_BYTES as u64) as usize);
        let mut too_big = false;
        let mut client_gone = false;
        while let Some(chunk) = upstream.next().await {
            match chunk {
                Ok(c) => {
                    if !too_big {
                        if buf.len() + c.len() > SEG_MAX_BYTES {
                            too_big = true;
                            buf = Vec::new();
                        } else {
                            buf.extend_from_slice(&c);
                        }
                    }
                    if !client_gone && tx.send(Ok(c)).await.is_err() {
                        client_gone = true;
                        if too_big {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    return;
                }
            }
        }
        let complete = len.is_none_or(|l| l as usize == buf.len());
        if !too_big && complete && !buf.trim_ascii_start().starts_with(b"#EXTM3U") {
            cache_put(key, cache_ctype, Bytes::from(buf));
        }
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) });
    let mut b = Response::builder().status(StatusCode::OK).header("x-sina-cache", "MISS");
    if let Some(l) = len {
        b = b.header(header::CONTENT_LENGTH, l);
    }
    if !ctype.is_empty() {
        b = b.header(header::CONTENT_TYPE, ctype);
    }
    b.body(Body::from_stream(body))
        .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "Fehler"))
}

#[derive(Deserialize)]
pub struct ImgQ {
    p: Option<String>,
    u: Option<String>,
}

/// Bilder über den Server (und damit übers VPN): Cover von AniWorld (Pfade unter /public/ und /media/images/), Bilder von Kinogo
/// oder Vorschaubilder von YouTube.
pub async fn img(State(st): State<Arc<AppState>>, Query(q): Query<ImgQ>) -> Response {
    let (url, referer) = if let Some(p) = q.p.as_deref() {
        if !(p.starts_with("/public/") || p.starts_with("/media/images/")) || p.contains("..") || p.len() > 300 {
            return plain(StatusCode::BAD_REQUEST, "Ungültiger Pfad");
        }
        (format!("{}{}", st.base, p), format!("{}/", st.base))
    } else if let Some(u) = q.u.as_deref() {
        let parsed = Url::parse(u).ok().filter(|x| u.len() <= 600 && x.scheme() == "https");
        let host = parsed.as_ref().and_then(|x| x.host_str()).unwrap_or("");
        if host.is_empty() {
            return plain(StatusCode::BAD_REQUEST, "Ungültige Adresse");
        }
        if host == "images.justwatch.com" && parsed.as_ref().is_some_and(|x| x.path().starts_with("/icon/")) {
            // Anbieter-Logos von JustWatch (Filme)
            (u.to_string(), "https://www.justwatch.com/".to_string())
        } else if host == "image.tmdb.org" && parsed.as_ref().is_some_and(|x| x.path().starts_with("/t/p/")) {
            // Poster und Anbieter-Logos von TMDB (Filme)
            (u.to_string(), "https://www.themoviedb.org/".to_string())
        } else if crate::yt::is_image_host(host) {
            // Vorschaubilder und Kanalbilder von YouTube
            (u.to_string(), "https://www.youtube.com/".to_string())
        } else if Some(host) == Url::parse(crate::kino::BASE).ok().as_ref().and_then(|b| b.host_str()) {
            (u.to_string(), format!("{}/", crate::kino::BASE))
        } else {
            return plain(StatusCode::BAD_REQUEST, "Ungültige Adresse");
        }
    } else {
        return plain(StatusCode::BAD_REQUEST, "Pfad fehlt");
    };
    let resp = match st.http.get(&url).header(header::USER_AGENT, UA).header(header::REFERER, referer).send().await {
        Ok(r) if r.status().is_success() => r,
        _ => return plain(StatusCode::NOT_FOUND, "Kein Bild"),
    };
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_string();
    if !ctype.starts_with("image/") {
        return plain(StatusCode::NOT_FOUND, "Kein Bild");
    }
    match resp.bytes().await {
        Ok(b) => Response::builder()
            .header(header::CONTENT_TYPE, ctype)
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(b))
            .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "Fehler")),
        Err(_) => plain(StatusCode::BAD_GATEWAY, "Bild abgebrochen"),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_ips_are_blocked() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.0.5", "172.16.0.1", "169.254.1.1", "100.64.0.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:10.0.0.1"] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "138.201.31.179", "2606:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn playlist_is_rewritten() {
        let base = Url::parse("https://cdn.example/hls/master.m3u8").unwrap();
        let src = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow/index.m3u8\n";
        let out = rewrite_playlist(src, &base, "https://voe.example/");
        assert!(out.contains("URI=\"/api/hls?u=https%3A%2F%2Fcdn.example%2Fhls%2Fkey.bin&r=https%3A%2F%2Fvoe.example%2F\""));
        assert!(out.contains("/api/hls?u=https%3A%2F%2Fcdn.example%2Fhls%2Flow%2Findex.m3u8"));
        assert!(out.starts_with("#EXTM3U"));
    }

    #[test]
    fn segment_cache_and_prefetch_plan() {
        let base = Url::parse("https://cdn.example/hls/720p/index.m3u8").unwrap();
        let media = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg0.ts\n#EXTINF:4.0,\nseg1.ts\n#EXTINF:4.0,\nseg2.ts\n#EXTINF:4.0,\nseg3.ts\n";
        remember_playlist_segments(media, &base, "https://voe.example/");
        let next = next_segments_to_prefetch("https://cdn.example/hls/720p/seg0.ts", "https://voe.example/");
        assert_eq!(
            next,
            vec![
                "https://cdn.example/hls/720p/seg1.ts",
                "https://cdn.example/hls/720p/seg2.ts",
                "https://cdn.example/hls/720p/seg3.ts"
            ]
        );
        // Ist seg1 schon im RAM-Cache, wird es nicht nochmal vorgeladen
        cache_put(
            seg_key("https://cdn.example/hls/720p/seg1.ts", "https://voe.example/"),
            "video/mp2t".into(),
            Bytes::from_static(b"1234"),
        );
        let next2 = next_segments_to_prefetch("https://cdn.example/hls/720p/seg0.ts", "https://voe.example/");
        assert_eq!(
            next2,
            vec![
                "https://cdn.example/hls/720p/seg2.ts",
                "https://cdn.example/hls/720p/seg3.ts"
            ]
        );
        let hit = cache_get(&seg_key("https://cdn.example/hls/720p/seg1.ts", "https://voe.example/")).unwrap();
        assert_eq!(&hit.bytes[..], b"1234");
    }
}
