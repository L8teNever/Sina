//! AniWorld: Suche, Serien, Staffeln, Folgen und Stream-Adressen.
//! Zuerst wird normal per HTTP geholt (schnell). Klappt das nicht (Schutzseite), springt der echte Browser ein.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{Query, State},
    Json,
};
use regex::Regex;
use reqwest::header::{ACCEPT_LANGUAGE, LOCATION, REFERER, USER_AGENT};
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::LazyLock;
use url::Url;

use crate::{proxy, voe, ApiError, AppState, UA};

type St = State<Arc<AppState>>;

const T_SEARCH: Duration = Duration::from_secs(600);
const T_SERIES: Duration = Duration::from_secs(1800);
const T_EPISODE: Duration = Duration::from_secs(300);
const T_STREAM: Duration = Duration::from_secs(600);

static JS_REDIRECT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"window\.location\.href\s*=\s*['"](https?://[^'"]+)['"]"#).unwrap());
static NUM_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)/?$").unwrap());
static ROW_HREF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"location\s*=\s*'([^']+)'").unwrap());
static FSK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"FSK\s*(\d+)").unwrap());
static FOLGE_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(Folge|Episode|Film)\s*\d+$").unwrap());

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("Selektor")
}

fn text(e: ElementRef) -> String {
    e.text().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn valid_slug(s: &str) -> bool {
    !s.is_empty() && s.len() <= 120 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn valid_season(s: &str) -> bool {
    s == "filme" || (!s.is_empty() && s.len() <= 3 && s.chars().all(|c| c.is_ascii_digit()))
}

fn valid_num(s: &str) -> bool {
    !s.is_empty() && s.len() <= 4 && s.chars().all(|c| c.is_ascii_digit())
}

// ---------- Parser (reine Funktionen, gut testbar) ----------

/// Pfad auf AniWorld zur Staffel. „filme“ (Sinas Name) ist bei AniWorld seit Dezember 2026 „staffel-0“.
pub fn season_part(season: &str) -> String {
    if season == "filme" { "staffel-0".to_string() } else { format!("staffel-{season}") }
}

/// Slug aus „/anime/<slug>“ oder „/anime/<slug>/staffel-1/…“.
pub fn slug_from_path(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('?').next().unwrap_or("").trim_matches('/').split('/').collect();
    (parts.len() >= 2 && parts[0] == "anime" && parts[1] != "stream" && valid_slug(parts[1])).then(|| parts[1].to_string())
}

/// Bild-Pfad aus einem <img> (lazy: data-src, sonst src), ohne Platzhalter.
pub fn img_src(e: ElementRef) -> String {
    let v = e.value();
    [v.attr("data-src"), v.attr("src")]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty() && !s.starts_with("data:"))
        .map(str::to_string)
        .unwrap_or_default()
}

/// Poster-Pfad aus dem Bildnamen der Such-/Kalender-Daten.
pub fn poster_path(name: &str) -> String {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return String::new();
    }
    format!("/media/images/channel/mobile/{name}?format=jpg")
}

/// Vorschläge aus /api/search/suggest: {"shows":[{"name","url","poster","year"}], …}
pub fn parse_search(body: &str) -> Vec<Value> {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return vec![] };
    let strip = |h: &str| text(Html::parse_fragment(h).root_element());
    v["shows"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| {
            let slug = slug_from_path(x["url"].as_str()?)?;
            let year = x["year"].as_u64().map(|y| y.to_string()).unwrap_or_default();
            Some(json!({
                "slug": slug,
                "title": strip(x["name"].as_str().unwrap_or("")),
                "description": year,
                "img": poster_path(x["poster"].as_str().unwrap_or("")),
            }))
        })
        .collect()
}

