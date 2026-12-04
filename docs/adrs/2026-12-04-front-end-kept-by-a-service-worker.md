# ADR: A service worker keeps the front end's shell, and the network answers first

**Date:** 2026-12-04
**Author:** Raghav

## Context

The web front end in `web/` is a React app that Vite builds into a static folder, which the control plane embeds and serves (see `2026-12-03-api-first-one-binary-react-front-end.md`). Vite names every file below `/assets/` by a hash of its content, and the control plane serves those files as `immutable` and the page as `no-store`.

The reader installs the front end as an app on a phone. An installed app is often opened while the phone is offline, or while the machine that runs the control plane is asleep. The control plane sends Web Push notifications when a tree asks the reader a question or completes its tasks (see `2026-10-08-push-notifications-from-the-control-plane.md`), and a browser delivers them only to a service worker.

A browser runs a service worker only in a secure context: HTTPS, or the machine's own address.

The build is about 6 MB, and 5 MB of it is the mermaid bundle and its diagram chunks, which load only when a message holds a diagram.

## Decision Drivers

- A fix reaches the phone on its next load.
- The app opens when the control plane cannot be reached.
- The API, the event streams and every path the front end does not own, such as the MCP OAuth callback, behave as if no worker existed.
- A new build does not make every phone fetch 6 MB at once.
- The worker shows push notifications, and a tap opens the tree.
- The manifest and the worker's file list come from the build, not from a list kept by hand.

## Options Considered

**1. `vite-plugin-pwa` with a worker of our own (`injectManifest`), network first, keeping the shell. (chosen)**

The plugin writes the manifest and the list of the build's shell files into `src/sw.ts`. The worker answers from the network first and from its copy only when the network fails. It is about 150 lines, and it handles push.

**2. `vite-plugin-pwa` with Workbox's generated worker (`generateSW`). (rejected)**

It writes the whole worker from configuration. A generated worker cannot handle `push` or `notificationclick` without an imported script beside it, and its precache answers from the cache first, so a new build reaches the phone one load late. Its network-first strategy is runtime caching, which needs its own rules to stay away from `/api/`.

**3. Cache first, with the update installed in the background. (rejected)**

The app would draw before any request: the fastest start on a slow link. But every load after a new build runs the old build once, and the reader sees a fix only after a second load.

**4. Keep every file of the build at install. (rejected)**

The diagrams would work offline from the first load. But each new build would fetch about 6 MB to every installed app, most of it for diagrams the reader may never open.

**5. A hand-written worker with a hand-written file list. (rejected)**

The file names change with each build, so a hand-written list cannot name them.

**6. A new worker waits until every tab of the old one closes, or asks the reader to reload. (rejected)**

The old build would keep its tabs consistent to the end. But an installed app on a phone is rarely closed, so a waiting worker would hold back every fix, and a reload prompt is one more tap for the reader on each build.

**7. The worker answers every path outside `/api/` and `/node/`. (rejected)**

The rule would be shorter. But the control plane serves other paths, such as the MCP OAuth callback, whose redirects, JSON errors and slow token exchange the worker would hide behind the kept page.

## Decision

- `web/vite.config.ts` runs `VitePWA` with `strategies: "injectManifest"`. It builds `/manifest.webmanifest`: name Bosun, `start_url` `/work`, `display` `standalone`, the colours of `--color-bg`, and the Blue Peter icons in `web/public/icons/`. It writes the shell's files into `src/sw.ts`: `index.html`, the entry script and style, the Latin fonts and the icons.
- `src/sw.ts` is built to `/sw.js`. On install it fetches every shell file into the cache `bosun-<hash of the file list>`, then calls `skipWaiting()`. On activate it deletes every other `bosun-` cache and calls `clients.claim()`.
- On fetch, the worker answers only a `GET` on its own origin for a path the front end owns, the same paths as `ui::uses_path`: `/`, a shell file, a file below `/assets/` or `/icons/`, or a client-side route from `web/src/route-roots.json` (`answers` in `src/worker/policy.ts`). Each request goes to the network first and waits at most 5 seconds. Any answer that is not a `5xx`, a redirect or a `404` included, is returned, and a good file below `/assets/` is also kept, so the diagram bundle is kept on its first load. Only a failed request, a late one or a `5xx` is replaced by the kept copy (`keptCopyAnswers`); a navigation's kept copy is `/index.html`.
- On `push`, the worker shows the notice `push.rs` sends, `{title, body, tag, url}`, read by `noticeOf`, and sets a badge flag. `url` is `/work/s/<root id>`. On `notificationclick`, it checks again that the url is on its own origin (`openPath`), then focuses an open window and navigates it to the url, or opens a new window there.
- `registerServiceWorker` in `src/platform/browser.ts` registers `/sw.js` with `updateViaCache: 'none'`, only in a secure context. Where it did not register, notifications are `unsupported`. The control plane serves `/sw.js` and `/manifest.webmanifest` with `Cache-Control: no-cache`.
- `Platform.notifications` reads the state (`unsupported`, `denied`, `off`, `on`), subscribes and unsubscribes through `GET /api/v1/push/key` and `POST` and `DELETE /api/v1/push/subscriptions`. Setup shows it as "Notifications on this device". On each load the app posts a held subscription again, and drops one made with another control plane's key.
- `Platform.setBadge` sets the app's badge to the number of trees in the `needs_you` group whenever the trees are read, and clears it at 0.

## Consequences

- A load is as fresh as it is without a worker. The worker saves no time on a good network.
- An installed app opens offline and shows the shell. The trees and sessions do not load until the control plane answers.
- A page whose build the control plane no longer serves asks for hashed files that answer `404`, and the worker passes the `404` on. Such a page breaks until it is reloaded, as it would with no worker.
- `skipWaiting()` and `clients.claim()` let a new worker take over open tabs at once and delete the old build's cache. A tab still running the old build then finds none of its lazy files kept, so a diagram it has not loaded yet fails offline until the tab reloads.
- A diagram opened for the first time while offline does not draw.
- A load where the control plane answers slower than 5 seconds gets the kept copy, which can be one build old.
- Over plain HTTP to another machine there is no worker, no offline copy and no notifications. Setup says why.
- The browser checks block service workers except in `e2e/pwa.spec.ts`, because Playwright's routes do not see a request a worker answers.
- `vite-plugin-pwa` brings `workbox-build` and its dependency tree into the front end's build, though the worker uses no Workbox code.

## Revisit When

- Reading or driving a session offline is wanted.
- The diagram bundle becomes small enough to keep at install.
- A desktop shell, such as Tauri, runs the front end and needs its own notifications.
