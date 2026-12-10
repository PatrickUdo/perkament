//! Alinea's bewerken zoals in een tekstverwerker: regels toevoegen, wijzigen, weghalen.
use lopdf::{Document, Object, Stream, dictionary};
use perkament::pdfops;
use perkament::textedit::{self, Replaced, TextLine};

const PAGE: &[u8] = b"BT /F2 14 Tf 72 740 Td (Kop) Tj ET \
BT /F1 11 Tf 72 700 Td 13 TL (Eerste regel van de alinea) Tj T* (Tweede regel) Tj T* (Derde regel) Tj ET \
BT /F1 11 Tf 400 687 Td (Andere kolom) Tj ET \
BT /F1 11 Tf 72 600 Td (Ver weg) Tj ET";

fn build() -> Document {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font = |doc: &mut Document, base: &str| {
        doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => base, "Encoding" => "WinAnsiEncoding" })
    };
    let f1 = font(&mut doc, "Helvetica");
    let f2 = font(&mut doc, "Helvetica-Bold");
    let c = doc.add_object(Stream::new(dictionary! {}, PAGE.to_vec()));
    let p = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => c,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => f1, "F2" => f2 } },
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(
            dictionary! { "Type" => "Pages", "Kids" => vec![p.into()], "Count" => 1 },
        ),
    );
    let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", cat);
    let mut out = vec![];
    doc.save_to(&mut out).unwrap();
    pdfops::load(&out).unwrap()
}

fn lines(doc: &Document) -> Vec<TextLine> {
    textedit::text_lines(doc, 0).unwrap()
}

fn block(doc: &Document, clicked: &str) -> Vec<TextLine> {
    let all = lines(doc);
    let index = all.iter().position(|l| l.text == clicked).unwrap();
    textedit::paragraph(&all, index)
        .into_iter()
        .map(|i| all[i].clone())
        .collect()
}

fn texts(block: &[TextLine]) -> Vec<&str> {
    block.iter().map(|l| l.text.as_str()).collect()
}

fn baseline(doc: &Document, text: &str) -> f32 {
    let line = lines(doc)
        .into_iter()
        .find(|l| l.text == text)
        .unwrap_or_else(|| panic!("{text:?} ontbreekt"));
    // quad[0] ligt 0,24 lettergrootte onder de basislijn.
    line.quad[0].1 + 0.24 * 11.0
}

#[test]
fn a_click_selects_the_whole_paragraph_and_nothing_else() {
    let doc = build();
    for clicked in ["Eerste regel van de alinea", "Tweede regel", "Derde regel"] {
        assert_eq!(
            texts(&block(&doc, clicked)),
            ["Eerste regel van de alinea", "Tweede regel", "Derde regel"]
        );
    }
    assert_eq!(texts(&block(&doc, "Kop")), ["Kop"]);
    assert_eq!(texts(&block(&doc, "Andere kolom")), ["Andere kolom"]);
    assert_eq!(texts(&block(&doc, "Ver weg")), ["Ver weg"]);
}

#[test]
fn enter_adds_a_line_below_in_the_same_font_and_spacing() {
    let mut doc = build();
    let b = block(&doc, "Tweede regel");
    let outcome = textedit::replace_block(
        &mut doc,
        0,
        &b,
        "Eerste regel van de alinea\nTweede regel\nDerde regel\nVierde regel",
    )
    .unwrap();
    assert_eq!(outcome, Replaced::OriginalFont);
    assert!((baseline(&doc, "Vierde regel") - (700.0 - 3.0 * 13.0)).abs() < 0.05);
    // De nieuwe regel hoort er nu bij: nog een keer bewerken pakt alle vier.
    assert_eq!(texts(&block(&doc, "Vierde regel")).len(), 4);
}

#[test]
fn lines_can_be_changed_removed_and_left_alone() {
    let mut doc = build();
    let b = block(&doc, "Eerste regel van de alinea");
    textedit::replace_block(
        &mut doc,
        0,
        &b,
        "Eerste regel van de alinea\nTweede, nu aangepast",
    )
    .unwrap();
    let all: Vec<String> = lines(&doc).into_iter().map(|l| l.text).collect();
    assert!(all.contains(&"Eerste regel van de alinea".to_string()));
    assert!(all.contains(&"Tweede, nu aangepast".to_string()));
    assert!(!all.contains(&"Derde regel".to_string()), "{all:?}");
    assert!(all.contains(&"Andere kolom".to_string()) && all.contains(&"Kop".to_string()));
}

#[test]
fn an_empty_line_in_between_leaves_room() {
    let mut doc = build();
    let b = block(&doc, "Derde regel");
    textedit::replace_block(
        &mut doc,
        0,
        &b,
        "Eerste regel van de alinea\nTweede regel\nDerde regel\n\nNa een witregel",
    )
    .unwrap();
    assert!((baseline(&doc, "Na een witregel") - (700.0 - 4.0 * 13.0)).abs() < 0.05);
}

#[test]
fn nothing_changes_without_changes() {
    let mut doc = build();
    let before = doc.get_page_content(pdfops::page_ids(&doc)[0]);
    let b = block(&doc, "Derde regel");
    textedit::replace_block(
        &mut doc,
        0,
        &b,
        "Eerste regel van de alinea\nTweede regel\nDerde regel\n",
    )
    .unwrap();
    assert_eq!(doc.get_page_content(pdfops::page_ids(&doc)[0]), before);
}

#[test]
fn a_single_line_gets_a_sensible_line_spacing() {
    let mut doc = build();
    let b = block(&doc, "Ver weg");
    textedit::replace_block(&mut doc, 0, &b, "Ver weg\nEn nog een regel").unwrap();
    assert!((baseline(&doc, "En nog een regel") - (600.0 - 1.2 * 11.0)).abs() < 0.2);
}

#[test]
fn new_lines_render() {
    let mut doc = build();
    let b = block(&doc, "Derde regel");
    textedit::replace_block(
        &mut doc,
        0,
        &b,
        "Eerste regel van de alinea\nTweede regel\nDerde regel\nVierde regel",
    )
    .unwrap();
    let bytes = pdfops::to_bytes(&mut doc).unwrap();
    let png = perkament::render::render_png(bytes, 0, 1.0).unwrap();
    let img = image::load_from_memory(&png).unwrap().to_luma8();
    // Rij net boven de basislijn van de vierde regel (PDF y=661, beeld y=842-661).
    let row = 842 - 661 - 3;
    let dark = (72..200)
        .filter(|x| img.get_pixel(*x, row)[0] < 128)
        .count();
    assert!(dark > 5, "geen inkt op de nieuwe regel");
}
