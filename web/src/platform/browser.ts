import { createApiClient } from "../api/client";
import type { Platform, PlatformStorage } from "./platform";
import { createNotifications, type PushDevice } from "./push";

/** The parts of `window` the browser platform reads, so tests can pass a
 * fake. */
export interface BrowserGlobals {
  location: Pick<Location, "origin" | "assign">;
  localStorage: Storage;
  navigator: Partial<
    Pick<Navigator, "serviceWorker" | "setAppBadge" | "clearAppBadge">
  >;
  confirm(text: string): boolean;
  /** A browser allows a service worker and push only in a secure context,
   * which is HTTPS or the machine's own address. */
  isSecureContext: boolean;
  Notification?: Pick<typeof Notification, "permission" | "requestPermission">;
  PushManager?: unknown;
}

/** The platform of a page the control plane serves: it calls the API at the
 * page's own origin and keeps values in `localStorage`. */
export function createBrowserPlatform(
  globals: BrowserGlobals = window,
  worker: ServiceWorkerReady = Promise.resolve(null),
): Platform {
  return {
    apiBase: () => globals.location.origin,
    storage: localStorageOf(globals),
    confirm: (text) => globals.confirm(text),
    // The sign-in page sends the reader back to the control plane, so it
    // opens in this tab rather than in a window a pop-up blocker may stop.
    openUrl: (url) => globals.location.assign(url),
    notifications: createNotifications(
      createApiClient(globals.location.origin),
      pushDevice(globals, worker),
    ),
    setBadge: (count) => {
      const { setAppBadge, clearAppBadge } = globals.navigator;
      if (setAppBadge === undefined || clearAppBadge === undefined) return;
      const done =
        count > 0
          ? setAppBadge.call(globals.navigator, count)
          : clearAppBadge.call(globals.navigator);
      // A browser that refuses a badge leaves the icon as it was.
      done.catch(() => {});
    },
  };
}

/** The service worker once it is active, or `null` where it cannot run or
 * did not register. */
export type ServiceWorkerReady = Promise<ServiceWorkerRegistration | null>;

/** Registers the service worker that keeps the front end on this device and
 * shows push notifications. Elsewhere the front end is a page. */
export function registerServiceWorker(
  globals: BrowserGlobals = window,
): ServiceWorkerReady {
  const worker = globals.navigator.serviceWorker;
  if (!globals.isSecureContext || worker === undefined) {
    return Promise.resolve(null);
  }
  // The worker's file changes with each build. `updateViaCache: 'none'`
  // keeps the browser's HTTP cache out of the check for a new one.
  return worker
    .register("/sw.js", { updateViaCache: "none" })
    .then(() => worker.ready)
    .catch((error: unknown) => {
      console.warn("the service worker did not register", error);
      return null;
    });
}

function pushDevice(
  globals: BrowserGlobals,
  worker: ServiceWorkerReady,
): PushDevice | null {
  const notification = globals.Notification;
  if (
    !globals.isSecureContext ||
    globals.navigator.serviceWorker === undefined ||
    notification === undefined ||
    globals.PushManager === undefined
  ) {
    return null;
  }
  return {
    subscriber: async () => (await worker)?.pushManager ?? null,
    permission: () => notification.permission,
    requestPermission: () => notification.requestPermission(),
  };
}

// A browser that blocks site data throws from the `localStorage` getter
// itself, and a full one throws from `setItem`.
function localStorageOf(globals: BrowserGlobals): PlatformStorage {
  function attempt<T>(call: (storage: Storage) => T, fallback: T): T {
    try {
      return call(globals.localStorage);
    } catch {
      return fallback;
    }
  }
  return {
    get: (key) => attempt((storage) => storage.getItem(key), null),
    set: (key, value) =>
      attempt((storage) => storage.setItem(key, value), undefined),
    remove: (key) => attempt((storage) => storage.removeItem(key), undefined),
  };
}