pub fn parse_series(html: &str, slug: &str) -> Option<Value> {
    let doc = Html::parse_document(html);
    let title = doc.select(&sel("h1.series-hero__title")).next().map(text).filter(|t| !t.is_empty())?;
    let description = doc.select(&sel(".series-desc [data-desc-body], .series-desc")).next().map(text).unwrap_or_default();
    let cover = doc.select(&sel(".series-hero__poster img")).next().map(img_src).unwrap_or_default();
    let backdrop = doc
        .select(&sel(".backdrop-picture img"))
        .next()
        .map(img_src)
        .filter(|b| !b.contains("empty-backdrop"))
        .unwrap_or_default();
    let genres: Vec<String> = doc.select(&sel(".series-hero__genres a")).map(text).filter(|g| !g.is_empty()).collect();
    let langs: Vec<String> = doc
        .select(&sel(".series-hero__langs a[href]"))
        .filter_map(|a| match a.value().attr("href")?.trim_end_matches('/').rsplit('/').next()? {
            "ger" => Some("Ger".to_string()),
            "gersub" => Some("GerSub".to_string()),
            "engsub" => Some("EngSub".to_string()),
            "eng" => Some("Eng".to_string()),
            _ => None,
        })
        .collect();
    let meta = doc.select(&sel("p.series-hero__meta")).next();
    let years: Vec<String> = meta
        .map(|m| m.select(&sel("a[href^='/jahr/']")).map(text).filter(|y| !y.is_empty()).collect())
        .unwrap_or_default();
    let fsk = meta
        .and_then(|m| FSK.captures(&text(m)).map(|c| format!("FSK {}", &c[1])))
        .unwrap_or_default();

    let mut seasons: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for a in doc.select(&sel("#season-nav a[data-season-pill]")) {
        let n = a.value().attr("data-season-pill").unwrap_or("").trim().to_string();
        if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let (key, label) = if n == "0" {
            let t = text(a);
            ("filme".to_string(), if t.is_empty() { "Filme".to_string() } else { t })
        } else {
            (n.clone(), format!("Staffel {n}"))
        };
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        seasons.push(json!({"key": key, "label": label}));
    }
    Some(json!({
        "slug": slug,
        "title": title,
        "alt": Vec::<String>::new(),
        "description": description,
        "cover": cover,
        "genres": genres,
        "langs": langs,
        "backdrop": backdrop,
        "years": years,
        "fsk": fsk,
        "seasons": seasons,
    }))
}

pub fn parse_season(html: &str) -> Vec<Value> {
    let doc = Html::parse_document(html);
    let mut out = Vec::new();
    for tr in doc.select(&sel("tr.episode-row")) {
        let target = tr.value().attr("onclick").unwrap_or("");
        let href = ROW_HREF.captures(target).map(|c| c[1].to_string()).unwrap_or_default();
        let n = NUM_END
            .captures(&href)
            .map(|c| c[1].to_string())
            .or_else(|| tr.select(&sel(".episode-number-cell")).next().map(text))
            .and_then(|n| n.trim().parse::<u32>().ok());
        let Some(n) = n else { continue };
        let title = tr.select(&sel(".episode-title-ger")).next().map(text).unwrap_or_default();
        let title_en = tr.select(&sel(".episode-title-eng")).next().map(text).unwrap_or_default();
        let hosters: Vec<String> = tr.select(&sel("img.watch-link")).filter_map(|i| i.value().attr("title")).map(str::to_string).collect();
        out.push(json!({"n": n, "title": title, "titleEn": title_en, "hosters": hosters}));
    }
    out
}

