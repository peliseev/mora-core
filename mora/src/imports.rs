// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! `POST /core/v1/imports`: a deck from an Anki package, see rslib's
//! `import_export::package::mora`.

use anki::import_export::package::mora::MoraPackage;
use anki::import_export::package::mora::MoraPackageError;
use anki::import_export::package::mora::MoraPackageLimits;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use futures::StreamExt;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

use crate::api::Caller;
use crate::api::CoreState;
use crate::api::BUSY_TIMEOUT;
use crate::problem;

const MAX_PACKAGE_BYTES: u64 = 250 * 1024 * 1024;

const LIMITS: MoraPackageLimits = MoraPackageLimits {
    collection_bytes: 250 * 1024 * 1024,
    total_bytes: 1024 * 1024 * 1024,
};

pub async fn import_package(
    State(core): State<CoreState>,
    caller: Caller,
    body: Body,
) -> Result<Response, Response> {
    let package = receive(body, MAX_PACKAGE_BYTES).await?;
    let turn = core
        .importing
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| problem::internal(&e.to_string()))?;
    let server = core.server.clone();
    // Runs to the end even if the caller goes away. The package file and the
    // turn go with it.
    let done = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let opened = MoraPackage::open(package.path(), LIMITS).map_err(package_problem)?;
        server
            .mora_import_blocking(&caller.user, BUSY_TIMEOUT, opened)
            .map_err(problem::from_col_error)
    })
    .await
    .map_err(|e| problem::internal(&format!("blocking task: {e}")))??;
    Ok(Json(done).into_response())
}

/// The body in a temporary file, which is deleted when dropped.
async fn receive(body: Body, limit: u64) -> Result<NamedTempFile, Response> {
    let io = |e: std::io::Error| problem::internal(&format!("package file: {e}"));
    let package = NamedTempFile::new().map_err(io)?;
    let mut file = tokio::fs::File::from_std(package.reopen().map_err(io)?);
    let mut chunks = body.into_data_stream();
    let mut received = 0;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| problem::invalid_request(&e.to_string()))?;
        received += chunk.len() as u64;
        if received > limit {
            return Err(problem::too_large("The package is over 250 MiB."));
        }
        file.write_all(&chunk).await.map_err(io)?;
    }
    file.flush().await.map_err(io)?;
    Ok(package)
}

fn package_problem(err: MoraPackageError) -> Response {
    match err {
        MoraPackageError::Invalid(detail) => problem::problem_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            "package_invalid",
            "Not an Anki package.",
            Some(&detail),
        ),
        MoraPackageError::TooNew => problem::problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "package_too_new",
            "The package was made by a newer Anki.",
        ),
        MoraPackageError::TooLarge => problem::too_large("The package unpacks to too much."),
        MoraPackageError::Io(e) => problem::internal(&format!("package: {e:?}")),
    }
}

#[cfg(test)]
mod test {
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;

    use anki::collection::Collection;
    use anki::collection::CollectionBuilder;
    use anki::import_export::package::ExportAnkiPackageOptions;
    use anki::prelude::*;
    use anki::scheduler::answering::MoraAnswer;
    use anki::scheduler::answering::Rating;
    use anki::search::SearchNode;
    use serde_json::json;
    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;
    use crate::tests::add_basic;
    use crate::tests::send;
    use crate::tests::Ctx;

    /// Somebody's Anki on a computer.
    struct Desktop {
        dir: TempDir,
        col: Collection,
    }

    impl Desktop {
        fn new() -> Desktop {
            let dir = tempfile::tempdir().unwrap();
            let col = CollectionBuilder::new(dir.path().join("collection.anki2"))
                .with_desktop_media_paths()
                .build()
                .unwrap();
            Desktop { dir, col }
        }

        fn media(&self, name: &str, content: &str) {
            fs::write(self.dir.path().join("collection.media").join(name), content).unwrap();
        }

        fn export(&mut self, legacy: bool) -> Vec<u8> {
            let path = self.dir.path().join("deck.apkg");
            let options = ExportAnkiPackageOptions {
                with_scheduling: true,
                with_deck_configs: true,
                with_media: true,
                legacy,
            };
            self.col
                .export_apkg(&path, options, SearchNode::WholeCollection, None)
                .unwrap();
            fs::read(path).unwrap()
        }
    }

    async fn import(ctx: &Ctx, package: Vec<u8>) -> (u16, Value) {
        send(
            ctx.request(reqwest::Method::POST, "/core/v1/imports")
                .body(package),
        )
        .await
    }

    async fn create(ctx: &Ctx) {
        let (s, _) = ctx
            .post("/core/v1/collection", json!({"template": "empty"}))
            .await;
        assert_eq!(s, 201);
    }

