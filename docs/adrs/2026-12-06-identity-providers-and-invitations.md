# ADR: Sign-in through identity providers, and a first sign-in only with an invitation

**Date:** 2026-12-06
**Author:** Raghav

## Context

One control plane serves several people, each in their own team (`2026-12-06-shared-postgres-with-row-level-security.md`). Before this decision the control plane had no users and no authentication: anyone who could reach its port could use every route.

The operator runs the control plane and decides who may use it. People already have accounts at an OpenID Connect provider, such as a company's single sign-on, or at GitHub. The front end is served by the control plane, on the same origin as the API (`2026-12-03-api-first-one-binary-react-front-end.md`). The control plane already runs the OAuth authorization code flow with PKCE as an MCP client, in `mcp_oauth.rs`.

## Decision Drivers

- Bosun stores no password and no secret a person types.
- Only a person the operator chose can create an account.
- A page on another site cannot sign a person in to an account that is not theirs.
- A sign-in in progress uses no memory or rows on the control plane, so no number of started sign-ins can fill it or push out another person's.
- A stolen copy of the database gives no working browser session.
- A person who keeps using Bosun stays signed in; a browser left unused stops working.
- Every person has a team to work in from their first sign-in.

## Options Considered

### How people prove who they are

**1. External identity providers only: OpenID Connect and GitHub, with the authorization code flow and PKCE. (chosen)**

The provider checks the person. Bosun keeps the provider's subject id and an email for display, and nothing it could use to sign in as the person at the provider.

**2. Email and password. (rejected)**

Bosun would store password hashes, and would need password reset, which needs email delivery, and rate limits on guessing. Every operator who runs Bosun would carry that.

**3. Magic links by email. (rejected)**

No password, but every operator needs a mail service, and a link in an inbox is only as safe as the inbox.

### Where a sign-in in progress is kept

**1. Sealed in a cookie in the browser that started it. (chosen)**

The start route seals the PKCE verifier, `state`, the OpenID `nonce`, the invitation code, `return_to` and an expiry into the `bosun_sign_in` cookie. The callback opens the cookie and checks `state` against it. A callback that arrives in a browser without the matching cookie fails, so a provider redirect made for one browser cannot finish in another. That stops login CSRF: another site cannot send a person through a callback that signs them in to the attacker's account. The control plane keeps nothing between the two routes.

**2. In memory on the control plane, keyed by `state`, for 10 minutes. (rejected)**

The `state` would not be bound to a browser, so the callback could not tell a person's own sign-in from one an attacker started and then sent to them, which is login CSRF. Each start adds an entry, so a client that starts sign-ins in a loop fills memory or pushes out other people's entries.

**3. In a database table. (rejected)**

It has the browser-binding problem of option 2 unless a cookie is added anyway, and it adds a write per start and a sweep for expired rows.

### What a signed-in browser carries

**1. A random token in an `HttpOnly` cookie, stored as its SHA-256 hash. (chosen)**

The front end is on the same origin, so a cookie needs no code in the front end and cannot be read by a script. The hash in `auth_tokens` is useless to someone who copies the table.

**2. A signed JWT with no server row. (rejected)**

Sign-out and removing a user could not end it before it expires, without a list of revoked tokens, which is a server row again.

**3. A bearer token in `localStorage`. (rejected)**

Any script that runs on the page can read it. Bearer tokens come later, for front ends on another origin.

### Who may create an account

**1. A first sign-in needs a service invitation that the operator makes. (chosen)**

**2. Anyone who can sign in at a configured provider. (rejected)**

With GitHub, that is anyone with a GitHub account. With a company provider, it may suit some operators, but it gives no way to run a control plane for a chosen few.

**3. An allow-list of emails in `serve.toml`. (rejected)**

The email comes from the provider and is not proof of the account at every provider, and each change to the list needs a restart.

## Decision

