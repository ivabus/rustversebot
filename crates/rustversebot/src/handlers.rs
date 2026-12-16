use crate::season_time::{EUROPE_SERVER, display_wall_time, moscow_date, moscow_time};
use crate::telegram_trace::TraceRequest;
use chrono::{DateTime, Utc};
use nanoka::types::{EndgameType, SeasonMeta};
use rustverse::models::zzz::ZZZShiyuDefense;
use std::{collections::HashMap, sync::Arc};
use teloxide::{
    prelude::*,
    types::{
        InlineKeyboardButton, InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto,
        ParseMode,
    },
};

use crate::BotState;
use crate::Command;
use crate::bot_templates::{BotTemplateSender, RenderedTemplate};
use crate::scheduler;

fn endgame_name(endgame_type: &str) -> &str {
    match endgame_type {
        "deadly_assault" => "Deadly Assault",
        "shiyu_defense" => "Shiyu Defense",
        other => other,
    }
}

/// Main command dispatcher.
#[tracing::instrument(target = "rustverse::bot", name = "telegram.command", skip_all, err, fields(command = cmd.trace_name(), outcome = tracing::field::Empty, otel.status_code = tracing::field::Empty))]
pub async fn command_handler(
    bot: Bot,
    msg: Message,
    cmd: Command,
    state: Arc<BotState>,
) -> anyhow::Result<()> {
    let chat_id = msg.chat.id;
    let message_id = msg.id;
    if let Err(error) = state.db.observe_chat(chat_id.0, msg.chat.title()).await {
        log::warn!("Could not update the chat directory: {error:#}");
    }

    match cmd {
        Command::Start => cmd_start(&bot, chat_id, &state).await,
        Command::Register(uid) => cmd_register(&bot, msg, &uid, &state).await,
        Command::Unregister(uid) => cmd_unregister(&bot, chat_id, &uid, &state).await,
        Command::Status => cmd_status(&bot, chat_id, &state).await,
        Command::Promocodes => cmd_promocodes(&bot, chat_id, &state).await,
        Command::Next => cmd_endgame_pair(&bot, chat_id, SeasonPosition::Next, &state).await,
        Command::Current => cmd_endgame_pair(&bot, chat_id, SeasonPosition::Current, &state).await,
        Command::Previous => {
            cmd_endgame_pair(&bot, chat_id, SeasonPosition::Previous, &state).await
        }
        Command::Endgame(id) => cmd_endgame(&bot, chat_id, &id, &state).await,
        Command::BetaDiff(args) => {
            crate::beta::command(
                &bot,
                (&msg).into(),
                crate::agent_access::sender(&msg),
                &args,
                &state,
                false,
            )
            .await
        }
        Command::Diff(args) => {
            crate::beta::diff_command(
                &bot,
                (&msg).into(),
                crate::agent_access::sender(&msg),
                &args,
                &state,
            )
            .await
        }
        Command::AiUsers(args) => {
            crate::agent_access::manage(
                &bot,
                &msg,
                crate::agent_access::Action::Users,
                &args,
                &state,
            )
            .await
        }
        Command::AiBan(args) => {
            crate::agent_access::manage(&bot, &msg, crate::agent_access::Action::Ban, &args, &state)
                .await
        }
        Command::AiUnban(args) => {
            crate::agent_access::manage(
                &bot,
                &msg,
                crate::agent_access::Action::Unban,
                &args,
                &state,
            )
            .await
        }
        Command::ResetLimit(args) => {
            crate::agent_access::manage(
                &bot,
                &msg,
                crate::agent_access::Action::Reset,
                &args,
                &state,
            )
            .await
        }
        Command::Prompt(question) => crate::prompt::command(&bot, &msg, &question, &state).await,
        Command::Stop => crate::agent::cancel::stop(&bot, &msg, &state).await,
        Command::Model(args) => {
            crate::agent_access::manage(
                &bot,
                &msg,
                crate::agent_access::Action::Model,
                &args,
                &state,
            )
            .await
        }
        Command::TopDeadly => cmd_top(&bot, chat_id, "deadly_assault", &state).await,
        Command::TopShiyu => cmd_top(&bot, chat_id, "shiyu_defense", &state).await,
        Command::Cookie(cookie) => cmd_cookie(&bot, msg, &cookie, &state).await,
        Command::RefetchAll => cmd_refetch_all(&bot, msg, &state).await,
        Command::RefetchUid(uid) => cmd_refetch_uid(&bot, msg, &uid, &state).await,
        Command::Da(uid) => cmd_detail_command(&bot, chat_id, "da", Some(&uid), &state).await,
        Command::Shiyu(uid) => cmd_detail_command(&bot, chat_id, "sd", Some(&uid), &state).await,
        Command::Uids => cmd_uids(&bot, chat_id, &state).await,
    }?;

    // Delete the command message to keep chats clean
    let _ = bot.delete_message(chat_id, message_id).traced().await;

    Ok(())
}

use nanoka::calendar::{
    IndexedSeason, SeasonPosition, current_live_season, endgame_index_sort, indexed_season,
    select_indexed_season,
};

fn position_labels(position: SeasonPosition) -> (&'static str, &'static str) {
    match position {
        SeasonPosition::Previous => ("previous", "Предыдущий сезон"),
        SeasonPosition::Current => ("current", "Текущий сезон"),
        SeasonPosition::Next => ("next", "Следующий сезон"),
    }
}

fn indexed_season_end(season: &IndexedSeason) -> String {
    season
        .ends_at
        .map(moscow_date)
        .unwrap_or_else(|| "—".into())
}

fn indexed_season_date(season: &IndexedSeason) -> String {
    moscow_date(season.starts_at)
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
                    indexed_season_date(&season),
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

async fn cmd_endgame(bot: &Bot, chat_id: ChatId, id: &str, state: &BotState) -> anyhow::Result<()> {
    let id = id.parse::<u64>().ok();
    let endgame_type = id.and_then(EndgameType::from_id);
    let Some((id, endgame_type)) = id.zip(endgame_type) else {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "endgame_unavailable", &())
            .await?;
        return Ok(());
    };
    let Some(season) = find_endgame_season(endgame_type, id, state).await? else {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "endgame_unavailable", &())
            .await?;
        return Ok(());
    };
    send_endgame_info(bot, chat_id, endgame_type, &season, state).await
}