    fn media_files(ctx: &Ctx) -> Vec<(String, String)> {
        let mut files: Vec<_> = fs::read_dir(ctx.user_dir().join("media"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p: PathBuf| {
                let name = p.file_name().unwrap().to_str().unwrap().to_string();
                (name, fs::read_to_string(p).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_deck_comes_with_history_and_media() {
        for legacy in [false, true] {
            let ctx = Ctx::new().await;
            create(&ctx).await;
            let mut desktop = Desktop::new();
            desktop.media("Pas.JPG", "a dog");
            desktop.media("_font.ttf", "a font");
            let card = add_basic(
                &mut desktop.col,
                "Srpski::Reči",
                "pas <img src=\"Pas.JPG\">",
                "dog",
            );
            add_basic(&mut desktop.col, "Srpski", "mačka", "cat");
            desktop
                .col
                .mora_answer_card_at(&MoraAnswer {
                    card_id: card,
                    rating: Rating::Easy,
                    answered_at: TimestampMillis::now(),
                    milliseconds_taken: 1000,
                })
                .unwrap();

            let package = desktop.export(legacy);
            let (s, body) = import(&ctx, package.clone()).await;
            assert_eq!(s, 200, "{body}");
            assert_eq!(body["cards_added"], 2);
            assert_eq!(body["notes_added"], 2);
            let decks: Vec<_> = body["decks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["name"].as_str().unwrap())
                .collect();
            assert_eq!(decks, ["Srpski", "Srpski::Reči"]);
            assert_eq!(media_files(&ctx)[0], ("Pas.JPG".into(), "a dog".into()));

            // The answered card is not due today, the other one is new.
            let (s, pack) = ctx.get("/core/v1/today").await;
            assert_eq!(s, 200);
            assert_eq!(pack["cards"].as_array().unwrap().len(), 1, "{pack}");

            // Again: nothing changes.
            let (s, again) = import(&ctx, package).await;
            assert_eq!(s, 200);
            assert_eq!(again["cards_added"], 0);
            assert_eq!(again["notes_added"], 0);
            assert_eq!(again["notes_unchanged"], 2);
            assert_eq!(again["decks"], body["decks"]);
            let (_, info) = ctx.get("/core/v1/collection").await;
            assert_eq!(info["card_count"], 2);
        }
    }

    // Two decks from different people have different pictures under names
    // that a disk or a search may take for the same.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_picture_in_use_is_not_replaced() {
        let ctx = Ctx::new().await;
        create(&ctx).await;
        for (name, content) in [
            ("IMG_1.JPG", "first"),
            ("IMG_1.JPG", "second"),
            ("img_1.jpg", "third"),
        ] {
            let mut desktop = Desktop::new();
            desktop.media(name, content);
            add_basic(
                &mut desktop.col,
                "Pictures",
                &format!("{content} <img src=\"{name}\">"),
                "",
            );
            let (s, body) = import(&ctx, desktop.export(false)).await;
            assert_eq!((s, &body["cards_added"]), (200, &json!(1)), "{body}");
        }
        let files = media_files(&ctx);
        assert_eq!(files.len(), 3, "{files:?}");
        let (_, pack) = ctx.get("/core/v1/today").await;
        let cards: Vec<_> = pack["cards"].as_array().unwrap().iter().collect();
        assert_eq!(cards.len(), 3);
        for card in cards {
            let (_, r) = ctx
                .post(
                    "/core/v1/cards/render",
                    json!({"card_ids": [card["card_id"]]}),
                )
                .await;
            let render = &r["renders"][0];
            let name = render["media"][0].as_str().unwrap();
            let content = &files.iter().find(|(n, _)| n == name).unwrap().1;
            let question = render["question_html"].as_str().unwrap();
            assert!(question.contains(content.as_str()), "{question}: {name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_collection_is_merged_not_swapped() {
        let ctx = Ctx::new().await;
        create(&ctx).await;
        let mut mine = Desktop::new();
        add_basic(&mut mine.col, "Mine", "mine", "");
        assert_eq!(import(&ctx, mine.export(false)).await.0, 200);

        let mut other = Desktop::new();
        other.media("a.png", "a");
        add_basic(&mut other.col, "Other", "other <img src=a.png>", "");
        let path = other.dir.path().join("all.colpkg");
        other.col.export_colpkg(&path, true, false).unwrap();
        let (s, body) = import(&ctx, fs::read(path).unwrap()).await;
        assert_eq!((s, &body["cards_added"]), (200, &json!(1)), "{body}");
        let (_, info) = ctx.get("/core/v1/collection").await;
        assert_eq!(info["card_count"], 2);
        assert_eq!(media_files(&ctx).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_package_changes_nothing() {
        let ctx = Ctx::new().await;
        let mut desktop = Desktop::new();
        desktop.media("a.png", &"a picture ".repeat(1000));
        add_basic(&mut desktop.col, "Deck", "<img src=a.png>", "");
        let good = desktop.export(false);
        assert_eq!(import(&ctx, good.clone()).await.0, 404, "no collection");
        assert!(!ctx.user_dir().exists());

        create(&ctx).await;
        let mut broken = good.clone();
        for byte in &mut broken[100..200] {
            *byte ^= 0x55;
        }
        for bad in [
            vec![],
            b"front;back".to_vec(),
            good[..good.len() / 2].to_vec(),
            broken,
        ] {
            let (s, body) = import(&ctx, bad).await;
            assert_eq!(
                (s, body["code"].as_str()),
                (422, Some("package_invalid")),
                "{body}"
            );
        }
        let (_, info) = ctx.get("/core/v1/collection").await;
        assert_eq!(
            (&info["card_count"], &info["media_bytes"]),
            (&json!(0), &json!(0))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sizes_are_counted_not_believed() {
        let mut desktop = Desktop::new();
        // Packs a thousand times smaller than it is.
        desktop.media("big.bin", &"0".repeat(3_000_000));
        add_basic(&mut desktop.col, "Deck", "<img src=big.bin>", "");
        let package = desktop.export(false);
        assert!(package.len() < 1_000_000);
        let path = desktop.dir.path().join("deck.apkg");
        let open = |path: &Path, collection_bytes, total_bytes| {
            MoraPackage::open(
                path,
                MoraPackageLimits {
                    collection_bytes,
                    total_bytes,
                },
            )
            .map(|_| ())
        };
        assert!(open(&path, 10_000_000, 10_000_000).is_ok());
        for (collection, total) in [(10_000_000, 2_000_000), (1_000, 10_000_000)] {
            assert!(matches!(
                open(&path, collection, total),
                Err(MoraPackageError::TooLarge)
            ));
        }

        let too_long = receive(Body::from(package), 1000).await.unwrap_err();
        assert_eq!(too_long.status(), 413);
    }
}
