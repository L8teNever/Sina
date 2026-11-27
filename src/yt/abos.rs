//! YouTube-Abos pro Profil, ohne YouTube-Konto. Die Liste liegt auf dem Server
//! (`profiles/yt-abos-<profil>.json`) und wird pro Eintrag geändert: ein Gerät mit altem Stand
//! kann so keine Abos überschreiben, die woanders dazugekommen sind. Gast hat keine Abos.
//! Dazu der Feed „Neu aus deinen Abos“ aus den Kanalseiten (gleicher Zwischenspeicher wie die Kanalseite).

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use futures_util::{stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{innertube, is_image_host, valid_channel_id, YtError, T_LIST};
use crate::{ApiError, AppState};

const MAX_ABOS: usize = 200;
/// So viele Kanäle (zuletzt abonniert zuerst) fragt der Feed höchstens ab.
const FEED_CHANNELS: usize = 60;
/// Nicht zu viele Anfragen gleichzeitig an YouTube (sonst kommt eher „kein Bot“).
const FEED_PARALLEL: usize = 4;
const FEED_MAX: usize = 150;

/// Nur eine Änderung an den Abos gleichzeitig
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn file(base: &Path, profile: &str) -> PathBuf {
    base.join("profiles").join(format!("yt-abos-{profile}.json"))
}

fn load(base: &Path, profile: &str) -> Map<String, Value> {
    fs::read_to_string(file(base, profile))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["items"].as_object().cloned())
        .unwrap_or_default()
}

#[derive(Deserialize, Debug)]
pub struct AboItem {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    avatar: Option<String>,
    /// true = abonnieren, false = Abo beenden
    abo: bool,
}

/// Profilbild nur von YouTubes Bild-Servern (wird später über /api/img geladen)
fn avatar_ok(u: &str) -> bool {
    u.len() <= 500 && url::Url::parse(u).is_ok_and(|x| x.scheme() == "https" && x.host_str().is_some_and(is_image_host))
}

/// Abo anlegen, aktualisieren oder beenden.
pub fn apply(list: &mut Map<String, Value>, it: &AboItem, now: u64) -> Result<(), String> {
    if !valid_channel_id(&it.id) {
        return Err("Ungültiger Kanal".into());
    }
    if !it.abo {
        list.remove(&it.id);
        return Ok(());
    }
    let name: String = it.name.trim().chars().take(120).collect();
    let mut e = match list.get(&it.id) {
        Some(e) => e.clone(),
        None => {
            if name.is_empty() {
                return Err("Der Kanalname fehlt.".into());
            }
            if list.len() >= MAX_ABOS {
                return Err(format!("Mehr als {MAX_ABOS} Abos gehen nicht."));
            }
            json!({ "id": it.id, "at": now })
        }
    };
    if !name.is_empty() {
        e["name"] = json!(name);
    }
    if let Some(a) = it.avatar.as_deref().filter(|a| avatar_ok(a)) {
        e["avatar"] = json!(a);
    }
    list.insert(it.id.clone(), e);
    Ok(())
}

fn list_json(list: &Map<String, Value>) -> Value {
    let mut items: Vec<Value> = list.values().cloned().collect();
    items.sort_by_key(|e| e["name"].as_str().unwrap_or("").to_lowercase());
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
    Ok(Json(list_json(&load(&crate::stale::data_dir(), &q.p))))
}

pub async fn list_set(Query(q): Query<PQ>, Json(it): Json<AboItem>) -> Result<Json<Value>, ApiError> {
    let id = crate::profiles::saved_profile(&q.p)?;
    let base = crate::stale::data_dir();
    let _g = LOCK.lock().await;
    let mut list = load(&base, id);
    apply(&mut list, &it, crate::stale::now_secs()).map_err(ApiError::bad)?;
    crate::profiles::write_atomic(&file(&base, id), &json!({ "items": list }).to_string())
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("Speichern fehlgeschlagen: {e}")))?;
    Ok(Json(list_json(&list)))
}

/// „vor 3 Stunden“, „vor 7 Std.“, „vor 9 Stunden gestreamt“, „3 days ago“ → Alter in Sekunden.
/// Ohne Zahl (Premiere, geplant) gibt es kein Alter.
pub fn parse_age(text: &str) -> Option<u64> {
    let t = text.to_lowercase();
    let digits: String = t.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
    let n: u64 = digits.parse().ok()?;
    const UNITS: [(&[&str], u64); 7] = [
        (&["jahr", "year"], 365 * 86400),
        (&["monat", "month"], 30 * 86400),
        (&["woche", "week"], 7 * 86400),
        (&["tag", "day"], 86400),
        (&["stunde", "std", "hour"], 3600),
        (&["min"], 60),
        (&["sek", "sec"], 1),
    ];
    UNITS.iter().find(|(keys, _)| keys.iter().any(|k| t.contains(k))).map(|(_, s)| n * s)
}