async fn send_endgame_info(
    bot: &Bot,
    chat_id: ChatId,
    endgame_type: EndgameType,
    season: &IndexedSeason,
    state: &BotState,
) -> anyhow::Result<()> {
    let id = season.id;
    let png = match endgame_type {
        EndgameType::DeadlyAssault => {
            let detail = state.nanoka.get_boss_detail_resolved(id, None).await?;
            let end = indexed_season_end(season);
            rustverse_images::deadly_info(&detail, &indexed_season_date(season), &end).await?
        }
        EndgameType::ShiyuDefence => {
            let detail = state.nanoka.get_detail_resolved(id).await?;
            let nanoka::types::AnySeasonDetail::Shiyu(mut detail) = detail else {
                anyhow::bail!("Nanoka returned a non-Shiyu detail for season {id}");
            };
            detail.begin_time = Some(indexed_season_date(season));
            detail.end_time = Some(indexed_season_end(season));
            rustverse_images::shiyu_info(&detail).await?
        }
    };
    bot.send_photo(chat_id, InputFile::memory(png))
        .traced()
        .await?;
    Ok(())
}

async fn cmd_endgame_pair(
    bot: &Bot,
    chat_id: ChatId,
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
        bot.send_message(
            chat_id,
            format!("Не удалось найти полную пару сезонов для /{}.", command),
        )
        .traced()
        .await?;
        return Ok(());
    };

    let (deadly_detail, shiyu_detail) = tokio::try_join!(
        state.nanoka.get_boss_detail_resolved(deadly.id, None),
        state.nanoka.get_detail_resolved(shiyu.id)
    )?;
    let nanoka::types::AnySeasonDetail::Shiyu(mut shiyu_detail) = shiyu_detail else {
        anyhow::bail!("Nanoka returned a non-Shiyu detail for season {}", shiyu.id);
    };

    let deadly_end = indexed_season_end(&deadly);
    let deadly_begin = indexed_season_date(&deadly);
    shiyu_detail.begin_time = Some(indexed_season_date(&shiyu));
    shiyu_detail.end_time = Some(indexed_season_end(&shiyu));
    let (deadly_png, shiyu_png) = tokio::try_join!(
        rustverse_images::deadly_info(&deadly_detail, &deadly_begin, &deadly_end),
        rustverse_images::shiyu_info(&shiyu_detail),
    )?;

    let album_caption = format!(
        "<b>Deadly Assault</b> · {} · <b>{}</b>\n<b>Shiyu Defense</b> · {} · <b>{}</b>",
        caption,
        indexed_season_date(&deadly),
        caption,
        indexed_season_date(&shiyu)
    );
    let media = vec![
        InputMedia::Photo(
            InputMediaPhoto::new(InputFile::memory(deadly_png))
                .caption(album_caption)
                .parse_mode(ParseMode::Html),
        ),
        InputMedia::Photo(InputMediaPhoto::new(InputFile::memory(shiyu_png))),
    ];
    bot.send_media_group(chat_id, media).traced().await?;
    Ok(())
}

pub fn is_missing_detail_command(msg: Message) -> bool {
    missing_detail_kind(msg.text()).is_some()
}

pub fn is_missing_endgame_command(msg: Message) -> bool {
    missing_endgame_kind(msg.text()).is_some()
}

fn missing_endgame_kind(text: Option<&str>) -> Option<()> {
    let text = text?;
    let mut parts = text.split_whitespace();
    matches!(
        parts.next().map(|command| command.split('@').next().unwrap_or(command).to_ascii_lowercase()),
        Some(command) if command == "/endgame"
    )
    .then_some(())
    .filter(|_| parts.next().is_none())
}

#[tracing::instrument(
    target = "rustverse::bot",
    name = "telegram.command",
    skip_all,
    err,
    fields(command = "endgame")
)]
pub async fn missing_endgame_command_handler(
    bot: Bot,
    msg: Message,
    state: Arc<BotState>,
) -> anyhow::Result<()> {
    let rendered = state.templates.render("endgame_choose_mode", &())?;
    let parse_mode = rendered
        .parse_mode()
        .ok_or_else(|| anyhow::anyhow!("endgame mode template must use HTML"))?;
    let keyboard = InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            "Shiyu Defence",
            "endgame:mode:sd",
        )],
        vec![InlineKeyboardButton::callback(
            "Deadly Assault",
            "endgame:mode:da",
        )],
    ]);
    bot.send_message(msg.chat.id, rendered.text)
        .parse_mode(parse_mode)
        .reply_markup(keyboard)
        .traced()
        .await?;
    let _ = bot.delete_message(msg.chat.id, msg.id).traced().await;
    Ok(())
}

fn missing_detail_kind(text: Option<&str>) -> Option<&'static str> {
    let command = text?.split_whitespace().next()?;
    if text?.split_whitespace().count() != 1 {
        return None;
    }
    let command = command.split('@').next().unwrap_or(command);
    match command.to_ascii_lowercase().as_str() {
        "/da" => Some("da"),
        "/shiyu" => Some("sd"),
        _ => None,
    }
}

#[tracing::instrument(target = "rustverse::bot", name = "telegram.command", skip_all, err, fields(command = missing_detail_kind(msg.text()).map(|kind| if kind == "sd" { "shiyu" } else { "da" })))]
pub async fn missing_detail_command_handler(
    bot: Bot,
    msg: Message,
    state: Arc<BotState>,
) -> anyhow::Result<()> {
    let Some(kind) = missing_detail_kind(msg.text()) else {
        return Ok(());
    };
    send_uid_choice(&bot, msg.chat.id, kind, &state).await?;
    let _ = bot.delete_message(msg.chat.id, msg.id).traced().await;
    Ok(())
}

