use std::sync::OnceLock;

use kino_donor::landlock::{LandlockMode, Policy, enforce};

static SUPPORT: OnceLock<Result<(), String>> = OnceLock::new();

pub fn skip_requested() -> bool {
    let skipped = std::env::var("KINO_TEST_NO_LANDLOCK").is_ok_and(|value| value == "1");
    if skipped {
        println!("landlock-skip: KINO_TEST_NO_LANDLOCK=1");
    }
    skipped
}

pub fn mode() -> &'static str {
    if skip_requested() {
        return "off";
    }
    let support = SUPPORT.get_or_init(|| {
        std::thread::spawn(|| enforce(&Policy::default(), LandlockMode::Require))
            .join()
            .unwrap()
            .map(drop)
            .map_err(|error| error.to_string())
    });
    if let Err(error) = support {
        panic!(
            "this host cannot enforce Landlock for files and TCP; set KINO_TEST_NO_LANDLOCK=1 to test without it: {error}"
        );
    }
    "require"
}
