import { createContext, useContext, useMemo } from "react";
import type { Me, UserTeam } from "../api/types";
import { teamPaths, type TeamPaths } from "../routes";

/** The signed-in user and the team the URL names. */
export interface Account {
  me: Me;
  team: UserTeam;
  /** Shows the sign-in screen: an API call answered 401. */
  onUnauthenticated(): void;
  /** Ends the sign-in on the control plane, then shows the sign-in screen. */
  signOut(): Promise<void>;
}

/** The account of the screens below a team. `App` provides it once the
 * control plane says who is signed in. */
export const AccountContext = createContext<Account | null>(null);

export function useAccount(): Account {
  const account = useContext(AccountContext);
  if (account === null) {
    throw new Error("useAccount needs an AccountContext above it");
  }
  return account;
}

/** The paths of the current team's screens. */
export function usePaths(): TeamPaths {
  const { team } = useAccount();
  return useMemo(() => teamPaths(team.id), [team.id]);
}

/** The team a path without a team opens: the personal team, or the first. */
export function firstTeam(me: Me): UserTeam | undefined {
  return me.teams.find((team) => team.personal) ?? me.teams[0];
}