#[tracing::instrument(target = "rustverse::bot", name = "telegram.callback", skip_all, err, fields(action = tracing::field::Empty, outcome = tracing::field::Empty, otel.status_code = tracing::field::Empty))]
pub async fn callback_handler(
    bot: Bot,
    query: CallbackQuery,
    state: Arc<BotState>,
) -> anyhow::Result<()> {
    let Some(data) = query.data.as_deref() else {
        bot.answer_callback_query(query.id).traced().await?;
        return Ok(());
    };
    if let Some(action) = data.strip_prefix("diff:") {
        tracing::Span::current().record("action", "diff");
        bot.answer_callback_query(query.id.clone()).traced().await?;
        if let Some(message) = &query.message {
            let address =
                message
                    .regular_message()
                    .map(Into::into)
                    .unwrap_or(crate::agent::MessageAddress {
                        chat: message.chat().id,
                        thread: None,
                        message_id: message.id(),
                    });
            crate::beta::picker(&bot, address, Some(&query.from), action, &state).await?;
        }
        return Ok(());
    }
    if let Some(endgame_callback) = parse_endgame_callback(data) {
        tracing::Span::current().record("action", "endgame");
        return handle_endgame_callback(&bot, query, endgame_callback, &state).await;
    }
    let Some((kind, uid)) = parse_detail_callback(data) else {
        bot.answer_callback_query(query.id)
            .text("Некорректная кнопка")
            .show_alert(true)
            .traced()
            .await?;
        return Ok(());
    };
    tracing::Span::current().record("action", kind);
    let Some(message) = query.message.as_ref() else {
        bot.answer_callback_query(query.id).traced().await?;
        return Ok(());
    };
    let chat_id = message.chat().id;
    if state.db.get_user(chat_id.0, uid).await?.is_none() {
        bot.answer_callback_query(query.id)
            .text("Этот UID больше не зарегистрирован в чате")
            .show_alert(true)
            .traced()
            .await?;
        return Ok(());
    }
    bot.answer_callback_query(query.id).traced().await?;
    send_detail(&bot, chat_id, kind, uid, &state).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndgameCallback {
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

fn parse_endgame_callback(data: &str) -> Option<EndgameCallback> {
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

async fn handle_endgame_callback(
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
    match callback {
        EndgameCallback::Mode(endgame_type) => {
            bot.answer_callback_query(query.id).traced().await?;
            let keyboard = endgame_season_keyboard(endgame_type, state).await?;
            let rendered = state.templates.render(
                "endgame_choose_season",
                &serde_json::json!({ "endgame": endgame_type.to_string() }),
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
            send_endgame_info(bot, chat_id, endgame_type, &season, state).await?;
        }
    }
    Ok(())
}

async fn cmd_start(bot: &Bot, chat_id: ChatId, state: &BotState) -> anyhow::Result<()> {
    BotTemplateSender::new(bot, &state.templates)
        .send_message(chat_id, "welcome", &())
        .await?;
    Ok(())
}

async fn cmd_promocodes(bot: &Bot, chat_id: ChatId, state: &BotState) -> anyhow::Result<()> {
    let sender = BotTemplateSender::new(bot, &state.templates);
    match crate::promocodes::fetch(&state.http).await {
        Ok(list) => {
            for page in list.messages(&state.templates)? {
                sender.send_rendered_message(chat_id, page).await?;
            }
        }
        Err(error) => {
            log::warn!("Could not fetch promo codes: {error:#}");
            sender
                .send_message(
                    chat_id,
                    "promocodes",
                    &serde_json::json!({"unavailable": true}),
                )
                .await?;
        }
    }
    Ok(())
}

async fn cmd_register(bot: &Bot, msg: Message, uid: &str, state: &BotState) -> anyhow::Result<()> {
    let chat_id = msg.chat.id;
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);
    let uid = uid.trim();

    // Validate UID format (should be digits, preferably starting with 15 for EU)
    if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(
                chat_id,
                "register_invalid",
                &serde_json::json!({ "uid": uid }),
            )
            .await?;
        return Ok(());
    }

    if state.db.get_user(chat_id.0, uid).await?.is_some() {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(
                chat_id,
                "register_already",
                &serde_json::json!({ "uid": uid }),
            )
            .await?;
        return Ok(());
    }

    let verification = verify_uid(state, uid).await;

    match verification {
        Ok(nickname) => {
            state
                .db
                .add_user(chat_id.0, user_id, uid, nickname.as_deref())
                .await?;

            let display_name = nickname.as_deref().unwrap_or(uid);
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "register_success",
                    &serde_json::json!({ "uid": uid, "display_name": display_name }),
                )
                .await?;
        }
        Err(VerificationError::MissingCookie) => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(chat_id, "no_cookie", &())
                .await?;
        }
        Err(VerificationError::DataNotPublic) => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "register_not_public",
                    &serde_json::json!({ "uid": uid }),
                )
                .await?;
        }
        Err(VerificationError::Other(e)) => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "register_error",
                    &serde_json::json!({ "uid": uid, "error": state.templates.hoyolab_error(e)? }),
                )
                .await?;
        }
    }

    Ok(())
}

async fn cmd_unregister(
    bot: &Bot,
    chat_id: ChatId,
    uid: &str,
    state: &BotState,
) -> anyhow::Result<()> {
    let uid = uid.trim();
    match state.db.remove_user(chat_id.0, uid).await? {
        true => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "unregister_success",
                    &serde_json::json!({ "uid": uid }),
                )
                .await?;
        }
        false => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "unregister_not_found",
                    &serde_json::json!({ "uid": uid }),
                )
                .await?;
        }
    }
    Ok(())
}

async fn cmd_status(bot: &Bot, chat_id: ChatId, state: &BotState) -> anyhow::Result<()> {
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
        .send_rendered_message(chat_id, rendered)
        .await?;

    Ok(())
}

// ── /top_da, /top_shiyu ──

async fn cmd_top(
    bot: &Bot,
    chat_id: ChatId,
    endgame_type: &str,
    state: &BotState,
) -> anyhow::Result<()> {
    let season = state
        .db
        .get_latest_season_start(chat_id.0, endgame_type)
        .await?;
    let (png, caption) =
        build_top_image_and_caption(state, chat_id.0, endgame_type, "manual", season.as_deref())
            .await?;
    if png.is_empty() {
        BotTemplateSender::new(bot, &state.templates)
            .send_rendered_message(chat_id, caption)
            .await?;
    } else {
        BotTemplateSender::new(bot, &state.templates)
            .send_photo_with_rendered(chat_id, InputFile::memory(png), caption)
            .await?;
    }
    Ok(())
}

// ── /cookie <new_cookie> (admin only) ──

async fn cmd_cookie(bot: &Bot, msg: Message, cookie: &str, state: &BotState) -> anyhow::Result<()> {
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);
    let chat_id = msg.chat.id;

    if user_id != state.admin_id {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "not_admin", &())
            .await?;
        return Ok(());
    }

    match rustverse::client::zzz::ZZZClient::from_cookie_string(cookie.trim()) {
        Ok(client) => match client.get_game_record_cards().await {
            Ok(cards) => {
                state.db.set_cookie(cookie.trim()).await?;

                let game_list: Vec<String> = cards
                    .iter()
                    .map(|c| {
                        let game = match c.game_id {
                            2 => "Genshin",
                            6 => "HSR",
                            8 => "ZZZ",
                            _ => "?",
                        };
                        format!("[{game}] {} (UID {})", c.nickname, c.game_role_id)
                    })
                    .collect();

                let status = if game_list.is_empty() {
                    "OK (нет привязанных игр)".to_string()
                } else {
                    format!("OK\nПривязанные игры:\n{}", game_list.join("\n"))
                };

                BotTemplateSender::new(bot, &state.templates)
                    .send_message(
                        chat_id,
                        "cookie_updated",
                        &serde_json::json!({ "status": status }),
                    )
                    .await?;
            }
            Err(e) => {
                BotTemplateSender::new(bot, &state.templates)
                    .send_message(
                        chat_id,
                        "cookie_invalid",
                        &serde_json::json!({ "error": state.templates.hoyolab_error(e)? }),
                    )
                    .await?;
            }
        },
        Err(e) => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "cookie_invalid",
                    &serde_json::json!({ "error": state.templates.hoyolab_error(e)? }),
                )
                .await?;
        }
    }

    Ok(())
}

// ── /refetch_all, /refetch <uid> (admin only) ──

