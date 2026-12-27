// @vitest-environment happy-dom
import { AccountContext, type Account } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { NodeHealth } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import {
  testAccount,
  node as machine,
  testPlatform,
} from "../testing/fixtures";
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

const memberAccount: Account = {
  ...testAccount,
  team: { id: "team-2", name: "Platform", personal: false, role: "member" },
};

function renderMachines(
  nodes: NodeHealth[],
  {
    platform = testPlatform,
    account = testAccount,
  }: { platform?: Platform; account?: Account } = {},
) {
  render(
    <PlatformContext value={platform}>
      <AccountContext value={account}>
        <Machines nodes={nodes} />
      </AccountContext>
    </PlatformContext>,
  );
}

function row(name: string) {
  return screen.getByText(name).closest("li") as HTMLElement;
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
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

  it("shows an administrator the command that adds a machine, once", async () => {
    const command = "bosun node --config node.toml --join tok123";
    const calls = stubFetch((call) =>
      call.method === "POST"
        ? json({
            token: "tok123",
            expires_at_secs: Math.floor(Date.now() / 1000) + 3600,
            command,
          })
        : undefined,
    );
    renderMachines([node("dock-02")]);

    press("Add machine");

    const region = await screen.findByRole("region", { name: "New machine" });
    expect(region.textContent).toContain(command);
    expect(region.textContent).toContain("Expires in 1 h 0 min");
    expect(screen.queryByRole("button", { name: "Add machine" })).toBeNull();
    expect(calls).toEqual([{ method: "POST", path: "/nodes/enrolment" }]);

    press("Done");

    expect(screen.queryByRole("region", { name: "New machine" })).toBeNull();
    expect(screen.queryByText(command)).toBeNull();
  });

  it("removes a machine once the administrator confirms", async () => {
    const calls = stubFetch((call) =>
      call.method === "DELETE"
        ? new Response(null, { status: 204 })
        : undefined,
    );
    const confirm = vi.fn(() => true);
    renderMachines([node("dock-02"), node("dock-03")], {
      platform: { ...testPlatform, confirm },
    });

    press("More for dock-02");
    press("Remove");

    await waitFor(() => expect(screen.queryByText("dock-02")).toBeNull());
    expect(confirm).toHaveBeenCalledWith(
      "Remove dock-02? It stops running the team's work.",
    );
    expect(calls).toEqual([{ method: "DELETE", path: "/nodes/dock-02" }]);
    expect(screen.getByText("dock-03")).toBeTruthy();
  });

  it("lets an administrator remove a machine that has not connected", async () => {
    const calls = stubFetch((call) =>
      call.method === "DELETE"
        ? new Response(null, { status: 204 })
        : undefined,
    );
    renderMachines([
      node("dock-04", { up: false, version: "", last_seen_at_secs: null }),
    ]);

    expect(row("dock-04").textContent).toContain(
      "Down · not seen since the control plane started",
    );
    expect(row("dock-04").textContent).toContain("unknown version");
    press("More for dock-04");
    press("Remove");

    await waitFor(() => expect(screen.queryByText("dock-04")).toBeNull());
    expect(calls).toEqual([{ method: "DELETE", path: "/nodes/dock-04" }]);
  });

  it("removes nothing when the administrator does not confirm", () => {
    const calls = stubFetch(() => undefined);
    renderMachines([node("dock-02")], {
      platform: { ...testPlatform, confirm: () => false },
    });

    press("More for dock-02");
    press("Remove");

    expect(calls).toEqual([]);
    expect(screen.getByText("dock-02")).toBeTruthy();
  });

  it("shows what a provisioner offers and why it cannot run jobs", () => {
    renderMachines([
      node("builder", {
        provisioner: {
          only: true,
          labels: ["docker", "eu"],
          tofu_version: "1.9.0",
          platforms: ["docker", "kvm"],
          problem: null,
        },
      }),
      node("dock-02", {
        sessions: 1,
        provisioner: {
          only: false,
          labels: [],
          tofu_version: null,
          platforms: [],
          problem: "tofu was not found on PATH",
        },
      }),
    ]);

    expect(row("builder").textContent).toContain("Up · runs no sessions");
    expect(row("builder").textContent).toContain(
      "Only provisions sandboxes · OpenTofu 1.9.0 · docker, kvm · labels docker, eu",
    );
    expect(row("builder").textContent).not.toContain("Cannot provision");
    expect(row("dock-02").textContent).toContain("Up · 1 session");
    expect(row("dock-02").textContent).toContain(
      "Provisions sandboxes · no OpenTofu found",
    );
    expect(row("dock-02").textContent).toContain(
      "Cannot provision: tofu was not found on PATH",
    );
  });

  it("marks a sandbox with the start of its id", () => {
    const id = "0123456789abcdef0123456789abcdef";
    renderMachines([
      node(`sandbox-${id}`, { sandbox_id: id, sessions: 1 }),
      node("dock-02"),
    ]);

    expect(row("Sandbox 01234567").textContent).toContain("Up · 1 session");
    expect(screen.queryByText(`sandbox-${id}`)).toBeNull();
    expect(
      screen.getByRole("button", { name: "More for Sandbox 01234567" }),
    ).toBeTruthy();
    expect(row("dock-02").textContent).not.toContain("Provisions");
  });

  it("shows a member who is not an administrator no add or remove", () => {
    renderMachines([node("dock-02")], { account: memberAccount });

    expect(screen.queryByRole("button", { name: "Add machine" })).toBeNull();
    expect(
      screen.queryByRole("button", { name: "More for dock-02" }),
    ).toBeNull();
  });
});
