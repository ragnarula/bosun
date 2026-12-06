import { Link } from "react-router";
import { usePaths } from "../account/account";

/** A link to the team's keys in Setup, for a failure that a model key fixes. */
export function SetupKeysLink() {
  const paths = usePaths();
  return <Link to={`${paths.setup}#setup-keys`}>Open Setup, Keys</Link>;
}
