// @vitest-environment happy-dom
import { AccountContext } from "../account/account";
import { cleanup, render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it } from "vitest";
import type { TreeCard } from "../api/types";
import { testAccount, member, tree } from "../testing/fixtures";
import { TabBar } from "./TabBar";

afterEach(cleanup);

function renderTabBar(trees: TreeCard[]) {
  render(
    <AccountContext value={testAccount}>
      <MemoryRouter>
        <TabBar trees={trees} />
      </MemoryRouter>
    </AccountContext>,
  );
}

const asking = member("asking", {
  status: { caption: "asks you", state: "needs_you", word: "needs you" },
});

describe("TabBar", () => {
  it("counts the trees that need the reader on Work", () => {
    renderTabBar([
      tree(asking),
      tree(member("other-asking", { status: asking.status })),
      tree(member("busy")),
    ]);

    expect(screen.getByRole("link", { name: /Work/ }).textContent).toBe(
      "Work2 need you",
    );
  });

  it("shows no count when no tree needs the reader", () => {
    renderTabBar([tree(member("busy"))]);

    expect(screen.getByRole("link", { name: /Work/ }).textContent).toBe("Work");
  });
});
