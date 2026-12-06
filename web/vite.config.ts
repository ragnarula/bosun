import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";
import { VitePWA } from "vite-plugin-pwa";

// `npm run dev` serves the front end with hot reload and sends API calls to a
// control plane, so the page and the API share one origin as in the binary.
const controlPlane = process.env.BOSUN_CONTROL_PLANE ?? "http://127.0.0.1:8090";

// `--color-bg` in `src/styles/tokens.css`.
const BACKGROUND = "#f5f6f8";

export default defineConfig({
  plugins: [
    react(),
    VitePWA({
      // `src/sw.ts` answers from the network first and shows push
      // notifications, which Workbox's generated worker does not.
      strategies: "injectManifest",
      srcDir: "src",
      filename: "sw.ts",
      // `platform/browser.ts` registers the worker in a secure context only.
      injectRegister: false,
      // The glob below already keeps the icons.
      includeManifestIcons: false,
      manifest: {
        id: "/",
        name: "Bosun",
        short_name: "Bosun",
        description: "Send software work to AI agents on machines you own.",
        // The page opens the user's first team.
        start_url: "/",
        scope: "/",
        display: "standalone",
        background_color: BACKGROUND,
        theme_color: BACKGROUND,
        icons: [
          { src: "/icons/icon-192.png", sizes: "192x192", type: "image/png" },
          { src: "/icons/icon-512.png", sizes: "512x512", type: "image/png" },
          {
            src: "/icons/icon-512.png",
            sizes: "512x512",
            type: "image/png",
            purpose: "maskable",
          },
        ],
      },
      injectManifest: {
        // The shell only: the page, its entry script and style, the Latin
        // fonts and the icons. The diagram bundle's 5 MB is kept on its
        // first load instead, so a new build does not fetch it at once.
        globPatterns: [
          "index.html",
          "assets/index-*.{js,css}",
          "assets/*-latin-*.woff2",
          "icons/*.{png,svg}",
        ],
      },
    }),
  ],
  server: {
    proxy: {
      "/api": { target: controlPlane, changeOrigin: true },
    },
  },
  // Playwright runs the checks in `e2e/`, against the control plane that
  // `tests/browser.rs` starts.
  test: { include: ["src/**/*.test.{ts,tsx}"] },
});
