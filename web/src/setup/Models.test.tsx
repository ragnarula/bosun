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
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ConnectionInfo, TeamModelSlot } from "../api/types";
import { PlatformContext } from "../platform/context";
import { json, stubFetch } from "../testing/fakeFetch";
import { memberAccount, testAccount, testPlatform } from "../testing/fixtures";
import { Models } from "./Models";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function slot(name: string, fields: Partial<TeamModelSlot>): TeamModelSlot {
  return {
    slot: name,
    description: `the ${name} model`,
    team_model: null,
    state: "not_set_up",
    ...fields,
  };
}

const gpu: ConnectionInfo = {
  name: "gpu",
  kind: "openai",
  base_url: "https://llm.example.com/v1",
  label: "",
  created_at_secs: 0,
  created_by: "user-1",
  updated_at_secs: 0,
  used_by: [],
};

const mapped = slot("flash", {
  state: "team_model",
  team_model: { connection: "gpu", model_name: "qwen3" },
});
const notSetUp = slot("local", {});

function renderModels(
  slots: TeamModelSlot[],
  {
    connections = [gpu],
    account = testAccount,
  }: {
    connections?: ConnectionInfo[];
    account?: Account;
  } = {},
) {
  const reload = vi.fn();
  render(
    <PlatformContext value={testPlatform}>
      <AccountContext value={account}>
        <MemoryRouter>
          <Models slots={slots} connections={connections} reload={reload} />
        </MemoryRouter>
      </AccountContext>
    </PlatformContext>,
  );
  return reload;
}

