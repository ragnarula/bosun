import { createContext, useContext, useMemo } from "react";
import { useAccount } from "../account/account";
import { createApiClient, type ApiClient } from "../api/client";
import type { Platform, PlatformNotifications } from "./platform";

/** The platform the app runs on. `main.tsx` provides it once, at the root. */
export const PlatformContext = createContext<Platform | null>(null);

export function usePlatform(): Platform {
  const platform = useContext(PlatformContext);
  if (platform === null) {
    throw new Error("usePlatform needs a PlatformContext above it");
  }
  return platform;
}

/** The current team's routes of the control plane the platform names. */
export function useApi(): ApiClient {
  const platform = usePlatform();
  const { team, onUnauthenticated } = useAccount();
  return useMemo(
    () => createApiClient(platform.apiBase(), team.id, { onUnauthenticated }),
    [platform, team.id, onUnauthenticated],
  );
}

/** The signed-in routes outside a team, such as the push key. */
export function useApiOutsideTeam(): ApiClient {
  const platform = usePlatform();
  const { onUnauthenticated } = useAccount();
  return useMemo(
    () => createApiClient(platform.apiBase(), null, { onUnauthenticated }),
    [platform, onUnauthenticated],
  );
}

/** Push notifications on this device, through the current team's routes. */
export function useNotifications(): PlatformNotifications {
  const platform = usePlatform();
  const api = useApi();
  const outsideTeam = useApiOutsideTeam();
  return useMemo(
    () => platform.notifications(api, outsideTeam),
    [platform, api, outsideTeam],
  );
}
