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
import type { ConnectionInfo, ProviderKeys, TeamModelSlot } from "../api/types";
import { PlatformContext } from "../platform/context";
import { json, stubFetch } from "../testing/fakeFetch";
import { memberAccount, testAccount, testPlatform } from "../testing/fixtures";
import { Models } from "./Models";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const anthropicDefault = {
  provider: "anthropic",
  name: "claude-sonnet",
  base_url: null,
};

function slot(name: string, fields: Partial<TeamModelSlot>): TeamModelSlot {
  return {
    slot: name,
    description: `the ${name} model`,
    default: anthropicDefault,
    team_model: null,
    state: "default",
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
const onDefault = slot("opus", {
  default: {
    provider: "openai",
    name: "gpt-5",
    base_url: "https://proxy.example.com/v1",
  },
});
const withoutKey = slot("sonnet", { state: "default_without_key" });
const notSetUp = slot("local", { default: null, state: "not_set_up" });

const noKeys: ProviderKeys = { providers: ["anthropic", "openai"], keys: [] };

function renderModels(
  slots: TeamModelSlot[],
  {
    connections = [gpu],
    keys = noKeys,
    account = testAccount,
  }: {
    connections?: ConnectionInfo[];
    keys?: ProviderKeys;
    account?: Account;
  } = {},
) {
  const reload = vi.fn();
  render(
    <PlatformContext value={testPlatform}>
      <AccountContext value={account}>
        <Models
          slots={slots}
          connections={connections}
          keys={keys}
          reload={reload}
        />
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
      "flashthe flash modelqwen3 via gpu · team connectionChange",
    );
  });

  it("shows a slot on its default with the default's model and host", () => {
    renderModels([onDefault]);

    expect(row("opus").textContent).toBe(
      "opusthe opus modelgpt-5 at proxy.example.com · defaultChange",
    );
  });

  it("says a slot whose default has no key cannot run, and opens the key's form", () => {
    renderModels([withoutKey]);

    const sonnet = row("sonnet");
    expect(within(sonnet).getByText(/^Cannot run/).textContent).toBe(
      "Cannot run: the team has no anthropic key.",
    );
    fireEvent.click(
      within(sonnet).getByRole("button", { name: "Add anthropic key" }),
    );

    const form = screen.getByRole("form", { name: "Key for anthropic" });
    expect(
      within(screen.getByRole("list", { name: "Keys for the defaults" }))
        .getAllByRole("listitem")
        .some((each) => each.contains(form)),
    ).toBe(true);
  });

  it("names a default with no base URL by its provider's public API", () => {
    renderModels([slot("sonnet", {})]);

    expect(row("sonnet").textContent).toContain(
      "claude-sonnet at anthropic public API · default",
    );
  });

  it("removes the mapping of a slot with no default, which then cannot run", async () => {
    const calls = stubFetch(() => new Response(null, { status: 204 }));
    const reload = renderModels([
      slot("local", {
        default: null,
        state: "team_model",
        team_model: { connection: "gpu", model_name: "qwen3" },
      }),
    ]);

    press("Change");
    expect(
      screen.getByText(
        "Without the mapping, local has no default and does not run.",
      ),
    ).toBeTruthy();
    press("Remove the mapping");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([{ method: "DELETE", path: "/models/local" }]);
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

  it("says a slot with no default and no team model cannot run, and offers a connection", () => {
    renderModels([notSetUp]);

    const local = row("local");
    expect(within(local).getByText(/^Cannot run/).textContent).toBe(
      "Cannot run: it has no default. Choose a connection for it.",
    );
    fireEvent.click(within(local).getByRole("button", { name: "Change" }));

    const form = screen.getByRole("form", { name: "Model local" });
    expect(
      within(form).queryByRole("button", { name: "Use the default" }),
    ).toBeNull();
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
      screen.getByText("Add a connection under Connections first."),
    ).toBeTruthy();
    expect(
      screen.getByRole<HTMLButtonElement>("button", { name: "Save" }).disabled,
    ).toBe(true);
  });

  it("maps a slot to a connection with its prices", async () => {
    const calls = stubFetch(() => json(mapped));
    const reload = renderModels([onDefault]);

    press("Change");
    press("Use a connection");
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
        path: "/models/opus",
        body: {
          connection: "gpu",
          model_name: "qwen3",
          price_input_per_mtok: 0.5,
          price_output_per_mtok: 1.5,
          max_output_tokens: 8000,
        },
      },
    ]);
    expect(screen.queryByRole("form", { name: "Model opus" })).toBeNull();
  });

  it("says the cost will be unknown without both prices", async () => {
    const calls = stubFetch(() => json(mapped));
    renderModels([onDefault]);

    press("Change");
    press("Use a connection");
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

  it("keeps a team model's values in its form, and goes back to the default", async () => {
    const calls = stubFetch(() => new Response(null, { status: 204 }));
    const reload = renderModels([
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
    press("Use the default");
    press("Save");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([{ method: "DELETE", path: "/models/flash" }]);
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
    renderModels([onDefault]);

    press("Change");
    press("Use a connection");
    type("Model name", "qwen3");
    press("Save");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Change opus failed: connection gpu was not found",
    );
  });

  it("shows a member who is not an administrator every slot without controls", () => {
    renderModels([mapped, onDefault, withoutKey, notSetUp], {
      account: memberAccount,
    });

    expect(screen.queryByRole("button")).toBeNull();
    expect(row("sonnet").textContent).toContain(
      "Cannot run: the team has no anthropic key.",
    );
    expect(row("local").textContent).toContain(
      "Cannot run: it has no default. Ask a team administrator to choose a connection.",
    );
    expect(
      screen.getByText(/Only a team administrator can change them/),
    ).toBeTruthy();
  });
});
