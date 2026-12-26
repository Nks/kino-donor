use std::collections::HashMap;
use std::path::Path;

use super::database::{self, IntegerValue, TextValue};
use super::merge::ProviderIndex;
use crate::types::ProviderIds;

const PROVIDERS: &str = "SELECT ItemId, ProviderId, ProviderValue, lower(ProviderId), lower(trim(ProviderValue)) FROM BaseItemProviders WHERE lower(ProviderId) IN ('imdb','tmdb','tvdb') AND trim(coalesce(ProviderValue,'')) != ''";
const BASE_ITEMS_WITH_SIZE: &str = "SELECT Id, Type, Path, SeriesId, COALESCE(Size, 0) FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')";
const BASE_ITEMS_WITHOUT_SIZE: &str = "SELECT Id, Type, Path, SeriesId FROM BaseItems WHERE IsVirtualItem=0 AND Path IS NOT NULL AND Type IN ('MediaBrowser.Controller.Entities.Movies.Movie','MediaBrowser.Controller.Entities.TV.Episode')";

pub fn load(path: &Path) -> Option<ProviderIndex> {
    let connection = database::open_database(path)?;
    let mut index = ProviderIndex::new();
    let mut providers: HashMap<String, ProviderIds> = HashMap::new();

    {
        let mut statement = connection.prepare(PROVIDERS).ok()?;
        let mut rows = statement.query([]).ok()?;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) | Err(_) => break,
            };
            let item_id = match database::text(row, 0) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            match database::text(row, 1) {
                TextValue::Value(_) => {}
                _ => continue,
            }
            match database::text(row, 2) {
                TextValue::Value(_) => {}
                _ => continue,
            }
            let provider_id = match database::text(row, 3) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let provider_value = match database::text(row, 4) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let ids = providers.entry(item_id).or_default();
            match provider_id.as_str() {
                "imdb" => ids.imdb = Some(provider_value),
                "tmdb" => ids.tmdb = Some(provider_value),
                "tvdb" => ids.tvdb = Some(provider_value),
                _ => {}
            }
        }
    }

    let mut loaded_with_size = false;
    if let Ok(mut statement) = connection.prepare(BASE_ITEMS_WITH_SIZE) {
        if let Ok(mut rows) = statement.query([]) {
            loaded_with_size = true;
            loop {
                let row = match rows.next() {
                    Ok(Some(row)) => row,
                    Ok(None) | Err(_) => break,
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
    }
    if !loaded_with_size {
        if let Ok(mut statement) = connection.prepare(BASE_ITEMS_WITHOUT_SIZE) {
            if let Ok(mut rows) = statement.query([]) {
                loop {
                    let row = match rows.next() {
                        Ok(Some(row)) => row,
                        Ok(None) | Err(_) => break,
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
        }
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
