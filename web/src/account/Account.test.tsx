// @vitest-environment happy-dom
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { FakeEventSource } from "../testing/fakeEventSource";
import { json, stubFetch, type Call } from "../testing/fakeFetch";
import { memoryPlatform, testMe, testPlatform } from "../testing/fixtures";

const unauthenticated = () =>
  json({ error: { code: "unauthenticated", message: "sign in" } }, 401);

const providers = [
  { id: "corp", kind: "oidc", name: "Corp SSO" },
  { id: "github", kind: "github", name: "GitHub" },
];

let opened: string[];

function ShownLocation() {
  const location = useLocation();
  return <output data-testid="location">{location.pathname}</output>;
}

/** The path the router shows. */
function shown(): string | null {
  return screen.getByTestId("location").textContent;
}

/** A platform that keeps values in memory and holds the account `/me`
 * answered on an earlier visit. */
function keptAccount(): Platform {
  const platform = memoryPlatform();
  platform.storage.set("account.me", JSON.stringify(testMe));
  return platform;
}

function renderAt(path: string, platform: Platform = testPlatform) {
  render(
    <PlatformContext
      value={{ ...platform, openUrl: (url) => void opened.push(url) }}
    >
      <MemoryRouter initialEntries={[path]}>
        <App />
        <ShownLocation />
      </MemoryRouter>
    </PlatformContext>,
  );
}

/** Answers as a control plane where nobody is signed in. */
function signedOut(call: Call) {
  if (call.path === "/auth/providers") return json(providers);
  if (call.path === "/invitations/good") return json({ valid: true });
  if (call.path === "/invitations/used") return json({ valid: false });
  return unauthenticated();
}

beforeEach(() => {
  opened = [];
  vi.stubGlobal("EventSource", FakeEventSource);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("signing in", () => {
  it("shows a button per provider that comes back to the same path", async () => {
    stubFetch(signedOut);
    renderAt("/t/team-1/setup");

    fireEvent.click(
      await screen.findByRole("button", { name: "Sign in with Corp SSO" }),
    );
    expect(
      screen.getByRole("button", { name: "Sign in with GitHub" }),
    ).toBeTruthy();
    expect(opened).toEqual([
      "http://cp.test/api/v1/auth/start/corp?return_to=%2Ft%2Fteam-1%2Fsetup",
    ]);
  });

  it.each([
    ["invitation_required", /only from an invitation/],
    ["invitation_invalid", /used or has expired/],
    ["sign_in_failed", /did not finish/],
  ])("explains the error %s", async (code, text) => {
    stubFetch(signedOut);
    renderAt(`/signin?error=${code}`);

    expect((await screen.findByRole("alert")).textContent).toMatch(text);
    fireEvent.click(
      await screen.findByRole("button", { name: "Sign in with GitHub" }),
    );
    expect(opened).toEqual([
      "http://cp.test/api/v1/auth/start/github?return_to=%2F",
    ]);
  });

  it("shows the sign-in screen when a later call answers 401", async () => {
    // `/me` answers, then the sign-in ends before the trees are read.
    stubFetch((call) => {
      if (call.path === "/me") return json(testMe);
      if (call.path === "/auth/providers") return json(providers);
      if (call.path === "/trees") return unauthenticated();
      return json([]);
    });
    const platform = keptAccount();
    renderAt("/t/team-1/work", platform);

    fireEvent.click(
      await screen.findByRole("button", { name: "Sign in with Corp SSO" }),
    );
    expect(opened).toEqual([
      "http://cp.test/api/v1/auth/start/corp?return_to=%2Ft%2Fteam-1%2Fwork",
    ]);
    expect(platform.storage.get("account.me")).toBeNull();
  });

  it("comes back to the path without the error of a failed sign-in", async () => {
    stubFetch(signedOut);
    renderAt("/t/team-1/setup?error=sign_in_failed&tab=a");

    fireEvent.click(
      await screen.findByRole("button", { name: "Sign in with Corp SSO" }),
    );
    expect(opened).toEqual([
      "http://cp.test/api/v1/auth/start/corp?return_to=%2Ft%2Fteam-1%2Fsetup%3Ftab%3Da",
    ]);
  });
});

describe("with no network", () => {
  it("opens the screens with the account kept from the last visit", async () => {
    const platform = memoryPlatform();
    platform.storage.set("account.me", JSON.stringify(testMe));
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => {
        throw new TypeError("offline");
      }),
    );
    render(
      <PlatformContext value={platform}>
        <MemoryRouter initialEntries={["/"]}>
          <App />
        </MemoryRouter>
      </PlatformContext>,
    );

    expect(
      await screen.findByRole("heading", { level: 1, name: "Work" }),
    ).toBeTruthy();
    expect((await screen.findByRole("status")).textContent).toContain(
      "Cannot reach the control plane",
    );
  });

  it("offers to try again when no account is kept", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => {
        throw new TypeError("offline");
      }),
    );
    renderAt("/");

    expect((await screen.findByRole("alert")).textContent).toContain(
      "Cannot reach the control plane",
    );
    expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
  });
});

