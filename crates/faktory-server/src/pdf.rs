//! Vector export of stored, validated instruction sheets.

mod glyph;

use std::collections::HashMap;

use bytes::Bytes;
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str, types::TextRenderingMode};
use resvg::{
    tiny_skia::Transform,
    usvg::{
        self,
        roxmltree::{Document, Node},
    },
};

const INVALID: &str = "invalid instruction sheet";
const LIMIT: usize = 64 * 1024 * 1024;
const FONT: Name<'_> = Name(b"F");
const ART: Name<'_> = Name(b"Sheet");

#[expect(
    clippy::redundant_pub_crate,
    reason = "keep export crate-local if the module becomes public"
)]
pub(crate) fn instructions(pages: &[Bytes]) -> Result<Bytes, &'static str> {
    let count = i32::try_from(pages.len()).map_err(|_| INVALID)?;
    if !(1..=8).contains(&count) {
        return Err(INVALID);
    }
    let mut pdf = Pdf::new();
    let mut alloc = Ref::new(1);
    let catalog = alloc.bump();
    let root = alloc.bump();
    let font = alloc.bump();
    let ids: Vec<_> = pages.iter().map(|_| alloc.bump()).collect();
    pdf.catalog(catalog).pages(root);
    pdf.pages(root).kids(ids.iter().copied()).count(count);
    pdf.type1_font(font)
        .base_font(Name(b"Courier"))
        .encoding_predefined(Name(b"WinAnsiEncoding"));
    for (id, svg) in ids.into_iter().zip(pages) {
        let doc = sheet(svg)?;
        let tree =
            usvg::Tree::from_xmltree(&doc, &usvg::Options::default()).map_err(|_| INVALID)?;
        let (chunk, art) =
            svg2pdf::to_chunk(&tree, svg2pdf::ConversionOptions::default()).map_err(|_| INVALID)?;
        let mut refs = HashMap::new();
        chunk.renumber_into(&mut pdf, |old| {
            *refs.entry(old).or_insert_with(|| alloc.bump())
        });
        let stream = alloc.bump();
        let mut page = pdf.page(id);
        page.parent(root)
            .media_box(Rect::new(0., 0., 900., 1200.))
            .contents(stream);
        let mut resources = page.resources();
        resources
            .x_objects()
            .pair(ART, *refs.get(&art).ok_or(INVALID)?);
        resources.fonts().pair(FONT, font);
        resources.finish();
        page.finish();

        let mut content = Content::new();
        content
            .save_state()
            .transform([900., 0., 0., 1200., 0., 0.])
            .x_object(ART)
            .restore_state();
        // SVG pixels at 96 dpi, with the origin at the top left.
        content
            .transform([0.75, 0., 0., -0.75, 0., 1200.])
            .begin_text()
            .set_font(FONT, 30.)
            .set_text_rendering_mode(TextRenderingMode::Invisible);
        text_layer(doc.root_element(), Transform::identity(), &mut content);
        content.end_text();
        pdf.stream(stream, &content.finish());
        if pdf.len() > LIMIT {
            return Err(INVALID);
        }
    }
    let bytes = pdf.finish();
    if bytes.len() > LIMIT {
        return Err(INVALID);
    }
    Ok(bytes.into())
}

fn sheet(svg: &[u8]) -> Result<Document<'_>, &'static str> {
    if svg.len() > crate::render::MAX_INSTRUCTIONS_SVG_BYTES {
        return Err(INVALID);
    }
    crate::render::validate_page(svg, crate::model::Page::Instructions(1))?;
    Document::parse(std::str::from_utf8(svg).map_err(|_| INVALID)?).map_err(|_| INVALID)
}

#[allow(clippy::cast_possible_truncation)]
fn transform(node: Node<'_, '_>) -> Option<Transform> {
    let Some(value) = node.attribute("transform") else {
        return Some(Transform::identity());
    };
    let t = value.parse::<svgtypes::Transform>().ok()?;
    Some(Transform::from_row(
        t.a as f32, t.b as f32, t.c as f32, t.d as f32, t.e as f32, t.f as f32,
    ))
}

