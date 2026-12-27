use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::database::{self, Database};
use super::merge::{ENTRY_BYTES, IDS_BYTES, ProviderIndex};
use super::nfo::parse_guid_ids;
use super::watch::{Fingerprint, Unread};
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

const TABLES: &[&str] = &[
    "metadata_items",
    "taggings",
    "tags",
    "media_items",
    "media_parts",
];

pub fn fingerprint(path: &Path) -> Result<Fingerprint, Unread> {
    database::fingerprint(path, TABLES, &[METADATA_ITEMS, TAGGINGS, MEDIA_PARTS])
}

pub fn load(path: &Path) -> Option<ProviderIndex> {
    load_with_timeout(path, database::LOAD_TIMEOUT)
}

pub fn load_with_timeout(path: &Path, timeout: Duration) -> Option<ProviderIndex> {
    database::load(path, timeout, TABLES, collect)
}

fn collect(database: &mut Database) -> Result<ProviderIndex, Unread> {
    let mut index = ProviderIndex::new();
    let mut item_guids: HashMap<i64, Arc<ProviderIds>> = HashMap::new();
    let mut parent_map: HashMap<i64, i64> = HashMap::new();

    database.for_each_row(METADATA_ITEMS, |row| {
        let id = database::integer(row, 0)??;
        let is_film_or_show = matches!(database::integer(row, 1)?, Some(1 | 2));
        let parent = database::integer(row, 2)?.unwrap_or(0);
        let guid = parse_guid_ids(database::text(row, 3)??);
        let mut kept = 0;
        if parent != 0 && !is_film_or_show {
            parent_map.insert(id, parent);
            kept += ENTRY_BYTES;
        }
        if !guid.is_empty() {
            item_guids.insert(id, Arc::new(guid));
            kept += IDS_BYTES;
        }
        Some(kept)
    })?;
    database.for_each_row(TAGGINGS, |row| {
        let id = database::integer(row, 0)??;
        let tag = parse_guid_ids(database::text(row, 1)??);
        if tag.is_empty() {
            return None;
        }
        let known = item_guids.contains_key(&id);
        overlay(Arc::make_mut(item_guids.entry(id).or_default()), tag);
        (!known).then_some(IDS_BYTES)
    })?;
    database.for_each_row(MEDIA_PARTS, |row| {
        let file = database::text(row, 0)??;
        let size = u64::try_from(database::integer(row, 1)??).ok();
        let target = database::integer(row, 2)??;
        let mut current = target;
        for _ in 0..3 {
            let Some(parent) = parent_map.get(&current) else {
                break;
            };
            current = *parent;
        }
        let ids = item_guids
            .get(&current)
            .or_else(|| item_guids.get(&target))?;
        Some(index.add_video(file, ids, size))
    })?;
    Ok(index)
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
