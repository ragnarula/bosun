// @vitest-environment happy-dom
import { cleanup, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Agents } from "./Agents";

afterEach(cleanup);

describe("Agents", () => {
  it("shows each agent's name, description, model and permission", () => {
    render(
      <Agents
        personas={[
          {
            name: "coordinator",
            description: "Talks to you",
            model: "opus",
            permission: "read_write",
            default: true,
            state: "default",
          },
          {
            name: "reviewer",
            description: "Reads changes",
            model: "sonnet",
            permission: "read_only",
            default: false,
            state: "default",
          },
        ]}
      />,
    );

    const cards = within(screen.getByRole("list", { name: "Agents" }))
      .getAllByRole("listitem")
      .map((card) => card.textContent);
    expect(cards).toEqual([
      "CcoordinatorTalks to youopus · can edit · default",
      "RreviewerReads changessonnet · read only",
    ]);
    expect(screen.queryByRole("button")).toBeNull();
  });
});
