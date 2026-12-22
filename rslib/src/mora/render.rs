// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Card renders for the API: ready HTML with sound and the type-in answer
//! taken out as data, so that the client brings its own player and field.

use std::borrow::Cow;
use std::sync::LazyLock;

use anki_proto::card_rendering::av_tag;
use anki_proto::card_rendering::AvTag;
use regex::Captures;
use regex::Regex;
use serde::Serialize;

use super::pack::mora_css_key;
use crate::card_rendering::extract_av_tags;
use crate::card_rendering::strip_av_tags;
use crate::cloze::extract_cloze_for_typing;
use crate::latex::extract_latex;
use crate::notetype::CardTemplate;
use crate::notetype::NotetypeKind;
use crate::prelude::*;
use crate::text::extract_media_refs;
use crate::text::extract_underscored_css_imports;
use crate::text::extract_underscored_references;
use crate::text::strip_html_for_tts;

/// Stands for `{{FrontSide}}` while the answer is rendered. The question goes
/// in afterwards with its `[anki:play:q:N]` markers, as in Anki: its sounds
/// are the question's, not played again as the answer's.
const FRONT_SIDE: &str = "\u{e000}mora-front-side\u{e000}";

static FRONT_SIDE_FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{(?:[^{}]*:)?\s*FrontSide\s*\}\}").unwrap());
static PLAY_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[anki:play:[qa]:\d+\]").unwrap());
static TYPE_ANSWER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\[type:(.+?)\]\]").unwrap());
/// Not a file of the media folder: a URL with a scheme, `//host` or a
/// fragment.
static NOT_A_MEDIA_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z][a-z0-9+.-]*:|//|#)").unwrap());

static SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<script\b.*?(?:</script\s*>|\z)").unwrap());
static TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<[a-zA-Z](?:"[^"]*"|'[^']*'|[^'">])*>"#).unwrap());
static HANDLER_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)([\s/"'])on[a-z]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)"#).unwrap()
});
static SCRIPT_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(=\s*)(?:"\s*javascript:[^"]*"|'\s*javascript:[^']*'|javascript:[^\s>]+)"#)
        .unwrap()
});

