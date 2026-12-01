//! Übersichtsseiten von AniWorld: Start, Alle Animes, Beliebt, Kalender (nach dem Vorbild des NINA-Skins).

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{Query, State},
    Json,
};
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    ani::{get_html, img_src, poster_path, slug_from_path},
    ApiError, AppState,
};

const T_PAGE: Duration = Duration::from_secs(600);
const T_LIST: Duration = Duration::from_secs(1800);


fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("Selektor")
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}'))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sichtbarer Text (ohne noscript/script/style/Bilder und ohne „visually-hidden“).
pub fn text_of(el: ElementRef) -> String {
    fn walk(el: ElementRef, out: &mut String) {
        for c in el.children() {
            if let Some(t) = c.value().as_text() {
                out.push_str(t);
            } else if let Some(e) = ElementRef::wrap(c) {
                let hidden = e.value().attr("class").map(|c| c.split_whitespace().any(|x| x == "visually-hidden")).unwrap_or(false);
                if !hidden && !matches!(e.value().name(), "noscript" | "script" | "style" | "img") {
                    walk(e, out);
                }
            }
        }
    }
    let mut s = String::new();
    walk(el, &mut s);
    clean(&s)
}

pub fn img_of(el: ElementRef) -> String {
    el.select(&sel("img")).next().map(img_src).unwrap_or_default()
}

/// Eine Cover-Karte: { slug, title, img, sub } aus einem Link auf eine Serie.
pub fn card_of(a: ElementRef) -> Option<Value> {
    let slug = slug_from_path(a.value().attr("href")?)?;
    let title = a
        .select(&sel(".v2-poster__title"))
        .next()
        .and_then(|t| t.value().attr("title").map(clean).or_else(|| Some(text_of(t))))
        .filter(|t| !t.is_empty())
        .or_else(|| a.select(&sel("img")).next().and_then(|i| i.value().attr("alt")).map(clean).filter(|t| !t.is_empty()))
        .or_else(|| a.value().attr("title").map(clean).filter(|t| !t.is_empty()))?;
    let sub = a.select(&sel(".v2-poster__sub")).next().map(text_of).unwrap_or_default();
    // kleine Poster reichen für Karten (die großen laufen sonst alle übers VPN)
    let img = img_of(a).replace("/channel/desktop/", "/channel/mobile/");
    Some(json!({"slug": slug, "title": title, "img": img, "sub": sub}))
}

fn cards_from<'a>(anchors: impl Iterator<Item = ElementRef<'a>>) -> Vec<Value> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for a in anchors {
        if let Some(c) = card_of(a) {
            let slug = c["slug"].as_str().unwrap_or("").to_string();
            if seen.contains(&slug) || c["img"].as_str().unwrap_or("").is_empty() {
                continue;
            }
            seen.push(slug);
            out.push(c);
        }
    }
    out
}

/// Startseite: oben die großen Bilder (Hero), darunter die Regale („Angesagt“, „Neu auf AniWorld“ …).
pub fn parse_home(html: &str) -> Value {
    let doc = Html::parse_document(html);
    let mut hero: Vec<Value> = Vec::new();
    for slide in doc.select(&sel(".home-hero-slide")) {
        let Some(a) = slide.select(&sel("a.home-hero-overlay[href]")).next() else { continue };
        let Some(slug) = a.value().attr("href").and_then(slug_from_path) else { continue };
        if hero.iter().any(|h| h["slug"] == slug.as_str()) {
            continue;
        }
        let title = a.select(&sel(".home-hero-title")).next().map(text_of).unwrap_or_default();
        // breites Bild: erste Adresse aus der Desktop-Quelle des Hintergrunds
        let img = slide
            .select(&sel(".home-hero-bg source[srcset]"))
            .filter_map(|s| s.value().attr("srcset"))
            .map(|ss| ss.split(',').next().unwrap_or("").split_whitespace().next().unwrap_or("").to_string())
            .find(|u| u.contains("desktop"))
            .or_else(|| slide.select(&sel(".home-hero-bg img")).next().map(img_src))
            .map(|u| u.replace("format=avif", "format=jpg").replace("format=webp", "format=jpg"))
            .unwrap_or_default();
        if title.is_empty() || img.is_empty() {
            continue;
        }
        hero.push(json!({"slug": slug, "title": title, "img": img, "sub": ""}));
    }
    let mut sections: Vec<Value> = Vec::new();
    for head in doc.select(&sel(".v2-head")) {
        let Some(h) = head.select(&sel("h2")).next() else { continue };
        let mut anchors: Vec<ElementRef> = Vec::new();
        for e in head.next_siblings().filter_map(ElementRef::wrap) {
            if e.value().attr("class").map(|c| c.split_whitespace().any(|x| x == "v2-head")).unwrap_or(false) {
                break;
            }
            // bei Reitern (Aktuell/Heute/Woche) nur den sichtbaren
            let scope = e.select(&sel(".tab-pane.active")).next().unwrap_or(e);
            anchors.extend(scope.select(&sel("a.v2-poster[href]")));
        }
        let cards = cards_from(anchors.into_iter());
        if cards.len() >= 3 {
            sections.push(json!({"title": text_of(h), "cards": cards}));
        }
    }
    json!({"hero": hero, "sections": sections})
}

