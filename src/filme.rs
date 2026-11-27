//! Filme: suchen, wo ein Film oder eine Serie in Deutschland läuft (Abo, gratis, leihen, kaufen), und pro Profil eine
//! Merkliste mit „gesehen“. Daten von TMDB (Streaming-Angaben von JustWatch). Den TMDB-Schlüssel trägt der Admin in den
//! Einstellungen ein, er liegt nur in `/data/filme.json`. Die Listen liegen in `/data/profiles/filme-<profil>.json`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use futures_util::StreamExt;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::{ApiError, AppState};

type St = State<Arc<AppState>>;

const API: &str = "https://api.themoviedb.org/3";
const T_SEARCH: Duration = Duration::from_secs(1800);
const T_DETAIL: Duration = Duration::from_secs(12 * 3600);
const MAX_ITEMS: usize = 2000;
const MAX_BATCH: usize = 30;

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(15))
        .build()
        .expect("TMDB-Client")
});

static POSTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/[A-Za-z0-9_-]{4,64}\.(jpg|png)$").unwrap());

/// Nur eine Änderung an den Listen gleichzeitig (Sina und das cloudy-Menü schreiben beide)
static LIST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---------- Schlüssel ----------

fn config_file(base: &Path) -> PathBuf {
    base.join("filme.json")
}

fn load_key(base: &Path) -> Option<String> {
    let t = fs::read_to_string(config_file(base)).ok()?;
    let v: Value = serde_json::from_str(&t).ok()?;
    v["tmdb"].as_str().map(str::trim).filter(|k| !k.is_empty()).map(str::to_string)
}

fn key() -> Option<String> {
    load_key(&crate::stale::data_dir())
}

/// Zeichen, die ein TMDB-Schlüssel (v3: 32 Hex) oder Token (v4: JWT) haben darf
fn valid_key(k: &str) -> bool {
    (20..=1200).contains(&k.len()) && k.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Anfrage an TMDB. v4-Token (JWT, „eyJ…“) als Bearer, v3-Schlüssel als `api_key`. Fehler nie mit Adresse ausgeben,
/// sonst stünde ein v3-Schlüssel im Log.
async fn tmdb_with(k: &str, path: &str, params: &[(&str, &str)]) -> Result<Value, ApiError> {
    let mut rq = CLIENT.get(format!("{API}{path}")).query(params);
    rq = if k.starts_with("eyJ") { rq.bearer_auth(k) } else { rq.query(&[("api_key", k)]) };
    let resp = rq.send().await.map_err(|e| {
        let e = e.without_url();
        eprintln!("[filme] TMDB nicht erreichbar: {e}");
        ApiError::bad_gateway("TMDB ist gerade nicht erreichbar.")
    })?;
    match resp.status().as_u16() {
        200 => resp.json().await.map_err(|_| ApiError::bad_gateway("TMDB schickt keine lesbare Antwort.")),
        401 => Err(ApiError::bad_gateway("Der TMDB-Schlüssel ist ungültig (Einstellungen → Filme).")),
        404 => Err(ApiError::not_found("Das gibt es bei TMDB nicht.")),
        429 => Err(ApiError::bad_gateway("TMDB bremst gerade (zu viele Anfragen). Gleich nochmal.")),
        s => Err(ApiError::bad_gateway(format!("TMDB antwortet mit {s}."))),
    }
}

async fn tmdb(path: &str, params: &[(&str, &str)]) -> Result<Value, ApiError> {
    let k = key().ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Für Filme fehlt der TMDB-Schlüssel (Einstellungen → Filme)."))?;
    tmdb_with(&k, path, params).await
}

pub async fn settings_get(headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    crate::vpn::authorized(&headers)?;
    let k = key();
    Ok(Json(json!({
        "gesetzt": k.is_some(),
        "ende": k.as_deref().map(|k| k.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>()),
    })))
}

/// Schlüssel speichern (vorher bei TMDB prüfen) oder mit leerem Text löschen
pub async fn settings_set(headers: HeaderMap, body: String) -> Result<Json<Value>, ApiError> {
    crate::vpn::authorized(&headers)?;
    let k = body.trim();
    let file = config_file(&crate::stale::data_dir());
    if k.is_empty() {
        let _ = fs::remove_file(&file);
        return Ok(Json(json!({ "ok": true, "gesetzt": false })));
    }
    if !valid_key(k) {
        return Err(ApiError::bad("Das sieht nicht nach einem TMDB-Schlüssel aus."));
    }
    tmdb_with(k, "/authentication", &[]).await.map_err(|_| ApiError::bad("TMDB nimmt diesen Schlüssel nicht an."))?;
    crate::profiles::write_atomic(&file, &json!({ "tmdb": k }).to_string())
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("Speichern fehlgeschlagen: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
    }
    Ok(Json(json!({ "ok": true, "gesetzt": true })))
}

pub async fn status() -> Json<Value> {
    Json(json!({ "key": key().is_some() }))
}

// ---------- Lesen der TMDB-Antworten ----------

fn valid_type(t: &str) -> bool {
    t == "movie" || t == "tv"
}

fn poster_path(v: &Value) -> Option<String> {
    v.as_str().filter(|p| POSTER.is_match(p)).map(str::to_string)
}

fn year_of(v: &Value) -> String {
    v["release_date"].as_str().or(v["first_air_date"].as_str()).and_then(|d| d.get(..4)).unwrap_or("").to_string()
}

fn title_of(v: &Value) -> String {
    v["title"].as_str().or(v["name"].as_str()).unwrap_or("").to_string()
}

/// Treffer der Suche (search/multi): nur Filme und Serien
pub fn parse_search(v: &Value) -> Vec<Value> {
    v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let ty = r["media_type"].as_str()?;
            if !valid_type(ty) {
                return None;
            }
            Some(json!({
                "type": ty,
                "id": r["id"].as_u64()?,
                "title": title_of(r),
                "original": r["original_title"].as_str().or(r["original_name"].as_str()).unwrap_or(""),
                "year": year_of(r),
                "poster": poster_path(&r["poster_path"]),
                "overview": r["overview"].as_str().unwrap_or(""),
                "rating": r["vote_average"].as_f64().unwrap_or(0.0),
            }))
        })
        .collect()
}

