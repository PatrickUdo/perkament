//! Exporteren van de tekst van een PDF naar een Excel-werkmap.
//!
//! Een PDF kent geen tabellen, alleen tekst op posities. Hier wordt de tabel
//! teruggevonden uit die posities: tekst op dezelfde basislijn vormt een rij,
//! en de witte stroken die over de hele pagina doorlopen scheiden de kolommen.
//! Elke pagina wordt een eigen werkblad.

use crate::i18n::{t, tf};
use crate::pdfops::page_count;
use crate::textedit::text_runs;
use anyhow::{Context, Result, bail};
use lopdf::Document;
use rust_xlsxwriter::Workbook;
use std::path::Path;

/// Een stuk tekst met zijn plek op de pagina zoals getoond (y loopt omhoog).
#[derive(Clone, Debug)]
pub struct Item {
    pub left: f32,
    pub right: f32,
    pub baseline: f32,
    pub height: f32,
    pub text: String,
}

/// Leesrichting van een regel in kwartslagen (0 = naar rechts, 1 = omhoog, enzovoort).
fn quarter_turns(quad: &[(f32, f32); 4]) -> usize {
    let (dx, dy) = (quad[1].0 - quad[0].0, quad[1].1 - quad[0].1);
    ((dy.atan2(dx) / std::f32::consts::FRAC_PI_2).round() as i32).rem_euclid(4) as usize
}

fn items(doc: &Document, page_index: usize) -> Vec<Item> {
    let lines = text_runs(doc, page_index).unwrap_or_default();
    // De tabel volgt de leesrichting van de meeste tekst, niet de stand van de pagina:
    // zo komt ook een liggend gescande of gedraaide pagina goed uit.
    let mut weight = [0usize; 4];
    for line in &lines {
        weight[quarter_turns(&line.quad)] += line.text.chars().count();
    }
    let turns = (0..4).max_by_key(|&k| weight[k]).unwrap_or(0);
    let upright = |(x, y): (f32, f32)| match turns {
        1 => (y, -x),
        2 => (-x, -y),
        3 => (-y, x),
        _ => (x, y),
    };
    lines
        .into_iter()
        .map(|line| {
            let corners = line.quad.map(upright);
            let xs = corners.map(|c| c.0);
            let ys = corners.map(|c| c.1);
            let (low, high) = (
                ys.iter().copied().fold(f32::MAX, f32::min),
                ys.iter().copied().fold(f32::MIN, f32::max),
            );
            Item {
                left: xs.iter().copied().fold(f32::MAX, f32::min),
                right: xs.iter().copied().fold(f32::MIN, f32::max),
                baseline: low,
                height: (high - low).max(1.0),
                text: line.text,
            }
        })
        .filter(|item| item.left.is_finite() && item.baseline.is_finite())
        .collect()
}

/// Stukken in een rij die dichter bij elkaar staan dan dit (in em) horen bij dezelfde cel.
const PHRASE_GAP_EM: f32 = 0.5;

/// Voegt stukken op één rij samen tot woorden en zinnen; een grotere witruimte scheidt cellen.
fn phrases(row: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    for item in row {
        if let Some(last) = out.last_mut() {
            let gap = item.left - last.right;
            let em = last.height.max(item.height) / 1.06;
            if gap < PHRASE_GAP_EM * em {
                let spaced = gap > 0.15 * em
                    || last.text.ends_with(char::is_whitespace)
                    || item.text.starts_with(char::is_whitespace);
                let joined = last.text.trim_end().to_string();
                last.text = if spaced {
                    format!("{joined} {}", item.text.trim_start())
                } else {
                    joined + item.text.trim_start()
                };
                last.right = last.right.max(item.right);
                last.height = last.height.max(item.height);
                continue;
            }
        }
        out.push(item);
    }
    for item in &mut out {
        item.text = item.text.trim().to_string();
    }
    out
}

