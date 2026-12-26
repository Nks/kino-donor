#![cfg(feature = "media-dbs")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use kino_donor::catalog::ids::merge::ProviderIndex;
use kino_donor::catalog::ids::{jellyfin, plex};
use rusqlite::Connection;

fn plex_database(path: &Path, with_size: bool, wal: bool) {
    let connection = Connection::open(path).unwrap();
    let journal = if wal { "PRAGMA journal_mode=WAL;" } else { "" };
    let size_definition = if with_size { ", size INTEGER" } else { "" };
    let size_column = if with_size { ", size" } else { "" };
    let size_value = if with_size { ", 100" } else { "" };
    connection
        .execute_batch(&format!(
            "{journal} CREATE TABLE metadata_items (id INTEGER, metadata_type INTEGER, parent_id INTEGER, guid TEXT); CREATE TABLE tags (id INTEGER, tag TEXT); CREATE TABLE taggings (metadata_item_id INTEGER, tag_id INTEGER); CREATE TABLE media_items (id INTEGER, metadata_item_id INTEGER); CREATE TABLE media_parts (file TEXT, media_item_id INTEGER{size_definition}); INSERT INTO metadata_items VALUES (1, 1, NULL, 'imdb://tt1234567'); INSERT INTO media_items VALUES (10, 1); INSERT INTO tags VALUES (1, 'tmdb://123'); INSERT INTO taggings VALUES (1, 1); INSERT INTO media_parts (file, media_item_id{size_column}) VALUES ('/media/season/episode/movie.mkv', 10{size_value});"
        ))
        .unwrap();
    if wal {
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
}

fn jellyfin_database(path: &Path, with_size: bool, wal: bool) {
    let connection = Connection::open(path).unwrap();
    let journal = if wal { "PRAGMA journal_mode=WAL;" } else { "" };
    let size_definition = if with_size { ", Size INTEGER" } else { "" };
    let size_column = if with_size { ", Size" } else { "" };
    let size_value = if with_size { ", 100" } else { "" };
    connection
        .execute_batch(&format!(
            "{journal} CREATE TABLE BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT); CREATE TABLE BaseItems (Id TEXT, Type TEXT, Path TEXT, SeriesId TEXT{size_definition}, IsVirtualItem INTEGER); INSERT INTO BaseItemProviders VALUES ('movie-id', 'IMDb', ' TT1234567 '); INSERT INTO BaseItemProviders VALUES ('show-id', 'TVDB', ' 456 '); INSERT INTO BaseItems (Id, Type, Path, SeriesId{size_column}, IsVirtualItem) VALUES ('movie-id', 'MediaBrowser.Controller.Entities.Movies.Movie', '/media/season/episode/movie.mkv', NULL{size_value}, 0); INSERT INTO BaseItems (Id, Type, Path, SeriesId{size_column}, IsVirtualItem) VALUES ('episode-id', 'MediaBrowser.Controller.Entities.TV.Episode', '/media/show/season/episode.mkv', 'show-id'{size_value}, 0);"
        ))
        .unwrap();
    if wal {
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
}

fn read_only<T>(database: &Path, run: impl FnOnce() -> T) -> T {
    let directory = database.parent().unwrap();
    let mut permissions = fs::metadata(directory).unwrap().permissions();
    permissions.set_mode(0o555);
    fs::set_permissions(directory, permissions.clone()).unwrap();
    let result = run();
    permissions.set_mode(0o755);
    fs::set_permissions(directory, permissions).unwrap();
    result
}

fn assert_pair_and_base(index: &ProviderIndex, path: &str, size: u64, expected: Option<&str>) {
    let pair = index.lookup("other/episode/movie.mkv", size);
    let base = index.lookup("other/movie.mkv", size);
    assert_eq!(pair.and_then(|ids| ids.imdb).as_deref(), expected);
    assert_eq!(base.and_then(|ids| ids.imdb).as_deref(), expected);
    assert!(index.lookup(path, 0).is_some());
    assert!(index.lookup("other/episode/movie.mkv", size + 1).is_none());
}

#[test]
fn plex_size_column_controls_pair_and_base_matches() {
    let temp = tempfile::tempdir().unwrap();
    let with_size = temp.path().join("with-size.db");
    plex_database(&with_size, true, false);
    let index = plex::load(&with_size).unwrap();
    assert_pair_and_base(
        &index,
        "/media/season/episode/movie.mkv",
        100,
        Some("tt1234567"),
    );
    assert!(index.lookup("other/episode/movie.mkv", 0).is_none());
    assert!(index.lookup("/media/season/episode/movie.mkv", 0).is_some());
    assert_eq!(
        index
            .lookup("other/episode/movie.mkv", 100)
            .and_then(|ids| ids.tmdb)
            .as_deref(),
        Some("123")
    );

    let without_size = temp.path().join("without-size.db");
    plex_database(&without_size, false, false);
    let index = plex::load(&without_size).unwrap();
    assert_pair_and_base(&index, "/media/season/episode/movie.mkv", 100, None);
    assert!(index.lookup("/media/season/episode/movie.mkv", 0).is_some());
}

#[test]
fn jellyfin_size_column_controls_pair_and_base_matches() {
    let temp = tempfile::tempdir().unwrap();
    let with_size = temp.path().join("with-size.db");
    jellyfin_database(&with_size, true, false);
    let index = jellyfin::load(&with_size).unwrap();
    assert_pair_and_base(
        &index,
        "/media/season/episode/movie.mkv",
        100,
        Some("tt1234567"),
    );
    assert!(index.lookup("other/episode/movie.mkv", 0).is_none());
    assert!(index.lookup("/media/season/episode/movie.mkv", 0).is_some());
    assert_eq!(
        index
            .lookup("other/season/episode.mkv", 100)
            .and_then(|ids| ids.tvdb)
            .as_deref(),
        Some("456")
    );

    let without_size = temp.path().join("without-size.db");
    jellyfin_database(&without_size, false, false);
    let index = jellyfin::load(&without_size).unwrap();
    assert_pair_and_base(&index, "/media/season/episode/movie.mkv", 100, None);
    assert!(index.lookup("/media/season/episode/movie.mkv", 0).is_some());
}

#[test]
fn plex_read_only_wal_database_loads() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, true);
    let index = read_only(&database, || plex::load(&database)).unwrap();
    assert_pair_and_base(
        &index,
        "/media/season/episode/movie.mkv",
        100,
        Some("tt1234567"),
    );
}

#[test]
fn jellyfin_read_only_wal_database_loads() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("jellyfin.db");
    jellyfin_database(&database, true, true);
    let index = read_only(&database, || jellyfin::load(&database)).unwrap();
    assert_pair_and_base(
        &index,
        "/media/season/episode/movie.mkv",
        100,
        Some("tt1234567"),
    );
}