/// Seiten aus Cover-Karten (z. B. „Beliebt“).
pub fn parse_cards(html: &str) -> Value {
    let doc = Html::parse_document(html);
    let cards = cards_from(doc.select(&sel("a.show-card[href], a.v2-poster[href]")));
    let title = doc.select(&sel("h1")).next().map(text_of).filter(|t| !t.is_empty()).unwrap_or_else(|| "Beliebt".into());
    json!({"title": title, "cards": cards})
}

/// „Alle Animes“ (Seite nach Genre sortiert): Titel mit ihren Genres.
pub fn parse_all(html: &str) -> Value {
    let doc = Html::parse_document(html);
    let mut order: Vec<String> = Vec::new();
    let mut map: std::collections::HashMap<String, (String, String, Vec<String>)> = std::collections::HashMap::new();
    let mut genre = String::new();
    for e in doc.select(&sel("h3, li.series-item > a[href]")) {
        if e.value().name() == "h3" {
            genre = text_of(e);
            continue;
        }
        let Some(slug) = e.value().attr("href").and_then(slug_from_path) else { continue };
        let title = text_of(e);
        if title.is_empty() {
            continue;
        }
        let alt: String = e
            .parent()
            .and_then(ElementRef::wrap)
            .and_then(|li| li.value().attr("data-search"))
            .map(clean)
            .unwrap_or_default()
            .chars()
            .take(160)
            .collect();
        let entry = map.entry(slug.clone()).or_insert_with(|| {
            order.push(slug.clone());
            (title, alt, Vec::new())
        });
        if !genre.is_empty() && !entry.2.contains(&genre) {
            entry.2.push(genre.clone());
        }
    }
    let items: Vec<Value> = order
        .iter()
        .filter_map(|s| map.get(s).map(|(t, a, g)| json!({"slug": s, "title": t, "alt": a, "genres": g})))
        .collect();
    json!({"title": "Alle Animes", "items": items})
}

// ---------- Kalender (JSON von /api/calendar) ----------

/// Tage seit 1970-01-01 für ein Datum (proleptisch gregorianisch).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_date(s: &str) -> Option<(i64, i64, i64)> {
    let mut it = s.split('-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    Some((y, m, d))
}

/// Heutiger Tag (Tage seit 1970) in deutscher Zeit (grob: Sommerzeit April–September).
fn today_berlin(now_secs: i64) -> i64 {
    let utc_day = now_secs.div_euclid(86400);
    // Monat grob bestimmen (für die Sommerzeit reicht das)
    let month = {
        let z = utc_day + 719468;
        let era = z.div_euclid(146097);
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        if mp < 10 { mp + 3 } else { mp - 9 }
    };
    let off = if (4..=9).contains(&month) { 2 * 3600 } else { 3600 };
    (now_secs + off).div_euclid(86400)
}

