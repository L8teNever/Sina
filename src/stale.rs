//! Letzter guter Stand von Seiten, die ausfallen können (Kinogo): dauerhaft in `/data/stale/<bereich>/`.
//! Ist die Quelle down, zeigt Sina diesen Stand weiter an (mit Hinweis), statt gar nichts.

use std::{env, fs, path::PathBuf};

use serde_json::{json, Value};

/// So viele Einträge pro Bereich, danach fliegen die ältesten raus
const MAX_FILES: usize = 600;

/// Datenordner (`DATA_DIR`, sonst /data)
pub fn data_dir() -> PathBuf {
    PathBuf::from(env::var("DATA_DIR").unwrap_or_else(|_| "/data".into()))
}

fn dir_in(base: &std::path::Path, area: &str) -> PathBuf {
    base.join("stale").join(area)
}

/// Dateiname aus dem Schlüssel (FNV-1a, damit beliebige Schlüssel wie Suchbegriffe gehen)
fn file_name(key: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}.json")
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Guten Stand merken (Fehler beim Schreiben sind egal: es ist nur ein Notnagel)
pub fn put(area: &str, key: &str, v: &Value) {
    put_in(&data_dir(), area, key, v)
}

pub fn put_in(base: &std::path::Path, area: &str, key: &str, v: &Value) {
    let d = dir_in(base, area);
    let body = json!({ "key": key, "at": now_secs(), "v": v }).to_string();
    if crate::profiles::write_atomic(&d.join(file_name(key)), &body).is_err() {
        return;
    }
    prune(&d);
}

/// Gemerkter Stand: (Zeitpunkt in Unix-Sekunden, Wert)
pub fn get(area: &str, key: &str) -> Option<(u64, Value)> {
    get_in(&data_dir(), area, key)
}

pub fn get_in(base: &std::path::Path, area: &str, key: &str) -> Option<(u64, Value)> {
    let t = fs::read_to_string(dir_in(base, area).join(file_name(key))).ok()?;
    let v: Value = serde_json::from_str(&t).ok()?;
    if v["key"].as_str() != Some(key) {
        return None; // Hash-Kollision
    }
    Some((v["at"].as_u64().unwrap_or(0), v["v"].clone()))
}

fn prune(d: &PathBuf) {
    let Ok(rd) = fs::read_dir(d) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= MAX_FILES {
        return;
    }
    files.sort();
    for (_, p) in files.iter().take(files.len() - MAX_FILES + 50) {
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merken_und_lesen() {
        let d = std::env::temp_dir().join(format!("sina-stale-{}", std::process::id()));
        put_in(&d, "kino", "kino:list::1", &json!({"cards": [1, 2]}));
        let (at, v) = get_in(&d, "kino", "kino:list::1").unwrap();
        assert!(at > 0);
        assert_eq!(v["cards"][1], 2);
        assert!(get_in(&d, "kino", "anderer").is_none());
        let _ = fs::remove_dir_all(d);
    }
}
