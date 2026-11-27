//! YouTube: Startseite (Themenkanäle), Suche, Vorschläge, Videoseite, Kanäle, Stream (HLS) und SponsorBlock.
//! Die YouTube-Logik folgt Stream-Tube-Desktop (MIT, (c) Avaneesh Inamdar), siehe THIRD_PARTY_LICENSES.md.
//! Ohne Konto, ohne Shorts, ohne Kommentare. Alles läuft über den Server (und damit über das VPN, falls an).

pub mod abos;
mod innertube;
mod json;
mod streams;

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use crate::{ApiError, AppState, UA};

type St = State<Arc<AppState>>;

/// Sprache und Land für Texte von YouTube („vor 2 Tagen“, „1234 Aufrufe“)
pub const HL: &str = "de";
pub const GL: &str = "DE";

const T_LIST: Duration = Duration::from_secs(1800);
const T_VIDEO: Duration = Duration::from_secs(3600);
const T_SUGGEST: Duration = Duration::from_secs(600);
/// Die Stream-Adressen gelten mehrere Stunden, aber nur für die IP, die sie geholt hat.
/// Wechselt das VPN, passt der Schlüssel nicht mehr (siehe `stream_key`).
const T_STREAM: Duration = Duration::from_secs(3600);
const T_SPONSOR: Duration = Duration::from_secs(3600);
/// So lange nach „kein Bot“ keine neuen Player-Anfragen (pro VPN-Config).
const T_BOT: Duration = Duration::from_secs(240);

/// Eigener Client für YouTube: ohne Cookie-Speicher (der von AniWorld bleibt getrennt). Der Proxy aus der
/// Umgebung (VPN) gilt wie für den Rest von Sina.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(UA)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .build()
        .expect("YouTube-Client")
});

fn client() -> &'static reqwest::Client {
    &CLIENT
}

pub enum YtError {
    /// „Bestätige, dass du kein Bot bist“ – YouTube sperrt gerade die (VPN-)Adresse
    Bot,
    Net(String),
    Unplayable(String),
}

impl YtError {
    fn message(&self) -> String {
        match self {
            YtError::Bot if crate::proxy::proxy_active() => format!("YouTube blockt gerade die VPN-Adresse {BOT_HINT} Später nochmal probieren oder ein anderes VPN wählen."),
            YtError::Bot => format!("YouTube blockt gerade die Adresse des Servers {BOT_HINT} Später nochmal probieren."),
            YtError::Net(m) => format!("YouTube nicht erreichbar ({m})."),
            YtError::Unplayable(m) => m.clone(),
        }
    }
}

const BOT_HINT: &str = "(„Bestätige, dass du kein Bot bist“).";

impl From<YtError> for ApiError {
    fn from(e: YtError) -> Self {
        ApiError::bad_gateway(e.message())
    }
}

/// Bot-Sperre in einer Antwort von YouTube (englisch und deutsch).
pub fn is_bot_check(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("not a bot") || t.contains("kein bot") || t.contains("unusual traffic") || t.contains("ungewöhnlichen datenverkehr")
}

// ---------- Eingaben prüfen ----------