pub fn parse_calendar(body: &str, today: i64) -> Value {
    const WD: [&str; 7] = ["Donnerstag", "Freitag", "Samstag", "Sonntag", "Montag", "Dienstag", "Mittwoch"];
    let Ok(v) = serde_json::from_str::<Value>(body) else { return json!({"days": []}) };
    let Some(map) = v.as_object() else { return json!({"days": []}) };
    let mut dates: Vec<&String> = map.keys().collect();
    dates.sort();
    let mut days: Vec<Value> = Vec::new();
    for date in dates {
        let Some((y, m, d)) = parse_date(date) else { continue };
        let day = days_from_civil(y, m, d);
        // gestern bis eine Woche voraus
        if day < today - 1 || day > today + 6 {
            continue;
        }
        let label = match day - today {
            -1 => "Gestern".to_string(),
            0 => "Heute".to_string(),
            1 => "Morgen".to_string(),
            _ => format!("{}, {:02}.{:02}.", WD[day.rem_euclid(7) as usize], d, m),
        };
        let mut entries: Vec<Value> = Vec::new();
        for e in map[date].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            let Some(slug) = e["url"].as_str().and_then(slug_from_path) else { continue };
            let season = e["season"].as_u64().unwrap_or(0);
            let lang = match e["language_id"].as_u64() {
                Some(1) => "Deutsch",
                Some(2) => "Eng-Sub",
                Some(3) => "Ger-Sub",
                _ => "",
            };
            let img = e["cover_url"]
                .as_str()
                .filter(|u| u.starts_with("/media/"))
                .map(|u| format!("{}?format=jpg", u.replace("/channel/desktop/", "/channel/mobile/")))
                .unwrap_or_else(|| poster_path(e["poster"].as_str().unwrap_or("")));
            entries.push(json!({
                "slug": slug, "title": clean(e["title"].as_str().unwrap_or("")),
                "season": season, "episode": e["episode"].as_u64().unwrap_or(0), "film": season == 0,
                "time": e["time"].as_str().unwrap_or(""), "lang": lang,
                "out": e["released"].as_bool().unwrap_or(false), "img": img,
            }));
        }
        if !entries.is_empty() {
            days.push(json!({"label": label, "today": day == today, "entries": entries}));
        }
    }
    json!({"days": days})
}

type St = State<Arc<AppState>>;

