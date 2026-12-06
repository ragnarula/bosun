// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SecretInfo } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import { testAccount, testPlatform } from "../testing/fixtures";
import { Secrets } from "./Secrets";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function secret(name: string, fields: Partial<SecretInfo> = {}): SecretInfo {
  return {
    name,
    created_at_secs: 0,
    updated_at_secs: 0,
    uses: 0,
    ...fields,
  };
}

function renderSecrets(
  secrets: SecretInfo[],
  platform: Platform = testPlatform,
  reload = vi.fn(),
) {
  render(
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <Secrets secrets={secrets} reload={reload} />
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

const noContent = () => new Response(null, { status: 204 });

describe("Secrets", () => {
  it("lists each secret with how often and when it was used", () => {
    const usedAt = Math.floor(Date.now() / 1000) - 2 * 60 * 60;
    renderSecrets([
      secret("CRATES_IO_TOKEN"),
      secret("GITHUB_TOKEN", { uses: 14, last_used_at_secs: usedAt }),
    ]);

    const rows = screen.getAllByRole("listitem").map((row) => row.textContent);
    expect(rows).toEqual([
      "CRATES_IO_TOKENNot used yet⋯",
      "GITHUB_TOKENUsed 14 times · last 2 h 0 min ago⋯",
    ]);
  });

  it("adds a secret by name and reloads", async () => {
    const calls = stubFetch((call) =>
      call.method === "PUT" ? json(secret("GITHUB_TOKEN")) : undefined,
    );
    const reload = renderSecrets([]);

    press("Add secret");
    type("Name", "github_token");
    expect(screen.getByLabelText<HTMLInputElement>("Name").value).toBe(
      "GITHUB_TOKEN",
    );
    expect(screen.getByLabelText("Value").getAttribute("type")).toBe(
      "password",
    );
    type("Value", "ghp_value123");
    press("Add");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/secrets/GITHUB_TOKEN",
        body: { value: "ghp_value123" },
      },
    ]);
    expect(screen.queryByRole("form", { name: "Add a secret" })).toBeNull();
  });

  it("adds nothing until the name and the value are valid", () => {
    renderSecrets([]);

    press("Add secret");
    const add = () =>
      screen.getByRole<HTMLButtonElement>("button", { name: "Add" });
    type("Name", "1TOKEN");
    type("Value", "ghp_value123");
    expect(add().disabled).toBe(true);
    type("Name", "TOKEN");
    type("Value", "short");
    expect(add().disabled).toBe(true);
    type("Value", "long enough");
    expect(add().disabled).toBe(false);
  });

  it("replaces a secret's value", async () => {
    const calls = stubFetch(() => json(secret("GITHUB_TOKEN")));
    const reload = renderSecrets([secret("GITHUB_TOKEN")]);

    press("More for GITHUB_TOKEN");
    press("Replace value");
    expect(screen.getByLabelText("New value").getAttribute("type")).toBe(
      "password",
    );
    type("New value", "ghp_new_value");
    press("Save");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      {
        method: "PUT",
        path: "/secrets/GITHUB_TOKEN",
        body: { value: "ghp_new_value" },
      },
    ]);
    expect(
      screen.queryByRole("form", { name: "Replace GITHUB_TOKEN" }),
    ).toBeNull();
  });

  it("removes a secret once the reader confirms", async () => {
    const calls = stubFetch(noContent);
    const confirm = vi.fn(() => true);
    const reload = renderSecrets([secret("GITHUB_TOKEN")], {
      ...testPlatform,
      confirm,
    });

    press("More for GITHUB_TOKEN");
    press("Remove");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith("Remove secret GITHUB_TOKEN?");
    expect(calls).toEqual([
      { method: "DELETE", path: "/secrets/GITHUB_TOKEN" },
    ]);
  });

  it("removes nothing when the reader does not confirm", () => {
    const calls = stubFetch(noContent);
    renderSecrets([secret("GITHUB_TOKEN")], {
      ...testPlatform,
      confirm: () => false,
    });

    press("More for GITHUB_TOKEN");
    press("Remove");

    expect(calls).toEqual([]);
  });

  it("shows the server's message when a save fails", async () => {
    stubFetch(() =>
      json(
        {
          error: {
            code: "secret_value_invalid",
            message: "a secret value is at least 8 characters",
          },
        },
        400,
      ),
    );
    renderSecrets([]);

    press("Add secret");
    type("Name", "TOKEN");
    type("Value", "12345678");
    press("Add");

    expect((await screen.findByRole("alert")).textContent).toBe(
      "Add TOKEN failed: a secret value is at least 8 characters",
    );
  });
});
