// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ConversationPlaceView } from "../api/types";
import { usePlace } from "../data/queries";
import { PlatformContext } from "../platform/context";
import { json, stubFetch } from "../testing/fakeFetch";
import {
  cloneOf,
  emptyPlace,
  member,
  testAccount,
  testPlatform,
} from "../testing/fixtures";
import { Place } from "./Place";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const minute = 60;
const now = Math.floor(Date.now() / 1000);

const place: ConversationPlaceView = {
  machines: [
    {
      name: "sandbox-sb1",
      kind: "sandbox",
      state: "ready",
      sandbox_id: "sb1",
      template: "docker",
      made_by: {
        session_id: "child",
        persona: "coder",
        at_secs: now - 5 * minute,
      },
      workspaces: [
        {
          id: "ws-1",
          path: "/work/ws-1",
          note: "Fix the heartbeat across the node and the agent",
          made_by: { session_id: "root", at_secs: now - 4 * minute },
          clones: [
            cloneOf("c1", "bosun", {
              path: "/work/ws-1/bosun",
              ref: "main",
              standards: ["AGENTS.md", "CLAUDE.md"],
            }),
            cloneOf("c2", "docs", { path: "/work/ws-1/docs" }),
          ],
        },
      ],
    },
    {
      name: "dock-02",
      kind: "persistent",
      state: "lost",
      workspaces: [],
    },
  ],
  sandboxes_in_use: 1,
  sandbox_limit: 3,
};

function Shown() {
  return (
    <Place
      sessionId="root"
      place={usePlace("root")}
      members={[
        member("root", { name: "Lead" }),
        member("child", { name: "Builder", parent_id: "root" }),
      ]}
    />
  );
}

function renderPlace(platform = testPlatform) {
  return render(
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <Shown />
      </AccountContext>
    </PlatformContext>,
  );
}

async function open() {
  fireEvent.click(
    await screen.findByRole("button", {
      name: /^Machines: sandbox-sb1, dock-02 Sandboxes: 1 of 3$/,
    }),
  );
}

describe("Place", () => {
  it("shows each machine, its workspaces and their clones", async () => {
    stubFetch((call) =>
      call.path === "/sessions/root/place" ? json(place) : undefined,
    );
    renderPlace();
    await open();

    expect(screen.getByText("Ready")).toBeTruthy();
    expect(
      screen.getByText("Sandbox · template docker · by Builder, 5 min ago"),
    ).toBeTruthy();
    expect(screen.getByText("Persistent machine")).toBeTruthy();
    expect(screen.getByText("Not up")).toBeTruthy();

    const workspaces = screen.getByRole("list", {
      name: "Workspaces on sandbox-sb1",
    });
    expect(within(workspaces).getByText("/work/ws-1")).toBeTruthy();
    expect(
      within(workspaces).getByText(
        "Fix the heartbeat across the node and the agent",
      ),
    ).toBeTruthy();
    expect(within(workspaces).getByText("by Lead, 4 min ago")).toBeTruthy();

    const clones = within(workspaces).getByRole("list", {
      name: "Clones in /work/ws-1",
    });
    expect(within(clones).getByText("/work/ws-1/bosun")).toBeTruthy();
    expect(
      within(clones).getByText("https://github.com/acme/bosun.git @ main"),
    ).toBeTruthy();
    expect(
      within(clones).getByText(/^Holds AGENTS\.md and CLAUDE\.md · by Lead/),
    ).toBeTruthy();
    expect(
      within(clones).getByText(/^Holds no AGENTS\.md or CLAUDE\.md/),
    ).toBeTruthy();

    // Only a sandbox can be given back.
    expect(screen.getAllByRole("button", { name: "Give back" })).toHaveLength(
      1,
    );
  });

  it("gives back a sandbox after the reader confirms, and reads the place again", async () => {
    let givenBack = false;
    const calls = stubFetch((call) => {
      if (call.path === "/sessions/root/place") {
        return json(
          givenBack ? { ...emptyPlace, machines: [place.machines[1]] } : place,
        );
      }
      if (
        call.method === "DELETE" &&
        call.path === "/sessions/root/sandboxes/sb1"
      ) {
        givenBack = true;
        return new Response(null, { status: 204 });
      }
      return undefined;
    });
    const confirm = vi.fn<() => boolean>(() => false);
    renderPlace({ ...testPlatform, confirm });
    await open();

    fireEvent.click(screen.getByRole("button", { name: "Give back" }));
    expect(confirm).toHaveBeenCalledOnce();
    expect(calls.some((call) => call.method === "DELETE")).toBe(false);

    confirm.mockReturnValue(true);
    fireEvent.click(screen.getByRole("button", { name: "Give back" }));
    await waitFor(() =>
      expect(calls).toContainEqual({
        method: "DELETE",
        path: "/sessions/root/sandboxes/sb1",
      }),
    );
    expect(
      await screen.findByRole("button", {
        name: /^Machines: dock-02 Sandboxes: 0 of 3$/,
      }),
    ).toBeTruthy();
  });

  it("says when the conversation has no machines yet", async () => {
    stubFetch((call) =>
      call.path === "/sessions/root/place" ? json(emptyPlace) : undefined,
    );
    renderPlace();

    expect(
      await screen.findByText(
        "No machines yet. The agents set them up when they need them. · Sandboxes: 0 of 3",
      ),
    ).toBeTruthy();
    expect(screen.queryByRole("region", { name: "Machines" })).toBeNull();
  });
});
