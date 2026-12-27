// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SandboxJob, SandboxWithJobs } from "../api/types";
import { PlatformContext } from "../platform/context";
import { json, stubFetch } from "../testing/fakeFetch";
import { testAccount, testPlatform } from "../testing/fixtures";
import { Sandboxes } from "./Sandboxes";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function job(fields: Partial<SandboxJob> = {}): SandboxJob {
  return {
    id: "job-1",
    sandbox_id: "sb1",
    action: "apply",
    status: "succeeded",
    log: "Apply complete! Resources: 1 added.",
    created_at_secs: 0,
    ...fields,
  };
}

function sandbox(fields: Partial<SandboxWithJobs> = {}): SandboxWithJobs {
  return {
    id: "sb1",
    session_id: "root",
    purpose: "session",
    created_by: "user-1",
    template: "docker",
    template_version: 2,
    node_name: "sandbox-sb1",
    status: "ready",
    created_at_secs: 0,
    updated_at_secs: 0,
    jobs: [job()],
    ...fields,
  };
}

function renderSandboxes(node: string) {
  return render(
    <PlatformContext value={testPlatform}>
      <AccountContext value={testAccount}>
        <Sandboxes sessionId="root" node={node} />
      </AccountContext>
    </PlatformContext>,
  );
}

describe("Sandboxes", () => {
  it("shows each sandbox's status, template and last job, with its log on demand", async () => {
    const calls = stubFetch(() =>
      json([
        sandbox(),
        sandbox({
          id: "sb0",
          status: "failed",
          template_version: 1,
          error: "tofu apply failed",
          jobs: [
            job({ id: "job-0", status: "succeeded", log: "first" }),
            job({ id: "job-2", status: "failed", log: "Error: no image" }),
          ],
        }),
      ]),
    );
    renderSandboxes("sandbox-sb1");

    const rows = await screen.findAllByRole("listitem");
    expect(rows.map((row) => row.textContent)).toEqual([
      "Sandbox Readydocker v2 · Apply succeededShow log",
      "Sandbox Faileddocker v1 · Apply failedShow logtofu apply failed",
    ]);
    expect(calls).toEqual([
      { method: "GET", path: "/sessions/root/sandboxes" },
    ]);

    const show = screen.getAllByRole("button", { name: "Show log" })[1];
    fireEvent.click(show as HTMLElement);
    expect(screen.getByLabelText("Job log").textContent).toBe(
      "Error: no image",
    );
    fireEvent.click(screen.getByRole("button", { name: "Hide log" }));
    expect(screen.queryByLabelText("Job log")).toBeNull();
  });

  it("shows nothing for a session without sandboxes", async () => {
    const calls = stubFetch(() => json([]));
    const { container } = renderSandboxes("");

    await vi.waitFor(() => expect(calls).toHaveLength(1));
    expect(container.textContent).toBe("");
  });

  it("asks nothing for a session on a machine", () => {
    const calls = stubFetch(() => json([sandbox()]));
    const { container } = renderSandboxes("dock-02");

    expect(calls).toEqual([]);
    expect(container.textContent).toBe("");
  });
});
