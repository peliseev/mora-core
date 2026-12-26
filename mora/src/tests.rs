// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! `/core/v1` over HTTP, against collections built with rslib in a
//! temporary data folder.

use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anki::collection::Collection;
use anki::collection::CollectionBuilder;
use anki::prelude::*;
use anki::scheduler::answering::MoraAnswer;
use anki::scheduler::answering::Rating;
use anki::search::SortMode;
use anki::sync::http_server::SimpleServer;
use axum::Router;
use serde_json::Value;
use tempfile::TempDir;

use crate::api::Core;

pub const SECRET: &str = "0123456789abcdef-test";
pub const USER: &str = "0193e600-0000-7000-8000-000000000001";

pub struct Ctx {
    pub data: TempDir,
    pub base: String,
    pub server: Arc<SimpleServer>,
    client: reqwest::Client,
}

impl Ctx {
    pub async fn new() -> Ctx {
        let data = tempfile::tempdir().unwrap();
        let server = Arc::new(SimpleServer::mora_new(data.path()));
        let core = Arc::new(Core {
            server: server.clone(),
        });
        let app: Router = crate::app(
            Arc::new(SECRET.into()),
            Some(SimpleServer::mora_user_router(server.clone())),
            Some(core),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        Ctx {
            data,
            server,
            base: format!("http://{addr}"),
            client: reqwest::Client::new(),
        }
    }

    pub fn user_dir(&self) -> PathBuf {
        self.data.path().join("users").join(USER)
    }

    /// The user's collection, opened as a client would (the server keeps
    /// its own connection). Drop it before calling the API.
    pub fn col(&self) -> Collection {
        std::fs::create_dir_all(self.user_dir()).unwrap();
        open_col(&self.user_dir().join("collection.anki2"))
    }

    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .header("x-mora-service", SECRET)
            .header("x-mora-user", USER)
    }

    pub async fn get(&self, path: &str) -> (u16, Value) {
        send(self.request(reqwest::Method::GET, path)).await
    }

    pub async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        send(self.request(reqwest::Method::POST, path).json(&body)).await
    }
}

impl Ctx {
    async fn delete_collection(&self, user: &str) -> (u16, Value) {
        send(
            self.client
                .delete(format!("{}/core/v1/collection", self.base))
                .header("x-mora-service", SECRET)
                .header("x-mora-user", user),
        )
        .await
    }
}

