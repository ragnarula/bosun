import { Link } from "react-router";
import { usePaths } from "../account/account";
import { setupSectionFor, type SetupSection } from "./fixedInSetup";

/** A link to the Setup section where a team admin fixes the failure with
 * error `code`, after a space. Nothing for a failure Setup does not fix. */
export function SetupLink({ code }: { code: string | undefined }) {
  const section = setupSectionFor(code);
  return section === undefined ? null : <SectionLink section={section} />;
}

/** A link to `section` of Setup, after a space. */
export function SectionLink({ section }: { section: SetupSection }) {
  const paths = usePaths();
  return (
    <>
      {" "}
      <Link to={`${paths.setup}#${section.id}`}>
        Open Setup, {section.name}
      </Link>
    </>
  );
}
