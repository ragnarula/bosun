import { useEffect, useState } from "react";
import { useParams } from "react-router";
import { createApiClient } from "../api/client";
import type { InvitationStatus } from "../api/types";
import { usePlatform } from "../platform/context";
import styles from "./Account.module.css";
import { ProviderButtons } from "./ProviderButtons";

/** An invitation link: says whether the code can still make an account and,
 * when it can, offers the provider buttons. Nothing starts until the reader
 * presses one, so a link on another site cannot start a sign-in. */
export function InviteScreen() {
  const platform = usePlatform();
  const { code = "" } = useParams();
  const [status, setStatus] = useState<InvitationStatus | "failed">();

  useEffect(() => {
    let current = true;
    createApiClient(platform.apiBase(), null)
      .get<InvitationStatus>(`/invitations/${encodeURIComponent(code)}`)
      .then(
        (read) => current && setStatus(read),
        () => current && setStatus("failed"),
      );
    return () => {
      current = false;
    };
  }, [platform, code]);

  return (
    <main className={styles.page}>
      <div className={styles.card}>
        <h1 className={styles.title}>Invitation to Bosun</h1>
        {status === "failed" && (
          <p role="alert">Cannot reach the control plane.</p>
        )}
        {status !== undefined && status !== "failed" && !status.valid && (
          <p role="alert" className={styles.error}>
            This invitation is used or has expired. Ask the operator for a new
            one.
          </p>
        )}
        {status !== undefined && status !== "failed" && status.valid && (
          <>
            <p>This invitation is valid. Sign in to make your account.</p>
            <ProviderButtons returnTo="/" invitation={code} />
          </>
        )}
      </div>
    </main>
  );
}
