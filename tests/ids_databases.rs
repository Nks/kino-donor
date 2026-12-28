#![cfg(feature = "media-dbs")]
#![allow(
    clippy::disallowed_methods,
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
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use kino_donor::catalog::ids::database::{MediaDatabase, Unread};
use kino_donor::catalog::ids::merge::ProviderIndex;
use kino_donor::types::ProviderIds;
use rusqlite::Connection;

use media_database::{jellyfin, plex};

#[path = "common/media_database.rs"]
mod media_database;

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
            "{journal} CREATE TABLE BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT); CREATE TABLE BaseItems (Id TEXT, Type TEXT, Path TEXT, SeriesId TEXT{size_definition}, IsVirtualItem INTEGER); INSERT INTO BaseItemProviders VALUES ('movie-id', 'IMDb', ' TT1234567 '); INSERT INTO BaseItemProviders VALUES ('show-id', 'TVDB', ' 456 '); INSERT INTO BaseItems (Id, Type, Path, SeriesId{size_column}, IsVirtualItem) VALUES ('movie-id', 'MediaBrowser.Controller.Entities.Movies.Movie', '/media/season/episode/movie.mkv', NULL{size_value}, 0); INSERT INTO BaseItems (Id, Type, Path, SeriesId{size_column}, IsVirtualItem) VALUES ('episode-id', 'MediaBrowser.Controller.Entities.TV.Episode', '/media/show/season/episode.mkv', 'show-id'{size_value}, 0); INSERT INTO BaseItems (Id, Type, Path, SeriesId{size_column}, IsVirtualItem) VALUES ('show-id', 'MediaBrowser.Controller.Entities.TV.Series', '/media/show', NULL{size_value}, 0);"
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
    let index = plex(&with_size).load().unwrap();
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
    let index = plex(&without_size).load().unwrap();
    assert_pair_and_base(&index, "/media/season/episode/movie.mkv", 100, None);
    assert!(index.lookup("/media/season/episode/movie.mkv", 0).is_some());
}

#[test]
fn plex_without_tags_is_loaded_and_watched() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, false);
    let connection = Connection::open(&database).unwrap();
    connection.execute_batch("DROP TABLE taggings;").unwrap();
    let film = plex(&database).load().unwrap();
    assert!(film.lookup("/media/season/episode/movie.mkv", 0).is_some());
    let before = plex(&database).fingerprint().unwrap();
    connection
        .execute_batch("DELETE FROM media_parts;")
        .unwrap();
    assert_ne!(plex(&database).fingerprint().unwrap(), before);
}

#[test]
fn plex_loads_only_films_shows_seasons_and_episodes() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("types.db");
    plex_database(&database, true, false);
    let connection = Connection::open(&database).unwrap();
    for (id, kind, parent, guid) in [
        (2, "2", "NULL", "tvdb://20"),
        (3, "3", "2", ""),
        (4, "4", "3", "tvdb://40"),
        (5, "NULL", "NULL", "tvdb://50"),
        (8, "8", "NULL", "tvdb://80"),
        (9, "9", "8", "tvdb://90"),
        (10, "10", "9", "tvdb://100"),
        (13, "13", "NULL", "tvdb://130"),
    ] {
        connection
            .execute_batch(&format!(
                "INSERT INTO metadata_items VALUES ({id}, {kind}, {parent}, '{guid}'); INSERT INTO media_items VALUES ({id}00, {id}); INSERT INTO media_parts (file, media_item_id, size) VALUES ('/media/types/{id}.mkv', {id}00, 100);"
            ))
            .unwrap();
    }
    drop(connection);
    let index = plex(&database).load().unwrap();
    for (id, expected) in [
        (2, Some("20")),
        (3, Some("20")),
        (4, Some("20")),
        (5, Some("50")),
        (8, None),
        (9, None),
        (10, None),
        (13, None),
    ] {
        let found = index.lookup(&format!("/media/types/{id}.mkv"), 100);
        assert_eq!(found.and_then(|ids| ids.tvdb).as_deref(), expected, "{id}");
    }
}

#[test]
fn jellyfin_size_column_controls_pair_and_base_matches() {
    let temp = tempfile::tempdir().unwrap();
    let with_size = temp.path().join("with-size.db");
    jellyfin_database(&with_size, true, false);
    let index = jellyfin(&with_size).load().unwrap();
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
    let index = jellyfin(&without_size).load().unwrap();
    assert_pair_and_base(&index, "/media/season/episode/movie.mkv", 100, None);
    assert!(index.lookup("/media/season/episode/movie.mkv", 0).is_some());
}

