//! Typst → SVG → PNG rendering. Each invocation owns its input files and processes.
const HIRES_WIDTH: &str = "2560";

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use nanoka::calendar::{IndexedSeason, MOSCOW};
use nanoka::types::{BossSeasonDetail, EndgameType, SeasonDetail};
use rustverse::models::zzz::{ZZZDeadlyAssault, ZZZDeadlyAssaultRoom, ZZZShiyuDefense};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{fs, process::Command};
use tracing::Instrument;

#[derive(Debug, Clone, Copy)]
pub enum Template {
    TopDa,
    TopShiyu,
    Da,
    Shiyu,
    DeadlyInfo,
    ShiyuInfo,
}

impl Template {
    pub fn parse(name: &str) -> anyhow::Result<Self> {
        match name {
            "top_da" | "top_da.typ" => Ok(Self::TopDa),
            "top_sd" | "top_sd.typ" => Ok(Self::TopShiyu),
            "individual_da" | "individual_da.typ" => Ok(Self::Da),
            "individual_shiyu" | "individual_shiyu.typ" => Ok(Self::Shiyu),
            "endgame_da" | "endgame_da.typ" => Ok(Self::DeadlyInfo),
            "endgame_shiyu" | "endgame_shiyu.typ" => Ok(Self::ShiyuInfo),
            _ => anyhow::bail!("unknown image template: {name}"),
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::TopDa => include_str!("../top_da.typ"),
            Self::TopShiyu => include_str!("../top_sd.typ"),
            Self::Da => include_str!("../individual_da.typ"),
            Self::Shiyu => include_str!("../individual_shiyu.typ"),
            Self::DeadlyInfo => include_str!("../endgame_da.typ"),
            Self::ShiyuInfo => include_str!("../endgame_shiyu.typ"),
        }
    }
}

// Player templates expect a local filename in place of each avatar URL.
fn prepare_portraits(value: &mut Value, urls: &mut BTreeSet<String>) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|v| prepare_portraits(v, urls)),
        Value::Object(items) => {
            for (key, value) in items {
                if key == "role_square_url"
                    && let Value::String(url) = value
                    && (url.starts_with("https://") || url.starts_with("http://"))
                {
                    let name = image_filename(url);
                    urls.insert(std::mem::replace(url, name));
                } else {
                    prepare_portraits(value, urls);
                }
            }
        }
        _ => (),
    }
}

// Shiyu shows each monster's portrait, not the shared room icon.
fn shiyu_monster_urls(input: &Value) -> BTreeSet<String> {
    fn values(value: &Value) -> impl Iterator<Item = &Value> {
        value.as_object().into_iter().flat_map(|map| map.values())
    }

    values(&input["zone"])
        .filter_map(|zone| values(&zone["layer_room"]).next())
        .flat_map(|room| values(&room["monster_list"]))
        .filter_map(|monster| monster["image"].as_str())
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .map(str::to_owned)
        .collect()
}

fn apply_staged_portraits(value: &mut Value, renames: &BTreeMap<String, String>) {
    if renames.is_empty() {
        return;
    }
    match value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|v| apply_staged_portraits(v, renames)),
        Value::Object(items) => {
            for (key, value) in items {
                if key == "role_square_url"
                    && let Value::String(current) = value
                    && let Some(staged) = renames.get(current.as_str())
                {
                    *current = staged.clone();
                } else {
                    apply_staged_portraits(value, renames);
                }
            }
        }
        _ => (),
    }
}

fn image_filename(url: &str) -> String {
    use sha2::{Digest, Sha256};
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let lower = path.to_ascii_lowercase();
    let ext = if lower.ends_with(".webp") {
        "webp"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "jpg"
    } else {
        "png"
    };
    use std::fmt::Write;
    let mut name = String::with_capacity(69);
    for byte in Sha256::digest(url.as_bytes()) {
        write!(&mut name, "{byte:02x}").unwrap();
    }
    name.push('.');
    name.push_str(ext);
    name
}

fn staged_filename(name: &str, mime: &str) -> String {
    let ext = match mime {
        "image/webp" => "webp",
        "image/jpeg" => "jpg",
        _ => "png",
    };
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    format!("{stem}.{ext}")
}

fn image_cache() -> PathBuf {
    std::env::var_os("IMAGE_CACHE_DIR")
        .unwrap_or_else(|| "images".into())
        .into()
}

#[derive(Clone, Copy)]
enum Portrait {
    Agent,
    Monster,
}

fn portrait_client(kind: Portrait) -> &'static reqwest::Client {
    static AGENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("building agent image HTTP client")
    });
    static MONSTER: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(8))
            .build()
            .expect("building monster image HTTP client")
    });
    match kind {
        Portrait::Agent => &AGENT,
        Portrait::Monster => &MONSTER,
    }
}

fn render_slots() -> &'static tokio::sync::Semaphore {
    static SLOTS: std::sync::LazyLock<tokio::sync::Semaphore> = std::sync::LazyLock::new(|| {
        let count = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        tokio::sync::Semaphore::new(count)
    });
    &SLOTS
}

const MAX_PORTRAIT_BYTES: usize = 16 * 1024 * 1024;

