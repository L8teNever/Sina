//! Der echte Chromium (läuft im selben Container, sichtbar über die Browser-Seite) wird per CDP
//! ferngesteuert. Er löst Schutzseiten (DDoS-Guard) und lädt Hoster-Seiten wie ein normaler Besucher.
//! Muss eine Schutzseite von Hand gelöst werden, bleibt der Tab offen und du siehst ihn auf der Browser-Seite.

use std::{env, sync::Mutex, time::Duration};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    net::TcpStream,
    sync::Semaphore,
    time::{sleep, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
pub enum BrowserError {
    /// Browser nicht erreichbar.
    Unavailable(String),
    /// Schutzseite, die du im Browser selbst lösen musst.
    NeedsHuman(String),
    /// Sonstiger Fehler (Timeout, kaputte Antwort).
    Failed(String),
}

impl BrowserError {
    pub fn message(&self) -> &str {
        match self {
            BrowserError::Unavailable(m) | BrowserError::NeedsHuman(m) | BrowserError::Failed(m) => m,
        }
    }
}

pub struct Media {
    pub url: String,
    pub m3u8: Option<String>,
    pub mp4: Option<String>,
}

pub struct Loaded {
    pub url: String,
    pub title: String,
    pub html: String,
}

struct Tab {
    id: String,
    ws: Ws,
    n: u64,
}

pub struct Browser {
    base: String,
    http: reqwest::Client,
    sem: Semaphore,
    kept: Mutex<Vec<String>>,
}

fn unavailable(e: impl std::fmt::Display) -> BrowserError {
    BrowserError::Unavailable(format!("Browser nicht erreichbar: {e}"))
}

fn failed(e: impl std::fmt::Display) -> BrowserError {
    BrowserError::Failed(format!("Browser-Steuerung: {e}"))
}

const PROBE: &str = "JSON.stringify({u:location.href,t:document.title,s:document.readyState,h:document.readyState==='complete'&&document.documentElement?document.documentElement.outerHTML:''})";

fn is_challenge(title: &str) -> bool {
    let t = title.to_lowercase();
    t.contains("ddos-guard") || t.contains("just a moment") || t.contains("checking your browser") || t.contains("attention required")
}

impl Browser {
    pub fn from_env() -> Browser {
        let base = env::var("BROWSER_CDP").unwrap_or_else(|_| "http://127.0.0.1:9222".into());
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("HTTP-Client");
        Browser {
            base: base.trim().trim_end_matches('/').to_string(),
            http,
            sem: Semaphore::new(3),
            kept: Mutex::new(Vec::new()),
        }
    }

    pub async fn alive(&self) -> bool {
        match self.http.get(format!("{}/json/version", self.base)).send().await {
            Ok(r) => r.status().is_success(),
            Err(_) => false,
        }
    }

    async fn open(&self, url: &str) -> Result<Tab, BrowserError> {
        let target: Value = self
            .http
            .put(format!("{}/json/new?{}", self.base, urlencoding::encode(url)))
            .send()
            .await
            .map_err(unavailable)?
            .json()
            .await
            .map_err(unavailable)?;
        let Some(id) = target["id"].as_str().map(str::to_string) else {
            return Err(BrowserError::Unavailable("Browser hat keinen Tab geöffnet".into()));
        };
        let ws_base = self.base.replacen("http://", "ws://", 1);
        let (ws, _) = connect_async(format!("{ws_base}/devtools/page/{id}"))
            .await
            .map_err(unavailable)?;
        Ok(Tab { id, ws, n: 0 })
    }

    async fn close_id(&self, id: &str) {
        let _ = self.http.get(format!("{}/json/close/{}", self.base, id)).send().await;
    }

    /// Tab schließen. Wartet er auf einen Menschen, bleibt er offen (maximal 3 Stück).
    async fn finish(&self, tab: Tab, keep: bool) {
        let id = tab.id.clone();
        drop(tab);
        let mut to_close: Vec<String> = Vec::new();
        if keep {
            let mut k = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            k.push(id);
            while k.len() > 3 {
                to_close.push(k.remove(0));
            }
        } else {
            to_close.push(id);
            let mut k = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            to_close.append(&mut k);
        }
        for id in to_close {
            self.close_id(&id).await;
        }
    }

    /// Lädt `url` im Browser, bis `accept` die fertig geladene Seite annimmt.
    pub async fn load_html<F: Fn(&Loaded) -> bool>(
        &self,
        url: &str,
        accept: F,
        wait: Duration,
    ) -> Result<Loaded, BrowserError> {
        let _permit = self.sem.acquire().await.map_err(failed)?;
        let mut tab = self.open(url).await?;
        let res = poll_html(&mut tab, &accept, wait).await;
        let keep = matches!(res, Err(BrowserError::NeedsHuman(_)));
        self.finish(tab, keep).await;
        res
    }

    /// Öffnet eine Player-Seite und sucht, bis sie einen Stream (.m3u8/.mp4) lädt (Video-Quelle oder Netzwerk-Anfragen).
    pub async fn find_media(&self, url: &str, wait: Duration) -> Result<Media, BrowserError> {
        const EXPR: &str = "JSON.stringify((()=>{const v=document.querySelector('video');if(v){try{v.muted=true;v.play&&v.play().catch(()=>{});}catch(e){}}const rs=performance.getEntriesByType('resource').map(e=>e.name).filter(n=>/\\.(m3u8|mp4)(\\?|$)/i.test(n));return {u:location.href,t:document.title,s:(v&&(v.currentSrc||v.src))||'',r:rs};})())";
        let _permit = self.sem.acquire().await.map_err(failed)?;
        let mut tab = self.open(url).await?;
        let deadline = Instant::now() + wait;
        let mut result: Result<Media, BrowserError> =
            Err(BrowserError::Failed("Die Player-Seite hat keinen Stream geladen.".into()));
        while Instant::now() < deadline {
            if let Ok(v) = tab.eval(EXPR, false).await {
                if let Ok(p) = serde_json::from_str::<Value>(v.as_str().unwrap_or("")) {
                    let mut urls: Vec<String> = p["r"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                    if let Some(s) = p["s"].as_str().filter(|s| s.starts_with("http")) {
                        urls.insert(0, s.to_string());
                    }
                    let m3u8 = urls.iter().find(|u| u.contains(".m3u8")).cloned();
                    let mp4 = urls.iter().find(|u| u.contains(".mp4")).cloned();
                    if m3u8.is_some() || mp4.is_some() {
                        result = Ok(Media { url: p["u"].as_str().unwrap_or(url).to_string(), m3u8, mp4 });
                        break;
                    }
                    if is_challenge(p["t"].as_str().unwrap_or("")) {
                        result = Err(BrowserError::NeedsHuman(
                            "Die Seite zeigt eine Schutzprüfung. Öffne die Browser-Seite und löse sie dort.".into(),
                        ));
                    }
                }
            }
            sleep(Duration::from_millis(700)).await;
        }
        let keep = matches!(result, Err(BrowserError::NeedsHuman(_)));
        self.finish(tab, keep).await;
        result
    }

    /// Lädt `url`, wartet bis die Seite fertig ist und führt dann `expr` darin aus (darf ein Promise sein).
    pub async fn eval_after_load(&self, url: &str, expr: &str, wait: Duration) -> Result<Value, BrowserError> {
        let _permit = self.sem.acquire().await.map_err(failed)?;
        let mut tab = self.open(url).await?;
        let res = async {
            poll_html(&mut tab, &|_: &Loaded| true, wait).await?;
            tab.eval(expr, true).await
        }
        .await;
        let keep = matches!(res, Err(BrowserError::NeedsHuman(_)));
        self.finish(tab, keep).await;
        res
    }
}

/// Stand der AniWorld-Vorbereitung (Cloudflare-Prüfung vor dem Video), aus der Seite gelesen.
const GATE_PROBE: &str = "JSON.stringify((()=>{const m=document.getElementById('playerPrepareModal');const t=document.querySelector('#player-prepare-turnstile [name=\"cf-turnstile-response\"]');const aw=document.querySelector('#player-prepare-altcha altcha-widget');const ai=document.querySelector('#player-prepare-altcha [name=\"altcha\"]');return {s:document.readyState,t:document.title,modal:!!(m&&m.classList.contains('show')),tok:t?t.value:'',altcha:!!aw,alt:ai?ai.value:''};})())";

impl Browser {
    /// AniWorld: Folgenseite öffnen, den Hoster wählen und warten, bis der Player auf die Hoster-Seite wechselt.
    /// Die Cloudflare-Prüfung („Video wird vorbereitet“) löst Sina NICHT selbst: Ist sie gelöst (von Cloudflare
    /// automatisch oder von dir im Container-Browser), schickt Sina nur noch das Formular ab („Weiter“).
    /// Liefert die Adresse der Hoster-Seite (z. B. VOE), die im Player-Rahmen geladen wurde.
    pub async fn aniworld_gate(&self, page_url: &str, link_id: &str, wait: Duration) -> Result<String, BrowserError> {
        // immer nur eine Prüfung gleichzeitig: eine neue löst die alte ab (sonst blockieren verwaiste Tabs bis zu 10 Minuten)
        let gen = GATE_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let _permit = self.sem.acquire().await.map_err(failed)?;
        let mut tab = self.open(page_url).await?;
        let res = gate_run(self, &mut tab, page_url, link_id, wait, gen).await;
        self.finish(tab, false).await;
        res
    }
}

static GATE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn gate_run(b: &Browser, tab: &mut Tab, page_url: &str, link_id: &str, wait: Duration, gen: u64) -> Result<String, BrowserError> {
    let _ = tab.call("Page.bringToFront", json!({})).await;
    let origin = url::Url::parse(page_url).map(|u| u.origin().ascii_serialization()).unwrap_or_default();
    let deadline = Instant::now() + wait;
    // Seite fertig laden (ein neuer Tab ist erst kurz „about:blank“, das zählt nicht)
    let ready = format!(
        "JSON.stringify({{ok:location.href.startsWith({o})&&document.readyState==='complete'&&!!document.querySelector('.hb-host-item'),t:document.title}})",
        o = serde_json::to_string(&origin).unwrap_or_else(|_| "\"\"".into())
    );
    let load_until = Instant::now() + Duration::from_secs(45);
    let mut challenge = false;
    loop {
        if let Ok(v) = tab.eval(&ready, false).await {
            if let Ok(p) = serde_json::from_str::<Value>(v.as_str().unwrap_or("")) {
                if p["ok"].as_bool() == Some(true) {
                    break;
                }
                challenge = is_challenge(p["t"].as_str().unwrap_or(""));
            }
        }
        if Instant::now() > load_until {
            return Err(if challenge {
                BrowserError::NeedsHuman("AniWorld zeigt eine Schutzseite. Öffne den Browser und löse sie dort.".into())
            } else {
                BrowserError::Failed("Die AniWorld-Folgenseite hat nicht (richtig) geladen.".into())
            });
        }
        sleep(Duration::from_millis(400)).await;
    }
    // gewünschten Hoster wählen (wie ein Klick in der Hoster-Liste)
    let id_js = serde_json::to_string(link_id).unwrap_or_else(|_| "\"\"".into());
    let pick = format!("(()=>{{const b=document.querySelector('.hb-host-item[data-link-id=\"'+{id_js}+'\"]');if(!b)return false;b.click();return true;}})()");
    if tab.eval(&pick, false).await.ok().and_then(|v| v.as_bool()) != Some(true) {
        return Err(BrowserError::Failed("Diesen Hoster gibt es auf der Folgenseite nicht mehr. Folge neu öffnen.".into()));
    }
    sleep(Duration::from_millis(1500)).await;
    let mut submitted_tok = String::new();
    while Instant::now() < deadline {
        if GATE_GEN.load(std::sync::atomic::Ordering::SeqCst) != gen {
            return Err(BrowserError::Failed("Eine andere Folge oder ein anderer Hoster wurde gestartet.".into()));
        }
        // Ist der Player-Rahmen schon beim Hoster?
        if let Ok(ft) = tab.call("Page.getFrameTree", json!({})).await {
            if let Some(kids) = ft["result"]["frameTree"]["childFrames"].as_array() {
                // nur der Player-Rahmen (name="player-iframe"), keine Werbung oder Cloudflare-Rahmen
                for k in kids {
                    let u = k["frame"]["url"].as_str().unwrap_or("");
                    if k["frame"]["name"].as_str() == Some("player-iframe") && u.starts_with("http") && !u.starts_with(&origin) {
                        return Ok(u.to_string());
                    }
                }
            }
        }
        // Fremde Rahmen laufen in eigenen Prozessen: dann stehen sie als „iframe“-Ziel in der Liste
        if let Ok(r) = b.http.get(format!("{}/json/list", b.base)).send().await {
            if let Ok(list) = r.json::<Value>().await {
                for t in list.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                    let u = t["url"].as_str().unwrap_or("");
                    if t["type"].as_str() == Some("iframe")
                        && t["parentId"].as_str() == Some(tab.id.as_str())
                        && u.starts_with("http")
                        && !u.starts_with(&origin)
                        && !u.contains("cloudflare.com")
                        && looks_like_embed(u)
                    {
                        return Ok(u.to_string());
                    }
                }
            }
        }
        if let Ok(v) = tab.eval(GATE_PROBE, false).await {
            if let Ok(p) = serde_json::from_str::<Value>(v.as_str().unwrap_or("")) {
                let tok = p["tok"].as_str().unwrap_or("");
                let altcha_ok = !p["altcha"].as_bool().unwrap_or(false) || !p["alt"].as_str().unwrap_or("").is_empty();
                // Prüfung gelöst: Formular abschicken (einmal je Lösung), wie „Weiter“
                if p["modal"].as_bool() == Some(true) && !tok.is_empty() && altcha_ok && tok != submitted_tok {
                    submitted_tok = tok.to_string();
                    let _ = tab
                        .eval("(()=>{const f=document.getElementById('player-prepare-form');if(f){f.requestSubmit?f.requestSubmit():f.submit();}return 1})()", false)
                        .await;
                }
            }
        }
        sleep(Duration::from_millis(700)).await;
    }
    Err(BrowserError::NeedsHuman(
        "AniWorld wollte eine Prüfung, die nicht gelöst wurde. Öffne den Browser, löse sie und tippe dort auf „Weiter“.".into(),
    ))
}

/// Hoster-Player-Adressen sehen so aus: …/e/abc, …/embed-abc.html, …/v/abc (keine Werbe-Rahmen).
fn looks_like_embed(u: &str) -> bool {
    let path = url::Url::parse(u).map(|x| x.path().to_lowercase()).unwrap_or_default();
    path.starts_with("/e/") || path.contains("/embed") || path.starts_with("/v/") || path.starts_with("/d/")
}

impl Tab {
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, BrowserError> {
        self.n += 1;
        let id = self.n;
        self.ws
            .send(Message::text(json!({"id": id, "method": method, "params": params}).to_string()))
            .await
            .map_err(failed)?;
        loop {
            let Some(m) = self.ws.next().await else {
                return Err(BrowserError::Failed("Browser hat die Verbindung geschlossen".into()));
            };
            let m = m.map_err(failed)?;
            if let Message::Text(t) = m {
                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                    if v["id"].as_u64() == Some(id) {
                        return Ok(v);
                    }
                }
            }
        }
    }

    async fn eval(&mut self, expr: &str, await_promise: bool) -> Result<Value, BrowserError> {
        let r = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expr, "awaitPromise": await_promise, "returnByValue": true}),
            )
            .await?;
        if let Some(ex) = r["result"]["exceptionDetails"].as_object() {
            let text = ex
                .get("exception")
                .and_then(|e| e["description"].as_str())
                .or_else(|| ex.get("text").and_then(Value::as_str))
                .unwrap_or("Fehler im Browser");
            return Err(BrowserError::Failed(text.to_string()));
        }
        if let Some(e) = r["error"]["message"].as_str() {
            return Err(BrowserError::Failed(e.to_string()));
        }
        Ok(r["result"]["result"]["value"].clone())
    }
}