fn text_layer(group: Node<'_, '_>, parent: Transform, content: &mut Content) {
    let Some(local) = transform(group) else {
        return;
    };
    let matrix = parent.pre_concat(local);
    if !matrix.is_valid() {
        return;
    }
    let mut word = Word::default();
    for node in group.children().filter(Node::is_element) {
        if node.has_tag_name("path")
            && node.has_attribute("transform")
            && let Some(c) = node.attribute("d").and_then(glyph::decode)
            && let Some(t) = transform(node)
        {
            // Both renderers omit spaces, leaving a 10 or 11 unit gap.
            if (t.tx - word.end).abs() > 5. || (t.ty - word.y).abs() > 0.1 {
                word.emit(matrix, content);
            }
            if word.bytes.is_empty() {
                word.x = t.tx;
                word.y = t.ty;
            }
            word.bytes.push(c);
            word.end = t.tx + glyph::advance(c);
        } else {
            word.emit(matrix, content);
            if node.has_tag_name("g") {
                text_layer(node, matrix, content);
            }
        }
    }
    word.emit(matrix, content);
}

#[derive(Default)]
struct Word {
    bytes: Vec<u8>,
    x: f32,
    y: f32,
    end: f32,
}

impl Word {
    fn emit(&mut self, matrix: Transform, content: &mut Content) {
        if self.bytes.is_empty() {
            return;
        }
        // The sheet font uses the same outline for O and zero.
        for token in self.bytes.split_mut(|b| !b.is_ascii_alphanumeric()) {
            if token.iter().any(u8::is_ascii_uppercase)
                && !token.iter().any(|b| matches!(b, b'1'..=b'9'))
            {
                for b in token {
                    if *b == b'0' {
                        *b = b'O';
                    }
                }
            }
        }
        // Courier advances by 0.6 em. Fit each run to its actual SVG span.
        let length =
            f32::from(u16::try_from(self.bytes.len()).expect("bounded by document node count"));
        let t = matrix
            .pre_translate(self.x, self.y + 22.)
            .pre_scale((self.end - self.x) / (18. * length), -1.);
        if t.is_valid() {
            content
                .set_text_matrix([t.sx, t.ky, t.kx, t.sy, t.tx, t.ty])
                .show(Str(&self.bytes));
        }
        self.bytes.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(body: &str) -> Bytes {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="1600">{body}</svg>"#
        )
        .into()
    }

    #[test]
    fn vector_pages_with_rotated_and_spaced_text() {
        let svg = page(
            r##"<g fill="none" stroke="#fff" transform="translate(10 80) rotate(-90)">
            <path transform="translate(0 0)" d="M7 0Q0 0 0 7V15Q0 22 7 22T14 15V7Q14 0 7 0Z"/>
            <path transform="translate(20 0)" d="M0 0V22M14 0L0 14M6 8L14 22"/>
            <path transform="translate(51 0)" d="M2 5L8 0V22M2 22H14"/>
            <path transform="translate(71 0)" d="M7 0Q0 0 0 7V15Q0 22 7 22T14 15V7Q14 0 7 0Z"/>
        </g>"##,
        );
        let pdf = instructions(&[svg, page("")]).unwrap();
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Count 2"));
        assert!(text.contains("/Subtype /Form"));
        assert!(!text.contains("/Subtype /Image"));
        assert!(text.contains("3 Tr"));
        assert!(text.contains("32 80 Tm\n(OK) Tj"));
        assert!(text.contains("32 29 Tm\n(10) Tj"));
    }

    #[test]
    fn rejects_invalid_pages() {
        assert!(instructions(&[]).is_err());
        assert!(instructions(&vec![page(""); 9]).is_err());
        assert!(instructions(&[page("<image href='file:///tmp/x'/>")]).is_err());
        assert!(instructions(&[page(""), Bytes::from_static(b"<svg/>")]).is_err());
    }
}