/// Video-ID: genau 11 Zeichen aus [A-Za-z0-9_-]
pub fn valid_video_id(s: &str) -> bool {
    s.len() == 11 && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// Kanal-ID: "UC" + 22 Zeichen
pub fn valid_channel_id(s: &str) -> bool {
    s.len() == 24 && s.starts_with("UC") && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// Weiterlade-Token: base64url (auch mit %3D), begrenzte Länge
fn valid_token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 3000 && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-=%".contains(&c))
}

fn query_ok(q: &str) -> Result<String, ApiError> {
    let q = q.trim();
    if q.is_empty() || q.chars().count() > 150 || q.chars().any(char::is_control) {
        return Err(ApiError::bad("Ungültige Suche"));
    }
    Ok(q.to_string())
}

fn video_id(id: &str) -> Result<&str, ApiError> {
    if valid_video_id(id) {
        Ok(id)
    } else {
        Err(ApiError::bad("Ungültige Video-ID"))
    }
}

/// Erlaubte Bild-Hosts von YouTube (genau oder als Unterdomain, nicht „evilytimg.com“).
pub fn is_image_host(host: &str) -> bool {
    const HOSTS: [&str; 3] = ["ytimg.com", "ggpht.com", "googleusercontent.com"];
    HOSTS.iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

// ---------- Routen ----------

pub async fn home(State(st): St) -> Result<Json<Value>, ApiError> {
    if let Some(v) = st.cache.get("yt:home", T_LIST) {
        return Ok(Json(v));
    }
    let jobs = innertube::EXPLORE.iter().map(|(t, id)| innertube::explore(t, id));
    let results = futures_util::future::join_all(jobs).await;
    let mut sections = Vec::new();
    let mut first_err = None;
    for r in results {
        match r {
            Ok(s) if s["items"].as_array().is_some_and(|a| !a.is_empty()) => sections.push(s),
            Ok(_) => {}
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    if sections.is_empty() {
        return Err(first_err.map(ApiError::from).unwrap_or_else(|| ApiError::bad_gateway("YouTube hat keine Videos geliefert.")));
    }
    let v = json!({ "sections": sections });
    st.cache.put("yt:home".into(), v.clone());
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct SearchQ {
    q: Option<String>,
    cont: Option<String>,
}

pub async fn search(State(st): St, Query(p): Query<SearchQ>) -> Result<Json<Value>, ApiError> {
    if let Some(t) = p.cont.as_deref().filter(|t| !t.is_empty()) {
        if !valid_token(t) {
            return Err(ApiError::bad("Ungültiges Token"));
        }
        return Ok(Json(innertube::search_continue(t).await?.to_json()));
    }
    let q = query_ok(p.q.as_deref().unwrap_or(""))?;
    let key = format!("yt:search:{}", q.to_lowercase());
    if let Some(v) = st.cache.get(&key, T_LIST) {
        return Ok(Json(v));
    }
    let v = innertube::search(&q).await?.to_json();
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

pub async fn suggest(State(st): St, Query(p): Query<SearchQ>) -> Result<Json<Value>, ApiError> {
    let q = query_ok(p.q.as_deref().unwrap_or(""))?;
    let key = format!("yt:sug:{}", q.to_lowercase());
    if let Some(v) = st.cache.get(&key, T_SUGGEST) {
        return Ok(Json(v));
    }
    let list = innertube::suggestions(&q).await.unwrap_or_default();
    let v = json!(list.into_iter().take(10).collect::<Vec<_>>());
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct IdQ {
    id: String,
    cont: Option<String>,
    /// Tonspur: „original“ (Standard) oder ein Sprachcode
    audio: Option<String>,
}

pub async fn video(State(st): St, Query(p): Query<IdQ>) -> Result<Json<Value>, ApiError> {
    let id = video_id(&p.id)?;
    let key = format!("yt:video:{id}");
    let mut v = match st.cache.get(&key, T_VIDEO) {
        Some(v) => v,
        None => {
            let v = innertube::watch_next(id).await?;
            if v["title"].as_str().unwrap_or("").is_empty() {
                return Err(ApiError::not_found("Dieses Video gibt es nicht (mehr)."));
            }
            st.cache.put(key, v.clone());
            v
        }
    };
    // Länge und Abspielbarkeit kommen aus der Player-Antwort (die wird für den Stream ohnehin gebraucht)
    match stream_info(&st, id).await {
        Ok(s) => {
            v["length"] = s["length"].clone();
            v["live"] = json!(v["live"] == true || s["live"] == true);
        }
        Err(e) => v["playError"] = json!(e.message()),
    }
    Ok(Json(v))
}

/// Nur die Vorschläge zu einem Video (ohne Stream-Abfrage), oder weitere über `cont`.
/// Für „Mehr laden“ auf der Videoseite und für „Für dich“ auf der Startseite.
pub async fn related(State(st): St, Query(p): Query<IdQ>) -> Result<Json<Value>, ApiError> {
    let id = video_id(&p.id)?;
    if let Some(t) = p.cont.as_deref().filter(|t| !t.is_empty()) {
        if !valid_token(t) {
            return Err(ApiError::bad("Ungültiges Token"));
        }
        let mut page = innertube::next_continue(t).await?;
        page.items.retain(|i| i["id"] != id);
        return Ok(Json(page.to_json()));
    }
    let key = format!("yt:video:{id}");
    let v = match st.cache.get(&key, T_VIDEO) {
        Some(v) => v,
        None => {
            let v = innertube::watch_next(id).await?;
            if v["title"].as_str().unwrap_or("").is_empty() {
                return Err(ApiError::not_found("Dieses Video gibt es nicht (mehr)."));
            }
            st.cache.put(key, v.clone());
            v
        }
    };
    Ok(Json(json!({ "items": v["related"], "cont": v["relatedCont"] })))
}

pub async fn channel(State(st): St, Query(p): Query<IdQ>) -> Result<Json<Value>, ApiError> {
    if !valid_channel_id(&p.id) {
        return Err(ApiError::bad("Ungültige Kanal-ID"));
    }
    if let Some(t) = p.cont.as_deref().filter(|t| !t.is_empty()) {
        if !valid_token(t) {
            return Err(ApiError::bad("Ungültiges Token"));
        }
        let mut page = innertube::browse_continue(t).await?;
        page.items.retain(|i| i["type"] == "video");
        return Ok(Json(page.to_json()));
    }
    let key = format!("yt:channel:{}", p.id);
    if let Some(v) = st.cache.get(&key, T_LIST) {
        return Ok(Json(v));
    }
    let v = innertube::channel(&p.id).await?;
    if v["name"].as_str().unwrap_or("").is_empty() {
        return Err(ApiError::not_found("Diesen Kanal gibt es nicht."));
    }
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

/// Cache-Schlüssel des Streams: enthält das aktive VPN, weil die Adressen an die IP gebunden sind.
fn stream_key(id: &str) -> String {
    format!("yt:stream:{}:{id}", crate::vpn::active_name().unwrap_or_default())
}

async fn stream_info(st: &AppState, id: &str) -> Result<Value, YtError> {
    let key = stream_key(id);
    if let Some(v) = st.cache.get(&key, T_STREAM) {
        return Ok(v);
    }
    // Nach einer Bot-Sperre ein paar Minuten nicht weiter anfragen (jede Anfrage verlängert die Sperre eher)
    let bot_key = format!("yt:bot:{}", crate::vpn::active_name().unwrap_or_default());
    if st.cache.get(&bot_key, T_BOT).is_some() {
        return Err(YtError::Bot);
    }
    let v = match streams::resolve(id).await {
        Ok(v) => v,
        Err(YtError::Bot) => {
            st.cache.put(bot_key, Value::Bool(true));
            return Err(YtError::Bot);
        }
        Err(e) => return Err(e),
    };
    if v["live"] != true {
        st.cache.put(key, v.clone());
    }
    Ok(v)
}

/// Adresse zum Abspielen: Sinas eigene Master-Playlist (nur Varianten, die der Browser kann).
pub async fn stream(State(st): St, Query(p): Query<IdQ>) -> Result<Json<Value>, ApiError> {
    let id = video_id(&p.id)?;
    let s = stream_info(&st, id).await?;
    Ok(Json(json!({ "m3u8": format!("/api/yt/hls?id={id}"), "live": s["live"], "length": s["length"] })))
}

fn plain(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, msg.into()).into_response()
}

/// Master-Playlist eines Videos holen, auf H.264 kürzen und alle Adressen über /api/hls umschreiben.
/// Ist die gemerkte Adresse abgelaufen (403/404), einmal neu holen.
pub async fn hls(State(st): St, Query(p): Query<IdQ>) -> Response {
    let Ok(id) = video_id(&p.id) else { return plain(StatusCode::BAD_REQUEST, "Ungültige Video-ID") };
    let audio = p.audio.as_deref().filter(|a| !a.is_empty()).unwrap_or("original");
    if !streams::valid_audio(audio) {
        return plain(StatusCode::BAD_REQUEST, "Ungültige Tonspur");
    }
    for attempt in 0..2 {
        let info = match stream_info(&st, id).await {
            Ok(v) => v,
            Err(e) => return plain(StatusCode::BAD_GATEWAY, e.message()),
        };
        let Some(master) = info["hls"].as_str().map(str::to_string) else {
            return plain(StatusCode::BAD_GATEWAY, "Kein HLS-Stream");
        };
        if let Err(e) = crate::proxy::check_public(&master).await {
            return plain(StatusCode::FORBIDDEN, e);
        }
        let resp = match st.raw.get(&master).header(header::USER_AGENT, UA).send().await {
            Ok(r) => r,
            Err(e) => return plain(StatusCode::BAD_GATEWAY, format!("Stream nicht erreichbar: {e}")),
        };
        if matches!(resp.status().as_u16(), 403 | 404 | 410) && attempt == 0 {
            st.cache.remove(&stream_key(id));
            continue;
        }
        if !resp.status().is_success() {
            return plain(StatusCode::BAD_GATEWAY, format!("YouTube antwortet mit {}", resp.status().as_u16()));
        }
        let text = resp.text().await.unwrap_or_default();
        let Some(list) = streams::browser_master(&text, audio) else {
            return plain(StatusCode::BAD_GATEWAY, "Keine abspielbare Variante (nur VP9/AV1)");
        };
        let base = Url::parse(&master).unwrap_or_else(|_| Url::parse("https://invalid.invalid/").unwrap());
        let body = crate::proxy::rewrite_playlist(&list, &base, "");
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(body))
            .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "Fehler"));
    }
    plain(StatusCode::BAD_GATEWAY, "Stream abgelaufen")
}

// ---------- SponsorBlock ----------

/// Kategorien, die Sina überspringen lässt, mit deutschem Namen.
const SB_CATEGORIES: &[(&str, &str)] = &[
    ("sponsor", "Werbung"),
    ("selfpromo", "Eigenwerbung"),
    ("interaction", "Abo-Aufruf"),
    ("intro", "Intro"),
    ("outro", "Abspann"),
    ("preview", "Vorschau"),
    ("music_offtopic", "Kein Musikteil"),
];

pub fn parse_sponsor(v: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["actionType"].as_str().unwrap_or("skip") == "skip")
        .filter_map(|s| {
            let cat = s["category"].as_str()?;
            let label = SB_CATEGORIES.iter().find(|(c, _)| *c == cat)?.1;
            let a = s["segment"][0].as_f64()?;
            let b = s["segment"][1].as_f64()?;
            (b > a + 0.5).then(|| json!({ "start": a, "end": b, "category": cat, "label": label }))
        })
        .collect();
    out.sort_by(|a, b| a["start"].as_f64().partial_cmp(&b["start"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    out
}

pub async fn sponsor(State(st): St, Query(p): Query<IdQ>) -> Result<Json<Value>, ApiError> {
    let id = video_id(&p.id)?;
    let key = format!("yt:sb:{id}");
    if let Some(v) = st.cache.get(&key, T_SPONSOR) {
        return Ok(Json(v));
    }
    let cats = format!("[{}]", SB_CATEGORIES.iter().map(|(c, _)| format!("\"{c}\"")).collect::<Vec<_>>().join(","));
    let url = format!("https://sponsor.ajay.app/api/skipSegments?videoID={id}&categories={}", urlencoding::encode(&cats));
    // SponsorBlock ist nur ein Zusatz: Fehler heißen einfach „keine Abschnitte“
    let segments = match client().get(&url).timeout(Duration::from_secs(8)).send().await {
        Ok(r) if r.status().is_success() => r.json::<Value>().await.map(|v| parse_sponsor(&v)).unwrap_or_default(),
        _ => Vec::new(),
    };
    let v = json!({ "segments": segments });
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_pruefen() {
        assert!(valid_video_id("dQw4w9WgXcQ"));
        assert!(valid_video_id("a-b_c-d_e-f"));
        assert!(!valid_video_id("dQw4w9WgXc"));
        assert!(!valid_video_id("dQw4w9WgXcQQ"));
        assert!(!valid_video_id("dQw4w9WgX/Q"));
        assert!(!valid_video_id("../../etc/p"));
        assert!(valid_channel_id("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert!(!valid_channel_id("UCuAXFkgsw1L7xaCfnd5JJO"));
        assert!(!valid_channel_id("XXuAXFkgsw1L7xaCfnd5JJOw"));
        assert!(valid_token("EgZ2aWRlb3PyBgQKAjoA%3D%3D"));
        assert!(!valid_token("a b"));
        assert!(!valid_token(""));
    }

    #[test]
    fn bild_hosts() {
        assert!(is_image_host("i.ytimg.com") && is_image_host("yt3.ggpht.com") && is_image_host("yt3.googleusercontent.com"));
        assert!(!is_image_host("evilytimg.com") && !is_image_host("ytimg.com.evil.org"));
    }

    #[test]
    fn bot_texte() {
        assert!(is_bot_check("Sign in to confirm you’re not a bot"));
        assert!(is_bot_check("Bestätige, dass du kein Bot bist"));
        assert!(is_bot_check("Melde dich an, damit wir sehen, dass du kein Bot bist"));
        assert!(!is_bot_check("Video nicht verfügbar"));
    }

    #[test]
    fn sponsorblock_abschnitte() {
        let v = json!([
            {"category":"outro","actionType":"skip","segment":[200.0,212.5]},
            {"category":"sponsor","actionType":"skip","segment":[30.2,61.0]},
            {"category":"poi_highlight","actionType":"poi","segment":[50.0,50.0]},
            {"category":"filler","actionType":"skip","segment":[1.0,9.0]}
        ]);
        let s = parse_sponsor(&v);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0]["label"], "Werbung");
        assert_eq!(s[1]["category"], "outro");
    }
}
