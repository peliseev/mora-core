// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Measurements, not checks: size and build time of a day pack of 200
//! cards from a collection of 10 000 notes, and of what follows it.
//!
//! cargo test --release -p mora-core bench -- --ignored --nocapture

use std::io::Write;
use std::time::Duration;
use std::time::Instant;

use anki::mora::mora_time;
use anki::notes::AddNoteRequest;
use anki::prelude::*;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::json;
use serde_json::Value;

use crate::tests::Ctx;

const NOTES: usize = 10_000;
/// Due today per top-level deck, next to the 20 new cards of the preset.
const DUE: usize = 80;

fn gzip(data: &[u8]) -> usize {
    let mut enc = GzEncoder::new(vec![], Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap().len()
}

/// Text that does not repeat, so that gzip gets no gift.
fn words(seed: usize, count: usize) -> String {
    const SYLLABLES: [&str; 24] = [
        "ba", "vo", "kra", "ti", "sna", "go", "pre", "lju", "sto", "ne", "ma", "zi", "do", "bri",
        "ko", "še", "ču", "đa", "ra", "mi", "ve", "tu", "la", "po",
    ];
    let mut x = seed as u64 * 2_654_435_761 + 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as usize
    };
    let mut out = vec![];
    for _ in 0..count {
        let len = 1 + next() % 3;
        out.push((0..len).map(|_| SYLLABLES[next() % 24]).collect::<String>());
    }
    out.join(" ")
}

/// `back_words`: how much stands on the back of a note.
fn fill(col: &mut Collection, back_words: usize) {
    let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
    let decks: Vec<DeckId> = ["Serbian::Verbs", "Serbian::Phrases", "English::Words"]
        .iter()
        .map(|d| col.get_or_create_normal_deck(d).unwrap().id)
        .collect();
    let mut requests = vec![];
    for i in 0..NOTES {
        let mut note = nt.new_note();
        note.set_field(0, format!("{} [sound:tts-{i:08x}.mp3]", words(i, 2)))
            .unwrap();
        let back = format!(
            "{}<br><i>{}</i>",
            words(i + NOTES, back_words / 2),
            words(i + 2 * NOTES, back_words - back_words / 2)
        );
        note.set_field(1, back).unwrap();
        // Half in Serbian, in its two subdecks; half in English.
        let deck = [decks[0], decks[2], decks[1], decks[2]][i % 4];
        requests.push(AddNoteRequest {
            note,
            deck_id: deck,
        });
    }
    col.add_notes(&mut requests).unwrap();
    // All but 600 are learned; DUE of each top deck are due today.
    let state = r#"{"s":14.2,"d":5.1,"dr":0.9}"#;
    let db = col.storage.db();
    db.execute(
        "update cards set type = 2, queue = 2, ivl = 20, factor = 2500, reps = 5, due = 10,
         data = ? where id in (select id from cards order by id limit ?)",
        (state, NOTES as i64 - 600),
    )
    .unwrap();
    for serbian in [true, false] {
        db.execute(
            "update cards set due = 0 where id in (select id from cards
             where type = 2 and (did != ?) = ? order by id limit ?)",
            (decks[2], serbian, DUE as i64),
        )
        .unwrap();
    }
    col.set_config_bool(BoolKey::Fsrs, true, false).unwrap();
}

fn median(mut times: Vec<Duration>) -> f64 {
    times.sort();
    times[times.len() / 2].as_secs_f64() * 1000.0
}

#[ignore]
#[tokio::test(flavor = "multi_thread")]
async fn bench_day_pack() {
    for (name, back_words) in [("short", 4), ("typical", 80), ("long", 400)] {
        let ctx = Ctx::new().await;
        fill(&mut ctx.col(), back_words);
        let timed = |path: &'static str, body: Option<Value>| {
            let ctx = &ctx;
            async move {
                let started = Instant::now();
                let req = match body {
                    None => ctx.request(reqwest::Method::GET, path),
                    Some(b) => ctx.request(reqwest::Method::POST, path).json(&b),
                };
                let resp = req.send().await.unwrap();
                assert_eq!(resp.status().as_u16(), 200);
                let bytes = resp.bytes().await.unwrap();
                (started.elapsed(), bytes)
            }
        };

        // Cold: the collection is closed, as after 5 idle minutes. The
        // system's file cache stays warm.
        let mut cold = vec![];
        for _ in 0..5 {
            ctx.server.mora_close_idle(Duration::ZERO);
            cold.push(timed("/core/v1/today", None).await.0);
        }
        let mut warm = vec![];
        let mut pack = vec![];
        for _ in 0..15 {
            let (time, bytes) = timed("/core/v1/today", None).await;
            warm.push(time);
            pack = bytes.to_vec();
        }
        let json: Value = serde_json::from_slice(&pack).unwrap();
        let cards = json["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 200);
        assert!(cards.iter().any(|c| !c["memory"].is_null()));
        println!(
            "PACK {name}: cold {:.0} ms, warm {:.0} ms, {} KB, gzip {} KB",
            median(cold),
            median(warm),
            pack.len() / 1024,
            gzip(&pack) / 1024
        );
        for key in ["cards", "notes", "notetypes", "decks", "queues", "presets"] {
            let part = serde_json::to_vec(&json[key]).unwrap();
            println!(
                "  {key}: {:.1} KB, gzip {:.1} KB",
                part.len() as f64 / 1024.0,
                gzip(&part) as f64 / 1024.0
            );
        }

        let ids: Vec<i64> = cards
            .iter()
            .map(|c| c["card_id"].as_i64().unwrap())
            .collect();
        let mut times = vec![];
        let mut renders = vec![];
        for _ in 0..10 {
            let body = json!({ "card_ids": ids });
            let (time, bytes) = timed("/core/v1/cards/render", Some(body)).await;
            times.push(time);
            renders = bytes.to_vec();
        }
        println!(
            "  render of 200: {:.0} ms, {} KB, gzip {} KB",
            median(times),
            renders.len() / 1024,
            gzip(&renders) / 1024
        );

        let now = TimestampSecs::now().0;
        let mut times = vec![];
        for (n, chunk) in ids.chunks(100).enumerate() {
            let ops: Vec<Value> = chunk
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    json!({"op_id": format!("0193e6a0-7c2a-7b11-9a1e-{:012}", n * 1000 + i),
                        "type": "card.answer", "at": mora_time(now + 1),
                        "card_id": id, "rating": "good", "taken_ms": 4000})
                })
                .collect();
            let (time, bytes) = timed("/core/v1/ops", Some(json!({ "ops": ops }))).await;
            let res: Value = serde_json::from_slice(&bytes).unwrap();
            let results = res["results"].as_array().unwrap();
            assert!(results.iter().all(|r| r["status"] == "applied"), "{res}");
            times.push(time);
        }
        println!("  100 answers: {:.0} ms", median(times));
    }
}
