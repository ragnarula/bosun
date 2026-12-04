import type { CrewView, Item } from "../api/types";

export type QuestionItem = Extract<Item, { type: "question" }>;

/** The reader's open question: the question item `crew.question` names, while
 * it has no answer. */
export function openQuestion(crew: CrewView): QuestionItem | undefined {
  const itemId = crew.question?.item_id;
  if (itemId === undefined) return undefined;
  const item = crew.items.find((each) => each.id === itemId);
  return item?.type === "question" && item.answer == null ? item : undefined;
}
