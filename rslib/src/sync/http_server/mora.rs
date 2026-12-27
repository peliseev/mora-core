// Copyright: Anki Software, LLC and contributors
// Modified for Mora (mora-core), 2026-12-20.
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Mora: run an operation on a user's server collection next to Anki sync.
//!
//! Upstream handlers reach the collection through User::with_col(), which
//! aborts an Anki sync session in progress. An API operation of the core
//! must not break a user's sync: it waits for the session to end instead,
//! and gives up with Busy after a timeout.
//!
//! Users of a Mora server (`mora_new`) are named by the `X-Mora-User` header
//! that the gateway has checked, instead of `SYNC_USER*` accounts and Anki's
//! host key. A user's folder appears on their first request.

use std::collections::hash_map::Entry;
use std::panic::catch_unwind;
use std::panic::AssertUnwindSafe;
use std::time::Duration;
use std::time::Instant;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;

use super::*;
use crate::collection::Collection;
use crate::import_export::package::mora::MoraImport;
use crate::import_export::package::mora::MoraPackage;

/// A sync session with no request for this long is taken as dead: the
/// client lost the network or gave up. Upstream keeps such a session until
/// the same user's next sync. Anki's requests in a session follow each other
/// within seconds.
pub const MORA_STALE_SYNC: Duration = Duration::from_secs(120);

/// A collection with no request for this long is closed. Longer than
/// MORA_STALE_SYNC, so that no live sync session is cut.
pub const MORA_IDLE: Duration = Duration::from_secs(300);

/// How often an operation that waits for a sync session looks again.
const MORA_POLL: Duration = Duration::from_millis(20);

tokio::task_local! {
    /// X-Mora-User of the request being served, set by mora_user_router().
    static MORA_USER: String;
}

#[derive(Debug)]
pub enum MoraColError {
    /// No such user on this server.
    NoUser,
    /// An Anki sync session was still active when the timeout ran out.
    Busy,
    /// The collection could not be opened.
    Open(String),
    /// The operation itself failed.
    Op(crate::error::AnkiError),
    /// MoraOpen::Existing: the user has no collection file.
    NoCollection,
    /// MoraOpen::Create: the collection file exists already.
    Exists,
}

/// Whether an operation may create the user's collection file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoraOpen {
    /// Open the file, creating an empty collection if there is none, as
    /// Anki sync does.
    Any,
    /// Only an existing file: a read or a change of the API.
    Existing,
    /// Only a new file: creating the collection.
    Create,
}

impl SimpleServer {
    /// A server whose users come from the `X-Mora-User` header, under
    /// `<base_folder>/users/<uuid>/`. Serve it with mora_user_router().
    /// Anki's own login (`hostKey`) is refused: Mora accounts serve it.
    pub fn mora_new(base_folder: &Path) -> SimpleServer {
        SimpleServer {
            state: Mutex::new(SimpleServerInner {
                users: Default::default(),
                mora_lent: Default::default(),
            }),
            mora_users: Some(base_folder.join("users")),
        }
    }

    /// Run `op` on the user's collection once no sync session is active,
    /// waiting up to `timeout`. The session is never aborted. `hkey` is the
    /// user's UUID on a server from mora_new().
    pub async fn mora_with_col<F, T>(
        &self,
        hkey: &str,
        timeout: Duration,
        op: F,
    ) -> Result<T, MoraColError>
    where
        F: FnOnce(&mut Collection) -> crate::error::Result<T>,
    {
        let deadline = Instant::now() + timeout;
        let mut op = Some(op);
        loop {
            if let Some(out) = self.mora_try_col(hkey, MoraOpen::Any, &mut op) {
                return out;
            }
            if Instant::now() >= deadline {
                return Err(MoraColError::Busy);
            }
            tokio::time::sleep(MORA_POLL).await;
        }
    }

    /// As mora_with_col(), for a blocking thread (`spawn_blocking`): the
    /// collection work itself blocks. `open` says whether the collection
    /// file must exist or must not.
    pub fn mora_with_col_blocking<F, T>(
        &self,
        hkey: &str,
        timeout: Duration,
        open: MoraOpen,
        op: F,
    ) -> Result<T, MoraColError>
    where
        F: FnOnce(&mut Collection) -> crate::error::Result<T>,
    {
        let deadline = Instant::now() + timeout;
        let mut op = Some(op);
        loop {
            if let Some(out) = self.mora_try_col(hkey, open, &mut op) {
                return out;
            }
            if Instant::now() >= deadline {
                return Err(MoraColError::Busy);
            }
            std::thread::sleep(MORA_POLL);
        }
    }

    /// Merge a package into the user's collection. Waits for a sync session
    /// as mora_with_col_blocking() does.
    ///
    /// An import may take long, so it does not hold the lock of the whole
    /// server: the user is taken out of it for that time. Their other
    /// operations wait, and Anki is told of a conflict and tries later.
    pub fn mora_import_blocking(
        &self,
        hkey: &str,
        timeout: Duration,
        package: MoraPackage,
    ) -> Result<MoraImport, MoraColError> {
        let deadline = Instant::now() + timeout;
        let mut user = loop {
            // The checks and the opening of any other operation.
            let mut ready = Some(|_: &mut Collection| Ok(()));
            {
                let mut state = self.state.lock().unwrap();
                if let Some(out) =
                    self.mora_try_col_locked(&mut state, hkey, MoraOpen::Existing, &mut ready)
                {
                    out?;
                    state.mora_lent.insert(hkey.to_string());
                    break state.users.remove(hkey).unwrap();
                }
            }
            if Instant::now() >= deadline {
                return Err(MoraColError::Busy);
            }
            std::thread::sleep(MORA_POLL);
        };
        // No early return from here on: the user must come back.
        let out = catch_unwind(AssertUnwindSafe(|| {
            let media = &mut user.media;
            user.col.as_mut().unwrap().mora_import_package(
                package,
                &media.media_folder,
                &mut media.db,
            )
        }));
        if out.is_err() {
            user.col = None;
        }
        user.mora_last_used = Instant::now();
        let mut state = self.state.lock().unwrap();
        state.mora_lent.remove(hkey);
        state.users.insert(hkey.to_string(), user);
        match out {
            Ok(out) => out.map_err(MoraColError::Op),
            Err(_) => Err(MoraColError::Open("the import panicked".into())),
        }
    }

