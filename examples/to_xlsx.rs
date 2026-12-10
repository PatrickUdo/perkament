//! Zet een PDF om naar Excel zoals de app dat doet: `cargo run --example to_xlsx -- in.pdf uit.xlsx`
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let doc = perkament::pdfops::load(&std::fs::read(&a[1]).expect("lezen")).expect("laden");
    let cells =
        perkament::excel::export_xlsx(&doc, std::path::Path::new(&a[2])).expect("exporteren");
    println!("{cells} cellen naar {}", a[2]);
}
