// Nach Stream-Tube-Desktop (MIT, (c) Avaneesh Inamdar), angepasst für Sina.
//! Kleine Helfer zum Durchsuchen der Innertube-Antworten (YouTubes internes JSON).

use serde_json::Value;

/// Text aus {simpleText}, {runs:[{text}]}, {content} oder einem einfachen String.
pub fn text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        return runs.iter().filter_map(|r| r.get("text").and_then(Value::as_str)).collect();
    }
    if let Some(s) = v.get("content").and_then(Value::as_str) {
        return s.to_string();
    }
    String::new()
}

pub fn opt_text(v: Option<&Value>) -> Option<String> {
    v.map(text).filter(|s| !s.is_empty())
}

pub fn s(v: &Value, ptr: &str) -> Option<String> {
    v.pointer(ptr).and_then(Value::as_str).map(str::to_string)
}

/// Tiefensuche nach dem ersten Wert unter `key`.
pub fn find<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).or_else(|| m.values().find_map(|c| find(c, key))),
        Value::Array(a) => a.iter().find_map(|c| find(c, key)),
        _ => None,
    }
}

pub fn find_all<'a>(v: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(m) => {
            for (k, c) in m {
                if k == key {
                    out.push(c);
                } else {
                    find_all(c, key, out);
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|c| find_all(c, key, out)),
        _ => {}
    }
}

/// Renderer, die nur Werbung enthalten: der ganze Teilbaum wird übersprungen.
pub const AD_RENDERERS: &[&str] = &[
    "adSlotRenderer",
    "inFeedAdLayoutRenderer",
    "adSlotAndLayoutMetadata",
    "promotedVideoRenderer",
    "compactPromotedVideoRenderer",
    "promotedSparklesWebRenderer",
    "promotedSparklesTextSearchRenderer",
    "searchPyvRenderer",
    "bannerPromoRenderer",
    "statementBannerRenderer",
    "brandVideoShelfRenderer",
    "brandVideoSingletonRenderer",
    "videoMastheadAdV3Renderer",
    "mastheadAdV4Renderer",
    "primetimePromoRenderer",
    "adBreakServiceRenderer",
    "displayAdRenderer",
    "actionCompanionAdRenderer",
    "feedAdMetadataViewModel",
];

const AD_MARKERS: &[&str] = &["adSlotLoggingData", "adLayoutLoggingData", "adClientParams", "adVideoId", "promotedVideoRenderer"];

/// Ist das Werbung? (Werbe-Feld oder „Anzeige“-Abzeichen)
pub fn is_ad(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.iter().any(|(k, c)| {
            AD_MARKERS.contains(&k.as_str())
                || AD_RENDERERS.contains(&k.as_str())
                || ((k == "style" || k == "badgeStyle") && matches!(c.as_str(), Some("BADGE_STYLE_TYPE_AD" | "BADGE_STYLE_TYPE_AD_INFO")))
                || (k == "iconType" && c.as_str() == Some("AD_BADGE"))
                || is_ad(c)
        }),
        Value::Array(a) => a.iter().any(is_ad),
        _ => false,
    }
}

/// Passendes Vorschaubild aus {thumbnails:[…]} oder {sources:[…]}: groß genug für eine Karte, nicht größer.
pub fn best_thumb(v: &Value) -> Option<String> {
    let arr = v.get("thumbnails").or_else(|| v.get("sources")).and_then(Value::as_array)?;
    let w = |t: &&Value| t.get("width").and_then(Value::as_u64).unwrap_or(0);
    let h = |t: &&Value| t.get("height").and_then(Value::as_u64).unwrap_or(0);
    let best = arr
        .iter()
        .filter(|t| w(t) >= 600 || h(t) >= 700)
        .min_by_key(|t| w(t) * h(t).max(1))
        .or_else(|| arr.iter().max_by_key(w))?;
    best.get("url").and_then(Value::as_str).map(fix_url).map(|u| limit_avatar(&u))
}

pub fn small_thumb(v: &Value) -> Option<String> {
    let arr = v.get("thumbnails").or_else(|| v.get("sources")).and_then(Value::as_array)?;
    arr.last().and_then(|t| t.get("url")).and_then(Value::as_str).map(fix_url).map(|u| limit_avatar(&u))
}

/// Kanalbilder kommen in 900×900, gebraucht werden höchstens 240 px.
pub fn limit_avatar(u: &str) -> String {
    if !(u.contains("yt3.ggpht.com") || u.contains("yt3.googleusercontent.com")) {
        return u.to_string();
    }
    if let Some(i) = u.rfind("=s") {
        let rest = &u[i + 2..];
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 && rest[..digits].parse::<u32>().map(|n| n > 240).unwrap_or(false) {
            return format!("{}=s240{}", &u[..i], &rest[digits..]);
        }
    }
    u.to_string()
}

pub fn fix_url(u: &str) -> String {
    match u.strip_prefix("//") {
        Some(r) => format!("https://{r}"),
        None => u.to_string(),
    }
}

/// "1:02:03" → 3723
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for part in s.split(':') {
        total = total * 60 + part.trim().parse::<u64>().ok()?;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn texte_und_dauer() {
        assert_eq!(text(&json!({"runs":[{"text":"a"},{"text":"b"}]})), "ab");
        assert_eq!(text(&json!({"simpleText":"x"})), "x");
        assert_eq!(parse_duration("1:02:03"), Some(3723));
        assert_eq!(parse_duration("LIVE"), None);
        assert_eq!(limit_avatar("https://yt3.ggpht.com/abc=s900-c-k"), "https://yt3.ggpht.com/abc=s240-c-k");
        assert!(is_ad(&json!({"a":{"adSlotLoggingData":{}}})));
    }
}
