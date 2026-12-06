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
import type { ConnectionInfo } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import { memberAccount, testAccount, testPlatform } from "../testing/fixtures";
import { Connections } from "./Connections";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function connection(
  name: string,
  fields: Partial<ConnectionInfo> = {},
): ConnectionInfo {
  return {
    name,
    kind: "openai",
    base_url: "https://llm.example.com/v1",
    label: "GPU box",
    created_at_secs: 0,
    created_by: "user-1",
    updated_at_secs: 0,
    used_by: [],
    ...fields,
  };
}

function renderConnections(
  connections: ConnectionInfo[],
  {
    platform = testPlatform,
    account = testAccount,
  }: { platform?: Platform; account?: Account } = {},
) {
  const reload = vi.fn();
  render(
    <PlatformContext value={platform}>
      <AccountContext value={account}>
        <Connections connections={connections} reload={reload} />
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

function saveButton(name = "Save") {
  return screen.getByRole<HTMLButtonElement>("button", { name });
}

const noContent = () => new Response(null, { status: 204 });

describe("Connections", () => {
  it("lists each connection with its kind, host, label, last use and the models that use it", () => {
    const usedAt = Math.floor(Date.now() / 1000) - 2 * 60 * 60;
    renderConnections([
      connection("anthropic-work", {
        kind: "anthropic",
        base_url: "",
        label: "",
      }),
      connection("gpu", { last_used_at_secs: usedAt, used_by: ["flash"] }),
    ]);

    const rows = screen.getAllByRole("listitem").map((row) => row.textContent);
    expect(rows).toEqual([
      "anthropic-workanthropic · public API · not used yet⋯",
      "gpuopenai · llm.example.com · GPU box · last used 2 h 0 min agoUsed by flash⋯",
    ]);
  });

  it("adds a connection with a write-only key and reloads", async () => {
    const calls = stubFetch((call) =>
      call.method === "PUT" ? json(connection("gpu")) : undefined,
    );
    const reload = renderConnections([]);

    press("Add connection");
    expect(saveButton("Add").disabled).toBe(true);
    type("Name", "gpu");
    press("openai");
    type("Base URL (optional)", "https://llm.example.com/v1");
    type("Label (optional)", "GPU box");
    expect(screen.getByLabelText("Key").getAttribute("type")).toBe("password");
    expect(saveButton("Add").disabled).toBe(true);
    type("Key", "sk-value");
    press("Add");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/connections/gpu",
        body: {
          kind: "openai",
          base_url: "https://llm.example.com/v1",
          label: "GPU box",
          key: "sk-value",
        },
      },
    ]);
    expect(screen.queryByRole("form", { name: "Add a connection" })).toBeNull();
  });

  it("shows why the control plane refused a base URL", async () => {
    stubFetch(() =>
      json(
        {
          error: {
            code: "model_url_refused",
            message: "the base URL's host resolves to a private address",
          },
        },
        400,
      ),
    );
    renderConnections([]);

    press("Add connection");
    type("Name", "gpu");
    type("Base URL (optional)", "https://10.0.0.5/v1");
    type("Key", "sk-value");
    press("Add");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Add gpu failed: the base URL's host resolves to a private address",
    );
    expect(screen.getByRole("form", { name: "Add a connection" })).toBeTruthy();
  });

  it("changes a connection without its key, which keeps the stored key", async () => {
    const calls = stubFetch(() => json(connection("gpu")));
    const reload = renderConnections([connection("gpu")]);

    press("More for gpu");
    press("Change");
    const form = screen.getByRole("form", { name: "Change gpu" });
    expect(
      within(form).getByText("Leave the key empty to keep it."),
    ).toBeTruthy();
    type("Label (optional)", "Rack 2");
    type("Key", "  ");
    press("Save");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/connections/gpu",
        body: {
          kind: "openai",
          base_url: "https://llm.example.com/v1",
          label: "Rack 2",
        },
      },
    ]);
  });

  it("asks for the key again when the base URL or the kind changes", async () => {
    const calls = stubFetch(() => json(connection("gpu")));
    renderConnections([connection("gpu")]);

    press("More for gpu");
    press("Change");
    type("Base URL (optional)", "https://other.example.com/v1");

    expect(
      screen.getByText("A new kind or base URL needs the key again."),
    ).toBeTruthy();
    expect(saveButton().disabled).toBe(true);
    type("Base URL (optional)", "https://llm.example.com/v1");
    press("anthropic");
    expect(saveButton().disabled).toBe(true);
    type("Key", "sk-new");
    expect(saveButton().disabled).toBe(false);
    press("Save");

    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]?.body).toEqual({
      kind: "anthropic",
      base_url: "https://llm.example.com/v1",
      label: "GPU box",
      key: "sk-new",
    });
  });

  it("names the models that use a connection instead of removing it", () => {
    const calls = stubFetch(noContent);
    renderConnections([connection("gpu", { used_by: ["flash", "opus"] })]);

    press("More for gpu");
    press("Remove");

    expect(screen.getByRole("alert").textContent).toBe(
      "Remove gpu failed: models flash and opus use it. Change them first.",
    );
    expect(calls).toEqual([]);
  });

  it("drops the refusal once the list changes", () => {
    stubFetch(noContent);
    const inUse = connection("gpu", { used_by: ["flash"] });
    const view = (connections: ConnectionInfo[]) => (
      <PlatformContext value={testPlatform}>
        <AccountContext value={testAccount}>
          <Connections connections={connections} reload={() => {}} />
        </AccountContext>
      </PlatformContext>
    );
    const { rerender } = render(view([inUse]));

    press("More for gpu");
    press("Remove");
    expect(screen.getByRole("alert")).toBeTruthy();
    rerender(view([{ ...inUse, used_by: [] }]));

    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("returns the focus to the row's actions when the change form closes", async () => {
    stubFetch(() => json(connection("gpu")));
    renderConnections([connection("gpu")]);

    press("More for gpu");
    press("Change");
    const form = screen.getByRole("form", { name: "Change gpu" });
    expect(form.contains(document.activeElement)).toBe(true);
    press("Save");

    await waitFor(() =>
      expect(document.activeElement).toBe(
        screen.getByRole("button", { name: "More for gpu" }),
      ),
    );
  });

  it("removes a connection once the reader confirms", async () => {
    const calls = stubFetch(noContent);
    const confirm = vi.fn(() => true);
    const reload = renderConnections([connection("gpu")], {
      platform: { ...testPlatform, confirm },
    });

    press("More for gpu");
    press("Remove");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith("Remove connection gpu?");
    expect(calls).toEqual([{ method: "DELETE", path: "/connections/gpu" }]);
  });

  it("shows a member who is not an administrator no controls", () => {
    renderConnections([connection("gpu")], { account: memberAccount });

    expect(screen.queryByRole("button")).toBeNull();
    expect(
      screen.getByText(/Only a team administrator can change them/),
    ).toBeTruthy();
  });
});
