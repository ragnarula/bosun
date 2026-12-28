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
    const choices: StartChoices = { persona: "coder", mcp: ["github"] };
    saveChoices(storage, "team-1", choices);

    expect(loadChoices(storage, "team-1")).toEqual(choices);
  });

  it("keeps each team's choices apart", () => {
    const { storage } = memoryPlatform();
    saveChoices(storage, "team-1", { persona: "coder", mcp: ["github"] });

    expect(loadChoices(storage, "team-2")).toEqual({ mcp: [] });
  });

  it("starts empty with nothing stored or a value that is not JSON", () => {
    expect(loadChoices(memoryPlatform().storage, "team-1")).toEqual({
      mcp: [],
    });
    expect(stored("{cut short")).toEqual({ mcp: [] });
    expect(stored("null")).toEqual({ mcp: [] });
    expect(stored("[1, 2]")).toEqual({ mcp: [] });
  });

  it("keeps the valid parts of a malformed value and drops the rest", () => {
    const choices = stored(
      JSON.stringify({
        persona: 4,
        mcp: ["github", 3, null],
        machine: { kind: "node", name: "dock-02" },
        source: { kind: "repo", url: "https://x.test/a.git" },
        recent: [{ kind: "repo", url: "https://x.test/b.git" }],
      }),
    );

    expect(choices).toEqual({ mcp: ["github"] });
  });
});
