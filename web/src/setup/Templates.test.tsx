// @vitest-environment happy-dom
import { AccountContext, type Account } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  SandboxWithJobs,
  TemplateCheck,
  TemplateSummary,
} from "../api/types";
import type { Call } from "../testing/fakeFetch";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import { memberAccount, testAccount, testPlatform } from "../testing/fixtures";
import { Templates } from "./Templates";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function template(
  name: string,
  fields: Partial<TemplateSummary> = {},
): TemplateSummary {
  return {
    name,
    version: 1,
    description: "A Docker container with the repository",
    isolation: "container",
    labels: [],
    main_tf: 'resource "docker_container" "box" {}\n',
    created_by: "user-1",
    created_at_secs: 0,
    checks: [],
    ...fields,
  };
}

function check(
  provisioner: string,
  fields: Partial<TemplateCheck> = {},
): TemplateCheck {
  return {
    template: "docker",
    version: 1,
    provisioner,
    status: "succeeded",
    log: "Success! The configuration is valid.",
    created_at_secs: 0,
    ...fields,
  };
}

function trial(fields: Partial<SandboxWithJobs> = {}): SandboxWithJobs {
  return {
    id: "t1",
    session_id: "",
    conversation_id: "t1",
    purpose: "trial",
    created_by: "user-1",
    template: "docker",
    template_version: 1,
    node_name: "sandbox-t1",
    status: "provisioning",
    created_at_secs: 0,
    updated_at_secs: 0,
    jobs: [
      {
        id: "job-1",
        sandbox_id: "t1",
        action: "apply",
        status: "running",
        log: "docker_container.box: Creating...",
        created_at_secs: 0,
      },
    ],
    ...fields,
  };
}

/** The calls that change something: each row reads its trials. */
function changes(calls: Call[]): Call[] {
  return calls.filter((call) => call.method !== "GET");
}

