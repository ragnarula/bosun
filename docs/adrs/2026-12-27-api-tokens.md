# ADR: API tokens that act as one user in one team

**Date:** 2026-12-27
**Author:** Raghav

## Context

A person proves who they are to the client API with the `bosun_session` cookie, which only a browser sign-in through an identity provider makes (`2026-12-06-identity-providers-and-invitations.md`). Every route below `/api/v1/teams/{team}/` takes the cookie through the `Caller` extractor (`crates/bosun-control/src/extract.rs`), which checks that the user is a member of the team and gives the handler that team's `TeamStore`.

Programs need the same routes: a script that saves the team's sandbox templates from files in a repository, a CI job that starts a session. A program cannot complete a browser sign-in at GitHub or a company provider, and a session cookie copied out of a browser gives a program the person's whole account in every team.

Nodes already send a bearer token, the node token, on every request to `/node/v1/` (`2026-12-06-node-enrolment.md`). It names a machine, not a person, and opens no client route.

## Decision Drivers

- A program uses the routes a person uses, with no second set of routes to keep in step.
- A token can do no more than the person who made it, in one team, and less when the person loses a role or leaves the team.
- A copy of the database gives no working token.
- A token that leaks can be ended at once, and cannot make further tokens or extend itself.
- The number of tokens, and the writes each use makes, have a bound.

## Options Considered

### What a token can reach

**1. One team's routes, as the user who made it, with that user's role at each request. (chosen)**

The token's row names the team and the user. `Caller` checks the path's team against the token's team and reads the user's role from `members` as it does for a cookie, so a later change to the role or the membership applies to the token at once.

**2. Every team of the user. (rejected)**

A token made for one team's CI job would open the user's other teams. Most programs work for one team.

**3. A token with its own list of allowed routes or scopes. (rejected)**

It needs a scope for every route and a check in every handler, and a mistake in either fails open. One team with the user's own role is a bound that the existing `Caller` and `Admin` checks already enforce. Scopes can narrow it later.

### Who manages tokens

**1. Only a signed-in browser: a token cannot make, list or delete tokens. (chosen)**

A token that leaks cannot make a second token that outlives the first, or read which tokens exist. A member manages their own tokens; an admin sees and deletes every token of the team, so an admin can end a leaked token of a member.

**2. A token can manage tokens too. (rejected)**

A leaked token could make a new token before it is deleted, and the new one would keep working.

### How a token is stored and sent

**1. 256 random bits after the prefix `bosun_`, kept as a SHA-256 hash in the service table `api_tokens`, sent as `Authorization: Bearer`. (chosen)**

The same form as the session and node tokens. The table is read before the team is known, so it is a service table with no row-level security, like `enrolment_tokens` and `nodes`. The prefix lets a person, or a tool that looks for leaked secrets, see what a string is, and lets `Caller` tell an API token from any other `Authorization` header.

**2. Signed tokens with no row. (rejected)**

A delete could not end one before it expires without a list of ended tokens, which is a row again.

## Decision

- Migration 9 adds `api_tokens(id, token_hash, team_id, user_id, name, created_at_secs, expires_at_secs, last_used_at_secs)`. `crates/bosun-store/src/api_tokens.rs` makes, uses, lists and deletes tokens. A token is `bosun_` and 256 random bits in base32. A user has at most `MAX_API_TOKENS_PER_USER` (20) tokens in a team: the count and the insert are one statement.
- `Caller::check` reads `Authorization: Bearer bosun_...`. An unknown or expired token answers `unauthenticated`; a token of another team answers `team_not_found`, as a team the user is not a member of does. A request without such a header is checked by its cookie, as before. `Caller.api_token_id` holds the token's id, or None for a browser.
- A use records `last_used_at_secs` at most once a minute.
- `GET`, `POST /api/v1/teams/{team}/api-tokens` and `DELETE .../api-tokens/{id}` (`crates/bosun-control/src/api_tokens.rs`) call `Caller::require_browser`, which answers `browser_required` (403) to a token. A token is valid for 1 to 365 days, 90 by default, and its name is 1 to 100 characters (`api_token_invalid`). The answer to `POST` holds the token once.
- The routes outside a team, such as `GET /api/v1/me`, take only the cookie.
- Setup, API tokens, in the front end lists the tokens, makes one and shows it once, and deletes one.

## Consequences

- A program calls any team route the person who made its token can call, so a script can save templates and start sessions with no new routes.
- A token holds the person's role. An admin's token can remove the team's nodes and change its models. Nothing narrows a token below its user's role.
- Each request with a token reads `api_tokens` and `members`, and writes `api_tokens` at most once a minute.
- An expired token stays in the list until someone deletes it, and counts toward the limit of 20.
- The CORS layer does not allow the `Authorization` header, so a page on another origin cannot use a token.
- A token's use is recorded only as `last_used_at_secs`; there is no log of which routes a token called beyond the control plane's request logs.

## Revisit When

- A program needs less than its user's role, such as read-only access: add scopes to the token.
- A program should act as no person, such as a team's CI that must keep working after its maker leaves: add tokens that belong to the team.
- A front end on another origin must call team routes: allow `Authorization` in the CORS layer for the listed origins.
- An operator needs to know what a token did: record each token's requests.
