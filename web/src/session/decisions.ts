import type { ApiClient } from "../api/client";
import type {
  ChangeDecisionRequest,
  Decision,
  DecisionMessageRequest,
  UpdateDecisionRequest,
} from "../api/types";

/** Which decisions the Decisions view shows. */
export type DecisionFilter = "all" | "need_you" | "alone" | "with_reader";

/** The decisions `filter` shows, in the server's order: the ones the server
 * says need the reader, then the others. */
export function shownDecisions(decisions: Decision[], filter: DecisionFilter) {
  const shown = decisions.filter((decision) => {
    switch (filter) {
      case "all":
        return true;
      case "need_you":
        return decision.needs_reader;
      case "alone":
        return decision.made === "alone";
      case "with_reader":
        return decision.made === "with_reader";
    }
  });
  return {
    open: shown.filter((decision) => decision.needs_reader),
    settled: shown.filter((decision) => !decision.needs_reader),
  };
}

/** The routes that act on a decision. */
export function decisionActions(api: ApiClient) {
  const path = (id: number) => `/decisions/${id}`;
  return {
    keep: (id: number) =>
      api.patch<Decision>(path(id), {
        state: "kept",
      } satisfies UpdateDecisionRequest),
    change: (id: number, instruction: string) =>
      api.post<Decision>(`${path(id)}/change`, {
        instruction,
      } satisfies ChangeDecisionRequest),
    chat: (id: number, content: string) =>
      api.post<Decision>(`${path(id)}/messages`, {
        content,
      } satisfies DecisionMessageRequest),
  };
}
