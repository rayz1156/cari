//! `cari.exe`. A minimal stand-in until the real commands arrive: it loads
//! every volume and prints one line each.

#[cfg(windows)]
fn main() {
    use cari_cli::load::{Mode, load_all};

    let (volumes, errors) = load_all(false);
    for v in &volumes {
        let mode = match v.mode {
            Mode::Fast => "fast",
            Mode::Slow => "slow",
        };
        let stale = if v.stale { " stale" } else { "" };
        println!(
            "{}  {}  {mode}{stale}",
            v.index.info().root,
            v.index.live_len()
        );
    }
    for (volume, e) in &errors {
        eprintln!("{volume}: {e}");
    }
    if volumes.is_empty() {
        std::process::exit(2);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("cari runs on Windows only");
    std::process::exit(2);
}