/// Streaming-Angebote für Deutschland (`watch/providers` → `results.DE`)
pub fn parse_providers(v: &Value) -> Value {
    let de = &v["results"]["DE"];
    let list = |k: &str| -> Vec<Value> {
        let mut out: Vec<Value> = de[k]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some(json!({
                    "id": p["provider_id"].as_u64()?,
                    "name": p["provider_name"].as_str().unwrap_or(""),
                    "logo": poster_path(&p["logo_path"]),
                    "order": p["display_priority"].as_u64().unwrap_or(999),
                }))
            })
            .collect();
        out.sort_by_key(|p| p["order"].as_u64().unwrap_or(999));
        out
    };
    json!({
        "link": de["link"].as_str().filter(|l| l.starts_with("https://")),
        "flatrate": list("flatrate"),
        "free": list("free"),
        "ads": list("ads"),
        "rent": list("rent"),
        "buy": list("buy"),
    })
}

pub fn parse_detail(v: &Value, ty: &str) -> Value {
    let runtime = v["runtime"].as_u64().or_else(|| v["episode_run_time"].as_array().and_then(|a| a.first()).and_then(Value::as_u64));
    json!({
        "type": ty,
        "id": v["id"].as_u64(),
        "title": title_of(v),
        "original": v["original_title"].as_str().or(v["original_name"].as_str()).unwrap_or(""),
        "year": year_of(v),
        "poster": poster_path(&v["poster_path"]),
        "backdrop": poster_path(&v["backdrop_path"]),
        "overview": v["overview"].as_str().unwrap_or(""),
        "tagline": v["tagline"].as_str().unwrap_or(""),
        "genres": v["genres"].as_array().into_iter().flatten().filter_map(|g| g["name"].as_str()).collect::<Vec<_>>(),
        "runtime": runtime,
        "seasons": v["number_of_seasons"].as_u64(),
        "rating": v["vote_average"].as_f64().unwrap_or(0.0),
        "providers": parse_providers(&v["watch/providers"]),
    })
}