function row(name: string): HTMLElement {
  const found = within(screen.getByRole("list", { name: "Models" }))
    .getByText(name, { selector: "b" })
    .closest("li");
  if (found === null) throw new Error(`no row for ${name}`);
  return found;
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

function type(label: string, value: string) {
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
}

describe("Models", () => {
  it("shows a slot mapped to a team model with its connection and model name", () => {
    renderModels([mapped]);

    expect(row("flash").textContent).toBe(
      "flashthe flash modelqwen3 via gpuChange",
    );
  });

  it("removes the mapping of a slot, which then cannot run", async () => {
    const calls = stubFetch(() => new Response(null, { status: 204 }));
    const reload = renderModels([mapped]);

    press("Change");
    expect(
      screen.getByText("Without the mapping, flash does not run."),
    ).toBeTruthy();
    press("Remove the mapping");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([{ method: "DELETE", path: "/models/flash" }]);
  });

  it("focuses the form's first field when it opens, and the Change button when it closes", async () => {
    stubFetch(() => json(mapped));
    renderModels([mapped]);

    press("Change");
    const form = screen.getByRole("form", { name: "Model flash" });
    expect(form.contains(document.activeElement)).toBe(true);
    press("Save");

    await waitFor(() =>
      expect(screen.queryByRole("form", { name: "Model flash" })).toBeNull(),
    );
    await waitFor(() =>
      expect(document.activeElement).toBe(
        screen.getByRole("button", { name: "Change" }),
      ),
    );
  });

  it("says a slot with no team model cannot run, and offers a connection", () => {
    renderModels([notSetUp]);

    const local = row("local");
    expect(within(local).getByText(/^Cannot run/).textContent).toBe(
      "Cannot run: it has no connection. Choose a connection for it.",
    );
    fireEvent.click(within(local).getByRole("button", { name: "Change" }));

    const form = screen.getByRole("form", { name: "Model local" });
    expect(
      within(within(form).getByRole("group", { name: "Connection" }))
        .getByRole("button", { name: "gpu" })
        .getAttribute("aria-pressed"),
    ).toBe("true");
  });

  it("asks for a connection first when the team has none", () => {
    renderModels([notSetUp], { connections: [] });

    press("Change");

    expect(
      screen
        .getByRole("link", { name: "Open Setup, Connections" })
        .getAttribute("href"),
    ).toBe("/t/team-1/setup#setup-connections");
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Save" }).disabled,
    ).toBe(true);
  });

  it("maps a slot to a connection with its prices", async () => {
    const calls = stubFetch(() => json(mapped));
    const reload = renderModels([notSetUp]);

    press("Change");
    type("Model name", "qwen3");
    type("Input price, $ per million tokens (optional)", "0.5");
    type("Output price, $ per million tokens (optional)", "1.5");
    expect(screen.queryByText(/shows as unknown/)).toBeNull();
    type("Output token budget (optional)", "8000");
    press("Save");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/models/local",
        body: {
          connection: "gpu",
          model_name: "qwen3",
          price_input_per_mtok: 0.5,
          price_output_per_mtok: 1.5,
          max_output_tokens: 8000,
        },
      },
    ]);
    expect(screen.queryByRole("form", { name: "Model local" })).toBeNull();
  });

  it("sends the reasoning effort chosen for an OpenAI connection", async () => {
    const calls = stubFetch(() => json(mapped));
    const reload = renderModels([notSetUp]);

    press("Change");
    type("Model name", "deepseek-flash");
    const effort = screen.getByRole("group", { name: "Reasoning effort" });
    expect(
      within(effort)
        .getByRole("button", { name: "Default" })
        .getAttribute("aria-pressed"),
    ).toBe("true");
    fireEvent.click(within(effort).getByRole("button", { name: "Max" }));
    press("Save");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/models/local",
        body: {
          connection: "gpu",
          model_name: "deepseek-flash",
          reasoning_effort: "max",
        },
      },
    ]);
  });

  it("opens with the stored reasoning effort pressed", () => {
    renderModels([
      slot("flash", {
        state: "team_model",
        team_model: {
          connection: "gpu",
          model_name: "deepseek-flash",
          reasoning_effort: "low",
        },
      }),
    ]);

    press("Change");
    const effort = screen.getByRole("group", { name: "Reasoning effort" });
    expect(
      within(effort)
        .getByRole("button", { name: "Low" })
        .getAttribute("aria-pressed"),
    ).toBe("true");
  });

  it("offers no reasoning effort on an Anthropic connection", () => {
    renderModels([notSetUp], {
      connections: [{ ...gpu, name: "claude", kind: "anthropic" }],
    });

    press("Change");
    expect(
      screen.queryByRole("group", { name: "Reasoning effort" }),
    ).toBeNull();
  });

  it("says the cost will be unknown without both prices", async () => {
    const calls = stubFetch(() => json(mapped));
    renderModels([notSetUp]);

    press("Change");
    type("Model name", "qwen3");
    expect(
      screen.getByText(
        "Without both prices, the cost of these calls shows as unknown.",
      ),
    ).toBeTruthy();
    type("Input price, $ per million tokens (optional)", "0.5");
    expect(screen.getByText(/shows as unknown/)).toBeTruthy();
    type("Input price, $ per million tokens (optional)", "");
    press("Save");

    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]?.body).toEqual({ connection: "gpu", model_name: "qwen3" });
  });

  it("keeps a team model's values in its form", () => {
    renderModels([
      slot("flash", {
        state: "team_model",
        team_model: {
          connection: "gpu",
          model_name: "qwen3",
          price_input_per_mtok: 0.5,
          price_output_per_mtok: 1.5,
        },
      }),
    ]);

    press("Change");
    expect(screen.getByLabelText<HTMLInputElement>("Model name").value).toBe(
      "qwen3",
    );
    expect(
      screen.getByLabelText<HTMLInputElement>(
        "Input price, $ per million tokens (optional)",
      ).value,
    ).toBe("0.5");
  });

  it("shows the server's message when a change fails", async () => {
    stubFetch(() =>
      json(
        {
          error: {
            code: "connection_not_found",
            message: "connection gpu was not found",
          },
        },
        404,
      ),
    );
    renderModels([notSetUp]);

    press("Change");
    type("Model name", "qwen3");
    press("Save");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Change local failed: connection gpu was not found",
    );
  });

  it("shows a member who is not an administrator every slot without controls", () => {
    renderModels([mapped, notSetUp], {
      account: memberAccount,
    });

    expect(screen.queryByRole("button")).toBeNull();
    expect(row("local").textContent).toContain(
      "Cannot run: it has no connection. Ask a team administrator to choose a connection.",
    );
    expect(
      screen.getByText(/Only a team administrator can change them/),
    ).toBeTruthy();
  });
});