pub async fn home(State(st): St) -> Result<Json<Value>, ApiError> {
    if let Some(v) = st.cache.get("page:home", T_PAGE) {
        return Ok(Json(v));
    }
    let html = get_html(&st, "/", "v2-head").await?;
    let v = parse_home(&html);
    st.cache.put("page:home".into(), v.clone());
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct ListQ {
    kind: String,
}

pub async fn list(State(st): St, Query(q): Query<ListQ>) -> Result<Json<Value>, ApiError> {
    let key = format!("page:list:{}", q.kind);
    if let Some(v) = st.cache.get(&key, T_LIST) {
        return Ok(Json(v));
    }
    let v = match q.kind.as_str() {
        "all" => parse_all(&get_html(&st, "/animes?by=genre", "series-item").await?),
        "popular" => parse_cards(&get_html(&st, "/beliebte-animes", "show-card").await?),
        _ => return Err(ApiError::bad("Unbekannte Liste")),
    };
    st.cache.put(key, v.clone());
    Ok(Json(v))
}

pub async fn calendar(State(st): St) -> Result<Json<Value>, ApiError> {
    if let Some(v) = st.cache.get("page:calendar", T_PAGE) {
        return Ok(Json(v));
    }
    let mut body: Option<String> = None;
    if let Ok(r) = st
        .http
        .get(format!("{}/api/calendar", st.base))
        .header(reqwest::header::USER_AGENT, crate::UA)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        if r.status().is_success() {
            body = r.text().await.ok().filter(|t| t.trim_start().starts_with('{'));
        }
    }
    let body = match body {
        Some(b) => b,
        None => st
            .browser
            .eval_after_load(&format!("{}/animekalender", st.base), "fetch('/api/calendar',{credentials:'include'}).then(r=>r.text())", Duration::from_secs(45))
            .await?
            .as_str()
            .unwrap_or("{}")
            .to_string(),
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let v = parse_calendar(&body, today_berlin(now));
    st.cache.put("page:calendar".into(), v.clone());
    Ok(Json(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ausschnitte aus den echten Seiten (AniWorld, Stand Dezember 2026)

    #[test]
    fn home_hero_and_shelves() {
        let html = r##"<div class="swiper-slide"><div class="home-hero-slide"><picture class="home-hero-bg">
            <source type="image/avif" media="(min-width: 992px)" srcset=" /media/images/backdrop/hero-desktop/AbC-1?format=avif 1440w, /media/images/backdrop/hero-2x-desktop/AbC-1?format=avif 2880w "></picture>
            <a href="/anime/overgeared" class="home-hero-overlay"><h2 class="home-hero-title">Overgeared</h2></a></div></div>
          <div class="v2-head"><h2>Neu auf AniWorld</h2></div>
          <div class="v2-shelf"><ul>
            <li><a href="/anime/a" class="v2-poster"><img src="/media/images/channel/mobile/a-1?format=jpg" alt=""><span class="v2-poster__title" title="A">A</span><span class="v2-poster__sub">Action</span></a></li>
            <li><a href="/anime/b" class="v2-poster"><img src="/media/images/channel/mobile/b-1?format=jpg" alt=""><span class="v2-poster__title" title="B">B</span></a></li>
            <li><a href="/anime/c" class="v2-poster v2-poster--ranked"><img src="/media/images/channel/mobile/c-1?format=jpg" alt=""><span class="v2-poster__title"><span class="visually-hidden">3. </span>C</span></a></li></ul></div>
          <div class="v2-head"><h2>Leer</h2></div><div class="v2-shelf"></div>"##;
        let v = parse_home(html);
        assert_eq!(v["hero"][0]["slug"], "overgeared");
        assert_eq!(v["hero"][0]["img"], "/media/images/backdrop/hero-desktop/AbC-1?format=jpg");
        assert_eq!(v["sections"].as_array().unwrap().len(), 1);
        let s = &v["sections"][0];
        assert_eq!(s["title"], "Neu auf AniWorld");
        assert_eq!(s["cards"][0]["sub"], "Action");
        assert_eq!(s["cards"][2]["title"], "C");
    }

    #[test]
    fn popular_cards() {
        let html = r#"<h1>Beliebte Anime entdecken</h1>
          <a href="/anime/overgeared" class="show-card"><picture><img data-src="/media/images/channel/desktop/overgeared-feb8cy2u?format=jpg" src="data:image/gif;base64,R0" alt="Overgeared"></picture></a>
          <a href="/anime/overgeared" class="show-card"><img data-src="/x?format=jpg" alt="Doppelt"></a>"#;
        let v = parse_cards(html);
        assert_eq!(v["title"], "Beliebte Anime entdecken");
        assert_eq!(v["cards"].as_array().unwrap().len(), 1);
        assert_eq!(v["cards"][0]["title"], "Overgeared");
        assert_eq!(v["cards"][0]["img"], "/media/images/channel/mobile/overgeared-feb8cy2u?format=jpg");
    }

    #[test]
    fn all_by_genre() {
        let html = r#"<h1>Alle Einträge</h1>
          <div><h3 class="h5">Abenteuer</h3></div><ul class="series-list"><li class="series-item" data-search="alt a"><a href="/anime/a"> A</a></li></ul>
          <div><h3 class="h5">Comedy</h3></div><ul class="series-list"><li class="series-item"><a href="/anime/a">A</a></li><li class="series-item"><a href="/anime/b">B</a></li></ul>"#;
        let v = parse_all(html);
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["alt"], "alt a");
        assert_eq!(items[0]["genres"], json!(["Abenteuer", "Comedy"]));
        assert_eq!(items[1]["genres"], json!(["Comedy"]));
    }

    #[test]
    fn calendar_json() {
        let body = r#"{"2026-11-30":[{"title":"Alt","url":"/anime/alt/staffel-1","season":1,"episode":1}],
          "2026-12-01":[{"date":"2026-12-01","time":"14:05","title":"Nia","language_id":2,"season":1,"episode":9,"released":true,"url":"/anime/nia/staffel-1","poster":"nia-1","cover_url":"/media/images/channel/desktop/nia-1"}],
          "2026-12-03":[{"time":"13:40","title":"FX","language_id":3,"season":0,"episode":2,"url":"/anime/fx/staffel-0","poster":"fx-1"}]}"#;
        let today = days_from_civil(2026, 12, 1);
        let v = parse_calendar(body, today);
        let days = v["days"].as_array().unwrap();
        assert_eq!(days.len(), 3);
        assert_eq!(days[0]["label"], "Gestern");
        assert_eq!(days[1]["label"], "Heute");
        assert_eq!(days[1]["today"], true);
        let e = &days[1]["entries"][0];
        assert_eq!(e["slug"], "nia");
        assert_eq!(e["lang"], "Eng-Sub");
        assert_eq!(e["out"], true);
        assert_eq!(e["img"], "/media/images/channel/mobile/nia-1?format=jpg");
        assert_eq!(days[2]["label"], "Donnerstag, 03.12.");
        assert_eq!(days[2]["entries"][0]["film"], true);
        assert_eq!(days[2]["entries"][0]["img"], "/media/images/channel/mobile/fx-1?format=jpg");
    }

    #[test]
    fn berlin_day() {
        // 2026-12-01 23:30 UTC ist in Berlin schon der 2. Dezember
        let t = days_from_civil(2026, 12, 1) * 86400 + 23 * 3600 + 1800;
        assert_eq!(today_berlin(t), days_from_civil(2026, 12, 2));
    }
}
