use crate::telegram_trace::TraceRequest;
pub use crate::templates::RenderedTemplate;
use crate::templates::TemplateEngine;
use anyhow::{Context, bail};
use serde::Serialize;
use teloxide::{
    prelude::*,
    types::{InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto, Message, ParseMode},
};

/// Telegram's documented text and media-caption limits.
pub(crate) const MESSAGE_LIMIT: usize = 4096;
const CAPTION_LIMIT: usize = 1024;

/// Renders templates and sends them with the parse mode implied by their
/// filename. Keeping this decision here prevents callers from accidentally
/// sending an HTML template as plain text (or vice versa).
pub struct BotTemplateSender<'a> {
    bot: &'a Bot,
    templates: &'a TemplateEngine,
}

impl<'a> BotTemplateSender<'a> {
    pub fn new(bot: &'a Bot, templates: &'a TemplateEngine) -> Self {
        Self { bot, templates }
    }

    pub async fn send_message<S: Serialize>(
        &self,
        chat_id: ChatId,
        template: &str,
        data: &S,
    ) -> anyhow::Result<Message> {
        self.send_to_thread(chat_id, None, template, data).await
    }

    pub async fn send_to_thread<S: Serialize>(
        &self,
        chat_id: ChatId,
        thread: Option<teloxide::types::ThreadId>,
        template: &str,
        data: &S,
    ) -> anyhow::Result<Message> {
        let rendered = self
            .templates
            .render(template, data)
            .with_context(|| format!("failed to render Telegram template {template}"))?;
        send_rendered_to_thread(self.bot, chat_id, thread, rendered)
            .await
            .with_context(|| format!("failed to send Telegram template {template}"))
    }

    pub async fn send_message_with_keyboard<S: Serialize>(
        &self,
        chat_id: ChatId,
        thread: Option<teloxide::types::ThreadId>,
        template: &str,
        data: &S,
        keyboard: InlineKeyboardMarkup,
    ) -> anyhow::Result<Message> {
        let rendered = self.templates.render(template, data)?;
        validate_rendered_length(template, &rendered, MESSAGE_LIMIT, "message")?;
        let mode = rendered.parse_mode();
        let mut request = self
            .bot
            .send_message(chat_id, rendered.text)
            .reply_markup(keyboard);
        if let Some(thread) = thread {
            request = request.message_thread_id(thread);
        }
        match mode {
            Some(mode) => Ok(request.parse_mode(mode).traced().await?),
            None => Ok(request.traced().await?),
        }
    }

    pub async fn send_photo<S: Serialize>(
        &self,
        chat_id: ChatId,
        thread: Option<teloxide::types::ThreadId>,
        photo: InputFile,
        caption_template: &str,
        data: &S,
    ) -> anyhow::Result<Message> {
        let rendered = self
            .templates
            .render(caption_template, data)
            .with_context(|| {
                format!("failed to render Telegram caption template {caption_template}")
            })?;
        send_card(self.bot, chat_id, thread, photo, rendered, None)
            .await
            .with_context(|| format!("failed to send Telegram caption template {caption_template}"))
    }

    pub async fn send_photo_with_keyboard<S: Serialize>(
        &self,
        chat_id: ChatId,
        thread: Option<teloxide::types::ThreadId>,
        photo: InputFile,
        caption_template: &str,
        data: &S,
        keyboard: InlineKeyboardMarkup,
    ) -> anyhow::Result<Message> {
        let rendered = self.templates.render(caption_template, data)?;
        send_card(self.bot, chat_id, thread, photo, rendered, Some(keyboard)).await
    }

    pub async fn send_rendered_message(
        &self,
        chat_id: ChatId,
        rendered: RenderedTemplate,
    ) -> anyhow::Result<Message> {
        send_rendered_message(self.bot, chat_id, rendered).await
    }

    pub async fn send_rendered_to_thread(
        &self,
        chat: ChatId,
        thread: Option<teloxide::types::ThreadId>,
        rendered: RenderedTemplate,
    ) -> anyhow::Result<Message> {
        send_rendered_to_thread(self.bot, chat, thread, rendered).await
    }

    pub async fn send_photo_with_rendered(
        &self,
        chat_id: ChatId,
        photo: InputFile,
        rendered: RenderedTemplate,
    ) -> anyhow::Result<Message> {
        self.send_photo_with_rendered_to_thread(chat_id, None, photo, rendered)
            .await
    }

    pub async fn send_photo_with_rendered_to_thread(
        &self,
        chat_id: ChatId,
        thread: Option<teloxide::types::ThreadId>,
        photo: InputFile,
        rendered: RenderedTemplate,
    ) -> anyhow::Result<Message> {
        send_card(self.bot, chat_id, thread, photo, rendered, None).await
    }