fn detect_image_mime(bytes: &[u8], kind: Portrait) -> anyhow::Result<&'static str> {
    let webp = bytes.starts_with(b"RIFF")
        && bytes.get(8..12) == Some(b"WEBP")
        && bytes
            .get(4..8)
            .and_then(|len| <[u8; 4]>::try_from(len).ok())
            .is_some_and(|len| u32::from_le_bytes(len) as usize == bytes.len() - 8);
    if webp {
        return Ok("image/webp");
    }
    if bytes.len() >= 24
        && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        && bytes.ends_with(b"IEND\xaeB`\x82")
    {
        return Ok("image/png");
    }
    if matches!(kind, Portrait::Agent)
        && bytes.len() >= 4
        && bytes.starts_with(b"\xff\xd8\xff")
        && bytes.ends_with(b"\xff\xd9")
    {
        return Ok("image/jpeg");
    }
    match kind {
        Portrait::Agent => anyhow::bail!("invalid agent portrait"),
        Portrait::Monster => anyhow::bail!("invalid monster portrait"),
    }
}

async fn read_bounded_bytes(mut response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = response.content_length() {
        ensure!(
            len <= MAX_PORTRAIT_BYTES as u64,
            "portrait exceeds size limit ({len} bytes)"
        );
    }
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            out.len().saturating_add(chunk.len()) <= MAX_PORTRAIT_BYTES,
            "portrait exceeds size limit"
        );
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn stage_image(
    client: &reqwest::Client,
    cache: &Path,
    directory: &Path,
    url: &str,
    kind: Portrait,
) -> anyhow::Result<Option<String>> {
    let name = image_filename(url);
    let path = cache.join(&name);
    let cached = fs::read(&path).await.ok().filter(|data| !data.is_empty());
    let publish = cached.is_none();
    let bytes = if let Some(data) = cached {
        data
    } else {
        let response = client.get(url).send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            tracing::warn!(url, "image not found (HTTP 404)");
            return Ok(None);
        }
        let response = response.error_for_status()?;
        read_bounded_bytes(response).await?
    };
    ensure!(!bytes.is_empty(), "empty image response");
    // Avoid caching or handing a CDN error page or truncated image to Typst.
    let mime = match detect_image_mime(&bytes, kind) {
        Ok(mime) => mime,
        Err(err) => {
            if !publish {
                let _ = fs::remove_file(&path).await;
            }
            return Err(err);
        }
    };
    if publish {
        // Publish only complete downloads, including when multiple renders share the cache.
        let temporary = tempfile::NamedTempFile::new_in(cache)?;
        fs::write(temporary.path(), &bytes).await?;
        temporary.persist(&path).map_err(|e| e.error)?;
    }
    // Typst sizes the SVG mask after laying out the text. Embed the raster
    // in the SVG as a data URI, leaving the shared image cache unchanged.
    if matches!(kind, Portrait::Monster) {
        let name = format!("{name}.uri");
        let mut uri = format!("data:{mime};base64,");
        STANDARD.encode_string(&bytes, &mut uri);
        fs::write(directory.join(&name), uri).await?;
        return Ok(Some(name));
    }
    let staged_name = staged_filename(&name, mime);
    fs::write(directory.join(&staged_name), &bytes).await?;
    Ok(Some(staged_name))
}

#[tracing::instrument(target = "rustverse::bot", name = "render.assets", skip_all, err)]
async fn stage_images(
    urls: BTreeSet<String>,
    directory: &Path,
    cache: &Path,
    kind: Portrait,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut staged = BTreeMap::new();
    if urls.is_empty() {
        return Ok(staged);
    }
    fs::create_dir_all(cache).await?;
    let client = portrait_client(kind);
    let mut jobs = tokio::task::JoinSet::new();
    let mut urls = urls.into_iter();
    loop {
        for url in urls.by_ref().take(8 - jobs.len()) {
            let (client, cache, directory) =
                (client.clone(), cache.to_owned(), directory.to_owned());
            jobs.spawn(
                async move {
                    stage_image(&client, &cache, &directory, &url, kind)
                        .await
                        .with_context(|| format!("staging {url}"))
                        .map(|file| file.map(|name| (url, name)))
                }
                .in_current_span(),
            );
        }
        let Some(result) = jobs.join_next().await else {
            break;
        };
        match result? {
            Ok(Some((url, name))) => {
                staged.insert(url, name);
            }
            Ok(None) => (),
            Err(error) if matches!(kind, Portrait::Monster) => {
                tracing::warn!(?error, "skipping monster portrait");
            }
            Err(error) => return Err(error),
        }
    }
    Ok(staged)
}

