use crate::{
    BotState, bot_templates::BotTemplateSender, season_time::moscow_time,
    telegram_trace::TraceRequest,
};
use chrono::{DateTime, Utc};
use nanoka::calendar::{
    IndexedSeason, SeasonPosition, current_live_season, endgame_index_sort, indexed_season,
    select_indexed_season,
};
use nanoka::types::{EndgameType, SeasonMeta};
use rustverse_images::season_dates;
use std::collections::HashMap;
use teloxide::{
    prelude::*,
    types::{InlineKeyboardButton, InlineKeyboardMarkup, InputFile, ThreadId},
};

fn endgame_display_name(endgame_type: EndgameType) -> &'static str {
    match endgame_type {
        EndgameType::DeadlyAssault => "Deadly Assault",
        EndgameType::ShiyuDefence => "Shiyu Defense",
    }
}

fn position_labels(position: SeasonPosition) -> (&'static str, &'static str) {
    match position {
        SeasonPosition::Previous => ("previous", "Предыдущий сезон"),
        SeasonPosition::Current => ("current", "Текущий сезон"),
        SeasonPosition::Next => ("next", "Следующий сезон"),
    }
}

async fn endgame_season_index(
    endgame_type: EndgameType,
    state: &BotState,
) -> anyhow::Result<HashMap<String, SeasonMeta>> {
    Ok(state.nanoka.get_seasons_by_type(endgame_type).await?)
}

async fn available_endgame_seasons(
    endgame_type: EndgameType,
    state: &BotState,
) -> anyhow::Result<Vec<IndexedSeason>> {
    let seasons = endgame_season_index(endgame_type, state).await?;
    Ok(endgame_picker_seasons(&seasons, endgame_type, Utc::now()))
}

fn endgame_picker_seasons(
    seasons: &HashMap<String, SeasonMeta>,
    endgame_type: EndgameType,
    now: DateTime<Utc>,
) -> Vec<IndexedSeason> {
    let mut available = seasons
        .iter()
        .filter_map(|(id, meta)| {
            indexed_season(id, meta, endgame_type, endgame_index_sort(endgame_type))
        })
        .collect::<Vec<_>>();
    // Nanoka keeps six-digit IDs for consecutive live Deadly Assault seasons.
    // Only an official live period distinguishes them from beta previews.
    let Some((current_id, current_sequence)) =
        current_live_season(&available, now).map(|season| (season.id, season.sequence_id))
    else {
        return Vec::new();
    };
    available.retain(|season| season.id == current_id || season.sequence_id > current_sequence);
    available.sort_by_key(|season| (season.sequence_id, season.id));
    available
}

async fn find_endgame_season(
    endgame_type: EndgameType,
    id: u64,
    state: &BotState,
) -> anyhow::Result<Option<IndexedSeason>> {
    Ok(available_endgame_seasons(endgame_type, state)
        .await?
        .into_iter()
        .find(|season| season.id == id))
}

fn endgame_status(is_current: bool, season: &IndexedSeason) -> &'static str {
    if is_current {
        "live"
    } else if season.is_preview {
        "test"
    } else {
        "upcoming"
    }
}

async fn endgame_season_keyboard(
    endgame_type: EndgameType,
    state: &BotState,
) -> anyhow::Result<InlineKeyboardMarkup> {
    let seasons = available_endgame_seasons(endgame_type, state).await?;
    let current_id = seasons.first().map(|season| season.id);
    let rows: Vec<_> = seasons
        .into_iter()
        .map(|season| {
            vec![InlineKeyboardButton::callback(
                format!(
                    "{} · {} · {}",
                    season.id,
                    season_dates(&season).0,
                    endgame_status(current_id == Some(season.id), &season)
                ),
                format!(
                    "endgame:season:{}:{}",
                    endgame_callback_kind(endgame_type),
                    season.id
                ),
            )]
        })
        .collect();
    Ok(InlineKeyboardMarkup::new(rows))
}