#[test]
fn jellyfin_values_that_are_no_film_numbers_are_left_out() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("jellyfin.db");
    jellyfin_database(&database, true, false);
    let connection = Connection::open(&database).unwrap();
    let film = "/media/season/episode/movie.mkv";
    for (provider, wrong, right) in [
        (
            "Imdb",
            "https://www.imdb.com/title/tt0133093/?ref_=x",
            "tt0133093",
        ),
        ("Imdb", "tt123456789", "TT12345678"),
        ("Tmdb", "<script>603</script>", "603"),
        ("Tvdb", "12345678901", "1234567890"),
        ("Tvdb", "-1", "0"),
    ] {
        let numbers_with = |value: &str| {
            connection
                .execute_batch(&format!(
                    "DELETE FROM BaseItemProviders; INSERT INTO BaseItemProviders VALUES ('movie-id', '{provider}', '{value}');"
                ))
                .unwrap();
            let ids = jellyfin(&database).load().unwrap().lookup(film, 100)?;
            ids.imdb.or(ids.tmdb).or(ids.tvdb)
        };
        assert_eq!(numbers_with(wrong), None);
        assert_eq!(numbers_with(right), Some(right.to_lowercase()));
    }
}

#[test]
fn plex_read_only_wal_database_loads() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, true);
    let index = read_only(&database, || plex(&database).load()).unwrap();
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
    let index = read_only(&database, || jellyfin(&database).load()).unwrap();
    assert_pair_and_base(
        &index,
        "/media/season/episode/movie.mkv",
        100,
        Some("tt1234567"),
    );
}

#[test]
fn lookup_in_root_requires_full_path_and_matching_size() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("Film")).unwrap();
    fs::write(root.join("Film/x.mkv"), b"video").unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, false);
    let connection = Connection::open(&database).unwrap();
    connection
        .execute(
            "UPDATE media_parts SET file = ?1 WHERE media_item_id = 10",
            ["/database/Other/Film/x.mkv"],
        )
        .unwrap();
    drop(connection);
    let index = plex(&database).load().unwrap();
    assert!(index.lookup_in_root(&root, "Film/x.mkv", 999).is_none());
    assert_eq!(
        index
            .lookup_in_root(&root, "Film/x.mkv", 100)
            .and_then(|ids| ids.imdb)
            .as_deref(),
        Some("tt1234567")
    );
}

fn overwrite_parts_page(path: &Path, table: &str, insert_rows: &str) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch("PRAGMA page_size = 512; VACUUM;")
        .unwrap();
    connection.execute_batch(insert_rows).unwrap();
    let page_size: i64 = connection
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap();
    let root_page: i64 = connection
        .query_row(
            "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .unwrap();
    let page_count: i64 = connection
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    let page = connection
        .query_row(
            "SELECT pageno FROM dbstat
             WHERE name = ?1
               AND pageno > (SELECT rootpage FROM sqlite_master WHERE name = ?1)
             ORDER BY pageno DESC
             LIMIT 1",
            [table],
            |row| row.get(0),
        )
        .unwrap_or(page_count);
    if page <= root_page {
        panic!("parts table has no later page");
    }
    drop(connection);

    let page_size = usize::try_from(page_size).unwrap();
    let page = usize::try_from(page).unwrap();
    let start = (page - 1) * page_size;
    let mut bytes = fs::read(path).unwrap();
    bytes.get_mut(start..start + page_size).unwrap().fill(0xff);
    fs::write(path, bytes).unwrap();

    let connection = Connection::open(path).unwrap();
    let mut statement = connection
        .prepare(&format!("SELECT * FROM {table}"))
        .unwrap();
    let mut rows = statement.query([]).unwrap();
    loop {
        match rows.next() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("parts table did not fail while reading"),
            Err(_) => break,
        }
    }
}

