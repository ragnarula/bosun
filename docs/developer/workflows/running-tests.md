# Running Tests

How to run the test suites locally. For which kind of test to write, see [writing-tests.md](../writing-tests.md).

## Run All Tests

```bash
# Rust unit tests. Tests that use a store need Postgres; see deploy/dev/README.md.
export BOSUN_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5433/postgres
cargo test
```

## Formatting and Linting

```bash
# Format check (nightly rustfmt)
cargo +nightly fmt --check

# Lint with clippy
cargo clippy --locked --all-targets --all-features -- -D warnings
```

## E2E Test

The end-to-end tests boot the control plane and a node over HTTPS with a
self-signed certificate, spawn a session on a local repo, drive it through the
session API, and stop it. They need `git` on PATH (no model key: the tests use a
model configured against an unreachable provider address), so they are
`#[ignore]`d and run on demand:

```bash
cargo test -p bosun --test e2e -- --ignored --nocapture
```

The test uses temp directories and cleans up after itself; it does not touch a
real deployment.

## Component Tests

Vitest and React Testing Library test the front end's modules and components.
A component test names its DOM with `// @vitest-environment happy-dom` at its
top. The tests sit beside the code in `web/src` as `*.test.ts` or `*.test.tsx`:

```bash
cd web
npm test
```

## Browser Checks

The browser test boots the real control-plane router on a temporary store
seeded with sessions. The router serves the front end that `cargo build`
embeds. The test then runs the pinned `playwright test` from
`web/node_modules` with `BOSUN_BASE_URL` set to the router's address. Playwright Test runs each check
in `web/e2e/` twice: in a phone-sized and in a laptop-sized Chromium. The test
needs Playwright's Chromium, which `npm ci` does not download, so it is
`#[ignore]`d and runs on demand:

```bash
# Once per machine, and after Playwright is upgraded
cd web && npx playwright install chromium

cargo test -p bosun-control --test browser -- --ignored --nocapture
```

Playwright prints each check, and the test fails when any check fails or when
Chromium cannot start. The checks expect the sessions `tests/browser.rs`
seeds, so they run only against the server that test starts. Run them after
any change to the front end.

## Debugging a Failing Test

```bash
# Stop on first failure, show test output
cargo test test_name -- --nocapture
```

To get log output from a Rust test, install a subscriber in the test and set `RUST_LOG`:

```rust
use tracing_subscriber::EnvFilter;

tracing_subscriber::fmt()
    .with_env_filter(EnvFilter::from_default_env())
    .init();
```

```bash
RUST_LOG=debug cargo test test_name -- --nocapture
```
