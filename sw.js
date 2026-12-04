// observer-frog service worker.
// Invariants (F10, F16): network-first shell, network-ONLY /api/*, every caches.match awaited,
// versioned cache name with old caches deleted on activate.
// Paths are relative so the app works at / and behind a /status/ prefix alike.
//
// Web push (0.7.0) adds two listeners and touches none of the above. Both are deliberately
// cache-free: a push often arrives when the app has not been opened in days, so the shell cache may
// be empty or stale, and neither handler needs a page to work. The cache name is bumped so an
// installed device actually activates this worker.
const CACHE_MAX_ENTRIES = 40;
const CACHE_NAME = 'observer-frog-shell-v107';
const SHELL = ['./', './index.html'];

self.addEventListener('install', (event) => {
  self.skipWaiting();
  event.waitUntil(
    caches.open(CACHE_NAME).then(async (cache) => {
      for (const url of SHELL) {
        try {
          const response = await fetch(url, { cache: 'no-cache' });
          if (response && response.status === 200) await cache.put(url, response);
        } catch (_) {}
      }
    })
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE_NAME).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

self.addEventListener('fetch', (event) => {
  if (event.request.method !== 'GET') return;
  const url = new URL(event.request.url);

  // Network-only for telemetry: a cached reading is a wrong reading.
  if (url.pathname.includes('/api/')) return;

  event.respondWith(
    fetch(event.request)
      .then((networkResponse) => {
        if (networkResponse && networkResponse.status === 200) {
          const clone = networkResponse.clone();
          // Bounded: without a ceiling every successful GET lived in the cache for the lifetime of
          // the version, and the worker never evicted anything it had put there.
          caches.open(CACHE_NAME).then(async (cache) => {
            await cache.put(event.request, clone);
            const keys = await cache.keys();
            if (keys.length > CACHE_MAX_ENTRIES) {
              await Promise.all(keys.slice(0, keys.length - CACHE_MAX_ENTRIES).map((k) => cache.delete(k)));
            }
          });
        }
        return networkResponse;
      })
      .catch(async () => {
        // Must be awaited: an un-awaited caches.match() returns a truthy Promise and the page
        // renders blank instead of falling back.
        const cached = await caches.match(event.request, { ignoreSearch: true });
        if (cached) return cached;
        if (event.request.mode === 'navigate') {
          const shell = (await caches.match('./index.html')) || (await caches.match('./'));
          if (shell) return shell;
        }
        return new Response('Offline', { status: 503, headers: { 'Content-Type': 'text/plain' } });
      })
  );
});

// An alert arrives as JSON: { title, body, url, tag }.
//
// `tag` is what makes a repeated outage replace its predecessor instead of stacking. `renotify` is
// false on purpose: a phone that has already been told once should not buzz again for the same
// service while the operator is asleep.
self.addEventListener('push', (event) => {
  let payload = {};
  try {
    payload = event.data ? event.data.json() : {};
  } catch (_) {
    // A push with no body, or one that is not JSON, is still worth showing: it means the head has
    // something to say and only the envelope failed.
    payload = { title: 'Observer Frog', body: 'An alert arrived without content.' };
  }

  const title = payload.title || 'Observer Frog';
  const options = {
    body: payload.body || '',
    tag: payload.tag || 'observer-frog',
    renotify: false,
    data: { url: payload.url || './' },
    icon: './icons/icon-192.png',
    badge: './icons/icon-32.png',
    // iOS ignores `actions`; Android shows one button. The click itself opens the service either
    // way, because a notification with no action is still a notification.
    actions: [{ action: 'open', title: 'Open' }],
  };

  event.waitUntil(self.registration.showNotification(title, options));
});

// A tap focuses an existing window when there is one, rather than opening a second copy of an app
// the operator already has running.
self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const target = (event.notification.data && event.notification.data.url) || './';

  event.waitUntil(
    self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((list) => {
      for (const client of list) {
        // Same origin is enough: the dashboard is one page, and scrolling to a card is the page's
        // job once it is focused.
        if ('focus' in client) {
          try {
            client.navigate(target);
          } catch (_) {
            // A client that refuses navigation is still worth focusing.
          }
          return client.focus();
        }
      }
      if (self.clients.openWindow) return self.clients.openWindow(target);
    })
  );
});
