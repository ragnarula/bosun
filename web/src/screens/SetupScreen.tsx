import {
  useMcpServers,
  usePersonas,
  useSecrets,
  useSkillRepos,
} from "../data/queries";
import { Agents } from "../setup/Agents";
import { Machines } from "../setup/Machines";
import { McpServers } from "../setup/McpServers";
import { Notifications } from "../setup/Notifications";
import { Secrets } from "../setup/Secrets";
import setupStyles from "../setup/Setup.module.css";
import { Skills } from "../setup/Skills";
import { Summary } from "../setup/Summary";
import { useShellData } from "../shell/shellData";
import { Screen } from "./Screen";

export function SetupScreen() {
  const { nodes } = useShellData();
  const personas = usePersonas();
  const repos = useSkillRepos();
  const servers = useMcpServers();
  const secrets = useSecrets();
  return (
    <Screen title="Setup">
      <p className={setupStyles.intro}>
        Every new session starts with this, on any machine.
      </p>
      <Summary
        personas={personas.data}
        repos={repos.data}
        servers={servers.data}
        secrets={secrets.data}
      />
      <Machines nodes={nodes} />
      <Notifications />
      <Agents personas={personas.data} />
      <div className={setupStyles.pair}>
        <Skills repos={repos.data} reload={repos.reload} />
        <McpServers servers={servers.data} reload={servers.reload} />
      </div>
      <Secrets secrets={secrets.data} reload={secrets.reload} />
    </Screen>
  );
}
