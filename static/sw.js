// Sina als App (PWA). Der Service Worker macht Sina installierbar und zeigt eine Hinweisseite,
// wenn der Server nicht erreichbar ist. Er speichert bewusst nichts sonst: Seiten, API und Videos
// gehen immer direkt an den Sina-Server (kein veralteter Stand, kein Umweg beim Streamen).
const CACHE = 'sina-offline-v1';
const OFFLINE = '/offline.html';

self.addEventListener('install', (e) => {
  e.waitUntil(caches.open(CACHE).then((c) => c.addAll([OFFLINE, '/icons/icon-192.png'])).then(() => self.skipWaiting()));
});

self.addEventListener('activate', (e) => {
  e.waitUntil(caches.keys().then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k)))).then(() => self.clients.claim()));
});

self.addEventListener('fetch', (e) => {
  // nur Seitenaufrufe anfassen; alles andere (API, Bilder, HLS-Segmente) läuft ohne Service Worker
  if (e.request.mode !== 'navigate') return;
  e.respondWith(fetch(e.request).catch(() => caches.match(OFFLINE)));
});
