//! Toont de tabel die de Excel-export van elke pagina maakt: `cargo run --example table_dump -- in.pdf`
fn main() {
    let path = std::env::args().nth(1).expect("pad naar pdf");
    let doc = perkament::pdfops::load(&std::fs::read(&path).expect("lezen")).expect("laden");
    for page in 0..perkament::pdfops::page_count(&doc) {
        println!("--- pagina {}", page + 1);
        for row in perkament::excel::page_table(&doc, page) {
            println!(
                "{}",
                row.iter()
                    .map(|c| format!("{c:?}"))
                    .collect::<Vec<_>>()
                    .join(" | ")
            );
        }
    }
}
