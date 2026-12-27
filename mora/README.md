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
- `rslib/src/mora/` (new), `rslib/src/lib.rs`: the domain layer of the
  collection API (`/core/v1`) over a user's server collection: the day pack
  (a queue per top-level deck, built as Anki builds it when the deck is
  opened, with button intervals and FSRS state), the device's UTC offset
  as the collection's `localOffset`, card renders (`render.rs`) with sound and
  the type-in answer taken out of the HTML, and notes for the editor
  (`notes.rs`).
- `rslib/src/mora/history.rs` (new): a search for cards with their last
  answers and a summary of a deck over the last days, for a lesson with an
  agent.
- `rslib/src/mora/settings.rs` (new): study settings of one deck, changed
  without touching the decks that share its preset.
- `rslib/src/scheduler/queue/mod.rs`: the queue iterator is visible inside
  rslib, for the day pack.
- `rslib/src/mora/ops.rs` (new): the op log, the single write path of the
  API. Each op (answer, bury, suspend, flag, add or edit a note, create,
  rename or delete a deck, change its settings) runs in its own transaction and stamps the
  object with the time of the action; an object changed after that time
  wins. Results are kept by op id in `core.db` next to the collection,
  attached to the collection's database and written in the same
  transaction, so that a repeated op is not applied twice. (SQLite commits
  the two files one after the other: a crash exactly in between can make a
  repeat apply again.)
- `rslib/src/template.rs`, `rslib/src/notetype/render.rs`: a render may be
  given its own text for `{{FrontSide}}`. `rslib/src/typeanswer.rs`: the
  clean-up of the expected answer is visible inside rslib.
- `rslib/src/scheduler/bury_and_suspend.rs`, `rslib/src/decks/name.rs`:
  three inner functions are visible inside rslib, for the op log.
- `rslib/src/scheduler/answering/mora.rs` (new), `answering/mod.rs`,
  `answering/learning.rs`: answering a card at a given moment. An answer
  that reaches the server late is scheduled from the time it was made, and
  the card's `mtime` is that time. An answer older than the card's last
  change loses: it goes into the review history only. An answer from an
  earlier day does not touch today's deck counters or bury siblings. An
  answer older than the collection counts for its first day.
- `rslib/src/sync/http_server/mora.rs` (new), `http_server/mod.rs`: running an
  operation on a user's collection next to Anki sync. The operation waits
  for an active sync session to end instead of aborting it, and gives up
  after a timeout. A blocking variant for the API checks whether the
  collection file exists: a read never creates an empty collection. The
  day boundary is computed anew for each operation, as a sync may have
  changed the config it comes from. A panic in an operation closes that
  user's collection and leaves the others working. A user can be deleted
  whole: their folder leaves `users/` in one step, then its files go.
- Same files: a server whose users are named by the `X-Mora-User` header
  instead of `SYNC_USER*` accounts. The host key of a request is not
  checked (the gateway did that), `hostKey` login is refused, a user's
  folder `users/<uuid>/` appears on their first request. Collections idle
  for 5 minutes are closed.
- `rslib/src/import_export/package/apkg/import/mora.rs` (new): adding an
  Anki package to a server collection: limits on what it unpacks to, media
  registered in the server's media database, a clash of media names never
  overwrites a file. In `import/mod.rs`, `import/media.rs`, `apkg/mod.rs` and
  `package/mod.rs` only the visibility changes.
- `rslib/src/sync/media/database/server/entry/mora.rs` (new), `entry/mod.rs`:
  registering files that did not come by media sync.
- `rslib/src/sync/http_server/mora.rs`, `http_server/mod.rs`: a user is lent
  to an import, so that a long one does not hold the lock of all users. Anki
  gets 409 meanwhile, the API waits.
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

## Collection API

`/core/v1` by the contract [`mora/api/core-api.yaml`](api/core-api.yaml);
conventions (errors, ids, time, the op log) are in its description. Built:

| Route | |
|---|---|
| `POST`, `GET`, `DELETE /core/v1/collection` | Create from a template, info, delete all the user's data |
| `GET /core/v1/today` | Day pack, `?deck_id=` for one exact queue |
| `POST /core/v1/cards/render` | HTML of up to 200 cards |
| `GET /core/v1/cards` | Card search by text, state, tag and deck, with the last answers |
| `GET /core/v1/stats` | How a deck was studied over the last days |
| `GET /core/v1/decks/{id}/settings` | New cards and reviews per day, target retention |
| `GET /core/v1/decks`, `GET /core/v1/notetypes`, `GET /core/v1/notes/{id}` | Decks with counts, note types, a note with its cards |
| `POST /core/v1/notes/preview`, `POST /core/v1/notes/duplicates` | For the note editor |
| `GET /core/v1/notetypes/{id}/css`, `GET /core/v1/media/{name}` | What a render refers to, with `ETag` |
| `POST /core/v1/imports` | Add an `.apkg` or `.colpkg` |
| `POST /core/v1/ops` | Op log: a result per op |

