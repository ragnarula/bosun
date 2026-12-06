import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import {
  Link,
  Navigate,
  Outlet,
  Route,
  Routes,
  useLocation,
  useNavigate,
  useParams,
} from "react-router";
import { ApiError, createApiClient } from "../api/client";
import type { Me } from "../api/types";
import { usePlatform } from "../platform/context";
import { paths, patterns, teamPaths } from "../routes";
import { AccountContext, firstTeam, type Account } from "./account";
import styles from "./Account.module.css";
import { SignInScreen } from "./SignInScreen";

// The last answer of `/me`, so the kept shell opens with no network.
const KEPT_ME = "account.me";

type MeState =
  | { kind: "loading" }
  | { kind: "signed_out" }
  | { kind: "failed" }
  | { kind: "signed_in"; me: Me };

/** Asks the control plane who is signed in. A signed-in user gets the team
 * screens of `children`, and anyone else the sign-in screen, which brings
 * them back to this path. An API call that answers 401 later shows the
 * sign-in screen too. When the control plane cannot be reached, the last
 * answer kept on this device opens the screens, as the kept shell does. */
export function SignedIn({ children }: { children: ReactNode }) {
  const platform = usePlatform();
  const navigate = useNavigate();
  const location = useLocation();
  const [state, setState] = useState<MeState>({ kind: "loading" });
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    let current = true;
    const { storage } = platform;
    createApiClient(platform.apiBase(), null)
      .get<Me>("/me")
      .then(
        (me) => {
          storage.set(KEPT_ME, JSON.stringify(me));
          if (current) setState({ kind: "signed_in", me });
        },
        (error: unknown) => {
          if (error instanceof ApiError && error.status === 401) {
            storage.remove(KEPT_ME);
            if (current) setState({ kind: "signed_out" });
            return;
          }
          const kept = keptMe(storage.get(KEPT_ME));
          if (current) {
            setState(
              kept ? { kind: "signed_in", me: kept } : { kind: "failed" },
            );
          }
        },
      );
    return () => {
      current = false;
    };
  }, [platform, attempt]);

  const onUnauthenticated = useCallback(() => {
    platform.storage.remove(KEPT_ME);
    setState({ kind: "signed_out" });
  }, [platform]);
  const signOut = useCallback(async () => {
    try {
      await createApiClient(platform.apiBase(), null).post("/auth/signout");
    } catch (error) {
      // A sign-in that already ended answers 401: the user is signed out.
      if (!(error instanceof ApiError && error.status === 401)) throw error;
    }
    platform.storage.remove(KEPT_ME);
    navigate(paths.signin);
  }, [platform, navigate]);

  switch (state.kind) {
    case "loading":
      return null;
    case "signed_out":
      return <SignInScreen returnTo={returnPath(location)} />;
    case "failed":
      return (
        <div className={styles.page}>
          <div className={styles.card}>
            <p role="alert">Cannot reach the control plane.</p>
            <button
              type="button"
              className={styles.provider}
              onClick={() => {
                setState({ kind: "loading" });
                setAttempt((old) => old + 1);
              }}
            >
              Try again
            </button>
          </div>
        </div>
      );
    case "signed_in":
      return (
        <Routes>
          <Route
            path={patterns.team}
            element={
              <TeamScope
                me={state.me}
                onUnauthenticated={onUnauthenticated}
                signOut={signOut}
              />
            }
          >
            {children}
            <Route path="*" element={<ToTeamWork />} />
          </Route>
          <Route
            path={patterns.workWithoutTeam}
            element={<InFirstTeam me={state.me} />}
          />
          <Route
            path={patterns.setupWithoutTeam}
            element={<InFirstTeam me={state.me} />}
          />
          <Route path="*" element={<FirstTeamWork me={state.me} />} />
        </Routes>
      );
  }
}

/** The path a sign-in comes back to: this one, without the `error` of a
 * failed sign-in. */
function returnPath({
  pathname,
  search,
}: {
  pathname: string;
  search: string;
}) {
  const query = new URLSearchParams(search);
  query.delete("error");
  const rest = query.toString();
  return rest === "" ? pathname : `${pathname}?${rest}`;
}

/** The kept answer of `/me`, or `undefined` when none is kept or it cannot
 * be read. */
function keptMe(text: string | null): Me | undefined {
  if (text === null) return undefined;
  try {
    const me = JSON.parse(text) as Me;
    return Array.isArray(me.teams) ? me : undefined;
  } catch {
    return undefined;
  }
}

/** The screens of the team the URL names, which remount when the team
 * changes so no screen keeps another team's data. */
function TeamScope({
  me,
  onUnauthenticated,
  signOut,
}: {
  me: Me;
  onUnauthenticated: () => void;
  signOut: () => Promise<void>;
}) {
  const { team: id } = useParams();
  const team = me.teams.find((each) => each.id === id);
  const account = useMemo<Account | undefined>(
    () => team && { me, team, onUnauthenticated, signOut },
    [me, team, onUnauthenticated, signOut],
  );
  if (account === undefined) return <NoTeam me={me} />;
  return (
    <AccountContext value={account}>
      <Outlet key={account.team.id} />
    </AccountContext>
  );
}

function ToTeamWork() {
  const { team = "" } = useParams();
  return <Navigate to={teamPaths(team).work} replace />;
}

/** Opens a path from before teams, such as an old link, in the first team. */
function InFirstTeam({ me }: { me: Me }) {
  const location = useLocation();
  const team = firstTeam(me);
  if (team === undefined) return <NoTeam me={me} />;
  const path = location.pathname + location.search + location.hash;
  return <Navigate to={teamPaths(team.id).of(path)} replace />;
}

function FirstTeamWork({ me }: { me: Me }) {
  const team = firstTeam(me);
  if (team === undefined) return <NoTeam me={me} />;
  return <Navigate to={teamPaths(team.id).work} replace />;
}

/** The URL names a team the user is not a member of, or the user has none. */
function NoTeam({ me }: { me: Me }) {
  const team = firstTeam(me);
  return (
    <div className={styles.page}>
      <div className={styles.card}>
        <h1 className={styles.title}>Team not found</h1>
        {team === undefined ? (
          <p>You are not a member of any team.</p>
        ) : (
          <>
            <p>You are not a member of this team.</p>
            <Link to={teamPaths(team.id).work} className={styles.provider}>
              Open {team.name}
            </Link>
          </>
        )}
      </div>
    </div>
  );
}
