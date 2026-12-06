import { useSearchParams } from "react-router";
import styles from "./Account.module.css";
import { ProviderButtons } from "./ProviderButtons";

/** Why a sign-in did not finish, by the `error` the control plane sends
 * back to `/signin`. */
const ERRORS: Record<string, string> = {
  invitation_required:
    "This control plane makes a new account only from an invitation. Ask the operator for an invitation link.",
  invitation_invalid:
    "The invitation is used or has expired. Ask the operator for a new one.",
  sign_in_failed: "The sign-in did not finish. Try again.",
};

/** The provider buttons, and why the last sign-in failed. A sign-in comes
 * back to `returnTo`. */
export function SignInScreen({ returnTo }: { returnTo: string }) {
  const [params] = useSearchParams();
  const code = params.get("error");
  const error =
    code === null ? undefined : (ERRORS[code] ?? ERRORS.sign_in_failed);
  return (
    <main className={styles.page}>
      <div className={styles.card}>
        <h1 className={styles.title}>Sign in to Bosun</h1>
        {error && (
          <p role="alert" className={styles.error}>
            {error}
          </p>
        )}
        <ProviderButtons returnTo={returnTo} />
      </div>
    </main>
  );
}