async fn cmd_refetch_all(bot: &Bot, msg: Message, state: &BotState) -> anyhow::Result<()> {
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);
    let chat_id = msg.chat.id;

    if user_id != state.admin_id {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "not_admin", &())
            .await?;
        return Ok(());
    }

    BotTemplateSender::new(bot, &state.templates)
        .send_message(chat_id, "refetch_all_start", &())
        .await?;

    let users = state.db.get_all_users().await?;
    if users.is_empty() {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "refetch_all_empty", &())
            .await?;
        return Ok(());
    }

    let cookie = match state.db.get_cookie().await? {
        Some(c) => c,
        None => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(chat_id, "no_cookie", &())
                .await?;
            return Ok(());
        }
    };

    match scheduler::fetch_all_users(&cookie, &state.db).await {
        Ok(summary) => {
            let first_error = summary
                .first_error
                .map(|error| state.templates.hoyolab_error(error))
                .transpose()?;
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "refetch_all_result",
                    &serde_json::json!({
                        "complete": summary.complete,
                        "partial": summary.partial,
                        "not_public": summary.not_public,
                        "no_results": summary.no_results,
                        "failed": summary.failed,
                        "first_error": first_error,
                    }),
                )
                .await?;
        }
        Err(e) => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(
                    chat_id,
                    "refetch_all_error",
                    &serde_json::json!({ "error": state.templates.hoyolab_error(e)? }),
                )
                .await?;
        }
    }

    Ok(())
}

async fn cmd_refetch_uid(
    bot: &Bot,
    msg: Message,
    uid: &str,
    state: &BotState,
) -> anyhow::Result<()> {
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);
    let chat_id = msg.chat.id;

    if user_id != state.admin_id {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "not_admin", &())
            .await?;
        return Ok(());
    }

    let uid = uid.trim();
    if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "invalid_uid", &serde_json::json!({ "uid": uid }))
            .await?;
        return Ok(());
    }

    BotTemplateSender::new(bot, &state.templates)
        .send_message(
            chat_id,
            "refetch_uid_start",
            &serde_json::json!({ "uid": uid }),
        )
        .await?;

    let cookie = match state.db.get_cookie().await? {
        Some(c) => c,
        None => {
            BotTemplateSender::new(bot, &state.templates)
                .send_message(chat_id, "no_cookie", &())
                .await?;
            return Ok(());
        }
    };

    use scheduler::FetchOutcome;
    let (template, data) = match scheduler::fetch_single_user(&cookie, uid, &state.db).await {
        Ok(FetchOutcome::Complete) => ("refetch_uid_success", serde_json::json!({ "uid": uid })),
        Ok(FetchOutcome::Partial { missing, error }) => (
            "refetch_uid_success",
            serde_json::json!({
                "uid": uid, "missing": endgame_name(missing),
                "error": error.map(|e| state.templates.hoyolab_error(e)).transpose()?,
            }),
        ),
        Ok(FetchOutcome::NotPublic) => {
            ("refetch_uid_not_public", serde_json::json!({ "uid": uid }))
        }
        Ok(FetchOutcome::NoResults) => (
            "refetch_uid_not_public",
            serde_json::json!({ "uid": uid, "empty": true }),
        ),
        Err(e) => (
            "refetch_uid_error",
            serde_json::json!({ "uid": uid, "error": state.templates.hoyolab_error(e)? }),
        ),
    };
    BotTemplateSender::new(bot, &state.templates)
        .send_message(chat_id, template, &data)
        .await?;

    Ok(())
}

// ── /da <uid>, /shiyu <uid> ──

async fn cmd_detail_command(
    bot: &Bot,
    chat_id: ChatId,
    kind: &str,
    input: Option<&str>,
    state: &BotState,
) -> anyhow::Result<()> {
    let Some(input) = input.filter(|value| !value.trim().is_empty()) else {
        return send_uid_choice(bot, chat_id, kind, state).await;
    };

    let uid = match resolve_uid(state, chat_id, input).await? {
        Ok(uid) => uid,
        Err(rendered) => {
            BotTemplateSender::new(bot, &state.templates)
                .send_rendered_message(chat_id, rendered)
                .await?;
            return Ok(());
        }
    };
    send_detail(bot, chat_id, kind, &uid, state).await
}

async fn send_detail(
    bot: &Bot,
    chat_id: ChatId,
    kind: &str,
    uid: &str,
    state: &BotState,
) -> anyhow::Result<()> {
    match kind {
        "da" => send_da(bot, chat_id, uid, state).await,
        "sd" => send_shiyu(bot, chat_id, uid, state).await,
        _ => anyhow::bail!("unknown detail kind"),
    }
}

struct Card<T> {
    data: T,
    comparison: Option<String>,
}

async fn cached_card<T: serde::de::DeserializeOwned>(
    db: &crate::db::Db,
    uid: &str,
    kind: &str,
    usable: impl Fn(&T) -> bool,
) -> anyhow::Result<Option<Card<T>>> {
    let cached = db
        .find_latest_result(uid, kind, |row| {
            let data = serde_json::from_str(&row.data_json).ok().filter(&usable)?;
            Some((data, row))
        })
        .await?;
    tracing::Span::current().record("cache.hit", cached.is_some());
    let Some((data, current)) = cached else {
        return Ok(None);
    };
    // A newer incomplete snapshot may belong to a different season than the displayed card.
    let comparison = db
        .previous_result(uid, kind, &current.season_start)
        .await?
        .and_then(|previous| format_season_comparison(kind, &[current, previous]));
    Ok(Some(Card { data, comparison }))
}

async fn live_card<T>(
    bot: &Bot,
    state: &BotState,
    chat_id: ChatId,
    uid: &str,
    command: &str,
    fetch: impl AsyncFnOnce(
        &rustverse::client::zzz::ZZZClient,
    ) -> Result<T, rustverse::error::HoyoverseError>,
    usable: impl FnOnce(&T) -> bool,
) -> anyhow::Result<Option<Card<T>>> {
    let sender = BotTemplateSender::new(bot, &state.templates);
    let Some(cookie) = state.db.get_cookie().await? else {
        sender.send_message(chat_id, "no_cookie", &()).await?;
        return Ok(None);
    };
    let result = match rustverse::client::zzz::ZZZClient::from_cookie_string(&cookie) {
        Ok(client) => {
            log::info!("Cache miss: /{command} {uid}");
            notify_cache_miss(bot, command, uid, state).await;
            fetch(&client).await
        }
        Err(error) => Err(error),
    };
    let (template, context) = match result {
        Ok(data) if usable(&data) => {
            return Ok(Some(Card {
                data,
                comparison: None,
            }));
        }
        Ok(_) => ("card_unavailable", serde_json::json!({ "uid": uid })),
        Err(rustverse::error::HoyoverseError::DataNotPublic) => {
            ("data_not_public", serde_json::json!({ "uid": uid }))
        }
        Err(error) => (
            "error_generic",
            serde_json::json!({ "error": state.templates.hoyolab_error(error)? }),
        ),
    };
    sender.send_message(chat_id, template, &context).await?;
    Ok(None)
}

