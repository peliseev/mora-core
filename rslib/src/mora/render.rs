// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! Card renders for the API: ready HTML with sound and the type-in answer
//! taken out as data, so that the client brings its own player and field.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use anki_proto::card_rendering::av_tag;
use anki_proto::card_rendering::AvTag;
use percent_encoding_iri::percent_decode_str;
use regex::Regex;
use serde::Serialize;

use super::pack::mora_css_key;
use crate::card_rendering::extract_av_tags;
use crate::cloze::extract_cloze_for_typing;
use crate::latex::extract_latex;
use crate::notetype::NotetypeKind;
use crate::prelude::*;
use crate::template::RenderedNode;
use crate::text::decode_entities;
use crate::text::encode_iri_paths;
use crate::text::extract_media_refs;
use crate::text::extract_underscored_css_imports;
use crate::text::extract_underscored_references;
use crate::text::strip_html_for_tts;
use crate::typeanswer::strip_expected;

/// Stands for `{{FrontSide}}` while the answer is rendered. The question goes
/// in afterwards with its `[anki:play:q:N]` markers, as in Anki: its sounds
/// are the question's, not played again as the answer's.
const FRONT_SIDE: &str = "\u{e000}mora-front-side\u{e000}";

/// Renders of one request stop at this much HTML: a note may hold inline
/// images, and each card repeats them.
const MAX_RENDER_BYTES: usize = 32 * 1024 * 1024;

static PLAY_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[anki:play:[qa]:\d+\]").unwrap());
static TYPE_ANSWER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\[type:(.+?)\]\]").unwrap());
/// Not a file of the media folder: a URL with a scheme, `//host` or a
/// fragment.
static NOT_A_MEDIA_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z][a-z0-9+.-]*:|//|#)").unwrap());

/// `{{hint:Field}}` as hint_filter() writes it, up to the hidden text.
static HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?s)<a class=hint href="\#"\nonclick="[^"]*" draggable=false>\n(.*?)</a>\n"#,
        r#"<div id="hint[0-9a-f]+" class=hint style="display: none">"#
    ))
    .unwrap()
});
static DIV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<(/?)div\b[^>]*>?").unwrap());

/// Elements added to ammonia's list. None of them runs scripts: no frames,
/// objects, forms or SVG animation.
const EXTRA_TAGS: &[&str] = &[
    "address",
    "audio",
    "big",
    "dir",
    "font",
    "legend",
    "main",
    "menu",
    "picture",
    "section",
    "source",
    "style",
    "tfoot",
    "track",
    "video",
    "mora-type-answer",
    // SVG
    "svg",
    "circle",
    "clipPath",
    "defs",
    "desc",
    "ellipse",
    "filter",
    "g",
    "image",
    "line",
    "linearGradient",
    "marker",
    "mask",
    "path",
    "pattern",
    "polygon",
    "polyline",
    "radialGradient",
    "rect",
    "stop",
    "symbol",
    "text",
    "textPath",
    "tspan",
    // MathML
    "math",
    "menclose",
    "mfrac",
    "mi",
    "mmultiscripts",
    "mn",
    "mo",
    "mover",
    "mpadded",
    "mphantom",
    "mprescripts",
    "mroot",
    "mrow",
    "ms",
    "mspace",
    "msqrt",
    "mstyle",
    "msub",
    "msubsup",
    "msup",
    "mtable",
    "mtd",
    "mtext",
    "mtr",
    "munder",
    "munderover",
    "semantics",
];

/// Every attribute except `on*`: card HTML uses many, and in the elements
/// above only the handlers and URLs (checked by ammonia) run scripts.
static ATTRIBUTE_PREFIXES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let letters = || 'a'..='z';
    letters()
        .filter(|c| *c != 'o')
        .map(String::from)
        .chain(letters().filter(|c| *c != 'n').map(|c| format!("o{c}")))
        .collect()
});

static WITHOUT_SCRIPTS: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
    let mut builder = ammonia::Builder::default();
    builder
        .clean_content_tags(["script", "iframe", "noembed", "noframes"].into())
        .add_tags(EXTRA_TAGS)
        .add_generic_attribute_prefixes(ATTRIBUTE_PREFIXES.iter().map(String::as_str))
        .add_url_schemes(&["data"])
        .attribute_filter(|element, attribute, value| {
            let link = attribute == "href" && element != "image";
            (!link || !is_data_url(value)).then(|| value.into())
        })
        .link_rel(None);
    builder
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