pub async fn send(req: reqwest::RequestBuilder) -> (u16, Value) {
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

pub fn open_col(path: &Path) -> Collection {
    CollectionBuilder::new(path).build().unwrap()
}

/// Adds a Basic note to `deck` and returns its card.
pub fn add_basic(col: &mut Collection, deck: &str, front: &str, back: &str) -> CardId {
    let did = col.get_or_create_normal_deck(deck).unwrap().id;
    let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
    let mut note = nt.new_note();
    note.set_field(0, front).unwrap();
    note.set_field(1, back).unwrap();
    col.add_note(&mut note, did).unwrap();
    col.search_cards(note.id, SortMode::NoOrder).unwrap()[0]
}

pub fn ids(v: &Value) -> Vec<i64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_i64().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn collection_is_created_once() {
    let ctx = Ctx::new().await;
    let (s, body) = ctx.get("/core/v1/collection").await;
    assert_eq!((s, body["code"].as_str()), (404, Some("not_found")));
    let (s, _) = ctx.get("/core/v1/today").await;
    assert_eq!(s, 404, "no collection appears on a read");
    assert!(!ctx.user_dir().exists(), "nor the user's folder");
    let (s, body) = ctx.delete_collection(USER).await;
    assert_eq!((s, body["code"].as_str()), (404, Some("not_found")));
    assert!(!ctx.user_dir().exists());

    let (s, body) = ctx
        .post(
            "/core/v1/collection",
            serde_json::json!({"template": "nope"}),
        )
        .await;
    assert_eq!((s, body["code"].as_str()), (422, Some("validation_failed")));
    let (s, _) = ctx.post("/core/v1/collection", serde_json::json!({})).await;
    assert_eq!(s, 400);

    let (s, body) = ctx
        .post(
            "/core/v1/collection",
            serde_json::json!({"template": "intro-ru"}),
        )
        .await;
    assert_eq!(s, 201, "{body}");
    assert_eq!(body["note_count"], 0);
    assert!(body["collection_bytes"].as_u64().unwrap() > 0);
    assert!(body["created_at"].as_str().unwrap().ends_with('Z'));
    let (s, body) = ctx
        .post(
            "/core/v1/collection",
            serde_json::json!({"template": "empty"}),
        )
        .await;
    assert_eq!((s, body["code"].as_str()), (409, Some("already_exists")));
    let (s, _) = ctx.get("/core/v1/collection").await;
    assert_eq!(s, 200);
}

/// Every file under `dir` with its content.
fn files(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_collection_takes_one_user_only() {
    // Differs from USER in the last digit only.
    const OTHER: &str = "0193e600-0000-7000-8000-000000000002";
    let ctx = Ctx::new().await;
    let users = ctx.data.path().join("users");
    let deleted = ctx.data.path().join("deleted");
    for user in [USER, OTHER] {
        let dir = users.join(user);
        std::fs::create_dir_all(dir.join("media")).unwrap();
        std::fs::write(dir.join("media/cat.jpg"), user).unwrap();
        let card = {
            let mut col = open_col(&dir.join("collection.anki2"));
            add_basic(&mut col, "Serbian", "dobar dan", "good day")
        };
        // The op leaves core.db and the collection open on the server.
        let op = serde_json::json!({"ops": [{
            "op_id": "0193e6a0-7c2a-7b11-9a1e-000000000001", "type": "card.flag",
            "at": "2026-12-20T08:00:00.000Z", "card_id": card.0, "flag": 1,
        }]});
        let url = format!("{}/core/v1/ops", ctx.base);
        let req = ctx.client.post(url).json(&op);
        let (s, body) = send(
            req.header("x-mora-service", SECRET)
                .header("x-mora-user", user),
        )
        .await;
        assert_eq!(s, 200, "{body}");
        assert!(dir.join("core.db").exists());
    }
    let others_files = files(&users.join(OTHER));
    // What a crash in the middle of an earlier call leaves, for both.
    for user in [USER, OTHER] {
        std::fs::create_dir_all(deleted.join(format!("{user}.0/media"))).unwrap();
    }

    // The header may come in capitals, the folder is in small letters.
    let (s, body) = ctx.delete_collection(&USER.to_uppercase()).await;
    assert_eq!(s, 204, "{body}");
    assert!(!ctx.user_dir().exists());
    let left: Vec<_> = std::fs::read_dir(&deleted)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        left,
        [format!("{OTHER}.0")],
        "only this user's leftovers go"
    );
    assert_eq!(
        files(&users.join(OTHER)),
        others_files,
        "not a byte changed"
    );

    // Reads do not bring the user back, and a repeat finds nothing.
    let (s, _) = ctx.get("/core/v1/today").await;
    assert_eq!(s, 404);
    assert!(!ctx.user_dir().exists());
    let (s, _) = ctx.delete_collection(USER).await;
    assert_eq!(s, 404);

    // Files of an interrupted call alone are something to delete.
    std::fs::create_dir_all(deleted.join(format!("{USER}.0/media"))).unwrap();
    let (s, _) = ctx.delete_collection(USER).await;
    assert_eq!(s, 204);
    assert!(!deleted.join(format!("{USER}.0")).exists());

    let empty = serde_json::json!({"template": "empty"});
    let (s, body) = ctx.post("/core/v1/collection", empty).await;
    assert_eq!((s, body["note_count"].as_i64()), (201, Some(0)));
}

#[tokio::test(flavor = "multi_thread")]
async fn today_has_a_queue_per_top_deck() {
    let ctx = Ctx::new().await;
    let (new_a, sub, learning, review, other) = {
        let mut col = ctx.col();
        let new_a = add_basic(&mut col, "Serbian", "dobar dan", "good day");
        let sub = add_basic(&mut col, "Serbian::Verbs", "čitati", "to read");
        let learning = add_basic(&mut col, "Serbian", "hvala", "thank you");
        let review = add_basic(&mut col, "Serbian", "molim", "please");
        let other = add_basic(&mut col, "English", "cat", "кот");
        col.mora_answer_card_at(&MoraAnswer {
            card_id: learning,
            rating: Rating::Again,
            answered_at: TimestampMillis::now(),
            milliseconds_taken: 3000,
        })
        .unwrap();
        col.set_due_date(&[review], "0", None).unwrap();
        (new_a, sub, learning, review, other)
    };

    let (s, pack) = ctx.get("/core/v1/today").await;
    assert_eq!(s, 200, "{pack}");
    assert!(pack["pack_id"].as_str().unwrap().starts_with("p_"));
    let queues = pack["queues"].as_array().unwrap();
    let deck_name = |id: &Value| {
        pack["decks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == *id)
            .unwrap()["name"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let names: Vec<String> = queues.iter().map(|q| deck_name(&q["deck_id"])).collect();
    assert_eq!(names, ["English", "Serbian"], "top-level decks only");
    let serbian = ids(&queues[1]["card_ids"]);
    for cid in [new_a, sub, learning, review] {
        assert!(serbian.contains(&cid.0), "{cid} in {serbian:?}");
    }
    assert_eq!(ids(&queues[0]["card_ids"]), [other.0]);

    let cards = pack["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 5, "each card once");
    let card = |cid: CardId| cards.iter().find(|c| c["card_id"] == cid.0).unwrap();
    assert_eq!(card(new_a)["queue"], "new");
    assert_eq!(card(new_a)["intervals_secs"]["again"], 60);
    assert_eq!(card(new_a)["intervals_secs"]["good"], 600);
    // 4 days with Anki's fuzz, which depends on the card id.
    let easy = card(new_a)["intervals_secs"]["easy"].as_i64().unwrap();
    assert!((3 * 86_400..=5 * 86_400).contains(&easy), "{easy}");
    assert!(card(new_a)["memory"].is_null());
    assert!(card(new_a).get("due_at").is_none());
    assert_eq!(card(learning)["queue"], "learning");
    assert!(card(learning)["due_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(card(learning)["remaining_steps"], 2);
    assert_eq!(card(review)["queue"], "review");
    assert_eq!(card(sub)["deck_id"], deck_id_of(&pack, "Serbian::Verbs"));

    let notes = pack["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 5);
    let note = notes
        .iter()
        .find(|n| n["fields"]["Front"] == "čitati")
        .unwrap();
    assert_eq!(note["fields"]["Back"], "to read");
    let basic = pack["notetypes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == "Basic")
        .unwrap();
    assert_eq!(basic["fields"][0]["name"], "Front");
    assert!(basic["css_key"].as_str().unwrap().starts_with("c_"));
    let preset = &pack["presets"][0];
    assert_eq!(preset["learning_steps_secs"], serde_json::json!([60, 600]));
    assert!(preset["fsrs"].is_null(), "FSRS is off in a new collection");
    let serbian_deck = pack["decks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "Serbian")
        .unwrap();
    assert_eq!(serbian_deck["parent_id"], Value::Null);
    assert_eq!(serbian_deck["counts"]["review"], 1);

    // Same content, same pack id.
    let (_, again) = ctx.get("/core/v1/today").await;
    assert_eq!(again["pack_id"], pack["pack_id"]);

    // One exact queue for a subdeck.
    let verbs = deck_id_of(&pack, "Serbian::Verbs");
    let (s, one) = ctx.get(&format!("/core/v1/today?deck_id={verbs}")).await;
    assert_eq!(s, 200);
    assert_eq!(one["queues"].as_array().unwrap().len(), 1);
    assert_eq!(ids(&one["queues"][0]["card_ids"]), [sub.0]);
    assert_eq!(one["cards"].as_array().unwrap().len(), 1);

    let (s, body) = ctx.get("/core/v1/today?deck_id=42").await;
    assert_eq!((s, body["code"].as_str()), (404, Some("not_found")));
    let (s, _) = ctx.get("/core/v1/today?deck_id=abc").await;
    assert_eq!(s, 400);
}

fn deck_id_of(pack: &Value, name: &str) -> Value {
    pack["decks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == name)
        .unwrap()["id"]
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn utc_offset_moves_the_day_boundary() {
    let ctx = Ctx::new().await;
    {
        let mut col = ctx.col();
        add_basic(&mut col, "Serbian", "dobar dan", "good day");
    }
    let today = |offset: &'static str| {
        let req = ctx
            .request(reqwest::Method::GET, "/core/v1/today")
            .header("x-mora-utc-offset", offset);
        send(req)
    };
    let (s, utc) = today("0").await;
    assert_eq!(s, 200);
    let (_, plus_three) = today("180").await;
    let cutoff = |p: &Value| {
        chrono::DateTime::parse_from_rfc3339(p["day"]["cutoff"].as_str().unwrap())
            .unwrap()
            .timestamp()
    };
    let diff = (cutoff(&utc) - cutoff(&plus_three)).rem_euclid(86_400);
    assert_eq!(diff, 3 * 3600, "{} vs {}", utc["day"], plus_three["day"]);
    // Without the header the stored offset holds.
    let (_, stored) = ctx.get("/core/v1/today").await;
    assert_eq!(stored["day"]["cutoff"], plus_three["day"]["cutoff"]);

    for bad in ["abc", "841", "-721", "1.5"] {
        let (s, body) = today(bad).await;
        assert_eq!(
            (s, body["code"].as_str()),
            (400, Some("invalid_request")),
            "{bad}"
        );
    }
}

#[test]
fn busy_is_503_with_retry_after() {
    let resp = crate::problem::from_col_error(anki::sync::http_server::mora::MoraColError::Busy);
    assert_eq!(resp.status().as_u16(), 503);
    assert_eq!(resp.headers()["retry-after"], "5");
}

#[tokio::test(flavor = "multi_thread")]
async fn damaged_collection_is_500() {
    let ctx = Ctx::new().await;
    {
        let mut col = ctx.col();
        add_basic(&mut col, "Serbian", "dobar dan", "good day");
        col.storage.db().execute_batch("delete from notes").unwrap();
    }
    let (s, body) = ctx.get("/core/v1/today").await;
    assert_eq!((s, body["code"].as_str()), (500, Some("internal")));
}

fn op_id(n: u32) -> String {
    format!("0193e6a0-7c2a-7b11-9a1e-{n:012}")
}

fn hour_ago() -> String {
    anki::mora::mora_time(TimestampSecs::now().0 - 3600)
}

#[tokio::test(flavor = "multi_thread")]
async fn ops_answer_with_a_result_per_op() {
    let ctx = Ctx::new().await;
    let (s, _) = ctx
        .post(
            "/core/v1/ops",
            serde_json::json!({"ops": [{"op_id": op_id(1), "type": "card.bury",
                "at": hour_ago(), "card_id": 1}]}),
        )
        .await;
    assert_eq!(s, 404, "no collection");

    let (deck_id, basic) = {
        let mut col = ctx.col();
        let did = col.get_or_create_normal_deck("Serbian").unwrap().id;
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap().id;
        (did, nt)
    };
    let add = serde_json::json!({"op_id": op_id(1), "type": "note.add", "at": hour_ago(),
        "temp_id": "t1", "notetype_id": basic.0, "deck_id": deck_id.0,
        "fields": {"Front": "hvala", "Back": "thank you"}, "tags": ["sr::A1"]});
    let body = serde_json::json!({"ops": [
        add.clone(),
        {"op_id": op_id(2), "type": "deck.create", "at": hour_ago(), "name": "Serbian"},
        {"op_id": op_id(3), "type": "card.bury", "at": hour_ago(), "card_id": 42},
        {"op_id": op_id(4), "type": "card.unknown", "at": hour_ago()},
    ], "include_before": false});
    let (s, res) = ctx.post("/core/v1/ops", body.clone()).await;
    assert_eq!(s, 200, "{res}");
    let results = res["results"].as_array().unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results[0]["op_id"], op_id(1));
    assert_eq!(results[0]["status"], "applied");
    assert!(results[0]["note_id"].as_i64().unwrap() > 0);
    assert_eq!(results[0]["card_ids"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&results[1]["status"], &results[1]["reason"]),
        (&"rejected".into(), &"already_exists".into())
    );
    assert_eq!(results[2]["reason"], "not_found");
    assert_eq!(results[3]["reason"], "invalid");
    assert!(results[0].get("reason").is_none());

    // The same batch again: the same results, nothing applied twice.
    let (s, again) = ctx.post("/core/v1/ops", body).await;
    assert_eq!(s, 200);
    assert_eq!(again, res);
    let (_, pack) = ctx.get("/core/v1/today").await;
    assert_eq!(pack["cards"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn ops_batch_must_follow_the_contract() {
    let ctx = Ctx::new().await;
    {
        ctx.col();
    }
    let op = |id: &str, at: &str| serde_json::json!({"op_id": id, "type": "card.bury", "at": at});
    let many: Vec<Value> = (0..501).map(|n| op(&op_id(n), &hour_ago())).collect();
    for body in [
        serde_json::json!({}),
        serde_json::json!({"ops": []}),
        serde_json::json!({"ops": many}),
        serde_json::json!({"ops": [op("not-a-uuid", &hour_ago())]}),
        serde_json::json!({"ops": [op(&op_id(1), "yesterday")]}),
        serde_json::json!({"ops": [op(&op_id(1), &hour_ago())], "include_before": "yes"}),
    ] {
        let (s, res) = ctx.post("/core/v1/ops", body.clone()).await;
        assert_eq!(
            (s, res["code"].as_str()),
            (400, Some("invalid_request")),
            "{body}"
        );
    }
    let (s, _) = send(
        ctx.request(reqwest::Method::POST, "/core/v1/ops")
            .body("not json"),
    )
    .await;
    assert_eq!(s, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn cards_render_with_css_and_media() {
    let ctx = Ctx::new().await;
    let cid = {
        let mut col = ctx.col();
        add_basic(&mut col, "Serbian", "zdravo [sound:zdravo.mp3]", "hi")
    };
    let (s, body) = ctx
        .post(
            "/core/v1/cards/render",
            serde_json::json!({"card_ids": [cid.0, 42]}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(ids(&body["missing"]), [42]);
    let render = &body["renders"][0];
    assert_eq!(render["question_html"], "zdravo [anki:play:q:0]");
    assert_eq!(render["media"], serde_json::json!(["zdravo.mp3"]));
    let (_, pack) = ctx.get("/core/v1/today").await;
    assert_eq!(render["render_key"], pack["cards"][0]["render_key"]);
    for bad in [
        serde_json::json!({}),
        serde_json::json!({"card_ids": []}),
        serde_json::json!({"card_ids": [0]}),
        serde_json::json!({"card_ids": (1..=201).collect::<Vec<i64>>()}),
        serde_json::json!({"card_ids": [1], "scripts": "maybe"}),
    ] {
        let (s, body) = ctx.post("/core/v1/cards/render", bad.clone()).await;
        assert_eq!(
            (s, body["code"].as_str()),
            (400, Some("invalid_request")),
            "{bad}"
        );
    }

    let css = format!("/core/v1/notetypes/{}/css", render["notetype_id"]);
    let key = format!("\"{}\"", render["css_key"].as_str().unwrap());
    check_cached(&ctx, &css, &key, "text/css; charset=utf-8").await;
    let (s, _) = ctx.get("/core/v1/notetypes/42/css").await;
    assert_eq!(s, 404);
    let (s, body) = ctx.get("/core/v1/notetypes/abc/css").await;
    assert_eq!((s, body["code"].as_str()), (404, Some("not_found")));

    let media = ctx.user_dir().join("media");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("zdravo.mp3"), b"mp3").unwrap();
    std::fs::write(media.join("\u{10d}aj \u{26}.png"), b"png").unwrap();
    let mp3 = format!("\"{}\"", anki::mora::mora_sha1_hex(b"mp3"));
    check_cached(&ctx, "/core/v1/media/zdravo.mp3", &mp3, "audio/mpeg").await;
    let png = format!("\"{}\"", anki::mora::mora_sha1_hex(b"png"));
    let encoded = "/core/v1/media/%C4%8Daj%20%26.png";
    check_cached(&ctx, encoded, &png, "image/png").await;
    for name in [
        "none.mp3",
        "..%2Fcollection.anki2",
        "..%5Ccollection.anki2",
        "%2Fetc%2Fpasswd",
        "%FF",
    ] {
        let (s, body) = ctx.get(&format!("/core/v1/media/{name}")).await;
        assert_eq!(
            (s, body["code"].as_str()),
            (404, Some("not_found")),
            "{name}"
        );
    }
}

async fn check_cached(ctx: &Ctx, path: &str, tag: &str, content_type: &str) {
    let get = || ctx.request(reqwest::Method::GET, path);
    let resp = get().send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "{path}");
    assert_eq!(resp.headers()["etag"], tag);
    assert_eq!(resp.headers()["content-type"], content_type);
    for header in [tag.to_string(), format!("\"x\", W/{tag}")] {
        let resp = get().header("if-none-match", header).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 304);
        assert_eq!(resp.headers()["etag"], tag);
        assert!(resp.bytes().await.unwrap().is_empty());
    }
    let resp = get().header("if-none-match", "\"x\"").send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_over_the_limit_is_413() {
    let ctx = Ctx::new().await;
    let big = "x".repeat(9 * 1024 * 1024);
    let (s, body) = ctx
        .post("/core/v1/ops", serde_json::json!({"ops": [big]}))
        .await;
    assert_eq!((s, body["code"].as_str()), (413, Some("too_large")));
}

#[tokio::test(flavor = "multi_thread")]
async fn decks_notetypes_and_notes_are_read() {
    let ctx = Ctx::new().await;
    for path in ["/core/v1/decks", "/core/v1/notetypes", "/core/v1/notes/42"] {
        assert_eq!(ctx.get(path).await.0, 404, "{path}: no collection");
    }
    let (nid, basic, did) = {
        let mut col = ctx.col();
        let cid = add_basic(&mut col, "Serbian::Verbs", "biti", "to be");
        let nid = col.storage.get_card(cid).unwrap().unwrap().note_id();
        let basic = col.get_notetype_by_name("Basic").unwrap().unwrap().id;
        (
            nid.0,
            basic.0,
            col.get_deck_id("Serbian").unwrap().unwrap().0,
        )
    };
    let (s, body) = ctx.get("/core/v1/decks").await;
    assert_eq!(s, 200);
    let names: Vec<_> = body["decks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Serbian", "Serbian::Verbs"]);
    assert_eq!(body["decks"][1]["parent_id"], did);
    assert_eq!(body["decks"][0]["counts"]["new"], 1);

    let (s, body) = ctx.get("/core/v1/notetypes").await;
    assert_eq!(s, 200);
    let types = body["notetypes"].as_array().unwrap();
    assert!(types
        .iter()
        .any(|t| t["name"] == "Cloze" && t["kind"] == "cloze"));

    let (s, note) = ctx.get(&format!("/core/v1/notes/{nid}")).await;
    assert_eq!(s, 200);
    assert_eq!(note["fields"]["Back"], "to be");
    assert_eq!(note["cards"][0]["queue"], "new");
    assert_eq!(ctx.get("/core/v1/notes/42").await.0, 404);

    let draft = serde_json::json!({"notetype_id": basic, "deck_id": did,
        "fields": {"Front": "imati", "Back": "to have"}});
    let (s, body) = ctx.post("/core/v1/notes/preview", draft.clone()).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["renders"][0]["question_html"], "imati");
    assert!(body["renders"][0].get("card_id").is_none());
    let mut bad = draft;
    bad["fields"] = serde_json::json!({"Nope": "x"});
    let (s, body) = ctx.post("/core/v1/notes/preview", bad).await;
    assert_eq!((s, body["code"].as_str()), (422, Some("validation_failed")));
    assert_eq!(body["errors"][0]["pointer"], "/fields/Nope");
    let (s, _) = ctx
        .post("/core/v1/notes/preview", serde_json::json!({}))
        .await;
    assert_eq!(s, 400);

    let (s, body) = ctx
        .post(
            "/core/v1/notes/duplicates",
            serde_json::json!({"notetype_id": basic, "fields": {"Front": "biti"}}),
        )
        .await;
    assert_eq!((s, ids(&body["note_ids"])), (200, vec![nid]));
}

#[tokio::test(flavor = "multi_thread")]
async fn lesson_reads_and_settings() {
    let ctx = Ctx::new().await;
    let (serbian, cid) = {
        let mut col = ctx.col();
        let cid = add_basic(&mut col, "Serbian", "<b>Kuća</b>", "house");
        add_basic(&mut col, "Serbian", "hvala", "thank you");
        add_basic(&mut col, "English", "cat", "кот");
        col.mora_answer_card_at(&MoraAnswer {
            card_id: cid,
            rating: Rating::Again,
            answered_at: TimestampMillis(TimestampMillis::now().0 + 1000),
            milliseconds_taken: 3000,
        })
        .unwrap();
        (col.get_deck_id("Serbian").unwrap().unwrap().0, cid.0)
    };

    let (s, page) = ctx
        .get("/core/v1/cards?text=ku%C4%87a&state=learning")
        .await;
    assert_eq!(s, 200, "{page}");
    assert_eq!(page["total"], 1);
    let card = &page["items"][0];
    assert_eq!(card["card_id"], cid);
    assert_eq!(card["fields"]["Back"], "house");
    assert_eq!(card["last_answers"][0]["rating"], "again");
    assert!(page.get("next_cursor").is_none());
    let (_, first) = ctx
        .get(&format!("/core/v1/cards?deck_id={serbian}&limit=1"))
        .await;
    assert_eq!(first["total"], 2);
    let cursor = first["next_cursor"].as_str().unwrap();
    let (_, second) = ctx
        .get(&format!(
            "/core/v1/cards?deck_id={serbian}&limit=1&cursor={cursor}"
        ))
        .await;
    assert_eq!(second["items"][0]["card_id"], cid);
    assert!(second.get("next_cursor").is_none());

    let (s, stats) = ctx.get(&format!("/core/v1/stats?deck_id={serbian}")).await;
    assert_eq!(s, 200, "{stats}");
    assert_eq!(stats["days"][0]["again"], 1);
    assert_eq!(stats["reviews"]["total"], 0);
    assert_eq!(stats["introduced"]["cards"][0]["card_id"], cid);

    let path = format!("/core/v1/decks/{serbian}/settings");
    let (s, settings) = ctx.get(&path).await;
    assert_eq!(s, 200);
    assert_eq!(
        settings,
        serde_json::json!({"new_per_day": 20, "reviews_per_day": 200,
            "fsrs_enabled": false, "desired_retention": null})
    );
    let (s, res) = ctx
        .post(
            "/core/v1/ops",
            serde_json::json!({"ops": [{"op_id": op_id(1), "type": "deck.update_settings",
                "at": anki::mora::mora_time(TimestampSecs::now().0), "deck_id": serbian,
                "new_per_day": 5, "desired_retention": 0.85}]}),
        )
        .await;
    assert_eq!(s, 200, "{res}");
    let res = &res["results"][0];
    assert_eq!(res["reason"], "fsrs_off");
    assert_eq!(res["deck_settings"]["before"], settings);
    let (_, settings) = ctx.get(&path).await;
    assert_eq!(settings["new_per_day"], 5);
    assert_eq!(res["deck_settings"]["after"], settings);

    for bad in [
        "/core/v1/cards?state=due",
        "/core/v1/cards?limit=0",
        "/core/v1/cards?limit=201",
        "/core/v1/cards?cursor=x",
        "/core/v1/cards?deck_id=0",
        "/core/v1/stats",
        "/core/v1/stats?deck_id=1&days=366",
    ] {
        let (s, body) = ctx.get(bad).await;
        assert_eq!(
            (s, body["code"].as_str()),
            (400, Some("invalid_request")),
            "{bad}"
        );
    }
    for missing in [
        "/core/v1/cards?deck_id=42",
        "/core/v1/stats?deck_id=42",
        "/core/v1/decks/42/settings",
    ] {
        let (s, body) = ctx.get(missing).await;
        assert_eq!((s, body["code"].as_str()), (404, Some("not_found")));
    }
}
