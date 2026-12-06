import { describe, expect, it } from "vitest";
import { memoryPlatform } from "../testing/fixtures";
import { loadChoices, saveChoices, type StartChoices } from "./startChoices";

function stored(value: string) {
  const { storage } = memoryPlatform();
  storage.set("start.choices.team-1", value);
  return loadChoices(storage, "team-1");
}

describe("loadChoices", () => {
  it("reads back what it saved", () => {
    const { storage } = memoryPlatform();
    const choices: StartChoices = {
      machine: { kind: "node", name: "dock-02" },
      persona: "coder",
      mcp: ["github"],
      source: { kind: "repo", url: "https://x.test/a.git", ref: "main" },
      recent: [{ kind: "folder", node: "dock-02", path: "/srv/a" }],
    };
    saveChoices(storage, "team-1", choices);

    expect(loadChoices(storage, "team-1")).toEqual(choices);
  });

  it("keeps each team's choices apart", () => {
    const { storage } = memoryPlatform();
    saveChoices(storage, "team-1", {
      machine: { kind: "node", name: "dock-02" },
      mcp: [],
      recent: [],
    });

    expect(loadChoices(storage, "team-2")).toEqual({ mcp: [], recent: [] });
  });

  it("reads back any free machine", () => {
    const { storage } = memoryPlatform();
    saveChoices(storage, "team-1", {
      machine: { kind: "any" },
      mcp: [],
      recent: [],
    });

    expect(loadChoices(storage, "team-1").machine).toEqual({ kind: "any" });
  });

  it("starts empty with nothing stored or a value that is not JSON", () => {
    expect(loadChoices(memoryPlatform().storage, "team-1")).toEqual({
      mcp: [],
      recent: [],
    });
    expect(stored("{cut short")).toEqual({ mcp: [], recent: [] });
    expect(stored("null")).toEqual({ mcp: [], recent: [] });
    expect(stored("[1, 2]")).toEqual({ mcp: [], recent: [] });
  });

  it("keeps the valid parts of a malformed value and drops the rest", () => {
    const choices = stored(
      JSON.stringify({
        machine: 7,
        persona: "coder",
        mcp: ["github", 3, null],
        source: { kind: "repo", url: 5 },
        recent: [
          { kind: "folder", node: "dock-02", path: "/srv/a" },
          { kind: "folder", node: "dock-02" },
          { kind: "repo", url: "https://x.test/a.git", ref: false },
          { kind: "tape", url: "x" },
          "https://x.test/b.git",
          { kind: "repo", url: "https://x.test/b.git" },
        ],
      }),
    );

    expect(choices).toEqual({
      persona: "coder",
      mcp: ["github"],
      recent: [
        { kind: "folder", node: "dock-02", path: "/srv/a" },
        { kind: "repo", url: "https://x.test/b.git" },
      ],
    });
  });

  it("drops a machine that is not any or a named machine", () => {
    for (const machine of ["dock-02", { kind: "node" }, { kind: "some" }]) {
      expect(stored(JSON.stringify({ machine })).machine).toBeUndefined();
    }
  });
});