- `serve.toml` lists `[[identity_providers]]` with `id`, `kind` (`oidc` or `github`), `issuer`, `client_id`, `client_secret` and `scopes`, and sets `public_url` (`crates/bosun-common/src/config.rs`). For `oidc`, boot reads the issuer's discovery document; a provider whose discovery fails is left out until the next boot (`crates/bosun-control/src/identity.rs`).
- `GET /api/v1/auth/start/{provider}` makes the PKCE verifier, `state` and, for OpenID, a `nonce`, seals them with the invitation code, `return_to` and a 10-minute expiry into the `bosun_sign_in` cookie, and redirects to the provider. The cookie is AES-256-GCM under a key that `SignIn::new` makes at boot and keeps only in memory, with `Path=/api/v1/auth/callback`, `HttpOnly`, `Secure` and `SameSite=Lax` (`crates/bosun-control/src/sign_in.rs`).
- `GET /api/v1/auth/callback/{provider}` opens the cookie, checks `state`, exchanges the code with the verifier, and finds the subject: for `oidc`, the ID token's `sub` after its signature is checked against the provider's JWKS and its `iss`, `aud`, `azp`, `exp` and `nonce` are checked; for `github`, the `id` from `GET https://api.github.com/user`. The provider's tokens are used once and never kept or logged. `return_to` must be a path on the same origin, or it becomes `/`.
- `Directory::sign_in` signs in the user an `identities` row names. For an unknown `(provider, subject)` it needs a valid, unused invitation. In one transaction it creates the `users` row, the `identities` row, the personal team named `Personal` with `teams.personal_of` set, the `members` row with role `admin`, and marks the invitation used. Without a valid invitation it creates nothing, and the browser goes to `/signin?error=invitation_required`.
- A sign-in writes an `auth_tokens` row holding the SHA-256 hash of a random 256-bit token and sets it as the `bosun_session` cookie: `HttpOnly`, `Secure`, `SameSite=Lax`, `Path=/`, `Max-Age` 30 days. Each authenticated request records a use at most once a minute (`TOKEN_TOUCH_INTERVAL_SECS`) and then sets the cookie again with a fresh `Max-Age`. A token unused for 30 days (`UNUSED_TOKEN_LIMIT_SECS`) is refused and deleted. `POST /api/v1/auth/signout` deletes the row and clears the cookie.
- `bosun serve admin invite [--days N]` (`cmd/bosun/src/invite.rs`) writes a service invitation, valid for 7 days by default and at most 365, and prints `{public_url}/invite/<code>`. The code is 128 random bits in base32, and `invitations` keeps its SHA-256 hash. Only the operator, with access to the database, can make one. There are no team invitations yet.
- `bosun serve admin import <store.db>` copies a single-user store into a new team named `Imported` with no `personal_of`, sets the user columns of the copied rows to a placeholder user, writes a service invitation bound to that team in `invitations.team_id`, and prints its link. The first sign-in with that code claims the team in the same transaction (`claim_imported_team` in `crates/bosun-store/src/import.rs`): `personal_of` becomes the new user, the user becomes its `admin` member, and the placeholder user in `sessions.created_by`, `push_subscriptions.user_id` and `reader.user_id` is replaced with the new user. No other personal team is made for that user.
- The routes that need no sign-in are `GET /api/v1/auth/providers`, the start and callback routes, `POST /api/v1/auth/signout`, `GET /api/v1/invitations/{code}` and `GET /api/v1/schema.json`. Every other client route needs the cookie: `GET /api/v1/me`, `GET /api/v1/personas` and `GET /api/v1/push/key` through the `SignedIn` extractor, and every team route through `Caller`.
- The error codes are `unauthenticated` (401), `invitation_required` (403), `invitation_invalid` (403), `provider_not_found` (404) and `sign_in_failed` (502, with a message that names the step that failed and never a token).

## Consequences

- Bosun holds no password and no provider token. A copy of the database holds token hashes and invitation code hashes, which sign no one in.
- A person's account is as safe as their account at the provider. A provider that lets someone take over an account lets them into Bosun.
- A restart of the control plane makes a new cookie key, so every sign-in in progress fails at the callback and the person starts again. Browser sessions in `auth_tokens` survive a restart.
- The sign-in cookie has no `__Host-` prefix, because that prefix needs `Path=/`. A host that shares a parent domain with `public_url` can set a cookie for that domain, so the control plane must not share one with hosts the operator does not trust.
- The session cookie is `Secure`, so the control plane must be served over HTTPS, or at `localhost` or `127.0.0.1`, where browsers accept `Secure` cookies over plain HTTP.
- A person can use Bosun from a browser on the same origin only. A front end on another origin cannot sign in until bearer tokens exist, and the CORS layer allows no credentials, so from another origin only the routes that need no sign-in work.
- The operator must make each invitation and send the link. There is no self-service sign-up.
- Known limit, a forced start: a page on another site can send a person to `GET /api/v1/auth/start/{provider}` with an invitation code that page chose. If the person then signs in at the provider, they get an account they did not ask for, or own an imported team. Only the operator makes codes, so the page must hold a code the operator made. The front end shows the invitation with an explicit button before it starts a sign-in with a code, so the front end itself never starts one unasked.
- Known limit, sign-out from another site: `POST /api/v1/auth/signout` clears the cookie even when the request carries none. A form on another site can post to it; `SameSite=Lax` keeps the browser from sending the cookie, so the token row stays, but the answer clears the cookie and the person is signed out. It is a nuisance, not a way in.
- Linking a second identity to an account is not built. A person who signs in with another provider, without an invitation, is refused.

## Revisit When

- Teams with more than one member arrive: team invitations, made by a team administrator, join the operator's service invitations.
- A front end on another origin, or a command-line client, needs to call team routes: add bearer tokens.
- People need to sign in without an external provider.
- An operator wants anyone at their company provider to sign up without an invitation.
- The sign-out nuisance is used in practice: require a header that a cross-site form cannot send.

## Notes

- 2026-12-06: `GET /api/v1/personas` moved to `GET /api/v1/teams/{team}/personas` and takes `Caller`, because each persona's answer gains the state of its model slot for the team: see `2026-12-06-team-model-connections.md`.
- 2026-12-27: programs call the team routes with API tokens as `Authorization: Bearer`, for the "command-line client" condition above: see `2026-12-27-api-tokens.md`. The routes outside a team still take only the cookie.
