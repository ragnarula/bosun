/** A section of Setup: its heading's id and its name. */
export interface SetupSection {
  id: string;
  name: string;
}

const MODELS: SetupSection = { id: "setup-models", name: "Models" };
const CONNECTIONS: SetupSection = {
  id: "setup-connections",
  name: "Connections",
};

/** The error codes of failures a team admin fixes in Setup, with the section
 * that fixes each. */
const FIXED_IN_SETUP = new Map<string, SetupSection>([
  ["provider_key_missing", MODELS],
  ["model_not_set_up", MODELS],
  ["model_url_refused", CONNECTIONS],
]);

/** The Setup section that fixes the failure with error `code`, if any. */
export function setupSectionFor(
  code: string | undefined,
): SetupSection | undefined {
  return code === undefined ? undefined : FIXED_IN_SETUP.get(code);
}
