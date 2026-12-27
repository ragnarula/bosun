import { useEffect } from "react";
import { useLocation } from "react-router";
import {
  useApiTokens,
  useConnections,
  useMcpServers,
  usePersonas,
  useSecrets,
  useSkillRepos,
  useTeamModels,
  useTemplates,
} from "../data/queries";
import { Agents } from "../setup/Agents";
import { ApiTokens } from "../setup/ApiTokens";
import { Connections } from "../setup/Connections";
import { Machines } from "../setup/Machines";
import { McpServers } from "../setup/McpServers";
import { Models } from "../setup/Models";
import { Notifications } from "../setup/Notifications";
import { Secrets } from "../setup/Secrets";
import setupStyles from "../setup/Setup.module.css";
import { Skills } from "../setup/Skills";
import { Summary } from "../setup/Summary";
import { Templates } from "../setup/Templates";
import { useShellData } from "../shell/shellData";
import { Screen } from "./Screen";

export function SetupScreen() {
  const { nodes } = useShellData();
  const personas = usePersonas();
  const repos = useSkillRepos();
  const servers = useMcpServers();
  const secrets = useSecrets();
  const templates = useTemplates();
  const apiTokens = useApiTokens();
  const { hash } = useLocation();
  // A link to a section, such as an error's link to Setup, Models, names
  // the section's heading in the hash. The router does not scroll to it.
  useEffect(() => {
    if (hash.length > 1) {
      document
        .getElementById(decodeURIComponent(hash.slice(1)))
        ?.scrollIntoView();
    }
  }, [hash]);
  const models = useTeamModels();
  const connections = useConnections();
  // A change to a connection can change a model's state, and a change to a
  // model changes which connections are in use.
  function reloadModels() {
    models.reload();
    connections.reload();
  }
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
      <Templates templates={templates.data} reload={templates.reload} />
      <Notifications />
      <Agents personas={personas.data} />
      <div className={setupStyles.pair}>
        <Skills repos={repos.data} reload={repos.reload} />
        <McpServers servers={servers.data} reload={servers.reload} />
      </div>
      <Models
        slots={models.data}
        connections={connections.data}
        reload={reloadModels}
      />
      <Connections connections={connections.data} reload={reloadModels} />
      <Secrets secrets={secrets.data} reload={secrets.reload} />
      <ApiTokens tokens={apiTokens.data} reload={apiTokens.reload} />
    </Screen>
  );
}
