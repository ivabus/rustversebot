use crate::types::{EndgameType, SeasonMeta};
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use std::collections::HashMap;

/// The shared season calendar follows the Europe game server year-round.
pub const EUROPE_SERVER: FixedOffset = FixedOffset::east_opt(3600).unwrap();
pub const MOSCOW: FixedOffset = FixedOffset::east_opt(3 * 3600).unwrap();
pub const WALL_TIME: &str = "%Y-%m-%d %H:%M:%S";

pub fn parse_server_time(value: &str, zone: FixedOffset) -> Option<DateTime<Utc>> {
    let local = NaiveDateTime::parse_from_str(value, WALL_TIME).ok()?;
    Some(zone.from_local_datetime(&local).single()?.to_utc())
}

pub fn parse_europe_time(value: &str) -> Option<DateTime<Utc>> {
    parse_server_time(value, EUROPE_SERVER)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeasonPosition {
    Previous,
    Current,
    Next,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSeason {
    pub id: u64,
    pub sequence_id: u64,
    pub is_preview: bool,
    pub starts_at: DateTime<Utc>,
    pub ends_at: Option<DateTime<Utc>>,
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

pub fn indexed_season(
    id: &str,
    meta: &SeasonMeta,
    endgame_type: EndgameType,
    sort: u32,
) -> Option<IndexedSeason> {
    if !(id.len() == 5 || id.len() == 6)
        || !id.bytes().all(|b| b.is_ascii_digit())
        || meta.sort != sort
    {
        return None;
    }
    let id = id.parse::<u64>().ok()?;
    if EndgameType::from_id(id) != Some(endgame_type) {
        return None;
    }
    let live_begin = non_empty(meta.live_begin.as_deref());
    let (begin, end) = match live_begin {
        Some(start) => (start, non_empty(meta.live_end.as_deref())),
        None => (
            non_empty(meta.begin.as_deref())?,
            non_empty(meta.end.as_deref()),
        ),
    };
    let sequence_id = if id >= 100_000 { id / 10 } else { id };
    Some(IndexedSeason {
        id,
        sequence_id,
        is_preview: id != sequence_id && live_begin.is_none(),
        starts_at: parse_europe_time(begin)?,
        ends_at: end.and_then(parse_europe_time),
    })
}

pub fn select_indexed_season(
    seasons: &HashMap<String, SeasonMeta>,
    endgame_type: EndgameType,
    sort: u32,
    position: SeasonPosition,
    now: DateTime<Utc>,
) -> Option<IndexedSeason> {
    let entries: Vec<_> = seasons
        .iter()
        .filter_map(|(id, meta)| indexed_season(id, meta, endgame_type, sort))
        .collect();
    let current = current_live_season(&entries, now)?;
    let selected = match position {
        SeasonPosition::Current => Some(current),
        SeasonPosition::Previous => entries
            .iter()
            .filter(|s| !s.is_preview && s.starts_at < current.starts_at)
            .max_by_key(|s| (s.starts_at, s.id == s.sequence_id, s.id)),
        SeasonPosition::Next => {
            let next_live = entries
                .iter()
                .filter(|s| !s.is_preview && s.starts_at > current.starts_at)
                .min_by_key(|s| (s.starts_at, s.id != s.sequence_id, s.id));
            let preview = entries
                .iter()
                .filter(|s| s.is_preview && s.sequence_id == current.sequence_id + 1)
                .min_by_key(|s| s.id);
            match next_live {
                Some(live) if live.sequence_id == current.sequence_id + 1 => Some(live),
                _ => preview.or(next_live),
            }
        }
    };
    selected.cloned()
}

pub fn current_live_season(
    entries: &[IndexedSeason],
    now: DateTime<Utc>,
) -> Option<&IndexedSeason> {
    let latest_started = entries
        .iter()
        .filter(|s| !s.is_preview && s.starts_at <= now)
        .max_by_key(|s| (s.starts_at, s.id == s.sequence_id, s.id))?;
    latest_started
        .ends_at
        .is_none_or(|end| now.timestamp() <= end.timestamp())
        .then_some(latest_started)
}

pub fn endgame_index_sort(endgame_type: EndgameType) -> u32 {
    match endgame_type {
        EndgameType::ShiyuDefence => 1,
        EndgameType::DeadlyAssault => 9,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn open_ended_season_does_not_resurrect_after_a_newer_season_ends() {
        let seasons = HashMap::from([
            (
                "690421".to_owned(),
                SeasonMeta {
                    sort: 9,
                    en: String::new(),
                    ko: String::new(),
                    zh: String::new(),
                    ja: String::new(),
                    begin: Some("2026-06-10 04:00:00".into()),
                    end: None,
                    live_begin: Some("2026-07-15 04:00:00".into()),
                    live_end: None,
                },
            ),
            (
                "690431".to_owned(),
                SeasonMeta {
                    sort: 9,
                    en: String::new(),
                    ko: String::new(),
                    zh: String::new(),
                    ja: String::new(),
                    begin: None,
                    end: None,
                    live_begin: Some("2026-07-29 04:00:00".into()),
                    live_end: Some("2026-08-12 03:59:59".into()),
                },
            ),
        ]);
        let during_first = Utc.with_ymd_and_hms(2026, 7, 20, 0, 0, 0).unwrap();
        assert_eq!(
            select_indexed_season(
                &seasons,
                EndgameType::DeadlyAssault,
                9,
                SeasonPosition::Current,
                during_first,
            )
            .unwrap()
            .id,
            690421
        );
        let after_second = Utc.with_ymd_and_hms(2026, 8, 13, 0, 0, 0).unwrap();
        assert!(
            select_indexed_season(
                &seasons,
                EndgameType::DeadlyAssault,
                9,
                SeasonPosition::Current,
                after_second,
            )
            .is_none()
        );
    }
}
