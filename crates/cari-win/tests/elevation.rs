#[test]
fn is_elevated_returns_without_panicking() {
    let elevated = cari_win::is_elevated();
    println!("elevated: {elevated}");
}