/// Folgenseite. `hosters` hat die interne Abspiel-Adresse („play“, /r?t=…), die vor der Antwort entfernt wird.
pub fn parse_episode(html: &str) -> Value {
    let doc = Html::parse_document(html);
    let hosters: Vec<Value> = doc
        .select(&sel("button.hb-host-item[data-link-id]"))
        .filter_map(|b| {
            let v = b.value();
            let id = v.attr("data-link-id")?.trim().to_string();
            if id.is_empty() || id.len() > 12 || !id.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let name = v.attr("data-provider-name").map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Hoster");
            Some(json!({
                "id": id,
                "lang": v.attr("data-language-id").unwrap_or(""),
                "track": v.attr("data-track-key").unwrap_or(""),
                "name": name,
                "play": v.attr("data-play-url").unwrap_or(""),
            }))
        })
        .collect();
    // Sprachen: Knöpfe mit „track“ (de, ja+de, ja+en); Sina nutzt die Sprach-Nummer der Hoster (1 Deutsch, 2 Eng-Sub, 3 Ger-Sub)
    let langs: Vec<Value> = doc
        .select(&sel("button.hb-lang-item[data-track-key]"))
        .filter_map(|b| {
            let v = b.value();
            let track = v.attr("data-track-key")?;
            let key = hosters.iter().find(|h| h["track"] == track).and_then(|h| h["lang"].as_str())?.to_string();
            let label = v.attr("title").map(str::to_string).unwrap_or_else(|| text(b));
            let on = v.attr("class").unwrap_or("").split_whitespace().any(|c| c == "active");
            Some(json!({"key": key, "label": label, "on": on}))
        })
        .collect();
    let one = |q: &str| doc.select(&sel(q)).next().map(text).unwrap_or_default();
    let de = one(".episode-title__main");
    json!({
        "langs": langs,
        "hosters": hosters,
        "de": if FOLGE_ONLY.is_match(&de) { String::new() } else { de },
        "en": one(".episode-title__alt"),
        "desc": one("[id^='desc-'] > div"),
    })
}

// ---------- Seiten holen ----------

pub async fn get_html(st: &AppState, path: &str, marker: &str) -> Result<String, ApiError> {
    let url = format!("{}{}", st.base, path);
    if let Ok(resp) = st.http.get(&url).header(USER_AGENT, UA).timeout(Duration::from_secs(15)).send().await {
        let status = resp.status();
        if status.as_u16() == 404 {
            return Err(ApiError::not_found("Nicht gefunden"));
        }
        if status.is_success() {
            if let Ok(t) = resp.text().await {
                if t.contains(marker) {
                    return Ok(t);
                }
            }
        }
    }
    let l = st
        .browser
        .load_html(&url, |l| l.html.contains(marker), Duration::from_secs(45))
        .await?;
    Ok(l.html)
}

// ---------- Endpunkte ----------

#[derive(Deserialize)]
pub struct SearchQ {
    q: Option<String>,
}

pub async fn search(State(st): St, Query(p): Query<SearchQ>) -> Result<Json<Value>, ApiError> {
    let q = p.q.unwrap_or_default();
    let q = q.trim();
    if q.chars().count() < 2 || q.len() > 80 {
        return Ok(Json(json!([])));
    }
    let key = format!("search:{}", q.to_lowercase());
    if let Some(v) = st.cache.get(&key, T_SEARCH) {
        return Ok(Json(v));
    }
    let mut body: Option<String> = None;
    if let Ok(resp) = st
        .http
        .get(format!("{}/api/search/suggest", st.base))
        .query(&[("term", q)])
        .header(USER_AGENT, UA)
        .header("Accept", "application/json")
        .header("X-Requested-With", "XMLHttpRequest")
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(t) = resp.text().await {
                if t.trim_start().starts_with('{') {
                    body = Some(t);
                }
            }
        }
    }
    let body = match body {
        Some(b) => b,
        None => {
            // Schutzseite: im echten Browser fragen
            let expr = format!(
                "fetch('/api/search/suggest?term='+encodeURIComponent({}),{{credentials:'include',headers:{{'Accept':'application/json','X-Requested-With':'XMLHttpRequest'}}}}).then(r=>r.text())",
                serde_json::to_string(q).unwrap_or_else(|_| "\"\"".into())
            );
            let v = st
                .browser
                .eval_after_load(&format!("{}/", st.base), &expr, Duration::from_secs(45))
                .await?;
            v.as_str().unwrap_or("{}").to_string()
        }
    };
    let out = Value::Array(parse_search(&body));
    st.cache.put(key, out.clone());
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct SeriesQ {
    slug: String,
}

