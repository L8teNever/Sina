// Nach Stream-Tube-Desktop (MIT, (c) Avaneesh Inamdar), angepasst für Sina.
//! Abspielen über HLS: Die Apple-Clients von YouTube (visionOS, iOS) bekommen ein fertiges HLS-Manifest,
//! ohne PO-Token und ohne JavaScript-Prüfung. Deshalb braucht Sina hier keine JS-Engine.
//! Die Adressen gelten nur für die IP, die sie geholt hat: Manifest und Segmente laufen über /api/hls.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use super::json::s;
use super::{innertube, YtError, GL, HL};

const VISION_VERSION: &str = "1.02";
const VISION_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const IOS_VERSION: &str = "20.10.4";
const IOS_UA: &str = "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";

/// Ein Apple-Client, dessen Antwort ein HLS-Manifest enthält.
struct HlsClient {
    label: &'static str,
    id: &'static str,
    version: &'static str,
    ua: &'static str,
    client: Value,
    /// iOS lässt das Manifest bei der Besucher-ID der App weg: dort eigene Besucher-IDs durchprobieren
    visitor: bool,
}

fn visionos() -> HlsClient {
    HlsClient {
        label: "visionOS",
        id: "101",
        version: VISION_VERSION,
        ua: VISION_UA,
        client: json!({
            "clientName": "VISIONOS", "clientVersion": VISION_VERSION,
            "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
            "osName": "visionOS", "osVersion": "26.5.23O471",
        }),
        visitor: true,
    }
}

/// iOS spielt auch Videos „für Kinder“, die visionOS ablehnt.
fn ios() -> HlsClient {
    HlsClient {
        label: "iOS",
        id: "5",
        version: IOS_VERSION,
        ua: IOS_UA,
        client: json!({
            "clientName": "IOS", "clientVersion": IOS_VERSION,
            "deviceMake": "Apple", "deviceModel": "iPhone16,2",
            "osName": "iPhone", "osVersion": "18.3.2.22D82",
        }),
        visitor: false,
    }
}

/// Anonyme Besucher-ID: Anfragen mit ihr landen seltener bei „Bestätige, dass du kein Bot bist“.
static VISITOR: Mutex<Option<(String, Instant)>> = Mutex::new(None);
/// Die Besucher-ID, mit der iOS zuletzt ein Manifest bekam (manche Besucher landen in einem
/// Versuch ohne HLS; eine, die klappt, wird behalten).
static IOS_VISITOR: Mutex<String> = Mutex::new(String::new());

async fn visitor_data() -> Option<String> {
    let cached = VISITOR.lock().ok().and_then(|g| g.clone());
    if let Some((v, t)) = cached {
        if t.elapsed() < Duration::from_secs(6 * 3600) {
            return Some(v);
        }
    }
    let body = json!({ "context": { "client": { "clientName": "WEB", "clientVersion": innertube::WEB_VERSION, "hl": HL, "gl": GL } } });
    let r = innertube::post("https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false", &body, &[]).await.ok()?;
    let v = s(&r, "/responseContext/visitorData")?;
    if let Ok(mut g) = VISITOR.lock() {
        *g = Some((v.clone(), Instant::now()));
    }
    Some(v)
}

/// Fehler aus `playabilityStatus` (None = abspielbar).
pub fn playability_error(r: &Value) -> Option<YtError> {
    let status = r.pointer("/playabilityStatus/status").and_then(Value::as_str).unwrap_or("");
    if status == "OK" {
        return None;
    }
    let reason = r.pointer("/playabilityStatus/reason").and_then(Value::as_str).unwrap_or("");
    if super::is_bot_check(reason) {
        return Some(YtError::Bot);
    }
    let msg = match status {
        "LOGIN_REQUIRED" | "AGE_CHECK_REQUIRED" | "AGE_VERIFICATION_REQUIRED" => "Das Video ist altersbeschränkt oder braucht eine Anmeldung.".to_string(),
        "LIVE_STREAM_OFFLINE" => "Der Livestream hat noch nicht angefangen.".to_string(),
        _ if !reason.is_empty() => reason.to_string(),
        "" => "YouTube hat nicht geantwortet.".to_string(),
        other => format!("Nicht abspielbar ({other})."),
    };
    Some(YtError::Unplayable(msg))
}

