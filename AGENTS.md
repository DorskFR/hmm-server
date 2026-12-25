# hmm-server

This project follows kihon (`~/Documents/kihon`, from `github.com/DorskFR/kihon`). The rules below are specific to this project and override kihon.

## Project

- Ingest server for `@dorsk/hmm` feedback reports: validates, scrubs and stores them in Postgres and S3, with an admin API, a
  web UI and webhooks.
- Stack: Rust (axum, sqlx, object_store) and a Svelte 5 + Tsumikit admin UI in `ui/`. HTTP contract: `docs/admin-api.md`.
- Commands: `make db/up`, `make test`, `make lint`, `make fmt` (nightly rustfmt), `make db/down`; in `ui/`: `npm run check`,
  `npm run lint`, `npm test` (Playwright), `npm run dev:mock`.
- Release: `version` in `Cargo.toml`, then a `v<version>` tag: the release workflow pushes
  `ghcr.io/dorskfr/hmm-server:<version>`. Migrations are applied at start.
- Tracker: YouTrack `HMM`.

## Rules

- `make test` needs `make db/up` first. Plain `cargo test` without `DATABASE_URL_TEST` skips the database tests and still
  passes.
- `schema/envelope.v1.json` is the client's published schema. Refresh it with `make schema`, never by hand; CI fails when they
  differ.
- Only the admin listener believes `x-forwarded-client-cert`. The public one must keep ignoring it.
- Admin requests signed in by certificate that are not `GET` or `HEAD` need `x-hmm-admin: 1` or a same-origin fetch.
- Screenshots are uploaded inside the report's transaction, so a report that fails leaves no object behind.
- Every stored field is untrusted input. Only the SHA-256 of an API key is stored.
