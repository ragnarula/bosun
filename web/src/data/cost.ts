import type { Member } from "../api/types";

/** `cost` in dollars to `digits` decimals. A model call through a team
 * model without prices has no cost, so when `unknownCalls` is above zero the
 * cost is unknown, or the known part plus unknown. */
export function costText(
  cost: number,
  unknownCalls: number,
  digits = 2,
): string {
  const dollars = `$${cost.toFixed(digits)}`;
  if (unknownCalls === 0) return dollars;
  return cost === 0 ? "unknown" : `${dollars} + unknown`;
}

/** How many model calls of `members` have no cost. */
export function unknownCostCalls(members: Member[]): number {
  return members.reduce((sum, member) => sum + member.unknown_cost_calls, 0);
}