/// De stroken die door tekst bedekt worden, waarbij een strook alleen telt als meer dan
/// `tolerance` rijen er tekst hebben. Stroken met een smalle kier ertussen horen samen.
fn coverage(rows: &[Vec<&Item>], tolerance: usize) -> Vec<(f32, f32)> {
    let mut edges: Vec<f32> = rows
        .iter()
        .flatten()
        .flat_map(|i| [i.left, i.right])
        .collect();
    edges.sort_by(f32::total_cmp);
    edges.dedup();
    let mut columns: Vec<(f32, f32)> = Vec::new();
    for pair in edges.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let covered = rows
            .iter()
            .filter(|row| row.iter().any(|i| i.left < to && i.right > from))
            .count();
        if covered <= tolerance {
            continue;
        }
        match columns.last_mut() {
            // Een smalle kier is nog geen kolomgrens.
            Some(column) if from <= column.1 + 2.0 => column.1 = to,
            _ => columns.push((from, to)),
        }
    }
    columns
}

/// Zet losse tekststukken om in rijen en kolommen.
pub fn build_table(mut items: Vec<Item>) -> Vec<Vec<String>> {
    if items.is_empty() {
        return Vec::new();
    }
    // Rijen: van boven naar beneden, stukken op (bijna) dezelfde basislijn horen bij elkaar.
    items.sort_by(|a, b| b.baseline.total_cmp(&a.baseline));
    let mut raw_rows: Vec<Vec<Item>> = Vec::new();
    for item in items {
        match raw_rows.last_mut() {
            Some(row)
                if (row[0].baseline - item.baseline).abs()
                    < 0.5 * row[0].height.max(item.height) =>
            {
                row.push(item)
            }
            _ => raw_rows.push(vec![item]),
        }
    }
    let rows: Vec<Vec<Item>> = raw_rows
        .into_iter()
        .map(|mut row| {
            row.sort_by(|a, b| a.left.total_cmp(&b.left));
            phrases(row)
        })
        .collect();

    // Een pagina kan meer tabellen hebben, met lopende tekst ertussen. Een brede regel met
    // maar één stuk (een alinea) scheidt de blokken; elk blok krijgt zijn eigen kolommen.
    let left = rows
        .iter()
        .flatten()
        .map(|i| i.left)
        .fold(f32::MAX, f32::min);
    let right = rows
        .iter()
        .flatten()
        .map(|i| i.right)
        .fold(f32::MIN, f32::max);
    let wide =
        |row: &Vec<Item>| row.len() == 1 && row[0].right - row[0].left > 0.4 * (right - left);
    // Een witregel die veel groter is dan de gewone regelafstand scheidt ook (kop- en voettekst).
    let mut pitches: Vec<f32> = rows
        .windows(2)
        .map(|w| w[0][0].baseline - w[1][0].baseline)
        .collect();
    pitches.sort_by(f32::total_cmp);
    let pitch = pitches.get(pitches.len() / 2).copied().unwrap_or(0.0);
    let height = |row: &Vec<Item>| row.iter().map(|i| i.height).fold(0.0, f32::max);
    let apart = |end: usize| {
        end > 0 && {
            let gap = rows[end - 1][0].baseline - rows[end][0].baseline;
            gap > 2.5 * pitch && gap > 3.0 * height(&rows[end])
        }
    };
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut start = 0;
    for end in 0..=rows.len() {
        if end < rows.len() && apart(end) && !wide(&rows[end]) {
            out.extend(block(&rows[start..end]));
            start = end;
        }
        if end == rows.len() || wide(&rows[end]) {
            if start < end {
                out.extend(block(&rows[start..end]));
            }
            if end < rows.len() {
                out.push(vec![rows[end][0].text.clone()]);
            }
            start = end + 1;
        }
    }
    let width = out.iter().map(Vec::len).max().unwrap_or(0);
    for row in &mut out {
        row.resize(width, String::new());
    }
    out
}

