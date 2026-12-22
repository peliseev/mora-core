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
            Some(SimpleServer::mora_user_router(server)),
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
    let (s, body) = send(ctx.request(reqwest::Method::DELETE, "/core/v1/collection")).await;
    assert_eq!((s, body["code"].as_str()), (503, Some("unavailable")));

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