// ---------- Endpunkte: Suche und Details ----------

#[derive(Deserialize)]
pub struct SearchQ {
    q: Option<String>,
}

pub async fn search(State(st): St, Query(p): Query<SearchQ>) -> Result<Json<Value>, ApiError> {
    let q = p.q.unwrap_or_default().trim().to_string();
    if q.is_empty() || q.chars().count() > 100 || q.chars().any(char::is_control) {
        return Err(ApiError::bad("Ungültige Suche"));
    }
    let ck = format!("filme:search:{}", q.to_lowercase());
    if let Some(v) = st.cache.get(&ck, T_SEARCH) {
        return Ok(Json(v));
    }
    let r = tmdb("/search/multi", &[("query", &q), ("language", "de-DE"), ("region", "DE"), ("include_adult", "false")]).await?;
    let v = json!({ "results": parse_search(&r) });
    st.cache.put(ck, v.clone());
    Ok(Json(v))
}

async fn detail_of(st: &AppState, ty: &str, id: u64) -> Result<Value, ApiError> {
    let ck = format!("filme:detail:{ty}:{id}");
    if let Some(v) = st.cache.get(&ck, T_DETAIL) {
        return Ok(v);
    }
    let r = tmdb(&format!("/{ty}/{id}"), &[("language", "de-DE"), ("append_to_response", "watch/providers")]).await?;
    let v = parse_detail(&r, ty);
    st.cache.put(ck, v.clone());
    Ok(v)
}

#[derive(Deserialize)]
pub struct DetailQ {
    #[serde(rename = "type")]
    ty: String,
    id: u64,
}

pub async fn detail(State(st): St, Query(p): Query<DetailQ>) -> Result<Json<Value>, ApiError> {
    if !valid_type(&p.ty) || p.id == 0 {
        return Err(ApiError::bad("Ungültiger Titel"));
    }
    Ok(Json(detail_of(&st, &p.ty, p.id).await?))
}

/// "movie:1" → ("movie", 1)
pub fn parse_item_key(s: &str) -> Option<(String, u64)> {
    let (ty, id) = s.split_once(':')?;
    let id: u64 = id.parse().ok()?;
    (valid_type(ty) && id > 0).then(|| (ty.to_string(), id))
}

#[derive(Deserialize)]
pub struct ProvidersQ {
    ids: String,
}

