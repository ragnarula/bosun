// @vitest-environment happy-dom
import { AccountContext, type Account } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ProviderKeyInfo, ProviderKeys } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import { testAccount, testPlatform } from "../testing/fixtures";
import { Keys } from "./Keys";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function key(
  provider: string,
  fields: Partial<ProviderKeyInfo> = {},
): ProviderKeyInfo {
  return {
    provider,
    label: "Team key",
    created_at_secs: 0,
    users: [],
    ...fields,
  };
}

function renderKeys(
  keys: ProviderKeys,
  {
    platform = testPlatform,
    account = testAccount,
  }: { platform?: Platform; account?: Account } = {},
) {
  const reload = vi.fn();
  render(
    <PlatformContext value={platform}>
      <AccountContext value={account}>
        <EditedKeys keys={keys} reload={reload} />
      </AccountContext>
    </PlatformContext>,
  );
  return reload;
}

function EditedKeys(props: { keys: ProviderKeys; reload: () => void }) {
  const [editing, setEditing] = useState<string>();
  return <Keys {...props} editing={editing} onEdit={setEditing} />;
}

function press(name: string | RegExp) {
  fireEvent.click(screen.getByRole("button", { name }));
}

function type(label: string, value: string) {
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
}

const noContent = () => new Response(null, { status: 204 });

describe("Keys", () => {
  it("lists each provider the models use with its key's label and last use", () => {
    const usedAt = Math.floor(Date.now() / 1000) - 2 * 60 * 60;
    renderKeys({
      providers: ["anthropic", "openai"],
      keys: [key("openai", { last_used_at_secs: usedAt })],
    });

    const rows = screen.getAllByRole("listitem").map((row) => row.textContent);
    expect(rows).toEqual([
      "anthropicNo keyAdd key",
      "openaiTeam key · last used 2 h 0 min ago⋯",
    ]);
  });

  it("lists a stored key whose provider no model uses, so it can be removed", () => {
    renderKeys({ providers: [], keys: [key("openai")] });

    expect(screen.getByRole("listitem").textContent).toBe(
      "openaiTeam key · not used yet⋯",
    );
  });

  it("adds a key with a password field and reloads", async () => {
    const calls = stubFetch((call) =>
      call.method === "PUT" ? json(key("openai")) : undefined,
    );
    const reload = renderKeys({ providers: ["openai"], keys: [] });

    press("Add key");
    expect(screen.getByLabelText("Key").getAttribute("type")).toBe("password");
    const save = () =>
      screen.getByRole<HTMLButtonElement>("button", { name: "Save" });
    expect(save().disabled).toBe(true);
    type("Label", "Team key");
    type("Key", "sk-value");
    press("Save");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/keys/openai",
        body: { label: "Team key", value: "sk-value" },
      },
    ]);
    expect(screen.queryByRole("form", { name: "Key for openai" })).toBeNull();
  });

  it("replaces a key, keeping its label", async () => {
    const calls = stubFetch(() => json(key("openai")));
    const reload = renderKeys({ providers: ["openai"], keys: [key("openai")] });

    press("More for openai");
    press("Replace key");
    expect(screen.getByLabelText<HTMLInputElement>("Label").value).toBe(
      "Team key",
    );
    type("Key", "sk-new-value");
    press("Save");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/keys/openai",
        body: { label: "Team key", value: "sk-new-value" },
      },
    ]);
  });

  it("closes the replace form when Replace key is pressed again", () => {
    renderKeys({ providers: ["openai"], keys: [key("openai")] });
    const form = () => screen.queryByRole("form", { name: "Key for openai" });

    press("More for openai");
    press("Replace key");
    expect(form()).not.toBeNull();
    press("More for openai");
    press("Replace key");

    expect(form()).toBeNull();
  });

  it("removes a key once the reader confirms", async () => {
    const calls = stubFetch(noContent);
    const confirm = vi.fn(() => true);
    const reload = renderKeys(
      { providers: ["openai"], keys: [key("openai")] },
      { platform: { ...testPlatform, confirm } },
    );

    press("More for openai");
    press("Remove");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith("Remove the openai key?");
    expect(calls).toEqual([{ method: "DELETE", path: "/keys/openai" }]);
  });

  it("removes nothing when the reader does not confirm", () => {
    const calls = stubFetch(noContent);
    renderKeys(
      { providers: ["openai"], keys: [key("openai")] },
      { platform: { ...testPlatform, confirm: () => false } },
    );

    press("More for openai");
    press("Remove");

    expect(calls).toEqual([]);
  });

  it("shows a member who is not an administrator no controls", () => {
    renderKeys(
      { providers: ["anthropic", "openai"], keys: [key("openai")] },
      {
        account: {
          ...testAccount,
          team: {
            id: "team-2",
            name: "Platform",
            personal: false,
            role: "member",
          },
        },
      },
    );

    expect(screen.queryByRole("button")).toBeNull();
    expect(
      screen.getAllByRole("listitem").map((row) => row.textContent),
    ).toEqual(["anthropicNo key", "openaiTeam key · not used yet"]);
  });

  it("shows the server's message when a save fails", async () => {
    stubFetch(() =>
      json(
        {
          error: {
            code: "provider_key_invalid",
            message: "a provider key is 1 to 4096 bytes long",
          },
        },
        400,
      ),
    );
    renderKeys({ providers: ["openai"], keys: [] });

    press("Add key");
    type("Key", "sk-value");
    press("Save");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Add openai key failed: a provider key is 1 to 4096 bytes long",
    );
  });
});