- A user without `users/<uuid>/collection.anki2` gets 404 on every route
  but `POST /core/v1/collection`; a read never creates the file.
- `DELETE /core/v1/collection` moves `users/<uuid>/` to `deleted/` and
  removes it there. It aborts an Anki sync session instead of waiting. After
  a crash halfway, the next call removes what is left. The core remembers
  nothing about the user: a later request can create a new collection.
- An operation that meets an Anki sync session waits for it up to 10 s,
  then 503 `collection_busy` with `Retry-After`.
- `X-Mora-Utc-Offset` (minutes east of UTC) is stored as the collection's
  `localOffset` before the operation; the day boundary follows it. Only
  routes whose contract has the header store it.
- `decks` leaves out an empty Default deck, as Anki does, unless cards of
  it are in a filtered deck or `deck_id` asks for it.
- Each request is logged with its time and the gateway's `X-Request-Id`.

Differences from the contract, until the missing piece exists:

- Templates `intro-ru` and `intro-en` give an empty collection, like
  `empty`: the intro deck is not made yet.
- `render_key` is a hash of what the render shows (note text and tags, note
  type, home deck name, flag), not of the `mtime` of card and deck: an
  answer moves those for the whole deck, and every card would be rendered
  again.
- `deck.delete` takes no snapshot first: collection snapshots come with
  backups.
- `include_before` (stage 5) is accepted and ignored.

Op log details beyond the contract:

- An op whose type is unknown or whose fields do not fit its type is
  `rejected` with reason `invalid`; the batch goes on. A batch that is not
  an array of 1–500 objects with `op_id` (UUID), `type` and `at` is 400.
- `note.add` refuses an empty first field or a broken cloze, as the Anki
  editor does (`invalid`); a duplicate is added.
- `card.unsuspend` of a card that is not suspended changes nothing, and so
  does `card.bury` made on an earlier study day: a bury ends with its day.
- What an answer changes besides its card (deck counters, buried siblings,
  the leech tag) gets the answer's time as `mtime` too, unless the object
  was changed later: the user's next change does not lose to it.
- An op that rslib refuses for any reason is `rejected`, a broken database
  constraint included. Only a database or disk error that may pass fails
  the batch (500), and the batch can be sent again. A bug that panics in an
  op also answers 500, on each retry: look for it in the log.
- An `at` replaced by the core's time (more than a minute ahead) is never
  earlier than the ops before it in the batch.
- `op_id`s are kept in `core.db` without a time limit. The file stays when
  Anki uploads a whole collection over this one: a repeat of an op applied
  before that still answers `applied`.

Deck settings (`deck.update_settings`):

- A setting the deck overrides in Anki ("this deck") is changed there, the
  rest in its preset. A preset that decks outside this one use is copied
  first, under the deck's name. Nothing to change, no copy.
- `superseded` only if the preset was changed later: the `mtime` of the deck
  itself moves with every answer.
- Anki keeps the target retention on each card too. It is updated there
  without a new `mtime`, unlike on the desktop: otherwise answers given
  offline before the change would lose to it.
- As with any change of a deck, an Anki client with later unsynced changes
  of the same deck (answers count) wins, and the deck stays on its old
  preset.

Import details beyond the contract:

- One package at a time for the whole server; the next one waits. The package
  is unpacked in the system's temporary folder, up to 1 GiB.
- Note types are never merged: one with the same id and other fields comes
  under a new id. The collection's schema does not change, so an Anki client
  gets the deck by a normal sync.
- Undo does not reach back over an import.
- Files over 100 MB and empty ones stay out of media sync, as in Anki.

Card search reads the text of every note, about 0.1 s for 20,000 notes:
Anki's own search looks into the HTML and folds the case of Latin letters
only.

A preview has no renders when `note.add` would refuse the text, and is 422
when it would refuse the note type, deck or a field name, or when the
cards are over 32 MB of HTML together. Duplicates of an unknown note type or
without its first field are an empty list.

Render details beyond the contract:

- `{{FrontSide}}` on the answer keeps the question's `[anki:play:q:N]`
  markers, as in Anki: a sound of the question is listed once, with side `q`.
- `media` also lists files the note type's CSS refers to (`_font.ttf`).
- `[latex]` becomes the image Anki makes on the desktop
  (`latex-<hash>.png`); the core makes no images itself.
- A card whose template fails renders the error text, as in Anki.
- `type:ci:` (ignore case) has no field in the contract and is dropped.
- `scripts: strip` passes the HTML through an HTML parser (ammonia) and
  keeps only elements that cannot run scripts: `<script>`, `<iframe>`,
  `<object>`, forms and SVG animation go, and so do `on*` attributes and
  `javascript:` URLs. `{{hint:…}}` becomes `<details>`, as it opens by a
  script. The CSS is not touched.
- Media names in the HTML are URL-encoded, as on the desktop
  (`my%20image.png`); `media` has the names of the files (`my image.png`).
- Over 32 MB of HTML in one response is 413 `too_large`: ask for fewer
  cards.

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
