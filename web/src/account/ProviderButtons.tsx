import { useEffect, useState } from "react";
import { createApiClient } from "../api/client";
import type { IdentityProviderSummary } from "../api/types";
import { usePlatform } from "../platform/context";
import styles from "./Account.module.css";

/** One button per identity provider. A press starts the provider's sign-in
 * by a full-page navigation, which comes back to `returnTo`, and carries
 * `invitation` when one is given. */
export function ProviderButtons({
  returnTo,
  invitation,
}: {
  returnTo: string;
  invitation?: string;
}) {
  const platform = usePlatform();
  const [providers, setProviders] = useState<IdentityProviderSummary[]>();
  const [failed, setFailed] = useState(false);
  const api = createApiClient(platform.apiBase(), null);

  useEffect(() => {
    let current = true;
    createApiClient(platform.apiBase(), null)
      .get<IdentityProviderSummary[]>("/auth/providers")
      .then(
        (read) => current && setProviders(read),
        () => current && setFailed(true),
      );
    return () => {
      current = false;
    };
  }, [platform]);

  function start(provider: IdentityProviderSummary) {
    const query = new URLSearchParams({ return_to: returnTo });
    if (invitation !== undefined) query.set("invitation", invitation);
    platform.openUrl(
      api.url(`/auth/start/${encodeURIComponent(provider.id)}?${query}`),
    );
  }

  if (failed) return <p role="alert">Cannot reach the control plane.</p>;
  if (providers === undefined) return null;
  if (providers.length === 0) {
    return <p>The control plane has no way to sign in set up.</p>;
  }
  return (
    <div className={styles.providers}>
      {providers.map((provider) => (
        <button
          key={provider.id}
          type="button"
          className={styles.provider}
          onClick={() => start(provider)}
        >
          Sign in with {provider.name}
        </button>
      ))}
    </div>
  );
}
