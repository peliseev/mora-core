# mora-core

The open core of Mora, a learning platform with personal AI agents and an
Anki-compatible iOS client. mora-core is a multi-tenant Anki sync server and
the collection API (`/core/v1`) that the Mora gateway calls.

This repository is a fork of [Anki](https://github.com/ankitects/anki).
Branch `mora` starts at Anki tag `26.11`. Mora is not affiliated with or
endorsed by Ankitects Pty Ltd, the maker of Anki.

## License

GNU AGPL, version 3 or later, as Anki itself (see [LICENSE](../LICENSE)).
The hosted Mora service runs this code; under AGPL section 13 its users get
the source from this repository at the commit their server runs. Every image
`ghcr.io/peliseev/mora-core:sha-<commit>` is built from that commit.

## Changes from Anki 26.11

Modified for Mora, starting 2026-12-20:

- `mora/` (new): the `mora-core` binary, its image and CI, and the API
  contract `mora/api/core-api.yaml`.
- `rslib/src/scheduler/answering/mora.rs` (new), `answering/mod.rs`,
  `answering/learning.rs`: answering a card at a given moment. An answer
  that reaches the server late is scheduled from the time it was made, and
  the card's `mtime` is that time. An answer older than the card's last
  change loses: it goes into the review history only. An answer from an
  earlier day does not touch today's deck counters or bury siblings.
- `rslib/src/sync/http_server/mora.rs` (new), `http_server/mod.rs`: running an
  operation on a user's collection next to Anki sync. The operation waits
  for an active sync session to end instead of aborting it, and gives up
  after a timeout.
- Same files: a server whose users are named by the `X-Mora-User` header
  instead of `SYNC_USER*` accounts. The host key of a request is not
  checked (the gateway did that), `hostKey` login is refused, a user's
  folder `users/<uuid>/` appears on their first request. Collections idle
  for 5 minutes are closed.
- `rslib/src/sync/http_server/user.rs`: the time of a user's last sync
  request, so that a dead sync session is aborted after 2 minutes, and of
  the last use of the collection.
- `.github/`: upstream workflows and dependabot removed; `mora.yml` added.
- `Cargo.toml`, `Cargo.lock`: the `mora` crate in the workspace.
- `.dockerignore`: build context without `.git` and `.env` files.
- `README.md`: modification notice.

On the upstream code path (`answer_card`) behaviour is unchanged: the new
time argument is always "now" there.

## Run

```sh
openssl rand -hex 32 | sed 's/^/MORA_SERVICE_SECRET=/' > mora/.env
docker compose -f mora/compose.example.yaml up --wait
curl -s localhost:8080/health
```

| Variable | Default | Meaning |
|---|---|---|
| `MORA_SERVICE_SECRET` | required, 16+ chars | Expected in `X-Mora-Service` on every route but `/health` |
| `MORA_PORT` | `8080` | Listen port |
| `MORA_DATA` | `/data` | Collections: `users/<uuid>/collection.anki2`, media next to it |
| `SYNC_USER1`, `SYNC_USER2`, … | unset | Development only: the stock Anki sync accounts (`user:password`) instead of `X-Mora-User` |

Every route except `GET /health` checks the headers before anything else:
missing or wrong `X-Mora-Service` gives 401 `service_unauthorized`, missing
or non-UUID `X-Mora-User` gives 401 `user_invalid`. Routes of `/core/v1`
that are not built yet answer 503 `unavailable`.

Anki sync (`/sync/*`, `/msync/*`) serves the collection of the user in
`X-Mora-User`. The gateway checks Anki's host key and issues it on
`/sync/hostKey`; the core answers `hostKey` with 403.

## Develop

Needs Rust (version from `rust-toolchain.toml`), `protoc` and the
translation submodules:

```sh
git submodule update --init --depth 1 ftl/core-repo ftl/qt-repo
export PROTOC=$(which protoc)
cargo test -p mora-core
cargo test -p anki --lib mora
```

Tests under `mora` in rslib are also the experiments that shaped the core
API: writes on the server collection reach a desktop client by a normal
sync, late answers, history-only answers, and waiting for a sync session.

## Updating from Anki

Merge the next Anki release tag into `mora`. Mora changes sit in new files
where possible, so that conflicts stay small.
