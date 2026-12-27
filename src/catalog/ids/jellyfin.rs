use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use super::database::{self, IntegerValue, TextValue};
use super::merge::ProviderIndex;
use super::nfo::{valid_imdb, valid_numeric};
use super::watch::Fingerprint;
use crate::types::ProviderIds;

const PROVIDERS: &str = concat!(
    "SELECT p.ItemId, lower(p.ProviderId), lower(trim(p.ProviderValue)) ",
    "FROM BaseItemProviders p JOIN BaseItems i ON i.Id = p.ItemId ",
    "WHERE i.Type IN ('MediaBrowser.Controller.Entities.Movies.Movie',",
    "'MediaBrowser.Controller.Entities.TV.Episode',",
    "'MediaBrowser.Controller.Entities.TV.Series') ",
    "AND typeof(p.ItemId) = 'text' AND typeof(p.ProviderId) = 'text' ",
    "AND typeof(p.ProviderValue) = 'text' ",
    "AND lower(p.ProviderId) IN ('imdb','tmdb','tvdb') ",
    "AND trim(coalesce(p.ProviderValue,'')) != ''"
);
const BASE_ITEMS_WITH_SIZE: &str = "SELECT Id, Type, Path, SeriesId, COALESCE(Size, 0) FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')";
const BASE_ITEMS_WITHOUT_SIZE: &str = "SELECT Id, Type, Path, SeriesId FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')";

pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let items: &[&str] = &[BASE_ITEMS_WITH_SIZE, BASE_ITEMS_WITHOUT_SIZE];
    database::fingerprint(path, &[&[PROVIDERS], items])
}

pub fn load(path: &Path) -> Option<ProviderIndex> {
    load_with_timeout(path, database::LOAD_TIMEOUT)
}

pub fn load_with_timeout(path: &Path, timeout: Duration) -> Option<ProviderIndex> {
    let connection = database::open_database(path, timeout)?.connection;
    let mut index = ProviderIndex::new();
    let mut providers: HashMap<String, ProviderIds> = HashMap::new();

    {
        let mut statement = connection.prepare(PROVIDERS).ok()?;
        let mut rows = statement.query([]).ok()?;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(_) => return None,
            };
            let item_id = match database::text(row, 0) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let provider_id = match database::text(row, 1) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let provider_value = match database::text(row, 2) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            match provider_id.as_str() {
                "imdb" if valid_imdb(&provider_value) => {
                    providers.entry(item_id).or_default().imdb = Some(provider_value);
                }
                "tmdb" if valid_numeric(&provider_value) => {
                    providers.entry(item_id).or_default().tmdb = Some(provider_value);
                }
                "tvdb" if valid_numeric(&provider_value) => {
                    providers.entry(item_id).or_default().tvdb = Some(provider_value);
                }
                _ => {}
            }
        }
    }

    let mut loaded_with_size = false;
    let mut loaded_parts = false;
    if let Ok(mut statement) = connection.prepare(BASE_ITEMS_WITH_SIZE)
        && let Ok(mut rows) = statement.query([])
    {
        loaded_with_size = true;
        loaded_parts = true;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(_) => return None,
            };
            let id = match database::text(row, 0) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let item_type = match database::text(row, 1) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let file = match database::text(row, 2) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let series_id = match database::text(row, 3) {
                TextValue::Null => None,
                TextValue::Value(value) => Some(value),
                TextValue::Skip => continue,
            };
            let size = match database::integer(row, 4) {
                IntegerValue::Null => None,
                IntegerValue::Value(value) => database::positive_size(value),
                IntegerValue::Skip => continue,
            };
            add_base_item(
                &mut index,
                &providers,
                &id,
                &item_type,
                &file,
                series_id.as_deref(),
                size,
            );
        }
    }
    if !loaded_with_size
        && let Ok(mut statement) = connection.prepare(BASE_ITEMS_WITHOUT_SIZE)
        && let Ok(mut rows) = statement.query([])
    {
        loaded_parts = true;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(_) => return None,
            };
            let id = match database::text(row, 0) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let item_type = match database::text(row, 1) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let file = match database::text(row, 2) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let series_id = match database::text(row, 3) {
                TextValue::Null => None,
                TextValue::Value(value) => Some(value),
                TextValue::Skip => continue,
            };
            add_base_item(
                &mut index,
                &providers,
                &id,
                &item_type,
                &file,
                series_id.as_deref(),
                None,
            );
        }
    }
    if !loaded_parts {
        return None;
    }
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
        let mut statement = connection.prepare(PROVIDERS).unwrap();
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
        let statement = connection.prepare(PROVIDERS).unwrap();
        assert_eq!(statement.column_count(), 3);
    }
}
