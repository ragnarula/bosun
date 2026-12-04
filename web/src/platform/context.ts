import { createContext, useContext, useMemo } from "react";
import { createApiClient, type ApiClient } from "../api/client";
import type { Platform } from "./platform";

/** The platform the app runs on. `main.tsx` provides it once, at the root. */
export const PlatformContext = createContext<Platform | null>(null);

export function usePlatform(): Platform {
  const platform = useContext(PlatformContext);
  if (platform === null) {
    throw new Error("usePlatform needs a PlatformContext above it");
  }
  return platform;
}

/** The client API of the control plane the platform names. */
export function useApi(): ApiClient {
  const platform = usePlatform();
  return useMemo(() => createApiClient(platform.apiBase()), [platform]);
}