function renderTemplates(
  templates: TemplateSummary[],
  {
    platform = testPlatform,
    account = testAccount,
    reload = vi.fn(),
  }: { platform?: Platform; account?: Account; reload?: () => void } = {},
) {
  render(
    <PlatformContext value={platform}>
      <AccountContext value={account}>
        <Templates templates={templates} reload={reload} />
      </AccountContext>
    </PlatformContext>,
  );
  return reload;
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

function type(label: string, value: string) {
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
}

describe("Templates", () => {
  it("lists each template's name, version, isolation, labels and description", () => {
    stubFetch(() => json([]));
    renderTemplates([
      template("docker", { version: 3, labels: ["docker", "eu"] }),
      template("vm", { isolation: "vm", description: "A KVM machine" }),
    ]);

    const rows = [
      ...screen.getByRole("list", { name: "Templates" }).children,
    ].map((row) => row.textContent);
    expect(rows[0]).toContain(
      "dockerv3 · Container · docker, eu⋯A Docker container with the repository",
    );
    expect(rows[1]).toContain("vmv1 · VM⋯A KVM machine");
  });

  it("shows each provisioner's check, with a failed one's output on demand", () => {
    stubFetch(() => json([]));
    renderTemplates([
      template("docker", {
        checks: [
          check("builder"),
          check("dock-02", {
            status: "failed",
            log: "Error: Unsupported argument",
          }),
          check("dock-03", { status: "running" }),
        ],
      }),
      template("vm"),
    ]);

    const checks = within(
      screen.getByRole("list", { name: "Checks of docker" }),
    )
      .getAllByRole("listitem")
      .map((row) => row.textContent);
    expect(checks).toEqual([
      "builder passed",
      "dock-02 failedShow output",
      "dock-03 checking",
    ]);
    expect(screen.getAllByRole("button", { name: "Show output" })).toHaveLength(
      1,
    );
    press("Show output");
    expect(screen.getByLabelText("output").textContent).toBe(
      "Error: Unsupported argument",
    );
    press("Hide output");
    expect(screen.queryByLabelText("output")).toBeNull();
    expect(
      screen.getByText(
        "Not checked yet: no provisioner with the template's labels has checked it.",
      ),
    ).toBeTruthy();
  });

  it("says when the team has no templates", () => {
    renderTemplates([]);

    expect(screen.getByText("No templates yet")).toBeTruthy();
  });

  it("adds a template and shows its version", async () => {
    const calls = stubFetch((call) =>
      call.method === "PUT" ? json(template("docker")) : undefined,
    );
    const reload = renderTemplates([]);

    press("Add template");
    type("Name", "docker");
    type("Description", "A Docker container");
    press("VM");
    type("Labels, separated by commas (optional)", "docker, eu ,");
    type("main.tf", 'resource "x" "y" {}');
    press("Add");

    expect((await screen.findByRole("status")).textContent).toBe(
      "Saved docker as version 1",
    );
    expect(reload).toHaveBeenCalled();
    expect(changes(calls)).toEqual([
      {
        method: "PUT",
        path: "/templates/docker",
        body: {
          description: "A Docker container",
          isolation: "vm",
          labels: ["docker", "eu"],
          main_tf: 'resource "x" "y" {}',
        },
      },
    ]);
    expect(screen.queryByRole("form", { name: "Add a template" })).toBeNull();
  });

  it("adds nothing until the name, description, labels and main.tf are valid", () => {
    renderTemplates([]);

    press("Add template");
    const add = () =>
      screen.getByRole<HTMLButtonElement>("button", { name: "Add" });
    type("Name", "docker");
    type("Description", "A container");
    expect(add().disabled).toBe(true);
    type("main.tf", "  ");
    expect(add().disabled).toBe(true);
    type("main.tf", 'resource "x" "y" {}');
    expect(add().disabled).toBe(false);
    type("Labels, separated by commas (optional)", "eu west");
    expect(add().disabled).toBe(true);
    type("Labels, separated by commas (optional)", "eu-west");
    type("Name", "my/box");
    expect(add().disabled).toBe(true);
  });

  it("saves the next version of a template", async () => {
    const stored = template("docker", { version: 2, labels: ["docker"] });
    const calls = stubFetch(() =>
      json({ ...stored, version: 3, description: "Changed" }),
    );
    renderTemplates([stored]);

    press("More for docker");
    press("Edit");
    expect(screen.queryByLabelText("Name")).toBeNull();
    expect(
      screen.getByLabelText<HTMLInputElement>(
        "Labels, separated by commas (optional)",
      ).value,
    ).toBe("docker");
    type("Description", "Changed");
    press("Save version");

    expect((await screen.findByRole("status")).textContent).toBe(
      "Saved docker as version 3",
    );
    expect(changes(calls)).toEqual([
      {
        method: "PUT",
        path: "/templates/docker",
        body: {
          description: "Changed",
          isolation: "container",
          labels: ["docker"],
          main_tf: stored.main_tf,
        },
      },
    ]);
    expect(screen.queryByRole("form", { name: "Edit docker" })).toBeNull();
  });

  it("removes a template once the administrator confirms", async () => {
    const calls = stubFetch(() => new Response(null, { status: 204 }));
    const confirm = vi.fn(() => true);
    const reload = renderTemplates([template("docker")], {
      platform: { ...testPlatform, confirm },
    });

    press("More for docker");
    press("Remove");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith(
      "Remove template docker and all its versions?",
    );
    expect(changes(calls)).toEqual([
      { method: "DELETE", path: "/templates/docker" },
    ]);
  });

  it("shows why a template cannot be removed", async () => {
    stubFetch(() =>
      json(
        {
          error: {
            code: "template_in_use",
            message: "a sandbox made from template docker still exists",
          },
        },
        409,
      ),
    );
    renderTemplates([template("docker")]);

    press("More for docker");
    press("Remove");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Remove docker failed: a sandbox made from template docker still exists",
    );
  });

  it("shows a member who is not an administrator the list only", () => {
    stubFetch(() => json([]));
    renderTemplates([template("docker")], { account: memberAccount });

    expect(screen.getByText("docker")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Add template" })).toBeNull();
    expect(
      screen.queryByRole("button", { name: "More for docker" }),
    ).toBeNull();
    expect(
      screen.getByText(/Only a team administrator can change them/),
    ).toBeTruthy();
  });

  it("shows the control plane's refusal of a save under the form", async () => {
    stubFetch((call) =>
      call.method === "PUT"
        ? json(
            {
              error: {
                code: "template_invalid",
                message:
                  "the template is not valid: main.tf never uses var.join_token, so a sandbox it makes cannot join the team",
              },
            },
            400,
          )
        : undefined,
    );
    renderTemplates([]);

    press("Add template");
    type("Name", "docker");
    type("Description", "A Docker container");
    type("main.tf", 'resource "x" "y" {}');
    press("Add");

    const form = screen.getByRole("form", { name: "Add a template" });
    const alert = await within(form).findByRole("alert");
    expect(alert.textContent).toBe(
      "Add docker failed: the template is not valid: main.tf never uses var.join_token, so a sandbox it makes cannot join the team",
    );
    expect(screen.getAllByRole("alert")).toHaveLength(1);
  });

  describe("Try it", () => {
    afterEach(() => {
      vi.useRealTimers();
    });

    it("makes a trial sandbox, and shows it trying and then passed", async () => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      let stored: SandboxWithJobs[] = [];
      const calls = stubFetch((call) => {
        if (call.method === "POST") return json(trial(), 202);
        if (call.path === "/templates/docker/trials") return json(stored);
        return undefined;
      });
      renderTemplates([template("docker")]);
      await vi.waitFor(() => expect(calls).toHaveLength(1));

      press("Try it");

      expect(await screen.findByText("trying…")).toBeTruthy();
      expect(
        screen.getByRole<HTMLButtonElement>("button", { name: "Try it" })
          .disabled,
      ).toBe(true);
      expect(changes(calls)).toEqual([
        { method: "POST", path: "/templates/docker/trials" },
      ]);

      stored = [
        trial({
          status: "destroyed",
          ready_at_secs: 10,
          jobs: [
            {
              id: "job-2",
              sandbox_id: "t1",
              action: "destroy",
              status: "succeeded",
              log: "Destroy complete! Resources: 1 destroyed.",
              created_at_secs: 0,
            },
          ],
        }),
      ];
      await vi.advanceTimersByTimeAsync(3_000);

      expect(await screen.findByText("passed")).toBeTruthy();
      press("Show log");
      expect(screen.getByLabelText("log").textContent).toBe(
        "Destroy complete! Resources: 1 destroyed.",
      );

      // The trial has ended, so nothing reads it again.
      const reads = calls.length;
      await vi.advanceTimersByTimeAsync(10_000);
      expect(calls).toHaveLength(reads);
    });

    it("shows why a trial failed", async () => {
      stubFetch(() =>
        json([trial({ status: "failed", error: "tofu apply failed" })]),
      );
      renderTemplates([template("docker")]);

      expect(await screen.findByText("failed: tofu apply failed")).toBeTruthy();
    });

    it("shows the control plane's refusal", async () => {
      stubFetch((call) =>
        call.method === "POST"
          ? json(
              {
                error: {
                  code: "trial_refused",
                  message: "a trial of template docker is already running",
                },
              },
              409,
            )
          : json([]),
      );
      renderTemplates([template("docker")]);

      press("Try it");

      expect((await screen.findByRole("alert")).textContent).toBe(
        "Try docker failed: a trial of template docker is already running",
      );
    });

    it("is for an administrator only", () => {
      stubFetch(() => json([]));
      renderTemplates([template("docker")], { account: memberAccount });

      expect(screen.queryByRole("button", { name: "Try it" })).toBeNull();
    });
  });
});
