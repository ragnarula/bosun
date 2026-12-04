// @vitest-environment happy-dom
import { cleanup, render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it } from "vitest";
import type { TreeDecisions } from "../api/types";
import { decision, keptMoves, noDecisions } from "../testing/fixtures";
import { DecisionsLink } from "./DecisionsLink";

function renderLink(decisions: TreeDecisions) {
  return render(
    <MemoryRouter>
      <DecisionsLink rootId="root" decisions={decisions} />
    </MemoryRouter>,
  );
}

afterEach(cleanup);

describe("DecisionsLink", () => {
  it("links to the decisions, naming those that need the reader and the settled ones", () => {
    renderLink({
      decisions: [decision(3), decision(2), decision(1, keptMoves)],
      need_you: 2,
      settled: 1,
      made_alone: 3,
    });

    const link = screen.getByRole("link");
    expect(link.getAttribute("href")).toBe("/work/s/root/decisions");
    expect(link.textContent).toBe(
      "2 decisions need you · 1 settled All decisions ›",
    );
  });

  it("says one decision needs the reader in the singular, and leaves out no settled ones", () => {
    renderLink({
      decisions: [decision(1)],
      need_you: 1,
      settled: 0,
      made_alone: 1,
    });

    expect(screen.getByRole("link").textContent).toBe(
      "1 decision needs you All decisions ›",
    );
  });

  it("counts the decisions without asking for the reader when none need them", () => {
    renderLink({
      decisions: [decision(2, keptMoves), decision(1, keptMoves)],
      need_you: 0,
      settled: 2,
      made_alone: 2,
    });

    expect(screen.getByRole("link").textContent).toBe(
      "2 decisions · all settled All decisions ›",
    );
  });

  it("shows nothing when the tree has no decisions", () => {
    const { container } = renderLink(noDecisions);

    expect(container.textContent).toBe("");
  });
});