    pub async fn send_season_cards(
        &self,
        chat: ChatId,
        photos: &[InputFile],
        caption: Option<&RenderedTemplate>,
    ) -> anyhow::Result<()> {
        self.send_season_cards_to_thread(chat, None, photos, caption)
            .await
    }

    pub async fn send_season_cards_to_thread(
        &self,
        chat: ChatId,
        thread: Option<teloxide::types::ThreadId>,
        photos: &[InputFile],
        caption: Option<&RenderedTemplate>,
    ) -> anyhow::Result<()> {
        if let [photo] = photos {
            if let Some(caption) = caption {
                self.send_photo_with_rendered_to_thread(
                    chat,
                    thread,
                    photo.clone(),
                    caption.clone(),
                )
                .await?;
            } else {
                let mut request = self.bot.send_photo(chat, photo.clone());
                if let Some(thread) = thread {
                    request = request.message_thread_id(thread);
                }
                request.traced().await?;
            }
        } else {
            let media = season_album(photos, caption)?;
            let mut request = self.bot.send_media_group(chat, media);
            if let Some(thread) = thread {
                request = request.message_thread_id(thread);
            }
            let sent = request.traced().await?;
            anyhow::ensure!(
                sent.len() == photos.len(),
                "Telegram confirmed an incomplete season album"
            );
        }
        Ok(())
    }
}

fn season_album(
    photos: &[InputFile],
    caption: Option<&RenderedTemplate>,
) -> anyhow::Result<Vec<InputMedia>> {
    anyhow::ensure!(
        (2..=10).contains(&photos.len()),
        "invalid season album size"
    );
    let mut media = photos
        .iter()
        .cloned()
        .map(InputMediaPhoto::new)
        .collect::<Vec<_>>();
    if let Some(caption) = caption {
        validate_rendered_length("season album", caption, CAPTION_LIMIT, "caption")?;
        media[0].caption = Some(caption.text.clone());
        media[0].parse_mode = caption.parse_mode();
    }
    Ok(media.into_iter().map(InputMedia::Photo).collect())
}

pub async fn send_rendered_message(
    bot: &Bot,
    chat_id: ChatId,
    rendered: RenderedTemplate,
) -> anyhow::Result<Message> {
    send_rendered_to_thread(bot, chat_id, None, rendered).await
}

async fn send_rendered_to_thread(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<teloxide::types::ThreadId>,
    rendered: RenderedTemplate,
) -> anyhow::Result<Message> {
    validate_rendered_length("composed", &rendered, MESSAGE_LIMIT, "message")?;

    let mode = selected_parse_mode(&rendered);
    let mut request = bot.send_message(chat_id, rendered.text);
    if let Some(thread) = thread {
        request = request.message_thread_id(thread);
    }
    match mode {
        Some(mode) => Ok(request.parse_mode(mode).traced().await?),
        None => Ok(request.traced().await?),
    }
}

async fn send_card(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<teloxide::types::ThreadId>,
    photo: InputFile,
    rendered: RenderedTemplate,
    keyboard: Option<InlineKeyboardMarkup>,
) -> anyhow::Result<Message> {
    validate_rendered_length("composed", &rendered, CAPTION_LIMIT, "photo caption")?;
    let mode = selected_parse_mode(&rendered);
    let mut request = bot
        .send_photo(chat_id, photo.clone())
        .caption(rendered.text.clone());
    if let Some(thread) = thread {
        request = request.message_thread_id(thread);
    }
    if let Some(mode) = mode {
        request = request.parse_mode(mode);
    }
    if let Some(keyboard) = keyboard.clone() {
        request = request.reply_markup(keyboard);
    }
    match request.traced().await {
        Ok(message) => return Ok(message),
        Err(teloxide::RequestError::Api(error))
            if error == teloxide::ApiError::ImageProcessFailed
                || matches!(error,teloxide::ApiError::Unknown(ref s) if s.contains("PHOTO_INVALID_DIMENSIONS") || s.contains("PHOTO_TOO_BIG")) =>
            {}
        Err(error) => return Err(error.into()),
    }
    let mut document = bot
        .send_document(chat_id, photo.file_name("card.png"))
        .caption(rendered.text);
    if let Some(thread) = thread {
        document = document.message_thread_id(thread);
    }
    if let Some(mode) = mode {
        document = document.parse_mode(mode);
    }
    if let Some(keyboard) = keyboard {
        document = document.reply_markup(keyboard);
    }
    Ok(document.traced().await?)
}

fn selected_parse_mode(rendered: &RenderedTemplate) -> Option<ParseMode> {
    rendered.parse_mode()
}

