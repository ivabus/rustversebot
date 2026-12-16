use anyhow::Context;
use nanoka::{NanokaClient, calendar::indexed_season, types::AnySeasonDetail};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let season_id = args
        .next()
        .context("usage: render_season <season-id> <output.png>")?
        .parse::<u64>()
        .context("season ID must be numeric")?;
    let output = args
        .next()
        .context("usage: render_season <season-id> <output.png>")?;
    anyhow::ensure!(args.next().is_none(), "too many arguments");

    let client = NanokaClient::new();
    let detail = client
        .get_detail_resolved(season_id)
        .await
        .with_context(|| format!("fetching resolved season {season_id}"))?;
    let kind = detail.endgame_type();
    let id = season_id.to_string();
    let seasons = client.get_seasons_by_type(kind).await?;
    let season = seasons
        .get(&id)
        .and_then(|meta| indexed_season(&id, meta, kind, meta.sort))
        .context("season metadata is missing or invalid")?;
    let (begin, end) = rustverse_images::season_dates(&season);
    let cards = match detail {
        AnySeasonDetail::Shiyu(mut detail) => {
            detail.begin_time = Some(begin);
            detail.end_time = Some(end);
            rustverse_images::shiyu_info(&detail).await?
        }
        AnySeasonDetail::Boss(detail) => {
            rustverse_images::deadly_info(&detail, &begin, &end).await?
        }
    };
    let output = std::path::Path::new(&output);
    let stem = output
        .file_stem()
        .context("invalid output path")?
        .to_string_lossy();
    for (index, png) in cards.into_iter().enumerate() {
        let path = if index == 0 {
            output.to_owned()
        } else {
            output.with_file_name(format!("{stem}-{:02}.png", index + 1))
        };
        std::fs::write(&path, png).with_context(|| format!("writing {}", path.display()))?;
        println!("{}", path.display());
    }
    Ok(())
}
