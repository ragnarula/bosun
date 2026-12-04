// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { NodeHealth } from "../api/types";
import { PlatformContext } from "../platform/context";
import { json, stubFetch } from "../testing/fakeFetch";
import { node as machine, testPlatform } from "../testing/fixtures";
import { Machines } from "./Machines";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function node(name: string, fields: Partial<NodeHealth> = {}): NodeHealth {
  return machine(name, {
    last_seen_at_secs: Math.floor(Date.now() / 1000),
    ...fields,
  });
}

function renderMachines(nodes: NodeHealth[]) {
  render(
    <PlatformContext value={testPlatform}>
      <Machines nodes={nodes} />
    </PlatformContext>,
  );
}

function row(name: string) {
  return screen.getByText(name).closest("li") as HTMLElement;
}

describe("Machines", () => {
  it("shows each machine's health, sessions and version", () => {
    renderMachines([
      node("dock-02", { sessions: 2 }),
      node("dock-03"),
      node("mac-mini", {
        up: false,
        last_seen_at_secs: Math.floor(Date.now() / 1000) - 2 * 3600,
      }),
    ]);

    expect(row("dock-02").textContent).toContain("Up · 2 sessions");
    expect(row("dock-02").textContent).toContain(
      "1.2.0 · same as the control plane",
    );
    expect(row("dock-03").textContent).toContain("Up · idle");
    expect(row("mac-mini").textContent).toContain(
      "Down · last seen 2 h 0 min ago",
    );
    expect(screen.queryByRole("button", { name: "Update" })).toBeNull();
  });

  it("updates a machine whose version differs from the control plane's", async () => {
    const calls = stubFetch((call) =>
      call.method === "POST" ? new Response(null, { status: 202 }) : undefined,
    );
    renderMachines([node("dock-02", { version: "1.1.0" })]);

    expect(row("dock-02").textContent).toContain("1.1.0 · control plane 1.2.0");
    fireEvent.click(screen.getByRole("button", { name: "Update" }));

    expect(
      (await screen.findByRole("button", { name: "Update sent" })).hasAttribute(
        "disabled",
      ),
    ).toBe(true);
    expect(calls).toEqual([
      { method: "POST", path: "/nodes/dock-02/update", body: {} },
    ]);
  });

  it("offers no update to a node that is down or ahead", () => {
    renderMachines([
      node("down", { up: false, version: "1.1.0" }),
      node("ahead", { version: "1.3.0", update_status: "ahead" }),
    ]);

    expect(screen.queryByRole("button", { name: "Update" })).toBeNull();
    expect(row("ahead").textContent).toContain("Newer than the control plane");
  });

  it("shows why an update failed", async () => {
    stubFetch(() =>
      json(
        { error: { code: "node_not_up", message: "dock-02 is not up" } },
        400,
      ),
    );
    renderMachines([node("dock-02", { version: "1.1.0" })]);

    fireEvent.click(screen.getByRole("button", { name: "Update" }));

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Update dock-02 failed: dock-02 is not up",
    );
  });
});