pub async fn series(State(st): St, Query(p): Query<SeriesQ>) -> Result<Json<Value>, ApiError> {
    if !valid_slug(&p.slug) {
        return Err(ApiError::bad("Ungültiger Name"));
    }
    let key = format!("series:{}", p.slug);
    if let Some(v) = st.cache.get(&key, T_SERIES) {
        return Ok(Json(v));
    }
    let html = get_html(&st, &format!("/anime/{}", p.slug), "series-hero__title").await?;
    let v = parse_series(&html, &p.slug).ok_or_else(|| ApiError::not_found("Serie nicht gefunden"))?;
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct SeasonQ {
    slug: String,
    season: String,
}

pub async fn season(State(st): St, Query(p): Query<SeasonQ>) -> Result<Json<Value>, ApiError> {
    if !valid_slug(&p.slug) || !valid_season(&p.season) {
        return Err(ApiError::bad("Ungültige Angabe"));
    }
    let key = format!("season:{}:{}", p.slug, p.season);
    if let Some(v) = st.cache.get(&key, T_SERIES) {
        return Ok(Json(v));
    }
    let html = get_html(&st, &format!("/anime/{}/{}", p.slug, season_part(&p.season)), "season-nav").await?;
    let v = Value::Array(parse_season(&html));
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct EpisodeQ {
    slug: String,
    season: String,
    episode: String,
}

pub async fn episode(State(st): St, Query(p): Query<EpisodeQ>) -> Result<Json<Value>, ApiError> {
    if !valid_slug(&p.slug) || !valid_season(&p.season) || !valid_num(&p.episode) {
        return Err(ApiError::bad("Ungültige Angabe"));
    }
    let key = format!("episode:{}:{}:{}", p.slug, p.season, p.episode);
    if let Some(v) = st.cache.get(&key, T_EPISODE) {
        return Ok(Json(v));
    }
    let path = format!("/anime/{}/{}/episode-{}", p.slug, season_part(&p.season), p.episode);
    let html = get_html(&st, &path, "episode-links").await?;
    let mut v = parse_episode(&html);
    if v["hosters"].as_array().map(|h| h.is_empty()).unwrap_or(true) {
        return Err(ApiError::not_found("Keine Hoster für diese Folge"));
    }
    // Abspiel-Adresse (/r?t=…) und Folgenseite je Hoster merken: brauchen wir für den Stream
    if let Some(hs) = v["hosters"].as_array_mut() {
        for h in hs.iter_mut() {
            if let Some(o) = h.as_object_mut() {
                let play = o.remove("play").unwrap_or(Value::Null);
                o.remove("track");
                if let Some(id) = o.get("id").and_then(Value::as_str) {
                    st.cache.put(format!("link:{id}"), json!({"page": path, "play": play}));
                }
            }
        }
    }
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct StreamQ {
    id: String,
}

/// Folgt der Weiterleitung des Hosters (auch JavaScript-Weiterleitungen) und liefert die Hoster-Seite.
pub async fn resolve_plain(st: &AppState, start: &str) -> Result<(String, String), String> {
    resolve_from(st, start, None).await
}

/// Wie `resolve_plain`, mit Referer für den ersten Schritt (z. B. AniWorld, wenn der Hoster das prüft).
pub async fn resolve_from(st: &AppState, start: &str, first_referer: Option<String>) -> Result<(String, String), String> {
    let mut url = start.to_string();
    let mut referer: Option<String> = first_referer;
    for _ in 0..8 {
        proxy::check_public(&url).await?;
        let mut rq = st
            .raw
            .get(&url)
            .header(USER_AGENT, UA)
            .header(ACCEPT_LANGUAGE, "de-DE,de;q=0.9,en;q=0.8")
            .timeout(Duration::from_secs(20));
        if let Some(r) = &referer {
            rq = rq.header(REFERER, r.as_str());
        }
        let resp = rq.send().await.map_err(|e| format!("Hoster nicht erreichbar: {e}"))?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("Weiterleitung ohne Ziel")?;
            let next = Url::parse(&url).map_err(|e| e.to_string())?.join(loc).map_err(|e| e.to_string())?;
            referer = Some(url.clone());
            url = next.to_string();
            continue;
        }
        if !status.is_success() {
            return Err(format!("Hoster antwortet mit HTTP {}", status.as_u16()));
        }
        let body = resp.text().await.map_err(|e| e.to_string())?;
        if body.len() < 4000 {
            if let Some(c) = JS_REDIRECT.captures(&body) {
                referer = Some(url.clone());
                url = c[1].to_string();
                continue;
            }
        }
        return Ok((url, body));
    }
    Err("Zu viele Weiterleitungen".into())
}

pub fn origin_of(url: &str) -> String {
    Url::parse(url).map(|u| format!("{}/", u.origin().ascii_serialization())).unwrap_or_default()
}

/// Laufende Stream-Suchen je Hoster-ID: Start und ggf. Fehlermeldung (wird beim nächsten Abruf gemeldet).
struct Job {
    started: std::time::Instant,
    err: Option<String>,
    /// Prüfung nicht gelöst (dann nicht zum nächsten Hoster springen, der bräuchte wieder eine)
    human: bool,
}
static JOBS: LazyLock<std::sync::Mutex<std::collections::HashMap<String, Job>>> = LazyLock::new(Default::default);
/// So lange darf man sich mit der Prüfung im Container-Browser Zeit lassen.
const GATE_WAIT: Duration = Duration::from_secs(180);
const T_LINK: Duration = Duration::from_secs(12 * 3600);

pub const GATE_MSG: &str = "AniWorld will vor dem Video eine Prüfung (Cloudflare). Öffne „Browser öffnen“, löse die Prüfung im AniWorld-Tab und tippe dort auf „Weiter“. Sina startet das Video danach von selbst.";

pub async fn stream(State(st): St, Query(p): Query<StreamQ>) -> Result<Json<Value>, ApiError> {
    if p.id.is_empty() || p.id.len() > 12 || !p.id.chars().all(|c| c.is_ascii_digit()) {
        return Err(ApiError::bad("Ungültige Hoster-ID"));
    }
    let key = format!("stream:{}", p.id);
    if let Some(v) = st.cache.get(&key, T_STREAM) {
        return Ok(Json(v));
    }
    let Some(link) = st.cache.get(&format!("link:{}", p.id), T_LINK) else {
        return Err(ApiError::not_found("Diese Folge bitte einmal neu öffnen."));
    };
    let page = link["page"].as_str().unwrap_or("").to_string();
    if !page.starts_with("/anime/") {
        return Err(ApiError::not_found("Diese Folge bitte einmal neu öffnen."));
    }
    // Job starten (oder dem laufenden zuschauen)
    {
        let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
        jobs.retain(|_, j| j.started.elapsed() < GATE_WAIT + Duration::from_secs(120));
        match jobs.get(&p.id) {
            Some(j) if j.err.is_some() => {
                let e = j.err.clone().unwrap_or_default();
                let human = j.human;
                jobs.remove(&p.id);
                return Err(if human { ApiError::human(e) } else { ApiError::bad_gateway(e) });
            }
            Some(_) => {}
            None => {
                jobs.insert(p.id.clone(), Job { started: std::time::Instant::now(), err: None, human: false });
                tokio::spawn(stream_job(st.clone(), p.id.clone(), page));
            }
        }
    }
    // kurz warten: oft ist die Prüfung schnell durch
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some(v) = st.cache.get(&key, T_STREAM) {
            return Ok(Json(v));
        }
        let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((e, human)) = jobs.get(&p.id).and_then(|j| j.err.clone().map(|e| (e, j.human))) {
            jobs.remove(&p.id);
            return Err(if human { ApiError::human(e) } else { ApiError::bad_gateway(e) });
        }
    }
    Err(ApiError::human(GATE_MSG))
}

/// Im Hintergrund: Folgenseite im Browser, Hoster wählen, auf die gelöste Prüfung warten, dann die Hoster-Seite auslesen.
async fn stream_job(st: Arc<AppState>, id: String, page: String) {
    let res: Result<Value, (String, bool)> = async {
        let url = format!("{}{}", st.base, page);
        let hoster = st
            .browser
            .aniworld_gate(&url, &id, GATE_WAIT)
            .await
            .map_err(|e| (e.message().to_string(), matches!(e, crate::browser::BrowserError::NeedsHuman(_))))?;
        // Hoster-Seite holen (übers VPN wie der Browser, sonst passt die IP nicht)
        let mut found: Option<(String, Value)> = None;
        match resolve_from(&st, &hoster, Some(format!("{}/", st.base))).await {
            Ok((u, body)) => {
                if let Some(s) = voe::extract(&body) {
                    found = Some((u, s));
                }
            }
            Err(e) => eprintln!("[stream] Hoster direkt fehlgeschlagen ({e}), versuche den Browser"),
        }
        if found.is_none() {
            let l = st
                .browser
                .load_html(&hoster, |l| voe::extract(&l.html).is_some(), Duration::from_secs(40))
                .await
                .map_err(|e| (e.message().to_string(), false))?;
            if let Some(s) = voe::extract(&l.html) {
                found = Some((l.url, s));
            }
        }
        let (u, mut s) = found
            .ok_or_else(|| (format!("In diesem Hoster habe ich keinen abspielbaren Stream gefunden ({hoster}). Anderen Hoster probieren."), false))?;
        s["referer"] = Value::String(origin_of(&u));
        s["hosterUrl"] = Value::String(u);
        Ok(s)
    }
    .await;
    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
    match res {
        Ok(s) => {
            st.cache.put(format!("stream:{id}"), s);
            jobs.remove(&id);
        }
        Err((e, human)) => {
            eprintln!("[stream] {id}: {e}");
            if let Some(j) = jobs.get_mut(&id) {
                j.err = Some(e);
                j.human = human;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ausschnitte aus den echten Seiten (AniWorld, Stand Dezember 2026)

    #[test]
    fn search_suggest() {
        let body = r#"{"counts":{"shows":"2"},"shows":[{"name":"Naruto","url":"\/anime\/naruto","poster":"naruto-dlge0igr","year":2002},
            {"name":"Kaputt","url":"\/irgendwas","poster":"","year":null}],"episodes":[]}"#;
        let r = parse_search(body);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["slug"], "naruto");
        assert_eq!(r[0]["title"], "Naruto");
        assert_eq!(r[0]["description"], "2002");
        assert_eq!(r[0]["img"], "/media/images/channel/mobile/naruto-dlge0igr?format=jpg");
    }

    #[test]
    fn paths_and_slugs() {
        assert_eq!(season_part("filme"), "staffel-0");
        assert_eq!(season_part("3"), "staffel-3");
        assert_eq!(slug_from_path("/anime/one-piece/staffel-1").as_deref(), Some("one-piece"));
        assert_eq!(slug_from_path("/anime/one-piece").as_deref(), Some("one-piece"));
        assert_eq!(slug_from_path("/genre/action"), None);
        assert_eq!(poster_path("x\"y"), "");
    }

    const SERIES: &str = r#"<div class="backdrop-picture"><picture><img data-src="/media/images/backdrop/desktop/one-piece-pka7bu3g?format=jpg" src="data:image/gif;base64,R0"></picture></div>
      <div class="series-hero__poster"><picture><img data-src="/media/images/channel/desktop/one-piece-9kyn5uip?format=jpg" src="data:image/gif;base64,R0"></picture></div>
      <h1 class="series-hero__title fw-bold"> One Piece </h1>
      <p class="series-hero__meta"> <a href="/jahr/1999">1999</a> – <a href="/jahr/2026">2026</a> <span>·</span> FSK 16 <span>·</span> <a href="https://www.imdb.com/">IMDb</a></p>
      <div class="series-hero__tags"><div class="series-hero__langs"><a href="/genre/ger" class="lang-chip">DUB</a><a href="/genre/engsub" class="lang-chip">SUB</a></div>
      <div class="series-hero__genres"><a href="/genre/abenteuer" class="series-genre-tag">Abenteuer</a><a href="/genre/action" class="series-genre-tag" hidden>Action</a></div></div>
      <div class="series-details"><p class="series-desc"><span data-desc-body>Piraten &amp; Schätze</span></p></div>
      <nav id="season-nav"><ul><li><span class="season-pills__label">Staffeln:</span></li>
        <li><a href="/anime/one-piece/staffel-0" data-season-pill="0"> Filme </a></li>
        <li><a href="/anime/one-piece/staffel-1" data-season-pill="1"> 1 </a></li>
        <li><a href="/anime/one-piece/staffel-2" data-season-pill="2"> 2 </a></li></ul></nav>"#;

    #[test]
    fn series_page() {
        let v = parse_series(SERIES, "one-piece").expect("Serie");
        assert_eq!(v["title"], "One Piece");
        assert_eq!(v["cover"], "/media/images/channel/desktop/one-piece-9kyn5uip?format=jpg");
        assert_eq!(v["backdrop"], "/media/images/backdrop/desktop/one-piece-pka7bu3g?format=jpg");
        assert_eq!(v["description"], "Piraten & Schätze");
        assert_eq!(v["fsk"], "FSK 16");
        assert_eq!(v["years"][1], "2026");
        assert_eq!(v["langs"][1], "EngSub");
        assert_eq!(v["genres"][1], "Action");
        let keys: Vec<&str> = v["seasons"].as_array().unwrap().iter().map(|s| s["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["filme", "1", "2"]);
        assert_eq!(v["seasons"][0]["label"], "Filme");
    }

    #[test]
    fn season_page() {
        let html = r##"<table><tbody>
          <tr class="episode-row " onclick="window.location='/anime/x/staffel-1/episode-7'" > <th scope="row" class="episode-number-cell">7</th>
          <td class="episode-title-cell"><strong class="d-block episode-title-ger">Titel</strong><span class="episode-title-eng"> Title </span></td>
          <td class="episode-watch-cell"><img src="/storage/providers/voe.svg" alt="VOE" title="VOE" class="watch-link"><img src="/storage/providers/vidmoly.svg" title="Vidmoly" class="watch-link"></td></tr></tbody></table>"##;
        let v = parse_season(html);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["n"], 7);
        assert_eq!(v[0]["title"], "Titel");
        assert_eq!(v[0]["titleEn"], "Title");
        assert_eq!(v[0]["hosters"][1], "Vidmoly");
    }

    #[test]
    fn episode_page() {
        let html = r#"<h1 class="episode-title"><span class="episode-title__context">X · Staffel 1 · Episode 10</span><span class="episode-title__main"> Folge 10 </span></h1>
          <span class="episode-title__alt">Perfect Metal</span><div class="collapse" id="desc-65972"><div class="small"> Beschreibung </div></div>
          <div id="episode-links" class="host-bar"><div class="hb-langs">
            <button type="button" class="hb-lang hb-lang-item active" data-track-key="de" title="Synchronisation Deutsch"></button>
            <button type="button" class="hb-lang hb-lang-item " data-track-key="ja+de" title="Audio Japanisch · Untertitel Deutsch"></button></div>
          <ul class="dropdown-menu hb-menu">
            <li><button type="button" class="link-box hb-item hb-host-item" data-link-id="4339130" data-play-url="/r?t=abc" data-provider-name="VOE" data-track-key="de" data-language-id="1"></button></li>
            <li><button type="button" class="link-box hb-item hb-host-item" data-link-id="4339125" data-play-url="/r?t=def" data-provider-name="Doodstream" data-track-key="ja+de" data-language-id="3"></button></li></ul></div>"#;
        let v = parse_episode(html);
        assert_eq!(v["langs"].as_array().unwrap().len(), 2);
        assert_eq!(v["langs"][0]["key"], "1");
        assert_eq!(v["langs"][0]["on"], true);
        assert_eq!(v["langs"][1]["key"], "3");
        assert_eq!(v["hosters"][1]["id"], "4339125");
        assert_eq!(v["hosters"][1]["lang"], "3");
        assert_eq!(v["hosters"][1]["play"], "/r?t=def");
        assert_eq!(v["hosters"][0]["name"], "VOE");
        assert_eq!(v["de"], "");
        assert_eq!(v["en"], "Perfect Metal");
        assert_eq!(v["desc"], "Beschreibung");
    }
}
