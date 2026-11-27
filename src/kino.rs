//! Kinogo (kinogo.ec): Filmlisten, Suche, Filmseiten und Stream-Adressen.
//! Die Seiten liegen hinter Cloudflare und kommen deshalb meist über den echten Browser.
//! Abgespielt wird über den Player „nextembed“: der liefert eine normale HLS-Playlist (mit mehreren Tonspuren).

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{Query, State},
    Json,
};
use regex::Regex;
use reqwest::header::{REFERER, USER_AGENT};
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::LazyLock;
use url::Url;

use crate::{ApiError, AppState, UA};

type St = State<Arc<AppState>>;

pub const BASE: &str = "https://kinogo.ec";

const T_LIST: Duration = Duration::from_secs(1800);
const T_FILM: Duration = Duration::from_secs(3600);
const T_STREAM: Duration = Duration::from_secs(600);

/// Player derselben Familie („player-venom“, liefert `hls: "…/master.m3u8"` direkt in der Seite).
/// Kinogo wechselt die Adresse ab und zu (bis Nov. 2026 nextembed.ws, dann datavex.ws) – darum zusätzlich
/// am Seiteninhalt erkannt, siehe `stream`.
const VENOM_HOSTS: [&str; 2] = ["nextembed.ws", "datavex.ws"];

fn is_venom(host: &str) -> bool {
    VENOM_HOSTS.iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

static FILM_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/(\d+-[a-z0-9-]+)\.html").unwrap());
static HLS_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:hls|file)\s*:\s*["'](https://[^"']+\.m3u8[^"']*)["']"#).unwrap());
static ANY_M3U8: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https://[^"'\s\\]+/master\.m3u8[^"'\s\\]*"#).unwrap());
static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\((\d{4})\)\s*$").unwrap());

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("Selektor")
}