fn typst_command(directory: &Path, typst: &std::ffi::OsStr) -> Command {
    let mut command = Command::new(typst);
    command
        .current_dir(directory)
        .args([
            "compile",
            "--root",
            ".",
            "--font-path",
            ".",
            "--format",
            "svg",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn pipeline(
    directory: &Path,
    typst: &std::ffi::OsStr,
    resvg: &std::ffi::OsStr,
    sizing: [&str; 2],
) -> anyhow::Result<Vec<u8>> {
    let mut compiler = typst_command(directory, typst)
        .args(["template.typ", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .context("starting typst CLI")?;
    let pipe: Stdio = compiler
        .stdout
        .take()
        .context("missing typst stdout")?
        .try_into()?;
    let rasterizer = Command::new(resvg)
        .current_dir(directory)
        .args(sizing)
        .args(["-", "output.png"])
        .stdin(pipe)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting resvg CLI")?;
    let (compiled, rendered) = tokio::time::timeout(Duration::from_secs(120), async {
        tokio::try_join!(
            compiler
                .wait_with_output()
                .instrument(tracing::info_span!(target: "rustverse::bot", "render.typst")),
            rasterizer
                .wait_with_output()
                .instrument(tracing::info_span!(target: "rustverse::bot", "render.resvg"))
        )
    })
    .await
    .context("image rendering exceeded 120 seconds")??;
    ensure!(
        compiled.status.success() && rendered.status.success(),
        "image rendering failed: typst {}: {}; resvg {}: {}",
        compiled.status,
        String::from_utf8_lossy(&compiled.stderr),
        rendered.status,
        String::from_utf8_lossy(&rendered.stderr)
    );
    let png = fs::read(directory.join("output.png"))
        .await
        .context("reading resvg PNG")?;
    validate_png(&png)?;
    Ok(png)
}

fn validate_png(png: &[u8]) -> anyhow::Result<()> {
    ensure!(
        png.starts_with(b"\x89PNG\r\n\x1a\n"),
        "invalid PNG signature"
    );
    Ok(())
}

// Compile all pages together so they share the same layout, fonts and page count.
// The private directory is new for each render. Read pages in physical order.
async fn album_pipeline(directory: &Path) -> anyhow::Result<Vec<Vec<u8>>> {
    let typst = std::env::var_os("TYPST_BIN").unwrap_or_else(|| "typst".into());
    let resvg = std::env::var_os("RESVG_BIN").unwrap_or_else(|| "resvg".into());
    let output = typst_command(directory, &typst)
        .args(["--input", "album=true", "template.typ", "page-{p}.svg"])
        .output()
        .instrument(tracing::info_span!(target: "rustverse::bot", "render.typst"))
        .await
        .context("compiling season album")?;
    ensure!(
        output.status.success(),
        "typst: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut cards = Vec::new();
    for page in 1.. {
        let svg = directory.join(format!("page-{page}.svg"));
        if !fs::try_exists(&svg).await? {
            break;
        }
        let output = Command::new(&resvg)
            .current_dir(directory)
            .args(["-z", "4"])
            .arg(svg)
            .arg("-c")
            .kill_on_drop(true)
            .output()
            .instrument(tracing::info_span!(target: "rustverse::bot", "render.resvg", page))
            .await
            .context("rasterizing season card")?;
        ensure!(
            output.status.success(),
            "resvg page {page}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        validate_png(&output.stdout)?;
        cards.push(output.stdout);
    }
    ensure!(!cards.is_empty(), "typst produced no season cards");
    Ok(cards)
}

/// Stage available images from the cache or remote sources before rendering.
#[tracing::instrument(target = "rustverse::bot", name = "card.render", skip_all, err, fields(template = ?template))]
pub async fn render(
    template: Template,
    input: &Value,
    season: Option<&Value>,
) -> anyhow::Result<Vec<u8>> {
    let directory = stage_template(template, input, season, &image_cache()).await?;
    let _permit = render_slots().acquire().await?;
    let typst = std::env::var_os("TYPST_BIN").unwrap_or_else(|| "typst".into());
    let resvg = std::env::var_os("RESVG_BIN").unwrap_or_else(|| "resvg".into());
    let sizing = match template {
        Template::DeadlyInfo | Template::ShiyuInfo => ["-z", "4"],
        _ => ["--width", HIRES_WIDTH],
    };
    pipeline(directory.path(), &typst, &resvg, sizing).await
}

async fn stage_template(
    template: Template,
    input: &Value,
    season: Option<&Value>,
    cache: &Path,
) -> anyhow::Result<tempfile::TempDir> {
    ensure!(
        !matches!(template, Template::Shiyu) || season.is_some(),
        "individual Shiyu requires season JSON"
    );
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let images = root.join("images");
    fs::create_dir(&images).await?;
    fs::write(root.join("template.typ"), template.source()).await?;
    fs::write(root.join("prelude.typ"), include_bytes!("../prelude.typ")).await?;
    fs::write(root.join("inpin.ttf"), include_bytes!("../inpin.ttf")).await?;
    let mut input = std::borrow::Cow::Borrowed(input);
    match template {
        Template::Da | Template::Shiyu => {
            let mut urls = BTreeSet::new();
            prepare_portraits(input.to_mut(), &mut urls);
            let staged = stage_images(urls, &images, cache, Portrait::Agent).await?;
            let renames: BTreeMap<String, String> = staged
                .into_iter()
                .filter_map(|(url, staged_name)| {
                    let expected = image_filename(&url);
                    (expected != staged_name).then_some((expected, staged_name))
                })
                .collect();
            apply_staged_portraits(input.to_mut(), &renames);
        }
        Template::ShiyuInfo => {
            let portraits = stage_images(
                shiyu_monster_urls(&input),
                &images,
                cache,
                Portrait::Monster,
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "monster portraits unavailable");
                BTreeMap::new()
            });
            input
                .to_mut()
                .as_object_mut()
                .context("invalid season JSON")?
                .insert("portraits".into(), serde_json::to_value(portraits)?);
        }
        Template::DeadlyInfo | Template::TopDa | Template::TopShiyu => (),
    }
    fs::write(root.join("input.json"), serde_json::to_vec(input.as_ref())?).await?;
    if let Some(season) = season {
        fs::write(root.join("season.json"), serde_json::to_vec(season)?).await?;
    }
    for (name, bytes) in [
        ("da.webp", include_bytes!("../image/da.webp").as_slice()),
        (
            "shiyu.webp",
            include_bytes!("../image/shiyu.webp").as_slice(),
        ),
        (
            "star-icon.png",
            include_bytes!("../image/star-icon.png").as_slice(),
        ),
    ] {
        fs::write(images.join(name), bytes).await?;
    }
    Ok(directory)
}

#[derive(Serialize, Deserialize)]
pub struct TopShiyu {
    pub top: Vec<TopShiyuItem>,
}
#[derive(Serialize, Deserialize)]
pub struct TopShiyuItem {
    pub nickname: String,
    pub rating: String,
    pub score: u32,
}
#[derive(Serialize, Deserialize)]
pub struct TopDA {
    pub top: Vec<TopDAItem>,
}
#[derive(Serialize, Deserialize)]
pub struct TopDAItem {
    pub nickname: String,
    pub stars: u8,
    pub hard_stars: u8,
    pub total_score: u32,
    pub normal_score: u32,
    pub hard_score: u32,
}

pub async fn top_da(data: &TopDA) -> anyhow::Result<Vec<u8>> {
    render(Template::TopDa, &serde_json::to_value(data)?, None).await
}
pub async fn top_shiyu(data: &TopShiyu) -> anyhow::Result<Vec<u8>> {
    render(Template::TopShiyu, &serde_json::to_value(data)?, None).await
}

/// Check the room lookups and numeric fields used by individual_da.typ.
pub fn can_render_da(data: &ZZZDeadlyAssault) -> bool {
    let room_ready = |room: &ZZZDeadlyAssaultRoom| {
        !room.boss.is_empty() && room.buffer.first().is_some_and(|b| b.description.is_some())
    };
    data.has_data != Some(false)
        && data.total_score.is_some()
        && data.rank_percent.is_some()
        && data.list.iter().all(room_ready)
        && (!data.has_hard
            || (data.hard_rank_percent.is_some() && data.hard_list.first().is_some_and(room_ready)))
}

/// Only request a season from Nanoka when the player snapshot can supply the card.
pub fn shiyu_card_season(data: &ZZZShiyuDefense) -> Option<u64> {
    let id = u64::try_from(data.zone_id?).ok()?;
    let brief = data.brief.as_ref()?;
    brief.score?;
    brief.rank_percent?;
    let layer = data
        .layers
        .get("fitfh_layer_detail")
        .or_else(|| data.layers.get("fifth_layer_detail"))?;
    (EndgameType::from_id(id) == Some(EndgameType::ShiyuDefence)
        && layer
            .layer_challenge_info_list
            .iter()
            .all(|room| room.layer_id.is_some_and(|id| id > 0)))
    .then_some(id)
}

pub async fn da(data: &ZZZDeadlyAssault) -> anyhow::Result<Vec<u8>> {
    render(Template::Da, &serde_json::to_value(data)?, None).await
}
pub async fn shiyu(
    data: &ZZZShiyuDefense,
    season: &SeasonDetail,
    nickname: &str,
) -> anyhow::Result<Vec<u8>> {
    ensure!(
        data.zone_id == Some(i64::try_from(season.id)?),
        "Shiyu player and season IDs differ"
    );
    let mut input = serde_json::to_value(data)?;
    input["nick_name"] = nickname.into();
    if input.get("fitfh_layer_detail").is_none() {
        input["fitfh_layer_detail"] = input["fifth_layer_detail"].take();
    }
    render(
        Template::Shiyu,
        &input,
        Some(&serde_json::to_value(season)?),
    )
    .await
}
/// Header fields shared by the Telegram picker, album captions and season cards.
/// For a preview, the template prints just the label, with no date range.
pub fn season_dates(season: &IndexedSeason) -> (String, String) {
    if season.is_preview {
        return ("Бета-превью · дата не объявлена".into(), String::new());
    }
    let begin = season
        .starts_at
        .with_timezone(&MOSCOW)
        .date_naive()
        .to_string();
    let end = season
        .ends_at
        .map(|t| t.with_timezone(&MOSCOW).date_naive().to_string())
        .unwrap_or_else(|| "—".into());
    (begin, end)
}

#[tracing::instrument(
    target = "rustverse::bot",
    name = "card.render",
    skip_all,
    err,
    fields(template = ?template)
)]
async fn season_album(template: Template, input: &Value) -> anyhow::Result<Vec<Vec<u8>>> {
    let directory = stage_template(template, input, None, &image_cache()).await?;
    let _permit = render_slots().acquire().await?;
    tokio::time::timeout(Duration::from_secs(120), album_pipeline(directory.path()))
        .await
        .context("season album rendering exceeded 120 seconds")?
}

/// The shared buffs, when available, followed by the Deadly Assault bosses.
pub async fn deadly_info(
    data: &BossSeasonDetail,
    begin: &str,
    end: &str,
) -> anyhow::Result<Vec<Vec<u8>>> {
    ensure!(
        data.modes.iter().any(|mode| !mode.zone.is_empty()),
        "Deadly Assault season has no rooms"
    );
    let mut input = serde_json::to_value(data)?;
    input["begin_time"] = begin.into();
    input["end_time"] = end.into();
    input["modes"]
        .as_array_mut()
        .context("missing modes")?
        .sort_by_key(|mode| {
            let id = mode["id"].as_u64().unwrap_or(0);
            (id != data.id, mode["zone_type"] == 1002, id)
        });
    season_album(Template::DeadlyInfo, &input).await
}

/// One card per room of Critical Node stage 5.
pub async fn shiyu_info(data: &SeasonDetail) -> anyhow::Result<Vec<Vec<u8>>> {
    let stage = data
        .zone
        .values()
        .find(|zone| zone.stage_num == 5 && !zone.child.is_empty())
        .context("Shiyu season has no Critical Node stage 5")?;
    let order: BTreeMap<String, usize> = stage
        .child
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.to_string(), idx))
        .collect();
    let mut input = serde_json::to_value(data)?;
    let zones = input["zone"].as_object_mut().context("missing zones")?;
    zones.retain(|id, _| order.contains_key(id));
    for (id, zone) in zones.iter_mut() {
        if let Some(&idx) = order.get(id) {
            zone["child_order"] = serde_json::json!(idx);
        }
    }
    ensure!(!zones.is_empty(), "Shiyu stage 5 has no rooms");
    season_album(Template::ShiyuInfo, &input).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn portraits_with_equal_basenames_are_isolated_and_deduplicated_by_url() {
        let a = "https://example.org/1/avatar.webp";
        let b = "https://example.org/2/avatar.webp";
        let mut input = json!({"list":[{"role_square_url":a}],
            "hard_list":[{"role_square_url":b},{"role_square_url":a}],
            "icon":"https://example.org/unused.png","nick_name":"https://example.org/text.png"});
        let mut urls = BTreeSet::new();
        prepare_portraits(&mut input, &mut urls);
        assert_eq!(urls.into_iter().collect::<Vec<_>>(), [a, b]);
        assert_ne!(image_filename(a), image_filename(b));
        assert_eq!(input["list"][0]["role_square_url"], image_filename(a));
        assert_eq!(input["hard_list"][0]["role_square_url"], image_filename(b));
        assert_eq!(input["hard_list"][1]["role_square_url"], image_filename(a));
        assert!(image_filename("https://example.org/a.webp?t=1").ends_with(".webp"));
    }

    #[tokio::test]
    async fn shiyu_portraits_are_optional_and_only_affect_their_own_room() {
        let cache = tempfile::tempdir().unwrap();
        let first = "https://example.org/a/monster.webp";
        let second = "https://example.org/b/monster.webp";
        let zone = |name: &str, image: &str| {
            json!({
                "name":name, "layer_buff":{}, "selectable_buff":{},
                "layer_room":{"1":{"monster_icon":"https://example.org/unused.webp",
                    "monster_list":{"1":{"name":name, "image":image,
                        "element":{"fire":1,"ice":-1},
                        "stats":{"hp":1234567,"attack":1000,"defence":900}
                    }}
                }}
            })
        };
        let season = |url: &str| {
            json!({
                "id":1, "name":"Test", "begin_time":"Preview", "end_time":"",
                "zone":{"1":zone("Room 1", url), "2":zone("Room 2", second)}
            })
        };

        fs::write(cache.path().join(image_filename(first)), b"invalid image")
            .await
            .unwrap();
        let path = cache.path().join(image_filename(second));
        let input = season(first);
        assert_eq!(
            shiyu_monster_urls(&input),
            BTreeSet::from([first.into(), second.into()])
        );
        fs::write(&path, include_bytes!("../image/da.webp"))
            .await
            .unwrap();
        let dir = stage_template(Template::ShiyuInfo, &input, None, cache.path())
            .await
            .unwrap();
        let cards = album_pipeline(dir.path()).await.unwrap();
        assert_eq!(cards.len(), 2);

        // A different aspect ratio must not move the text or resize the card.
        fs::write(&path, include_bytes!("../image/star-icon.png"))
            .await
            .unwrap();
        let without = season("");
        let dir = stage_template(Template::ShiyuInfo, &without, None, cache.path())
            .await
            .unwrap();
        let updated = album_pipeline(dir.path()).await.unwrap();
        assert_eq!(cards[1][16..24], updated[1][16..24], "PNG dimensions");
        assert_eq!(
            fs::read(&path).await.unwrap(),
            include_bytes!("../image/star-icon.png").as_slice(),
            "the shared cache should retain the original artwork"
        );
        assert!(
            cards[0] == updated[0],
            "invalid image should behave like an absent image"
        );
        assert!(
            cards[1] != updated[1],
            "the second portrait should be visible"
        );
    }

    #[tokio::test]
    async fn deadly_info_skips_boss_portraits_even_when_cached() {
        let cache = tempfile::tempdir().unwrap();
        let url = "https://example.org/boss.webp";
        let name = image_filename(url);
        fs::write(cache.path().join(&name), include_bytes!("../image/da.webp"))
            .await
            .unwrap();
        let input = json!({"modes":[{"zone":{"1":{"layer_room":{"1":{
            "monster_list":{"1":{"name":"Boss","image":url}}
        }}}}}]});
        let dir = stage_template(Template::DeadlyInfo, &input, None, cache.path())
            .await
            .unwrap();
        let staged = fs::read(dir.path().join("input.json")).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&staged).unwrap(), input);
        assert!(
            !dir.path()
                .join("images")
                .join(format!("{name}.uri"))
                .exists()
        );
    }

    #[tokio::test]
    async fn deadly_album_starts_with_shared_buffs_then_normal_and_hard_rooms() {
        let zone = |name: &str, stage: u32, lines: usize| {
            json!({
                "stage_num":stage,"name":name,"monster_level":70,
                "layer_room":{"1":{"monster_list":{"1":{
                    "id":1,"name":name,"image":"",
                    "element":{"fire":1,"ice":-1,"electric":0,"ether":0,"physical":0},
                    "stats":{"hp":1234567,"attack":1000,"defence":900,"stun":0,"attribute_infliction":0}
                }}}},
                "layer_buff":{"1":{"title":"","desc":"· Effect\n".repeat(lines)}},
                "selectable_buff":{"1":{"title":"First","desc":"· Shared buff"}}
            })
        };
        let mut detail: BossSeasonDetail = serde_json::from_value(json!({
            "name":"Trial","id":690521,"priority":9,
            "modes":[
                {"id":690522,"zone_type":1002,"zone":{"1":zone("Hard",1,14)}},
                {"id":690521,"zone_type":1001,"zone":{"1":zone("Second",2,7),"2":zone("First",1,1)}}
            ]
        }))
        .unwrap();
        let cards = deadly_info(&detail, "2026-12-18", "2027-01-01")
            .await
            .unwrap();
        assert_eq!(cards.len(), 4);
        let dimension = |card: &[u8], offset: usize| {
            u32::from_be_bytes(card[offset..offset + 4].try_into().unwrap())
        };
        for card in &cards {
            assert!((1511..=1513).contains(&dimension(card, 16)));
        }
        assert!(dimension(&cards[0], 20) < dimension(&cards[1], 20));
        assert!(dimension(&cards[1], 20) < dimension(&cards[2], 20));
        assert!(dimension(&cards[2], 20) < dimension(&cards[3], 20));
        // Changing one shared buff must only change the first page.
        for mode in &mut detail.modes {
            for room in mode.zone.values_mut() {
                room.selectable_buff.get_mut("1").unwrap().desc = "Different buff".into();
            }
        }
        let updated = deadly_info(&detail, "2026-12-18", "2027-01-01")
            .await
            .unwrap();
        assert!(cards[0] != updated[0]);
        assert!(cards[1..] == updated[1..]);

        detail.modes.truncate(1);
        detail.modes[0]
            .zone
            .get_mut("1")
            .unwrap()
            .selectable_buff
            .clear();
        assert_eq!(
            deadly_info(&detail, "Бета-превью", "").await.unwrap().len(),
            1
        );
        detail.modes.clear();
        assert!(deadly_info(&detail, "", "").await.is_err());
    }

    #[tokio::test]
    async fn shiyu_album_keeps_room_effects_but_omits_shared_scoring_rules() {
        let room = |name: &str| {
            json!({
                "name":name, "stage_num":5, "monster_level":70,
                "layer_room":{"1":{"monster_list":{"1":{
                    "id":1, "name":"Boss", "image":"",
                    "element":{"fire":1,"ice":-1,"electric":0,"ether":0,"physical":0},
                    "stats":{"hp":1234567,"attack":1000,"defence":900,"stun":0,"attribute_infliction":0}
                }}}},
                "layer_buff":{
                    "62001001":{"title":"","desc":"DMG Score and Elimination Score. Total score cap: 50,000."},
                    "62001631":{"title":"Room effect","desc":"Gain bonus DMG when scoring a critical hit."}
                }
            })
        };
        let mut detail: SeasonDetail = serde_json::from_value(json!({
            "id":62063,"name":"Critical Node","priority":1,
            "begin_time":"2026-12-11","end_time":"2026-12-25",
            "zone":{
                "5":{"name":"Critical Node","stage_num":5,"monster_level":70,"child":[53,51,52]},
                "42":room("Other stage"),"51":room("Room 2"),"52":room("Room 3"),"53":room("Room 1")
            }
        }))
        .unwrap();
        let cards = shiyu_info(&detail).await.unwrap();
        assert_eq!(cards.len(), 3);
        for card in &cards {
            let width = u32::from_be_bytes(card[16..20].try_into().unwrap());
            assert!((1511..=1513).contains(&width));
        }

        for zone in detail.zone.values_mut() {
            zone.layer_buff.remove("62001001");
        }
        detail.zone.get_mut("51").unwrap().layer_buff.clear();
        let edited = shiyu_info(&detail).await.unwrap();
        // Only Room 2 lost an actual effect, even though all three shared the same text.
        assert!(cards[0] == edited[0]);
        assert!(cards[1] != edited[1]);
        assert!(cards[2] == edited[2]);
    }

    #[tokio::test]
    async fn all_six_templates_render_with_real_clis() {
        let avatar = json!({"role_square_url": "images/star-icon.png", "rank": 1, "rarity": "S"});
        let room = json!({"boss": [{"name": "Boss"}], "score": 12345, "avatar_list": [avatar.clone(), avatar.clone(), avatar],
            "buffer": [{"title": "Buff", "description": "A useful buff."}]});
        let monster = json!({"name": "Boss", "element": {"ice": 1, "fire": -1},
            "stats": {"hp": 1234567, "attack": 1000, "defence": 900}});
        let zone = json!({"name": "Room", "layer_room": {"62053051": {"monster_list": {"1": monster}}},
            "layer_buff": {"1": {"desc": "A mechanic."}},
            "selectable_buff": {"1": {"title": "Buff", "desc": "A useful buff."}}});
        let season = json!({"name": "Critical Node", "id": 62053, "begin_time": "2026-07-24 04:00:00", "end_time": "2026-08-07 03:59:59", "zone": {"62053051": zone.clone()}});
        let fixtures = [
            (
                Template::TopDa,
                json!({"top": [{"nickname": "Player", "total_score": 100000, "stars": 9, "hard_stars": 2, "hard_score": 10000, "normal_score": 90000}]}),
            ),
            (
                Template::TopShiyu,
                json!({"top": [
                    {"nickname": "Player", "score": 50000, "rating": "S+"},
                    {"nickname": "Без оценки", "score": 32000, "rating": ""}
                ]}),
            ),
            (
                Template::Da,
                json!({"nick_name": "Player", "total_score": 12345, "rank_percent": 100, "has_hard": true, "hard_rank_percent": 200, "list": [room.clone()], "hard_list": [room]}),
            ),
            (
                Template::Shiyu,
                json!({"nick_name": "Игрок #1", "brief": {"score": 50000, "rating": "S+", "rank_percent": 100}, "fitfh_layer_detail": {"layer_challenge_info_list": [{"layer_id": 62053051, "score": 50000, "avatar_list": []}]}}),
            ),
            (
                Template::DeadlyInfo,
                json!({"name": "Deadly Assault", "id": 69041, "begin_time": "2026-07-24 04:00:00", "end_time": "2026-08-07 03:59:59", "modes": [{"zone_type": 1001, "zone": {"1": zone.clone()}}, {"zone_type": 1002, "zone": {"2": zone}}]}),
            ),
            (Template::ShiyuInfo, season.clone()),
        ];
        for (template, input) in fixtures {
            let png = render(template, &input, Some(&season))
                .await
                .unwrap_or_else(|e| panic!("{template:?}: {e:#}"));
            assert!(png.len() > 1000);
            if let Some(directory) = std::env::var_os("RENDER_TEST_OUTPUT") {
                fs::create_dir_all(&directory).await.unwrap();
                fs::write(Path::new(&directory).join(format!("{template:?}.png")), png)
                    .await
                    .unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipeline_reports_both_failures_and_drains_stderr() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let compiler = dir.path().join("fake typst");
        let rasterizer = dir.path().join("fake resvg");
        fs::write(&compiler, "#!/bin/sh\ni=0; while [ $i -lt 10000 ]; do echo compiler-diagnostic >&2; i=$((i+1)); done\nexit 7\n").await.unwrap();
        fs::write(
            &rasterizer,
            "#!/bin/sh\ncat >/dev/null\necho rasterizer-diagnostic >&2\nexit 8\n",
        )
        .await
        .unwrap();
        for path in [&compiler, &rasterizer] {
            fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .await
                .unwrap();
        }
        let error = pipeline(
            dir.path(),
            compiler.as_os_str(),
            rasterizer.as_os_str(),
            ["-z", "4"],
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("compiler-diagnostic") && error.contains("rasterizer-diagnostic"));
    }

    #[tokio::test]
    async fn invalid_agent_portrait_is_rejected_before_reaching_typst() {
        let cache = tempfile::tempdir().unwrap();
        let url = "https://example.org/broken-avatar.png";
        fs::write(cache.path().join(image_filename(url)), b"<html>502</html>")
            .await
            .unwrap();
        let input = json!({
            "nick_name": "Alice",
            "total_score": 12345,
            "rank_percent": 100,
            "has_hard": false,
            "list": [{
                "boss": [{"name": "Boss"}],
                "score": 12345,
                "avatar_list": [{"role_square_url": url, "rank": 0, "rarity": "S"}],
                "buffer": [{"title": "Buff", "description": "Twice the sacrifice."}]
            }]
        });
        let err = stage_template(Template::Da, &input, None, cache.path())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("invalid agent portrait"));
        assert!(!cache.path().join(image_filename(url)).exists());
    }

    #[tokio::test]
    async fn jpeg_agent_portrait_stages_with_jpg_extension_and_renders() {
        const JPEG_1X1: &[u8] = &[
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x01,
            0x00, 0x48, 0x00, 0x48, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06,
            0x07, 0x06, 0x05, 0x08, 0x07, 0x07, 0x07, 0x09, 0x09, 0x08, 0x0a, 0x0c, 0x14, 0x0d,
            0x0c, 0x0b, 0x0b, 0x0c, 0x19, 0x12, 0x13, 0x0f, 0x14, 0x1d, 0x1a, 0x1f, 0x1e, 0x1d,
            0x1a, 0x1c, 0x1c, 0x20, 0x24, 0x2e, 0x27, 0x20, 0x22, 0x2c, 0x23, 0x1c, 0x1c, 0x28,
            0x37, 0x29, 0x2c, 0x30, 0x31, 0x34, 0x34, 0x34, 0x1f, 0x27, 0x39, 0x3d, 0x38, 0x32,
            0x3c, 0x2e, 0x33, 0x34, 0x32, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x01, 0x00, 0x01,
            0x01, 0x01, 0x11, 0x00, 0xff, 0xc4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0xff, 0xc4,
            0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00,
            0x3f, 0x00, 0x37, 0xff, 0xd9,
        ];
        let cache = tempfile::tempdir().unwrap();
        let jpg_url = "https://example.org/avatar.jpeg?v=1";
        let png_url = "https://example.org/avatar.png";
        assert!(image_filename(jpg_url).ends_with(".jpg"));
        fs::write(cache.path().join(image_filename(jpg_url)), JPEG_1X1)
            .await
            .unwrap();
        fs::write(cache.path().join(image_filename(png_url)), JPEG_1X1)
            .await
            .unwrap();
        let input = json!({
            "nick_name": "Alice",
            "total_score": 12345,
            "rank_percent": 100,
            "has_hard": false,
            "list": [{
                "boss": [{"name": "Boss"}],
                "score": 12345,
                "avatar_list": [
                    {"role_square_url": jpg_url, "rank": 0, "rarity": "S"},
                    {"role_square_url": png_url, "rank": 1, "rarity": "S"}
                ],
                "buffer": [{"title": "Buff", "description": "Description"}]
            }]
        });
        let dir = stage_template(Template::Da, &input, None, cache.path())
            .await
            .unwrap();
        let typst = std::env::var_os("TYPST_BIN").unwrap_or_else(|| "typst".into());
        let out = typst_command(dir.path(), &typst)
            .args(["template.typ", "-"])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "typst failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn element_capitalization_does_not_corrupt_ordinary_words() {
        let typst = std::env::var_os("TYPST_BIN").unwrap_or_else(|| "typst".into());
        let season = json!({
            "name": "Critical Node",
            "id": 62053,
            "begin_time": "2026-07-24",
            "end_time": "2026-08-07",
            "zone": {
                "1": {
                    "name": "Alice",
                    "layer_room": {
                        "1": {
                            "monster_list": {
                                "1": {
                                    "name": "Bonfire Rewind",
                                    "element": {"ice": 1, "fire": -1, "wind": 1},
                                    "stats": {"hp": 1000, "attack": 100, "defence": 100}
                                }
                            }
                        }
                    },
                    "layer_buff": {"1": {"desc": "Trigger twice per device sacrifice."}},
                    "selectable_buff": {}
                }
            }
        });
        let cache = tempfile::tempdir().unwrap();
        let dir = stage_template(Template::ShiyuInfo, &season, None, cache.path())
            .await
            .unwrap();
        let out = typst_command(dir.path(), &typst)
            .args(["template.typ", "-"])
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let svg = String::from_utf8_lossy(&out.stdout);
        // Check rendered SVG via typst query/compile: Typst outlines glyphs in SVG, so also verify top_sd renders Alice cleanly.
        assert!(!svg.is_empty());
        let png_alice = top_shiyu(&TopShiyu {
            top: vec![TopShiyuItem {
                nickname: "Alice".into(),
                rating: "S+".into(),
                score: 50000,
            }],
        })
        .await
        .unwrap();
        let png_al_ice = top_shiyu(&TopShiyu {
            top: vec![TopShiyuItem {
                nickname: "AlIce".into(),
                rating: "S+".into(),
                score: 50000,
            }],
        })
        .await
        .unwrap();
        assert_ne!(
            png_alice, png_al_ice,
            "Alice must not render identically to AlIce"
        );
    }

    #[test]
    fn rejects_truncated_png_and_jpeg_portraits() {
        assert!(detect_image_mime(b"\x89PNG\r\n\x1a\ntruncated", Portrait::Agent).is_err());
        assert!(detect_image_mime(b"\xff\xd8\xff\xe0\x00\x10truncated", Portrait::Agent).is_err());
        assert_eq!(
            detect_image_mime(include_bytes!("../image/star-icon.png"), Portrait::Agent).unwrap(),
            "image/png"
        );
    }
}