async fn player_call(video_id: &str, c: &HlsClient, vd: &str) -> Result<Value, YtError> {
    let mut client = c.client.clone();
    client["userAgent"] = json!(c.ua);
    client["hl"] = json!(HL);
    client["gl"] = json!(GL);
    if !vd.is_empty() {
        client["visitorData"] = json!(vd);
    }
    let body = json!({ "videoId": video_id, "contentCheckOk": true, "racyCheckOk": true, "context": { "client": client } });
    let mut headers = vec![
        ("User-Agent", c.ua),
        ("X-YouTube-Client-Name", c.id),
        ("X-YouTube-Client-Version", c.version),
        ("Origin", "https://www.youtube.com"),
    ];
    if !vd.is_empty() {
        headers.push(("X-Goog-Visitor-Id", vd));
    }
    let r = innertube::post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false", &body, &headers).await?;
    match playability_error(&r) {
        Some(e) => Err(e),
        None => Ok(r),
    }
}

fn has_hls(r: &Value) -> bool {
    r.pointer("/streamingData/hlsManifestUrl").is_some()
}

async fn hls_client(video_id: &str, c: HlsClient) -> Result<Value, YtError> {
    let r = if c.visitor {
        player_call(video_id, &c, &visitor_data().await.unwrap_or_default()).await?
    } else {
        // erst die behaltene Besucher-ID, dann frische (jede Anfrage ohne ID ist ein neuer Besucher)
        let mut last = None;
        for attempt in 0..4 {
            let kept = IOS_VISITOR.lock().map(|g| g.clone()).unwrap_or_default();
            let vd = if attempt % 2 == 0 { kept.clone() } else { String::new() };
            let r = player_call(video_id, &c, &vd).await?;
            if has_hls(&r) {
                if vd.is_empty() {
                    if let (Some(v), Ok(mut g)) = (s(&r, "/responseContext/visitorData"), IOS_VISITOR.lock()) {
                        *g = v;
                    }
                }
                last = Some(r);
                break;
            }
            if !kept.is_empty() && vd == kept && attempt >= 2 {
                if let Ok(mut g) = IOS_VISITOR.lock() {
                    g.clear();
                }
            }
            last = Some(r);
        }
        last.ok_or_else(|| YtError::Net(format!("{}: keine Antwort", c.label)))?
    };
    if !has_hls(&r) {
        return Err(YtError::Unplayable(format!("{}: kein HLS-Manifest", c.label)));
    }
    Ok(r)
}

/// Stream eines Videos: HLS-Adresse und die wichtigsten Daten aus der Player-Antwort.
pub async fn resolve(video_id: &str) -> Result<Value, YtError> {
    // Erst visionOS, dann iOS (auch nach einer Bot-Sperre: die trifft nicht immer beide Clients)
    let r = match hls_client(video_id, visionos()).await {
        Ok(r) => r,
        Err(e1) => match hls_client(video_id, ios()).await {
            Ok(r) => r,
            Err(e2) => {
                if matches!(e1, YtError::Bot) || matches!(e2, YtError::Bot) {
                    return Err(YtError::Bot);
                }
                eprintln!("[yt] {video_id}: {} · {}", e1.message(), e2.message());
                // Die verständlichere Meldung zeigen (Altersgrenze o. Ä. statt „kein HLS“)
                return Err(match e1 {
                    YtError::Unplayable(m) if !m.contains("HLS") => YtError::Unplayable(m),
                    _ => match e2 {
                        YtError::Unplayable(m) if m.contains("HLS") => {
                            YtError::Unplayable("YouTube liefert für dieses Video gerade keinen HLS-Stream.".into())
                        }
                        other => other,
                    },
                });
            }
        },
    };
    let vd = r.get("videoDetails").cloned().unwrap_or(Value::Null);
    Ok(json!({
        "hls": s(&r, "/streamingData/hlsManifestUrl"),
        "title": s(&vd, "/title").unwrap_or_default(),
        "author": s(&vd, "/author").unwrap_or_default(),
        "channelId": s(&vd, "/channelId"),
        "length": s(&vd, "/lengthSeconds").and_then(|x| x.parse::<u64>().ok()).unwrap_or(0),
        "live": vd.get("isLive").and_then(Value::as_bool).unwrap_or(false),
    }))
}

/// Attribut aus einer HLS-Zeile (`KEY=wert` oder `KEY="wert"`), nur an einer Attributgrenze.
pub fn hls_attr(line: &str, key: &str) -> Option<String> {
    let mut search = line;
    loop {
        let i = search.find(&format!("{key}="))?;
        let before = search[..i].chars().last();
        let rest = &search[i + key.len() + 1..];
        if matches!(before, Some(':') | Some(',')) {
            return Some(match rest.strip_prefix('"') {
                Some(q) => q.split('"').next()?.to_string(),
                None => rest.split(',').next()?.to_string(),
            });
        }
        search = rest;
    }
}

