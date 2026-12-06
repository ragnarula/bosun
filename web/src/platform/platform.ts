import type { ApiClient } from "../api/client";

/** Strings the front end keeps on this device between visits. A value that
 * cannot be read is `null`, and a write that cannot be made is dropped. */
export interface PlatformStorage {
  get(key: string): string | null;
  set(key: string, value: string): void;
  remove(key: string): void;
}

/** Whether this device gets push notifications. `unsupported` is a device
 * or a page that cannot receive push, and `denied` a reader who blocked
 * notifications for the site. */
export type NotificationState = "unsupported" | "denied" | "off" | "on";

/** Push notifications on this device. Each call answers with the state it
 * leaves. */
export interface PlatformNotifications {
  /** Reads this device's state. A subscription the device holds is sent to
   * the control plane again, so one that lost it sends to it again, and one
   * made with another control plane's key is dropped. */
  state(): Promise<NotificationState>;
  /** Asks the reader's permission and subscribes. */
  subscribe(): Promise<NotificationState>;
  unsubscribe(): Promise<NotificationState>;
}

/** What the front end needs from where it runs. The browser build and a
 * desktop shell each give their own, so the views never ask which one they
 * run in. */
export interface Platform {
  /** The control plane's origin, with no trailing path. */
  apiBase(): string;
  storage: PlatformStorage;
  /** Push notifications on this device, sent through `api`, a team's
   * routes, and `outsideTeam`, the routes outside a team. */
  notifications(api: ApiClient, outsideTeam: ApiClient): PlatformNotifications;
  /** Asks the reader to confirm `text`, and says whether they did. */
  confirm(text: string): boolean;
  /** Shows the page at `url`, such as a server's sign-in page. */
  openUrl(url: string): void;
  /** Shows `count` on the app's icon, or nothing when it is 0. */
  setBadge(count: number): void;
}