/// Counts the HTML of a request's renders against MAX_RENDER_BYTES.
#[derive(Default)]
pub(crate) struct RenderBudget(usize);

impl RenderBudget {
    /// False when the limit is passed.
    pub(crate) fn add(&mut self, render: &MoraRender) -> bool {
        self.0 += render.question_html.len() + render.answer_html.len();
        self.0 <= MAX_RENDER_BYTES
    }
}

impl Collection {
    /// Renders of existing cards, in the order asked. `strip_scripts` takes
    /// template JS out. None: together they are too large.
    pub fn mora_render_cards(
        &mut self,
        ids: &[CardId],
        strip_scripts: bool,
    ) -> Result<Option<MoraRenders>> {
        let mut out = MoraRenders {
            renders: vec![],
            missing: vec![],
        };
        let mut budget = RenderBudget::default();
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
            if !budget.add(&render) {
                return Ok(None);
            }
            out.renders.push(render);
        }
        Ok(Some(out))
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
        let blank = self.tr.card_templates_blank();
        let (question, _) = extract_latex(&question, nt.config.latex_svg);
        let (answer, tags) = extract_av_tags(answer, false, &self.tr);
        // As extract_av_tags() does for the rest of the text.
        add_av(&mut av, "a", tags, &question.replace("[...]", &blank));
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
        // As the desktop does before showing a card.
        let question_html = encode_iri_paths(&question_html).into_owned();
        let answer_html = encode_iri_paths(&answer_html).into_owned();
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
        let out = self.render_card_with_front_side(
            note,
            card,
            nt,
            template,
            false,
            false,
            Some(FRONT_SIDE),
        )?;
        Ok((joined(&out.qnodes), joined(&out.anodes)))
    }
}

/// The text of a side. Usually one node; an empty side has none, and a card
/// that should not exist has one more with Anki's note about it.
fn joined(nodes: &[RenderedNode]) -> String {
    nodes
        .iter()
        .map(|node| match node {
            RenderedNode::Text { text } => text.as_str(),
            // Only in a partial render.
            RenderedNode::Replacement { current_text, .. } => current_text.as_str(),
        })
        .collect()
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
                // `speed=nan` parses, but JSON has no such number.
                speed: if tts.speed.is_finite() {
                    tts.speed
                } else {
                    1.0
                },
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
    // The text Anki compares the typed answer with.
    let expected = strip_expected(&text);
    (!expected.is_empty()).then(|| MoraTypeAnswer {
        field: field.to_string(),
        expected,
        combining: !modifiers.contains(&"nc"),
    })
}

/// Files of the media folder that the render needs, its CSS included: the
/// names on disk, while the HTML has them as URLs.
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
    let mut srcs = HashSet::new();
    for html in [question, answer] {
        for media in extract_media_refs(html) {
            // Here a `#` is part of the name: encode_iri_paths() makes it %23.
            add(file_of_url(&media.fname_decoded).into());
            srcs.insert(media.fname_decoded);
        }
        for name in extract_underscored_references(html) {
            let name = decode_entities(name);
            if !["_blank", "_self", "_parent", "_top"].contains(&name.as_ref())
                && !srcs.contains(&name)
            {
                add(file_of_url(without_fragment(&name)).into());
            }
        }
    }
    for name in extract_underscored_css_imports(css) {
        add(file_of_url(without_fragment(name)).into());
    }
    out
}

/// `_icons.svg#home` is a part of a file.
fn without_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(file, _)| file)
}

/// The file a browser asks for: cards imported from the web may have
/// `my%20image.png` or `_script.js?v=2`.
fn file_of_url(url: &str) -> String {
    if NOT_A_MEDIA_FILE.is_match(url) {
        return url.into();
    }
    let path = url.split_once('?').map_or(url, |(path, _)| path);
    percent_decode_str(path).decode_utf8_lossy().into_owned()
}

fn is_data_url(url: &str) -> bool {
    // Browsers skip these characters in a scheme.
    let url: String = url
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .take(5)
        .collect();
    url.eq_ignore_ascii_case("data:")
}

/// The HTML without anything that runs scripts. It goes through an HTML
/// parser, so a browser reads the result the way it was checked.
fn without_scripts(html: &str) -> String {
    WITHOUT_SCRIPTS
        .clean(&hints_without_scripts(html))
        .to_string()
}

