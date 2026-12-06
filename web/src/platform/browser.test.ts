import { describe, expect, it } from "vitest";
import { createApiClient } from "../api/client";
import {
  createBrowserPlatform,
  registerServiceWorker,
  type BrowserGlobals,
} from "./browser";

function memoryStorage(): Storage {
  const values = new Map<string, string>();
  return {
    get length() {
      return values.size;
    },
    clear: () => values.clear(),
    key: (index) => [...values.keys()][index] ?? null,
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => void values.set(key, value),
    removeItem: (key) => void values.delete(key),
  };
}

const assigned: string[] = [];
const team = createApiClient("http://cp.test:8090", "team-1");
const outsideTeam = createApiClient("http://cp.test:8090", null);

function globals(localStorage: () => Storage): BrowserGlobals {
  return {
    location: {
      origin: "http://cp.test:8090",
      assign: (url) => void assigned.push(String(url)),
    },
    navigator: {},
    confirm: (text) => text === "yes?",
    isSecureContext: true,
    get localStorage() {
      return localStorage();
    },
  };
}

describe("createBrowserPlatform", () => {
  it("calls the control plane at the page's origin", () => {
    const platform = createBrowserPlatform(globals(memoryStorage));

    expect(platform.apiBase()).toBe("http://cp.test:8090");
  });

  it("keeps values in local storage", () => {
    const storage = memoryStorage();
    const platform = createBrowserPlatform(globals(() => storage));

    platform.storage.set("machine", "egadd");
    expect(platform.storage.get("machine")).toBe("egadd");
    platform.storage.remove("machine");
    expect(platform.storage.get("machine")).toBeNull();
  });

  it("reads nothing and drops writes when the browser blocks storage", () => {
    const blocked = () => {
      throw new DOMException("blocked", "SecurityError");
    };
    const platform = createBrowserPlatform(globals(blocked));

    expect(() => platform.storage.set("machine", "egadd")).not.toThrow();
    expect(() => platform.storage.remove("machine")).not.toThrow();
    expect(platform.storage.get("machine")).toBeNull();
  });

  it("reads nothing and drops writes when a storage call throws", () => {
    const full: Storage = {
      ...memoryStorage(),
      getItem: () => {
        throw new DOMException("blocked", "SecurityError");
      },
      setItem: () => {
        throw new DOMException("full", "QuotaExceededError");
      },
    };
    const platform = createBrowserPlatform(globals(() => full));

    expect(() => platform.storage.set("machine", "egadd")).not.toThrow();
    expect(platform.storage.get("machine")).toBeNull();
  });

  it("asks the window to confirm", () => {
    const platform = createBrowserPlatform(globals(memoryStorage));
    expect(platform.confirm("yes?")).toBe(true);
    expect(platform.confirm("no?")).toBe(false);
  });

  it("opens a page in this tab", () => {
    const platform = createBrowserPlatform(globals(memoryStorage));
    platform.openUrl("https://auth.test/authorize");
    expect(assigned).toEqual(["https://auth.test/authorize"]);
  });

  it("cannot notify without push, a service worker or a secure context", async () => {
    const without = createBrowserPlatform(globals(memoryStorage));
    expect(await without.notifications(team, outsideTeam).state()).toBe(
      "unsupported",
    );

    const insecure = createBrowserPlatform({
      ...globals(memoryStorage),
      isSecureContext: false,
      navigator: { serviceWorker: {} as ServiceWorkerContainer },
      PushManager: {},
      Notification: {
        permission: "default",
        requestPermission: async () => "granted",
      },
    });
    expect(await insecure.notifications(team, outsideTeam).state()).toBe(
      "unsupported",
    );
  });

  it("cannot notify when the service worker did not register", async () => {
    const pushCapable: BrowserGlobals = {
      ...globals(memoryStorage),
      navigator: {
        serviceWorker: {
          register: () => Promise.reject(new Error("bad script")),
        } as unknown as ServiceWorkerContainer,
      },
      PushManager: {},
      Notification: {
        permission: "default",
        requestPermission: async () => "granted",
      },
    };
    const platform = createBrowserPlatform(
      pushCapable,
      registerServiceWorker(pushCapable),
    );
    expect(await platform.notifications(team, outsideTeam).state()).toBe(
      "unsupported",
    );
  });

  it("shows the count on the app's icon, and clears it at 0", () => {
    const badges: (number | "cleared")[] = [];
    const platform = createBrowserPlatform({
      ...globals(memoryStorage),
      navigator: {
        setAppBadge: async (count?: number) => void badges.push(count ?? 0),
        clearAppBadge: async () => void badges.push("cleared"),
      },
    });
    platform.setBadge(2);
    platform.setBadge(0);
    expect(badges).toEqual([2, "cleared"]);
  });

  it("ignores the badge where the browser has none", () => {
    const platform = createBrowserPlatform(globals(memoryStorage));
    expect(() => platform.setBadge(3)).not.toThrow();
  });
});
