import type { ApiClient } from "../api/client";
import type {
  ChangedFile,
  EditMessageRequest,
  FileDiff,
  OpenPullRequestRequest,
  PullRequest,
  PushResult,
  SessionChanges,
} from "../api/types";
import { count } from "./threadBlocks";

/** The Edits view's routes for root session `id`. */
export function editsActions(api: ApiClient, id: string) {
  const path = `/sessions/${encodeURIComponent(id)}`;
  return {
    /** Reads the working copy now, or waits for the read already running. */
    refresh: () => api.get<SessionChanges>(`${path}/changes?refresh=true`),
    diff: (file: string) =>
      api.get<FileDiff>(
        `${path}/changes/diff?path=${encodeURIComponent(file)}`,
      ),
    chat: (file: string, content: string) =>
      api.post(`${path}/changes/messages`, {
        path: file,
        content,
      } satisfies EditMessageRequest),
    push: () => api.post<PushResult>(`${path}/push`),
    openPullRequest: (title: string, body: string) =>
      api.post<PullRequest>(`${path}/pull-request`, {
        title,
        body,
      } satisfies OpenPullRequestRequest),
  };
}

/** "3 commits, 1 not pushed · 1 file not committed", leaving out what is
 * zero. */
export function changesDetail(changes: SessionChanges): string {
  const parts: string[] = [];
  if (changes.commits.length > 0) {
    const notPushed =
      changes.not_pushed > 0 ? `, ${changes.not_pushed} not pushed` : "";
    parts.push(`${count(changes.commits.length, "commit")}${notPushed}`);
  }
  if (changes.uncommitted > 0) {
    parts.push(`${count(changes.uncommitted, "file")} not committed`);
  }
  return parts.join(" · ");
}

/** The word shown beside a file's name, if any. */
export function fileNote(file: ChangedFile): string | undefined {
  if (file.uncommitted) return "not committed";
  if (file.op === "created") return "new";
  if (file.op === "deleted") return "deleted";
  return undefined;
}

/** The title and body Open PR starts with: the lead's summary, else the
 * newest commit's subject; and the commits' subjects, oldest first. */
export function pullRequestDefaults(
  summary: string | undefined,
  changes: SessionChanges,
): { title: string; body: string } {
  const title = summary || changes.commits[0]?.subject || changes.branch || "";
  const body = [...changes.commits]
    .reverse()
    .map((commit) => `- ${commit.subject}`)
    .join("\n");
  return { title, body };
}
