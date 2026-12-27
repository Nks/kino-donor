use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use super::database;
use super::merge::ProviderIndex;
use super::nfo::{valid_imdb, valid_numeric};
use super::watch::Fingerprint;
use crate::types::ProviderIds;

const PROVIDERS: &[&str] = &[concat!(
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
const BASE_ITEMS: &[&str] = &[
    "SELECT Id, Type, Path, SeriesId, COALESCE(Size, 0) FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')",
    "SELECT Id, Type, Path, SeriesId, 0 FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')",
];

pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    database::fingerprint(path, &[PROVIDERS, BASE_ITEMS])
}

pub fn load(path: &Path) -> Option<ProviderIndex> {
    load_with_timeout(path, database::LOAD_TIMEOUT)
}

pub fn load_with_timeout(path: &Path, timeout: Duration) -> Option<ProviderIndex> {
    let connection = database::open_database(path, timeout)?.connection;
    let mut index = ProviderIndex::new();
    let mut providers: HashMap<String, ProviderIds> = HashMap::new();

    database::for_each_row(&connection, PROVIDERS, |row| {
        let item_id = database::text(row, 0)??;
        let provider = database::text(row, 1)??;
        let value = database::text(row, 2)??;
        let valid = match provider {
            "imdb" => valid_imdb(value),
            _ => valid_numeric(value),
        };
        if !valid {
            return None;
        }
        let ids = providers.entry(item_id.to_owned()).or_default();
        let number = match provider {
            "imdb" => &mut ids.imdb,
            "tmdb" => &mut ids.tmdb,
            _ => &mut ids.tvdb,
        };
        *number = Some(value.to_owned());
        Some(())
    })?;
    database::for_each_row(&connection, BASE_ITEMS, |row| {
        add_base_item(
            &mut index,
            &providers,
            database::text(row, 0)??,
            database::text(row, 1)??,
            database::text(row, 2)??,
            database::text(row, 3)?,
            u64::try_from(database::integer(row, 4)??).ok(),
        );
        Some(())
    })?;
    Some(index)
}

fn add_base_item(
    index: &mut ProviderIndex,
    providers: &HashMap<String, ProviderIds>,
    id: &str,
    item_type: &str,
    file: &str,
    series_id: Option<&str>,
    size: Option<u64>,
) {
    let ids = if item_type.ends_with(".Episode") {
        match series_id {
            Some(series) if !series.is_empty() => providers.get(series),
            _ => providers.get(id),
        }
    } else {
        providers.get(id)
    };
    let Some(ids) = ids else {
        return;
    };
    if ids.is_empty() {
        return;
    }
    index.add_video(file, ids, size);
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
