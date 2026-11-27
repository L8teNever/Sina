// Nach Stream-Tube-Desktop (MIT, (c) Avaneesh Inamdar), angepasst für Sina.
//! Innertube (YouTubes interne API) mit dem WEB-Client: Suche, Vorschläge, Kanäle, Startseite, Videoseite.
//! Ergebnisse kommen als fertiges JSON für die Oberfläche (Videos und Kanäle, keine Shorts, keine Werbung).

use serde_json::{json, Value};

use super::json::*;
use super::{YtError, HL, GL};

const BASE: &str = "https://www.youtube.com/youtubei/v1";
pub const WEB_VERSION: &str = "2.20251120.01.00";

/// Kanal-Reiter „Videos“ (Protobuf-Parameter, wie youtube.com ihn schickt).
const VIDEOS_TAB: &str = "EgZ2aWRlb3PyBgQKAjoA";

/// Themenkanäle von YouTube („Erkunden“), seit es die Trends-Seite nicht mehr gibt.
pub const EXPLORE: &[(&str, &str)] = &[
    ("Musik", "UC-9-kyTW8ZkZNDHQJ6FgpwQ"),
    ("Gaming", "UCOpNcN46UbXVtpKMrmU4Abg"),
    ("Nachrichten", "UCYfdidRxbB8Qhf0Nx7ioOYw"),
    ("Sport", "UCEgdi0XIXXZ-qJOFPf4JSKw"),
    ("Lernen", "UCtFRv9O2AHqOZjjynzrv-xg"),
];

/// POST an YouTube mit JSON. Sperrt YouTube die Adresse („kein Bot“), kommt `YtError::Bot`.
pub async fn post(url: &str, body: &Value, headers: &[(&str, &str)]) -> Result<Value, YtError> {
    let mut rq = super::client().post(url).json(body);
    for (k, v) in headers {
        rq = rq.header(*k, *v);
    }
    let resp = rq.send().await.map_err(|e| YtError::Net(if e.is_timeout() { "Zeitüberschreitung".into() } else { e.to_string() }))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|_| YtError::Net("leere Antwort".into()))?;
    if status.as_u16() == 429 || (!status.is_success() && super::is_bot_check(text.get(..4000).unwrap_or(&text))) {
        return Err(YtError::Bot);
    }
    if !status.is_success() {
        return Err(YtError::Net(format!("YouTube antwortet mit {}", status.as_u16())));
    }
    serde_json::from_str(&text).map_err(|_| YtError::Net("YouTube schickt kein JSON".into()))
}

pub async fn call(endpoint: &str, mut body: Value) -> Result<Value, YtError> {
    body["context"] = json!({ "client": { "clientName": "WEB", "clientVersion": WEB_VERSION, "hl": HL, "gl": GL } });
    post(
        &format!("{BASE}/{endpoint}?prettyPrint=false"),
        &body,
        &[("X-YouTube-Client-Name", "1"), ("X-YouTube-Client-Version", WEB_VERSION), ("Origin", "https://www.youtube.com")],
    )
    .await
}

// ---------- Einträge einsammeln ----------

#[derive(Default)]
pub struct Page {
    pub items: Vec<Value>,
    pub cont: Option<String>,
}

impl Page {
    pub fn to_json(&self) -> Value {
        json!({ "items": self.items, "cont": self.cont })
    }
}

/// Läuft durch eine beliebige Innertube-Antwort und sammelt Videos, Kanäle und das letzte Weiterlade-Token.
pub fn collect_items(v: &Value) -> Page {
    let mut page = Page::default();
    walk(v, &mut page);
    // doppelte Videos (Regale wiederholen sich) nur einmal
    let mut seen = std::collections::HashSet::new();
    page.items.retain(|i| seen.insert(format!("{}:{}", i["type"], i["id"])));
    page
}

