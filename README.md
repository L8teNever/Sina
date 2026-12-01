# Sina

AniWorld im Look der NINA-Erweiterung: suchen, Serien und Folgen ansehen, anklicken und streamen, mit
demselben Android-16-Player (Material 3). Alles läuft in **einem Docker-Container** (Rust). Darin steckt ein
echter Chromium, den du über eine zweite Seite live sehen und bedienen kannst.

## Die zwei Seiten

| Seite | Port | Was |
|---|---|---|
| **Sina** | `8080` | Start, Alle Animes (A–Z, Genres, Filter), Beliebt, Kalender, Suche mit Vorschlägen, Serienseite, Folgenseite mit Player |
| **Browser** | `8081` | Der Chromium im Container (noVNC). Hier löst du Schutzprüfungen und siehst, was der Server tut |

Der Knopf „Browser“ in den Sina-Einstellungen führt auf die zweite Seite. Steht sie hinter einer anderen Adresse
(z. B. Cloudflare-Tunnel), setze `VIEW_URL`.

> **Wichtig:** Die Browser-Seite gibt volle Kontrolle über den Browser. Nur hinter Login (Cloudflare Access)
> freigeben und/oder `VIEW_PASSWORD` setzen.

## Profile

Beim Öffnen fragt Sina wie bei Netflix „Wer schaut?“: **Simon, Melanie, Eltern, Martin** und **Gast**. Jedes Profil hat
seinen eigenen Stand: Weiter schauen, Fortschritt, „gesehen“, Sprache und die Position in jeder Folge. Die Profile
sind voneinander getrennt. Der Stand liegt auf dem Server (`/data/profiles/<name>.json`), ist also auf Handy, PC und
Fernseher gleich. **Gast** speichert nichts und fängt jedes Mal leer an. Oben rechts wechselst du das Profil. Jedes
Profil hat seine eigene Farbe. Die Namen stehen in `src/profiles.rs`.

Die Profile haben keine PIN. Sie trennen nur den Stand und schützen nichts.
Unter „Wer schaut?“ → „Profilbilder ändern“ wählt jedes Profil ein **eigenes Bild** (wird quadratisch zugeschnitten und
verkleinert), einen von 6 Anime-Köpfen (Sonne, Nacht, Kirsche, Schnee, Herbst, Meer), eins von 10 Symbolen (Katze, Fuchs,
Panda, Pinguin, Eule, Roboter, Astronaut, Geist, Alien, Frosch) oder den Anfangsbuchstaben. Das Bild gilt auf allen Geräten.

- **Farbe pro Profil:** Im selben Fenster lässt sich der **Farbton** des Profils (0–359°, Vorschläge oder Regler) ändern. Er färbt die gesamte Oberfläche samt Player und wird auf dem Server in `/data/profiles/settings.json` gespeichert (beim Gast nur für die laufende Sitzung).
- **Profil auf dem Gerät & in neuen Tabs:** Das gewählte Profil merkt sich der Browser auch für neue Tabs (`localStorage`). Mit `?profil=<id>` (z. B. `?profil=simon` aus dem cloudy-Menü) startet Sina direkt in diesem Profil.

## Kino (Kinogo)

- Die Startseite fragt, was du schauen willst: **Anime** (AniWorld, `#/anime`), **Kino** (Kinogo, `#/kinogo`),
  **YouTube** (`#/youtube`) oder **Filme** (`#/filme`). Darunter steht „Weiter schauen“ aus allen Bereichen.
