import { describe, expect, it } from "vitest";
import type { SessionChanges } from "../api/types";
import { changesDetail, fileNote, pullRequestDefaults } from "./edits";

function commit(subject: string, pushed: boolean) {
  return { sha: subject, subject, author: "Ann", time_secs: 1, pushed };
}

const changes: SessionChanges = {
  branch: "fix/heartbeat",
  main_ref: "origin/main",
  base: "fork_point",
  has_origin: true,
  added: 212,
  removed: 48,
  files: [],
  commits: [
    commit("Config for max misses", false),
    commit("Retry in the sender", true),
    commit("Add a backoff type", true),
  ],
  not_pushed: 1,
  uncommitted: 1,
  can_push: true,
  read_at_ms: 0,
};

describe("edits", () => {
  it("names the commits, those not pushed and the files not committed", () => {
    expect(changesDetail(changes)).toBe(
      "3 commits, 1 not pushed · 1 file not committed",
    );
    expect(changesDetail({ ...changes, not_pushed: 0, uncommitted: 0 })).toBe(
      "3 commits",
    );
    expect(changesDetail({ ...changes, commits: [], uncommitted: 2 })).toBe(
      "2 files not committed",
    );
  });

  it("marks a file not committed before new or deleted", () => {
    const file = {
      path: "a.rs",
      op: "created" as const,
      added: 1,
      removed: 0,
      uncommitted: false,
    };
    expect(fileNote(file)).toBe("new");
    expect(fileNote({ ...file, uncommitted: true })).toBe("not committed");
    expect(fileNote({ ...file, op: "edited" })).toBe(undefined);
  });

  it("starts a pull request from the lead's summary and the commits, oldest first", () => {
    expect(pullRequestDefaults("Add retry with backoff", changes)).toEqual({
      title: "Add retry with backoff",
      body: "- Add a backoff type\n- Retry in the sender\n- Config for max misses",
    });
    expect(pullRequestDefaults(undefined, changes).title).toBe(
      "Config for max misses",
    );
  });
});
