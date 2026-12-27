fn main() {
    if let Err(e) = snak_devtools::run() {
        eprintln!("snak-devtools: {e}");
        std::process::exit(1);
    }
}
