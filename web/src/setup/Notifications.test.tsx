// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { PlatformContext } from "../platform/context";
import type {
  NotificationState,
  PlatformNotifications,
} from "../platform/platform";
import { AccountContext } from "../account/account";
import { testAccount, testPlatform } from "../testing/fixtures";
import { Notifications } from "./Notifications";

afterEach(cleanup);

function renderWith(notifications: PlatformNotifications) {
  render(
    <PlatformContext
      value={{ ...testPlatform, notifications: () => notifications }}
    >
      <AccountContext value={testAccount}>
        <Notifications />
      </AccountContext>
    </PlatformContext>,
  );
}

function fake(initial: NotificationState): PlatformNotifications {
  return {
    state: async () => initial,
    subscribe: async () => "on",
    unsubscribe: async () => "off",
  };
}

describe("Notifications", () => {
  it("turns notifications on and off", async () => {
    renderWith(fake("off"));

    fireEvent.click(await screen.findByRole("button", { name: "Turn on" }));
    fireEvent.click(await screen.findByRole("button", { name: "Turn off" }));
    expect(await screen.findByRole("button", { name: "Turn on" })).toBeTruthy();
  });

  it("says why a device cannot notify, with nothing to press", async () => {
    renderWith(fake("unsupported"));
    expect(
      await screen.findByText(/This browser cannot notify here/),
    ).toBeTruthy();
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("says where to unblock notifications", async () => {
    renderWith(fake("denied"));
    expect(await screen.findByText(/blocked for this site/)).toBeTruthy();
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("shows a failure", async () => {
    renderWith({
      ...fake("off"),
      subscribe: async () => {
        throw new Error("push service down");
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Turn on" }));
    expect((await screen.findByRole("alert")).textContent).toContain(
      "push service down",
    );
  });
});