/// Kolommen en cellen voor een blok rijen zonder lopende tekst ertussen.
fn block(rows: &[Vec<Item>]) -> Vec<Vec<String>> {
    // Kolommen: de stroken waar in de tabelrijen tekst staat. Rijen met maar weinig stukken
    // (titels, gegevens boven de tabel) tellen niet mee: die zouden kolommen overbruggen.
    // Een enkele brede regel die toch meetelt, mag een kolomgrens ook niet wegnemen.
    let most = rows.iter().map(Vec::len).max().unwrap_or(0);
    let needed = ((most as f32 * 0.6).ceil() as usize).max(2);
    let multi: Vec<Vec<&Item>> = rows
        .iter()
        .filter(|row| row.len() >= needed)
        .map(|row| row.iter().collect())
        .collect();
    let rough = coverage(&multi, multi.len() / 10);
    // Stukken die over een grens van de ruwe kolommen heen lopen, laten we daarna weg;
    // de rest bepaalt de kolommen precies, ook een kolom die maar in een paar rijen gevuld is.
    let bridges = |item: &Item| {
        rough
            .iter()
            .filter(|c| item.left < c.1 && item.right > c.0)
            .count()
            > 1
    };
    let narrow: Vec<Vec<&Item>> = multi
        .iter()
        .map(|row| row.iter().copied().filter(|i| !bridges(i)).collect())
        .collect();
    // Een kolom die alleen in één rij voorkomt (een voettekst) telt in een grotere tabel niet;
    // een echte kolom heeft minstens een kop en één waarde.
    let mut columns = coverage(&narrow, usize::from(multi.len() >= 5));
    if columns.is_empty() {
        columns = rough;
    }
    let column_of = |item: &Item| {
        let middle = (item.left + item.right) / 2.0;
        columns
            .iter()
            .position(|c| item.left >= c.0 - 1.0 && item.left <= c.1)
            .or_else(|| columns.iter().position(|c| middle >= c.0 && middle <= c.1))
            // Buiten elke kolom: de laatste kolom die links van het stuk begint.
            .unwrap_or_else(|| columns.iter().rposition(|c| c.0 <= item.left).unwrap_or(0))
    };

    let width = columns.len().max(1);
    // Per cel de tekst en de rechterrand van de laatste regel.
    let table: Vec<(f32, f32, Vec<Option<(String, f32)>>)> = rows
        .iter()
        .map(|row| {
            let mut cells: Vec<Option<(String, f32)>> = vec![None; width];
            for item in row {
                match &mut cells[column_of(item).min(width - 1)] {
                    Some((text, right)) => {
                        text.push(' ');
                        text.push_str(&item.text);
                        *right = item.right;
                    }
                    empty => *empty = Some((item.text.clone(), item.right)),
                }
            }
            (
                row[0].baseline,
                row.iter().map(|i| i.height).fold(0.0, f32::max),
                cells,
            )
        })
        .collect();

    merge_wrapped(table, width)
}