    /// One attempt: None while a sync session is active.
    fn mora_try_col<F, T>(
        &self,
        hkey: &str,
        open: MoraOpen,
        op: &mut Option<F>,
    ) -> Option<Result<T, MoraColError>>
    where
        F: FnOnce(&mut Collection) -> crate::error::Result<T>,
    {
        let mut state = self.state.lock().unwrap();
        self.mora_try_col_locked(&mut state, hkey, open, op)
    }

    fn mora_try_col_locked<F, T>(
        &self,
        state: &mut SimpleServerInner,
        hkey: &str,
        open: MoraOpen,
        op: &mut Option<F>,
    ) -> Option<Result<T, MoraColError>>
    where
        F: FnOnce(&mut Collection) -> crate::error::Result<T>,
    {
        if state.mora_lent.contains(hkey) {
            return None;
        }
        if let (Some(users_dir), MoraOpen::Existing) = (&self.mora_users, open) {
            // No folder and no slot for a user who has nothing yet.
            if is_uuid(hkey)
                && !state.users.contains_key(hkey)
                && !users_dir.join(hkey).join("collection.anki2").exists()
            {
                return Some(Err(MoraColError::NoCollection));
            }
        }
        let user = match &self.mora_users {
            Some(users_dir) => match user_by_uuid(state, users_dir, hkey) {
                Ok(user) => user,
                Err(e) => return Some(Err(MoraColError::Open(format!("{e:?}")))),
            },
            None => match state.users.get_mut(hkey) {
                Some(user) => user,
                None => return Some(Err(MoraColError::NoUser)),
            },
        };
        user.mora_last_used = Instant::now();
        if user.sync_state.is_some() && user.mora_last_seen.elapsed() > MORA_STALE_SYNC {
            user.abort_stateful_sync_if_active();
        }
        if user.sync_state.is_some() {
            return None;
        }
        let exists = user.col.is_some() || user.folder.join("collection.anki2").exists();
        match (open, exists) {
            (MoraOpen::Existing, false) => return Some(Err(MoraColError::NoCollection)),
            (MoraOpen::Create, true) => return Some(Err(MoraColError::Exists)),
            _ => {}
        }
        if let Err(e) = user.ensure_col_open() {
            return Some(Err(MoraColError::Open(format!("{e:?}"))));
        }
        let op = op.take().unwrap();
        let col = user.col.as_mut().unwrap();
        // Anki sync writes the config (localOffset, the rollover hour) past
        // this cache, and the collection stays open between requests.
        col.state.scheduler_info = None;
        // A panic would poison the lock of the whole server, for all users.
        let out = catch_unwind(AssertUnwindSafe(|| op(col)));
        Some(match out {
            Ok(out) => out.map_err(MoraColError::Op),
            Err(_) => {
                // Whatever it left half done goes with the collection's
                // caches and its open transaction.
                user.col = None;
                Err(MoraColError::Open("the operation panicked".into()))
            }
        })
    }

    /// The folder of a user of a server from mora_new(): their collection
    /// file, `media/` and `core.db`. None on a server with `SYNC_USER*`.
    pub fn mora_user_folder(&self, uuid: &str) -> Option<PathBuf> {
        self.mora_users
            .as_ref()
            .filter(|_| is_uuid(uuid))
            .map(|dir| dir.join(uuid))
    }

    /// Delete all the server keeps for a user of a server from mora_new():
    /// collection, media, `media.db` and `core.db`. An Anki sync session in
    /// progress is aborted, a running operation finishes first. Returns
    /// whether there was anything to delete.
    ///
    /// The folder is first moved to `<base_folder>/deleted/`, in one step and
    /// under the lock of the server: from then on the user has nothing.
    /// Removing the files may take long and goes without the lock. If it
    /// fails or the process stops, the next call finishes the job.
    pub fn mora_delete_user(&self, uuid: &str) -> std::io::Result<bool> {
        let users_dir = self
            .mora_users
            .as_ref()
            .filter(|_| is_uuid(uuid))
            .ok_or_else(|| std::io::Error::other("no such user on this server"))?;
        let deleted_dir = users_dir.with_file_name("deleted");
        {
            let mut state = loop {
                let state = self.state.lock().unwrap();
                if !state.mora_lent.contains(uuid) {
                    break state;
                }
                drop(state);
                std::thread::sleep(MORA_POLL);
            };
            // Closes the collection and the media database.
            state.users.remove(uuid);
            let folder = users_dir.join(uuid);
            if folder.exists() {
                std::fs::create_dir_all(&deleted_dir)?;
                // Left over from an interrupted call: take the next name.
                let target = (0..)
                    .map(|n| deleted_dir.join(format!("{uuid}.{n}")))
                    .find(|path| !path.exists())
                    .unwrap();
                std::fs::rename(&folder, target)?;
            }
        }
        let entries = match std::fs::read_dir(&deleted_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let mut found = false;
        for entry in entries {
            let entry = entry?;
            // A UUID has a fixed length: no other user's name starts with it.
            if entry.file_name().to_string_lossy().starts_with(uuid) {
                found = true;
                match std::fs::remove_dir_all(entry.path()) {
                    // A second call at the same time was faster.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    done => done?,
                }
            }
        }
        Ok(found)
    }

    /// The Anki sync routes (`/sync`, `/msync`) of this server, for a caller
    /// that builds its own HTTP server around them.
    /// Serve it with connect info: the client address is logged.
    pub fn mora_sync_router(server: Arc<SimpleServer>) -> Router {
        Router::new()
            .nest("/sync", collection_sync_router())
            .nest("/msync", media_sync_router())
            .with_state(server)
            .layer(DefaultBodyLimit::max(*MAXIMUM_SYNC_PAYLOAD_BYTES))
            .layer(ClientIpSource::ConnectInfo.into_extension())
    }

    /// The sync routes of a server from mora_new(): the user is the
    /// `X-Mora-User` header, the host key of the request is not checked.
    /// A request without the header gets 403.
    pub fn mora_user_router(server: Arc<SimpleServer>) -> Router {
        Self::mora_sync_router(server).layer(middleware::from_fn(with_mora_user))
    }

    /// Close collections not used for `idle`. On a server from mora_new()
    /// the user is dropped whole, media database included, and comes back
    /// on their next request.
    pub fn mora_close_idle(&self, idle: Duration) {
        let multi_user = self.mora_users.is_some();
        let mut state = self.state.lock().unwrap();
        state.users.retain(|_, user| {
            if user.mora_last_used.elapsed() < idle {
                return true;
            }
            user.abort_stateful_sync_if_active();
            user.col = None;
            !multi_user
        });
    }

    /// As make_server(), but also returns the server, so that the caller
    /// can reach users' collections.
    pub async fn mora_make_server(
        config: SyncServerConfig,
    ) -> error::Result<(SocketAddr, ServerFuture, Arc<SimpleServer>), Whatever> {
        let server = Arc::new(
            SimpleServer::new(&config.base_folder).whatever_context("unable to create server")?,
        );
        let address = &format!("{}:{}", config.host, config.port);
        let listener = TcpListener::bind(address)
            .await
            .with_whatever_context(|_| format!("couldn't bind to {address}"))?;
        let addr = listener.local_addr().unwrap();
        let router = with_logging_layer(
            Router::new()
                .nest("/sync", collection_sync_router())
                .nest("/msync", media_sync_router())
                .route("/health", get(health_check_handler))
                .with_state(server.clone())
                .layer(DefaultBodyLimit::max(*MAXIMUM_SYNC_PAYLOAD_BYTES))
                .layer(config.ip_header.into_extension()),
        );
        let future = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future();
        Ok((addr, Box::pin(future), server))
    }
}

async fn with_mora_user(req: Request, next: Next) -> Response {
    let user = req
        .headers()
        .get("x-mora-user")
        .and_then(|v| v.to_str().ok())
        .filter(|u| is_uuid(u))
        .map(str::to_ascii_lowercase);
    match user {
        Some(user) => MORA_USER.scope(user, next.run(req)).await,
        None => (StatusCode::FORBIDDEN, "missing X-Mora-User").into_response(),
    }
}

/// The user named by X-Mora-User of the request being served.
pub(super) fn request_user<'a>(
    state: &'a mut SimpleServerInner,
    users_dir: &Path,
) -> HttpResult<&'a mut User> {
    let uuid = MORA_USER
        .try_with(Clone::clone)
        .ok()
        .or_forbidden("no X-Mora-User")?;
    user_by_uuid(state, users_dir, &uuid)
}