/// `{{hint:Field}}` opens by a script. `<details>` does it without one.
fn hints_without_scripts(html: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut rest = html;
    while let Some(caps) = HINT.captures(rest) {
        let whole = caps.get(0).unwrap();
        out.push_str(&rest[..whole.start()]);
        out.push_str("<details class=hint><summary>");
        out.push_str(&caps[1]);
        out.push_str("</summary><div>");
        rest = &rest[whole.end()..];
        let closing_tag = closing_tag_of_div(rest);
        out.push_str(&rest[..closing_tag.start]);
        out.push_str("</div></details>");
        rest = &rest[closing_tag.end..];
    }
    if out.is_empty() {
        return html.into();
    }
    out.push_str(rest);
    out.into()
}

/// The tag that closes the div whose content starts `html`.
fn closing_tag_of_div(html: &str) -> Range<usize> {
    let mut depth = 1;
    for caps in DIV.captures_iter(html) {
        depth += if caps[1].is_empty() { 1 } else { -1 };
        if depth == 0 {
            return caps.get(0).unwrap().range();
        }
    }
    html.len()..html.len()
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
        nt.config.css = "@font-face { src: url('_font.ttf#Name'); }".into();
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
        let mut out = col
            .mora_render_cards(&[cid, CardId(42)], strip)
            .unwrap()
            .unwrap();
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
        assert_eq!(r.question_html, "<img src=\"a.png\"><a>f</a> 1 on=2");
        assert_eq!(r.media, ["a.png", "_font.ttf"]);
    }

    #[test]
    fn stripped_html_has_no_way_to_a_script() {
        for html in [
            "<scr<script></script>ipt>alert(1)</script>",
            "<img src=x title=\"a' onerror=alert(1)>",
            "<img src=x title='\"' onerror=alert(1) alt='\"'>",
            "<svg/onload=alert(1)>",
            "<svg><script>alert(1)</script></svg>",
            "<svg><animate attributeName=href values=javascript:alert(1) /></svg>",
            "<a href=\"&#106;avascript:alert(1)\">x</a>",
            "<a href=\"java\tscript:alert(1)\">x</a>",
            "<a href=\" data:text/html,<script>alert(1)</script>\">x</a>",
            "<iframe srcdoc=\"<script>alert(1)</script>\"></iframe>",
            "<object data=\"data:text/html,<script>alert(1)</script>\"></object>",
            "<form action=javascript:alert(1)><button formaction=javascript:alert(1)>x</button>",
            "<math><style><img src=x onerror=alert(1)></style></math>",
            "<base href=\"https://x.test/\"><meta http-equiv=refresh content=\"0;url=x\">",
        ] {
            let out = without_scripts(html).to_lowercase();
            // Text of a tag that was taken apart may stay, as text.
            let tags: String = Regex::new("<[^>]*>")
                .unwrap()
                .find_iter(&out)
                .map(|m| m.as_str())
                .collect();
            for bad in [
                "script", "onerror", "onload", "data:", "iframe", "action", "animate", "base",
                "meta",
            ] {
                assert!(!tags.contains(bad), "{html} -> {out}");
            }
        }
    }

    #[test]
    fn stripping_keeps_ordinary_html() {
        for html in [
            "<a href=\"https://x.test/online=1\" title=\"once = 1\">x</a>",
            "<div class=\"card one\" id=\"qa\" style=\"color: red\" data-x=\"1\">\\(a&lt;b\\)</div>",
            "<style>.one > b { color: red }</style><font color=\"red\">x</font>",
            "<img src=\"data:image/png;base64,AAAA\"><audio src=\"a.mp3\" controls=\"\"></audio>",
            "<svg viewBox=\"0 0 1 1\"><path d=\"M0 0\" opacity=\"1\"></path></svg>",
            "<ruby>漢<rt>kan</rt></ruby>[anki:play:q:0]<mora-type-answer></mora-type-answer>",
        ] {
            assert_eq!(without_scripts(html), html);
        }
    }

    #[test]
    fn a_hint_opens_without_scripts() {
        let fields = ["f", "<div>one</div> two"];
        let kept = render("{{Front}}{{hint:Back}}!", "x", &fields, false);
        assert!(kept.question_html.contains("onclick"));
        let r = render("{{Front}}{{hint:Back}}!", "x", &fields, true);
        assert_eq!(
            r.question_html.replace('\n', ""),
            "f<details class=\"hint\"><summary>Back</summary>\
             <div><div>one</div> two</div></details>!"
        );
        // A closing tag too many ends the hint, not the card.
        let r = render("{{hint:Back}}!", "x", &["f", "a</DIV >b"], true);
        assert!(
            r.question_html.contains("<div>a</div></details>b"),
            "{}",
            r.question_html
        );
        assert!(r.question_html.ends_with('!'));
    }

    #[test]
    fn a_card_that_should_not_exist_says_so() {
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
        let mut note = col
            .storage
            .get_note(col.storage.get_card(cid).unwrap().unwrap().note_id)
            .unwrap()
            .unwrap();
        note.set_field(0, "").unwrap();
        col.update_note(&mut note).unwrap();
        let out = col.mora_render_cards(&[cid], false).unwrap().unwrap();
        let empty = col.tr.card_template_rendering_empty_front();
        for html in [&out.renders[0].question_html, &out.renders[0].answer_html] {
            assert!(html.contains(empty.as_ref()), "{html}");
        }
        // An answer side with nothing on it.
        let r = render("{{Front}}", "{{Back}}", &["f", ""], false);
        assert_eq!(r.answer_html, "");
    }

    #[test]
    fn expected_answer_is_the_text_anki_compares() {
        let r = render(
            "{{Front}}{{type:Back}}",
            "x",
            &["f", "<div>foo</div><div>bar</div>"],
            false,
        );
        assert_eq!(r.type_answer.unwrap().expected, "foo bar");
    }

    #[test]
    fn front_side_in_a_comment_or_with_other_delimiters() {
        let r = render(
            "{{Front}}",
            "<!-- {{FrontSide}} -->{{Back}}",
            &["f", "b"],
            false,
        );
        assert_eq!(r.answer_html, "<!-- {{FrontSide}} -->b");
        let r = render(
            "{{Front}} [sound:a.mp3]",
            "{{=<% %>=}}<%FrontSide%><%Back%>",
            &["f", "b"],
            false,
        );
        assert_eq!(r.answer_html, "f [anki:play:q:0]b");
    }

    #[test]
    fn media_are_files_and_their_urls_are_encoded() {
        let r = render(
            "{{Front}}<a href=\"https://x.test\" target=\"_blank\">x</a><script src=\"_s.js?v=2\"></script>",
            "{{Back}}",
            &[
                "<img src=\"what #1.png\"><img src=\"_a&amp;b.png\"><img src=\"my%20image.png\">",
                "b",
            ],
            false,
        );
        assert_eq!(
            r.media,
            [
                "what #1.png",
                "_a&b.png",
                "my image.png",
                "_s.js",
                "_font.ttf"
            ]
        );
        assert!(r.question_html.contains("src=\"what%20%231.png\""));
        assert!(r.question_html.contains("src=\"my%20image.png\""));
        let r = render(
            "{{Front}}<use href=\"_icons.svg#home\"/>",
            "{{Back}}",
            &["<img src=\"_a #1.png\">", "b"],
            false,
        );
        assert_eq!(r.media, ["_a #1.png", "_icons.svg", "_font.ttf"]);
    }

    #[test]
    fn tts_of_a_cloze_front_says_blank() {
        let mut col = Collection::new();
        let r = render_in(
            &mut col,
            "Cloze",
            "{{cloze:Text}}",
            "[anki:tts lang=en_US speed=nan]{{FrontSide}}[/anki:tts]{{cloze:Text}}",
            &["{{c1::Beograd}} je grad"],
            false,
        );
        let json = serde_json::to_value(&r.av).unwrap();
        assert_eq!(json[0]["text"], "blank je grad");
        assert_eq!(json[0]["speed"], 1.0);
    }

    #[test]
    fn renders_have_a_size_limit() {
        let mut col = Collection::new();
        let big = "x".repeat(MAX_RENDER_BYTES / 7);
        let r = render_in(&mut col, "Basic", "{{Front}}", "{{Front}}", &[&big], false);
        let cid = CardId(r.card_id.unwrap());
        assert!(col.mora_render_cards(&[cid; 3], false).unwrap().is_some());
        assert!(col.mora_render_cards(&[cid; 4], false).unwrap().is_none());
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
        let out = col.mora_render_cards(&[cid], false).unwrap().unwrap();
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
            let out = col.mora_render_cards(&cids, false).unwrap().unwrap();
            assert_eq!(out.renders.len(), cids.len());
            for r in out.renders {
                // The reversed card asks for the second field.
                let asked = format!("f{}", r.ord.min(1));
                assert!(r.question_html.contains(&asked), "{}: {r:?}", nt.name);
                assert!(r.answer_html.contains("f0"), "{}: {r:?}", nt.name);
                assert!(!r.answer_html.contains(FRONT_SIDE));
                assert!(!r.question_html.contains("<div>"), "{}: {r:?}", nt.name);
            }
        }
    }
}
