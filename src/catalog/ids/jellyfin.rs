use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::Write;

use rusqlite::{Connection, Row};

use super::merge::Numbers;
use super::reader::{Done, Query, for_each_row, integer, text, write_video};
use crate::types::ProviderIds;

pub const QUERIES: [Query; 2] = [PROVIDERS, BASE_ITEMS];

const PROVIDERS: Query = &[concat!(
    "SELECT p.ItemId, lower(p.ProviderId), lower(trim(p.ProviderValue)) ",
    "FROM BaseItemProviders p JOIN BaseItems i ON i.Id = p.ItemId ",
    "WHERE i.Type IN ('MediaBrowser.Controller.Entities.Movies.Movie',",
    "'MediaBrowser.Controller.Entities.TV.Episode',",
    "'MediaBrowser.Controller.Entities.TV.Series') ",
    "AND typeof(p.ItemId) = 'text' AND typeof(p.ProviderId) = 'text' ",
    "AND typeof(p.ProviderValue) = 'text' ",
    "AND lower(p.ProviderId) IN ('imdb','tmdb','tvdb') ",
    "AND trim(coalesce(p.ProviderValue,'')) != ''"
)];
const BASE_ITEMS: Query = &[
    "SELECT Id, Type, Path, SeriesId, COALESCE(Size, 0) FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')",
    "SELECT Id, Type, Path, SeriesId, 0 FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')",
];

pub fn write_videos(database: &Connection, out: &mut dyn Write) -> Done {
    let hasher = RandomState::new();
    let mut numbers: HashMap<u64, Numbers> = HashMap::new();

    for_each_row(database, PROVIDERS, |row| {
        if let Some((item, number)) = provider(row) {
            let item = numbers.entry(hasher.hash_one(item)).or_default();
            item.overlay(&number);
        }
        Ok(())
    })?;
    for_each_row(database, BASE_ITEMS, |row| {
        let Some((owner, path, size)) = video(row) else {
            return Ok(());
        };
        let found = numbers.get(&hasher.hash_one(owner));
        write_video(out, found.copied().unwrap_or_default(), size, path)
    })
}

fn provider<'r>(row: &'r Row<'_>) -> Option<(&'r str, ProviderIds)> {
    let mut number = ProviderIds::default();
    let field = match text(row, 1)?? {
        "imdb" => &mut number.imdb,
        "tmdb" => &mut number.tmdb,
        _ => &mut number.tvdb,
    };
    *field = Some(text(row, 2)??.to_owned());
    Some((text(row, 0)??, number))
}

fn video<'r>(row: &'r Row<'_>) -> Option<(&'r str, &'r str, u64)> {
    let id = text(row, 0)??;
    let is_episode = text(row, 1)??.ends_with(".Episode");
    let series = text(row, 3)?.filter(|series| is_episode && !series.is_empty());
    let size = integer(row, 4)??.try_into().unwrap_or(0);
    Some((series.unwrap_or(id), text(row, 2)??, size))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )]

    use rusqlite::Connection;

    use super::PROVIDERS;

    fn provider_connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE BaseItems (Id TEXT, Type TEXT);
                 CREATE TABLE BaseItemProviders (ItemId, ProviderId, ProviderValue);
                 INSERT INTO BaseItems VALUES
                   ('movie-id', 'MediaBrowser.Controller.Entities.Movies.Movie'),
                   ('episode-id', 'MediaBrowser.Controller.Entities.TV.Episode'),
                   ('series-id', 'MediaBrowser.Controller.Entities.TV.Series'),
                   ('season-id', 'MediaBrowser.Controller.Entities.TV.Season'),
                   ('person-id', 'MediaBrowser.Controller.Entities.Person.Person'),
                   ('numeric-id', 'MediaBrowser.Controller.Entities.Movies.Movie'),
                   ('numeric-provider-id', 'MediaBrowser.Controller.Entities.Movies.Movie');
                 INSERT INTO BaseItemProviders VALUES
                   ('movie-id', 'IMDb', 'tt1234567'),
                   ('episode-id', 'TVDB', '456'),
                   ('series-id', 'TMDB', '123'),
                   ('season-id', 'IMDb', 'tt7654321'),
                   ('person-id', 'IMDb', 'tt7654321'),
                   ('numeric-id', 'IMDb', 123),
                   ('numeric-provider-id', 123, '123');",
            )
            .unwrap();
        connection
    }

    #[test]
    fn providers_are_limited_to_movies_episodes_and_series() {
        let connection = provider_connection();
        let mut statement = connection.prepare(PROVIDERS[0]).unwrap();
        let mut rows = statement.query([]).unwrap();
        let mut ids = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            ids.push(row.get::<_, String>(0).unwrap());
        }
        ids.sort();
        assert_eq!(ids.join(","), "episode-id,movie-id,series-id");
    }

    #[test]
    fn providers_select_only_used_columns() {
        let connection = provider_connection();
        let statement = connection.prepare(PROVIDERS[0]).unwrap();
        assert_eq!(statement.column_count(), 3);
    }
}