/// Neueste Videos aller Abos, neueste zuerst. Fehlt ein Kanal, kommen die anderen trotzdem.
pub async fn feed(State(st): State<Arc<AppState>>, Query(q): Query<PQ>) -> Result<Json<Value>, ApiError> {
    if !crate::profiles::valid(&q.p) {
        return Err(ApiError::not_found("Unbekanntes Profil"));
    }
    if q.p == "gast" {
        return Ok(Json(json!({ "items": [], "channels": 0, "failed": 0 })));
    }
    let mut abos: Vec<Value> = load(&crate::stale::data_dir(), &q.p).into_values().collect();
    abos.sort_by_key(|e| std::cmp::Reverse(e["at"].as_u64().unwrap_or(0)));
    abos.truncate(FEED_CHANNELS);
    let ids: Vec<String> = abos.iter().filter_map(|e| e["id"].as_str().map(str::to_string)).collect();
    // nach „kein Bot“ keine weiteren Kanäle mehr anfragen (jede Anfrage verlängert die Sperre eher)
    let blocked = Arc::new(AtomicBool::new(false));
    let results: Vec<Option<Value>> = stream::iter(ids.iter().cloned())
        .map(|id| {
            let st = st.clone();
            let blocked = blocked.clone();
            async move {
                let key = format!("yt:channel:{id}");
                if let Some(v) = st.cache.get(&key, T_LIST) {
                    return Some(v);
                }
                if blocked.load(Ordering::Relaxed) {
                    return None;
                }
                match innertube::channel(&id).await {
                    Ok(v) if !v["name"].as_str().unwrap_or("").is_empty() => {
                        st.cache.put(key, v.clone());
                        Some(v)
                    }
                    Ok(_) => None,
                    Err(e) => {
                        if matches!(e, YtError::Bot) {
                            blocked.store(true, Ordering::Relaxed);
                        }
                        None
                    }
                }
            }
        })
        .buffer_unordered(FEED_PARALLEL)
        .collect()
        .await;
    let failed = results.iter().filter(|r| r.is_none()).count();
    let mut items = Vec::new();
    for c in results.into_iter().flatten() {
        for v in c["items"].as_array().into_iter().flatten().take(15) {
            if v["upcoming"] == true {
                continue;
            }
            let mut v = v.clone();
            v["age"] = json!(v["published"].as_str().and_then(parse_age));
            v["channelAvatar"] = c["avatar"].clone();
            items.push(v);
        }
    }
    // ohne Alter (z. B. Live) ans Ende
    items.sort_by_key(|v| v["age"].as_u64().unwrap_or(u64::MAX));
    items.truncate(FEED_MAX);
    Ok(Json(json!({
        "items": items,
        "channels": ids.len(),
        "failed": failed,
        "bot": blocked.load(Ordering::Relaxed),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CID: &str = "UCuAXFkgsw1L7xaCfnd5JJOw";

    fn item(id: &str, name: &str, abo: bool) -> AboItem {
        AboItem { id: id.into(), name: name.into(), avatar: Some("https://yt3.ggpht.com/abc=s88".into()), abo }
    }

    #[test]
    fn alter_aus_echten_texten() {
        // so stehen sie in Antworten von YouTube (hl=de)
        assert_eq!(parse_age("vor 1 Tag"), Some(86400));
        assert_eq!(parse_age("vor 4 Tagen"), Some(4 * 86400));
        assert_eq!(parse_age("vor 1 Stunde"), Some(3600));
        assert_eq!(parse_age("vor 7 Std."), Some(7 * 3600));
        assert_eq!(parse_age("vor 51 Minuten"), Some(51 * 60));
        assert_eq!(parse_age("vor 9 Stunden gestreamt"), Some(9 * 3600));
        assert_eq!(parse_age("vor 2 Wochen"), Some(14 * 86400));
        assert_eq!(parse_age("vor 10 Monaten"), Some(300 * 86400));
        assert_eq!(parse_age("vor 17 Jahren"), Some(17 * 365 * 86400));
        assert_eq!(parse_age("3 days ago"), Some(3 * 86400));
        assert_eq!(parse_age("Premiere am 28.11.26"), None, "Zahl ohne Einheit ist kein Alter");
        assert_eq!(parse_age("Geplant"), None);
        assert!(parse_age("vor 2 Stunden").unwrap() < parse_age("vor 1 Tag").unwrap());
    }

    #[test]
    fn abonnieren_und_beenden() {
        let mut l = Map::new();
        apply(&mut l, &item(CID, "  Rick Astley ", true), 100).unwrap();
        assert_eq!(l[CID]["name"], "Rick Astley");
        assert_eq!(l[CID]["at"], 100);
        assert_eq!(l[CID]["avatar"], "https://yt3.ggpht.com/abc=s88");
        // erneut abonnieren ändert den Zeitpunkt nicht
        apply(&mut l, &item(CID, "Rick", true), 200).unwrap();
        assert_eq!(l[CID]["at"], 100);
        assert_eq!(l[CID]["name"], "Rick");
        apply(&mut l, &item(CID, "", false), 300).unwrap();
        assert!(l.is_empty());
    }

    #[test]
    fn ungueltiges_wird_abgelehnt() {
        let mut l = Map::new();
        assert!(apply(&mut l, &item("../x", "X", true), 1).is_err());
        assert!(apply(&mut l, &item(CID, " ", true), 1).is_err(), "neues Abo braucht einen Namen");
        let mut bad = item(CID, "X", true);
        bad.avatar = Some("https://evil.example/a.png".into());
        apply(&mut l, &bad, 1).unwrap();
        assert!(l[CID].get("avatar").is_none(), "fremde Bild-Hosts fliegen raus");
    }
}
