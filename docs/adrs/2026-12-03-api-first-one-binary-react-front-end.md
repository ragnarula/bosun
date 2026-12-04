# ADR: Bosun is an API in one binary, and the web front end is a React client of it

**Date:** 2026-12-03
**Author:** Raghav

## Context

Bosun is one Rust binary, `bosun`, built from the crates in `crates/` and the entry point in `cmd/bosun`. Its subcommand picks a role:

- `bosun serve` runs the control plane: one agent loop per session, the provider calls, the SQLite store, skills, MCP servers, the client API under `/api/v1/` and the node routes under `/node/v1/` (`2026-11-12-client-api.md`).
- `bosun node` runs a node, which dials out to the control plane and runs tool calls on its working copies (`2026-08-21-nodes-dial-out-only.md`).
- `bosun update` updates the binary, or asks the nodes to update (`2026-09-01-control-plane-distributes-updates.md`).
- `bosun clone`, `dev`, `list`, `open`, `map`, `stop`, `nodes` and `config` are the terminal client, a user client of the client API (`2026-10-08-terminal-crew-view.md`).

The web pane is the other user client. It is a page, a stylesheet and about thirty native ES modules in `crates/bosun-control/src/ui/`, with no build step, embedded in the binary and served from the control plane's origin (`2026-09-29-pane-as-embedded-modules.md`).

The pane is being redesigned around two places, Work and Setup, with shared parts used on many screens: a session tree, decision cards, question cards, diffs and live lists. The front end may later also ship as a desktop app built with Tauri, which bundles static web files and loads them from its own origin. Other clients may follow.

## Decision Drivers

- Every user-facing feature is reachable through the client API. No client holds rules or data that another client cannot get from the API.
- A new client can be written from the routes, the error codes and the schema alone.
- The release stays one artifact, and the control plane keeps distributing it to nodes.
- One front-end source serves the browser and a later Tauri app.
- The redesign's shared parts are written once and reused across screens.
- Agents write most of Bosun's code, so the front-end stack is one they write reliably.

## Options Considered

### How many binaries

**1. One binary with the roles `serve` and `node`. (chosen)**

The control plane already sends its own build to nodes, and one artifact keeps that simple. The roles share the crates and the protocol types.

**2. Two binaries, `bosun-control` and `bosun-node`. (rejected)**

The node binary would be smaller and would not carry the control plane's code. But every release would ship two artifacts, the update flow would track two versions, and no machine today needs a node without the control plane's code.

### The user clients

**1. The web front end is the only user client now, and the terminal client is deprecated. (chosen)**

The pane and the terminal client draw the same crew, project map and session list. Each feature is built twice, once in JavaScript and once in Rust. The web front end works on a laptop and on a phone, and a later Tauri app covers the desktop.

**2. Keep the terminal client beside the web front end. (rejected)**

Every feature in the redesign, such as decisions, edits with chat and Since you left, would need a terminal version too. The client API stays, so a terminal client can return later as one more client without changes to the control plane.

### Where the front end's server code runs

**1. The control plane is the only server. The front end is a static single-page app. (chosen)**

The control plane already serves the client API, its streams and its schema. A static build is what Tauri bundles and what the binary can embed.

**2. A Next.js server between the browser and the control plane. (rejected)**

It adds a Node.js runtime to every deployment, so the release is no longer one binary. Data fetching and API rules would live in both Rust and Node.js. A Tauri app can use Next.js only as a static export, which turns off the server features that are the reason to choose it.

### The front-end stack

**1. React, TypeScript and Vite. (chosen)**

React has the largest set of tested components and libraries, including diff views, trees and virtual lists that the redesign needs. Agents write it reliably. Vite builds a static folder, and Tauri's guides use it.

**2. Svelte 5, TypeScript and Vite. (rejected)**

It needs less code and builds smaller bundles, with fine-grained reactive state built in. Its ecosystem is smaller, so more of the diff, tree and list parts would be written by hand.

**3. Solid, TypeScript and Vite. (rejected)**

It is fast and close to React's syntax, but it has the smallest ecosystem and the fewest users of the three.

**4. Keep native ES modules with no build step. (rejected)**

It needs no JavaScript toolchain. But the pane has no components, no types and no checked contract with the API, and each shared part of the redesign would be built from DOM calls. A Tauri app would still need the files arranged as a separate static build.

## Decision

### The API comes first

- The client API under `/api/v1/` is Bosun's product surface. A feature is first a route, a stream or a field in the API, with its types in `/api/v1/schema.json`, and then a view in a client.
- The control plane holds every rule a client would otherwise compute, as `2026-11-12-client-api.md` does for the crew. A client draws what it receives.
- No route, field or behaviour exists only for one client. A client needs no knowledge that the schema and the error codes do not give.

### One binary

- `bosun` keeps the roles `serve` and `node`, and `update`.
- `clone`, `dev`, `list`, `open`, `map`, `stop`, `nodes` and `config` are removed.

### The web front end

- The web front end is a React app written in TypeScript and built with Vite, in its own directory in the repository.
- Its build is a static folder. The control plane embeds that folder in the binary and serves it, as it serves the pane today. A Tauri app bundles the same folder.
- It reads the control plane's address from its configuration. Served by the control plane, the address is its own origin. In Tauri, it is set by the user.
- Its API types are generated from `/api/v1/schema.json`.
- Notifications and storage sit behind small interfaces, with one implementation for the browser (service worker and Web Push) and one for Tauri.
- Node.js and the front end's packages are needed to build the binary, not to run it.

## Consequences

- A new client, such as a Tauri app or a returned terminal client, needs no change to the control plane.
- Each feature is built once in the control plane and once in the web front end, not twice in two clients.
- Building `bosun` needs Node.js and a package install as well as `cargo`. CI and every developer machine need both.
- The front end has a dependency tree from npm, which brings updates, security advisories and licences to track.
- The browser runs the built files, not the source. Source maps are needed to debug it.
- A front end served from another origin needs CORS on `/api/v1/`, and authentication once a second user arrives.
- Users of the terminal client lose it, including `bosun open`'s keyboard views and `bosun map` in a terminal.
- The old pane is removed before the React front end replaces it, so for a time Bosun has no web client.
- `2026-09-29-pane-as-embedded-modules.md` and `2026-10-08-terminal-crew-view.md` are superseded once the pane and the terminal client are removed.

## Revisit When

- A node must run on a machine that cannot carry the control plane's code, or the binary's size matters on nodes: split out a node binary.
- The front end needs server-side rendering or server code of its own that the control plane cannot serve.
- A terminal client is needed again: build it as one more client of the API.
- React's ecosystem advantage no longer holds for the parts the front end uses.
