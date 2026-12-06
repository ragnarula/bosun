import { afterEach, describe, expect, it, vi } from "vitest";
import { createApiClient } from "../api/client";
import { json, stubFetch } from "../testing/fakeFetch";
import {
  createNotifications,
  type PushDevice,
  type PushSubscriber,
  type PushSubscriptionLike,
} from "./push";

// The key `GET /push/key` sends: the bytes 4, 1, 2 in base64url.
const KEY = "BAEC";
const KEY_BYTES = [4, 1, 2];

afterEach(() => {
  vi.unstubAllGlobals();
});

function subscription(key: number[] | null = KEY_BYTES) {
  const held: PushSubscriptionLike & { unsubscribed: boolean } = {
    endpoint: "https://push.test/e1",
    options: {
      applicationServerKey: key === null ? null : new Uint8Array(key).buffer,
    },
    unsubscribed: false,
    toJSON: () => ({
      endpoint: "https://push.test/e1",
      keys: { p256dh: "p", auth: "a" },
    }),
    unsubscribe: async () => {
      held.unsubscribed = true;
      return true;
    },
  };
  return held;
}

/** A device whose push manager holds `held`, and records the key each
 * subscribe call gives it. */
function device(
  held: PushSubscriptionLike | null,
  permission: NotificationPermission = "default",
  answer: NotificationPermission = "granted",
) {
  const keys: number[][] = [];
  const subscriber: PushSubscriber = {
    getSubscription: async () => held,
    subscribe: async ({ applicationServerKey }) => {
      keys.push([...applicationServerKey]);
      held = subscription();
      return held;
    },
  };
  const fake: PushDevice = {
    subscriber: async () => subscriber,
    permission: () => permission,
    requestPermission: async () => {
      permission = answer;
      return answer;
    },
  };
  return { fake, keys };
}

function setUp(fake: PushDevice | null) {
  const calls = stubFetch((call) => {
    if (call.path === "/push/key") return json({ public_key: KEY });
    if (call.path === "/push/subscriptions")
      return new Response(null, {
        status: 204,
      });
    return undefined;
  });
  const notifications = createNotifications(
    createApiClient("http://cp.test", "team-1"),
    createApiClient("http://cp.test", null),
    fake,
  );
  return { calls, notifications };
}

describe("notifications", () => {
  it("is unsupported where the device cannot receive push", async () => {
    const { notifications, calls } = setUp(null);
    expect(await notifications.state()).toBe("unsupported");
    expect(await notifications.subscribe()).toBe("unsupported");
    expect(calls).toEqual([]);
  });

  it("is unsupported when the service worker did not register", async () => {
    const { notifications, calls } = setUp({
      ...device(null).fake,
      subscriber: async () => null,
    });
    expect(await notifications.state()).toBe("unsupported");
    expect(await notifications.subscribe()).toBe("unsupported");
    expect(await notifications.unsubscribe()).toBe("unsupported");
    expect(calls).toEqual([]);
  });

  it("is denied when the reader blocked notifications", async () => {
    const { notifications } = setUp(device(null, "denied").fake);
    expect(await notifications.state()).toBe("denied");
  });

  it("is off with no subscription", async () => {
    const { notifications, calls } = setUp(device(null).fake);
    expect(await notifications.state()).toBe("off");
    expect(calls).toEqual([]);
  });

  it("posts a held subscription again, so a control plane that lost it sends to it", async () => {
    const { notifications, calls } = setUp(device(subscription()).fake);
    expect(await notifications.state()).toBe("on");
    expect(calls).toContainEqual({
      method: "POST",
      path: "/push/subscriptions",
      body: {
        endpoint: "https://push.test/e1",
        keys: { p256dh: "p", auth: "a" },
      },
    });
  });

  it("drops a subscription made with another control plane's key", async () => {
    const held = subscription([4, 9, 9]);
    const { notifications, calls } = setUp(device(held).fake);
    expect(await notifications.state()).toBe("off");
    expect(held.unsubscribed).toBe(true);
    expect(calls.some((call) => call.method === "POST")).toBe(false);
  });

  it("subscribes with the control plane's key and posts the subscription", async () => {
    const { fake, keys } = device(null);
    const { notifications, calls } = setUp(fake);
    expect(await notifications.subscribe()).toBe("on");
    expect(keys).toEqual([KEY_BYTES]);
    expect(calls.map((call) => `${call.method} ${call.path}`)).toEqual([
      "GET /push/key",
      "POST /push/subscriptions",
    ]);
  });

  it("does not subscribe when the reader refuses permission", async () => {
    const { fake, keys } = device(null, "default", "denied");
    const { notifications, calls } = setUp(fake);
    expect(await notifications.subscribe()).toBe("denied");
    expect(keys).toEqual([]);
    expect(calls).toEqual([]);
  });

  it("stays off when the reader dismisses the request", async () => {
    const { fake } = device(null, "default", "default");
    const { notifications } = setUp(fake);
    expect(await notifications.subscribe()).toBe("off");
  });

  it("forgets the subscription on the control plane, then unsubscribes", async () => {
    const held = subscription();
    const { notifications, calls } = setUp(device(held, "granted").fake);
    expect(await notifications.unsubscribe()).toBe("off");
    expect(calls).toEqual([
      {
        method: "DELETE",
        path: "/push/subscriptions",
        body: { endpoint: "https://push.test/e1" },
      },
    ]);
    expect(held.unsubscribed).toBe(true);
  });
});
