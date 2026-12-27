use std::collections::HashMap;
use std::io::Write;

use rusqlite::{Connection, Row};

use super::merge::Numbers;
use super::nfo::parse_guid_ids;
use super::reader::{Done, Query, for_each_row, integer, text, write_video};
use crate::types::ProviderIds;

pub const QUERIES: [Query; 3] = [METADATA_ITEMS, TAGGINGS, MEDIA_PARTS];

const METADATA_ITEMS: Query = &[
    "SELECT id, metadata_type, parent_id, COALESCE(guid, '') FROM metadata_items WHERE metadata_type IN (1, 2, 3, 4) OR metadata_type IS NULL",
];
const TAGGINGS: Query = &[
    "SELECT tg.metadata_item_id, t.tag FROM taggings tg JOIN tags t ON t.id = tg.tag_id WHERE t.tag LIKE 'imdb://%' OR t.tag LIKE 'tmdb://%' OR t.tag LIKE 'tvdb://%'",
    "SELECT NULL, NULL WHERE FALSE",
];
const MEDIA_PARTS: Query = &[
    "SELECT mp.file, COALESCE(mp.size, 0), mi.metadata_item_id FROM media_parts mp JOIN media_items mi ON mi.id = mp.media_item_id JOIN metadata_items md ON md.id = mi.metadata_item_id WHERE mp.file IS NOT NULL AND (md.metadata_type IN (1, 2, 3, 4) OR md.metadata_type IS NULL)",
    "SELECT mp.file, 0, mi.metadata_item_id FROM media_parts mp JOIN media_items mi ON mi.id = mp.media_item_id JOIN metadata_items md ON md.id = mi.metadata_item_id WHERE mp.file IS NOT NULL AND (md.metadata_type IN (1, 2, 3, 4) OR md.metadata_type IS NULL)",
];

pub fn write_videos(database: &Connection, out: &mut dyn Write) -> Done {
    let mut numbers: HashMap<i64, Numbers> = HashMap::new();
    let mut parents: HashMap<i64, i64> = HashMap::new();

    for_each_row(database, METADATA_ITEMS, |row| {
        if let Some((id, parent, guid)) = item(row) {
            if let Some(parent) = parent {
                parents.insert(id, parent);
            }
            if !guid.is_empty() {
                numbers.insert(id, Numbers::from(&guid));
            }
        }
        Ok(())
    })?;
    for_each_row(database, TAGGINGS, |row| {
        if let Some((id, tag)) = tag(row) {
            numbers.entry(id).or_default().overlay(&tag);
        }
        Ok(())
    })?;
    for_each_row(database, MEDIA_PARTS, |row| {
        let Some((path, size, target)) = part(row) else {
            return Ok(());
        };
        let mut current = target;
        for _ in 0..3 {
            let Some(parent) = parents.get(&current) else {
                break;
            };
            current = *parent;
        }
        let found = numbers.get(&current).or_else(|| numbers.get(&target));
        write_video(out, found.copied().unwrap_or_default(), size, path)
    })
}

fn item(row: &Row<'_>) -> Option<(i64, Option<i64>, ProviderIds)> {
    let id = integer(row, 0)??;
    let is_film_or_show = matches!(integer(row, 1)?, Some(1 | 2));
    let parent = integer(row, 2)?.filter(|parent| *parent != 0 && !is_film_or_show);
    Some((id, parent, parse_guid_ids(text(row, 3)??)))
}

fn tag(row: &Row<'_>) -> Option<(i64, ProviderIds)> {
    let id = integer(row, 0)??;
    let tag = parse_guid_ids(text(row, 1)??);
    (!tag.is_empty()).then_some((id, tag))
}

fn part<'r>(row: &'r Row<'_>) -> Option<(&'r str, u64, i64)> {
    let size = integer(row, 1)??.try_into().unwrap_or(0);
    Some((text(row, 0)??, size, integer(row, 2)??))
}
