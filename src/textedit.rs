//! Bestaande tekst op een pagina opsporen en vervangen.
//!
//! De content streams van de pagina worden hier zelf ontleed, met van elk
//! token de bytepositie. Vervangen gebeurt door alleen de bytes van de
//! betrokken tekstoperatoren te vervangen: de rest van de pagina blijft
//! byte-voor-byte gelijk. Er wordt dus nooit een hele pagina opnieuw
//! weggeschreven via een parser die inhoud kan kwijtraken.
//!
//! Fragmenten die op dezelfde basislijn op elkaar aansluiten vormen één regel.
//! Bij vervangen komt de nieuwe tekst in het eerste fragment; de overige
//! fragmenten worden leeg maar houden hun breedte, zodat wat erna komt op
//! zijn plaats blijft.

use crate::i18n::t;
use crate::pdfops::{content_string, overlay, page_id, page_ids, text_width};
use anyhow::{Result, anyhow, bail};
use lopdf::{Dictionary, Document, Encoding, Object, ObjectId, Stream, dictionary};
use std::collections::HashMap;

type Matrix = [f32; 6];
type Range = (usize, usize);
const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
/// Fragmenten verder uit elkaar dan dit (in em) horen niet bij dezelfde regel.
const MAX_GAP_EM: f32 = 0.8;
/// Hoe diep `q` genest bewaard wordt (Acrobat houdt het op 28).
const MAX_SAVE_DEPTH: usize = 256;
const DEFAULT_SPACE: f32 = 280.0;

