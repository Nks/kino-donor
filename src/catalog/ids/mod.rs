pub mod database;
pub mod merge;
pub mod nfo;
pub mod watch;

#[cfg(feature = "media-dbs")]
mod jellyfin;
#[cfg(feature = "media-dbs")]
mod plex;
#[cfg(feature = "media-dbs")]
pub mod reader;

pub use nfo::{parse_guid_ids, parse_provider_urls_only};