/// The user's slot, made with their folder on first use.
fn user_by_uuid<'a>(
    state: &'a mut SimpleServerInner,
    users_dir: &Path,
    uuid: &str,
) -> HttpResult<&'a mut User> {
    if !is_uuid(uuid) {
        None.or_forbidden("user is not a UUID")?;
    }
    if state.mora_lent.contains(uuid) {
        // Anki shows it as "try again later".
        None.or_conflict("an import is running")?;
    }
    match state.users.entry(uuid.to_string()) {
        Entry::Occupied(e) => Ok(e.into_mut()),
        Entry::Vacant(e) => {
            let folder = users_dir.join(uuid);
            create_dir_all(&folder).or_internal_err("create user folder")?;
            let media = ServerMediaManager::new(&folder)?;
            let now = Instant::now();
            Ok(e.insert(User {
                name: uuid.to_string(),
                password_hash: String::new(),
                col: None,
                sync_state: None,
                media,
                folder,
                mora_last_seen: now,
                mora_last_used: now,
            }))
        }
    }
}

/// Canonical UUID text: 8-4-4-4-12 hex digits. It names a folder, so
/// nothing else gets through.
fn is_uuid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod test {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use reqwest::Client;
    use reqwest::Url;
    use tempfile::tempdir;
    use tempfile::TempDir;

    use super::*;
    use crate::card::CardType;
    use crate::collection::CollectionBuilder;
    use crate::prelude::*;
    use crate::scheduler::answering::MoraAnswer;
    use crate::scheduler::answering::Rating;
    use crate::sync::collection::normal::NormalSyncer;
    use crate::sync::collection::normal::SyncActionRequired;
    use crate::sync::http_client::HttpSyncClient;
    use crate::sync::login::SyncAuth;

    const USER: &str = "user:pass";

    struct Ctx {
        _server_dir: TempDir,
        client_dir: TempDir,
        server: Arc<SimpleServer>,
        client: HttpSyncClient,
        auth: SyncAuth,
        hkey: String,
    }

    impl Ctx {
        async fn new() -> Ctx {
            let server_dir = tempdir().unwrap();
            std::env::set_var("SYNC_USER1", USER);
            let (addr, fut, server) = SimpleServer::mora_make_server(SyncServerConfig {
                host: "127.0.0.1".parse().unwrap(),
                port: 0,
                base_folder: server_dir.path().into(),
                ip_header: default_ip_header(),
            })
            .await
            .unwrap();
            tokio::spawn(fut);
            let hkey = derive_hkey(USER);
            let auth = SyncAuth {
                hkey: hkey.clone(),
                endpoint: Some(Url::try_from(format!("http://{addr}/").as_str()).unwrap()),
                io_timeout_secs: None,
            };
            let client = HttpSyncClient::new(auth.clone(), Client::new());
            Ctx {
                _server_dir: server_dir,
                client_dir: tempdir().unwrap(),
                server,
                client,
                auth,
                hkey,
            }
        }

        fn client_col(&self) -> Collection {
            CollectionBuilder::new(self.client_dir.path().join("collection.anki2"))
                .with_desktop_media_paths()
                .build()
                .unwrap()
        }

        /// Client collection with `n` Basic notes, uploaded to the server.
        async fn uploaded(&self, n: usize) -> Vec<NoteId> {
            let mut col = self.client_col();
            let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
            let mut ids = vec![];
            for i in 0..n {
                let mut note = nt.new_note();
                note.set_field(0, format!("front {i}")).unwrap();
                note.set_field(1, format!("back {i}")).unwrap();
                col.add_note(&mut note, DeckId(1)).unwrap();
                ids.push(note.id);
            }
            // The cards existed long before any answer in the tests.
            for cid in col.storage.get_all_card_ids().unwrap() {
                let mut card = col.storage.get_card(cid).unwrap().unwrap();
                card.mtime = TimestampSecs(TimestampSecs::now().0 - 30 * 86400);
                col.storage.update_card(&card).unwrap();
            }
            col.full_upload(self.auth.clone(), Client::new())
                .await
                .unwrap();
            ids
        }

        async fn server_col<F, T>(&self, op: F) -> T
        where
            F: FnOnce(&mut Collection) -> crate::error::Result<T>,
        {
            self.server
                .mora_with_col(&self.hkey, Duration::from_secs(10), op)
                .await
                .unwrap()
        }
    }

    fn first_card(col: &Collection, nid: NoteId) -> CardId {
        col.storage
            .all_card_ids_of_note_in_template_order(nid)
            .unwrap()[0]
    }

    // Experiment: writes through rslib on the server collection (server
    // mode) reach the client by a normal sync, without a full sync.
    #[tokio::test(flavor = "multi_thread")]
    async fn server_writes_reach_client_by_normal_sync() {
        let ctx = Ctx::new().await;
        let nids = ctx.uploaded(2).await;
        let at = TimestampSecs(TimestampSecs::now().0 - 3600);

        let (scm_before, answered_card, kept_card) = ctx
            .server_col(|col| {
                let scm = col.storage.get_collection_timestamps()?.schema_change;
                let answered = first_card(col, nids[0]);
                let kept = first_card(col, nids[1]);
                // Answer an hour ago, computed by the server.
                col.mora_answer_card_at(&MoraAnswer {
                    card_id: answered,
                    rating: Rating::Good,
                    answered_at: TimestampMillis(at.0 * 1000),
                    milliseconds_taken: 4000,
                })?;
                // A losing answer: history only.
                col.mora_add_review_only(&MoraAnswer {
                    card_id: kept,
                    rating: Rating::Again,
                    answered_at: TimestampMillis(at.0 * 1000 + 1),
                    milliseconds_taken: 2000,
                })?;
                // Edit a field.
                let mut note = col.storage.get_note(nids[1])?.unwrap();
                note.set_field(1, "edited on server")?;
                col.update_note(&mut note)?;
                // Add a note.
                let nt = col.get_notetype_by_name("Basic")?.unwrap();
                let mut new_note = nt.new_note();
                new_note.set_field(0, "added on server")?;
                col.add_note(&mut new_note, DeckId(1))?;
                Ok((scm, answered, kept))
            })
            .await;

        let scm_after = ctx
            .server_col(|col| Ok(col.storage.get_collection_timestamps()?.schema_change))
            .await;
        assert_eq!(scm_before, scm_after, "schema untouched");

        let mut col = ctx.client_col();
        let kept_before = format!("{:?}", col.storage.get_card(kept_card).unwrap().unwrap());
        let out = NormalSyncer::new(&mut col, ctx.client.clone())
            .sync()
            .await
            .unwrap();
        assert!(
            !matches!(out.required, SyncActionRequired::FullSyncRequired { .. }),
            "{out:?}"
        );

        let card = col.storage.get_card(answered_card).unwrap().unwrap();
        assert_eq!(card.mtime, at);
        assert_eq!(card.ctype, CardType::Learn);
        let revlog = col
            .storage
            .get_revlog_entries_for_card(answered_card)
            .unwrap();
        assert_eq!(revlog.len(), 1);
        assert_eq!(revlog[0].id.0, at.0 * 1000);

        let kept_revlog = col.storage.get_revlog_entries_for_card(kept_card).unwrap();
        assert_eq!(kept_revlog.len(), 1, "losing answer reached the client");
        let kept_after = col.storage.get_card(kept_card).unwrap().unwrap();
        assert_eq!(
            kept_before,
            format!("{kept_after:?}"),
            "losing answer kept the card"
        );

        let note = col.storage.get_note(nids[1]).unwrap().unwrap();
        assert_eq!(note.fields()[1], "edited on server");
        let found = col
            .search_notes_unordered("front:\"added on server\"")
            .unwrap();
        assert_eq!(found.len(), 1);
    }

    // The day boundary comes from the config, which a sync writes past the
    // cached timing of the open server collection.
    #[tokio::test(flavor = "multi_thread")]
    async fn day_boundary_follows_a_synced_config() {
        let ctx = Ctx::new().await;
        ctx.uploaded(1).await;
        let mut col = ctx.client_col();
        let mut cutoffs = vec![];
        for rollover in [9, 11] {
            // Anki sees a change by a later mtime, in milliseconds.
            tokio::time::sleep(Duration::from_millis(5)).await;
            col.transact_no_undo(|col| col.set_v2_rollover(rollover))
                .unwrap();
            let out = NormalSyncer::new(&mut col, ctx.client.clone())
                .sync()
                .await
                .unwrap();
            assert!(matches!(out.required, SyncActionRequired::NoChanges));
            let timing = ctx.server_col(|col| col.timing_today()).await;
            cutoffs.push(timing.next_day_at.0);
        }
        let moved = (cutoffs[1] - cutoffs[0]).rem_euclid(86_400);
        assert_eq!(moved, 2 * 3600);
    }

    // The op log of the API (rslib/src/mora/ops.rs) on the server
    // collection: changes reach the client by a normal sync, with the
    // times of the actions, and the schema is untouched.
    #[tokio::test(flavor = "multi_thread")]
    async fn ops_reach_client_by_normal_sync() {
        use serde_json::json;

        use crate::mora::mora_time;

        let ctx = Ctx::new().await;
        let nids = ctx.uploaded(2).await;
        let at = TimestampSecs::now().0 - 3600;
        // Notes of uploaded() are new: an edit "now" is later than them.
        let edited_at = TimestampSecs::now().0 + 1;
        let server_nids = nids.clone();
        let (scm_before, card, results) = ctx
            .server_col(move |col| {
                let nids = server_nids;
                let scm = col.storage.get_collection_timestamps()?.schema_change;
                let card = first_card(col, nids[0]);
                let basic = col.get_notetype_by_name("Basic")?.unwrap().id;
                let id = |n: u32| format!("0193e6a0-7c2a-7b11-9a1e-{n:012}");
                let results = col.mora_apply_ops(&[
                    json!({"op_id": id(1), "type": "card.answer", "at": mora_time(at),
                           "card_id": card.0, "rating": "good", "taken_ms": 4000}),
                    json!({"op_id": id(2), "type": "card.flag", "at": mora_time(at + 1),
                           "card_id": card.0, "flag": 2}),
                    json!({"op_id": id(3), "type": "note.update", "at": mora_time(edited_at),
                           "note_id": nids[1].0, "fields": {"Back": "edited by op"}}),
                    json!({"op_id": id(4), "type": "deck.create", "at": mora_time(at),
                           "name": "From the app"}),
                    json!({"op_id": id(5), "type": "note.add", "at": mora_time(at),
                           "temp_id": "t1", "notetype_id": basic.0, "deck_id": 1,
                           "fields": {"Front": "added by op"}}),
                ])?;
                Ok((scm, card, results))
            })
            .await;
        for r in &results {
            assert_eq!(r.status, "applied", "{r:?}");
        }
        let scm_after = ctx
            .server_col(|col| Ok(col.storage.get_collection_timestamps()?.schema_change))
            .await;
        assert_eq!(scm_before, scm_after, "schema untouched");

        let mut col = ctx.client_col();
        let out = NormalSyncer::new(&mut col, ctx.client.clone())
            .sync()
            .await
            .unwrap();
        assert!(
            !matches!(out.required, SyncActionRequired::FullSyncRequired { .. }),
            "{out:?}"
        );
        let synced = col.storage.get_card(card).unwrap().unwrap();
        assert_eq!(synced.mtime.0, at + 1);
        assert_eq!(synced.flags, 2);
        assert_eq!(synced.ctype, CardType::Learn);
        let note = col.storage.get_note(nids[1]).unwrap().unwrap();
        assert_eq!(note.fields()[1], "edited by op");
        assert_eq!(note.mtime.0, edited_at);
        assert!(col.storage.get_deck_id("From the app").unwrap().is_some());
        let added = col.search_notes_unordered("front:\"added by op\"").unwrap();
        assert_eq!(added.len(), 1);
    }

    // An imported deck, with a new note type and a picture, reaches the
    // client by a normal sync: Anki does not ask to choose a side.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_import_reaches_client_by_normal_sync() {
        use crate::import_export::package::mora::MoraPackageLimits;
        use crate::import_export::package::ExportAnkiPackageOptions;
        use crate::search::SearchNode;

        let ctx = Ctx::new().await;
        ctx.uploaded(1).await;

        let source = tempdir().unwrap();
        let mut col = CollectionBuilder::new(source.path().join("collection.anki2"))
            .with_desktop_media_paths()
            .build()
            .unwrap();
        std::fs::write(source.path().join("collection.media/pas.png"), "a dog").unwrap();
        // Same id as the client's Basic, other fields: it has to stay apart.
        let mut nt = (*col.get_notetype_by_name("Basic").unwrap().unwrap()).clone();
        nt.add_field("Example");
        col.update_notetype(&mut nt, false).unwrap();
        let mut note = nt.new_note();
        note.set_field(0, "pas <img src=pas.png>").unwrap();
        note.set_field(2, "Pas laje").unwrap();
        let deck = col.get_or_create_normal_deck("Srpski").unwrap().id;
        col.add_note(&mut note, deck).unwrap();
        let path = source.path().join("deck.apkg");
        let options = ExportAnkiPackageOptions {
            with_scheduling: true,
            with_deck_configs: true,
            with_media: true,
            legacy: false,
        };
        col.export_apkg(&path, options, SearchNode::WholeCollection, None)
            .unwrap();

        let scm = |col: &mut Collection| Ok(col.storage.get_collection_timestamps()?.schema_change);
        let scm_before = ctx.server_col(scm).await;
        let limits = MoraPackageLimits {
            collection_bytes: 100_000_000,
            total_bytes: 100_000_000,
        };
        let (server, hkey) = (ctx.server.clone(), ctx.hkey.clone());
        let done = tokio::task::spawn_blocking(move || {
            let package = MoraPackage::open(&path, limits).unwrap();
            server.mora_import_blocking(&hkey, Duration::from_secs(10), package)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!((done.cards_added, done.notes_added), (1, 1));
        assert_eq!(scm_before, ctx.server_col(scm).await, "schema untouched");

        let mut col = ctx.client_col();
        let out = NormalSyncer::new(&mut col, ctx.client.clone())
            .sync()
            .await
            .unwrap();
        assert!(
            !matches!(out.required, SyncActionRequired::FullSyncRequired { .. }),
            "{out:?}"
        );
        let found = col.search_notes_unordered("Example:\"Pas laje\"").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(col.storage.total_notes().unwrap(), 2);
        col.media()
            .unwrap()
            .sync_media(
                col.new_progress_handler(),
                ctx.auth.clone(),
                Client::new(),
                None,
            )
            .await
            .unwrap();
        let picture = ctx.client_dir.path().join("collection.media/pas.png");
        assert_eq!(std::fs::read_to_string(picture).unwrap(), "a dog");
    }

    // While an import has the user, the server goes on without them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lent_user_waits_and_others_do_not() {
        const LENT: &str = "0193e600-0000-7000-8000-000000000001";
        const OTHER: &str = "0193e600-0000-7000-8000-000000000002";
        let dir = tempdir().unwrap();
        let server = Arc::new(SimpleServer::mora_new(dir.path()));
        let ask = |user: &'static str, timeout| {
            let server = server.clone();
            tokio::task::spawn_blocking(move || {
                server.mora_with_col_blocking(user, timeout, MoraOpen::Any, |_| Ok(()))
            })
        };
        let short = Duration::from_millis(50);
        server.state.lock().unwrap().mora_lent.insert(LENT.into());
        assert!(matches!(
            ask(LENT, short).await.unwrap(),
            Err(MoraColError::Busy)
        ));
        ask(OTHER, short).await.unwrap().unwrap();
        let err = MORA_USER
            .scope(LENT.into(), async {
                let mut state = server.state.lock().unwrap();
                request_user(&mut state, &dir.path().join("users"))
                    .map(|_| ())
                    .unwrap_err()
            })
            .await;
        assert_eq!(err.code, StatusCode::CONFLICT);

        // Deleting the account waits for the import, so nothing of it stays.
        let deleting = {
            let server = server.clone();
            tokio::task::spawn_blocking(move || server.mora_delete_user(LENT))
        };
        tokio::time::sleep(short).await;
        assert!(!deleting.is_finished());
        server.state.lock().unwrap().mora_lent.remove(LENT);
        deleting.await.unwrap().unwrap();
    }

    // A settings change made by an agent: a normal sync brings it to the
    // client, answers the client gave before it and has not sent stay, and
    // the client can go on changing settings.
    #[tokio::test(flavor = "multi_thread")]
    async fn settings_reach_client_by_normal_sync() {
        use serde_json::json;

        use crate::mora::mora_time;

        let ctx = Ctx::new().await;
        let old = TimestampSecs(TimestampSecs::now().0 - 7 * 86400);
        let (serbian, english, cards) = {
            let mut col = ctx.client_col();
            col.set_config_bool(BoolKey::Fsrs, true, false).unwrap();
            let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
            let mut cards = vec![];
            for (deck, front) in [("Serbian", "a"), ("Serbian", "b"), ("English", "c")] {
                let did = col.get_or_create_normal_deck(deck).unwrap().id;
                let mut note = nt.new_note();
                note.set_field(0, front).unwrap();
                col.add_note(&mut note, did).unwrap();
                let mut card = col.storage.all_cards_of_note(note.id).unwrap().remove(0);
                card.mtime = old;
                col.storage.update_card(&card).unwrap();
                col.mora_answer_card_at(&MoraAnswer {
                    card_id: card.id,
                    rating: Rating::Good,
                    answered_at: TimestampMillis(old.0 * 1000 + cards.len() as i64),
                    milliseconds_taken: 1000,
                })
                .unwrap();
                cards.push(card.id);
            }
            let serbian = col.get_deck_id("Serbian").unwrap().unwrap();
            let english = col.get_deck_id("English").unwrap().unwrap();
            for mut deck in col.storage.get_all_decks().unwrap() {
                deck.mtime_secs = old;
                col.storage.update_deck(&deck).unwrap();
            }
            col.full_upload(ctx.auth.clone(), Client::new())
                .await
                .unwrap();
            (serbian, english, cards)
        };

        // An answer on the desktop an hour ago, not synced yet.
        let hour_ago = TimestampSecs(TimestampSecs::now().0 - 3600);
        let mut col = ctx.client_col();
        col.mora_answer_card_at(&MoraAnswer {
            card_id: cards[0],
            rating: Rating::Easy,
            answered_at: TimestampMillis(hour_ago.0 * 1000),
            milliseconds_taken: 1000,
        })
        .unwrap();
        let answered = col.storage.get_card(cards[0]).unwrap().unwrap();
        let english_before = {
            let deck = col.storage.get_deck(english).unwrap().unwrap();
            let preset = col.storage.get_deck_config(deck.config_id().unwrap());
            (deck, preset.unwrap())
        };

        let (scm_before, scm_after, result) = ctx
            .server_col(move |col| {
                let scm = col.storage.get_collection_timestamps()?.schema_change;
                let result = col
                    .mora_apply_ops(&[json!({
                        "op_id": "0193e6a0-7c2a-7b11-9a1e-000000000001",
                        "type": "deck.update_settings",
                        "at": mora_time(TimestampSecs::now().0),
                        "deck_id": serbian.0,
                        "new_per_day": 5,
                        "reviews_per_day": 60,
                        "desired_retention": 0.85,
                    })])?
                    .remove(0);
                let after = col.storage.get_collection_timestamps()?.schema_change;
                Ok((scm, after, result))
            })
            .await;
        assert_eq!((result.status.as_str(), result.reason), ("applied", None));
        assert_eq!(scm_before, scm_after, "schema untouched");

        let sync = async |col: &mut Collection| {
            let out = NormalSyncer::new(col, ctx.client.clone())
                .sync()
                .await
                .unwrap();
            assert!(matches!(out.required, SyncActionRequired::NoChanges));
        };
        sync(&mut col).await;
        let after = result.deck_settings.unwrap().after;
        assert_eq!(col.mora_deck_settings(serbian).unwrap(), Some(after));
        let deck = col.storage.get_deck(english).unwrap().unwrap();
        assert_eq!(deck.config_id(), english_before.0.config_id());
        let preset = col.storage.get_deck_config(deck.config_id().unwrap());
        assert_eq!(preset.unwrap(), english_before.1, "the other deck's preset");
        let kept = col.storage.get_card(cards[0]).unwrap().unwrap();
        assert_eq!(kept.mtime, answered.mtime);
        assert_eq!(kept.interval, answered.interval, "the answer stays");
        let other = col.storage.get_card(cards[1]).unwrap().unwrap();
        let retention = |c: &Card| serde_json::to_value(c.desired_retention).unwrap();
        assert_eq!(retention(&other), json!(0.85_f32));

        // The desktop changes the new preset; the server takes it.
        let id = col.storage.get_deck(serbian).unwrap().unwrap().config_id();
        let mut preset = col.storage.get_deck_config(id.unwrap()).unwrap().unwrap();
        preset.inner.new_per_day = 11;
        tokio::time::sleep(Duration::from_millis(5)).await;
        col.transact_no_undo(|col| col.add_or_update_deck_config(&mut preset))
            .unwrap();
        sync(&mut col).await;
        let on_server = ctx
            .server_col(move |col| col.mora_deck_settings(serbian))
            .await;
        assert_eq!(on_server.unwrap().new_per_day, 11);
    }

    // Experiment: an operation that meets a sync session waits for its end
    // and does not abort it.
    #[tokio::test(flavor = "multi_thread")]
    async fn op_waits_for_session_and_keeps_it() {
        let ctx = Ctx::new().await;
        ctx.uploaded(1).await;
        ctx.server
            .state
            .lock()
            .unwrap()
            .users
            .get_mut(&ctx.hkey)
            .unwrap()
            .start_new_sync("session")
            .unwrap();

        let server = ctx.server.clone();
        let hkey = ctx.hkey.clone();
        let started = Instant::now();
        let op = tokio::spawn(async move {
            server
                .mora_with_col(&hkey, Duration::from_secs(5), |col| {
                    col.storage.get_all_card_ids()
                })
                .await
                .map(|_| started.elapsed())
        });

        tokio::time::sleep(Duration::from_millis(300)).await;
        {
            let mut state = ctx.server.state.lock().unwrap();
            let user = state.users.get_mut(&ctx.hkey).unwrap();
            assert!(user.sync_state.is_some(), "session not aborted");
            // The session finishes, as the finish handler does.
            user.sync_state = None;
        }
        let waited = op.await.unwrap().unwrap();
        assert!(waited >= Duration::from_millis(300));
    }

    // Experiment: a session that does not end makes the operation give up
    // with Busy, and the session stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn op_gives_up_with_busy() {
        let ctx = Ctx::new().await;
        ctx.uploaded(1).await;
        ctx.server
            .state
            .lock()
            .unwrap()
            .users
            .get_mut(&ctx.hkey)
            .unwrap()
            .start_new_sync("session")
            .unwrap();
        let res = ctx
            .server
            .mora_with_col(&ctx.hkey, Duration::from_millis(200), |_| Ok(()))
            .await;
        assert!(matches!(res, Err(MoraColError::Busy)));
        let state = ctx.server.state.lock().unwrap();
        assert!(state.users.get(&ctx.hkey).unwrap().sync_state.is_some());
    }

    // A session with no requests for longer than MORA_STALE_SYNC is dead:
    // the operation aborts it and goes on.
    #[tokio::test(flavor = "multi_thread")]
    async fn dead_session_is_aborted() {
        let ctx = Ctx::new().await;
        ctx.uploaded(1).await;
        {
            let mut state = ctx.server.state.lock().unwrap();
            let user = state.users.get_mut(&ctx.hkey).unwrap();
            user.start_new_sync("session").unwrap();
            user.mora_last_seen = Instant::now()
                .checked_sub(MORA_STALE_SYNC + Duration::from_secs(1))
                .unwrap();
        }
        ctx.server
            .mora_with_col(&ctx.hkey, Duration::from_millis(100), |_| Ok(()))
            .await
            .unwrap();
        let state = ctx.server.state.lock().unwrap();
        assert!(state.users.get(&ctx.hkey).unwrap().sync_state.is_none());
    }

    // Experiment: a real client sync runs while API operations hit the same
    // collection in a loop. The sync completes, every operation completes.
    #[tokio::test(flavor = "multi_thread")]
    async fn real_sync_survives_concurrent_ops() {
        let ctx = Ctx::new().await;
        ctx.uploaded(1).await;
        // Many changes, so that the sync takes several requests.
        let mut col = ctx.client_col();
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        for i in 0..3000 {
            let mut note = nt.new_note();
            note.set_field(0, format!("bulk {i}")).unwrap();
            col.add_note(&mut note, DeckId(1)).unwrap();
        }

        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waited = Arc::new(AtomicUsize::new(0));
        let ops = Arc::new(AtomicUsize::new(0));
        let pinger = {
            let (server, hkey) = (ctx.server.clone(), ctx.hkey.clone());
            let (done, waited, ops) = (done.clone(), waited.clone(), ops.clone());
            tokio::spawn(async move {
                while !done.load(Ordering::SeqCst) {
                    let in_session = {
                        let state = server.state.lock().unwrap();
                        state.users.get(&hkey).unwrap().sync_state.is_some()
                    };
                    if in_session {
                        waited.fetch_add(1, Ordering::SeqCst);
                    }
                    server
                        .mora_with_col(&hkey, Duration::from_secs(10), |col| {
                            col.storage.get_all_card_ids()
                        })
                        .await
                        .unwrap();
                    ops.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        };

        let out = NormalSyncer::new(&mut col, ctx.client.clone()).sync().await;
        done.store(true, Ordering::SeqCst);
        pinger.await.unwrap();
        let out = out.expect("sync completed");
        assert!(!matches!(
            out.required,
            SyncActionRequired::FullSyncRequired { .. }
        ));
        let server_cards = ctx
            .server_col(|col| Ok(col.storage.get_all_card_ids()?.len()))
            .await;
        assert_eq!(server_cards, 3001);
        println!(
            "ops: {}, ops that met a session: {}",
            ops.load(Ordering::SeqCst),
            waited.load(Ordering::SeqCst)
        );
        assert!(waited.load(Ordering::SeqCst) > 0, "no op met the session");
    }

    const ALICE: &str = "0193e600-0000-7000-8000-00000000000a";
    const BOB: &str = "0193e600-0000-7000-8000-00000000000b";

    /// A server from mora_new() on a random port, behind mora_user_router().
    async fn mora_server(dir: &Path) -> (Arc<SimpleServer>, Url) {
        let server = Arc::new(SimpleServer::mora_new(dir));
        let app = SimpleServer::mora_user_router(server.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        (server, Url::parse(&format!("http://{addr}/")).unwrap())
    }

    /// What the gateway passes on: the user header. The host key is the
    /// same for everybody: the core does not check it.
    fn as_user(endpoint: &Url, uuid: &str) -> (SyncAuth, Client) {
        let auth = SyncAuth {
            hkey: "checked-by-accounts".into(),
            endpoint: Some(endpoint.clone()),
            io_timeout_secs: None,
        };
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-mora-user", uuid.parse().unwrap());
        let client = Client::builder().default_headers(headers).build().unwrap();
        (auth, client)
    }

    fn col_with_notes(dir: &Path, fronts: &[&str]) -> Collection {
        let mut col = CollectionBuilder::new(dir.join("collection.anki2"))
            .with_desktop_media_paths()
            .build()
            .unwrap();
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        for front in fronts {
            let mut note = nt.new_note();
            note.set_field(0, *front).unwrap();
            col.add_note(&mut note, DeckId(1)).unwrap();
        }
        col
    }

    async fn server_fronts(server: &SimpleServer, uuid: &str) -> Vec<String> {
        let mut fronts = server
            .mora_with_col(uuid, Duration::from_secs(5), |col| {
                let nids = col.search_notes_unordered("")?;
                nids.into_iter()
                    .map(|nid| Ok(col.storage.get_note(nid)?.unwrap().fields()[0].clone()))
                    .collect::<crate::error::Result<Vec<_>>>()
            })
            .await
            .unwrap();
        fronts.sort();
        fronts
    }

    // Two users with the same host key sync through the header: each
    // gets their own collection under users/<uuid>, by full and by normal
    // sync.
    #[tokio::test(flavor = "multi_thread")]
    async fn users_from_header_are_isolated() {
        let server_dir = tempdir().unwrap();
        let (server, endpoint) = mora_server(server_dir.path()).await;
        let (alice_dir, bob_dir) = (tempdir().unwrap(), tempdir().unwrap());

        for (uuid, dir, fronts) in [
            (ALICE, &alice_dir, &["alice 1", "alice 2"][..]),
            (BOB, &bob_dir, &["bob 1"][..]),
        ] {
            let (auth, client) = as_user(&endpoint, uuid);
            col_with_notes(dir.path(), fronts)
                .full_upload(auth, client)
                .await
                .unwrap();
        }

        // A normal sync of a new note.
        let mut alice = col_with_notes(alice_dir.path(), &["alice 3"]);
        let (auth, client) = as_user(&endpoint, ALICE);
        let out = NormalSyncer::new(&mut alice, HttpSyncClient::new(auth, client))
            .sync()
            .await
            .unwrap();
        assert!(
            !matches!(out.required, SyncActionRequired::FullSyncRequired { .. }),
            "{out:?}"
        );

        assert_eq!(
            server_fronts(&server, ALICE).await,
            ["alice 1", "alice 2", "alice 3"]
        );
        assert_eq!(server_fronts(&server, BOB).await, ["bob 1"]);
        for uuid in [ALICE, BOB] {
            assert!(server_dir
                .path()
                .join("users")
                .join(uuid)
                .join("collection.anki2")
                .exists());
        }

        // Bob on a new device gets his collection only.
        let fresh = tempdir().unwrap();
        let (auth, client) = as_user(&endpoint, BOB);
        col_with_notes(fresh.path(), &[])
            .full_download(auth, client)
            .await
            .unwrap();
        let mut col = col_with_notes(fresh.path(), &[]);
        assert_eq!(col.search_notes_unordered("").unwrap().len(), 1);
    }

    // No X-Mora-User, or one that is not a UUID: refused before a folder
    // appears. Anki's login is refused too.
    #[tokio::test(flavor = "multi_thread")]
    async fn request_without_user_is_refused() {
        let server_dir = tempdir().unwrap();
        let (_server, endpoint) = mora_server(server_dir.path()).await;
        let client_dir = tempdir().unwrap();
        let mut col = col_with_notes(client_dir.path(), &[]);
        for user in [None, Some("../etc"), Some("0193e600")] {
            let mut headers = reqwest::header::HeaderMap::new();
            if let Some(user) = user {
                headers.insert("x-mora-user", user.parse().unwrap());
            }
            let client = Client::builder().default_headers(headers).build().unwrap();
            let auth = SyncAuth {
                hkey: "checked-by-accounts".into(),
                endpoint: Some(endpoint.clone()),
                io_timeout_secs: None,
            };
            let res = NormalSyncer::new(&mut col, HttpSyncClient::new(auth, client))
                .sync()
                .await;
            assert!(res.is_err(), "{user:?}");
        }
        let resp = Client::new()
            .post(endpoint.join("sync/meta").unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        assert!(!server_dir.path().join("users").exists());

        let (auth, client) = as_user(&endpoint, ALICE);
        let login = crate::sync::login::sync_login(
            "user",
            "pass",
            auth.endpoint.map(|u| u.to_string()),
            client,
        )
        .await;
        assert!(login.is_err());
    }

    // The blocking variant used by /core/v1: a read needs the file, a
    // create needs its absence, and a sync session makes it give up.
    #[tokio::test(flavor = "multi_thread")]
    async fn blocking_op_checks_the_file_and_waits() {
        let server_dir = tempdir().unwrap();
        let server = Arc::new(SimpleServer::mora_new(server_dir.path()));
        let run = |open: MoraOpen, timeout_ms: u64| {
            let server = server.clone();
            tokio::task::spawn_blocking(move || {
                server.mora_with_col_blocking(
                    ALICE,
                    Duration::from_millis(timeout_ms),
                    open,
                    |col| col.storage.get_all_card_ids(),
                )
            })
        };
        let res = run(MoraOpen::Existing, 100).await.unwrap();
        assert!(matches!(res, Err(MoraColError::NoCollection)));
        assert!(!server_dir.path().join("users").join(ALICE).exists());
        assert!(run(MoraOpen::Create, 100).await.unwrap().is_ok());
        let res = run(MoraOpen::Create, 100).await.unwrap();
        assert!(matches!(res, Err(MoraColError::Exists)));
        assert!(run(MoraOpen::Existing, 100).await.unwrap().is_ok());

        server
            .state
            .lock()
            .unwrap()
            .users
            .get_mut(ALICE)
            .unwrap()
            .start_new_sync("session")
            .unwrap();
        let res = run(MoraOpen::Existing, 200).await.unwrap();
        assert!(matches!(res, Err(MoraColError::Busy)));
        let state = server.state.lock().unwrap();
        assert!(state.users.get(ALICE).unwrap().sync_state.is_some());
    }

    // A panic in one user's operation does not take the server down.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panicking_op_leaves_the_server_working() {
        let server_dir = tempdir().unwrap();
        let server = Arc::new(SimpleServer::mora_new(server_dir.path()));
        let run = |open: MoraOpen, panics: bool| {
            let server = server.clone();
            tokio::task::spawn_blocking(move || {
                server.mora_with_col_blocking(ALICE, Duration::from_millis(100), open, move |col| {
                    let nt = col.get_notetype_by_name("Basic")?.unwrap();
                    let mut note = nt.new_note();
                    note.set_field(0, "front")?;
                    col.transact(crate::ops::Op::AddNote, |col| {
                        col.add_note_inner(&mut note, DeckId(1))?;
                        assert!(!panics, "expected by the test");
                        Ok(())
                    })?;
                    Ok(col.storage.get_all_card_ids()?.len())
                })
            })
        };
        assert_eq!(run(MoraOpen::Create, false).await.unwrap().unwrap(), 1);
        let res = run(MoraOpen::Existing, true).await.unwrap();
        assert!(matches!(res, Err(MoraColError::Open(_))));
        let res = run(MoraOpen::Existing, false).await.unwrap();
        assert_eq!(res.unwrap(), 2, "the panicked change was rolled back");
    }

    // An idle user is dropped and comes back with their data on the next
    // request.
    #[tokio::test(flavor = "multi_thread")]
    async fn idle_user_is_closed_and_comes_back() {
        let server_dir = tempdir().unwrap();
        let (server, endpoint) = mora_server(server_dir.path()).await;
        let (auth, client) = as_user(&endpoint, ALICE);
        col_with_notes(tempdir().unwrap().path(), &["kept"])
            .full_upload(auth, client)
            .await
            .unwrap();

        server.mora_close_idle(MORA_IDLE);
        assert_eq!(server.state.lock().unwrap().users.len(), 1, "not idle yet");
        server.mora_close_idle(Duration::ZERO);
        assert!(server.state.lock().unwrap().users.is_empty());

        assert_eq!(server_fronts(&server, ALICE).await, ["kept"]);
    }

    // Deleting does not wait for an Anki sync session of the user, and the
    // session cannot go on after it. A session of another user goes on.
    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_user_ends_their_sync_session_only() {
        let server_dir = tempdir().unwrap();
        let server = SimpleServer::mora_new(server_dir.path());
        let users_dir = server_dir.path().join("users");
        {
            let mut state = server.state.lock().unwrap();
            for uuid in [ALICE, BOB] {
                let user = user_by_uuid(&mut state, &users_dir, uuid).unwrap();
                user.ensure_col_open().unwrap();
                user.start_new_sync("session").unwrap();
            }
        }
        assert!(server.mora_delete_user(ALICE).unwrap());
        assert!(!users_dir.join(ALICE).exists());
        assert!(!server.mora_delete_user(ALICE).unwrap(), "nothing is left");

        let mut state = server.state.lock().unwrap();
        assert!(!state.users.contains_key(ALICE));
        let bob = state.users.get_mut(BOB).unwrap();
        bob.with_sync_state("session", |col, _| col.storage.get_all_card_ids())
            .unwrap();
    }

    #[test]
    fn deleting_takes_nothing_but_a_uuid() {
        let server_dir = tempdir().unwrap();
        let server = SimpleServer::mora_new(server_dir.path());
        std::fs::create_dir_all(server_dir.path().join("users").join(ALICE)).unwrap();
        for name in ["", ".", "..", "../users", &ALICE[..35]] {
            assert!(server.mora_delete_user(name).is_err());
        }
        assert!(server_dir.path().join("users").join(ALICE).exists());
    }
}
