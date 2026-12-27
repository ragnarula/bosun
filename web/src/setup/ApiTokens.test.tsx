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
import type { ApiTokenSummary, NewApiToken } from "../api/types";
import { PlatformContext } from "../platform/context";
import type { Platform } from "../platform/platform";
import { json, stubFetch } from "../testing/fakeFetch";
import { testAccount, testPlatform } from "../testing/fixtures";
import { ApiTokens } from "./ApiTokens";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const DAY_SECS = 24 * 60 * 60;
const nowSecs = () => Math.floor(Date.now() / 1000);

function token(
  name: string,
  fields: Partial<ApiTokenSummary> = {},
): ApiTokenSummary {
  return {
    id: `id-${name}`,
    name,
    user_id: "user-1",
    mine: true,
    created_at_secs: nowSecs(),
    expires_at_secs: nowSecs() + 30 * DAY_SECS,
    ...fields,
  };
}

function renderTokens(
  tokens: ApiTokenSummary[],
  platform: Platform = testPlatform,
  reload = vi.fn(),
) {
  render(
    <PlatformContext value={platform}>
      <AccountContext value={testAccount}>
        <ApiTokens tokens={tokens} reload={reload} />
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

describe("ApiTokens", () => {
  it("lists each token with its use, its expiry and, for another user's, whose it is", () => {
    renderTokens([
      token("CI", { last_used_at_secs: nowSecs() - 3 * 60 * 60 }),
      token("deploy", { mine: false, user_id: "user-2" }),
      token("old", { expires_at_secs: nowSecs() - 10 }),
    ]);

    const rows = screen.getAllByRole("listitem").map((row) => row.textContent);
    expect(rows).toEqual([
      "CIUsed 3 h ago · Expires in 30 days⋯",
      "deployuser-2Not used yet · Expires in 30 days⋯",
      "oldNot used yet · Expired⋯",
    ]);
  });

  it("says when there are no tokens", () => {
    renderTokens([]);
    expect(screen.getByText("No tokens yet")).toBeTruthy();
  });

  it("makes a token, shows it once and reloads", async () => {
    const made: NewApiToken = { ...token("CI"), token: "bosun_SECRET" };
    const calls = stubFetch((call) =>
      call.method === "POST" ? json(made, 201) : undefined,
    );
    const reload = renderTokens([]);

    press("Make token");
    type("Name", " CI ");
    type("Days valid", "30");
    press("Make");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(calls).toEqual([
      { method: "POST", path: "/api-tokens", body: { name: "CI", days: 30 } },
    ]);
    const region = await screen.findByRole("region", { name: "New token" });
    expect(region.textContent).toContain("bosun_SECRET");
    expect(screen.queryByRole("form", { name: "Make a token" })).toBeNull();

    press("Done");
    expect(screen.queryByText("bosun_SECRET")).toBeNull();
  });

  it("makes nothing until the name and the days are valid", () => {
    renderTokens([]);

    press("Make token");
    const make = () =>
      screen.getByRole<HTMLButtonElement>("button", { name: "Make" });
    expect(make().disabled).toBe(true);
    type("Name", "CI");
    expect(make().disabled).toBe(false);
    for (const days of ["0", "366", "1.5", ""]) {
      type("Days valid", days);
      expect(make().disabled).toBe(true);
    }
    type("Days valid", "365");
    expect(make().disabled).toBe(false);
  });

  it("deletes a token after the reader confirms", async () => {
    const calls = stubFetch((call) =>
      call.method === "DELETE"
        ? new Response(null, { status: 204 })
        : undefined,
    );
    const confirm = vi.fn(() => true);
    const reload = renderTokens([token("CI")], { ...testPlatform, confirm });

    press("More for CI");
    press("Delete");

    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith(
      "Delete token CI? Programs that use it stop working.",
    );
    expect(calls).toEqual([{ method: "DELETE", path: "/api-tokens/id-CI" }]);
  });
});
