use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use super::database::{self, IntegerValue, TextValue};
use super::merge::ProviderIndex;
use super::nfo::parse_guid_ids;
use super::watch::Fingerprint;
use crate::types::ProviderIds;

const METADATA_ITEMS: &str = "SELECT id, metadata_type, parent_id, COALESCE(guid, '') FROM metadata_items WHERE metadata_type IN (1, 2, 3, 4) OR metadata_type IS NULL";
const TAGGINGS: &str = "SELECT tg.metadata_item_id, t.tag FROM taggings tg JOIN tags t ON t.id = tg.tag_id WHERE t.tag LIKE 'imdb://%' OR t.tag LIKE 'tmdb://%' OR t.tag LIKE 'tvdb://%'";
const MEDIA_PARTS_WITH_SIZE: &str = "SELECT mp.file, COALESCE(mp.size, 0), mi.metadata_item_id FROM media_parts mp JOIN media_items mi ON mi.id = mp.media_item_id JOIN metadata_items md ON md.id = mi.metadata_item_id WHERE mp.file IS NOT NULL AND (md.metadata_type IN (1, 2, 3, 4) OR md.metadata_type IS NULL)";
const MEDIA_PARTS_WITHOUT_SIZE: &str = "SELECT mp.file, mi.metadata_item_id FROM media_parts mp JOIN media_items mi ON mi.id = mp.media_item_id JOIN metadata_items md ON md.id = mi.metadata_item_id WHERE mp.file IS NOT NULL AND (md.metadata_type IN (1, 2, 3, 4) OR md.metadata_type IS NULL)";

pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let parts: &[&str] = &[MEDIA_PARTS_WITH_SIZE, MEDIA_PARTS_WITHOUT_SIZE];
    database::fingerprint(path, &[&[METADATA_ITEMS], &[TAGGINGS], parts])
}

pub fn load(path: &Path) -> Option<ProviderIndex> {
    load_with_timeout(path, database::LOAD_TIMEOUT)
}

pub fn load_with_timeout(path: &Path, timeout: Duration) -> Option<ProviderIndex> {
    let connection = database::open_database(path, timeout)?.connection;
    let mut index = ProviderIndex::new();
    let mut item_guids: HashMap<i64, ProviderIds> = HashMap::new();
    let mut parent_map: HashMap<i64, i64> = HashMap::new();
    let mut mtype_map: HashMap<i64, i64> = HashMap::new();

    {
        let mut statement = connection.prepare(METADATA_ITEMS).ok()?;
        let mut rows = statement.query([]).ok()?;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(_) => return None,
            };
            let id = match database::integer(row, 0) {
                IntegerValue::Value(value) => value,
                _ => continue,
            };
            let metadata_type = match database::integer(row, 1) {
                IntegerValue::Null => 0,
                IntegerValue::Value(value) => value,
                IntegerValue::Skip => continue,
            };
            let parent = match database::integer(row, 2) {
                IntegerValue::Null => None,
                IntegerValue::Value(value) => Some(value),
                IntegerValue::Skip => continue,
            };
            let guid = match database::text(row, 3) {
                TextValue::Null => String::new(),
                TextValue::Value(value) => value,
                TextValue::Skip => continue,
            };
            mtype_map.insert(id, metadata_type);
            if let Some(parent) = parent.filter(|value| *value != 0) {
                parent_map.insert(id, parent);
            }
            let parsed = parse_guid_ids(&guid);
            if !parsed.is_empty() {
                item_guids.insert(id, parsed);
            }
        }
    }

    if let Ok(mut statement) = connection.prepare(TAGGINGS)
        && let Ok(mut rows) = statement.query([])
    {
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(_) => return None,
            };
            let id = match database::integer(row, 0) {
                IntegerValue::Value(value) => value,
                _ => continue,
            };
            let tag = match database::text(row, 1) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let parsed = parse_guid_ids(&tag);
            if parsed.is_empty() {
                continue;
            }
            overlay(item_guids.entry(id).or_default(), parsed);
        }
    }

    let mut loaded_with_size = false;
    let mut loaded_parts = false;
    if let Ok(mut statement) = connection.prepare(MEDIA_PARTS_WITH_SIZE)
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
            let file = match database::text(row, 0) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let size = match database::integer(row, 1) {
                IntegerValue::Null => None,
                IntegerValue::Value(value) => database::positive_size(value),
                IntegerValue::Skip => continue,
            };
            let target = match database::integer(row, 2) {
                IntegerValue::Value(value) => value,
                _ => continue,
            };
            add_media_part(
                &mut index,
                &item_guids,
                &parent_map,
                &mtype_map,
                &file,
                size,
                target,
            );
        }
    }
    if !loaded_with_size
        && let Ok(mut statement) = connection.prepare(MEDIA_PARTS_WITHOUT_SIZE)
        && let Ok(mut rows) = statement.query([])
    {
        loaded_parts = true;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(_) => return None,
            };
            let file = match database::text(row, 0) {
                TextValue::Value(value) => value,
                _ => continue,
            };
            let target = match database::integer(row, 1) {
                IntegerValue::Value(value) => value,
                _ => continue,
            };
            add_media_part(
                &mut index,
                &item_guids,
                &parent_map,
                &mtype_map,
                &file,
                None,
                target,
            );
        }
    }
    if !loaded_parts {
        return None;
    }
    Some(index)
}

fn add_media_part(
    index: &mut ProviderIndex,
    item_guids: &HashMap<i64, ProviderIds>,
    parent_map: &HashMap<i64, i64>,
    mtype_map: &HashMap<i64, i64>,
    file: &str,
    size: Option<u64>,
    target: i64,
) {
    let mut current = target;
    for _ in 0..3 {
        match mtype_map.get(&current).copied() {
            Some(1) | Some(2) => break,
            _ => {}
        }
        let Some(next) = parent_map.get(&current).copied() else {
            break;
        };
        if next == 0 {
            break;
        }
        current = next;
    }
    let ids = item_guids.get(&current).or_else(|| item_guids.get(&target));
    let Some(ids) = ids else {
        return;
    };
    index.add_video(file, ids, size);
}

fn overlay(target: &mut ProviderIds, source: ProviderIds) {
    if source.imdb.is_some() {
        target.imdb = source.imdb;
    }
    if source.tmdb.is_some() {
        target.tmdb = source.tmdb;
    }
    if source.tvdb.is_some() {
        target.tvdb = source.tvdb;
    }
}