pub(super) async fn cmd_endgame(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<ThreadId>,
    id: &str,
    state: &BotState,
) -> anyhow::Result<()> {
    let id = id.trim().parse::<u64>().ok();
    let endgame_type = id.and_then(EndgameType::from_id);
    let Some((id, endgame_type)) = id.zip(endgame_type) else {
        BotTemplateSender::new(bot, &state.templates)
            .send_to_thread(chat_id, thread, "endgame_unavailable", &())
            .await?;
        return Ok(());
    };
    let Some(season) = find_endgame_season(endgame_type, id, state).await? else {
        BotTemplateSender::new(bot, &state.templates)
            .send_to_thread(chat_id, thread, "endgame_unavailable", &())
            .await?;
        return Ok(());
    };
    send_endgame_info(bot, chat_id, thread, endgame_type, &season, None, state).await
}

async fn send_endgame_info(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<ThreadId>,
    endgame_type: EndgameType,
    season: &IndexedSeason,
    position: Option<&str>,
    state: &BotState,
) -> anyhow::Result<()> {
    let (begin, end) = season_dates(season);
    let cards = render_season(&state.nanoka, endgame_type, season.id, &begin, &end).await?;
    let caption = state.templates.render(
        "endgame_season",
        &serde_json::json!({
            "endgame": endgame_display_name(endgame_type),
            "position": position,
            "season_id": season.id,
            "begin": begin,
        }),
    )?;
    BotTemplateSender::new(bot, &state.templates)
        .send_season_cards_to_thread(chat_id, thread, &cards, Some(&caption))
        .await
}

pub(crate) async fn render_season(
    client: &nanoka::NanokaClient,
    endgame_type: EndgameType,
    id: u64,
    begin: &str,
    end: &str,
) -> anyhow::Result<Vec<InputFile>> {
    let cards = match endgame_type {
        EndgameType::DeadlyAssault => {
            let detail = client.get_boss_detail_resolved(id, None).await?;
            rustverse_images::deadly_info(&detail, begin, end).await?
        }
        EndgameType::ShiyuDefence => {
            let detail = client.get_detail_resolved(id).await?;
            let nanoka::types::AnySeasonDetail::Shiyu(mut detail) = detail else {
                anyhow::bail!("Nanoka returned a non-Shiyu detail for season {id}");
            };
            detail.begin_time = Some(begin.into());
            detail.end_time = Some(end.into());
            rustverse_images::shiyu_info(&detail).await?
        }
    };
    Ok(cards.into_iter().map(InputFile::memory).collect())
}

fn next_endgame_season(
    deadly_index: &HashMap<String, SeasonMeta>,
    shiyu_index: &HashMap<String, SeasonMeta>,
    now: DateTime<Utc>,
) -> Option<(EndgameType, IndexedSeason)> {
    [
        (EndgameType::DeadlyAssault, deadly_index),
        (EndgameType::ShiyuDefence, shiyu_index),
    ]
    .into_iter()
    .filter_map(|(endgame_type, index)| {
        let sort = endgame_index_sort(endgame_type);
        let current =
            select_indexed_season(index, endgame_type, sort, SeasonPosition::Current, now)?;
        let next = select_indexed_season(index, endgame_type, sort, SeasonPosition::Next, now)?;
        let expected_start = if next.is_preview {
            current.ends_at.map(|end| {
                if end.timestamp().rem_euclid(60) == 59 {
                    end + chrono::Duration::seconds(1)
                } else {
                    end
                }
            })
        } else {
            Some(next.starts_at)
        };
        Some((endgame_type, next, expected_start))
    })
    .min_by_key(|(endgame_type, next, expected_start)| {
        (
            expected_start.is_none(),
            *expected_start,
            next.is_preview,
            matches!(endgame_type, EndgameType::ShiyuDefence),
        )
    })
    .map(|(endgame_type, next, _)| (endgame_type, next))
}

pub(super) async fn cmd_next_endgame(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<ThreadId>,
    state: &BotState,
) -> anyhow::Result<()> {
    let (deadly_index, shiyu_index) =
        tokio::try_join!(state.nanoka.get_boss_seasons(), state.nanoka.get_seasons())?;
    let Some((endgame_type, season)) = next_endgame_season(&deadly_index, &shiyu_index, Utc::now())
    else {
        BotTemplateSender::new(bot, &state.templates)
            .send_to_thread(chat_id, thread, "endgame_next_unavailable", &())
            .await?;
        return Ok(());
    };
    send_endgame_info(
        bot,
        chat_id,
        thread,
        endgame_type,
        &season,
        Some(position_labels(SeasonPosition::Next).1),
        state,
    )
    .await
}