/// Master-Playlist für den Browser: nur H.264-Varianten (die Segmente sind MPEG-TS, VP9 darin spielt kein
/// Browser), ohne I-Frame-Listen. Audio-Spuren (`#EXT-X-MEDIA`) bleiben, soweit eine Variante sie nutzt.
pub fn browser_master(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut head = Vec::new();
    let mut medias = Vec::new();
    let mut variants: Vec<(&str, &str)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if l.starts_with("#EXT-X-STREAM-INF") {
            if let Some(u) = lines.get(i + 1).filter(|u| !u.starts_with('#')) {
                let codecs = hls_attr(l, "CODECS").unwrap_or_default().to_lowercase();
                if codecs.is_empty() || codecs.contains("avc1") {
                    variants.push((l, u));
                }
                i += 2;
                continue;
            }
        } else if l.starts_with("#EXT-X-MEDIA") {
            medias.push(l);
        } else if l.starts_with('#') && !l.starts_with("#EXT-X-I-FRAME-STREAM-INF") {
            head.push(l);
        }
        i += 1;
    }
    if variants.is_empty() {
        return None;
    }
    let used = |m: &str| {
        let group = hls_attr(m, "GROUP-ID").unwrap_or_default();
        let ty = hls_attr(m, "TYPE").unwrap_or_default();
        let attr = match ty.as_str() {
            "AUDIO" => "AUDIO",
            "SUBTITLES" => "SUBTITLES",
            _ => return false,
        };
        variants.iter().any(|(l, _)| hls_attr(l, attr).as_deref() == Some(group.as_str()))
    };
    let mut out: Vec<String> = head.iter().map(|l| l.to_string()).collect();
    out.extend(medias.into_iter().filter(|m| used(m)).map(str::to_string));
    for (l, u) in variants {
        out.push(l.to_string());
        out.push(u.to_string());
    }
    Some(out.join("\n") + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_nur_h264_mit_tonspuren() {
        let m = "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n\
            #EXT-X-MEDIA:URI=\"https://manifest.googlevideo.com/a/itag/233/x\",TYPE=AUDIO,GROUP-ID=\"233\",NAME=\"Englisch\",DEFAULT=YES\n\
            #EXT-X-MEDIA:URI=\"https://manifest.googlevideo.com/a/itag/234/x\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Deutsch\",DEFAULT=NO\n\
            #EXT-X-MEDIA:URI=\"https://manifest.googlevideo.com/a/itag/999/x\",TYPE=AUDIO,GROUP-ID=\"999\",NAME=\"Nur VP9\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.4D401F,mp4a.40.2\",RESOLUTION=1280x720,AUDIO=\"234\"\n\
            https://manifest.googlevideo.com/v/itag/136?a=1&b=2\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2,CODECS=\"vp09.00.31.08,mp4a.40.2\",RESOLUTION=1280x720,AUDIO=\"999\"\n\
            https://manifest.googlevideo.com/v/itag/247\n\
            #EXT-X-I-FRAME-STREAM-INF:URI=\"https://x/iframe\"\n";
        let out = browser_master(m).unwrap();
        assert!(out.starts_with("#EXTM3U"));
        assert!(out.contains("itag/136?a=1&b=2"));
        assert!(!out.contains("itag/247") && !out.contains("iframe") && !out.contains("999"));
        assert!(out.contains("GROUP-ID=\"234\""));
        assert!(!out.contains("GROUP-ID=\"233\""), "ungenutzte Gruppe raus");
        // danach über Sinas Proxy: alle Adressen zeigen auf /api/hls, die Tonspur bleibt erhalten
        let base = url::Url::parse("https://manifest.googlevideo.com/api/manifest/hls_variant/x").unwrap();
        let rw = crate::proxy::rewrite_playlist(&out, &base, "");
        assert!(rw.contains("#EXT-X-MEDIA:URI=\"/api/hls?u=https%3A%2F%2Fmanifest.googlevideo.com%2Fa%2Fitag%2F234%2Fx"));
        assert!(rw.lines().filter(|l| !l.starts_with('#')).all(|l| l.starts_with("/api/hls?u=")));
        assert!(rw.contains("NAME=\"Deutsch\""));
    }

    #[test]
    fn ohne_h264_kein_master() {
        assert!(browser_master("#EXTM3U\n#EXT-X-STREAM-INF:CODECS=\"vp09\"\nhttps://x\n").is_none());
    }

    #[test]
    fn bot_sperre_erkannt() {
        let r = json!({"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you’re not a bot"}});
        assert!(matches!(playability_error(&r), Some(YtError::Bot)));
        let de = json!({"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Melde dich an, um zu bestätigen, dass du kein Bot bist"}});
        assert!(matches!(playability_error(&de), Some(YtError::Bot)));
        let age = json!({"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Dieses Video ist möglicherweise für einige Nutzer ungeeignet."}});
        assert!(matches!(playability_error(&age), Some(YtError::Unplayable(_))));
        assert!(playability_error(&json!({"playabilityStatus":{"status":"OK"}})).is_none());
    }
}
