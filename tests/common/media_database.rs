use std::path::Path;
use std::sync::Once;
use std::time::Duration;

use kino_donor::catalog::ids::database::MediaDatabase;
use kino_donor::config::LandlockMode;
use kino_donor::media::sandbox::set_test_sandbox_exe;

pub fn plex(path: &Path) -> MediaDatabase {
    database("PLEX_DB", "plex", path)
}

pub fn jellyfin(path: &Path) -> MediaDatabase {
    database("JELLYFIN_DB", "jellyfin", path)
}

fn database(setting: &'static str, server: &'static str, path: &Path) -> MediaDatabase {
    use_the_real_agent();
    MediaDatabase {
        setting,
        server,
        path: path.to_owned(),
        landlock: LandlockMode::Auto,
        timeout: Duration::from_secs(30),
    }
}

pub fn use_the_real_agent() {
    static DONE: Once = Once::new();
    DONE.call_once(|| set_test_sandbox_exe(env!("CARGO_BIN_EXE_kino-donor").into()));
}