// Telegram applies its limit in UTF-16 code units after parsing HTML entities.
// Escaped code and URLs can make the HTML source substantially longer than its visible text.
fn validate_rendered_length(
    template: &str,
    rendered: &RenderedTemplate,
    limit: usize,
    destination: &str,
) -> anyhow::Result<()> {
    // UTF-8 byte length is always >= visible UTF-16 code units, so short strings never exceed limit.
    if rendered.text.len() <= limit {
        return Ok(());
    }
    if rendered.parse_mode() == Some(ParseMode::Html) {
        let visible = scraper::Html::parse_fragment(&rendered.text)
            .root_element()
            .text()
            .collect::<String>();
        validate_length(template, &visible, limit, destination)
    } else {
        validate_length(template, &rendered.text, limit, destination)
    }
}

fn validate_length(
    template: &str,
    text: &str,
    limit: usize,
    destination: &str,
) -> anyhow::Result<()> {
    let length = text.encode_utf16().count();
    if length > limit {
        bail!(
            "rendered template {template} is too long for a Telegram {destination}: \
             {length} characters (limit {limit})"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{RenderedTemplate, season_album, selected_parse_mode, validate_length};
    use crate::templates::TemplateFormat;
    use teloxide::types::{InputFile, InputMedia, ParseMode};

    #[test]
    fn season_albums_only_caption_the_first_photo() {
        let templates = crate::templates::TemplateEngine::new().unwrap();
        let pair = templates
            .render(
                "endgame_pair",
                &serde_json::json!({
                    "position":"Следующий сезон", "deadly":"<preview>", "shiyu":"2026-12-18"
                }),
            )
            .unwrap();
        assert_eq!(pair.text.lines().count(), 2);
        assert!(pair.text.contains("&lt;preview&gt;"));
        let announcement = templates
            .render(
                "deadly_info_announcement",
                &serde_json::json!({
                    "season_id":690521,"starts_at":"18.12.2026 06:00 МСК"
                }),
            )
            .unwrap();
        let shiyu = templates
            .render(
                "shiyu_info_announcement",
                &serde_json::json!({
                    "season_id":62063,"starts_at":"11.12.2026 06:00 МСК"
                }),
            )
            .unwrap();
        let single_endgame = templates
            .render(
                "endgame_season",
                &serde_json::json!({
                    "endgame":"Deadly Assault","season_id":690521,"begin":"Бета-превью · дата не объявлена"
                }),
            )
            .unwrap();
        for (len, caption) in [
            (8, Some(&pair)),
            (10, Some(&pair)),
            (5, Some(&announcement)),
            (4, Some(&single_endgame)),
            (3, Some(&shiyu)),
            (3, None),
        ] {
            let photos: Vec<_> = (0..len).map(|i| InputFile::memory(vec![i])).collect();
            let album = season_album(&photos, caption).unwrap();
            assert_eq!(album.len(), photos.len());
            for (i, item) in album.iter().enumerate() {
                let InputMedia::Photo(photo) = item else {
                    panic!("expected photo")
                };
                let expected = caption.filter(|_| i == 0);
                assert_eq!(photo.caption.as_ref(), expected.map(|c| &c.text));
                assert_eq!(photo.parse_mode, expected.map(|_| ParseMode::Html));
            }
        }
        assert!(season_album(&[], None).is_err());
        assert!(season_album(&vec![InputFile::memory(vec![1]); 11], None).is_err());
    }

    #[test]
    fn applies_html_mode_only_to_html_templates() {
        let html = RenderedTemplate {
            text: "<b>test</b>".to_owned(),
            format: TemplateFormat::Html,
        };
        let plain = RenderedTemplate {
            text: "<b>test</b>".to_owned(),
            format: TemplateFormat::PlainText,
        };

        assert_eq!(selected_parse_mode(&html), Some(ParseMode::Html));
        assert_eq!(selected_parse_mode(&plain), None);
    }

    #[test]
    fn accepts_text_at_telegram_limit() {
        let text = "я".repeat(16);
        validate_length("test", &text, 16, "message").expect("text at limit should be accepted");
    }

    #[test]
    fn rejects_text_over_telegram_limit() {
        let error = validate_length("oversized", "12345", 4, "caption")
            .expect_err("oversized text should be rejected");

        assert!(error.to_string().contains("oversized"));
        assert!(error.to_string().contains("5 characters (limit 4)"));
        // Supplementary-plane emoji occupy two UTF-16 code units in Telegram.
        assert!(validate_length("emoji", "🌙🌙", 4, "caption").is_ok());
        assert!(validate_length("emoji", "🌙🌙🌙", 4, "caption").is_err());
        let html_caption = RenderedTemplate {
            text: format!(
                "<a href=\"https://example.org/{}\">Короткая подпись</a>",
                "a".repeat(1100)
            ),
            format: TemplateFormat::Html,
        };
        assert!(super::validate_rendered_length("link", &html_caption, 1024, "caption").is_ok());
        let oversized_html = RenderedTemplate {
            text: "<b>🌙🌙🌙</b>".to_owned(),
            format: TemplateFormat::Html,
        };
        assert!(super::validate_rendered_length("emoji", &oversized_html, 4, "caption").is_err());
    }
}