/// `a × b` in PDF-notatie: eerst `a` toepassen, dan `b`.
fn mul(a: Matrix, b: Matrix) -> Matrix {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

// ---------------------------------------------------------------------------
// Ontleden van de content stream
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Operand {
    Num(f32),
    Name(Vec<u8>),
    Str(Vec<u8>),
    Array(Vec<Operand>),
    Other,
}

#[derive(Debug)]
struct Operation {
    op: Vec<u8>,
    operands: Vec<Operand>,
    /// Van het begin van de eerste operand tot en met de operator.
    range: Range,
    /// Begin van elke operand op het hoogste niveau (voor het knippen van delen).
    starts: Vec<usize>,
}

fn is_space(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delimiter(b: u8) -> bool {
    b"()<>[]{}/%".contains(&b)
}

/// Een operand, of het woord van een operator.
enum Token {
    Operand(Operand),
    Operator(Vec<u8>),
}

struct Lexer<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Lexer<'_> {
    fn skip_blank(&mut self) {
        while let Some(&b) = self.data.get(self.pos) {
            if is_space(b) {
                self.pos += 1;
            } else if b == b'%' {
                while self
                    .data
                    .get(self.pos)
                    .is_some_and(|&c| c != b'\n' && c != b'\r')
                {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn regular(&mut self) -> &[u8] {
        let start = self.pos;
        while self
            .data
            .get(self.pos)
            .is_some_and(|&b| !is_space(b) && !is_delimiter(b))
        {
            self.pos += 1;
        }
        &self.data[start..self.pos]
    }

    fn literal_string(&mut self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut depth = 1;
        self.pos += 1;
        loop {
            let b = *self.data.get(self.pos)?;
            self.pos += 1;
            match b {
                b'(' => {
                    depth += 1;
                    out.push(b);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(out);
                    }
                    out.push(b);
                }
                b'\\' => {
                    let e = *self.data.get(self.pos)?;
                    self.pos += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'0'..=b'7' => {
                            let mut value = (e - b'0') as u32;
                            for _ in 0..2 {
                                match self.data.get(self.pos) {
                                    Some(&d @ b'0'..=b'7') => {
                                        value = value * 8 + (d - b'0') as u32;
                                        self.pos += 1;
                                    }
                                    _ => break,
                                }
                            }
                            out.push(value as u8);
                        }
                        b'\r' => {
                            if self.data.get(self.pos) == Some(&b'\n') {
                                self.pos += 1;
                            }
                        }
                        b'\n' => {}
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
    }

    fn hex_string(&mut self) -> Option<Vec<u8>> {
        self.pos += 1;
        let mut digits = Vec::new();
        loop {
            let b = *self.data.get(self.pos)?;
            self.pos += 1;
            match b {
                b'>' => break,
                _ if is_space(b) => {}
                _ => digits.push((b as char).to_digit(16)? as u8),
            }
        }
        if digits.len() % 2 == 1 {
            digits.push(0);
        }
        Some(digits.chunks(2).map(|p| p[0] << 4 | p[1]).collect())
    }

    /// Slaat een inline-afbeelding over; `self.pos` staat direct na `BI`.
    fn inline_image(&mut self) -> Option<()> {
        let mut length = None;
        let mut key: Vec<u8> = Vec::new();
        loop {
            self.skip_blank();
            let start = self.pos;
            match *self.data.get(self.pos)? {
                b'/' => {
                    self.pos += 1;
                    key = self.regular().to_vec();
                }
                b'(' => {
                    self.literal_string()?;
                }
                b'<' if self.data.get(self.pos + 1) == Some(&b'<') => self.pos += 2,
                b'<' => {
                    self.hex_string()?;
                }
                b'>' if self.data.get(self.pos + 1) == Some(&b'>') => self.pos += 2,
                b'[' | b']' => self.pos += 1,
                _ => {
                    let word = self.regular().to_vec();
                    if word == b"ID" {
                        break;
                    }
                    if key == b"L" || key == b"Length" {
                        length = std::str::from_utf8(&word)
                            .ok()
                            .and_then(|w| w.parse::<usize>().ok());
                    }
                }
            }
            if self.pos == start {
                return None;
            }
        }
        // Na ID volgt precies één witruimteteken, daarna de beelddata.
        if self.data.get(self.pos).is_some_and(|&b| is_space(b)) {
            self.pos += 1;
        }
        let data = self.data;
        let ends_here = |at: usize| {
            data.get(at..at + 2) == Some(b"EI".as_slice())
                && data
                    .get(at + 2)
                    .is_none_or(|&b| is_space(b) || is_delimiter(b))
        };
        if let Some(len) = length {
            let mut at = self.pos.checked_add(len)?;
            while data.get(at).is_some_and(|&b| is_space(b)) {
                at += 1;
            }
            if ends_here(at) {
                self.pos = at + 2;
                return Some(());
            }
        }
        let mut at = self.pos;
        while at + 2 <= data.len() {
            if (at == self.pos || is_space(data[at - 1])) && ends_here(at) {
                self.pos = at + 2;
                return Some(());
            }
            at += 1;
        }
        None
    }

    fn number(word: &[u8]) -> Option<f32> {
        let text = std::str::from_utf8(word).ok()?;
        if let Ok(value) = text.parse::<f32>() {
            return value.is_finite().then_some(value);
        }
        // Soepel met vormen als "--5" of "5-", die in het wild voorkomen.
        let negative = text.bytes().filter(|&b| b == b'-').count() % 2 == 1;
        let digits: String = text
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let value = digits.parse::<f32>().ok().filter(|v| v.is_finite())?;
        Some(if negative { -value } else { value })
    }

    /// Leest één operand of operator. `Ok(None)` aan het einde, `Err` bij iets onleesbaars.
    fn token(&mut self, depth: usize) -> Result<Option<Token>, ()> {
        self.skip_blank();
        let Some(&b) = self.data.get(self.pos) else {
            return Ok(None);
        };
        let operand = match b {
            b'(' => Operand::Str(self.literal_string().ok_or(())?),
            b'<' if self.data.get(self.pos + 1) == Some(&b'<') => {
                self.pos += 2;
                // Woordenboek (bij BDC/DP): inhoud overslaan tot de bijpassende >>.
                loop {
                    self.skip_blank();
                    if self.data.get(self.pos..self.pos + 2) == Some(b">>".as_slice()) {
                        self.pos += 2;
                        break;
                    }
                    if depth > 16 || self.token(depth + 1)?.is_none() {
                        return Err(());
                    }
                }
                Operand::Other
            }
            b'<' => Operand::Str(self.hex_string().ok_or(())?),
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_blank();
                    if self.data.get(self.pos) == Some(&b']') {
                        self.pos += 1;
                        break;
                    }
                    if depth > 16 {
                        return Err(());
                    }
                    match self.token(depth + 1)? {
                        Some(Token::Operand(item)) => items.push(item),
                        _ => return Err(()),
                    }
                }
                Operand::Array(items)
            }
            b'/' => {
                self.pos += 1;
                Operand::Name(self.regular().to_vec())
            }
            b')' | b'>' | b']' | b'{' | b'}' => return Err(()),
            _ => {
                let word = self.regular().to_vec();
                if word.is_empty() {
                    return Err(());
                }
                if matches!(word[0], b'0'..=b'9' | b'+' | b'-' | b'.') {
                    Operand::Num(Self::number(&word).ok_or(())?)
                } else if word == b"true" || word == b"false" || word == b"null" {
                    Operand::Other
                } else {
                    return Ok(Some(Token::Operator(word)));
                }
            }
        };
        Ok(Some(Token::Operand(operand)))
    }
}

/// Ontleedt zoveel van de inhoud als veilig kan. Bij iets onleesbaars stopt
/// het; wat ervoor staat blijft bruikbaar, want vervangen raakt alleen de
/// bytes van bekende operatoren.
fn parse(data: &[u8]) -> Vec<Operation> {
    let mut lexer = Lexer { data, pos: 0 };
    let mut out = Vec::new();
    let mut operands = Vec::new();
    let mut starts = Vec::new();
    loop {
        lexer.skip_blank();
        let start = lexer.pos;
        match lexer.token(0) {
            Ok(Some(Token::Operand(operand))) => {
                operands.push(operand);
                starts.push(start);
            }
            Ok(Some(Token::Operator(op))) => {
                if op == b"BI" && lexer.inline_image().is_none() {
                    break;
                }
                let begin = starts.first().copied().unwrap_or(start);
                out.push(Operation {
                    op,
                    operands: std::mem::take(&mut operands),
                    range: (begin, lexer.pos),
                    starts: std::mem::take(&mut starts),
                });
            }
            Ok(None) | Err(()) => break,
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Lettertypen
// ---------------------------------------------------------------------------

struct Font<'a> {
    name: String,
    encoding: Option<Encoding<'a>>,
    two_byte: bool,
    first_char: i64,
    widths: Vec<f32>,
    cid_widths: HashMap<u32, f32>,
    default_width: Option<f32>,
    bold: bool,
    /// Kunnen de codes betrouwbaar naar tekst worden vertaald?
    reliable: bool,
    /// Alleen tekens gebruiken die al in het document voorkomen (ingesloten of Type 3).
    restricted: bool,
}

fn num(doc: &Document, obj: &Object) -> Option<f32> {
    doc.dereference(obj)
        .ok()?
        .1
        .as_float()
        .ok()
        .filter(|v| v.is_finite())
}

fn deref_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Dictionary> {
    doc.dereference(obj).ok()?.1.as_dict().ok()
}

fn name_of<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a [u8]> {
    doc.dereference(dict.get(key).ok()?).ok()?.1.as_name().ok()
}

fn is_subset(name: &str) -> bool {
    name.len() > 7
        && name.as_bytes()[6] == b'+'
        && name[..6].bytes().all(|b| b.is_ascii_uppercase())
}

fn load_font<'a>(doc: &'a Document, dict: &'a Dictionary) -> Font<'a> {
    let name = name_of(doc, dict, b"BaseFont")
        .map(|n| String::from_utf8_lossy(n).into_owned())
        .unwrap_or_default();
    let subtype = name_of(doc, dict, b"Subtype").unwrap_or_default();
    let has_to_unicode = dict.has(b"ToUnicode");
    let descriptor = dict
        .get(b"FontDescriptor")
        .ok()
        .and_then(|o| deref_dict(doc, o));
    let embedded = descriptor.is_some_and(|fd| {
        [b"FontFile".as_slice(), b"FontFile2", b"FontFile3"]
            .iter()
            .any(|k| fd.has(k))
    });
    let mut font = Font {
        bold: name.contains("Bold"),
        name,
        encoding: dict.get_font_encoding(doc).ok(),
        two_byte: subtype == b"Type0",
        first_char: dict
            .get(b"FirstChar")
            .ok()
            .and_then(|o| num(doc, o))
            .unwrap_or(0.0) as i64,
        widths: Vec::new(),
        cid_widths: HashMap::new(),
        default_width: None,
        reliable: false,
        restricted: false,
    };

    if font.two_byte {
        let identity = matches!(
            name_of(doc, dict, b"Encoding"),
            Some(b"Identity-H") | Some(b"Identity-V")
        );
        // Zonder ToUnicode is de tekst niet te lezen; bij een andere CMap is de codebreedte onbekend.
        font.reliable = identity && has_to_unicode && font.encoding.is_some();
        font.restricted = true;
        let descendant = dict
            .get(b"DescendantFonts")
            .ok()
            .and_then(|o| doc.dereference(o).ok())
            .and_then(|(_, o)| o.as_array().ok())
            .and_then(|a| a.first())
            .and_then(|o| deref_dict(doc, o));
        if let Some(desc) = descendant {
            font.default_width = Some(
                desc.get(b"DW")
                    .ok()
                    .and_then(|o| num(doc, o))
                    .unwrap_or(1000.0),
            );
            let w = desc
                .get(b"W")
                .ok()
                .and_then(|o| doc.dereference(o).ok())
                .and_then(|(_, o)| o.as_array().ok());
            let w = w.map(|v| v.as_slice()).unwrap_or_default();
            // Vormen: `c [w1 w2 …]` en `c_eerste c_laatste w`. Begrensd tegen vijandige invoer.
            let in_range = |v: &f32| (0.0..=65535.0).contains(v);
            let mut i = 0;
            while i < w.len() && font.cid_widths.len() < 70_000 {
                let Some(first) = num(doc, &w[i]).filter(in_range) else {
                    break;
                };
                let first = first as u32;
                match w
                    .get(i + 1)
                    .and_then(|o| doc.dereference(o).ok())
                    .map(|(_, o)| o)
                {
                    Some(Object::Array(list)) => {
                        for (k, item) in list.iter().take(65536).enumerate() {
                            if let Some(width) = num(doc, item) {
                                font.cid_widths
                                    .insert(first.saturating_add(k as u32), width);
                            }
                        }
                        i += 2;
                    }
                    Some(last) => {
                        let last = last.as_float().ok().filter(in_range);
                        let (Some(last), Some(width)) =
                            (last, w.get(i + 2).and_then(|o| num(doc, o)))
                        else {
                            break;
                        };
                        for cid in first..=(last as u32) {
                            font.cid_widths.insert(cid, width);
                        }
                        i += 3;
                    }
                    None => break,
                }
            }
        }
        return font;
    }

    if let Some(widths) = dict
        .get(b"Widths")
        .ok()
        .and_then(|o| doc.dereference(o).ok())
        .and_then(|(_, o)| o.as_array().ok())
    {
        font.widths = widths.iter().map(|o| num(doc, o).unwrap_or(0.0)).collect();
        font.default_width = descriptor
            .and_then(|d| d.get(b"MissingWidth").ok())
            .and_then(|o| num(doc, o));
    }
    let type3 = subtype == b"Type3";
    font.restricted = type3 || embedded || is_subset(&font.name);
    let symbolic = font.name.contains("Symbol") || font.name.contains("Dingbats");
    font.reliable = font.encoding.is_some()
        && (has_to_unicode
            || match dict
                .get(b"Encoding")
                .ok()
                .and_then(|o| doc.dereference(o).ok())
                .map(|(_, o)| o)
            {
                Some(Object::Name(_)) => true,
                // lopdf valt bij onleesbare /Differences stilletjes terug op StandardEncoding.
                Some(Object::Dictionary(_)) => {
                    matches!(font.encoding, Some(Encoding::Differences(_)))
                }
                // Geen /Encoding: alleen bij niet-ingesloten standaardletters is de codering bekend.
                _ => !type3 && !embedded && !symbolic,
            });
    font
}

impl Font<'_> {
    fn decode(&self, bytes: &[u8]) -> String {
        self.encoding
            .as_ref()
            .and_then(|e| Document::decode_text(e, bytes).ok())
            .unwrap_or_else(|| bytes.iter().map(|&b| b as char).collect())
    }

    fn step(&self) -> usize {
        if self.two_byte { 2 } else { 1 }
    }

    /// Breedte van één code in duizendsten van de lettergrootte.
    fn width(&self, code: &[u8]) -> f32 {
        let value = code.iter().fold(0u32, |acc, &b| (acc << 8) | b as u32);
        if self.two_byte {
            return self
                .cid_widths
                .get(&value)
                .copied()
                .or(self.default_width)
                .unwrap_or(1000.0);
        }
        let index = value as i64 - self.first_char;
        if index >= 0 {
            if let Some(&w) = self.widths.get(index as usize) {
                return w;
            }
        }
        if let Some(w) = self.default_width.filter(|_| !self.widths.is_empty()) {
            return w;
        }
        // Standaardlettertype zonder breedtetabel: schatten.
        text_width(&self.decode(code), 1000.0, self.bold)
    }

    /// Verplaatsing in tekstruimte voor een reeks codes, zonder horizontale schaal.
    fn advance(&self, codes: &[u8], size: f32, char_space: f32, word_space: f32) -> f32 {
        codes
            .chunks(self.step())
            .map(|code| {
                let space = if !self.two_byte && code == [32] {
                    word_space
                } else {
                    0.0
                };
                self.width(code) / 1000.0 * size + char_space + space
            })
            .sum()
    }
}

// ---------------------------------------------------------------------------
// Fragmenten en regels
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Fragment {
    /// Bytes van de hele operatie in de samengevoegde inhoud.
    range: Range,
    /// Wat vóór de nieuwe `TJ` moet staan om de bijwerkingen van `'` en `"` te behouden.
    prefix: Vec<u8>,
    text: String,
    font: Vec<u8>,
    size: f32,
    char_space: f32,
    word_space: f32,
    h_scale: f32,
    /// Volledige tekstmatrix aan het begin (lettergrootte × Tm × CTM).
    matrix: Matrix,
    start: (f32, f32),
    end: (f32, f32),
    /// Verplaatsing in tekstruimte, zonder horizontale schaal.
    advance: f32,
    /// Operatoren die de vulkleur instellen, letterlijk overgenomen.
    color: Vec<u8>,
    /// Woordafstanden die als kerning waren opgegeven (duizendsten).
    gaps: Vec<f32>,
}

/// De kleurruimte voor vullen. `g`, `rg` en `k` stellen die ook in, niet alleen `cs`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Space {
    /// Nog niets ingesteld: grijs.
    Default,
    Gray,
    Rgb,
    Cmyk,
    /// Een benoemde kleurruimte (`/CS0 cs`); de bytes van die operatie.
    Named(Range),
}

/// Een kleuroperatie: bytes, aantal getallen, en of het `sc`/`scn` was (in plaats van `g`/`rg`/`k`).
type ColorOp = (Range, usize, bool);

fn device_name(space: Space, components: usize) -> &'static [u8] {
    // Het aantal getallen bepaalt de ruimte. Sommige programma's (Crystal Reports) laten
    // `cs` weg en vertrouwen op een eerdere `rg`; andere PDF-lezers verdragen dat in het
    // origineel, maar niet als wij alleen de kleur overnemen.
    match (components, space) {
        (1, _) => b"/DeviceGray",
        (3, _) => b"/DeviceRGB",
        (4, _) => b"/DeviceCMYK",
        (_, Space::Rgb) => b"/DeviceRGB",
        (_, Space::Cmyk) => b"/DeviceCMYK",
        _ => b"/DeviceGray",
    }
}

/// Operatoren die de vulkleur instellen zoals op dit punt in de pagina, los te gebruiken
/// in een nieuwe content stream (die begint met de standaardtoestand). Leeg = zwart.
fn fill_color(data: &[u8], space: Space, color: Option<ColorOp>) -> Vec<u8> {
    let mut out = Vec::new();
    match (space, color) {
        (Space::Named(r), color) => {
            out.extend_from_slice(&data[r.0..r.1]);
            out.push(b' ');
            if let Some((c, _, _)) = color {
                out.extend_from_slice(&data[c.0..c.1]);
                out.push(b' ');
            }
        }
        (space, Some((c, n, true))) => {
            out.extend_from_slice(device_name(space, n));
            out.extend_from_slice(b" cs ");
            out.extend_from_slice(&data[c.0..c.1]);
            out.push(b' ');
        }
        (_, Some((c, _, false))) => {
            out.extend_from_slice(&data[c.0..c.1]);
            out.push(b' ');
        }
        (Space::Default, None) => {}
        (space, None) => {
            out.extend_from_slice(device_name(space, 0));
            out.extend_from_slice(b" cs ");
        }
    }
    out
}

/// De grafische toestand voor zover die voor tekst telt; `q`/`Q` bewaren hem volledig.
#[derive(Clone)]
struct State {
    ctm: Matrix,
    space: Space,
    color: Option<ColorOp>,
    font: Vec<u8>,
    size: f32,
    char_space: f32,
    word_space: f32,
    h_scale: f32,
    leading: f32,
    rise: f32,
    render_mode: i32,
}

struct Analysis {
    lines: Vec<Line>,
    /// Per lettertype: welk teken hoort bij welke code, afgeleid uit bestaande tekst.
    seen: HashMap<Vec<u8>, HashMap<char, Vec<u8>>>,
}

#[derive(Clone, Debug)]
struct Line {
    fragments: Vec<Fragment>,
    /// Tekst inclusief witruimte aan begin en einde.
    raw: String,
}

fn nums(operands: &[Operand]) -> Vec<f32> {
    operands
        .iter()
        .filter_map(|o| {
            if let Operand::Num(v) = o {
                Some(*v)
            } else {
                None
            }
        })
        .collect()
}

fn analyse(doc: &Document, pid: ObjectId, data: &[u8]) -> Analysis {
    let font_dicts = doc.get_page_fonts(pid).unwrap_or_default();
    let fonts: HashMap<&Vec<u8>, Font<'_>> = font_dicts
        .iter()
        .map(|(k, d)| (k, load_font(doc, d)))
        .collect();
    let mut seen: HashMap<Vec<u8>, HashMap<char, Vec<u8>>> = HashMap::new();

    let mut fragments: Vec<Fragment> = Vec::new();
    let mut stack: Vec<State> = Vec::new();
    let mut overflow = 0usize;
    let mut gs = State {
        ctm: IDENTITY,
        space: Space::Default,
        color: None,
        font: Vec::new(),
        size: 0.0,
        char_space: 0.0,
        word_space: 0.0,
        h_scale: 1.0,
        leading: 0.0,
        rise: 0.0,
        render_mode: 0,
    };
    let (mut tm, mut tlm) = (IDENTITY, IDENTITY);

    for op in parse(data) {
        let n = nums(&op.operands);
        let mut show: Option<&Operand> = None;
        let mut prefix: Vec<u8> = Vec::new();
        match op.op.as_slice() {
            // Dieper dan MAX_SAVE_DEPTH wordt alleen geteld, niet bewaard: een bestand met
            // honderdduizenden `q`'s zou anders evenveel kopieën van de toestand vragen.
            b"q" if stack.len() < MAX_SAVE_DEPTH => stack.push(gs.clone()),
            b"q" => overflow += 1,
            b"Q" if overflow > 0 => overflow -= 1,
            b"Q" => {
                if let Some(saved) = stack.pop() {
                    gs = saved;
                }
            }
            b"cm" if n.len() == 6 => gs.ctm = mul([n[0], n[1], n[2], n[3], n[4], n[5]], gs.ctm),
            b"g" | b"rg" | b"k" => {
                gs.space = match op.op.as_slice() {
                    b"g" => Space::Gray,
                    b"rg" => Space::Rgb,
                    _ => Space::Cmyk,
                };
                gs.color = Some((op.range, n.len(), false));
            }
            b"cs" => {
                gs.space = match op.operands.first() {
                    Some(Operand::Name(name)) if name == b"DeviceGray" => Space::Gray,
                    Some(Operand::Name(name)) if name == b"DeviceRGB" => Space::Rgb,
                    Some(Operand::Name(name)) if name == b"DeviceCMYK" => Space::Cmyk,
                    _ => Space::Named(op.range),
                };
                gs.color = None;
            }
            b"sc" | b"scn" => {
                // Alleen getallen tellen; bij een patroon (`/P0 scn`) bepaalt de benoemde ruimte het.
                let numeric = op.operands.iter().all(|o| matches!(o, Operand::Num(_)));
                gs.color = Some((op.range, if numeric { n.len() } else { 0 }, true));
            }
            b"BT" => {
                tm = IDENTITY;
                tlm = IDENTITY;
            }
            b"Tf" => {
                if let Some(Operand::Name(name)) = op.operands.first() {
                    gs.font = name.clone();
                }
                gs.size = n.first().copied().unwrap_or(gs.size);
            }
            b"Tc" if n.len() == 1 => gs.char_space = n[0],
            b"Tw" if n.len() == 1 => gs.word_space = n[0],
            b"Tz" if n.len() == 1 => gs.h_scale = n[0] / 100.0,
            b"TL" if n.len() == 1 => gs.leading = n[0],
            b"Ts" if n.len() == 1 => gs.rise = n[0],
            b"Tr" if n.len() == 1 => gs.render_mode = n[0] as i32,
            b"Td" | b"TD" if n.len() == 2 => {
                if op.op == b"TD" {
                    gs.leading = -n[1];
                }
                tlm = mul([1.0, 0.0, 0.0, 1.0, n[0], n[1]], tlm);
                tm = tlm;
            }
            b"Tm" if n.len() == 6 => {
                tlm = [n[0], n[1], n[2], n[3], n[4], n[5]];
                tm = tlm;
            }
            b"T*" => {
                tlm = mul([1.0, 0.0, 0.0, 1.0, 0.0, -gs.leading], tlm);
                tm = tlm;
            }
            b"Tj" | b"TJ" => show = op.operands.last(),
            b"'" | b"\"" => {
                if op.op == b"\"" && n.len() >= 2 && op.starts.len() == 3 {
                    gs.word_space = n[0];
                    gs.char_space = n[1];
                    // `aw ac (tekst) "` is hetzelfde als `aw Tw ac Tc T* (tekst) Tj`.
                    prefix.extend_from_slice(data[op.starts[0]..op.starts[1]].trim_ascii());
                    prefix.extend_from_slice(b" Tw ");
                    prefix.extend_from_slice(data[op.starts[1]..op.starts[2]].trim_ascii());
                    prefix.extend_from_slice(b" Tc ");
                }
                prefix.extend_from_slice(b"T* ");
                tlm = mul([1.0, 0.0, 0.0, 1.0, 0.0, -gs.leading], tlm);
                tm = tlm;
                show = op.operands.last();
            }
            _ => {}
        }
        let Some(operand) = show else { continue };
        let Some(font) = fonts.get(&gs.font) else {
            continue;
        };
        let (size, h_scale) = (gs.size, gs.h_scale);
        let start_matrix = mul(
            [size * h_scale, 0.0, 0.0, size, 0.0, gs.rise],
            mul(tm, gs.ctm),
        );

        let mut text = String::new();
        let mut advance = 0.0f32;
        let mut gaps = Vec::new();
        let pieces: Vec<&Operand> = match operand {
            Operand::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        for piece in pieces {
            match piece {
                Operand::Str(bytes) => {
                    let known = seen.entry(gs.font.clone()).or_default();
                    for code in bytes.chunks(font.step()) {
                        let decoded = font.decode(code);
                        let mut chars = decoded.chars();
                        if let (Some(c), None) = (chars.next(), chars.next()) {
                            if font.reliable && code.len() == font.step() {
                                known.entry(c).or_insert_with(|| code.to_vec());
                            }
                        }
                        text.push_str(&decoded);
                    }
                    advance += font.advance(bytes, size, gs.char_space, gs.word_space);
                }
                Operand::Num(adjust) => {
                    // Grote negatieve correcties in TJ zijn in de praktijk woordspaties.
                    if *adjust < -200.0 && !text.is_empty() && !text.ends_with(' ') {
                        text.push(' ');
                        gaps.push(-adjust);
                    }
                    advance -= adjust / 1000.0 * size;
                }
                _ => {}
            }
        }
        tm = mul([1.0, 0.0, 0.0, 1.0, advance * h_scale, 0.0], tm);
        let end_matrix = mul([1.0, 0.0, 0.0, 1.0, 0.0, gs.rise], mul(tm, gs.ctm));

        // Onzichtbare tekst (OCR-laag) en tekst in een niet-leesbaar lettertype niet aanbieden.
        let visible = !matches!(gs.render_mode, 3 | 7);
        let finite = start_matrix
            .iter()
            .chain(&end_matrix)
            .all(|v| v.is_finite())
            && advance.is_finite();
        if !visible || !font.reliable || !finite || size.abs() < 0.01 || h_scale.abs() < 0.001 {
            continue;
        }
        let color = fill_color(data, gs.space, gs.color);
        fragments.push(Fragment {
            range: op.range,
            prefix,
            text,
            font: gs.font.clone(),
            size,
            char_space: gs.char_space,
            word_space: gs.word_space,
            h_scale,
            matrix: start_matrix,
            start: (start_matrix[4], start_matrix[5]),
            end: (end_matrix[4], end_matrix[5]),
            advance,
            color,
            gaps,
        });
    }
    Analysis {
        lines: group(fragments),
        seen,
    }
}

fn quad(matrix: Matrix, start: (f32, f32), end: (f32, f32)) -> [(f32, f32); 4] {
    // `up` is de richting van één lettergrootte omhoog.
    let up = (matrix[2], matrix[3]);
    let (below, above) = (-0.24, 0.82);
    [
        (start.0 + up.0 * below, start.1 + up.1 * below),
        (end.0 + up.0 * below, end.1 + up.1 * below),
        (end.0 + up.0 * above, end.1 + up.1 * above),
        (start.0 + up.0 * above, start.1 + up.1 * above),
    ]
}

fn group(fragments: Vec<Fragment>) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    for mut f in fragments {
        let m = f.matrix;
        let height = (m[2] * m[2] + m[3] * m[3]).sqrt();
        let width = (m[0] * m[0] + m[1] * m[1]).sqrt();
        if height < 0.01 || width < 0.01 {
            continue;
        }
        let dir = (m[0] / width, m[1] / width);
        if let Some(line) = lines.last_mut() {
            let last = &line.fragments[line.fragments.len() - 1];
            let first = &line.fragments[0];
            let lm = first.matrix;
            let close = |a: f32, b: f32| (a - b).abs() < 0.01 * height;
            let same_style = first.font == f.font
                && (0..4).all(|i| close(lm[i], m[i]))
                && first.char_space == f.char_space
                && first.word_space == f.word_space
                && first.h_scale == f.h_scale;
            let delta = (f.start.0 - last.end.0, f.start.1 - last.end.1);
            let along = delta.0 * dir.0 + delta.1 * dir.1;
            let across = (delta.0 * -dir.1 + delta.1 * dir.0).abs();
            if same_style
                && across < 0.15 * height
                && along > -0.5 * width
                && along < MAX_GAP_EM * width
            {
                if along > 0.2 * width && !line.raw.ends_with(' ') && !f.text.starts_with(' ') {
                    line.raw.push(' ');
                    f.gaps.push(along / width * 1000.0);
                }
                line.raw.push_str(&f.text);
                line.fragments.push(f);
                continue;
            }
        }
        lines.push(Line {
            raw: f.text.clone(),
            fragments: vec![f],
        });
    }
    lines.retain(|l| !l.raw.trim().is_empty());
    lines
}

// ---------------------------------------------------------------------------
// Publieke interface
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct TextLine {
    pub text: String,
    /// Hoekpunten in PDF-gebruikersruimte: linksonder, rechtsonder, rechtsboven, linksboven.
    pub quad: [(f32, f32); 4],
    /// Bytepositie van de eerste operator; samen met de tekst herkent dit de regel.
    key: usize,
    /// Naam van het lettertype in de paginabronnen (voor het herkennen van alinea's).
    font: Vec<u8>,
}

struct Segment {
    id: ObjectId,
    /// Bereik van deze stream in de samengevoegde inhoud.
    range: Range,
}

/// De content streams van de pagina, uitgepakt en achter elkaar gezet.
fn page_content(doc: &Document, pid: ObjectId) -> Result<(Vec<u8>, Vec<Segment>)> {
    let mut data = Vec::new();
    let mut segments = Vec::new();
    for id in doc.get_page_contents(pid) {
        let Ok(Object::Stream(stream)) = doc.get_object(id) else {
            continue;
        };
        let bytes =
            crate::pdfops::content_bytes(stream).map_err(|_| anyhow!(t("err.content_read")))?;
        let start = data.len();
        data.extend_from_slice(&bytes);
        segments.push(Segment {
            id,
            range: (start, data.len()),
        });
        // Streams worden als losse tokens aaneengeregen: een scheiding ertussen.
        data.push(b'\n');
    }
    if scan(&data).0 > MAX_TOKENS {
        bail!(t("err.content_read"));
    }
    Ok((data, segments))
}

fn public_line(line: &Line) -> TextLine {
    let first = &line.fragments[0];
    let last = &line.fragments[line.fragments.len() - 1];
    TextLine {
        text: line.raw.trim().to_string(),
        quad: quad(first.matrix, first.start, last.end),
        key: first.range.0,
        font: first.font.clone(),
    }
}

/// Alle bewerkbare tekstregels in de content stream van de pagina.
///
/// Tekst in ingesloten formulieren (Form XObjects), onzichtbare tekst en tekst
/// in lettertypen waarvan de codering niet betrouwbaar te lezen is vallen hier buiten.
/// Meer tokens dan dit op één pagina verwerken we niet (tekst, zoeken, Excel): elke
/// operator kost geheugen, en zoveel komt alleen in kwaadaardige bestanden voor.
pub const MAX_TOKENS: usize = 1_000_000;

/// Telt tokens en de diepste `q`-nesting zonder iets op te slaan. Strings en
/// commentaar tellen als één token; het is een ruwe, veilige bovengrens.
fn scan(data: &[u8]) -> (usize, usize) {
    let (mut tokens, mut depth, mut max) = (0usize, 0usize, 0usize);
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if is_space(b) {
            i += 1;
            continue;
        }
        tokens += 1;
        match b {
            b'(' => {
                let mut level = 0usize;
                while i < data.len() {
                    match data[i] {
                        b'\\' => i += 1,
                        b'(' => level += 1,
                        b')' => {
                            level -= 1;
                            if level == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                i += 1;
            }
            b'%' => {
                while i < data.len() && data[i] != b'\n' && data[i] != b'\r' {
                    i += 1;
                }
            }
            b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' => i += 1,
            _ => {
                let begin = i;
                while i < data.len() && !is_space(data[i]) && !b"()<>[]{}/%".contains(&data[i]) {
                    i += 1;
                }
                // Een losse `)` buiten een string: overslaan, anders staat de scan stil.
                if i == begin {
                    i += 1;
                    continue;
                }
                match &data[begin..i] {
                    b"q" => {
                        depth += 1;
                        max = max.max(depth);
                    }
                    b"Q" => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
    }
    (tokens, max)
}

/// Hoe een pagina zich verhoudt tot onze grenzen, zonder de inhoud te ontleden.
pub enum Complexity {
    Normal,
    /// Diep geneste `q`: lopdf bewaart bij elke `q` een kopie, onze eigen lezer niet.
    DeepNesting,
    /// Te groot of te veel tokens: tekst van deze pagina wordt niet gelezen.
    TooLarge,
}

pub fn complexity(doc: &Document, page_index: usize) -> Complexity {
    let Ok(pid) = page_id(doc, page_index) else {
        return Complexity::TooLarge;
    };
    let Ok((data, _)) = page_content(doc, pid) else {
        return Complexity::TooLarge;
    };
    match scan(&data) {
        (tokens, _) if tokens > MAX_TOKENS => Complexity::TooLarge,
        (_, depth) if depth > MAX_SAVE_DEPTH => Complexity::DeepNesting,
        _ => Complexity::Normal,
    }
}

pub fn text_lines(doc: &Document, page_index: usize) -> Result<Vec<TextLine>> {
    let pid = page_id(doc, page_index)?;
    let (data, _) = page_content(doc, pid)?;
    let mut lines: Vec<TextLine> = crate::pdfops::guarded(|| {
        analyse(doc, pid, &data)
            .lines
            .iter()
            .map(public_line)
            .collect()
    })
    .ok_or_else(|| anyhow!(t("err.content_read")))?;
    // Het lettertype zelf, niet de naam in de bronnen: toegevoegde regels gebruiken
    // hetzelfde lettertype onder een andere naam.
    let fonts = doc.get_page_fonts(pid).unwrap_or_default();
    for line in &mut lines {
        if let Some(base) = fonts
            .get(&line.font)
            .and_then(|f| f.get(b"BaseFont").ok())
            .and_then(|b| b.as_name().ok())
        {
            line.font = base.to_vec();
        }
    }
    Ok(lines)
}

/// De losse tekststukken van de pagina zoals ze getekend worden, zonder ze tot regels
/// samen te voegen. Voor het terugvinden van tabellen: daar is de afstand tussen twee
/// stukken juist de informatie (een kolomgrens of gewoon een spatie).
pub fn text_runs(doc: &Document, page_index: usize) -> Result<Vec<TextLine>> {
    let pid = page_id(doc, page_index)?;
    let (data, _) = page_content(doc, pid)?;
    crate::pdfops::guarded(|| {
        analyse(doc, pid, &data)
            .lines
            .iter()
            .flat_map(|line| line.fragments.iter())
            .filter(|f| !f.text.trim().is_empty())
            .map(|f| TextLine {
                text: f.text.clone(),
                quad: quad(f.matrix, f.start, f.end),
                key: f.range.0,
                font: f.font.clone(),
            })
            .collect()
    })
    .ok_or_else(|| anyhow!(t("err.content_read")))
}

fn standard_font(original: &str) -> Dictionary {
    let lower = original.to_lowercase();
    let bold = lower.contains("bold") || lower.contains("black") || lower.contains("heavy");
    let italic = lower.contains("italic") || lower.contains("oblique");
    let mono = ["courier", "mono", "menlo", "consolas"]
        .iter()
        .any(|n| lower.contains(n));
    let serif = lower.contains("times")
        || lower.contains("georgia")
        || (lower.contains("serif") && !lower.contains("sans"));
    let name = match (mono, serif, bold, italic) {
        (true, _, true, true) => "Courier-BoldOblique",
        (true, _, true, false) => "Courier-Bold",
        (true, _, false, true) => "Courier-Oblique",
        (true, _, false, false) => "Courier",
        (_, true, true, true) => "Times-BoldItalic",
        (_, true, true, false) => "Times-Bold",
        (_, true, false, true) => "Times-Italic",
        (_, true, false, false) => "Times-Roman",
        (_, _, true, true) => "Helvetica-BoldOblique",
        (_, _, true, false) => "Helvetica-Bold",
        (_, _, false, true) => "Helvetica-Oblique",
        _ => "Helvetica",
    };
    dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => name, "Encoding" => "WinAnsiEncoding" }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replaced {
    /// De tekst staat in het oorspronkelijke lettertype.
    OriginalFont,
    /// Het lettertype miste tekens; er is een standaardlettertype gebruikt.
    SubstituteFont,
}

enum Piece {
    Codes(Vec<u8>),
    /// Woordafstand als kerning, in duizendsten van de lettergrootte.
    Gap(f32),
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2 + 2);
    out.push('<');
    for b in bytes {
        out.push_str(&format!("{b:02X}"));
    }
    out.push('>');
    out
}

/// `[...] TJ` die niets tekent maar de pen evenveel laat opschuiven als het origineel.
fn spacer(f: &Fragment) -> Vec<u8> {
    let mut out = f.prefix.clone();
    out.extend_from_slice(format!("[{:.3}] TJ", -f.advance / f.size * 1000.0).as_bytes());
    out
}

/// Codeert `text` in het lettertype van de regel, of `None` als dat niet kan.
fn encode_in_font(
    font: &Font<'_>,
    seen: Option<&HashMap<char, Vec<u8>>>,
    text: &str,
    gap: f32,
) -> Option<Vec<Piece>> {
    let mut pieces = Vec::new();
    let mut run: Vec<u8> = Vec::new();
    if font.restricted {
        // Alleen tekens waarvan de code uit bestaande tekst bekend is: dan bestaat de glyph zeker.
        let seen = seen?;
        for c in text.chars() {
            match seen.get(&c) {
                Some(code) => run.extend_from_slice(code),
                // Veel lettertypen (alle TeX-uitvoer) hebben geen spatie: gebruik een woordafstand.
                None if c == ' ' => {
                    if !run.is_empty() {
                        pieces.push(Piece::Codes(std::mem::take(&mut run)));
                    }
                    pieces.push(Piece::Gap(gap));
                }
                None => return None,
            }
        }
    } else {
        let encoding = font.encoding.as_ref()?;
        let bytes = Document::encode_text(encoding, text);
        let round_trip = Document::decode_text(encoding, &bytes).ok()?;
        if round_trip != text || bytes.len() != text.chars().count() {
            return None;
        }
        run = bytes;
    }
    if !run.is_empty() {
        pieces.push(Piece::Codes(run));
    }
    Some(pieces)
}

/// Tekening van de vervangende tekst in een standaardlettertype.
struct Substitute {
    color: Vec<u8>,
    matrix: Matrix,
    text: Vec<u8>,
    original_font: String,
}

/// Vervangt de tekst van `line` (verkregen via [`text_lines`] op dezelfde documenttoestand).
pub fn replace_line(
    doc: &mut Document,
    page_index: usize,
    line: &TextLine,
    new_text: &str,
) -> Result<Replaced> {
    let pid = page_id(doc, page_index)?;
    let (data, segments) = page_content(doc, pid)?;

    // Fase 1: alles uitrekenen zonder het document aan te raken.
    let (edits, substitute) = {
        let analysis = analyse(doc, pid, &data);
        let current = analysis
            .lines
            .iter()
            .find(|l| l.fragments[0].range.0 == line.key && l.raw.trim() == line.text)
            .ok_or_else(|| anyhow!(t("err.text_stale")))?;
        let first = &current.fragments[0];
        let fonts = doc.get_page_fonts(pid).unwrap_or_default();
        let font = load_font(
            doc,
            fonts
                .get(&first.font)
                .ok_or_else(|| anyhow!(t("err.font_missing")))?,
        );

        // Witruimte aan begin en einde hoort bij de PDF, niet bij wat de gebruiker ziet: behouden.
        let lead = &current.raw[..current.raw.len() - current.raw.trim_start().len()];
        let trail = &current.raw[current.raw.trim_end().len()..];
        let full = format!("{lead}{new_text}{trail}");
        let gap = current
            .fragments
            .iter()
            .flat_map(|f| f.gaps.iter().copied())
            .next()
            .unwrap_or(DEFAULT_SPACE)
            .clamp(100.0, 1500.0);

        let mut edits: Vec<(Range, Vec<u8>)> = Vec::new();
        let substitute = match encode_in_font(&font, analysis.seen.get(&first.font), &full, gap) {
            Some(pieces) => {
                let mut body = String::from("[");
                let mut advance = 0.0f32;
                for piece in &pieces {
                    match piece {
                        Piece::Codes(codes) => {
                            body.push_str(&hex(codes));
                            advance +=
                                font.advance(codes, first.size, first.char_space, first.word_space);
                        }
                        Piece::Gap(g) => {
                            body.push_str(&format!("{:.1}", -g));
                            advance += g / 1000.0 * first.size;
                        }
                    }
                }
                // Terug naar de oorspronkelijke eindpositie, zodat wat volgt niet verschuift.
                body.push_str(&format!(
                    "{:.3}] TJ",
                    (advance - first.advance) / first.size * 1000.0
                ));
                let mut bytes = first.prefix.clone();
                bytes.extend_from_slice(body.as_bytes());
                edits.push((first.range, bytes));
                edits.extend(current.fragments[1..].iter().map(|f| (f.range, spacer(f))));
                None
            }
            None => {
                // Eerst controleren of het standaardlettertype de tekst aankan; pas dan iets wijzigen.
                let text = content_string(new_text)?;
                edits.extend(current.fragments.iter().map(|f| (f.range, spacer(f))));
                Some(Substitute {
                    color: first.color.clone(),
                    matrix: first.matrix,
                    text,
                    original_font: font.name.clone(),
                })
            }
        };
        (edits, substitute)
    };

    // Fase 2: de bytes per stream vervangen.
    let mut per_stream: HashMap<usize, Vec<(Range, Vec<u8>)>> = HashMap::new();
    for (range, bytes) in edits {
        // Een operator die over twee streams verdeeld is laten we met rust.
        let index = segments
            .iter()
            .position(|s| range.0 >= s.range.0 && range.1 <= s.range.1)
            .ok_or_else(|| anyhow!(t("err.text_pos")))?;
        let base = segments[index].range.0;
        per_stream
            .entry(index)
            .or_default()
            .push(((range.0 - base, range.1 - base), bytes));
    }
    // Dezelfde stream kan door meerdere pagina's (of twee keer door deze) worden gebruikt.
    let mut uses: HashMap<ObjectId, usize> = HashMap::new();
    for other in page_ids(doc) {
        for id in doc.get_page_contents(other) {
            *uses.entry(id).or_default() += 1;
        }
    }
    let mut ids: Vec<ObjectId> = segments.iter().map(|s| s.id).collect();
    for (index, mut list) in per_stream {
        let segment = &segments[index];
        // In één doorgang opbouwen: per bewerking `splice` schuift telkens de hele rest
        // op en wordt kwadratisch bij een regel van miljoenen fragmenten.
        let original = &data[segment.range.0..segment.range.1];
        list.sort_by_key(|(range, _)| range.0);
        let mut content = Vec::with_capacity(original.len());
        let mut pos = 0;
        for ((start, end), bytes) in list {
            if start < pos {
                bail!(t("err.text_pos"));
            }
            content.extend_from_slice(&original[pos..start]);
            content.extend_from_slice(&bytes);
            pos = end;
        }
        content.extend_from_slice(&original[pos..]);
        let Ok(Object::Stream(old)) = doc.get_object(segment.id) else {
            bail!(t("err.text_pos"))
        };
        let mut dict = old.dict.clone();
        for key in [b"Filter".as_slice(), b"DecodeParms", b"Length"] {
            dict.remove(key);
        }
        let mut stream = Stream::new(dict, content);
        let _ = stream.compress();
        if uses.get(&segment.id).copied().unwrap_or(0) > 1 {
            ids[index] = doc.add_object(stream);
        } else {
            doc.objects.insert(segment.id, Object::Stream(stream));
        }
    }
    let contents: Vec<Object> = ids.into_iter().map(Object::Reference).collect();
    doc.get_dictionary_mut(pid)?.set("Contents", contents);

    let Some(sub) = substitute else {
        return Ok(Replaced::OriginalFont);
    };
    let font = doc.add_object(standard_font(&sub.original_font));
    let [a, b, c, d, e, f] = sub.matrix;
    // Dezelfde kleuroperatoren als het origineel; de bronnen van de pagina gelden ook hier.
    let mut content = if sub.color.is_empty() {
        b"0 g ".to_vec()
    } else {
        sub.color
    };
    content.extend_from_slice(
        format!(
            "BT {a:.4} {b:.4} {c:.4} {d:.4} {e:.3} {f:.3} Tm /PkF{} 1 Tf ",
            font.0
        )
        .as_bytes(),
    );
    content.extend(sub.text);
    content.extend_from_slice(b" Tj ET");
    overlay(doc, pid, content, font, None, false)?;
    Ok(Replaced::SubstituteFont)
}

/// Begin van elke tekst die een eerdere versie van Perkament als vervanging tekende.
const OVERLAY_SIGNATURE: &[u8] = b"Q q 1 0 0 1 0.000 0.000 cm\n";

/// Herstelt vervangende tekst van eerdere Perkament-versies. Die nam alleen de
/// kleur (`0 0 0 sc`) over en niet de kleurruimte; Acrobat tekent die tekst dan
/// niet. Geeft het aantal herstelde streams terug.
pub fn repair_overlay_colors(doc: &mut Document) -> usize {
    let mut ids: Vec<ObjectId> = page_ids(doc)
        .into_iter()
        .flat_map(|pid| doc.get_page_contents(pid))
        .collect();
    ids.sort();
    ids.dedup();
    let mut fixed = 0;
    for id in ids {
        let Ok(Object::Stream(stream)) = doc.get_object(id) else {
            continue;
        };
        let Ok(data) = crate::pdfops::content_bytes(stream) else {
            continue;
        };
        let Some(rest) = data.strip_prefix(OVERLAY_SIGNATURE) else {
            continue;
        };
        // Alleen het herkenbare foute begin: direct een `sc`/`scn` met alleen getallen.
        let Some(first) = parse(&rest[..rest.len().min(256)]).into_iter().next() else {
            continue;
        };
        let numeric = first.operands.iter().all(|o| matches!(o, Operand::Num(_)));
        if !(first.op == b"sc" || first.op == b"scn") || !numeric || first.range.0 != 0 {
            continue;
        }
        let name: &[u8] = match first.operands.len() {
            1 => b"/DeviceGray",
            3 => b"/DeviceRGB",
            4 => b"/DeviceCMYK",
            _ => continue,
        };
        let mut content = OVERLAY_SIGNATURE.to_vec();
        content.extend_from_slice(name);
        content.extend_from_slice(b" cs ");
        content.extend_from_slice(rest);
        let mut dict = stream.dict.clone();
        for key in [b"Filter".as_slice(), b"DecodeParms", b"Length"] {
            dict.remove(key);
        }
        let mut repaired = Stream::new(dict, content);
        let _ = repaired.compress();
        doc.objects.insert(id, Object::Stream(repaired));
        fixed += 1;
    }
    fixed
}

// ---------------------------------------------------------------------------
// Alinea's: meerdere regels tegelijk bewerken, regels toevoegen en weghalen
// ---------------------------------------------------------------------------

type Vec2 = (f32, f32);

fn sub2(a: Vec2, b: Vec2) -> Vec2 {
    (a.0 - b.0, a.1 - b.1)
}

fn dot(a: Vec2, b: Vec2) -> f32 {
    a.0 * b.0 + a.1 * b.1
}

fn len2(a: Vec2) -> f32 {
    dot(a, a).sqrt()
}

/// Ligging van een regel: eenheidsvector omhoog, hoogte, basislijn (langs `up`) en
/// begin en einde langs de leesrichting.
struct Placement {
    up: Vec2,
    height: f32,
    baseline: f32,
    from: f32,
    to: f32,
}

fn placement(line: &TextLine) -> Option<Placement> {
    let [bl, br, _, tl] = line.quad;
    let up_vec = sub2(tl, bl);
    let height = len2(up_vec);
    if !(height > 0.01) {
        return None;
    }
    let up = (up_vec.0 / height, up_vec.1 / height);
    let along = (up.1, -up.0);
    Some(Placement {
        up,
        height,
        baseline: dot(bl, up),
        from: dot(bl, along),
        to: dot(br, along),
    })
}

/// De regels die samen een alinea vormen met regel `index`, van boven naar beneden:
/// zelfde lettertype, grootte en richting, regelmatige regelafstand en horizontaal
/// overlappend (links, gecentreerd of rechts uitgelijnd).
pub fn paragraph(lines: &[TextLine], index: usize) -> Vec<usize> {
    let Some(me) = lines.get(index).and_then(placement) else {
        return vec![index];
    };
    let kin: Vec<(usize, Placement)> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.font == lines[index].font)
        .filter_map(|(i, l)| placement(l).map(|p| (i, p)))
        .filter(|(_, p)| dot(p.up, me.up) > 0.995 && (p.height - me.height).abs() < 0.1 * me.height)
        .collect();
    let mut leading: Option<f32> = None;
    let mut result = vec![index];
    // Eerst omlaag, dan omhoog: telkens de dichtstbijzijnde passende regel.
    for down in [true, false] {
        let mut current = index;
        loop {
            let cur = kin
                .iter()
                .find(|(i, _)| *i == current)
                .map(|(_, p)| p)
                .expect("regel in eigen groep");
            let next = kin
                .iter()
                .filter(|(i, _)| !result.contains(i))
                .filter_map(|(i, p)| {
                    let gap = if down {
                        cur.baseline - p.baseline
                    } else {
                        p.baseline - cur.baseline
                    };
                    let overlap = p.from.min(p.to) < cur.from.max(cur.to)
                        && cur.from.min(cur.to) < p.from.max(p.to);
                    let fits = gap > 0.5 * me.height
                        && gap < 1.9 * me.height
                        && overlap
                        && leading.is_none_or(|l| (gap - l).abs() < 0.2 * l);
                    fits.then_some((*i, gap))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((i, gap)) = next else { break };
            leading.get_or_insert(gap);
            if down {
                result.push(i);
            } else {
                result.insert(0, i);
            }
            current = i;
        }
    }
    // Van boven naar beneden.
    result.sort_by(|a, b| {
        let (pa, pb) = (placement(&lines[*a]), placement(&lines[*b]));
        let (ya, yb) = (
            pa.map_or(0.0, |p| p.baseline),
            pb.map_or(0.0, |p| p.baseline),
        );
        yb.total_cmp(&ya)
    });
    result
}

/// Zoekt `target` terug na een eerdere wijziging: zelfde tekst op dezelfde plek.
fn refind(doc: &Document, page_index: usize, target: &TextLine) -> Result<TextLine> {
    text_lines(doc, page_index)?
        .into_iter()
        .find(|l| l.text == target.text && len2(sub2(l.quad[0], target.quad[0])) < 0.5)
        .ok_or_else(|| anyhow!(t("err.text_stale")))
}

/// Vervangt de regels van een alinea door `new_text` (regels gescheiden door `\n`).
/// Ongewijzigde regels blijven onaangeroerd, lege regels verdwijnen, en extra regels
/// komen eronder met dezelfde stijl en regelafstand.
pub fn replace_block(
    doc: &mut Document,
    page_index: usize,
    block: &[TextLine],
    new_text: &str,
) -> Result<Replaced> {
    let last = block.last().ok_or_else(|| anyhow!(t("err.text_stale")))?;
    let new_lines: Vec<&str> = new_text
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let pid = page_id(doc, page_index)?;

    // Stijl van de laatste regel en de regelafstand, vóór er iets verandert. De regel
    // op positie terugzoeken: na een eerdere bewerking kloppen de byteposities niet meer.
    let last = &refind(doc, page_index, last)?;
    let (style, seen) = {
        let (data, _) = page_content(doc, pid)?;
        let mut analysis = analyse(doc, pid, &data);
        let line = analysis
            .lines
            .iter()
            .find(|l| l.fragments[0].range.0 == last.key && l.raw.trim() == last.text)
            .ok_or_else(|| anyhow!(t("err.text_stale")))?;
        let style = line.fragments[0].clone();
        let seen = analysis.seen.remove(&style.font).unwrap_or_default();
        (style, seen)
    };
    let me = placement(last).ok_or_else(|| anyhow!(t("err.text_stale")))?;
    let size = len2((style.matrix[2], style.matrix[3]));
    let spacings: Vec<f32> = block
        .windows(2)
        .filter_map(|w| Some(placement(&w[0])?.baseline - placement(&w[1])?.baseline))
        .filter(|g| *g > 0.0)
        .collect();
    let leading = if spacings.is_empty() {
        1.2 * size
    } else {
        (spacings.iter().sum::<f32>() / spacings.len() as f32).clamp(0.8 * size, 3.0 * size)
    };

    let mut outcome = Replaced::OriginalFont;
    // Bestaande regels: wijzigen of leegmaken.
    for (i, old) in block.iter().enumerate() {
        let new = new_lines.get(i).copied().unwrap_or("").trim();
        if new == old.text {
            continue;
        }
        let current = refind(doc, page_index, old)?;
        if replace_line(doc, page_index, &current, new)? == Replaced::SubstituteFont {
            outcome = Replaced::SubstituteFont;
        }
    }

    // Nieuwe regels onder de laatste, in dezelfde stijl.
    let extra: Vec<(f32, &str)> = new_lines
        .iter()
        .enumerate()
        .skip(block.len())
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(k, l)| ((k + 1 - block.len()) as f32 * leading, l.trim_end()))
        .collect();
    if extra.is_empty() {
        return Ok(outcome);
    }
    let fonts = doc.get_page_fonts(pid).unwrap_or_default();
    let font_dict = fonts
        .get(&style.font)
        .ok_or_else(|| anyhow!(t("err.font_missing")))?;
    let font = load_font(doc, font_dict);
    let gap = DEFAULT_SPACE;
    let encoded: Option<Vec<Vec<Piece>>> = extra
        .iter()
        .map(|(_, text)| encode_in_font(&font, Some(&seen), text, gap))
        .collect();
    let original_name = font.name.clone();
    let font_ref = page_font_ref(doc, pid, &style.font);

    let [a, b, c, d, e, f] = style.matrix;
    let mut content = if style.color.is_empty() {
        b"0 g ".to_vec()
    } else {
        style.color.clone()
    };
    let font_id = match (encoded, font_ref) {
        (Some(lines), Some(id)) => {
            for ((offset, _), pieces) in extra.iter().zip(lines) {
                let (x, y) = (e - me.up.0 * offset, f - me.up.1 * offset);
                let mut body = String::from("[");
                for piece in &pieces {
                    match piece {
                        Piece::Codes(codes) => body.push_str(&hex(codes)),
                        Piece::Gap(g) => body.push_str(&format!("{:.1}", -g)),
                    }
                }
                body.push_str("] TJ");
                content.extend_from_slice(
                    format!(
                        "BT {a:.4} {b:.4} {c:.4} {d:.4} {x:.3} {y:.3} Tm /PkF{} 1 Tf {body} ET\n",
                        id.0
                    )
                    .as_bytes(),
                );
            }
            id
        }
        _ => {
            outcome = Replaced::SubstituteFont;
            let id = doc.add_object(standard_font(&original_name));
            for (offset, text) in &extra {
                let (x, y) = (e - me.up.0 * offset, f - me.up.1 * offset);
                content.extend_from_slice(
                    format!(
                        "BT {a:.4} {b:.4} {c:.4} {d:.4} {x:.3} {y:.3} Tm /PkF{} 1 Tf ",
                        id.0
                    )
                    .as_bytes(),
                );
                content.extend(content_string(text)?);
                content.extend_from_slice(b" Tj ET\n");
            }
            id
        }
    };
    overlay(doc, pid, content, font_id, None, false)?;
    Ok(outcome)
}

/// Het object van een lettertype uit de paginabronnen; een direct opgenomen
/// lettertype wordt een eigen object, zodat het onder een nieuwe naam bruikbaar is.
fn page_font_ref(doc: &mut Document, pid: ObjectId, name: &[u8]) -> Option<ObjectId> {
    let fonts = doc.get_page_fonts(pid).ok()?;
    let dict: Dictionary = (*fonts.get(name)?).clone();
    let reference = doc.get_page_resources(pid).ok().and_then(|(inline, ids)| {
        let mut dicts: Vec<&Dictionary> = inline.into_iter().collect();
        dicts.extend(ids.iter().filter_map(|id| doc.get_dictionary(*id).ok()));
        dicts.iter().find_map(|res| {
            let fonts = match res.get(b"Font").ok()? {
                Object::Reference(id) => doc.get_dictionary(*id).ok()?,
                Object::Dictionary(d) => d,
                _ => return None,
            };
            fonts.get(name).ok()?.as_reference().ok()
        })
    });
    Some(reference.unwrap_or_else(|| doc.add_object(dict)))
}