pub(super) async fn cmd_endgame_pair(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<ThreadId>,
    position: SeasonPosition,
    state: &BotState,
) -> anyhow::Result<()> {
    let (command, caption) = position_labels(position);
    let (deadly_index, shiyu_index) =
        tokio::try_join!(state.nanoka.get_boss_seasons(), state.nanoka.get_seasons())?;
    let now = Utc::now();
    let deadly = select_indexed_season(&deadly_index, EndgameType::DeadlyAssault, 9, position, now);
    let shiyu = select_indexed_season(&shiyu_index, EndgameType::ShiyuDefence, 1, position, now);
    let (Some(deadly), Some(shiyu)) = (deadly, shiyu) else {
        BotTemplateSender::new(bot, &state.templates)
            .send_to_thread(
                chat_id,
                thread,
                "endgame_pair_unavailable",
                &serde_json::json!({ "command": command }),
            )
            .await?;
        return Ok(());
    };

    let (deadly_begin, deadly_end) = season_dates(&deadly);
    let (shiyu_begin, shiyu_end) = season_dates(&shiyu);
    let (mut cards, shiyu_cards) = tokio::try_join!(
        render_season(
            &state.nanoka,
            EndgameType::DeadlyAssault,
            deadly.id,
            &deadly_begin,
            &deadly_end
        ),
        render_season(
            &state.nanoka,
            EndgameType::ShiyuDefence,
            shiyu.id,
            &shiyu_begin,
            &shiyu_end
        ),
    )?;
    cards.extend(shiyu_cards);

    let caption = state.templates.render(
        "endgame_pair",
        &serde_json::json!({
            "position": caption, "deadly": deadly_begin, "shiyu": shiyu_begin
        }),
    )?;
    BotTemplateSender::new(bot, &state.templates)
        .send_season_cards_to_thread(chat_id, thread, &cards, Some(&caption))
        .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndgameCallback {
    Mode(EndgameType),
    Season { endgame_type: EndgameType, id: u64 },
}

fn endgame_callback_kind(endgame_type: EndgameType) -> &'static str {
    match endgame_type {
        EndgameType::ShiyuDefence => "sd",
        EndgameType::DeadlyAssault => "da",
    }
}

fn endgame_type_from_callback_kind(kind: &str) -> Option<EndgameType> {
    match kind {
        "sd" => Some(EndgameType::ShiyuDefence),
        "da" => Some(EndgameType::DeadlyAssault),
        _ => None,
    }
}

pub(super) fn parse_endgame_callback(data: &str) -> Option<EndgameCallback> {
    let mut parts = data.split(':');
    if parts.next()? != "endgame" {
        return None;
    }
    let action = parts.next()?;
    let kind = parts.next()?;
    let endgame_type = endgame_type_from_callback_kind(kind)?;
    match (action, parts.next(), parts.next()) {
        ("mode", None, None) => Some(EndgameCallback::Mode(endgame_type)),
        ("season", Some(id), None) => {
            if !(5..=6).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let id = id.parse().ok()?;
            (EndgameType::from_id(id) == Some(endgame_type))
                .then_some(EndgameCallback::Season { endgame_type, id })
        }
        _ => None,
    }
}