describe("an invitation", () => {
  it("starts a sign-in with its code only when the reader presses a provider", async () => {
    stubFetch(signedOut);
    renderAt("/invite/good");

    const button = await screen.findByRole("button", {
      name: "Sign in with Corp SSO",
    });
    expect(screen.getByText(/This invitation is valid/)).toBeTruthy();
    expect(opened).toEqual([]);

    fireEvent.click(button);
    expect(opened).toEqual([
      "http://cp.test/api/v1/auth/start/corp?return_to=%2F&invitation=good",
    ]);
  });

  it("says when the code is used or expired, with no way to start", async () => {
    stubFetch(signedOut);
    renderAt("/invite/used");

    expect((await screen.findByRole("alert")).textContent).toMatch(
      /used or has expired/,
    );
    expect(screen.queryByRole("button")).toBeNull();
  });
});

describe("the account menu", () => {
  function signedInServer() {
    return stubFetch((call) => {
      if (call.path === "/me") return json(testMe);
      if (call.path === "/auth/providers") return json(providers);
      if (call.path === "/auth/signout") {
        return new Response(null, { status: 204 });
      }
      if (call.path === "/keys") return json({ providers: [], keys: [] });
      return json([]);
    });
  }

  async function openMenu() {
    fireEvent.click(
      await screen.findByRole("button", {
        name: "Team Ada, signed in as ada@example.com",
      }),
    );
  }

  it("lists the user's teams and opens another in the URL", async () => {
    signedInServer();
    renderAt("/t/team-1/setup");
    await openMenu();

    const teams = screen.getByRole("group", { name: "Teams" });
    const links = within(teams).getAllByRole("link");
    expect(links.map((link) => link.textContent)).toEqual(["Ada", "Platform"]);
    expect(links[0]?.getAttribute("aria-current")).toBe("true");

    fireEvent.click(within(teams).getByRole("link", { name: "Platform" }));
    await waitFor(() => expect(shown()).toBe("/t/team-2/setup"));
    expect(
      await screen.findByRole("button", {
        name: "Team Platform, signed in as ada@example.com",
      }),
    ).toBeTruthy();
  });

  it("signs out through the route, then shows the sign-in screen", async () => {
    const calls = signedInServer();
    const platform = keptAccount();
    renderAt("/t/team-1/work", platform);
    await openMenu();

    fireEvent.click(screen.getByRole("button", { name: "Sign out" }));

    expect(
      await screen.findByRole("button", { name: "Sign in with Corp SSO" }),
    ).toBeTruthy();
    expect(calls).toContainEqual({ method: "POST", path: "/auth/signout" });
    expect(shown()).toBe("/signin");
    expect(platform.storage.get("account.me")).toBeNull();
  });

  it("takes a sign-out whose sign-in already ended as signed out", async () => {
    stubFetch((call) => {
      if (call.path === "/me") return json(testMe);
      if (call.path === "/auth/providers") return json(providers);
      if (call.path === "/auth/signout") return unauthenticated();
      return json([]);
    });
    const platform = keptAccount();
    renderAt("/t/team-1/work", platform);
    await openMenu();

    fireEvent.click(screen.getByRole("button", { name: "Sign out" }));

    expect(
      await screen.findByRole("button", { name: "Sign in with Corp SSO" }),
    ).toBeTruthy();
    expect(shown()).toBe("/signin");
    expect(platform.storage.get("account.me")).toBeNull();
  });
});