#[tracing::instrument(target = "rustverse::bot", name = "card.deadly_assault", skip_all, err, fields(cache.hit = tracing::field::Empty))]
async fn send_da(bot: &Bot, chat_id: ChatId, uid: &str, state: &BotState) -> anyhow::Result<()> {
    let card = match cached_card(
        &state.db,
        uid,
        "deadly_assault",
        rustverse_images::can_render_da,
    )
    .await?
    {
        Some(card) => card,
        None => {
            let Some(card) = live_card(
                bot,
                state,
                chat_id,
                uid,
                "da",
                async |client| client.get_deadly_assault(uid, None, "1").await,
                rustverse_images::can_render_da,
            )
            .await?
            else {
                return Ok(());
            };
            card
        }
    };
    let nick = resolve_nickname(&state.db, chat_id, uid, card.data.nick_name.as_deref()).await?;
    let png = rustverse_images::da(&card.data).await?;
    send_detail_photo(
        bot,
        state,
        chat_id,
        InputFile::memory(png),
        DetailCaption {
            uid,
            nickname: &nick,
            kind: "deadly_assault",
            comparison: card.comparison,
        },
    )
    .await
}

async fn cached_shiyu(
    db: &crate::db::Db,
    uid: &str,
) -> anyhow::Result<Option<Card<ZZZShiyuDefense>>> {
    cached_card(db, uid, "shiyu_defense", |data: &ZZZShiyuDefense| {
        data.hadal_begin_time.is_some() && rustverse_images::shiyu_card_season(data).is_some()
    })
    .await
}

#[tracing::instrument(target = "rustverse::bot", name = "card.shiyu", skip_all, err, fields(cache.hit = tracing::field::Empty))]
async fn send_shiyu(bot: &Bot, chat_id: ChatId, uid: &str, state: &BotState) -> anyhow::Result<()> {
    let card = match cached_shiyu(&state.db, uid).await? {
        Some(card) => card,
        None => {
            let Some(card) = live_card(
                bot,
                state,
                chat_id,
                uid,
                "shiyu",
                async |client| client.get_shiyu_defense(uid, None, "1").await,
                |data| rustverse_images::shiyu_card_season(data).is_some(),
            )
            .await?
            else {
                return Ok(());
            };
            card
        }
    };
    let id = rustverse_images::shiyu_card_season(&card.data)
        .ok_or_else(|| anyhow::anyhow!("Incomplete Shiyu player result"))?;
    let nanoka::types::AnySeasonDetail::Shiyu(season) =
        state.nanoka.get_detail_resolved(id).await?
    else {
        anyhow::bail!("Nanoka returned a non-Shiyu detail for season {id}");
    };
    let nick = resolve_nickname(&state.db, chat_id, uid, None).await?;
    let png = rustverse_images::shiyu(&card.data, &season, &nick).await?;
    send_detail_photo(
        bot,
        state,
        chat_id,
        InputFile::memory(png),
        DetailCaption {
            uid,
            nickname: &nick,
            kind: "shiyu_defense",
            comparison: card.comparison,
        },
    )
    .await
}

fn parse_detail_callback(data: &str) -> Option<(&str, &str)> {
    let mut parts = data.split(':');
    if parts.next()? != "detail" {
        return None;
    }
    let kind = parts.next()?;
    let uid = parts.next()?;
    if parts.next().is_some()
        || !matches!(kind, "da" | "sd")
        || !(6..=12).contains(&uid.len())
        || !uid.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((kind, uid))
}

fn uid_choice_keyboard(
    users: &[crate::db::UserRow],
    kind: &str,
) -> anyhow::Result<InlineKeyboardMarkup> {
    if !matches!(kind, "da" | "sd") {
        anyhow::bail!("unknown detail kind");
    }
    let rows = users
        .iter()
        .map(|user| {
            let label = user.nickname.as_deref().unwrap_or(&user.uid);
            vec![InlineKeyboardButton::callback(
                label,
                format!("detail:{kind}:{}", user.uid),
            )]
        })
        .collect::<Vec<_>>();
    Ok(InlineKeyboardMarkup::new(rows))
}

async fn send_uid_choice(
    bot: &Bot,
    chat_id: ChatId,
    kind: &str,
    state: &BotState,
) -> anyhow::Result<()> {
    let users = state.db.get_users_by_chat(chat_id.0).await?;
    if users.is_empty() {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "uids_empty", &())
            .await?;
        return Ok(());
    }
    let event = if kind == "da" {
        "Deadly Assault"
    } else {
        "Shiyu Defense"
    };
    BotTemplateSender::new(bot, &state.templates)
        .send_message_with_keyboard(
            chat_id,
            None,
            "choose_uid",
            &serde_json::json!({ "event": event }),
            uid_choice_keyboard(&users, kind)?,
        )
        .await?;
    Ok(())
}

fn history_url(
    base: &str,
    chat_id: ChatId,
    uid: &str,
    endgame_type: &str,
) -> Result<url::Url, url::ParseError> {
    let mut url = url::Url::parse(base)?;
    url.set_path("/");
    if chat_id.0 < 0 {
        url.query_pairs_mut()
            .append_pair("chat", &chat_id.0.to_string());
    }
    url.query_pairs_mut()
        .append_pair("uid", uid)
        .append_pair("kind", endgame_type);
    Ok(url)
}

struct DetailCaption<'a> {
    uid: &'a str,
    nickname: &'a str,
    kind: &'static str,
    comparison: Option<String>,
}

async fn send_detail_photo(
    bot: &Bot,
    state: &BotState,
    chat_id: ChatId,
    photo: InputFile,
    caption: DetailCaption<'_>,
) -> anyhow::Result<()> {
    let data = serde_json::json!({
        "event": endgame_name(caption.kind),
        "nickname": caption.nickname,
        "uid": caption.uid,
        "comparison": caption.comparison,
    });
    let sender = BotTemplateSender::new(bot, &state.templates);
    if let Some(base) = &state.public_web_url {
        let url = history_url(base, chat_id, caption.uid, caption.kind)?;
        let keyboard = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::url(
            "История и график",
            url,
        )]]);
        sender
            .send_photo_with_keyboard(chat_id, photo, "detail_caption", &data, keyboard)
            .await?;
    } else {
        sender
            .send_photo(chat_id, photo, "detail_caption", &data)
            .await?;
    }
    Ok(())
}

fn format_signed(value: i64) -> String {
    if value > 0 {
        format!("+{value}")
    } else {
        value.to_string()
    }
}