/// Streaming-Angebote für viele Titel auf einmal (Merkliste), je Titel 12 h zwischengespeichert
pub async fn providers(State(st): St, Query(p): Query<ProvidersQ>) -> Result<Json<Value>, ApiError> {
    let keys: Vec<(String, u64)> = p.ids.split(',').filter_map(parse_item_key).take(MAX_BATCH).collect();
    let st2 = st.clone();
    let results: Vec<(String, Option<Value>)> = futures_util::stream::iter(keys)
        .map(|(ty, id)| {
            let st = st2.clone();
            async move {
                let v = detail_of(&st, &ty, id).await.ok().map(|d| d["providers"].clone());
                (format!("{ty}:{id}"), v)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut out = Map::new();
    for (k, v) in results {
        out.insert(k, v.unwrap_or(Value::Null));
    }
    Ok(Json(Value::Object(out)))
}

// ---------- Merkliste und „gesehen“ pro Profil ----------

fn list_file(base: &Path, profile: &str) -> PathBuf {
    base.join("profiles").join(format!("filme-{profile}.json"))
}

fn load_list(base: &Path, profile: &str) -> Map<String, Value> {
    fs::read_to_string(list_file(base, profile))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["items"].as_object().cloned())
        .unwrap_or_default()
}

#[derive(Deserialize, Debug)]
pub struct ListItem {
    #[serde(rename = "type")]
    ty: String,
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    year: String,
    #[serde(default)]
    poster: Option<String>,
    /// fehlt = unverändert
    merken: Option<bool>,
    gesehen: Option<bool>,
}

/// Einen Eintrag ändern (anlegen, Flags setzen oder entfernen, wenn beide aus sind). Gibt die neue Liste zurück.
pub fn apply_item(list: &mut Map<String, Value>, it: &ListItem, now: u64) -> Result<(), String> {
    if !valid_type(&it.ty) || it.id == 0 {
        return Err("Ungültiger Titel".into());
    }
    let title: String = it.title.trim().chars().take(200).collect();
    let year: String = it.year.chars().filter(char::is_ascii_digit).take(4).collect();
    let poster = it.poster.as_deref().filter(|p| POSTER.is_match(p));
    let k = format!("{}:{}", it.ty, it.id);
    let mut e = list.get(&k).cloned().unwrap_or_else(|| json!({ "type": it.ty, "id": it.id, "merken": false, "gesehen": false }));
    if !title.is_empty() {
        e["title"] = json!(title);
    }
    if !year.is_empty() {
        e["year"] = json!(year);
    }
    if let Some(p) = poster {
        e["poster"] = json!(p);
    }
    if let Some(m) = it.merken {
        e["merken"] = json!(m);
    }
    if let Some(g) = it.gesehen {
        e["gesehen"] = json!(g);
    }
    e["at"] = json!(now);
    if e["merken"] != true && e["gesehen"] != true {
        list.remove(&k);
        return Ok(());
    }
    if !list.contains_key(&k) && list.len() >= MAX_ITEMS {
        return Err("Die Liste ist voll.".into());
    }
    list.insert(k, e);
    Ok(())
}

fn list_json(list: &Map<String, Value>) -> Value {
    let mut items: Vec<Value> = list.values().cloned().collect();
    items.sort_by_key(|e| std::cmp::Reverse(e["at"].as_u64().unwrap_or(0)));
    json!({ "items": items })
}

#[derive(Deserialize)]
pub struct PQ {
    p: String,
}

pub async fn list_get(Query(q): Query<PQ>) -> Result<Json<Value>, ApiError> {
    if !crate::profiles::valid(&q.p) {
        return Err(ApiError::not_found("Unbekanntes Profil"));
    }
    if q.p == "gast" {
        return Ok(Json(json!({ "items": [] })));
    }
    Ok(Json(list_json(&load_list(&crate::stale::data_dir(), &q.p))))
}

pub async fn list_set(Query(q): Query<PQ>, Json(it): Json<ListItem>) -> Result<Json<Value>, ApiError> {
    let id = crate::profiles::saved_profile(&q.p)?;
    let base = crate::stale::data_dir();
    let _g = LIST_LOCK.lock().await;
    let mut list = load_list(&base, id);
    apply_item(&mut list, &it, crate::stale::now_secs()).map_err(ApiError::bad)?;
    crate::profiles::write_atomic(&list_file(&base, id), &json!({ "items": list }).to_string())
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("Speichern fehlgeschlagen: {e}")))?;
    Ok(Json(list_json(&list)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(ty: &str, id: u64, merken: Option<bool>, gesehen: Option<bool>) -> ListItem {
        ListItem { ty: ty.into(), id, title: "Dune".into(), year: "2021-10".into(), poster: Some("/abc123.jpg".into()), merken, gesehen }
    }

    #[test]
    fn suche_lesen() {
        let v = json!({"results": [
            {"media_type": "movie", "id": 438631, "title": "Dune", "original_title": "Dune", "release_date": "2021-09-15", "poster_path": "/d5NXSklXo0qyIYkgV94XAgMIckC.jpg", "vote_average": 7.8},
            {"media_type": "tv", "id": 1399, "name": "Game of Thrones", "first_air_date": "2011-04-17", "poster_path": "/../x.jpg"},
            {"media_type": "person", "id": 1, "name": "Zendaya"}
        ]});
        let r = parse_search(&v);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["year"], "2021");
        assert_eq!(r[0]["poster"], "/d5NXSklXo0qyIYkgV94XAgMIckC.jpg");
        assert_eq!(r[1]["title"], "Game of Thrones");
        assert!(r[1]["poster"].is_null(), "ungültiger Bildpfad fliegt raus");
    }

    #[test]
    fn anbieter_lesen() {
        let v = json!({"results": {"DE": {
            "link": "https://www.themoviedb.org/movie/438631-dune/watch?locale=DE",
            "flatrate": [{"provider_id": 337, "provider_name": "Disney Plus", "logo_path": "/97yvRBw1GzX7fXprcF80er19ot.jpg", "display_priority": 2},
                         {"provider_id": 8, "provider_name": "Netflix", "logo_path": "/pbpMk2JmcoNnQwx5JGpXngfoWtp.jpg", "display_priority": 0}],
            "rent": [{"provider_id": 2, "provider_name": "Apple TV", "logo_path": "/9ghgSC0MA082EL6HLCW3GalykFD.jpg", "display_priority": 4}]
        }, "US": {"flatrate": [{"provider_id": 15, "provider_name": "Hulu"}]}}});
        let p = parse_providers(&v);
        assert_eq!(p["flatrate"][0]["name"], "Netflix", "nach Priorität sortiert");
        assert_eq!(p["rent"][0]["name"], "Apple TV");
        assert_eq!(p["buy"].as_array().unwrap().len(), 0);
        assert!(p["link"].as_str().unwrap().contains("locale=DE"));
        assert!(parse_providers(&json!({})).get("flatrate").is_some());
        let d = parse_detail(&json!({"id": 438631, "title": "Dune", "runtime": 155, "genres": [{"name": "Sci-Fi"}], "watch/providers": v}), "movie");
        assert_eq!(d["runtime"], 155);
        assert_eq!(d["providers"]["flatrate"][1]["name"], "Disney Plus");
    }

    #[test]
    fn liste_merken_gesehen_entfernen() {
        let mut l = Map::new();
        apply_item(&mut l, &item("movie", 1, Some(true), None), 10).unwrap();
        assert_eq!(l["movie:1"]["merken"], true);
        assert_eq!(l["movie:1"]["year"], "2021");
        apply_item(&mut l, &item("movie", 1, None, Some(true)), 11).unwrap();
        assert_eq!(l["movie:1"]["merken"], true, "beide Flags gleichzeitig");
        assert_eq!(l["movie:1"]["gesehen"], true);
        apply_item(&mut l, &item("movie", 1, Some(false), Some(false)), 12).unwrap();
        assert!(l.is_empty(), "beide aus = entfernt");
        assert!(apply_item(&mut l, &item("person", 1, Some(true), None), 1).is_err());
        assert!(apply_item(&mut l, &item("movie", 0, Some(true), None), 1).is_err());
        let mut bad = item("tv", 2, Some(true), None);
        bad.poster = Some("https://evil.example/x.jpg".into());
        bad.title = "x".repeat(500);
        apply_item(&mut l, &bad, 1).unwrap();
        assert!(l["tv:2"].get("poster").is_none());
        assert_eq!(l["tv:2"]["title"].as_str().unwrap().len(), 200);
    }

    #[test]
    fn profile_getrennt_und_schluessel() {
        let d = std::env::temp_dir().join(format!("sina-filme-{}", std::process::id()));
        assert!(load_list(&d, "simon").is_empty());
        let mut l = Map::new();
        apply_item(&mut l, &item("movie", 5, Some(true), None), 1).unwrap();
        crate::profiles::write_atomic(&list_file(&d, "simon"), &json!({ "items": l }).to_string()).unwrap();
        assert_eq!(load_list(&d, "simon").len(), 1);
        assert!(load_list(&d, "melanie").is_empty());
        assert!(load_key(&d).is_none());
        fs::write(config_file(&d), r#"{"tmdb":"abc"}"#).unwrap();
        assert_eq!(load_key(&d).as_deref(), Some("abc"));
        assert!(valid_key("0123456789abcdef0123456789abcdef") && valid_key("eyJhbGciOiJIUzI1NiJ9.eyJhdWQiOiJ4In0.sig-_x"));
        assert!(!valid_key("kurz") && !valid_key("0123456789abcdef0123456789abcdef&x=1"));
        assert_eq!(parse_item_key("movie:42"), Some(("movie".into(), 42)));
        assert!(parse_item_key("person:1").is_none() && parse_item_key("movie:x").is_none() && parse_item_key("movie:0").is_none());
        let _ = fs::remove_dir_all(d);
    }
}
