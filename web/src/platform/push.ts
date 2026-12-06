import type { ApiClient } from "../api/client";
import type { PushPublicKey } from "../api/types";
import type { NotificationState, PlatformNotifications } from "./platform";

/** The parts of a browser's `PushSubscription` the front end reads. */
export interface PushSubscriptionLike {
  endpoint: string;
  options?: { applicationServerKey: ArrayBuffer | null };
  toJSON(): unknown;
  unsubscribe(): Promise<boolean>;
}

/** The parts of a browser's `PushManager` the front end calls. */
export interface PushSubscriber {
  getSubscription(): Promise<PushSubscriptionLike | null>;
  subscribe(options: {
    userVisibleOnly: true;
    applicationServerKey: Uint8Array<ArrayBuffer>;
  }): Promise<PushSubscriptionLike>;
}

/** A device that can receive push messages. */
export interface PushDevice {
  /** The push manager of the active service worker, or `null` when the
   * worker did not register. */
  subscriber(): Promise<PushSubscriber | null>;
  permission(): NotificationPermission;
  requestPermission(): Promise<NotificationPermission>;
}

const SUBSCRIPTIONS = "/push/subscriptions";

/** Push notifications through the control plane's push routes: the
 * subscriptions of `api`'s team, and the key outside a team. A subscription
 * belongs to the user, so any of the user's teams keeps it. `device` is
 * `null` where the device cannot receive push. */
export function createNotifications(
  api: ApiClient,
  outsideTeam: ApiClient,
  device: PushDevice | null,
): PlatformNotifications {
  async function key(): Promise<Uint8Array<ArrayBuffer>> {
    const { public_key } = await outsideTeam.get<PushPublicKey>("/push/key");
    return bytesOf(public_key);
  }

  return {
    async state(): Promise<NotificationState> {
      if (device === null) return "unsupported";
      if (device.permission() === "denied") return "denied";
      const subscriber = await device.subscriber();
      if (subscriber === null) return "unsupported";
      const held = await subscriber.getSubscription();
      if (held === null) return "off";
      if (!madeWith(held, await key())) {
        await held.unsubscribe();
        return "off";
      }
      await api.post(SUBSCRIPTIONS, held.toJSON());
      return "on";
    },

    async subscribe(): Promise<NotificationState> {
      if (device === null) return "unsupported";
      // Safari grants a permission request only while the tap that asked is
      // being handled, so the request comes before any other wait.
      const permission = await device.requestPermission();
      if (permission === "denied") return "denied";
      if (permission !== "granted") return "off";
      const subscriber = await device.subscriber();
      if (subscriber === null) return "unsupported";
      const held = await subscriber.subscribe({
        userVisibleOnly: true,
        applicationServerKey: await key(),
      });
      await api.post(SUBSCRIPTIONS, held.toJSON());
      return "on";
    },

    async unsubscribe(): Promise<NotificationState> {
      if (device === null) return "unsupported";
      const subscriber = await device.subscriber();
      if (subscriber === null) return "unsupported";
      const held = await subscriber.getSubscription();
      if (held !== null) {
        await api.delete(SUBSCRIPTIONS, { endpoint: held.endpoint });
        await held.unsubscribe();
      }
      return "off";
    },
  };
}

/** Whether `held` was made with `key`. A browser that does not say which key
 * it holds is taken to hold this one. */
function madeWith(held: PushSubscriptionLike, key: Uint8Array): boolean {
  const raw = held.options?.applicationServerKey;
  if (!raw) return true;
  const bytes = new Uint8Array(raw);
  return (
    bytes.length === key.length &&
    bytes.every((byte, index) => byte === key[index])
  );
}

function bytesOf(base64url: string): Uint8Array<ArrayBuffer> {
  const base64 = base64url.replace(/-/g, "+").replace(/_/g, "/");
  const raw = atob(base64 + "=".repeat((4 - (base64.length % 4)) % 4));
  return Uint8Array.from(raw, (char) => char.charCodeAt(0));
}