/// Cellen die over meer regels doorlopen (een lange naam, een afgebroken nummer) staan in
/// de PDF als losse rijen. Die worden weer bij hun rij gevoegd, als de regelafstand duidelijk
/// kleiner is dan die tussen de rijen van de tabel.
fn merge_wrapped(
    table: Vec<(f32, f32, Vec<Option<(String, f32)>>)>,
    width: usize,
) -> Vec<Vec<String>> {
    let filled = |cells: &[Option<(String, f32)>]| cells.iter().filter(|c| c.is_some()).count();
    // Tabelrijen: (bijna) zo vol als de volste rij. Daaruit volgen de rijafstand en kolombreedtes.
    let most = table
        .iter()
        .map(|(_, _, cells)| filled(cells))
        .max()
        .unwrap_or(0);
    let needed = most.div_ceil(2).max(2);
    let full = |cells: &[Option<(String, f32)>]| width > 1 && filled(cells) >= needed;
    let mut pitches: Vec<f32> = Vec::new();
    let mut previous_full: Option<f32> = None;
    for (baseline, _, cells) in &table {
        if full(cells) {
            if let Some(above) = previous_full {
                pitches.push(above - baseline);
            }
            previous_full = Some(*baseline);
        }
    }
    pitches.sort_by(f32::total_cmp);
    // De verste rechterrand per kolom in de tabelrijen: daar loopt een afgebroken woord tegenaan.
    let mut column_right = vec![f32::MIN; width];
    for (_, _, cells) in table.iter().filter(|(_, _, cells)| full(cells)) {
        for (c, cell) in cells.iter().enumerate() {
            if let Some((_, right)) = cell {
                column_right[c] = column_right[c].max(*right);
            }
        }
    }
    // Het bovenste kwart: ook als veel rijen doorlopende cellen hebben, blijft dit de rijafstand.
    let pitch = if pitches.len() >= 2 {
        pitches[pitches.len() * 3 / 4]
    } else {
        0.0
    };

    let mut out: Vec<Vec<Option<(String, f32)>>> = Vec::new();
    // De onderste basislijn van de vorige rij, en of die rij een tabelrij is (met vervolg).
    let mut last: Option<(f32, bool)> = None;
    for (baseline, height, cells) in table {
        let continues = match (last, out.last()) {
            (Some((above, in_table)), Some(parent)) => {
                let distance = above - baseline;
                in_table
                    && !full(&cells)
                    && filled(&cells) < filled(parent)
                    && distance < 0.75 * pitch
                    && distance < 2.0 * height
                    && cells
                        .iter()
                        .zip(parent)
                        .all(|(c, p)| c.is_none() || p.is_some())
            }
            _ => false,
        };
        if continues {
            let parent = out.last_mut().expect("gecontroleerd");
            for (c, cell) in cells.into_iter().enumerate() {
                let (Some((more, right)), Some((text, parent_right))) = (cell, parent[c].as_mut())
                else {
                    continue;
                };
                // Een woord dat over de kolombreedte heen afgebroken is, loopt zonder spatie door.
                let last_line = text.rsplit('\n').next().unwrap_or(text);
                let broken = !last_line.contains(char::is_whitespace)
                    && *parent_right >= column_right[c] - 0.5 * height;
                text.push_str(if broken { "\n" } else { " \n" });
                text.push_str(&more);
                *parent_right = right;
            }
            last = Some((baseline, true));
            continue;
        }
        last = Some((baseline, full(&cells)));
        out.push(cells);
    }
    out.into_iter()
        .map(|cells| {
            cells
                .into_iter()
                .map(|c| {
                    c.map(|(text, _)| text.replace(" \n", " ").replace('\n', ""))
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect()
}

pub fn page_table(doc: &Document, page_index: usize) -> Vec<Vec<String>> {
    build_table(items(doc, page_index))
}

/// Leest een getal als de notatie ondubbelzinnig is; anders blijft de cel tekst.
/// "1.234" kan duizend of een decimaal zijn en wordt daarom niet omgezet.
pub fn parse_number(text: &str) -> Option<f64> {
    let s = text.trim();
    let body = s.strip_prefix('-').unwrap_or(s);
    if body.is_empty()
        || !body
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == ',')
    {
        return None;
    }
    let digits_only = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit());
    let grouped = |part: &str, separator: char| {
        let groups: Vec<&str> = part.split(separator).collect();
        groups.len() > 1
            && digits_only(groups[0])
            && groups[0].len() <= 3
            && groups[1..].iter().all(|g| g.len() == 3 && digits_only(g))
    };
    let dots = body.matches('.').count();
    let commas = body.matches(',').count();
    let normalised = if dots > 0 && commas > 0 {
        // Beide tekens: het laatste is het decimaalteken, het andere scheidt duizendtallen.
        // 1.234,56 (Nederlands) of 1,234.56 (Engels).
        let (decimal, thousands) = if body.rfind(',') > body.rfind('.') {
            (',', '.')
        } else {
            ('.', ',')
        };
        let (whole, fraction) = body.rsplit_once(decimal)?;
        if body.matches(decimal).count() != 1
            || !digits_only(fraction)
            || !grouped(whole, thousands)
        {
            return None;
        }
        format!("{}.{fraction}", whole.replace(thousands, ""))
    } else if dots + commas == 0 {
        body.to_string()
    } else {
        let separator = if dots > 0 { '.' } else { ',' };
        if dots + commas > 1 {
            // Meerdere gelijke tekens: duizendtallen, 1.234.567 of 1,234,567
            if !grouped(body, separator) {
                return None;
            }
            body.replace(separator, "")
        } else {
            // Eén teken: een decimaal, behalve precies drie cijfers erna (dat kan ook duizend zijn).
            let (whole, fraction) = body.split_once(separator)?;
            if !digits_only(whole) || !digits_only(fraction) || fraction.len() == 3 {
                return None;
            }
            format!("{whole}.{fraction}")
        }
    };
    // Voorloopnullen horen bij codes (postcodes, artikelnummers), niet bij getallen.
    if normalised.len() > 1 && normalised.starts_with('0') && !normalised.starts_with("0.") {
        return None;
    }
    let value: f64 = normalised.parse().ok()?;
    Some(if s.starts_with('-') { -value } else { value })
}

/// Schrijft alle pagina's naar een werkmap. Geeft het aantal gevulde cellen terug.
pub fn export_xlsx(doc: &Document, path: &Path) -> Result<usize> {
    let mut workbook = Workbook::new();
    let mut filled = 0;
    for page in 0..page_count(doc) {
        let sheet = workbook.add_worksheet();
        sheet
            .set_name(tf("xlsx.sheet", &[("n", &(page + 1).to_string())]))
            .context(t("err.xlsx"))?;
        for (r, row) in page_table(doc, page).iter().enumerate() {
            // Excel kent ruim een miljoen rijen en ruim zestienduizend kolommen.
            if r >= 1_000_000 {
                break;
            }
            for (c, cell) in row.iter().enumerate().take(16_000) {
                if cell.is_empty() {
                    continue;
                }
                filled += 1;
                match parse_number(cell) {
                    Some(number) => sheet.write_number(r as u32, c as u16, number),
                    None => sheet.write_string(r as u32, c as u16, cell),
                }
                .context(t("err.xlsx"))?;
            }
        }
        sheet.autofit();
    }
    if filled == 0 {
        bail!(t("err.no_text"));
    }
    workbook.save(path).context(t("err.xlsx"))?;
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(left: f32, right: f32, baseline: f32, text: &str) -> Item {
        Item {
            left,
            right,
            baseline,
            height: 12.0,
            text: text.into(),
        }
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_number("12"), Some(12.0));
        assert_eq!(parse_number("12,5"), Some(12.5));
        assert_eq!(parse_number("12.5"), Some(12.5));
        assert_eq!(parse_number("-1.234,56"), Some(-1234.56));
        assert_eq!(parse_number("1.234.567"), Some(1234567.0));
        // Dubbelzinnig of geen getal: tekst laten.
        assert_eq!(parse_number("1.234"), None);
        assert_eq!(parse_number("0123"), None);
        assert_eq!(parse_number("12-05-2026"), None);
        assert_eq!(parse_number("K12345"), None);
        assert_eq!(parse_number(""), None);
        assert_eq!(parse_number("0,5"), Some(0.5));
        // Engelse notatie.
        assert_eq!(parse_number("2,387,242.25"), Some(2387242.25));
        assert_eq!(parse_number("109,515.00"), Some(109515.0));
        assert_eq!(parse_number("1,234,567"), Some(1234567.0));
        assert_eq!(parse_number("1,234"), None);
        assert_eq!(parse_number("1.234,5.6"), None);
        assert_eq!(parse_number("12,34.56"), None);
    }

    #[test]
    fn table_from_positions() {
        // Titel over de volle breedte, daaronder drie kolommen met rechts uitgelijnde bedragen.
        let table = build_table(vec![
            item(
                50.0,
                500.0,
                700.0,
                "Offerte voor de klant met een lange titel",
            ),
            item(50.0, 90.0, 650.0, "Artikel"),
            item(200.0, 240.0, 650.0, "Aantal"),
            item(400.0, 440.0, 650.0, "Prijs"),
            item(50.0, 120.0, 630.0, "Machine A"),
            item(225.0, 240.0, 630.0, "2"),
            item(395.0, 440.0, 630.0, "1.250,00"),
            item(50.0, 100.0, 610.0, "Onderdeel"),
            item(218.0, 240.0, 610.0, "10"),
            item(410.0, 440.0, 610.0, "35,50"),
        ]);
        assert_eq!(table.len(), 4);
        assert_eq!(table[0][0], "Offerte voor de klant met een lange titel");
        assert_eq!(table[1], vec!["Artikel", "Aantal", "Prijs"]);
        assert_eq!(table[2], vec!["Machine A", "2", "1.250,00"]);
        assert_eq!(table[3], vec!["Onderdeel", "10", "35,50"]);
        assert!(build_table(vec![]).is_empty());
    }

    fn rows_of(spec: &[(f32, &[(f32, f32, &str)])]) -> Vec<Item> {
        spec.iter()
            .flat_map(|(baseline, cells)| {
                cells
                    .iter()
                    .map(move |(l, r, t)| item(*l, *r, *baseline, t))
            })
            .collect()
    }

    #[test]
    fn filter_line_above_does_not_merge_columns() {
        // Een regel met filters loopt over de grens tussen "Week" en "Naam" heen.
        let mut spec: Vec<(f32, &[(f32, f32, &str)])> = vec![
            (
                700.0,
                &[
                    (50.0, 90.0, "Jaar: 2026"),
                    (130.0, 330.0, "Gedeclareerd: Gedeclareerd"),
                ],
            ),
            (
                680.0,
                &[
                    (50.0, 90.0, "Datum"),
                    (200.0, 225.0, "Week"),
                    (250.0, 290.0, "Naam"),
                ],
            ),
        ];
        for i in 0..12 {
            spec.push((
                660.0 - 20.0 * i as f32,
                &[
                    (50.0, 100.0, "01-01-2026"),
                    (200.0, 210.0, "48"),
                    (250.0, 320.0, "Jan Jansen"),
                ],
            ));
        }
        let table = build_table(rows_of(&spec));
        assert_eq!(table[1], vec!["Datum", "Week", "Naam"]);
        assert_eq!(table[2], vec!["01-01-2026", "48", "Jan Jansen"]);
    }

    #[test]
    fn wrapped_cells_join_their_row() {
        // Rijen om de 21 punten; een lange naam en een afgebroken nummer lopen door op de volgende regel.
        let spec: Vec<(f32, &[(f32, f32, &str)])> = vec![
            (
                700.0,
                &[
                    (40.0, 66.0, "Documen"),
                    (170.0, 240.0, "Naam"),
                    (300.0, 330.0, "Datum"),
                    (360.0, 390.0, "Boeking"),
                    (430.0, 470.0, "Bedrag"),
                ],
            ),
            (689.0, &[(40.0, 66.0, "tnummer")]),
            (
                668.0,
                &[
                    (35.0, 63.0, "1201532"),
                    (170.0, 250.0, "Jongenelen Las- en"),
                    (300.0, 330.0, "09-12-26"),
                    (360.0, 390.0, "09-12-26"),
                    (430.0, 460.0, "555,03"),
                ],
            ),
            (
                657.0,
                &[(35.0, 39.0, "4"), (170.0, 250.0, "constructiewerken")],
            ),
            (
                647.0,
                &[
                    (35.0, 63.0, "1201533"),
                    (170.0, 220.0, "Minkels B.V."),
                    (300.0, 330.0, "08-12-26"),
                    (360.0, 390.0, "08-12-26"),
                ],
            ),
            (636.0, &[(35.0, 39.0, "6")]),
            (
                626.0,
                &[
                    (35.0, 63.0, "1201534"),
                    (170.0, 230.0, "Laser op maat"),
                    (300.0, 330.0, "17-09-26"),
                    (360.0, 390.0, "04-12-26"),
                    (430.0, 460.0, "186,34"),
                ],
            ),
        ];
        let table = build_table(rows_of(&spec));
        assert_eq!(table.len(), 4, "{table:?}");
        assert_eq!(
            table[0],
            vec!["Documentnummer", "Naam", "Datum", "Boeking", "Bedrag"]
        );
        assert_eq!(
            table[1],
            vec![
                "12015324",
                "Jongenelen Las- en constructiewerken",
                "09-12-26",
                "09-12-26",
                "555,03"
            ]
        );
        assert_eq!(
            table[2],
            vec!["12015336", "Minkels B.V.", "08-12-26", "08-12-26", ""]
        );
    }

    #[test]
    fn words_drawn_separately_form_one_cell_and_paragraphs_split_tables() {
        let spec: Vec<(f32, &[(f32, f32, &str)])> = vec![
            (
                700.0,
                &[
                    (50.0, 70.0, "Item"),
                    (90.0, 120.0, "Account "),
                    (120.0, 140.0, "code"),
                    (300.0, 340.0, "Amount"),
                ],
            ),
            (
                686.0,
                &[
                    (50.0, 55.0, "1"),
                    (90.0, 130.0, "23003723"),
                    (300.0, 340.0, "109,515.00"),
                ],
            ),
            (
                672.0,
                &[(
                    50.0,
                    450.0,
                    "A paragraph of running text that spans the whole width of the page.",
                )],
            ),
            (
                658.0,
                &[
                    (50.0, 200.0, "2024 to 2025"),
                    (260.0, 270.0, "8"),
                    (300.0, 340.0, "931,182.00"),
                ],
            ),
        ];
        let table = build_table(rows_of(&spec));
        assert_eq!(table[0], vec!["Item", "Account code", "Amount"]);
        assert_eq!(table[1], vec!["1", "23003723", "109,515.00"]);
        assert_eq!(
            table[2][0],
            "A paragraph of running text that spans the whole width of the page."
        );
        assert_eq!(table[3], vec!["2024 to 2025", "8", "931,182.00"]);
    }
}
