// Copyright: Anki Software, LLC and contributors
// Modified for Mora (mora-core), 2026-12-20.
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Mora: run an operation on a user's server collection next to Anki sync.
//!
//! Upstream handlers reach the collection through User::with_col(), which
//! aborts an Anki sync session in progress. An API operation of the core
//! must not break a user's sync: it waits for the session to end instead,
//! and gives up with Busy after a timeout.

use std::time::Duration;
use std::time::Instant;

use super::*;
use crate::collection::Collection;

/// A sync session with no request for this long is taken as dead: the
/// client lost the network or gave up. Upstream keeps such a session until
/// the same user's next sync. Anki's requests in a session follow each other
/// within seconds.
pub const MORA_STALE_SYNC: Duration = Duration::from_secs(120);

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
}

impl SimpleServer {
    /// Run `op` on the user's collection once no sync session is active,
    /// waiting up to `timeout`. The session is never aborted.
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
            {
                let mut state = self.state.lock().unwrap();
                let user = state.users.get_mut(hkey).ok_or(MoraColError::NoUser)?;
                if user.sync_state.is_some() && user.mora_last_seen.elapsed() > MORA_STALE_SYNC {
                    user.abort_stateful_sync_if_active();
                }
                if user.sync_state.is_none() {
                    user.ensure_col_open()
                        .map_err(|e| MoraColError::Open(format!("{e:?}")))?;
                    let op = op.take().unwrap();
                    return op(user.col.as_mut().unwrap()).map_err(MoraColError::Op);
                }
            }
            if Instant::now() >= deadline {
                return Err(MoraColError::Busy);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The Anki sync routes (`/sync`, `/msync`) of this server, for a caller
    /// that builds its own HTTP server around them.
    pub fn mora_sync_router(server: Arc<SimpleServer>) -> Router {
        Router::new()
            .nest("/sync", collection_sync_router())
            .nest("/msync", media_sync_router())
            .with_state(server)
            .layer(DefaultBodyLimit::max(*MAXIMUM_SYNC_PAYLOAD_BYTES))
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
}
