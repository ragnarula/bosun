import type { ApiClient } from "../api/client";
import type {
  AddMessageRequest,
  ReaderAnswer,
  Session,
  UpdateSessionRequest,
} from "../api/types";

/** The routes that act on root session `id`. */
export function sessionActions(api: ApiClient, id: string) {
  const path = `/sessions/${encodeURIComponent(id)}`;
  return {
    /** Sends the reader's words to the root. With an open question they are
     * its answer. */
    send: (content: string) =>
      api.post(`${path}/messages`, {
        content,
        redirect: false,
      } satisfies AddMessageRequest),
    /** Answers each question of the open question. */
    answer: (answers: ReaderAnswer[]) =>
      api.post(`${path}/messages`, { answers } satisfies AddMessageRequest),
    reject: () => api.post(`${path}/reject`),
    fork: () => api.post<Session>(`${path}/fork`),
    clear: () => api.post(`${path}/clear`),
    interrupt: () => api.post(`${path}/interrupt`),
    end: () => api.delete(path),
    update: (change: UpdateSessionRequest) => api.patch(path, change),
  };
}

export type SessionActions = ReturnType<typeof sessionActions>;

/** The message of a failed action, for the reader. */
export function failureText(failure: unknown): string {
  return failure instanceof Error ? failure.message : String(failure);
}
