import { Navigate, Route, Routes } from "react-router";
import { paths, patterns } from "./routes";
import { SessionScreen } from "./screens/SessionScreen";
import { SetupScreen } from "./screens/SetupScreen";
import { WorkScreen } from "./screens/WorkScreen";
import { AppShell } from "./shell/AppShell";

export function App() {
  return (
    <Routes>
      <Route element={<AppShell />}>
        <Route path={patterns.work} element={<WorkScreen />} />
        <Route
          path={patterns.session}
          element={<SessionScreen view="chat" />}
        />
        <Route
          path={patterns.decisions}
          element={<SessionScreen view="decisions" />}
        />
        <Route path={patterns.edits} element={<SessionScreen view="edits" />} />
        <Route path={patterns.setup} element={<SetupScreen />} />
      </Route>
      <Route path="*" element={<Navigate to={paths.work} replace />} />
    </Routes>
  );
}