async fn poll_html<F: Fn(&Loaded) -> bool>(tab: &mut Tab, accept: &F, wait: Duration) -> Result<Loaded, BrowserError> {
    let deadline = Instant::now() + wait;
    let mut challenge = false;
    loop {
        // Während einer Weiterleitung schlägt Runtime.evaluate kurz fehl: dann einfach nochmal.
        if let Ok(v) = tab.eval(PROBE, false).await {
            if let Ok(p) = serde_json::from_str::<Value>(v.as_str().unwrap_or("")) {
                let loaded = Loaded {
                    url: p["u"].as_str().unwrap_or("").to_string(),
                    title: p["t"].as_str().unwrap_or("").to_string(),
                    html: p["h"].as_str().unwrap_or("").to_string(),
                };
                challenge = is_challenge(&loaded.title);
                if p["s"].as_str() == Some("complete") && !challenge && loaded.url.starts_with("http") && accept(&loaded) {
                    return Ok(loaded);
                }
            }
        }
        if Instant::now() > deadline {
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }
    if challenge {
        Err(BrowserError::NeedsHuman(
            "Die Seite zeigt eine Schutzprüfung. Öffne die Browser-Seite und löse sie dort, dann nochmal versuchen.".into(),
        ))
    } else {
        Err(BrowserError::Failed("Die Seite wurde im Browser nicht rechtzeitig (oder nicht richtig) geladen.".into()))
    }
}