#[test]
fn truncated_databases_return_none() {
    let temp = tempfile::tempdir().unwrap();
    let plex_path = temp.path().join("plex.db");
    plex_database(&plex_path, true, false);
    overwrite_parts_page(
        &plex_path,
        "media_parts",
        "WITH RECURSIVE cnt(x) AS (
             SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 200
         )
         INSERT INTO media_parts (file, media_item_id, size)
         SELECT printf('/media/%d.mkv', x), 10, 100 FROM cnt;",
    );
    assert!(plex(&plex_path).load().is_err());

    let jellyfin_path = temp.path().join("jellyfin.db");
    jellyfin_database(&jellyfin_path, true, false);
    overwrite_parts_page(
        &jellyfin_path,
        "BaseItems",
        "WITH RECURSIVE cnt(x) AS (
             SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 200
         )
         INSERT INTO BaseItems (Id, Type, Path, SeriesId, Size, IsVirtualItem)
         SELECT printf('extra-%d', x),
                'MediaBrowser.Controller.Entities.Movies.Movie',
                printf('/media/extra/%d.mkv', x),
                NULL, 100, 0
         FROM cnt;",
    );
    assert!(jellyfin(&jellyfin_path).load().is_err());
}

#[test]
fn a_named_pipe_in_the_place_of_a_file_does_not_stop_the_reader() {
    for end in ["", "-wal", "-shm", "-journal"] {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("server.db");
        plex_database(&database, true, true);
        let pipe = temp.path().join(format!("server.db{end}"));
        let _ = fs::remove_file(&pipe);
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &pipe,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR,
            0,
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let found = plex(&database).load().is_ok() || plex(&database).fingerprint().is_ok();
            sender.send(found).unwrap();
        });
        let found = receiver.recv_timeout(Duration::from_secs(5));
        assert_eq!(found, Ok(false), "server.db{end}");
    }
}

#[test]
fn a_value_that_is_longer_than_any_path_is_not_read() {
    const LONGEST_PATH_IN_LINUX: usize = 4095;
    let temp = tempfile::tempdir().unwrap();
    let plex_path = temp.path().join("plex.db");
    plex_database(&plex_path, true, false);
    let jellyfin_path = temp.path().join("jellyfin.db");
    jellyfin_database(&jellyfin_path, true, false);
    for (length, is_read) in [
        (LONGEST_PATH_IN_LINUX, true),
        (2 * LONGEST_PATH_IN_LINUX, false),
    ] {
        let film = format!("/{:d>1$}", "/film.mkv", length - 1);
        for (database, change) in [
            (&plex_path, "UPDATE media_parts SET file = ?"),
            (
                &jellyfin_path,
                "UPDATE BaseItems SET Path = ? WHERE Id = 'movie-id'",
            ),
        ] {
            let connection = Connection::open(database).unwrap();
            assert_eq!(connection.execute(change, [&film]).unwrap(), 1);
        }
        for database in [plex(&plex_path), jellyfin(&jellyfin_path)] {
            let found = database.load().unwrap().lookup(&film, 100);
            assert_eq!(found.is_some(), is_read, "{length}");
        }
    }
}

#[test]
fn locked_database_is_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, false);
    let writer = Connection::open(&database).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    assert!(plex(&database).load().is_err());
    drop(writer);
}

/// Turns the first page of a table into a tree in which each page points 400 times to the next one,
/// so that a small file has more rows than anybody can read.
fn make_endless(path: &Path, table: &str) {
    const PAGE: usize = 4096;
    const DEPTH: usize = 12;
    let root: usize = Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
            [table],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        .try_into()
        .unwrap();
    let mut bytes = fs::read(path).unwrap();
    assert_eq!(bytes.len() % PAGE, 0);
    let leaf = bytes[(root - 1) * PAGE..root * PAGE].to_vec();
    let first_new = bytes.len() / PAGE + 1;
    for level in 0..DEPTH {
        let child = u32::try_from(first_new + level).unwrap().to_be_bytes();
        let mut page = vec![0; PAGE];
        page[..8].copy_from_slice(&[5, 0, 0, 1, 144, 0, 0, 0]);
        page[8..12].copy_from_slice(&child);
        for cell in 0..400 {
            let start = 2000 + cell * 5;
            let pointer = u16::try_from(start).unwrap().to_be_bytes();
            page[12 + cell * 2..14 + cell * 2].copy_from_slice(&pointer);
            page[start..start + 4].copy_from_slice(&child);
            page[start + 4] = 1;
        }
        page[5..7].copy_from_slice(&2000_u16.to_be_bytes());
        if level == 0 {
            bytes[(root - 1) * PAGE..root * PAGE].copy_from_slice(&page);
        } else {
            bytes.extend(page);
        }
    }
    bytes.extend(leaf);
    let pages = u32::try_from(bytes.len() / PAGE).unwrap();
    bytes[28..32].copy_from_slice(&pages.to_be_bytes());
    fs::write(path, bytes).unwrap();
}

