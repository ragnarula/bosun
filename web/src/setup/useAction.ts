import { useState } from "react";
import { failureText } from "../session/actions";

/** Runs one action at a time and keeps the failure of the last one for the
 * reader. `after` runs once each action ends, failed or not, because a
 * failed add can still have stored a row. */
export function useAction(after?: () => void) {
  const [busy, setBusy] = useState<string>();
  const [error, setError] = useState<string>();

  /** Runs `action`, named `name` in its failure, and says whether it
   * succeeded. */
  async function run(
    name: string,
    action: () => Promise<unknown>,
  ): Promise<boolean> {
    setBusy(name);
    setError(undefined);
    try {
      await action();
      return true;
    } catch (failure) {
      setError(`${name} failed: ${failureText(failure)}`);
      return false;
    } finally {
      setBusy(undefined);
      after?.();
    }
  }

  return { busy, error, run };
}
