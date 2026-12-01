//! Try the updater without the app:
//!
//! ```text
//! cargo run -p tempest-core --example update_check              the latest release, and how this copy was installed
//! cargo run -p tempest-core --example update_check -- DIR       also download, check and unpack it into DIR
//! ```
//!
//! `TEMPEST_UPDATE_FEED` points it at another release description.

use tempest_core::update;

fn main() {
    let (source, bundle) = update::detect_install_source();
    println!("this build: {} ({source:?}, bundle {bundle:?})", update::current_version());
    let feed = update::Feed::default();
    let release = match update::fetch_latest(&feed) {
        Ok(release) => release,
        Err(error) => {
            eprintln!("could not check: {error}");
            std::process::exit(1);
        }
    };
    println!("latest: {} ({})", release.version, release.page);
    for asset in &release.assets {
        println!("  {} {} bytes sha256 {:?}", asset.name, asset.size, asset.sha256);
    }
    println!("newer than this build: {}", release.is_newer_than(&update::current_version()));
    if let Some(dir) = std::env::args().nth(1) {
        match update::download(&release, &feed, std::path::Path::new(&dir)) {
            Ok(staged) => println!("verified and unpacked: {}", staged.app.display()),
            Err(error) => {
                eprintln!("refused: {error}");
                std::process::exit(1);
            }
        }
    }
}
