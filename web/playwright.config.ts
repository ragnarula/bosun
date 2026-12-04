import { defineConfig, devices } from "@playwright/test";

// `tests/browser.rs` in `crates/bosun-control` starts a seeded control plane
// and passes its address here, so the checks run against the real router.
const baseURL = process.env.BOSUN_BASE_URL;
if (baseURL === undefined) {
  throw new Error(
    "BOSUN_BASE_URL is not set: run the checks through `cargo test -p bosun-control --test browser -- --ignored`",
  );
}

export default defineConfig({
  testDir: "e2e",
  forbidOnly: true,
  reporter: "list",
  // A service worker would keep pages between checks, and Playwright's routes
  // do not see a request a worker answers. `pwa.spec.ts` allows it.
  use: { baseURL, serviceWorkers: "block" },
  projects: [
    { name: "phone", use: { ...devices["Pixel 7"] } },
    { name: "laptop", use: { ...devices["Desktop Chrome"] } },
  ],
});