fn text(e: ElementRef) -> String {
    e.text().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn abs(u: &str) -> String {
    if u.starts_with("http") {
        u.to_string()
    } else if u.starts_with("//") {
        format!("https:{u}")
    } else if u.starts_with('/') {
        format!("{BASE}{u}")
    } else {
        String::new()
    }
}

fn img_of(e: ElementRef) -> String {
    let v = e.value();
    [v.attr("data-src"), v.attr("src")]
        .into_iter()
        .flatten()
        .find(|s| !s.starts_with("data:") && !s.starts_with("./"))
        .map(abs)
        .unwrap_or_default()
}

/// "127609-serdce-zverja"
pub fn valid_id(s: &str) -> bool {
    s.len() <= 120
        && s.split_once('-').is_some_and(|(n, rest)| {
            !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && rest.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

fn valid_cat(s: &str) -> bool {
    s.len() <= 40 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn split_title(t: &str) -> (String, String) {
    match YEAR.captures(t) {
        Some(c) => (t[..c.get(0).unwrap().start()].trim().to_string(), c[1].to_string()),
        None => (t.trim().to_string(), String::new()),
    }
}

// ---------- Parser ----------

/// Filmkarten einer Liste (Startseite, Kategorie, Suche).
pub fn parse_list(html: &str) -> Value {
    let doc = Html::parse_document(html);
    let mut cards = Vec::new();
    for s in doc.select(&sel(".shortstory")) {
        let Some(a) = s.select(&sel(".shortstory__title a")).next() else { continue };
        let Some(id) = a.value().attr("href").and_then(|h| FILM_ID.captures(h)).map(|c| c[1].to_string()) else { continue };
        let (title, year) = split_title(&text(a));
        let img = s.select(&sel(".shortstory__poster img")).next().map(img_of).unwrap_or_default();
        let mut info = std::collections::HashMap::new();
        for sp in s.select(&sel(".shortstory__info span")) {
            if let Some(b) = sp.select(&sel("b")).next() {
                let k = text(b);
                let v = text(sp).trim_start_matches(k.as_str()).trim().to_string();
                info.insert(k.trim_end_matches(':').to_string(), v);
            }
        }
        let excerpt = s.select(&sel(".excerpt")).next().map(text).unwrap_or_default();
        let kp = s.select(&sel(".film__rating .kp")).next().map(text).unwrap_or_default();
        let imdb = s.select(&sel(".film__rating .imdb")).next().map(text).unwrap_or_default();
        cards.push(json!({
            "id": id,
            "title": title,
            "year": year,
            "img": img,
            "country": info.get("Страна").cloned().unwrap_or_default(),
            "genre": info.get("Жанр").cloned().unwrap_or_default(),
            "duration": info.get("Продолжительность").cloned().unwrap_or_default(),
            "quality": info.get("Качество").cloned().unwrap_or_default(),
            "excerpt": excerpt,
            "kp": kp.trim_start_matches("KP").trim(),
            "imdb": imdb.trim_start_matches("IMDB").trim(),
        }));
    }
    let next = doc.select(&sel(".navigation a, .bot-navigation a, .pagination a")).any(|a| {
        let t = text(a).to_lowercase();
        t.contains("далее") || t.contains("позже") || t.contains("вперед") || t.contains("следующ") || t == "»" || t == ">"
    });
    json!({ "cards": cards, "next": next })
}

/// Eine Filmseite: Daten + Player-Quellen.
pub fn parse_film(html: &str) -> Option<Value> {
    let doc = Html::parse_document(html);
    let h1 = doc.select(&sel(".fullstory__title h1, article h1")).next()?;
    let (title, year) = split_title(&text(h1));
    let ld: Value = doc
        .select(&sel(r#"script[type="application/ld+json"]"#))
        .filter_map(|s| serde_json::from_str::<Value>(&s.text().collect::<String>()).ok())
        .find(|v| v["@type"] == "Movie" || v["@type"] == "TVSeries")
        .unwrap_or(Value::Null);
    let alt = ld["alternateName"].as_str().unwrap_or("").to_string();
    let img = ld["image"].as_str().map(abs).filter(|s| !s.is_empty()).unwrap_or_else(|| {
        doc.select(&sel(".movie_poster img")).next().map(img_of).unwrap_or_default()
    });
    let description = doc
        .select(&sel(".description__block"))
        .next()
        .map(text)
        .filter(|s| !s.is_empty())
        .or_else(|| ld["description"].as_str().map(str::to_string))
        .unwrap_or_default();
    let mut info = serde_json::Map::new();
    for row in doc.select(&sel(".m_info > div")) {
        if let Some(b) = row.select(&sel("b")).next() {
            let k = text(b);
            let v = text(row).trim_start_matches(k.as_str()).trim().to_string();
            if !v.is_empty() {
                info.insert(k.trim_end_matches(':').to_string(), Value::String(v));
            }
        }
    }
    let get = |k: &str| info.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let genres: Vec<String> = ld["genre"].as_array().map(|a| a.iter().filter_map(|g| g.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let names = |k: &str| -> Vec<String> {
        ld[k].as_array().map(|a| a.iter().filter_map(|p| p["name"].as_str().map(str::to_string)).collect()).unwrap_or_default()
    };
    let rate = |c: &str| doc.select(&sel(&format!(".movie_poster .rate.{c}"))).next().map(text).unwrap_or_default();
    let players: Vec<Value> = doc
        .select(&sel(".video-tabs li[data-src]"))
        .filter_map(|li| {
            let src = abs(li.value().attr("data-src")?);
            let host = Url::parse(&src).ok()?.host_str()?.to_string();
            Some(json!({ "name": text(li), "src": src, "ok": is_venom(&host), "host": host }))
        })
        .collect();
    Some(json!({
        "title": title,
        "year": year,
        "alt": alt,
        "img": img,
        "description": description,
        "country": get("Сняли в"),
        "duration": get("Длительность"),
        "quality": get("Лучшее качество"),
        "voices": get("Озвучки для вас"),
        "genres": genres,
        "actors": names("actor"),
        "directors": names("director"),
        "kp": rate("kp").trim_start_matches("КП:").trim(),
        "imdb": rate("imdb").trim_start_matches("ИМДб:").trim(),
        "serial": ld["@type"] == "TVSeries",
        "players": players,
    }))
}

/// HLS-Adresse aus der nextembed-Playerseite.
pub fn extract_nextembed(html: &str) -> Option<String> {
    let raw = HLS_URL
        .captures(html)
        .map(|c| c[1].to_string())
        .or_else(|| ANY_M3U8.find(html).map(|m| m.as_str().to_string()))?;
    Some(raw.replace("\\u0026", "&").replace("\\/", "/"))
}

// ---------- Seiten holen ----------

/// Was eine Antwort von kinogo.ec bedeutet
#[derive(Debug, PartialEq)]
pub enum Antwort {
    Ok,
    /// Cloudflare-Prüfung („Just a moment“): muss der echte Browser lösen
    Pruefung,
    /// Kinogo selbst ist down (502/503/504/52x ohne Prüfung)
    Down,
    NichtDa,
    Unklar,
}

/// Fehlerseiten von Cloudflare bzw. nginx, wenn hinter Cloudflare nichts antwortet.
pub fn is_down_page(title: &str, html: &str) -> bool {
    let t = title.to_lowercase();
    let head = html.get(..6000).unwrap_or(html).to_lowercase();
    head.contains("cf-error-details")
        || head.contains("cf-error-code")
        || ["502:", "503:", "504:", "520:", "521:", "522:", "523:", "524:", "525:", "526:"].iter().any(|c| t.contains(c))
        || t.contains("bad gateway")
        || t.contains("service unavailable")
        || t.contains("service temporarily unavailable")
        || t.contains("gateway time-out")
        || t.contains("gateway timeout")
        || t.contains("web server is down")
}

fn is_challenge_page(body: &str) -> bool {
    let b = body.get(..6000).unwrap_or(body).to_lowercase();
    // nicht „challenge-platform“: das Skript hängt Cloudflare auch an normale Seiten und Fehlerseiten
    b.contains("just a moment") || b.contains("cf-chl") || b.contains("cf_chl") || b.contains("checking your browser")
}

/// Antwort der direkten Anfrage einordnen. Die Cloudflare-Prüfung kommt oft mit 403, manchmal auch mit 503:
/// dann zählt `cf-mitigated: challenge` bzw. der Inhalt, nicht der Status.
pub fn classify(status: u16, cf_mitigated: bool, body: &str, marker: &str) -> Antwort {
    if cf_mitigated {
        return Antwort::Pruefung;
    }
    let title = body.split_once("<title>").and_then(|(_, r)| r.split_once("</title>")).map(|(t, _)| t).unwrap_or("");
    if matches!(status, 502..=504 | 520..=526) && is_down_page(title, body) {
        return Antwort::Down;
    }
    if is_challenge_page(body) {
        return Antwort::Pruefung;
    }
    match status {
        200..=299 if body.contains(marker) => Antwort::Ok,
        404 => Antwort::NichtDa,
        502..=504 | 520..=526 => Antwort::Down,
        _ => Antwort::Unklar,
    }
}

/// Zuletzt erkannter Ausfall: so lange antwortet Sina sofort (alter Stand oder Meldung), statt erneut zu warten.
static DOWN_SEIT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
const DOWN_MERKEN: Duration = Duration::from_secs(60);

fn mark_down() {
    if let Ok(mut g) = DOWN_SEIT.lock() {
        *g = Some(std::time::Instant::now());
    }
}

fn recently_down() -> bool {
    DOWN_SEIT.lock().ok().and_then(|g| *g).is_some_and(|t| t.elapsed() < DOWN_MERKEN)
}

const DOWN_MSG: &str = "Kinogo ist gerade nicht erreichbar.";

enum HolFehler {
    NichtDa,
    Down,
    Sonst(ApiError),
}

async fn get_html(st: &AppState, path: &str, marker: &str) -> Result<String, HolFehler> {
    if recently_down() {
        return Err(HolFehler::Down);
    }
    let url = format!("{BASE}{path}");
    match st.http.get(&url).header(USER_AGENT, UA).timeout(Duration::from_secs(8)).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let cf = resp.headers().get("cf-mitigated").and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("challenge"));
            let body = resp.text().await.unwrap_or_default();
            match classify(status, cf, &body, marker) {
                Antwort::Ok => {
                    if let Ok(mut g) = DOWN_SEIT.lock() {
                        *g = None;
                    }
                    return Ok(body);
                }
                Antwort::NichtDa => return Err(HolFehler::NichtDa),
                Antwort::Down => {
                    eprintln!("[kino] kinogo.ec antwortet mit {status}: down");
                    mark_down();
                    return Err(HolFehler::Down);
                }
                Antwort::Pruefung | Antwort::Unklar => {}
            }
        }
        // Keine Verbindung (auch nicht zu Cloudflare): sofort melden
        Err(e) if e.is_connect() => {
            eprintln!("[kino] kinogo.ec nicht erreichbar: {e}");
            mark_down();
            return Err(HolFehler::Down);
        }
        Err(_) => {}
    }
    // Der Browser löst die Prüfung. Zeigt er stattdessen die Fehlerseite von Cloudflare, sofort aufhören.
    let l = st
        .browser
        .load_html(&url, |l| l.html.contains(marker) || is_down_page(&l.title, &l.html), Duration::from_secs(40))
        .await
        .map_err(|e| HolFehler::Sonst(e.into()))?;
    if !l.html.contains(marker) && is_down_page(&l.title, &l.html) {
        eprintln!("[kino] Browser zeigt Fehlerseite „{}“: down", l.title);
        mark_down();
        return Err(HolFehler::Down);
    }
    Ok(l.html)
}

/// Seite holen und lesen. Klappt es nicht (vor allem, wenn Kinogo down ist), den zuletzt guten Stand zurückgeben,
/// mit `stale: true` und `staleSince` (Unix-Sekunden).
async fn fetch_or_stale(
    st: &AppState,
    key: &str,
    ttl: Duration,
    path: &str,
    marker: &str,
    parse: impl Fn(&str) -> Option<Value>,
) -> Result<Value, ApiError> {
    if let Some(v) = st.cache.get(key, ttl) {
        return Ok(v);
    }
    let err = match get_html(st, path, marker).await {
        Ok(html) => match parse(&html) {
            Some(v) => {
                st.cache.put(key.to_string(), v.clone());
                crate::stale::put("kino", key, &v);
                return Ok(v);
            }
            None => ApiError::bad_gateway("Die Seite von Kinogo konnte ich nicht lesen."),
        },
        Err(HolFehler::NichtDa) => return Err(ApiError::not_found("Nicht gefunden")),
        Err(HolFehler::Down) => ApiError::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, DOWN_MSG),
        Err(HolFehler::Sonst(e)) => e,
    };
    match crate::stale::get("kino", key) {
        Some((at, mut v)) if v.is_object() => {
            v["stale"] = json!(true);
            v["staleSince"] = json!(at);
            v["staleReason"] = json!(if recently_down() { DOWN_MSG } else { "Kinogo antwortet gerade nicht richtig." });
            Ok(v)
        }
        _ => Err(err),
    }
}

// ---------- Endpunkte ----------

#[derive(Deserialize)]
pub struct ListQ {
    cat: Option<String>,
    page: Option<u32>,
}

pub async fn list(State(st): St, Query(p): Query<ListQ>) -> Result<Json<Value>, ApiError> {
    let cat = p.cat.unwrap_or_default();
    if !valid_cat(&cat) {
        return Err(ApiError::bad("Ungültige Kategorie"));
    }
    let page = p.page.unwrap_or(1).clamp(1, 500);
    let key = format!("kino:list:{cat}:{page}");
    let base = if cat.is_empty() { String::new() } else { format!("/{cat}") };
    let path = if page > 1 { format!("{base}/page/{page}/") } else { format!("{base}/") };
    Ok(Json(fetch_or_stale(&st, &key, T_LIST, &path, "shortstory", |h| Some(parse_list(h))).await?))
}

#[derive(Deserialize)]
pub struct SearchQ {
    q: Option<String>,
}

pub async fn search(State(st): St, Query(p): Query<SearchQ>) -> Result<Json<Value>, ApiError> {
    let q = p.q.unwrap_or_default().trim().to_string();
    if q.chars().count() < 3 || q.len() > 100 {
        return Ok(Json(json!({ "cards": [], "next": false })));
    }
    let key = format!("kino:search:{}", q.to_lowercase());
    let path = format!("/index.php?do=search&subaction=search&story={}", urlencoding(&q));
    Ok(Json(fetch_or_stale(&st, &key, T_LIST, &path, "dle-content", |h| Some(parse_list(h))).await?))
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[derive(Deserialize)]
pub struct FilmQ {
    id: String,
}

pub async fn film(State(st): St, Query(p): Query<FilmQ>) -> Result<Json<Value>, ApiError> {
    if !valid_id(&p.id) {
        return Err(ApiError::bad("Ungültige Film-ID"));
    }
    Ok(Json(film_data(&st, &p.id).await?))
}

#[derive(Deserialize)]
pub struct StreamQ {
    /// Gewünschter Player (optional, sonst der erste, der klappt)
    src: Option<String>,
    /// Film: dann probiert Sina alle Player der Filmseite der Reihe nach
    id: Option<String>,
}

/// Reihenfolge zum Ausprobieren: gewünschter Player zuerst, dann bekannte, dann alle übrigen.
pub fn candidates(players: &[Value], want: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        if !s.is_empty() && !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    };
    if let Some(w) = want {
        push(w);
    }
    for p in players.iter().filter(|p| p["ok"] == true) {
        push(p["src"].as_str().unwrap_or(""));
    }
    for p in players {
        push(p["src"].as_str().unwrap_or(""));
    }
    out
}

/// Ein Player → Stream. Erst direkt (schnell, klappt bei der venom-Familie), sonst im Browser.
async fn resolve(st: &AppState, src: &str, browser: bool) -> Result<Value, String> {
    let u = Url::parse(src).ok().filter(|u| u.scheme() == "https" && u.host_str().is_some()).ok_or("ungültige Adresse")?;
    crate::proxy::check_public(u.as_str()).await?;
    let key = format!("kino:stream:{u}");
    if let Some(v) = st.cache.get(&key, T_STREAM) {
        return Ok(v);
    }
    let origin = format!("{}/", u.origin().ascii_serialization());
    let direct = async {
        let resp = st
            .raw
            .get(u.as_str())
            .header(USER_AGENT, UA)
            .header(REFERER, format!("{BASE}/"))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("nicht erreichbar ({})", if e.is_timeout() { "Zeitüberschreitung".to_string() } else { e.to_string() }))?;
        if !resp.status().is_success() {
            return Err(format!("antwortet mit {}", resp.status().as_u16()));
        }
        let body = resp.text().await.map_err(|_| "leere Antwort".to_string())?;
        extract_nextembed(&body).ok_or_else(|| "kein Stream in der Seite".to_string())
    };
    let m3u8 = match direct.await {
        Ok(m) => (m, origin),
        Err(e) if !browser => return Err(e),
        Err(_) => {
            let m = st.browser.find_media(u.as_str(), Duration::from_secs(35)).await.map_err(|e| e.message().to_string())?;
            let found = m.m3u8.ok_or("kein Stream gefunden (nur MP4)")?;
            let referer = Url::parse(&m.url).map(|x| format!("{}/", x.origin().ascii_serialization())).unwrap_or(origin);
            (found, referer)
        }
    };
    let v = json!({ "m3u8": m3u8.0, "referer": m3u8.1, "src": u.as_str() });
    st.cache.put(key, v.clone());
    Ok(v)
}

/// Filmseite (auch aus dem gemerkten Stand, wenn Kinogo down ist: die Player laufen oft woanders weiter)
async fn film_data(st: &AppState, id: &str) -> Result<Value, ApiError> {
    fetch_or_stale(st, &format!("kino:film:{id}"), T_FILM, &format!("/{id}.html"), "video-tabs", parse_film).await
}

async fn film_players(st: &AppState, id: &str) -> Result<Vec<Value>, ApiError> {
    let v = film_data(st, id).await?;
    Ok(v["players"].as_array().cloned().unwrap_or_default())
}

pub async fn stream(State(st): St, Query(p): Query<StreamQ>) -> Result<Json<Value>, ApiError> {
    let want = p.src.as_deref().filter(|s| !s.is_empty());
    let list = match p.id.as_deref() {
        Some(id) if valid_id(id) => candidates(&film_players(&st, id).await?, want),
        Some(_) => return Err(ApiError::bad("Ungültige Film-ID")),
        // Alte Seiten schicken nur den Player: nur die bekannte Familie (kein Browser für beliebige Adressen)
        None => match want.and_then(|s| Url::parse(s).ok()).filter(|u| u.host_str().is_some_and(is_venom)) {
            Some(u) => vec![u.to_string()],
            None => return Err(ApiError::bad("Dieser Player wird (noch) nicht unterstützt.")),
        },
    };
    if list.is_empty() {
        return Err(ApiError::bad_gateway("Für diesen Film gibt es auf Kinogo keinen Player."));
    }
    let mut errors = Vec::new();
    // Erst alle direkt (schnell), dann – nur falls nötig – einen nach dem anderen im Browser
    for browser in [false, true] {
        for src in &list {
            if browser && Url::parse(src).ok().and_then(|u| u.host_str().map(is_venom)).unwrap_or(false) {
                continue; // venom-Player gehen direkt oder gar nicht
            }
            match resolve(&st, src, browser).await {
                Ok(v) => return Ok(Json(v)),
                Err(e) => {
                    let host = Url::parse(src).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
                    if !browser {
                        eprintln!("[kino] Player {host}: {e}");
                    }
                    errors.push(format!("{host}: {e}"));
                }
            }
        }
        if p.id.is_none() {
            break;
        }
    }
    eprintln!("[kino] kein Player lieferte einen Stream: {}", errors.join(" · "));
    Err(ApiError::bad_gateway(format!("Kein Player lieferte einen Stream ({}).", errors.join(" · "))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert!(valid_id("127609-serdce-zverja"));
        assert!(valid_id("26060--mezhdu-nami-gory"));
        assert!(!valid_id("../etc"));
        assert!(!valid_id("abc-def"));
    }

    #[test]
    fn list_card() {
        let html = r#"<div id="dle-content"><div id="125888" class="shortstory"><div class="shortstory__title">
            <a href="https://kinogo.ec/125888-chelovek-pauk-novyi-den.html"><h2>Человек-паук: Новый день (2026)</h2></a></div>
            <div class="shortstory__poster"><img data-src="/uploads/mini/x.jpg" src="data:image/gif;base64,R0"></div>
            <div class="shortstory__info"><span><b>Страна:</b><a>США</a></span><span><b>Продолжительность:</b>1 ч 30 мин</span></div>
            <div class="excerpt">Text</div><div class="film__rating"><span class="kp">KP 8.0</span><span class="imdb">IMDB 8.1</span></div></div></div>"#;
        let v = parse_list(html);
        let c = &v["cards"][0];
        assert_eq!(c["id"], "125888-chelovek-pauk-novyi-den");
        assert_eq!(c["title"], "Человек-паук: Новый день");
        assert_eq!(c["year"], "2026");
        assert_eq!(c["img"], "https://kinogo.ec/uploads/mini/x.jpg");
        assert_eq!(c["country"], "США");
        assert_eq!(c["kp"], "8.0");
    }

    #[test]
    fn film_page() {
        let html = r#"<script type="application/ld+json">{"@type":"Movie","image":"https://kinogo.ec/p.jpg","alternateName":"Heart of the Beast","genre":["драма"],"actor":[{"name":"Брэд Питт"}]}</script>
            <article><div class="fullstory__title"><h1>Сердце зверя (2026)</h1></div>
            <div class="m_info"><div class="d-flex"><b>Длительность:</b>1 ч 45 мин</div></div>
            <div class="description__block"><div>Описание</div></div>
            <ul class="video-tabs"><li data-src="https://cinemar.cc/embed/1/+x">Смотреть онлайн</li><li data-src="https://api.nextembed.ws/embed/movie/91271">Плеер 1</li></ul></article>"#;
        let v = parse_film(html).unwrap();
        assert_eq!(v["title"], "Сердце зверя");
        assert_eq!(v["alt"], "Heart of the Beast");
        assert_eq!(v["duration"], "1 ч 45 мин");
        assert_eq!(v["players"][1]["ok"], true);
        assert_eq!(v["players"][0]["ok"], false);
    }

    #[test]
    fn neue_player_adresse_und_reihenfolge() {
        assert!(is_venom("api.datavex.ws") && is_venom("nextembed.ws") && !is_venom("cinemar.cc") && !is_venom("evildatavex.ws"));
        let players = vec![
            json!({"src": "https://cinemar.cc/embed/1", "ok": false}),
            json!({"src": "https://api.datavex.ws/embed/movie/479", "ok": true}),
        ];
        assert_eq!(candidates(&players, None), vec!["https://api.datavex.ws/embed/movie/479", "https://cinemar.cc/embed/1"]);
        assert_eq!(candidates(&players, Some("https://cinemar.cc/embed/1"))[0], "https://cinemar.cc/embed/1");
        let datavex = r#"<script>var p = {hls: "https://h.interkh.com/07/x.mp4/master.m3u8?fckz2=1&t=17", title: "x"}</script>"#;
        assert_eq!(extract_nextembed(datavex).unwrap(), "https://h.interkh.com/07/x.mp4/master.m3u8?fckz2=1&t=17");
    }

    #[test]
    fn antworten_einordnen() {
        let ok = "<div class=shortstory></div>";
        assert_eq!(classify(200, false, ok, "shortstory"), Antwort::Ok);
        assert_eq!(classify(200, false, "<html>leer</html>", "shortstory"), Antwort::Unklar);
        // Kinogo down: Cloudflare-Fehlerseite 502/522 ohne Prüfung
        let cf502 = r#"<html><head><title>kinogo.ec | 502: Bad gateway</title></head><body><div id="cf-error-details">Error code 502</div></body></html>"#;
        assert_eq!(classify(502, false, cf502, "shortstory"), Antwort::Down);
        assert_eq!(classify(522, false, cf502, "shortstory"), Antwort::Down);
        assert_eq!(classify(503, false, "<h1>503 Service Temporarily Unavailable</h1>", "shortstory"), Antwort::Down);
        // Cloudflare-Prüfung: 403 oder 503, erkennbar am Header oder Inhalt -> Browser
        let jsd = r#"<html><head><title>kinogo.ec | 502: Bad gateway</title></head><body><div id="cf-error-details"></div><script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script></body></html>"#;
        assert_eq!(classify(502, false, jsd, "shortstory"), Antwort::Down, "Fehlerseite mit Cloudflare-Skript bleibt down");
        let chl = r#"<html><head><title>Just a moment...</title></head><body><script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=1"></script><div id="cf-chl-widget"></div></body></html>"#;
        assert_eq!(classify(403, true, chl, "shortstory"), Antwort::Pruefung);
        assert_eq!(classify(503, false, chl, "shortstory"), Antwort::Pruefung);
        assert_eq!(classify(503, true, "", "shortstory"), Antwort::Pruefung);
        assert_eq!(classify(404, false, "", "shortstory"), Antwort::NichtDa);
        // Fehlerseite im Browser
        assert!(is_down_page("kinogo.ec | 522: Connection timed out", ""));
        assert!(is_down_page("", r#"<div id="cf-error-details">"#));
        assert!(is_down_page("502 Bad Gateway", ""));
        assert!(!is_down_page("Смотреть фильмы онлайн", "<div class=shortstory>"));
        assert!(!is_down_page("Just a moment...", ""));
    }

    #[test]
    fn nextembed_hls() {
        let html = r#"var a = {hls: "https://x.interkh.com/a/b.mp4/master.m3u8?t=1&x=2", other: 1}"#;
        assert_eq!(extract_nextembed(html).unwrap(), "https://x.interkh.com/a/b.mp4/master.m3u8?t=1&x=2");
    }
}