fn walk(v: &Value, page: &mut Page) {
    match v {
        Value::Object(m) => {
            for (k, c) in m {
                if AD_RENDERERS.contains(&k.as_str()) {
                    continue;
                }
                match k.as_str() {
                    "videoRenderer" | "compactVideoRenderer" | "gridVideoRenderer" | "playlistVideoRenderer" | "videoWithContextRenderer" => {
                        page.items.extend(parse_video_renderer(c));
                    }
                    "lockupViewModel" => page.items.extend(parse_lockup(c)),
                    "channelRenderer" | "gridChannelRenderer" => page.items.extend(parse_channel_renderer(c)),
                    "continuationItemRenderer" => {
                        if let Some(t) = continuation_token(c) {
                            page.cont = Some(t);
                        }
                    }
                    "nextContinuationData" => {
                        if let Some(t) = c.get("continuation").and_then(Value::as_str) {
                            page.cont = Some(t.to_string());
                        }
                    }
                    // Shorts gibt es in Version 1 nicht; Kopf, Menüs und Doppeltes überspringen
                    "reelItemRenderer" | "shortsLockupViewModel" | "reelShelfRenderer" | "richShelfRenderer" if is_shorts_shelf(k, c) => {}
                    "frameworkUpdates" | "topbar" | "header" | "engagementPanels" | "playerOverlays" | "menu" | "endScreen" => {}
                    _ => walk(c, page),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|c| walk(c, page)),
        _ => {}
    }
}

/// Shorts-Regale erkennen (richShelfRenderer ist manchmal auch ein normales Regal).
fn is_shorts_shelf(k: &str, c: &Value) -> bool {
    match k {
        "richShelfRenderer" => c.get("isShorts").and_then(Value::as_bool).unwrap_or(false) || find(c, "shortsLockupViewModel").is_some() || find(c, "reelItemRenderer").is_some(),
        _ => true,
    }
}

pub fn continuation_token(c: &Value) -> Option<String> {
    c.pointer("/continuationEndpoint/continuationCommand/token")
        .or_else(|| c.pointer("/button/buttonRenderer/command/continuationCommand/token"))
        .or_else(|| find(c, "continuationCommand").and_then(|x| x.get("token")))
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn default_thumb(id: &str) -> String {
    format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")
}

fn video(id: String, title: String, channel: String, channel_id: Option<String>, thumb: Option<String>) -> Value {
    json!({
        "type": "video",
        "thumb": thumb.unwrap_or_else(|| default_thumb(&id)),
        "id": id,
        "title": title,
        "channel": channel,
        "channelId": channel_id,
    })
}

fn parse_video_renderer(r: &Value) -> Option<Value> {
    if is_ad(r) || r.pointer("/navigationEndpoint/reelWatchEndpoint").is_some() {
        return None;
    }
    let id = r.get("videoId")?.as_str()?.to_string();
    if !super::valid_video_id(&id) {
        return None;
    }
    let title = opt_text(r.get("title")).or_else(|| opt_text(r.get("headline"))).unwrap_or_default();
    let owner = r.get("ownerText").or_else(|| r.get("longBylineText")).or_else(|| r.get("shortBylineText"));
    let channel = owner.map(text).unwrap_or_default();
    let channel_id = owner
        .and_then(|o| o.pointer("/runs/0/navigationEndpoint/browseEndpoint/browseId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut duration = opt_text(r.get("lengthText"));
    if duration.is_none() {
        let mut ov = Vec::new();
        find_all(r, "thumbnailOverlayTimeStatusRenderer", &mut ov);
        duration = ov.first().and_then(|o| opt_text(o.get("text")));
    }
    let badges = r.get("badges").map(|b| b.to_string()).unwrap_or_default();
    let live = badges.contains("LIVE_NOW") || duration.as_deref().is_some_and(|d| parse_duration(d).is_none() && !d.is_empty());
    let avatar = r
        .pointer("/channelThumbnailSupportedRenderers/channelThumbnailWithLinkRenderer/thumbnail")
        .or_else(|| r.get("channelThumbnail"))
        .and_then(small_thumb);
    let mut v = video(id, title, channel, channel_id, r.get("thumbnail").and_then(best_thumb));
    v["duration"] = json!(if live { None } else { duration });
    v["views"] = json!(opt_text(r.get("shortViewCountText")).or_else(|| opt_text(r.get("viewCountText"))));
    v["published"] = json!(opt_text(r.get("publishedTimeText")));
    v["avatar"] = json!(avatar);
    v["live"] = json!(live);
    v["upcoming"] = json!(r.get("upcomingEventData").is_some());
    Some(v)
}

/// Grobe Einordnung einer Metadaten-Zeile (deutsch und englisch).
fn kind_of(t: &str) -> &'static str {
    let l = t.to_lowercase();
    if ["aufruf", "view", "zuschauer", "watching", "wartend", "waiting"].iter().any(|w| l.contains(w)) {
        "views"
    } else if l.starts_with("vor ") || l.contains(" ago") || l.contains("gestreamt") || l.contains("streamed") || l.contains("premiere") || l.contains("geplant") {
        "published"
    } else {
        ""
    }
}

fn parse_lockup(l: &Value) -> Option<Value> {
    if is_ad(l) {
        return None;
    }
    let id = l.get("contentId")?.as_str()?.to_string();
    let ctype = l.get("contentType").and_then(Value::as_str).unwrap_or("");
    let meta = l.pointer("/metadata/lockupMetadataViewModel")?;
    let title = meta.pointer("/title/content").and_then(Value::as_str).unwrap_or("").to_string();
    let thumb_vm = l
        .pointer("/contentImage/thumbnailViewModel")
        .or_else(|| l.pointer("/contentImage/collectionThumbnailViewModel/primaryThumbnail/thumbnailViewModel"));
    let thumb = thumb_vm.and_then(|t| t.get("image")).and_then(best_thumb);
    let mut badges = Vec::new();
    if let Some(t) = thumb_vm {
        let mut found = Vec::new();
        find_all(t, "thumbnailBadgeViewModel", &mut found);
        badges.extend(found.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).map(str::to_string));
    }
    let (mut channel, mut channel_id, mut views, mut published) = (None, None, None, None);
    let mut others = Vec::new();
    for row in meta.pointer("/metadata/contentMetadataViewModel/metadataRows").and_then(Value::as_array).into_iter().flatten() {
        for part in row.get("metadataParts").and_then(Value::as_array).into_iter().flatten() {
            let Some(tx) = part.pointer("/text/content").and_then(Value::as_str).map(str::trim) else { continue };
            if tx.is_empty() {
                continue;
            }
            let browse = find(part, "browseEndpoint").and_then(|b| b.get("browseId")).and_then(Value::as_str);
            if let Some(b) = browse.filter(|b| b.starts_with("UC")) {
                channel = Some(tx.to_string());
                channel_id = Some(b.to_string());
            } else {
                match kind_of(tx) {
                    "views" => views = Some(tx.to_string()),
                    "published" => published = Some(tx.to_string()),
                    _ => others.push(tx.to_string()),
                }
            }
        }
    }
    if channel_id.is_none() {
        let mut eps = Vec::new();
        find_all(l, "browseEndpoint", &mut eps);
        channel_id = eps.iter().filter_map(|b| b.get("browseId").and_then(Value::as_str)).find(|b| b.starts_with("UC")).map(str::to_string);
    }
    if channel.is_none() {
        channel = others.first().cloned();
    }
    let avatar = meta.pointer("/image/decoratedAvatarViewModel/avatar/avatarViewModel/image").and_then(small_thumb);
    match ctype {
        "LOCKUP_CONTENT_TYPE_VIDEO" | "LOCKUP_CONTENT_TYPE_MUSIC" => {
            if !super::valid_video_id(&id) {
                return None;
            }
            let live = badges.iter().any(|b| b.eq_ignore_ascii_case("live") || b.eq_ignore_ascii_case("live-übertragung"));
            let duration = badges.iter().find(|b| parse_duration(b).is_some()).cloned();
            let mut v = video(id, title, channel.unwrap_or_default(), channel_id, thumb);
            v["duration"] = json!(duration);
            v["views"] = json!(views);
            v["published"] = json!(published);
            v["avatar"] = json!(avatar);
            v["live"] = json!(live);
            v["upcoming"] = json!(badges.iter().any(|b| b.eq_ignore_ascii_case("upcoming") || b.eq_ignore_ascii_case("demnächst")));
            Some(v)
        }
        "LOCKUP_CONTENT_TYPE_CHANNEL" if super::valid_channel_id(&id) => Some(json!({ "type": "channel", "id": id, "name": title, "avatar": thumb })),
        _ => None,
    }
}

fn parse_channel_renderer(r: &Value) -> Option<Value> {
    let id = r.get("channelId")?.as_str()?.to_string();
    if !super::valid_channel_id(&id) {
        return None;
    }
    // In der Suche steht in „subscriberCountText“ oft der @Name und in „videoCountText“ die Abonnenten
    let a = opt_text(r.get("subscriberCountText"));
    let b = opt_text(r.get("videoCountText"));
    let (handle, subs) = match &a {
        Some(x) if x.starts_with('@') => (Some(x.clone()), b),
        _ => (None, a),
    };
    Some(json!({
        "type": "channel",
        "id": id,
        "name": opt_text(r.get("title")).unwrap_or_default(),
        "avatar": r.get("thumbnail").and_then(best_thumb),
        "handle": handle,
        "subs": subs,
    }))
}

// ---------- Abfragen ----------

pub async fn search(query: &str) -> Result<Page, YtError> {
    Ok(collect_items(&call("search", json!({ "query": query })).await?))
}

pub async fn search_continue(token: &str) -> Result<Page, YtError> {
    let r = call("search", json!({ "continuation": token })).await?;
    let mut page = Page::default();
    if let Some(cmds) = r.get("onResponseReceivedCommands") {
        walk(cmds, &mut page);
    }
    let rest = collect_items(&r);
    if page.items.is_empty() {
        return Ok(rest);
    }
    page.cont = page.cont.or(rest.cont);
    Ok(page)
}

pub async fn suggestions(query: &str) -> Result<Vec<String>, YtError> {
    let url = format!(
        "https://suggestqueries-clients6.youtube.com/complete/search?client=youtube&ds=yt&hl={HL}&gl={GL}&q={}",
        urlencoding::encode(query)
    );
    let t = super::client()
        .get(&url)
        .send()
        .await
        .map_err(|e| YtError::Net(e.to_string()))?
        .text()
        .await
        .map_err(|_| YtError::Net("leere Antwort".into()))?;
    Ok(parse_suggestions_jsonp(&t).unwrap_or_default())
}

/// `window.google.ac.h(["q",[["vorschlag",0,[..]],..],{..}])` → die Vorschläge.
pub fn parse_suggestions_jsonp(t: &str) -> Option<Vec<String>> {
    let start = t.find('(')? + 1;
    let end = t.rfind(')')?;
    let v: Value = serde_json::from_str(t.get(start..end)?).ok()?;
    Some(
        v.get(1)?
            .as_array()?
            .iter()
            .filter_map(|e| e.get(0).and_then(Value::as_str).or_else(|| e.as_str()).map(str::to_string))
            .collect(),
    )
}

/// Ein Themenkanal als Regal für die Startseite.
pub async fn explore(title: &str, id: &str) -> Result<Value, YtError> {
    let r = call("browse", json!({ "browseId": id })).await?;
    let mut page = collect_items(&r);
    page.items.retain(|i| i["type"] == "video" && i["upcoming"] != true);
    page.items.truncate(24);
    Ok(json!({ "title": title, "items": page.items }))
}

/// Kanalseite (Reiter „Videos“) oder deren Fortsetzung.
pub async fn channel(id: &str) -> Result<Value, YtError> {
    let r = call("browse", json!({ "browseId": id, "params": VIDEOS_TAB })).await?;
    Ok(parse_channel(&r, id))
}

pub async fn browse_continue(token: &str) -> Result<Page, YtError> {
    Ok(collect_items(&call("browse", json!({ "continuation": token })).await?))
}

pub fn parse_channel(r: &Value, id: &str) -> Value {
    let mut name = String::new();
    let mut avatar = None;
    let mut banner = None;
    let mut description = None;
    let mut handle = None;
    let mut subs = None;
    if let Some(md) = r.pointer("/metadata/channelMetadataRenderer") {
        name = s(md, "/title").unwrap_or_default();
        description = s(md, "/description").filter(|d| !d.is_empty());
        avatar = md.get("avatar").and_then(best_thumb);
    }
    if let Some(ph) = r.pointer("/header/pageHeaderRenderer/content/pageHeaderViewModel") {
        if name.is_empty() {
            name = s(ph, "/title/dynamicTextViewModel/text/content").unwrap_or_default();
        }
        if avatar.is_none() {
            avatar = ph.pointer("/image/decoratedAvatarViewModel/avatar/avatarViewModel/image").and_then(best_thumb);
        }
        banner = ph.pointer("/banner/imageBannerViewModel/image").and_then(best_thumb);
        for row in ph.pointer("/metadata/contentMetadataViewModel/metadataRows").and_then(Value::as_array).into_iter().flatten() {
            for part in row.get("metadataParts").and_then(Value::as_array).into_iter().flatten() {
                if let Some(t) = part.pointer("/text/content").and_then(Value::as_str) {
                    let low = t.to_lowercase();
                    if t.starts_with('@') {
                        handle = Some(t.to_string());
                    } else if low.contains("abonnent") || low.contains("subscriber") {
                        subs = Some(t.to_string());
                    }
                }
            }
        }
    } else if let Some(c4) = r.pointer("/header/c4TabbedHeaderRenderer") {
        banner = c4.get("banner").and_then(best_thumb);
        subs = opt_text(c4.get("subscriberCountText"));
    }
    // Inhalt des gewählten Reiters
    let mut page = Page::default();
    for t in r.pointer("/contents/twoColumnBrowseResultsRenderer/tabs").and_then(Value::as_array).into_iter().flatten() {
        let Some(tr) = t.get("tabRenderer") else { continue };
        if tr.get("selected").and_then(Value::as_bool).unwrap_or(false) {
            if let Some(c) = tr.get("content") {
                page = collect_items(c);
            }
        }
    }
    page.items.retain(|i| i["type"] == "video");
    for v in page.items.iter_mut() {
        if v["channel"].as_str().unwrap_or("").is_empty() {
            v["channel"] = json!(name);
        }
        if v["channelId"].is_null() {
            v["channelId"] = json!(id);
        }
    }
    json!({
        "id": id,
        "name": name,
        "avatar": avatar,
        "banner": banner,
        "description": description,
        "handle": handle,
        "subs": subs,
        "items": page.items,
        "cont": page.cont,
    })
}

/// Videoseite: Titel, Kanal, Beschreibung, Kapitel und ähnliche Videos (Endpunkt „next“).
pub async fn watch_next(id: &str) -> Result<Value, YtError> {
    let r = call("next", json!({ "videoId": id, "contentCheckOk": true, "racyCheckOk": true })).await?;
    Ok(parse_watch(&r, id))
}

/// Weitere Vorschläge („Als Nächstes“) über das Token aus `relatedCont`.
pub async fn next_continue(token: &str) -> Result<Page, YtError> {
    Ok(parse_next_continue(&call("next", json!({ "continuation": token })).await?))
}

/// Nur die angehängten Vorschläge lesen (nicht Kommentare oder Seitenleisten der Antwort).
pub fn parse_next_continue(r: &Value) -> Page {
    let mut page = Page::default();
    for e in r.get("onResponseReceivedEndpoints").and_then(Value::as_array).into_iter().flatten() {
        if let Some(items) = e.pointer("/appendContinuationItemsAction/continuationItems") {
            let p = collect_items(items);
            page.items.extend(p.items);
            if p.cont.is_some() {
                page.cont = p.cont;
            }
        }
    }
    page.items.retain(|i| i["type"] == "video" && i["upcoming"] != true);
    page
}

pub fn parse_watch(r: &Value, id: &str) -> Value {
    let results = r.pointer("/contents/twoColumnWatchNextResults").cloned().unwrap_or(Value::Null);
    let mut out = json!({ "id": id, "thumb": format!("https://i.ytimg.com/vi/{id}/maxresdefault.jpg") });
    if let Some(p) = find(&results, "videoPrimaryInfoRenderer") {
        out["title"] = json!(opt_text(p.get("title")).unwrap_or_default());
        out["views"] = json!(p.pointer("/viewCount/videoViewCountRenderer/viewCount").map(text).unwrap_or_default());
        out["date"] = json!(opt_text(p.get("dateText")).unwrap_or_default());
        out["live"] = json!(p.pointer("/viewCount/videoViewCountRenderer/isLive").and_then(Value::as_bool).unwrap_or(false));
    }
    let mut description = String::new();
    if let Some(sec) = find(&results, "videoSecondaryInfoRenderer") {
        if let Some(o) = sec.pointer("/owner/videoOwnerRenderer") {
            let mut name = opt_text(o.get("title")).unwrap_or_default();
            if name.is_empty() {
                name = s(o, "/attributedTitle/content").unwrap_or_default();
            }
            let cid = o
                .pointer("/navigationEndpoint/browseEndpoint/browseId")
                .or_else(|| o.pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| find(o, "browseEndpoint").and_then(|b| b.get("browseId")).and_then(Value::as_str).map(str::to_string));
            out["channel"] = json!({
                "name": name,
                "id": cid,
                "avatar": o.get("thumbnail").and_then(small_thumb),
                "subs": opt_text(o.get("subscriberCountText")),
            });
        }
        description = sec
            .pointer("/attributedDescription/content")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| opt_text(sec.get("description")))
            .unwrap_or_default();
    }
    // Kapitel: aus der Leiste des Players, sonst aus der Beschreibung
    let mut chapters = Vec::new();
    let mut found = Vec::new();
    find_all(r, "chapterRenderer", &mut found);
    for c in found {
        let start = c.get("timeRangeStartMillis").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0;
        chapters.push(json!({ "title": opt_text(c.get("title")).unwrap_or_default(), "start": start }));
    }
    if chapters.is_empty() {
        chapters = chapters_from_description(&description).into_iter().map(|(t, s)| json!({ "title": t, "start": s })).collect();
    }
    out["description"] = json!(description);
    out["chapters"] = json!(chapters);
    let mut related = results.pointer("/secondaryResults").map(collect_items).unwrap_or_default();
    related.items.retain(|i| i["type"] == "video" && i["id"] != id && i["upcoming"] != true);
    out["related"] = json!(related.items);
    out["relatedCont"] = json!(related.cont);
    out
}

/// Zeilen wie „0:00 Intro“ aus der Beschreibung (mindestens drei, ab 0:00).
pub fn chapters_from_description(desc: &str) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for line in desc.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let hit = words.iter().take(3).enumerate().find_map(|(i, w)| {
            let w = w.trim_matches(|c: char| "()[]-".contains(c));
            if w.contains(':') {
                parse_duration(w).map(|s| (i, s))
            } else {
                None
            }
        });
        if let Some((idx, secs)) = hit {
            let title = words
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != idx)
                .map(|(_, w)| *w)
                .collect::<Vec<_>>()
                .join(" ")
                .trim_start_matches(|c: char| c == '-' || c == '–' || c == ':' || c == '|' || c.is_whitespace())
                .to_string();
            out.push((title, secs as f64));
        }
    }
    if out.len() >= 3 && out[0].1 == 0.0 {
        out
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "dQw4w9WgXcQ";

    #[test]
    fn suche_aus_gespeicherter_antwort() {
        let r = json!({"contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[
            {"itemSectionRenderer":{"contents":[
                {"videoRenderer":{"videoId":ID,"title":{"runs":[{"text":"Never Gonna"}]},
                    "ownerText":{"runs":[{"text":"Rick Astley","navigationEndpoint":{"browseEndpoint":{"browseId":"UCuAXFkgsw1L7xaCfnd5JJOw"}}}]},
                    "lengthText":{"simpleText":"3:33"},"viewCountText":{"simpleText":"1.700.000.000 Aufrufe"},
                    "publishedTimeText":{"simpleText":"vor 16 Jahren"},
                    "thumbnail":{"thumbnails":[{"url":"https://i.ytimg.com/vi/x/hq720.jpg","width":720,"height":404}]}}},
                {"videoRenderer":{"videoId":"abcdefghijk","title":{"runs":[{"text":"Short"}]},"navigationEndpoint":{"reelWatchEndpoint":{}}}},
                {"adSlotRenderer":{"videoRenderer":{"videoId":"zzzzzzzzzzz"}}},
                {"channelRenderer":{"channelId":"UCuAXFkgsw1L7xaCfnd5JJOw","title":{"simpleText":"Rick Astley"},
                    "subscriberCountText":{"simpleText":"@RickAstleyYT"},"videoCountText":{"simpleText":"4,2 Mio. Abonnenten"}}},
                {"reelShelfRenderer":{"items":[{"reelItemRenderer":{"videoId":"yyyyyyyyyyy"}}]}}
            ]}},
            {"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"TOKEN123"}}}}
        ]}}}}});
        let p = collect_items(&r);
        assert_eq!(p.items.len(), 2, "{:?}", p.items);
        let v = &p.items[0];
        assert_eq!(v["id"], ID);
        assert_eq!(v["title"], "Never Gonna");
        assert_eq!(v["channel"], "Rick Astley");
        assert_eq!(v["channelId"], "UCuAXFkgsw1L7xaCfnd5JJOw");
        assert_eq!(v["duration"], "3:33");
        assert_eq!(v["live"], false);
        assert_eq!(p.items[1]["type"], "channel");
        assert_eq!(p.items[1]["handle"], "@RickAstleyYT");
        assert_eq!(p.cont.as_deref(), Some("TOKEN123"));
    }

    #[test]
    fn lockup_auf_deutsch() {
        let r = json!({"lockupViewModel":{"contentId":ID,"contentType":"LOCKUP_CONTENT_TYPE_VIDEO",
            "contentImage":{"thumbnailViewModel":{"image":{"sources":[{"url":"https://i.ytimg.com/vi/a/hq.jpg","width":360}]},
                "overlays":[{"thumbnailBadgeViewModel":{"text":"12:05"}}]}},
            "metadata":{"lockupMetadataViewModel":{"title":{"content":"Titel"},"metadata":{"contentMetadataViewModel":{"metadataRows":[
                {"metadataParts":[{"text":{"content":"Kanal"},"x":{"browseEndpoint":{"browseId":"UCuAXFkgsw1L7xaCfnd5JJOw"}}}]},
                {"metadataParts":[{"text":{"content":"1234 Aufrufe"}},{"text":{"content":"vor 2 Tagen"}}]}]}}}}}});
        let p = collect_items(&r);
        let v = &p.items[0];
        assert_eq!(v["duration"], "12:05");
        assert_eq!(v["views"], "1234 Aufrufe");
        assert_eq!(v["published"], "vor 2 Tagen");
        assert_eq!(v["channel"], "Kanal");
        let short = json!({"lockupViewModel":{"contentId":ID,"contentType":"LOCKUP_CONTENT_TYPE_SHORT","metadata":{"lockupMetadataViewModel":{}}}});
        assert!(collect_items(&short).items.is_empty());
    }

    #[test]
    fn vorschlaege_und_kapitel() {
        let t = r#"window.google.ac.h(["lofi",[["lofi",0,[512]],["lofi girl",0,[512,433]]],{"k":1}])"#;
        assert_eq!(parse_suggestions_jsonp(t).unwrap(), vec!["lofi", "lofi girl"]);
        let c = chapters_from_description("Hallo\n0:00 Intro\n1:30 - Teil eins\n10:02 Ende");
        assert_eq!(c.len(), 3);
        assert_eq!(c[1], ("Teil eins".to_string(), 90.0));
        assert!(chapters_from_description("1:00 a\n2:00 b").is_empty());
    }

    #[test]
    fn weitere_vorschlaege_aus_echter_antwort() {
        let r: Value = serde_json::from_str(include_str!("../testdata_yt_next_cont.json")).unwrap();
        let p = parse_next_continue(&r);
        let ids: Vec<&str> = p.items.iter().filter_map(|i| i["id"].as_str()).collect();
        assert_eq!(ids, ["qwrrpBc7xWA", "DKq_GN1FENc", "JmcA9LIIXWw"]);
        assert_eq!(p.items[0]["title"], "Sandra - Maria Magdalena (Official Music Video)");
        let cont = p.cont.expect("Token für die nächsten Vorschläge");
        assert_ne!(cont, "KOMMENTARE", "das Token der Kommentare zählt nicht");
        assert!(cont.len() > 100);
    }
}