#[derive(Serialize, Debug)]
pub struct MoraRender {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render_key: Option<String>,
    pub ord: u16,
    pub notetype_id: i64,
    pub css_key: String,
    pub question_html: String,
    pub answer_html: String,
    pub av: Vec<MoraAv>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_answer: Option<MoraTypeAnswer>,
    pub media: Vec<String>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct MoraAv {
    pub side: &'static str,
    pub index: usize,
    #[serde(flatten)]
    pub source: MoraAvSource,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MoraAvSource {
    Sound {
        file: String,
    },
    Tts {
        lang: String,
        text: String,
        voices: Vec<String>,
        speed: f32,
    },
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct MoraTypeAnswer {
    pub field: String,
    pub expected: String,
    pub combining: bool,
}

#[derive(Serialize)]
pub struct MoraRenders {
    pub renders: Vec<MoraRender>,
    pub missing: Vec<i64>,
}

impl Collection {
    /// Renders of existing cards, in the order asked. `strip_scripts` takes
    /// template JS out.
    pub fn mora_render_cards(
        &mut self,
        ids: &[CardId],
        strip_scripts: bool,
    ) -> Result<MoraRenders> {
        let mut out = MoraRenders {
            renders: vec![],
            missing: vec![],
        };
        for &cid in ids {
            let Some(card) = self.storage.get_card(cid)? else {
                out.missing.push(cid.0);
                continue;
            };
            let note = self
                .storage
                .get_note(card.note_id)?
                .or_not_found(card.note_id)?;
            let nt = self
                .get_notetype(note.notetype_id)?
                .or_not_found(note.notetype_id)?;
            let render_key = self.mora_render_key(&card)?;
            let mut render = self.mora_render(&note, &card, &nt, strip_scripts)?;
            render.card_id = Some(cid.0);
            render.render_key = Some(render_key);
            out.renders.push(render);
        }
        Ok(out)
    }

    /// A render without `card_id` and `render_key`. A template that does not
    /// render gives its error as the text of both sides, as Anki shows it.
    pub(crate) fn mora_render(
        &mut self,
        note: &Note,
        card: &Card,
        nt: &Notetype,
        strip_scripts: bool,
    ) -> Result<MoraRender> {
        let (question, answer) = match self.mora_render_sides(note, card, nt) {
            Ok(sides) => sides,
            Err(e @ (AnkiError::DbError { .. } | AnkiError::FileIoError { .. })) => return Err(e),
            Err(e) => {
                let text = format!("<div>{}</div>", e.message(&self.tr));
                (text.clone(), text)
            }
        };

        let mut av = vec![];
        let (question, tags) = extract_av_tags(question, true, &self.tr);
        add_av(&mut av, "q", tags, "");
        let (question, _) = extract_latex(&question, nt.config.latex_svg);
        let (answer, tags) = extract_av_tags(answer, false, &self.tr);
        add_av(&mut av, "a", tags, &question);
        let (answer, _) = extract_latex(&answer, nt.config.latex_svg);
        let answer = answer.replace(FRONT_SIDE, &question);

        let type_answer = type_answer(&question, note, nt, card.template_idx);
        let element = if type_answer.is_some() {
            "<mora-type-answer></mora-type-answer>"
        } else {
            // Nothing to type: an empty or unknown field.
            ""
        };
        let finish = |html: &str| {
            let html = TYPE_ANSWER.replace_all(html, element);
            if strip_scripts {
                without_scripts(&html)
            } else {
                html.into_owned()
            }
        };
        let question_html = finish(&question);
        let answer_html = finish(&answer);
        let media = media_files(&question_html, &answer_html, &av, &nt.config.css);
        Ok(MoraRender {
            card_id: None,
            render_key: None,
            ord: card.template_idx,
            notetype_id: nt.id.0,
            css_key: mora_css_key(nt),
            question_html,
            answer_html,
            av,
            type_answer,
            media,
        })
    }

    fn mora_render_sides(
        &mut self,
        note: &Note,
        card: &Card,
        nt: &Notetype,
    ) -> Result<(String, String)> {
        let template = match nt.config.kind() {
            NotetypeKind::Normal => nt.templates.get(card.template_idx as usize),
            NotetypeKind::Cloze => nt.templates.first(),
        }
        .or_invalid("missing template")?;
        let mut template: CardTemplate = template.clone();
        template.config.a_format = FRONT_SIDE_FIELD
            .replace_all(&template.config.a_format, FRONT_SIDE)
            .into_owned();
        let out = self.render_card(note, card, nt, &template, false, false)?;
        Ok((out.question().into_owned(), out.answer().into_owned()))
    }
}

/// `front`: the question's HTML, for a TTS tag that reads `{{FrontSide}}`.
fn add_av(av: &mut Vec<MoraAv>, side: &'static str, tags: Vec<AvTag>, front: &str) {
    for (index, tag) in tags.into_iter().enumerate() {
        let source = match tag.value {
            Some(av_tag::Value::SoundOrVideo(file)) => MoraAvSource::Sound { file },
            Some(av_tag::Value::Tts(tts)) => MoraAvSource::Tts {
                text: if tts.field_text.contains(FRONT_SIDE) {
                    let front = PLAY_MARKER.replace_all(front, "");
                    tts.field_text
                        .replace(FRONT_SIDE, &strip_html_for_tts(&front))
                } else {
                    tts.field_text
                },
                lang: tts.lang,
                voices: tts.voices,
                speed: tts.speed,
            },
            // Its marker keeps the index.
            None => continue,
        };
        av.push(MoraAv {
            side,
            index,
            source,
        });
    }
}

/// The first type-in tag of the question, as in Anki. None when there is
/// nothing to type.
fn type_answer(
    question: &str,
    note: &Note,
    nt: &Notetype,
    card_ord: u16,
) -> Option<MoraTypeAnswer> {
    let caps = TYPE_ANSWER.captures(question)?;
    // Modifiers come before the field name, which has no colon.
    let (modifiers, field) = caps[1].rsplit_once(':').unwrap_or(("", &caps[1]));
    let modifiers: Vec<&str> = modifiers.split(':').collect();
    let ord = nt.get_field_ord(field)?;
    let text = note.fields().get(ord)?;
    let text = if modifiers.contains(&"cloze") {
        extract_cloze_for_typing(text, card_ord + 1)
    } else {
        text.into()
    };
    let expected = strip_html_for_tts(&strip_av_tags(text.as_ref()))
        .trim()
        .to_string();
    (!expected.is_empty()).then(|| MoraTypeAnswer {
        field: field.to_string(),
        expected,
        combining: !modifiers.contains(&"nc"),
    })
}

/// Files of the media folder that the render needs, its CSS included.
fn media_files(question: &str, answer: &str, av: &[MoraAv], css: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut add = |name: Cow<str>| {
        if !name.is_empty() && !NOT_A_MEDIA_FILE.is_match(&name) && !out.iter().any(|n| *n == name)
        {
            out.push(name.into_owned());
        }
    };
    for tag in av {
        if let MoraAvSource::Sound { file } = &tag.source {
            add(file.into());
        }
    }
    for html in [question, answer] {
        for media in extract_media_refs(html) {
            add(media.fname_decoded);
        }
        for name in extract_underscored_references(html) {
            add(name.into());
        }
    }
    for name in extract_underscored_css_imports(css) {
        add(name.into());
    }
    out
}

/// Removes script elements, event handler attributes and `javascript:`
/// URLs. Not a sanitizer for hostile HTML: the page that shows the render
/// still needs a content security policy.
fn without_scripts(html: &str) -> String {
    let html = SCRIPT.replace_all(html, "");
    TAG.replace_all(&html, |tag: &Captures| {
        let mut tag = tag[0].to_string();
        // An attribute takes the separator of the next one with it.
        while let Cow::Owned(next) = HANDLER_ATTR.replace_all(&tag, "$1") {
            tag = next;
        }
        SCRIPT_URL.replace_all(&tag, r#"$1"""#).into_owned()
    })
    .into_owned()
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::notetype::stock::all_stock_notetypes;
    use crate::search::SortMode;

    /// A note type with one template; returns the render of its card.
    fn render(q: &str, a: &str, fields: &[&str], strip: bool) -> MoraRender {
        let mut col = Collection::new();
        render_in(&mut col, "Basic", q, a, fields, strip)
    }

    fn render_in(
        col: &mut Collection,
        notetype: &str,
        q: &str,
        a: &str,
        fields: &[&str],
        strip: bool,
    ) -> MoraRender {
        let mut nt = (*col.get_notetype_by_name(notetype).unwrap().unwrap()).clone();
        nt.templates[0].config.q_format = q.into();
        nt.templates[0].config.a_format = a.into();
        nt.config.css = "@font-face { src: url('_font.ttf'); }".into();
        col.update_notetype(&mut nt, false).unwrap();
        let mut note = nt.new_note();
        for (i, f) in fields.iter().enumerate() {
            note.set_field(i, *f).unwrap();
        }
        let did = col.get_or_create_normal_deck("Serbian").unwrap().id;
        col.add_note(&mut note, did).unwrap();
        // Cloze cards are made in no fixed order.
        let card = col.storage.get_card_by_ordinal(note.id, 0);
        let cid = card.unwrap().unwrap().id;
        let mut out = col.mora_render_cards(&[cid, CardId(42)], strip).unwrap();
        assert_eq!(out.missing, [42]);
        let render = out.renders.remove(0);
        assert_eq!(render.card_id, Some(cid.0));
        assert!(render.render_key.as_ref().unwrap().starts_with("r_"));
        render
    }

    #[test]
    fn front_side_keeps_the_sounds_of_the_question() {
        let r = render(
            "<b>{{Front}}</b>",
            "{{FrontSide}}<hr id=answer>{{Back}}",
            &[
                "dobar dan [sound:dobar &amp; dan.mp3]",
                "good day [sound:gd.mp3]<img src=\"cafe.jpg\"><img src='https://x.test/a.png'>",
            ],
            false,
        );
        assert_eq!(r.question_html, "<b>dobar dan [anki:play:q:0]</b>");
        assert!(r
            .answer_html
            .starts_with("<b>dobar dan [anki:play:q:0]</b><hr id=answer>good day [anki:play:a:0]"));
        let sound = |side, file: &str| MoraAv {
            side,
            index: 0,
            source: MoraAvSource::Sound { file: file.into() },
        };
        assert_eq!(r.av, [sound("q", "dobar & dan.mp3"), sound("a", "gd.mp3")]);
        assert_eq!(
            r.media,
            ["dobar & dan.mp3", "gd.mp3", "cafe.jpg", "_font.ttf"]
        );
        assert!(r.type_answer.is_none());
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            json["av"][0],
            serde_json::json!({"side": "q", "index": 0, "kind": "sound", "file": "dobar & dan.mp3"})
        );
        assert!(json.get("type_answer").is_none());
    }

    #[test]
    fn tts_reads_the_field_and_the_front_side() {
        let r = render(
            "{{tts sr_RS voices=Apple_Milena speed=0.8:Front}}{{Front}}",
            "[anki:tts lang=en_US]{{FrontSide}} means[/anki:tts]{{Back}}",
            &["dobar <i>dan</i>", "good day"],
            false,
        );
        assert_eq!(r.question_html, "[anki:play:q:0]dobar <i>dan</i>");
        assert_eq!(r.answer_html, "[anki:play:a:0]good day");
        let json = serde_json::to_value(&r.av).unwrap();
        assert_eq!(json[0]["kind"], "tts");
        assert_eq!(json[0]["lang"], "sr_RS");
        assert_eq!(json[0]["text"], "dobar dan");
        assert_eq!(json[0]["voices"], serde_json::json!(["Apple_Milena"]));
        assert_eq!(json[1]["text"], "dobar dan means");
    }

    #[test]
    fn type_answer_is_data() {
        let element = "<mora-type-answer></mora-type-answer>";
        let r = render(
            "{{Front}}{{type:nc:Back}}",
            "{{Front}}<hr id=answer>{{type:nc:Back}}",
            &["hvala", "<b>thank</b> you [sound:t.mp3]"],
            false,
        );
        assert_eq!(r.question_html, format!("hvala{element}"));
        assert_eq!(r.answer_html, format!("hvala<hr id=answer>{element}"));
        assert_eq!(
            r.type_answer,
            Some(MoraTypeAnswer {
                field: "Back".into(),
                expected: "thank you".into(),
                combining: false,
            })
        );
        let empty = render("{{Front}}{{type:Back}}", "x", &["hvala", ""], false);
        assert_eq!(empty.question_html, "hvala");
        assert!(empty.type_answer.is_none());
    }

    #[test]
    fn cloze_types_its_own_deletion() {
        let mut col = Collection::new();
        let r = render_in(
            &mut col,
            "Cloze",
            "{{cloze:Text}}{{type:cloze:Text}}",
            "{{cloze:Text}}",
            &["{{c1::Beograd}} je {{c2::glavni}} grad"],
            false,
        );
        assert!(r.question_html.contains("[...]"), "{}", r.question_html);
        let answer = r.type_answer.unwrap();
        assert_eq!(
            (answer.expected.as_str(), answer.combining),
            ("Beograd", true)
        );
    }

    #[test]
    fn latex_becomes_the_image_anki_made() {
        let r = render("{{Front}}", "{{Back}}", &["[$]x^2[/$]", "b"], false);
        assert!(r.question_html.contains("<img class=latex"));
        assert!(r.media[0].starts_with("latex-"), "{:?}", r.media);
    }

    #[test]
    fn scripts_are_stripped_on_request() {
        let q = "<script src='_a.js'>x</script><img src=\"a.png\" onerror=\"x()\"\
                 onclick=y><a href=\"javascript:z()\">{{Front}}</a> 1 on=2<SCRIPT>open";
        let kept = render(q, "{{Back}}", &["f", "b"], false);
        assert!(kept.question_html.contains("onerror"));
        assert!(kept.media.contains(&"_a.js".to_string()));
        let r = render(q, "{{Back}}", &["f", "b"], true);
        assert_eq!(
            r.question_html,
            "<img src=\"a.png\" ><a href=\"\">f</a> 1 on=2"
        );
        assert_eq!(r.media, ["a.png", "_font.ttf"]);
    }

    #[test]
    fn a_broken_template_shows_its_error() {
        let mut col = Collection::new();
        let r = render_in(
            &mut col,
            "Basic",
            "{{Front}}",
            "{{Back}}",
            &["f", "b"],
            false,
        );
        let cid = CardId(r.card_id.unwrap());
        let mut nt = (*col
            .get_notetype(NotetypeId(r.notetype_id))
            .unwrap()
            .unwrap())
        .clone();
        nt.templates[0].config.q_format = "{{#Front}}".into();
        col.storage
            .add_or_update_notetype_with_existing_id(&nt)
            .unwrap();
        col.state.notetype_cache.clear();
        let out = col.mora_render_cards(&[cid], false).unwrap();
        assert!(out.renders[0].question_html.starts_with("<div>"));
        assert!(out.renders[0].question_html.len() > 20);
    }

    #[test]
    fn stock_notetypes_render() {
        let mut col = Collection::new();
        for nt in all_stock_notetypes(&col.tr) {
            if nt.is_cloze() {
                continue;
            }
            let nt = col.get_notetype_by_name(&nt.name).unwrap().unwrap();
            let mut note = nt.new_note();
            for i in 0..nt.fields.len() {
                note.set_field(i, format!("f{i}")).unwrap();
            }
            col.add_note(&mut note, DeckId(1)).unwrap();
            let cids = col.search_cards(note.id, SortMode::NoOrder).unwrap();
            for r in col.mora_render_cards(&cids, false).unwrap().renders {
                assert!(r.question_html.contains('f'), "{}: {r:?}", nt.name);
                assert!(!r.answer_html.contains(FRONT_SIDE));
            }
        }
    }
}
