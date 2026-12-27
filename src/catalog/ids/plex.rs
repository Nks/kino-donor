use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use super::database;
use super::merge::ProviderIndex;
use super::nfo::parse_guid_ids;
use super::watch::Fingerprint;
use crate::types::ProviderIds;

const METADATA_ITEMS: &[&str] = &[
    "SELECT id, metadata_type, parent_id, COALESCE(guid, '') FROM metadata_items WHERE metadata_type IN (1, 2, 3, 4) OR metadata_type IS NULL",
];
const TAGGINGS: &[&str] = &[
    "SELECT tg.metadata_item_id, t.tag FROM taggings tg JOIN tags t ON t.id = tg.tag_id WHERE t.tag LIKE 'imdb://%' OR t.tag LIKE 'tmdb://%' OR t.tag LIKE 'tvdb://%'",
    "SELECT NULL, NULL WHERE FALSE",
];
const MEDIA_PARTS: &[&str] = &[
    "SELECT mp.file, COALESCE(mp.size, 0), mi.metadata_item_id FROM media_parts mp JOIN media_items mi ON mi.id = mp.media_item_id JOIN metadata_items md ON md.id = mi.metadata_item_id WHERE mp.file IS NOT NULL AND (md.metadata_type IN (1, 2, 3, 4) OR md.metadata_type IS NULL)",
    "SELECT mp.file, 0, mi.metadata_item_id FROM media_parts mp JOIN media_items mi ON mi.id = mp.media_item_id JOIN metadata_items md ON md.id = mi.metadata_item_id WHERE mp.file IS NOT NULL AND (md.metadata_type IN (1, 2, 3, 4) OR md.metadata_type IS NULL)",
];

pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    database::fingerprint(path, &[METADATA_ITEMS, TAGGINGS, MEDIA_PARTS])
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

    database::for_each_row(&connection, METADATA_ITEMS, |row| {
        let id = database::integer(row, 0)??;
        let metadata_type = database::integer(row, 1)?.unwrap_or(0);
        let parent = database::integer(row, 2)?.unwrap_or(0);
        let guid = parse_guid_ids(database::text(row, 3)??);
        mtype_map.insert(id, metadata_type);
        if parent != 0 {
            parent_map.insert(id, parent);
        }
        if !guid.is_empty() {
            item_guids.insert(id, guid);
        }
        Some(())
    })?;
    database::for_each_row(&connection, TAGGINGS, |row| {
        let id = database::integer(row, 0)??;
        let tag = parse_guid_ids(database::text(row, 1)??);
        if !tag.is_empty() {
            overlay(item_guids.entry(id).or_default(), tag);
        }
        Some(())
    })?;
    database::for_each_row(&connection, MEDIA_PARTS, |row| {
        let file = database::text(row, 0)??;
        let size = database::integer(row, 1)??;
        let target = database::integer(row, 2)??;
        add_media_part(
            &mut index,
            &item_guids,
            &parent_map,
            &mtype_map,
            file,
            u64::try_from(size).ok(),
            target,
        );
        Some(())
    })?;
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