pub(super) async fn handle_endgame_callback(
    bot: &Bot,
    query: CallbackQuery,
    callback: EndgameCallback,
    state: &BotState,
) -> anyhow::Result<()> {
    let Some(message) = query.message.as_ref() else {
        bot.answer_callback_query(query.id).traced().await?;
        return Ok(());
    };
    let chat_id = message.chat().id;
    let thread = message.regular_message().and_then(crate::agent::topic);
    match callback {
        EndgameCallback::Mode(endgame_type) => {
            bot.answer_callback_query(query.id).traced().await?;
            let keyboard = endgame_season_keyboard(endgame_type, state).await?;
            let rendered = state.templates.render(
                "endgame_choose_season",
                &serde_json::json!({ "endgame": endgame_display_name(endgame_type) }),
            )?;
            let parse_mode = rendered
                .parse_mode()
                .ok_or_else(|| anyhow::anyhow!("endgame season template must use HTML"))?;
            bot.edit_message_text(chat_id, message.id(), rendered.text)
                .parse_mode(parse_mode)
                .reply_markup(keyboard)
                .traced()
                .await?;
        }
        EndgameCallback::Season { endgame_type, id } => {
            let Some(season) = find_endgame_season(endgame_type, id, state).await? else {
                bot.answer_callback_query(query.id)
                    .text("Этот сезон больше недоступен")
                    .show_alert(true)
                    .traced()
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(query.id).traced().await?;
            send_endgame_info(bot, chat_id, thread, endgame_type, &season, None, state).await?;
        }
    }
    Ok(())
}

pub(super) async fn cmd_status(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<ThreadId>,
    state: &BotState,
) -> anyhow::Result<()> {
    let tracked = state.db.get_all_users().await?.len();
    let (deadly_index, shiyu_index) =
        tokio::try_join!(state.nanoka.get_boss_seasons(), state.nanoka.get_seasons())?;
    let now = Utc::now();
    let active_seasons = [
        (
            "Deadly Assault",
            endgame_picker_seasons(&deadly_index, EndgameType::DeadlyAssault, now)
                .into_iter()
                .next(),
        ),
        (
            "Shiyu Defense",
            endgame_picker_seasons(&shiyu_index, EndgameType::ShiyuDefence, now)
                .into_iter()
                .next(),
        ),
    ];
    let seasons = active_seasons
        .iter()
        .map(|(name, season)| {
            serde_json::json!({
            "name": name,
            "active": season.is_some(),
            "start": season.as_ref().map(|season| moscow_time(season.starts_at)).unwrap_or_else(|| "—".to_owned()),
            "end": season.as_ref().and_then(|season| season.ends_at.map(moscow_time)).unwrap_or_else(|| "—".to_owned()),
            "tracked": tracked,
            })
        })
        .collect::<Vec<_>>();

    let rendered = state
        .templates
        .render("status", &serde_json::json!({ "seasons": seasons }))?;
    BotTemplateSender::new(bot, &state.templates)
        .send_rendered_to_thread(chat_id, thread, rendered)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn season_meta(sort: u32, begin: &str, end: &str) -> SeasonMeta {
        SeasonMeta {
            sort,
            en: String::new(),
            ko: String::new(),
            zh: String::new(),
            ja: String::new(),
            begin: Some(begin.to_owned()),
            end: Some(end.to_owned()),
            live_begin: None,
            live_end: None,
        }
    }

    #[test]
    fn selects_previous_current_and_next_indexed_seasons() {
        let seasons = HashMap::from([
            (
                "69031".to_owned(),
                season_meta(9, "2026-06-01 04:00:00", "2026-06-15 04:00:00"),
            ),
            (
                "69041".to_owned(),
                season_meta(9, "2026-06-15 04:00:00", "2026-06-29 04:00:00"),
            ),
            (
                "69051".to_owned(),
                season_meta(9, "2026-06-29 04:00:00", "2026-07-13 04:00:00"),
            ),
        ]);
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 0, 0, 0).unwrap();

        let selected = |position| {
            select_indexed_season(&seasons, EndgameType::DeadlyAssault, 9, position, now)
                .unwrap()
                .id
        };
        assert_eq!(selected(SeasonPosition::Previous), 69031);
        assert_eq!(selected(SeasonPosition::Current), 69041);
        assert_eq!(selected(SeasonPosition::Next), 69051);
    }

    #[test]
    fn next_season_is_absent_when_current_is_last_published() {
        let seasons = HashMap::from([
            (
                "69031".to_owned(),
                season_meta(9, "2026-06-01 04:00:00", "2026-06-15 04:00:00"),
            ),
            (
                "69041".to_owned(),
                season_meta(9, "2026-06-15 04:00:00", "2026-06-29 04:00:00"),
            ),
        ]);
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 0, 0, 0).unwrap();

        assert!(
            select_indexed_season(
                &seasons,
                EndgameType::DeadlyAssault,
                9,
                SeasonPosition::Next,
                now,
            )
            .is_none()
        );
    }

    #[test]
    fn next_season_uses_the_immediate_test_server_preview() {
        let seasons = HashMap::from([
            (
                "69040".to_owned(),
                season_meta(9, "2026-07-03 04:00:00", "2026-07-17 04:00:00"),
            ),
            (
                "69041".to_owned(),
                season_meta(9, "2026-07-17 04:00:00", "2026-07-29 04:00:00"),
            ),
            (
                "690421".to_owned(),
                season_meta(9, "2026-06-10 04:00:00", "2026-08-19 03:59:59"),
            ),
            (
                "690431".to_owned(),
                season_meta(9, "2026-06-10 04:00:00", "2026-08-19 03:59:59"),
            ),
        ]);
        let now = Utc.with_ymd_and_hms(2026, 7, 25, 0, 0, 0).unwrap();

        let preview = select_indexed_season(
            &seasons,
            EndgameType::DeadlyAssault,
            9,
            SeasonPosition::Next,
            now,
        )
        .unwrap();
        assert_eq!(preview.id, 690421);
        assert_eq!(
            season_dates(&preview),
            ("Бета-превью · дата не объявлена".to_owned(), String::new())
        );
    }

    #[test]
    fn next_season_does_not_skip_a_missing_test_preview() {
        let seasons = HashMap::from([
            (
                "69041".to_owned(),
                season_meta(9, "2026-07-17 04:00:00", "2026-07-29 04:00:00"),
            ),
            (
                "690431".to_owned(),
                season_meta(9, "2026-06-10 04:00:00", "2026-08-19 03:59:59"),
            ),
        ]);
        let now = Utc.with_ymd_and_hms(2026, 7, 25, 0, 0, 0).unwrap();

        assert!(
            select_indexed_season(
                &seasons,
                EndgameType::DeadlyAssault,
                9,
                SeasonPosition::Next,
                now,
            )
            .is_none()
        );
    }

    #[test]
    fn six_digit_season_becomes_current_after_production_season_ends() {
        let seasons = HashMap::from([
            (
                "69041".to_owned(),
                season_meta(9, "2026-07-17 04:00:00", "2026-07-29 03:59:59"),
            ),
            (
                "690421".to_owned(),
                SeasonMeta {
                    live_begin: Some("2026-07-29 04:00:00".into()),
                    live_end: Some("2026-08-14 03:59:59".into()),
                    ..season_meta(9, "2026-06-10 04:00:00", "2026-08-19 03:59:59")
                },
            ),
            (
                "690431".to_owned(),
                season_meta(9, "2026-08-14 04:00:00", "2026-08-28 03:59:59"),
            ),
        ]);
        let now = Utc.with_ymd_and_hms(2026, 7, 29, 6, 0, 0).unwrap();

        let selected = |position| {
            select_indexed_season(&seasons, EndgameType::DeadlyAssault, 9, position, now)
                .unwrap()
                .id
        };
        assert_eq!(selected(SeasonPosition::Previous), 69041);
        assert_eq!(selected(SeasonPosition::Current), 690421);
        assert_eq!(selected(SeasonPosition::Next), 690431);
    }

    #[test]
    fn broad_six_digit_preview_does_not_replace_active_production_season() {
        let seasons = HashMap::from([
            (
                "69041".to_owned(),
                season_meta(9, "2026-07-17 04:00:00", "2026-07-29 03:59:59"),
            ),
            (
                "690421".to_owned(),
                season_meta(9, "2026-06-10 04:00:00", "2026-08-19 03:59:59"),
            ),
        ]);
        let now = Utc.with_ymd_and_hms(2026, 7, 25, 0, 0, 0).unwrap();

        assert_eq!(
            select_indexed_season(
                &seasons,
                EndgameType::DeadlyAssault,
                9,
                SeasonPosition::Current,
                now,
            )
            .unwrap()
            .id,
            69041
        );
    }

    #[test]
    fn endgame_callbacks_are_strict_and_type_checked() {
        assert_eq!(
            parse_endgame_callback("endgame:mode:da"),
            Some(EndgameCallback::Mode(EndgameType::DeadlyAssault))
        );
        assert_eq!(
            parse_endgame_callback("endgame:season:sd:62053"),
            Some(EndgameCallback::Season {
                endgame_type: EndgameType::ShiyuDefence,
                id: 62053,
            })
        );
        assert!(parse_endgame_callback("endgame:season:da:62053").is_none());
        assert!(parse_endgame_callback("endgame:season:da:69041:extra").is_none());
        assert!(parse_endgame_callback("endgame:mode:../../cookie").is_none());
    }

    #[test]
    fn endgame_picker_follows_live_dates_across_six_digit_rotations() {
        let live = |begin: &str, end: &str| SeasonMeta {
            live_begin: Some(begin.to_owned()),
            live_end: Some(end.to_owned()),
            ..season_meta(9, "2026-10-21 04:00:00", "2026-12-18 03:59:59")
        };
        let seasons = HashMap::from([
            (
                "69041".into(),
                live("2026-07-17 04:00:00", "2026-07-29 03:59:59"),
            ),
            (
                "690481".into(),
                live("2026-10-23 04:00:00", "2026-11-06 03:59:59"),
            ),
            (
                "690491".into(),
                live("2026-11-06 04:00:00", "2026-11-20 03:59:59"),
            ),
            (
                "690501".into(),
                live("2026-11-20 04:00:00", "2026-12-02 03:59:59"),
            ),
            (
                "690511".into(),
                season_meta(9, "2026-10-21 04:00:00", "2026-12-18 03:59:59"),
            ),
        ]);
        let choices = |now| {
            endgame_picker_seasons(&seasons, EndgameType::DeadlyAssault, now)
                .iter()
                .enumerate()
                .map(|(i, season)| (season.id, endgame_status(i == 0, season)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            choices(Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap()),
            [(690491, "live"), (690501, "upcoming"), (690511, "test")]
        );
        assert_eq!(
            choices(Utc.with_ymd_and_hms(2026, 11, 20, 3, 0, 0).unwrap()),
            [(690501, "live"), (690511, "test")]
        );
        assert!(choices(Utc.with_ymd_and_hms(2026, 12, 2, 3, 0, 0).unwrap()).is_empty());
    }

    #[test]
    fn live_schedule_distinguishes_upcoming_from_test_preview() {
        let live_preview = IndexedSeason {
            id: 690421,
            sequence_id: 69042,
            is_preview: false,
            starts_at: Utc.with_ymd_and_hms(2026, 7, 29, 3, 0, 0).unwrap(),
            ends_at: None,
        };
        assert_eq!(endgame_status(true, &live_preview), "live");
        assert_eq!(endgame_status(false, &live_preview), "upcoming");
        assert_eq!(
            season_dates(&live_preview),
            ("2026-07-29".to_string(), "—".to_string())
        );

        let test_preview = IndexedSeason {
            is_preview: true,
            ..live_preview
        };
        assert_eq!(endgame_status(false, &test_preview), "test");
    }

    #[test]
    fn next_endgame_picks_whichever_mode_starts_sooner() {
        let deadly = HashMap::from([
            (
                "69041".to_owned(),
                season_meta(9, "2026-06-12 04:00:00", "2026-06-26 03:59:59"),
            ),
            (
                "69042".to_owned(),
                season_meta(9, "2026-06-26 04:00:00", "2026-07-10 03:59:59"),
            ),
            (
                "69043".to_owned(),
                season_meta(9, "2026-07-10 04:00:00", "2026-07-24 03:59:59"),
            ),
        ]);
        let shiyu = HashMap::from([
            (
                "62051".to_owned(),
                season_meta(1, "2026-06-05 04:00:00", "2026-06-19 03:59:59"),
            ),
            (
                "62052".to_owned(),
                season_meta(1, "2026-06-19 04:00:00", "2026-07-03 03:59:59"),
            ),
            (
                "62053".to_owned(),
                season_meta(1, "2026-07-03 04:00:00", "2026-07-17 03:59:59"),
            ),
        ]);

        let before_shiyu = Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap();
        let (mode, season) = next_endgame_season(&deadly, &shiyu, before_shiyu).unwrap();
        assert_eq!((mode, season.id), (EndgameType::ShiyuDefence, 62052));

        let before_deadly = Utc.with_ymd_and_hms(2026, 6, 20, 0, 0, 0).unwrap();
        let (mode, season) = next_endgame_season(&deadly, &shiyu, before_deadly).unwrap();
        assert_eq!((mode, season.id), (EndgameType::DeadlyAssault, 69042));
    }

    #[test]
    fn next_endgame_orders_beta_previews_by_current_season_end() {
        let deadly = HashMap::from([
            (
                "69041".to_owned(),
                season_meta(9, "2026-07-17 04:00:00", "2026-07-29 03:59:59"),
            ),
            // Beta test begin is earlier than live seasons and must not win on its own.
            (
                "690421".to_owned(),
                season_meta(9, "2026-06-10 04:00:00", "2026-08-19 03:59:59"),
            ),
        ]);
        let shiyu_earlier = HashMap::from([
            (
                "62054".to_owned(),
                season_meta(1, "2026-07-10 04:00:00", "2026-07-24 03:59:59"),
            ),
            (
                "62055".to_owned(),
                season_meta(1, "2026-07-24 04:00:00", "2026-08-07 03:59:59"),
            ),
            (
                "62056".to_owned(),
                season_meta(1, "2026-08-07 04:00:00", "2026-08-21 03:59:59"),
            ),
        ]);

        // On July 20, Shiyu 62055 (July 24) starts before Deadly Assault 690421 (after July 29).
        let july_20 = Utc.with_ymd_and_hms(2026, 7, 20, 0, 0, 0).unwrap();
        let (mode, season) = next_endgame_season(&deadly, &shiyu_earlier, july_20).unwrap();
        assert_eq!((mode, season.id), (EndgameType::ShiyuDefence, 62055));

        // On July 25, Deadly Assault 690421 (after July 29) starts before Shiyu 62056 (Aug 7).
        let july_25 = Utc.with_ymd_and_hms(2026, 7, 25, 0, 0, 0).unwrap();
        let (mode, season) = next_endgame_season(&deadly, &shiyu_earlier, july_25).unwrap();
        assert_eq!((mode, season.id), (EndgameType::DeadlyAssault, 690421));

        // Same reset time: prefer confirmed live schedule over beta preview.
        let shiyu_same_reset = HashMap::from([
            (
                "62054".to_owned(),
                season_meta(1, "2026-07-15 04:00:00", "2026-07-29 03:59:59"),
            ),
            (
                "62055".to_owned(),
                season_meta(1, "2026-07-29 04:00:00", "2026-08-12 03:59:59"),
            ),
        ]);
        let (mode, season) = next_endgame_season(&deadly, &shiyu_same_reset, july_25).unwrap();
        assert_eq!((mode, season.id), (EndgameType::ShiyuDefence, 62055));
    }

    #[test]
    fn next_endgame_works_when_only_one_mode_has_a_next_season() {
        let deadly = HashMap::from([
            (
                "69041".to_owned(),
                season_meta(9, "2026-07-17 04:00:00", "2026-07-29 03:59:59"),
            ),
            (
                "69042".to_owned(),
                season_meta(9, "2026-07-29 04:00:00", "2026-08-12 03:59:59"),
            ),
        ]);
        let shiyu_no_next = HashMap::from([(
            "62055".to_owned(),
            season_meta(1, "2026-07-24 04:00:00", "2026-08-07 03:59:59"),
        )]);
        let now = Utc.with_ymd_and_hms(2026, 7, 25, 0, 0, 0).unwrap();

        let (mode, season) = next_endgame_season(&deadly, &shiyu_no_next, now).unwrap();
        assert_eq!((mode, season.id), (EndgameType::DeadlyAssault, 69042));
        assert!(next_endgame_season(&HashMap::new(), &shiyu_no_next, now).is_none());
    }

    #[test]
    fn endgame_season_caption_includes_optional_position() {
        let templates = crate::templates::TemplateEngine::new().unwrap();
        let next_caption = templates
            .render(
                "endgame_season",
                &serde_json::json!({
                    "endgame": "Shiyu Defense",
                    "position": "Следующий сезон",
                    "season_id": 62064,
                    "begin": "2026-12-25",
                }),
            )
            .unwrap();
        assert_eq!(
            next_caption.text,
            "<b>Shiyu Defense</b> · Следующий сезон · <code>62064</code> · <b>2026-12-25</b>"
        );
        let plain_caption = templates
            .render(
                "endgame_season",
                &serde_json::json!({
                    "endgame": "Shiyu Defense",
                    "position": serde_json::Value::Null,
                    "season_id": 62064,
                    "begin": "2026-12-25",
                }),
            )
            .unwrap();
        assert_eq!(
            plain_caption.text,
            "<b>Shiyu Defense</b> · <code>62064</code> · <b>2026-12-25</b>"
        );
    }
}
