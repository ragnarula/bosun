import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router";
import { App } from "./App";
import {
  createBrowserPlatform,
  registerServiceWorker,
} from "./platform/browser";
import { PlatformContext } from "./platform/context";
import "./styles/global.css";

const root = document.getElementById("root");
if (root === null) {
  throw new Error("index.html has no #root element");
}
const platform = createBrowserPlatform(window, registerServiceWorker());
// Sends a subscription this device holds again on each load, so a control
// plane that lost it sends to it again.
platform.notifications.state().catch((error: unknown) => {
  console.warn("notifications could not be checked", error);
});
createRoot(root).render(
  <StrictMode>
    <PlatformContext value={platform}>
      <BrowserRouter>
        <App />
      </BrowserRouter>
    </PlatformContext>
  </StrictMode>,
);