fn format_season_comparison(
    endgame_type: &str,
    seasons: &[crate::db::SeasonResult],
) -> Option<String> {
    let [current, previous, ..] = seasons else {
        return None;
    };
    let mut parts = vec![format!(
        "очки {}",
        format_signed(current.total_score - previous.total_score)
    )];
    let current_json: serde_json::Value = serde_json::from_str(&current.data_json).ok()?;
    let previous_json: serde_json::Value = serde_json::from_str(&previous.data_json).ok()?;
    match endgame_type {
        "deadly_assault" => {
            let current_stars = current_json.get("total_star")?.as_i64()?;
            let previous_stars = previous_json.get("total_star")?.as_i64()?;
            parts.push(format!(
                "звёзды {}",
                format_signed(current_stars - previous_stars)
            ));
        }
        "shiyu_defense" => {
            let current_layers = current_json
                .pointer("/brief/cur_period_zone_layer_count")
                .and_then(serde_json::Value::as_i64);
            let previous_layers = previous_json
                .pointer("/brief/cur_period_zone_layer_count")
                .and_then(serde_json::Value::as_i64);
            if let (Some(current_layers), Some(previous_layers)) = (current_layers, previous_layers)
            {
                parts.push(format!(
                    "этажи {}",
                    format_signed(current_layers - previous_layers)
                ));
            }
        }
        _ => return None,
    }
    Some(parts.join(", "))
}

async fn cmd_uids(bot: &Bot, chat_id: ChatId, state: &BotState) -> anyhow::Result<()> {
    let users = state.db.get_users_by_chat(chat_id.0).await?;

    if users.is_empty() {
        BotTemplateSender::new(bot, &state.templates)
            .send_message(chat_id, "uids_empty", &())
            .await?;
        return Ok(());
    }

    let uids: Vec<serde_json::Value> = users
        .iter()
        .map(|u| {
            serde_json::json!({
                "uid": u.uid,
                "nickname": u.nickname.as_deref().unwrap_or("—"),
            })
        })
        .collect();

    BotTemplateSender::new(bot, &state.templates)
        .send_message(chat_id, "uids_list", &serde_json::json!({ "users": uids }))
        .await?;

    Ok(())
}

// ── Template data helpers ──

fn fmt_agent(av: &rustverse::models::zzz::ZZZAvatar) -> String {
    let name = rustverse::client::agent_cache::resolve_name(av.id);
    let show_rank = match av.rarity.as_str() {
        "S" => av.rank != 0,
        "A" => av.rank != 6,
        _ => true,
    };
    if show_rank {
        format!(
            "{name} ({rarity}, lv{lv}, M{rank})",
            name = name,
            rarity = av.rarity,
            lv = av.level,
            rank = av.rank
        )
    } else {
        format!(
            "{name} ({rarity}, lv{lv})",
            name = name,
            rarity = av.rarity,
            lv = av.level
        )
    }
}

/// Convert Deadly Assault API data into template variables for `da_detail`.
#[allow(dead_code)]
fn prepare_da_data(data: &rustverse::models::zzz::ZZZDeadlyAssault) -> serde_json::Value {
    let rooms: Vec<serde_json::Value> = data
        .list
        .iter()
        .enumerate()
        .map(|(i, room)| {
            let boss_name = room.boss.first().map(|b| b.name.as_str()).unwrap_or("?");
            let buffs: Vec<&str> = room
                .buffer
                .iter()
                .filter_map(|b| b.title.as_deref())
                .collect();
            let buffs_str = if buffs.is_empty() {
                None
            } else {
                Some(buffs.join(", "))
            };
            let agents_str: String = room
                .avatar_list
                .iter()
                .map(fmt_agent)
                .collect::<Vec<_>>()
                .join(", ");

            serde_json::json!({
                "index": i + 1,
                "boss_name": boss_name,
                "star": room.star.unwrap_or(0),
                "score": room.score.unwrap_or(0),
                "buffs": buffs_str,
                "agents": agents_str,
            })
        })
        .collect();

    let rank_percent = data.rank_percent.map(|rp| format!("{:.2}", rp / 100.0));

    serde_json::json!({
        "nick_name": data.nick_name.as_deref().unwrap_or("?"),
        "total_star": data.total_star.unwrap_or(0),
        "total_score": data.total_score.unwrap_or(0),
        "rank_percent": rank_percent,
        "rooms": rooms,
    })
}

