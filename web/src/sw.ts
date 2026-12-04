// The service worker. It keeps one build of the front end on the device and
// answers with it only when the control plane does not: every request goes to
// the network first. It also shows the control plane's push notifications.
import { answers, keptCopyAnswers, noticeOf, openPath } from "./worker/policy";

declare const self: ServiceWorkerGlobalScope & {
  /** The build's shell files, which `vite-plugin-pwa` writes in. */
  __WB_MANIFEST: { url: string; revision: string | null }[];
};

// Workbox finds the one place to write the list by this name.
const MANIFEST = self.__WB_MANIFEST;
const SHELL = MANIFEST.map(
  (entry) => new URL(entry.url, self.location.origin).pathname,
);
const CACHE_PREFIX = "bosun-";
// The file list changes with each build, so its hash names the build.
const CACHE = CACHE_PREFIX + hash(JSON.stringify(MANIFEST));
const PAGE = "/index.html";
// How long a request waits for the control plane before the kept copy
// answers. Without a limit, a phone on a link that connects but carries
// nothing waits for the browser's own timeout, which is minutes.
const NETWORK_LIMIT_MS = 5000;
// Vite names each file here by its content, so a kept copy never goes stale.
const HASHED = "/assets/";

self.addEventListener("install", (event) => {
  event.waitUntil(keepShell().then(() => self.skipWaiting()));
});

async function keepShell() {
  const cache = await caches.open(CACHE);
  await Promise.all(
    SHELL.map(async (path) => {
      const response = await fetch(path, { cache: "no-store" });
      if (!response.ok) throw new Error(`${path} answered ${response.status}`);
      await cache.put(path, response);
    }),
  );
}

self.addEventListener("activate", (event) => {
  event.waitUntil(
    (async () => {
      for (const name of await caches.keys()) {
        if (name.startsWith(CACHE_PREFIX) && name !== CACHE) {
          await caches.delete(name);
        }
      }
      await self.clients.claim();
    })(),
  );
});

self.addEventListener("fetch", (event) => {
  const request = event.request;
  const url = new URL(request.url);
  if (!answers(request.method, url, self.location.origin, SHELL)) return;
  event.respondWith(networkFirst(event, url.pathname));
});

/** The network's answer when it comes in time and the server did not fail,
 * else the kept copy. A client-side route's kept copy is the page. */
async function networkFirst(event: FetchEvent, path: string) {
  const network = fetch(event.request);
  const response = await withinLimit(network);
  if (response !== null && !keptCopyAnswers(response)) {
    if (response.ok && path.startsWith(HASHED)) {
      // A file the shell loads later, such as the diagram bundle, is kept on
      // its first load rather than at install.
      const copy = response.clone();
      event.waitUntil(
        caches.open(CACHE).then((cache) => cache.put(path, copy)),
      );
    }
    return response;
  }
  const keptPath = event.request.mode === "navigate" ? PAGE : path;
  const kept = await caches.match(keptPath, { cacheName: CACHE });
  // Nothing kept: the network's answer, even an error or a late one.
  return kept ?? response ?? network;
}

/** The network's answer, or null when it fails or takes longer than the
 * limit. */
function withinLimit(answer: Promise<Response>): Promise<Response | null> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(null), NETWORK_LIMIT_MS);
    answer.then(
      (response) => {
        clearTimeout(timer);
        resolve(response);
      },
      () => {
        clearTimeout(timer);
        resolve(null);
      },
    );
  });
}

// A tree asked the reader a question or completed its tasks.
self.addEventListener("push", (event) => {
  const notice = noticeOf(event.data?.text(), self.location.origin);
  const shown = self.registration.showNotification(notice.title, {
    body: notice.body,
    tag: notice.tag,
    icon: "/icons/icon-192.png",
    data: { url: notice.url },
  });
  // The app sets the count when it next reads the trees. Until then the
  // badge only says that something waits.
  const badged = self.navigator.setAppBadge?.().catch(() => {});
  event.waitUntil(Promise.all([shown, badged]));
});

// Opens the notification's tree in an open window, or in a new one.
self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const data = event.notification.data as { url?: string } | null;
  const origin = self.location.origin;
  const url = new URL(openPath(data?.url ?? "/", origin), origin).href;
  event.waitUntil(
    (async () => {
      const windows = await self.clients.matchAll({ type: "window" });
      const open = windows[0];
      if (open) {
        // Focus first: the browser allows it only while the click is
        // handled.
        await open.focus();
        await open.navigate(url);
        return;
      }
      await self.clients.openWindow(url);
    })(),
  );
});

/** A short, stable hash of `text` (FNV-1a). */
function hash(text: string): string {
  let value = 0x811c9dc5;
  for (let index = 0; index < text.length; index += 1) {
    value ^= text.charCodeAt(index);
    value = Math.imul(value, 0x01000193);
  }
  return (value >>> 0).toString(16);
}