#[test]
fn a_table_without_end_is_stopped_by_the_time_limit() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, false);
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch("UPDATE metadata_items SET guid = '';")
        .unwrap();
    drop(connection);
    make_endless(&database, "metadata_items");
    let started = Instant::now();
    let database = MediaDatabase {
        timeout: Duration::from_secs(1),
        ..plex(&database)
    };
    assert_eq!(database.load().err(), Some(Unread::TooSlow));
    let elapsed = started.elapsed();
    assert!(elapsed >= database.timeout);
    assert!(elapsed < Duration::from_secs(5));
    assert_eq!(database.fingerprint(), Err(Unread::TooSlow));
    assert!(started.elapsed() < elapsed + Duration::from_millis(500));
}

#[test]
fn a_table_without_end_is_stopped_by_the_number_of_videos() {
    let temp = tempfile::tempdir().unwrap();
    let plex_path = temp.path().join("plex.db");
    plex_database(&plex_path, true, false);
    make_endless(&plex_path, "media_parts");
    let jellyfin_path = temp.path().join("jellyfin.db");
    jellyfin_database(&jellyfin_path, true, false);
    Connection::open(&jellyfin_path)
        .unwrap()
        .execute_batch("CREATE INDEX ids ON BaseItems (Id);")
        .unwrap();
    make_endless(&jellyfin_path, "BaseItems");
    assert_eq!(plex(&plex_path).load().err(), Some(Unread::TooLarge));
    let result = jellyfin(&jellyfin_path).load();
    assert_eq!(result.err(), Some(Unread::TooLarge));
}

#[test]
fn a_reader_that_needs_too_much_memory_ends_alone() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, false);
    Connection::open(&database)
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE cnt(x) AS (SELECT 2 UNION ALL SELECT x + 1 FROM cnt WHERE x < 1000000)
             INSERT INTO metadata_items SELECT x, 1, NULL, 'tmdb://1' FROM cnt;",
        )
        .unwrap();
    assert_eq!(plex(&database).load().err(), Some(Unread::TooLarge));
}

#[test]
fn a_view_in_the_place_of_a_table_is_not_read() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("plex.db");
    plex_database(&database, true, false);
    Connection::open(&database)
        .unwrap()
        .execute_batch(
            "DROP TABLE media_parts;
             CREATE VIEW media_parts AS WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt)
             SELECT x AS file, 10 AS media_item_id, 1 AS size FROM cnt;",
        )
        .unwrap();
    assert_eq!(plex(&database).load().err(), Some(Unread::Broken));
}

#[test]
fn a_generated_column_does_not_keep_the_database_from_being_read() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("jellyfin.db");
    jellyfin_database(&database, true, false);
    let before = jellyfin(&database).fingerprint();
    Connection::open(&database)
        .unwrap()
        .execute_batch("ALTER TABLE BaseItems ADD COLUMN LowerPath TEXT AS (lower(Path)) VIRTUAL;")
        .unwrap();
    let index = jellyfin(&database).load().unwrap();
    assert!(index.lookup("/media/season/episode/movie.mkv", 0).is_some());
    assert_eq!(jellyfin(&database).fingerprint(), before);
}

#[test]
fn numbers_keep_their_zeros_and_two_videos_with_one_name_get_none() {
    let mut index = ProviderIndex::default();
    let ids = |imdb: &str, tmdb: &str, tvdb: &str| ProviderIds {
        imdb: Some(imdb.to_owned()),
        tmdb: Some(tmdb.to_owned()),
        tvdb: Some(tvdb.to_owned()),
    };
    let first = ids("tt00000001", "0000000000", "9999999999");
    let second = ids("tt0000001", "1", "01");
    index.add_video("/a/b/one.mkv", (&first).into(), 5);
    index.add_video("/c/d/one.mkv", (&second).into(), 5);
    assert_eq!(index.lookup("/a/b/one.mkv", 0), Some(first.clone()));
    assert_eq!(index.lookup("/x/b/one.mkv", 5), Some(first));
    assert_eq!(index.lookup("/c/d/one.mkv", 0), Some(second.clone()));
    assert_eq!(index.lookup("/x/y/one.mkv", 5), None);
    index.add_video("/a/b/two.mkv", (&second).into(), 5);
    assert_eq!(index.lookup("/x/y/two.mkv", 5), Some(second.clone()));
    index.add_video("/c/d/two.mkv", (&second).into(), 5);
    assert_eq!(index.lookup("/x/y/two.mkv", 5), None);
}