/// Convert Shiyu Defense API data into template variables for `shiyu_detail`.
#[allow(dead_code)]
fn prepare_shiyu_data(
    data: &rustverse::models::zzz::ZZZShiyuDefense,
    nick: &str,
) -> serde_json::Value {
    let score = data.brief.as_ref().and_then(|b| b.score);
    let max_score = data.brief.as_ref().and_then(|b| b.max_score);
    let rating = data.brief.as_ref().and_then(|b| b.rating.as_deref());
    let rank_percent = data
        .brief
        .as_ref()
        .and_then(|b| b.rank_percent)
        .map(|rp| format!("{:.2}", rp as f64 / 100.0));

    let rooms: Vec<serde_json::Value> = data
        .layers
        .get("fifth_layer_detail")
        .or_else(|| data.layers.get("fitfh_layer_detail"))
        .map(|layer| {
            layer
                .layer_challenge_info_list
                .iter()
                .enumerate()
                .map(|(i, ch)| {
                    let agents_str: Option<String> = if ch.avatar_list.is_empty() {
                        None
                    } else {
                        Some(
                            ch.avatar_list
                                .iter()
                                .map(fmt_agent)
                                .collect::<Vec<_>>()
                                .join(", "),
                        )
                    };
                    let buff = ch.buffer.as_ref().and_then(|b| b.title.as_deref());

                    serde_json::json!({
                        "index": i + 1,
                        "score": ch.score.unwrap_or(0),
                        "max_score": ch.max_score.unwrap_or(0),
                        "rating": ch.rating.as_deref().unwrap_or("?"),
                        "agents": agents_str,
                        "buff": buff,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    serde_json::json!({
        "nick_name": nick,
        "score": score,
        "max_score": max_score,
        "rating": rating,
        "rank_percent": rank_percent,
        "rooms": rooms,
    })
}

// ── Helpers ──

async fn notify_cache_miss(bot: &Bot, cmd: &str, uid: &str, state: &BotState) {
    let _ = BotTemplateSender::new(bot, &state.templates)
        .send_message(
            ChatId(state.admin_id),
            "cache_miss",
            &serde_json::json!({ "cmd": cmd, "uid": uid }),
        )
        .await;
}

/// Resolve a display nickname for a UID.
///
/// Check `nick_name`, the users table, and stored Deadly Assault results.
/// Use the UID if these sources do not contain a nickname.
async fn resolve_nickname(
    db: &crate::db::Db,
    chat_id: ChatId,
    uid: &str,
    api_nick: Option<&str>,
) -> anyhow::Result<String> {
    if let Some(n) = api_nick.filter(|n| !n.is_empty()) {
        return Ok(n.to_string());
    }
    if let Some(n) = db.get_user(chat_id.0, uid).await?.and_then(|u| u.nickname)
        && !n.is_empty()
    {
        return Ok(n);
    }
    let game_nick = db
        .find_latest_result(uid, "deadly_assault", |row| {
            let value: serde_json::Value = serde_json::from_str(&row.data_json).ok()?;
            let name = value.get("nick_name")?.as_str()?;
            (!name.is_empty()).then(|| name.to_owned())
        })
        .await?;
    Ok(game_nick.unwrap_or_else(|| uid.to_owned()))
}

/// Resolve user input to a UID.
///
/// Accept a numeric UID or find a nickname in the specified chat.
/// The result contains the UID or an error message.
async fn resolve_uid(
    state: &BotState,
    chat_id: ChatId,
    input: &str,
) -> anyhow::Result<Result<String, RenderedTemplate>> {
    let input = input.trim();

    if !input.is_empty() && input.chars().all(|c| c.is_ascii_digit()) {
        return Ok(Ok(input.to_string()));
    }

    if let Some(uid) = state.db.find_uid_by_nickname(chat_id.0, input).await? {
        return Ok(Ok(uid));
    }

    Ok(Err(state
        .templates
        .render("invalid_uid", &serde_json::json!({ "uid": input }))
        .unwrap_or_else(RenderedTemplate::error)))
}

enum VerificationError {
    MissingCookie,
    DataNotPublic,
    Other(anyhow::Error),
}

/// Fetch data to verify that a UID is valid and public.
///
/// Return the Deadly Assault `nick_name` value after a successful request.
async fn verify_uid(state: &BotState, uid: &str) -> Result<Option<String>, VerificationError> {
    let cookie = state
        .db
        .get_cookie()
        .await
        .map_err(VerificationError::Other)?
        .ok_or(VerificationError::MissingCookie)?;

    let client = rustverse::client::zzz::ZZZClient::from_cookie_string(&cookie)
        .map_err(|e| VerificationError::Other(e.into()))?;

    // Primary: Deadly Assault — returns `nick_name` (real player nickname)
    match client.get_deadly_assault(uid, None, "1").await {
        Ok(data) => {
            return Ok(data.nick_name);
        }
        Err(rustverse::error::HoyoverseError::DataNotPublic) => {
            return Err(VerificationError::DataNotPublic);
        }
        Err(e) => {
            log::debug!("Deadly Assault check failed for {uid}: {e}, trying Shiyu...");
        }
    }

    // Fallback: Shiyu Defense — just checks data accessibility, no nickname
    match client.get_shiyu_defense(uid, None, "1").await {
        Ok(_) => Ok(None),
        Err(rustverse::error::HoyoverseError::DataNotPublic) => {
            Err(VerificationError::DataNotPublic)
        }
        Err(e) => {
            log::debug!("Shiyu check failed for {uid}: {e}");
            Err(VerificationError::Other(e.into()))
        }
    }
}

/// Build the PNG image and caption for a leaderboard.
pub async fn build_top_image_and_caption(
    state: &BotState,
    chat_id: i64,
    endgame_type: &str,
    checkpoint: &str,
    season_start: Option<&str>,
) -> anyhow::Result<(Vec<u8>, RenderedTemplate)> {
    let event_name = endgame_name(endgame_type);

    let season_start = match season_start {
        Some(s) => s,
        None => {
            let text = state
                .templates
                .render("top_empty", &())
                .unwrap_or_else(RenderedTemplate::error);
            return Ok((Vec::new(), text));
        }
    };

    let checkpoint_label = match checkpoint {
        "6h" => "6 часов после начала",
        "24h" => "24 часа после начала",
        "14d" => "14 дней (итог)",
        _ => "текущий топ",
    };

    let entries = state
        .db
        .get_latest_results(chat_id, endgame_type, season_start)
        .await?;

    if entries.is_empty() {
        let text = state
            .templates
            .render("top_empty", &())
            .unwrap_or_else(RenderedTemplate::error);
        return Ok((Vec::new(), text));
    }

    let season_end = &entries[0].season_end;

    let caption = state
        .templates
        .render(
            "top_header",
            &serde_json::json!({
                "name": event_name,
                "checkpoint_label": checkpoint_label,
                "start": display_wall_time(season_start, EUROPE_SERVER),
                "end": display_wall_time(season_end, EUROPE_SERVER),
            }),
        )
        .unwrap_or_else(RenderedTemplate::error);

    let png = match endgame_type {
        "deadly_assault" => {
            let top = entries
                .into_iter()
                .filter_map(|e| {
                    let crate::db::LeaderboardDetails::DeadlyAssault {
                        stars,
                        hard_stars,
                        normal_score,
                        hard_score,
                    } = e.details
                    else {
                        return None;
                    };
                    Some(rustverse_images::TopDAItem {
                        nickname: e.nickname.unwrap_or(e.uid),
                        stars,
                        hard_stars,
                        total_score: e.total_score,
                        normal_score,
                        hard_score,
                    })
                })
                .collect();
            rustverse_images::top_da(&rustverse_images::TopDA { top }).await?
        }
        "shiyu_defense" => {
            let top = entries
                .into_iter()
                .filter_map(|e| {
                    let crate::db::LeaderboardDetails::Shiyu { rating } = e.details else {
                        return None;
                    };
                    Some(rustverse_images::TopShiyuItem {
                        nickname: e.nickname.unwrap_or(e.uid),
                        rating: rating.unwrap_or_default(),
                        score: e.total_score,
                    })
                })
                .collect();
            rustverse_images::top_shiyu(&rustverse_images::TopShiyu { top }).await?
        }
        _ => return Ok((Vec::new(), caption)),
    };

    Ok((png, caption))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    async fn shiyu_cache_traces_missing_unusable_and_valid_snapshots() {
        use tracing::Instrument;
        use tracing_subscriber::prelude::*;
        let db = crate::db::Db::new_test().await.unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        // Child database spans repeat their parent's fields in formatted output.
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
                .with_writer(file.reopen().unwrap())
                .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                    meta.name() == "card.shiyu"
                })),
        );
        let _guard = tracing::subscriber::set_default(subscriber);
        let mut snapshot = serde_json::json!({
            "hadal_begin_time": {"year":2026,"month":11,"day":20,"hour":4,"minute":0,"second":0},
            "brief": {"score":32000, "rank_percent":100},
            "fitfh_layer_detail": {"layer_challenge_info_list":[{"layer_id":62053051}]}
        });
        let no_id = snapshot.to_string();
        snapshot["zone_id"] = 69041.into();
        let wrong_mode = snapshot.to_string();
        snapshot["zone_id"] = 62053.into();
        let valid = snapshot.to_string();
        snapshot["brief"]["rank_percent"] = serde_json::Value::Null;
        let no_rank = snapshot.to_string();
        for (json, expected) in [
            (None, false),
            (Some(no_id), false),
            (Some(wrong_mode), false),
            (Some(valid), true),
            (Some(no_rank), true),
            (Some("invalid JSON".into()), true),
        ] {
            if let Some(json) = json {
                db.insert_result("150000001", "shiyu_defense", "season", "", 0, &json)
                    .await
                    .unwrap();
            }
            let cached = cached_shiyu(&db, "150000001")
                .instrument(tracing::info_span!(
                    "card.shiyu",
                    cache.hit = tracing::field::Empty
                ))
                .await
                .unwrap();
            assert_eq!(
                cached.map(|card| card.data.brief.unwrap().rank_percent),
                expected.then_some(Some(100))
            );
        }
        let traces = std::fs::read_to_string(file.path()).unwrap();
        assert_eq!(traces.matches("cache.hit=false").count(), 3, "{traces}");
        assert_eq!(traces.matches("cache.hit=true").count(), 3, "{traces}");
    }

    #[tokio::test]
    async fn deadly_card_skips_newer_incomplete_results_and_other_players() {
        let db = crate::db::Db::new_test().await.unwrap();
        let kind = "deadly_assault";
        for (uid, season, json) in [
            (
                "111111",
                "2026-11-06",
                r#"{"total_score":1,"total_star":1,"rank_percent":100}"#,
            ),
            (
                "111111",
                "2026-11-20",
                r#"{"total_score":2,"total_star":2,"rank_percent":100}"#,
            ),
            (
                "111111",
                "2026-11-20",
                r#"{"total_score":3,"rank_percent":100,"has_hard":true}"#,
            ),
            ("111111", "2026-12-04", r#"{"has_data":false}"#),
            (
                "222222",
                "2026-12-04",
                r#"{"total_score":4,"rank_percent":100}"#,
            ),
        ] {
            let score = serde_json::from_str::<serde_json::Value>(json).unwrap()["total_score"]
                .as_i64()
                .unwrap_or_default();
            db.insert_result(uid, kind, season, "", score, json)
                .await
                .unwrap();
        }
        let card = cached_card(&db, "111111", kind, rustverse_images::can_render_da)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(card.data.total_score, Some(2));
        assert_eq!(card.comparison.as_deref(), Some("очки +1, звёзды +1"));
    }

    #[test]
    fn history_links_omit_private_chat_ids() {
        let base = "https://example.invalid";
        let private = history_url(base, ChatId(22222222), "150000001", "shiyu_defense").unwrap();
        assert_eq!(private.query(), Some("uid=150000001&kind=shiyu_defense"));
        let group = history_url(base, ChatId(-44), "150000001", "deadly_assault").unwrap();
        assert_eq!(
            group.query(),
            Some("chat=-44&uid=150000001&kind=deadly_assault")
        );
    }

    #[tokio::test]
    async fn display_nickname_only_uses_registrations_in_the_current_chat() {
        let db = crate::db::Db::new_test().await.unwrap();
        let uid = "150000001";
        db.add_user(-1, 1, uid, Some("First")).await.unwrap();
        db.add_user(-2, 2, uid, Some("Second")).await.unwrap();
        assert_eq!(
            resolve_nickname(&db, ChatId(-2), uid, None).await.unwrap(),
            "Second"
        );
        assert_eq!(
            resolve_nickname(&db, ChatId(-3), uid, None).await.unwrap(),
            uid
        );
        db.insert_result(
            uid,
            "deadly_assault",
            "2026-11-20",
            "",
            1,
            r#"{"nick_name":"Game"}"#,
        )
        .await
        .unwrap();
        assert_eq!(
            resolve_nickname(&db, ChatId(-3), uid, None).await.unwrap(),
            "Game"
        );
        assert_eq!(
            resolve_nickname(&db, ChatId(-1), uid, Some("Live"))
                .await
                .unwrap(),
            "Live"
        );
    }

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

        assert_eq!(
            select_indexed_season(
                &seasons,
                EndgameType::DeadlyAssault,
                9,
                SeasonPosition::Next,
                now,
            )
            .unwrap()
            .id,
            690421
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
    fn callback_data_is_strict_and_does_not_carry_a_chat_id() {
        assert_eq!(
            parse_detail_callback("detail:da:150000001"),
            Some(("da", "150000001"))
        );
        assert_eq!(
            parse_detail_callback("detail:sd:150000001"),
            Some(("sd", "150000001"))
        );
        assert!(parse_detail_callback("detail:da:150000001:42").is_none());
        assert!(parse_detail_callback("detail:../../cookie:150000001").is_none());
        assert!(parse_detail_callback("detail:da:1 OR 1=1").is_none());
        assert!(parse_detail_callback("detail:da:123").is_none());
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

        let test_preview = IndexedSeason {
            is_preview: true,
            ..live_preview
        };
        assert_eq!(endgame_status(false, &test_preview), "test");
    }

    #[test]
    fn missing_endgame_command_does_not_consume_arguments() {
        assert_eq!(missing_endgame_kind(Some("/ENDGAME@my_bot")), Some(()));
        assert_eq!(missing_endgame_kind(Some("/endgame 69041")), None);
    }

    #[test]
    fn missing_uid_commands_are_recognized_without_stealing_commands_with_arguments() {
        assert_eq!(missing_detail_kind(Some("/da")), Some("da"));
        assert_eq!(missing_detail_kind(Some("/SHIYU@my_bot")), Some("sd"));
        assert_eq!(missing_detail_kind(Some("/da 150000001")), None);
        assert_eq!(missing_detail_kind(Some("/status")), None);
        assert_eq!(missing_detail_kind(None), None);
    }

    #[test]
    fn choice_keyboard_contains_only_supplied_chat_members() {
        let users = vec![crate::db::UserRow {
            chat_id: 10,
            telegram_user_id: 20,
            uid: "150000001".to_owned(),
            nickname: Some("Alice".to_owned()),
        }];
        let keyboard = uid_choice_keyboard(&users, "da").unwrap();
        assert_eq!(keyboard.inline_keyboard.len(), 1);
        assert_eq!(keyboard.inline_keyboard[0][0].text, "Alice");
        assert!(
            format!("{:?}", keyboard.inline_keyboard[0][0].kind).contains("detail:da:150000001")
        );
    }

    #[test]
    fn compares_current_season_with_previous_and_handles_missing_history() {
        let seasons = vec![
            crate::db::SeasonResult {
                season_start: "2026-07-01".to_owned(),
                total_score: 60_000,
                data_json: r#"{"total_star":9}"#.to_owned(),
            },
            crate::db::SeasonResult {
                season_start: "2026-06-15".to_owned(),
                total_score: 55_000,
                data_json: r#"{"total_star":8}"#.to_owned(),
            },
        ];
        assert_eq!(
            format_season_comparison("deadly_assault", &seasons).as_deref(),
            Some("очки +5000, звёзды +1")
        );
        assert!(format_season_comparison("deadly_assault", &seasons[..1]).is_none());
    }
}