- Kino zeigt Filmlisten von kinogo.ec (Startseite, Neu, Filme, Top, Genres), eine Suche (russische Titel) und Filmseiten.
- Die Suche oben im Kopf sucht immer im aktuellen Bereich: Anime (mit Vorschlägen), Kino (mit Vorschlägen), YouTube und Filme (mit Enter).
- **Als App (PWA):** Über https (z. B. https://sina.l8tenever.com) lässt sich Sina installieren: Einstellungen → „Sina als App“
  oder im Browser-Menü „App installieren“, auf dem iPhone Teilen → „Zum Home-Bildschirm“. Der Service Worker (`static/sw.js`)
  speichert nur eine Hinweisseite für „Server nicht erreichbar“, Seiten, API und Videos laufen immer direkt über den Server.
- kinogo.ec liegt hinter Cloudflare: Sina unterscheidet eine Cloudflare-Prüfung (403/503 mit `cf-mitigated` / Challenge → Browser-Fallback) von einem echten Ausfall (502/503/504/520–526 ohne Prüfung oder Verbindungsfehler). Ist Kinogo ausgefallen, wartet Sina nicht 25 s auf den Browser, sondern liefert sofort den zuletzt geladenen Stand aus `/data/kino-stale/` mit einem Hinweisbalken (oder meldet nach ~3 s klar, dass Kinogo gerade nicht erreichbar ist).
- Abgespielt wird über den Player „nextembed“ (HLS mit mehreren Tonspuren). Sina wählt Englisch, wenn es das gibt,
  die Tonspur lässt sich unter dem Player wechseln. Serien von Kinogo werden noch nicht unterstützt.

## YouTube

- `#/youtube`: Startseite mit den Themenkanälen von YouTube (Musik, Nachrichten, Sport, Lernen), Suche mit
  Vorschlägen und „Mehr laden“, Kanalseiten (`#/youtube/kanal/<UC…>`, Reiter „Videos“) und Videoseiten
  (`#/youtube/video/<id>`) mit Kapiteln und ähnlichen Videos. Ohne Konto, ohne Shorts, ohne Kommentare, ohne Werbung.
- **Abos pro Profil** (ohne YouTube-Konto): „Abonnieren“ auf Kanal- und Videoseite. Die Liste liegt auf dem Server
  (`/data/profiles/yt-abos-<profil>.json`, `GET/POST /api/yt/abos?p=`) und wird pro Eintrag geändert, damit ein Gerät mit
  altem Stand keine Abos überschreibt. Gast hat keine Abos. `#/youtube/abos` zeigt die neuesten Videos aller Abos
  (`/api/yt/feed?p=`: höchstens 60 Kanäle, 4 Anfragen gleichzeitig, nach „kein Bot“ keine weiteren; sortiert nach
  „vor 3 Stunden“ usw.). Auf der YouTube-Startseite stehen „Neu aus deinen Abos“ und „Für dich“ (Vorschläge von YouTube
  zu den letzten drei geschauten Videos, Abo-Kanäle zuerst, Gesehenes fliegt raus).
- **Warteschlange:** Der Knopf oben links auf jeder Video-Karte reiht das Video ein (im Profil-Stand, max. 50). Die
  Videoseite zeigt sie rechts über den Vorschlägen (nach vorne, entfernen, leeren); am Ende läuft automatisch das
  erste Video der Warteschlange, sonst der erste Vorschlag. Ein Video verlässt die Warteschlange, sobald es abspielt.
- **Seitenleiste „Als Nächstes“:** Filter „Alle“ (Vorschläge von YouTube) oder „Von ‹Kanal›“, jeweils mit „Mehr laden“
  (`/api/yt/related?id=&cont=` über die `next`-Fortsetzung). Ohne Konto schlägt YouTube eher allgemein Beliebtes vor.
- Abgespielt wird über **HLS**: Die Apple-Clients von YouTube (visionOS, sonst iOS) bekommen ein fertiges Manifest,
  ohne PO-Token und ohne JavaScript-Prüfung. Sina kürzt die Master-Playlist auf H.264 (die Segmente sind MPEG-TS,
  VP9 darin spielt kein Browser) und schickt Manifest und Segmente durch `/api/hls`, weil die Adressen nur für die
  IP gelten, die sie geholt hat. Das Qualitätsmenü im Player zeigt nur die wirklich im Stream vorhandenen Stufen (bis 1080p; warum 4K über diesen HLS-Weg nicht geht, steht unter „Grenzen“).
- **Tonspur (Original statt KI-Synchronisation):** YouTube setzt im HLS-Manifest alle Tonspuren auf `AUTOSELECT=YES` ohne `DEFAULT=YES`; Browser auf Deutsch wählen dann oft die automatische KI-Synchronisation. Sina erkennt die Originalspur (`acont=original` / Name `… - original`), setzt sie im Master als einzige auf `DEFAULT=YES` und zeigt unter dem Video Chips zum Umschalten (z. B. „Englisch (Original)“ / „Deutsch (KI)“). Die Wahl („immer Original“ oder „Deutsch, wenn vorhanden“) wird pro Profil gemerkt.
- **SponsorBlock:** Werbung, Eigenwerbung, Abo-Aufrufe, Intro, Abspann und Vorschauen zeigt der Player als
  „… überspringen“, die Abschnitte stehen auch unter dem Video.
- „Weiter schauen“, Fortschritt pro Profil, Fernseher-Modus und „Auf anderem Gerät weiter schauen“ gehen wie bei Kino.
- Die YouTube-Logik folgt [Stream-Tube-Desktop](https://github.com/Avaneesh-Inamdar/Stream-Tube-Desktop)
  (MIT, © Avaneesh Inamdar), siehe `THIRD_PARTY_LICENSES.md`. Dessen JS-Engine (rquickjs) braucht Sina nicht, weil
  der HLS-Weg ohne Signatur-Prüfung auskommt.

## Filme – Wo läuft was (`#/filme`)

- Suche nach Filmen und Serien mit Poster, Jahr, Bewertung, Beschreibung und **allen Streamingdiensten in Deutschland** (Im Abo/Flatrate, Kostenlos/Mediathek, Leihen, Kaufen) samt Logo und Link.
- **Merkliste und „gesehen“ pro Profil** (`#/filme/merkliste`, Filter: Merkliste / Gesehen / Alle), gespeichert auf dem Server unter `/data/profiles/filme-<profil>.json` (Gast speichert nichts). Das cloudy-Menü (`/menu/filme/`) greift auf dieselbe Liste zu.
- **Datenquelle:** [TMDB](https://www.themoviedb.org/) (`search/multi`, Details und `watch/providers` für `DE` mit Daten von [JustWatch](https://www.justwatch.com/de)). Den TMDB-Schlüssel (v3-API-Key oder v4-Read-Token) trägt der Admin unter **⚙ Einstellungen → Filme** ein; er wird vor dem Speichern gegen TMDB geprüft und liegt nur in `/data/filme.json` (nie im Repo). Die Anbieter-Angaben werden 12 Stunden zwischengespeichert.
- **Angebote und direkte Links:** Sina fragt zuerst JustWatch selbst (inoffizielle GraphQL-Schnittstelle `apis.justwatch.com`, ohne Schlüssel). Das ist aktueller als TMDB (bei neuen Filmen fehlt dort oft das Abo, z. B. Netflix) und liefert Links direkt zum Film beim Anbieter, Preise und Qualität. Zugeordnet wird nur über Typ und TMDB-ID. Ist JustWatch nicht erreichbar, ändert die Schnittstelle sich oder gibt es keinen Treffer, gelten die TMDB-Angaben (dann führen die Links zur Übersicht bei TMDB). Angebote 6 Stunden zwischengespeichert.

## Geräte & Fernbedienung

- **Fernseher-Modus:** Auf Samsung (Tizen), LG (webOS), Sony, Fire TV, Android TV, Roku und ähnlichen Geräten schaltet
  Sina in den Fernseher-Modus: größere Oberfläche, deutlicher Fokusrahmen, Steuerung mit der Fernbedienung.
  Dort läuft Sina bewusst leicht: keine Weichzeichner, Schatten und Animationen, keine Vorschaubilder an der Zeitleiste,
  kleinerer Video-Puffer (60 s / 50 MB). Der Mauszeiger der Zeigefernbedienung verschwindet nach 3 s ohne Bewegung.
  Mit `?tv=1` an der Adresse oder unter ⚙ Einstellungen → „Dieses Gerät“ lässt sich der Modus erzwingen oder abschalten.
- **TV-Steuerkreuz:** Pfeiltasten bewegen den Fokus, OK öffnet, Zurück geht zurück. Im Player spulen links/rechts ±10 s,
  OK pausiert, die Medientasten (Play/Pause, Vor, Zurück) gehen auch.
- **Auf anderem Gerät weiter schauen:** Jedes offene Sina (Fernseher, Mac, PC, Tablet, Handy) meldet sich mit seinem
  gewählten Profil an. Oben, in der Player-Leiste und auf der Folgenseite gibt es immer den Knopf „Auf anderem Gerät weiter schauen“. Es werden nur Geräte
  mit **demselben Profil** gezeigt. Der Empfänger öffnet dieselbe Folge an derselben Stelle, der Sender pausiert.
- **Handy als Fernbedienung:** Nach dem Senden (oder über das Geräte-Symbol oben) öffnet sich auf dem Handy eine
  Fernbedienung für das andere Gerät: Play/Pause, Zeitleiste & ±10 s / ±30 s Vorspulen, Intro/Outro überspringen,
  Vorherige/Nächste Folge, Auto-Weiter ein/aus, Geschwindigkeit (0,5×–3×), Qualität (Auto/1080p/720p …), Lautstärke/Stumm,
  Sprachausgleich, Vollbild sowie „Auf diesem Gerät weiter schauen“ zum Zurückholen.
- Nach dem Senden spielt das Handy selbst nicht mehr: Der Player zeigt „Läuft auf …“ mit den Knöpfen „Fernbedienung“
  und „Hier abspielen“ (holt die Folge an der aktuellen Stelle zurück).
- **Hier weiter schauen (Übergabe):** Öffnet man Sina (oder kehrt in die App zurück), fragt es den Server, was mit
  demselben Profil zuletzt auf einem anderen Gerät lief (bis 12 h zurück, fast fertige Folgen zählen nicht). Unten erscheint
  „Weiter schauen vom Tablet …“ mit „Hier weiter“: Die Folge öffnet sich an der Stelle, läuft sie drüben noch, pausiert
  das andere Gerät. Der letzte Stand liegt nur im Arbeitsspeicher, nach einem Neustart von Sina ist er weg.
- Die Verbindung läuft über den Sina-Server (Long-Poll, nichts wird gespeichert). Beide Geräte müssen dieselbe
  Sina-Adresse öffnen.

## Start

```bash
docker compose up -d
```

Dann `http://localhost:8080` (Sina) und `http://localhost:8081` (Browser).

## Wie es funktioniert

1. **Suche, Serien, Folgen:** Der Server holt die AniWorld-Seiten per HTTP und liest sie aus. Zeigt AniWorld eine
   Schutzseite (DDoS-Guard), lädt der Chromium die Seite stattdessen. Kommt eine Prüfung, die nur ein Mensch lösen kann,
   bleibt der Tab offen. Du löst sie auf der Browser-Seite, danach klappt es wieder.
   Seit dem Umbau von AniWorld (Dezember 2026) heißen die Seiten `/anime/<serie>/staffel-N/episode-M` (Filme sind
   `staffel-0`), die Suche ist `/api/search/suggest` und der Kalender `/api/calendar` (JSON).
2. **Stream:** AniWorld zeigt vor jedem Video eine Cloudflare-Prüfung („Video wird vorbereitet“, über das VPN dazu ALTCHA).
   Sina öffnet die Folgenseite im Chromium, wählt den Hoster (zuerst VOE) und wartet bis zu 10 Minuten. Die Prüfung löst
   Sina **nicht** selbst: Besteht Cloudflare sie nicht von allein, zeigt der Player „Prüfung bei AniWorld“ mit „Browser öffnen“.
   Dort löst du sie im AniWorld-Tab, Sina tippt danach auf „Weiter“, liest die Hoster-Seite aus (`src/voe.rs`) und startet das Video.
3. **Abspielen:** HLS (hls.js) läuft über `/api/hls`. Der Hoster bindet die Stream-Adresse an die IP, die die Seite
   geholt hat. Deshalb muss auch das Video über den Server laufen. Der Proxy spricht nur öffentliche Adressen an.
4. **Player:** Der Android-16-Player aus der NINA-Erweiterung (`static/player.js`, `player.css`) läuft unverändert bis auf
   eine kleine Schnittstelle (`static/shim.js`). Er hat Gesten und Tasten, Geschwindigkeit, Qualität, Bild-in-Bild,
   Intro/Outro überspringen (AniSkip), Auto-Weiter und merkt sich die Position.
   Gedrückt halten auf dem Video (Finger oder Maus) spielt doppelt so schnell, bis man loslässt.
   Vollbild schaltet die ganze Seite in den Vollbildmodus (`html.sina-player-fs`), deshalb bleibt es beim Wechsel zur
   nächsten Folge an (außer am iPhone, dort nutzt Safari seinen eigenen Video-Vollbildmodus).
   Unter Einstellungen → Wiedergabe lässt sich pro Profil einschalten, dass Intros aus der Datenbank automatisch
   übersprungen werden und beim Outro (oder am Ende) ohne Countdown die nächste Folge startet.
5. **ani.pm:** Gibt es die Folge dort, erscheinen die Knöpfe „Eng-Dub“ und „Eng-Sub“. ani.pm blockt Server-Anfragen
   oft (Cloudflare), deshalb holt der Chromium im Container diese Daten.
6. **Fortschritt:** Position und „gesehen“ speichert der Player im Browser (localStorage).

## Umgebungsvariablen

| Variable | Standard | Bedeutung |
|---|---|---|
| `PORT` | `8080` | Port der Sina-Seite |
| `VIEW_PORT` | `8081` | Port der Browser-Seite |
| `VIEW_URL` | – | Adresse der Browser-Seite für den Zugriff über https (z. B. `https://sina-browser.l8tenever.com/` über den Tunnel, mit Cloudflare Access davor). Im Heimnetz (http) nimmt Sina weiter `<Host>:8081`. |
| `VIEW_PASSWORD` | – | Passwort für die Browser-Seite (noVNC fragt danach) |
| `ANIWORLD_URL` | `https://aniworld.to` | Adresse von AniWorld |
| `SCREEN_WIDTH` / `SCREEN_HEIGHT` | `1280` / `800` | Größe des Browser-Bildschirms |
| `START_BROWSER` | `1` | `0` = keinen eigenen Chromium starten |
| `BROWSER_CDP` | `http://127.0.0.1:9222` | Fernsteuer-Adresse des Chromium (bei externem Browser als IP, nicht Name) |
| `HTTPS_PROXY` | – | Ausgehender Proxy/VPN, falls Hoster die Server-IP sperren |
| `VPN_DIR` | `/vpn` | Ordner für die hochgeladene VPN-Datei (geteilt mit gluetun) |
| `REQUIRE_ACCESS` | `0` | `1` = Einstellungen nur mit Cloudflare-Access-Kopfzeile |

Das Browser-Profil (Cookies, gelöste Prüfungen) liegt im Volume `/data`.

## VPN (z. B. Proton)

Der Hoster bindet die Stream-Adresse an die IP, die die Hoster-Seite geholt hat. Server und Chromium müssen deshalb
**über denselben Ausgang** ins Netz. Eine VPN-Erweiterung im Chromium reicht nicht: sie schützt nur den Browser,
das Video lädt aber der Server.

1. `docker-compose.vpn.example.yml` als `docker-compose.yml` nutzen und starten. Es startet einen gluetun-Container
   und setzt `HTTPS_PROXY`. Der Chromium nutzt automatisch denselben Proxy (oder `BROWSER_PROXY`).
2. In Sina oben auf das Zahnrad klicken (`/#/settings`) und die **WireGuard-`.conf`** hochladen oder den Inhalt
   einfügen. Schlüssel, Adresse und Server liest Sina selbst aus der Datei. Danach verbindet gluetun neu.
3. Proton: account.proton.me → Downloads → WireGuard-Konfiguration → Plattform „GNU/Linux“ → Server wählen → Herunterladen.

**Mehrere VPN-Configs & automatischer Wechsel:** Du kannst beliebig viele `.conf`-Dateien hinzufügen (auch mehrere auf
einmal). Sina prüft alle 20 s, ob die aktive Verbindung ins Netz kommt. Nach 3 Fehlschlägen hintereinander (oder wenn sie
länger als 6 s braucht) wechselt Sina zur nächsten Config, bevorzugt zu der mit den wenigsten Problemen bisher. Nach
einem Wechsel wartet Sina 75 s, bis gluetun neu verbunden hat. Den Auto-Wechsel kannst du abschalten und jede Config auch
von Hand aktivieren.

**Alles übers VPN:** Mit gesetztem `HTTPS_PROXY` gehen Seiten, Hoster, Streams, Bilder (auch die von Kinogo) und die
Namensauflösung (DNS-over-HTTPS) durch den Proxy. Ist das VPN weg, schlagen die Anfragen fehl, statt ohne VPN rauszugehen.

Die Einstellungsseite zeigt die IP von Server und Browser und ob sie gleich sind.
Der Private Key wird nie wieder an den Browser zurückgegeben. Mit `REQUIRE_ACCESS=1` ist die Einstellungsseite nur
über Cloudflare Access erreichbar.

## Entwickeln

```bash
cargo test                          # Parser (auch YouTube), VOE-Entschlüsselung, Proxy-Schutz
START_BROWSER=0 cargo run           # ohne Chromium, reicht für Suche und Streams ohne Schutzseite
```

Das Image baut GitHub Actions bei jedem Push auf `main` nach `ghcr.io/l8tenever/sina:latest`.

## Grenzen

- Nur AniWorld (`/anime/stream/...`) und ani.pm, keine Downloads, keine Anbindung an „Meine Serien“ aus NINA.
  „Gesehen“ und Fortschritt speichert der Browser lokal.
- Der Teil für ani.pm (Session, Embed-Seite) läuft über den Chromium und ist nur mit echtem Browser prüfbar.
- **YouTube** sperrt Rechenzentrums- und VPN-Adressen schnell mit „Bestätige, dass du kein Bot bist“. Sina zeigt dann
  genau diese Meldung; Suche und Seiten gehen meist weiter, nur das Abspielen nicht. Hilft: anderes VPN wählen oder
  später nochmal. Ohne HLS-Manifest (Altersgrenze, manche Experimente von YouTube) spielt Sina das Video nicht ab;
  Livestreams gehen, solange YouTube HLS liefert.
- **Warum YouTube in V1 bis 1080p geht (kein 4K):** Der HLS-Master der Apple-Clients enthält 1440p und 4K zwar als VP9-Einträge, deren Segmente sind aber in MPEG-TS (`.ts`) verpackt – und kein Browser-Demuxer (weder hls.js noch natives Safari-HLS) spielt VP9 in MPEG-TS ab, deshalb filtert Sina auf H.264 (`avc1`, max. 1080p). Echte 4K-Streams in MP4/WebM (VP9/AV1) liefert YouTube als getrennte adaptive Bild- und Tonspuren; dafür bräuchte der Server entweder eigene `sabr`-/Signatur- und `n`-Entschlüsselung samt PO-Token (BotGuard im Browser) und einen MSE-/DASH-Demuxer für getrennte Spuren im Player oder `yt-dlp`. Beides ist für V1 bewusst weggelassen, das Qualitätsmenü zeigt ehrlich nur die echten vorhandenen Stufen.
- Hoster ändern ihre Seiten ab und zu. VOE und Hoster mit offener `.m3u8`/`.mp4` im Quelltext gehen.
  Geht ein Hoster nicht, probiert der Player die anderen automatisch, oder du wählst einen von Hand.
