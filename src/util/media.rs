use crate::util::shared_temp::{
    create_shared_temp_path, get_shared_temp_dir, prepare_shared_temp_file,
};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use url::Url;

static MEDIA_SEQ: AtomicU64 = AtomicU64::new(0);

static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (compatible; ZaloTGBridge/1.0)")
        .build()
        .expect("failed to build reqwest client")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Image,
    Video,
    Document,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpriteSheetLayout {
    pub frames_per_row: u32,
    pub total_frames: u32,
    pub cols: u32,
    pub rows: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub fps: u32,
}

pub fn tmp_dir() -> PathBuf {
    get_shared_temp_dir("zalo-tg")
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn unique_download_path(base_name: &str) -> PathBuf {
    let seq = MEDIA_SEQ.fetch_add(1, Ordering::Relaxed);
    tmp_dir().join(format!(
        "{}_{}_{seq}_{base_name}",
        now_ms(),
        std::process::id()
    ))
}

pub fn sanitize_file_name(file_name: &str, fallback: Option<&str>) -> String {
    let mut cleaned = String::with_capacity(file_name.len());
    for ch in file_name.chars() {
        if matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (ch as u32) <= 0x1F
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    if !cleaned.is_empty() && cleaned.chars().all(|c| c == '.') {
        cleaned = "_".to_string();
    }
    let trimmed = cleaned.trim();
    let bounded: String = trimmed.chars().take(180).collect();
    if bounded.is_empty() {
        fallback
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("download_{}", now_ms()))
    } else {
        bounded
    }
}

pub async fn download_to_temp(
    url: &str,
    file_name: Option<&str>,
    retries: usize,
) -> Result<PathBuf> {
    if retries < 1 {
        bail!("retries must be an integer >= 1");
    }
    let dir = tmp_dir();
    tokio::fs::create_dir_all(&dir).await?;

    if url.starts_with("file:") {
        let parsed = Url::parse(url).context("invalid file URL")?;
        let src_path = parsed
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("invalid file URL path: {url}"))?;
        let src_base = src_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let base_name = sanitize_file_name(file_name.unwrap_or(src_base), None);
        let dest_path = unique_download_path(&base_name);
        if let Err(err) = tokio::fs::copy(&src_path, &dest_path).await {
            if err.kind() == std::io::ErrorKind::NotFound {
                bail!(
                    "Local Bot API file is not visible to the bridge: {}. \
                     Mount TELEGRAM_WORK_DIR at the same absolute path in both processes.",
                    src_path.display()
                );
            }
            return Err(err.into());
        }
        return Ok(dest_path);
    }

    let default_name = format!("download_{}", now_ms());
    let base_name = sanitize_file_name(file_name.unwrap_or(&default_name), None);

    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..retries {
        if attempt > 0 {
            let backoff_ms = 500u64 * (attempt as u64) * (attempt as u64);
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }

        let file_path = unique_download_path(&base_name);
        let res = async {
            let resp = HTTP_CLIENT.get(url).send().await?.error_for_status()?;
            let mut stream = resp.bytes_stream();
            let mut file = tokio::fs::File::create(&file_path).await?;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk?;
                file.write_all(&bytes).await?;
            }
            file.flush().await?;
            let meta = tokio::fs::metadata(&file_path).await?;
            if meta.len() == 0 {
                let _ = tokio::fs::remove_file(&file_path).await;
                bail!("Downloaded file is empty: {url}");
            }
            Ok::<PathBuf, anyhow::Error>(file_path.clone())
        }
        .await;

        match res {
            Ok(p) => return Ok(p),
            Err(err) => {
                let _ = tokio::fs::remove_file(&file_path).await;
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Failed to download {url}")))
}

pub async fn download_to_temp_from_candidates(
    urls: &[String],
    file_name: Option<&str>,
    retries: usize,
) -> Result<PathBuf> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for u in urls {
        let trimmed = u.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            candidates.push(trimmed.to_string());
        }
    }
    if candidates.is_empty() {
        bail!("No media URL candidates were provided");
    }

    let mut errors = Vec::new();
    for url in &candidates {
        match download_to_temp(url, file_name, retries).await {
            Ok(path) => return Ok(path),
            Err(err) => errors.push(err.to_string()),
        }
    }

    bail!(
        "Failed to download media from {} URL candidate(s): {}",
        candidates.len(),
        errors.join("; ")
    )
}

pub async fn clean_temp(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

pub async fn run_with_concurrency<T, F, Fut, R>(
    items: Vec<T>,
    concurrency: usize,
    worker: F,
) -> Vec<Result<R>>
where
    F: Fn(T, usize) -> Fut,
    Fut: Future<Output = Result<R>>,
{
    let total = items.len();
    if total == 0 {
        return Vec::new();
    }
    let limit = concurrency.max(1);
    let mut results: Vec<Option<Result<R>>> = (0..total).map(|_| None).collect();

    let mut stream = futures_util::stream::iter(items.into_iter().enumerate())
        .map(|(idx, item)| {
            let fut = worker(item, idx);
            async move { (idx, fut.await) }
        })
        .buffer_unordered(limit);

    while let Some((idx, res)) = stream.next().await {
        results[idx] = Some(res);
    }

    results
        .into_iter()
        .map(|opt| opt.expect("missing task result"))
        .collect()
}

pub fn telegram_media_batches<T: Clone>(items: &[T], max_batch_size: usize) -> Vec<Vec<T>> {
    assert!(
        max_batch_size >= 2,
        "max_batch_size must be an integer >= 2"
    );
    items.chunks(max_batch_size).map(|c| c.to_vec()).collect()
}

pub fn get_sprite_sheet_layout(
    sheet_width: u32,
    sheet_height: u32,
    duration_ms: u32,
    frame_count_hint: Option<u32>,
) -> SpriteSheetLayout {
    assert!(
        sheet_width >= 1 && sheet_height >= 1,
        "Sprite dimensions must be positive integers"
    );
    let dur = if duration_ms == 0 {
        100
    } else {
        duration_ms.clamp(20, 1_000)
    };
    let fps = (1_000 / dur).max(1);

    let requested = frame_count_hint.filter(|&n| n > 1).unwrap_or(0);
    if requested > 1 && sheet_width % requested == 0 {
        return SpriteSheetLayout {
            frames_per_row: requested,
            total_frames: requested,
            cols: requested,
            rows: 1,
            frame_width: sheet_width / requested,
            frame_height: sheet_height,
            fps,
        };
    }
    if requested > 1 && sheet_height % requested == 0 {
        return SpriteSheetLayout {
            frames_per_row: 1,
            total_frames: requested,
            cols: 1,
            rows: requested,
            frame_width: sheet_width,
            frame_height: sheet_height / requested,
            fps,
        };
    }

    if sheet_width > sheet_height && sheet_width % sheet_height == 0 {
        let frames = sheet_width / sheet_height;
        return SpriteSheetLayout {
            frames_per_row: frames,
            total_frames: frames,
            cols: frames,
            rows: 1,
            frame_width: sheet_height,
            frame_height: sheet_height,
            fps,
        };
    }
    if sheet_height > sheet_width && sheet_height % sheet_width == 0 {
        let frames = sheet_height / sheet_width;
        return SpriteSheetLayout {
            frames_per_row: 1,
            total_frames: frames,
            cols: 1,
            rows: frames,
            frame_width: sheet_width,
            frame_height: sheet_width,
            fps,
        };
    }

    SpriteSheetLayout {
        frames_per_row: 1,
        total_frames: 1,
        cols: 1,
        rows: 1,
        frame_width: sheet_width,
        frame_height: sheet_height,
        fps,
    }
}

async fn run_ffmpeg(args: &[&str], label: &str) -> Result<()> {
    let out = Command::new("ffmpeg")
        .args(args)
        .output()
        .await
        .with_context(|| format!("failed to spawn ffmpeg for {label}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: String = stderr
            .trim()
            .chars()
            .rev()
            .take(500)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        bail!("ffmpeg {label} exit {:?}: {tail}", out.status.code());
    }
    Ok(())
}

pub async fn convert_sprite_sheet_to_gif(
    input_path: &Path,
    duration_ms: u32,
    frame_count_hint: Option<u32>,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(tmp_dir()).await?;
    let (w, h) =
        image::image_dimensions(input_path).context("Cannot read sticker sprite dimensions")?;
    let layout = get_sprite_sheet_layout(w, h, duration_ms, frame_count_hint);
    if layout.total_frames < 2 {
        bail!("Sticker sprite does not contain multiple frames");
    }

    let dur = if duration_ms == 0 {
        100
    } else {
        duration_ms.clamp(20, 1_000)
    };
    let frame_rate = format!("{:.6}", 1_000.0 / dur as f64);
    let position = if layout.rows == 1 {
        format!(
            "x='mod(n\\,{})*{}':y=0",
            layout.total_frames, layout.frame_width
        )
    } else {
        format!(
            "x=0:y='mod(n\\,{})*{}'",
            layout.total_frames, layout.frame_height
        )
    };
    let crop = format!(
        "crop={}:{}:{position},format=rgba",
        layout.frame_width, layout.frame_height
    );
    let output_path = create_shared_temp_path("zalo-tg", "zalo_sticker", ".gif");
    let frames_str = layout.total_frames.to_string();
    let in_str = input_path.to_string_lossy();
    let out_str = output_path.to_string_lossy();

    run_ffmpeg(
        &[
            "-y",
            "-loop",
            "1",
            "-framerate",
            &frame_rate,
            "-i",
            &in_str,
            "-vf",
            &crop,
            "-frames:v",
            &frames_str,
            "-loop",
            "0",
            &out_str,
        ],
        "sprite conversion",
    )
    .await?;
    prepare_shared_temp_file(&output_path);
    Ok(output_path)
}

pub async fn convert_to_m4a(input_path: &Path) -> Result<PathBuf> {
    tokio::fs::create_dir_all(tmp_dir()).await?;
    let output_path = create_shared_temp_path("zalo-tg", "voice", ".m4a");
    let in_str = input_path.to_string_lossy();
    let out_str = output_path.to_string_lossy();
    run_ffmpeg(
        &[
            "-y",
            "-i",
            &in_str,
            "-c:a",
            "aac",
            "-profile:a",
            "aac_low",
            "-b:a",
            "64k",
            "-ac",
            "1",
            "-ar",
            "44100",
            "-movflags",
            "+faststart",
            "-vn",
            &out_str,
        ],
        "m4a",
    )
    .await?;
    prepare_shared_temp_file(&output_path);
    Ok(output_path)
}

pub async fn convert_webm_to_gif(input_path: &Path) -> Result<PathBuf> {
    tokio::fs::create_dir_all(tmp_dir()).await?;
    let output_path = create_shared_temp_path("zalo-tg", "sticker", ".gif");
    let palette_pass = create_shared_temp_path("zalo-tg", "palette", ".png");
    let in_str = input_path.to_string_lossy();
    let pal_str = palette_pass.to_string_lossy();
    let out_str = output_path.to_string_lossy();

    let res = async {
        run_ffmpeg(
            &[
                "-y",
                "-i",
                &in_str,
                "-vf",
                "scale=min(512\\,iw):-2:flags=lanczos,format=rgba,palettegen=stats_mode=diff:reserve_transparent=1",
                &pal_str,
            ],
            "palettegen",
        )
        .await?;
        run_ffmpeg(
            &[
                "-y",
                "-i",
                &in_str,
                "-i",
                &pal_str,
                "-lavfi",
                "scale=min(512\\,iw):-2:flags=lanczos,format=rgba[x];[x][1:v]paletteuse=dither=sierra2_4a:alpha_threshold=128",
                &out_str,
            ],
            "paletteuse",
        )
        .await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    let _ = tokio::fs::remove_file(&palette_pass).await;
    res?;
    prepare_shared_temp_file(&output_path);
    Ok(output_path)
}

pub async fn convert_sticker_to_png(input_path: &Path) -> Result<PathBuf> {
    tokio::fs::create_dir_all(tmp_dir()).await?;
    let input = input_path.to_path_buf();
    let output_path = create_shared_temp_path("zalo-tg", "telegram_sticker", ".png");
    let out_clone = output_path.clone();

    tokio::task::spawn_blocking(move || -> Result<()> {
        let img = image::ImageReader::open(&input)
            .context("Cannot open static sticker")?
            .with_guessed_format()
            .context("Cannot guess static sticker format")?
            .decode()
            .context("Cannot decode static sticker")?;
        let rgba = img.to_rgba8();
        if rgba.width() == 0 || rgba.height() == 0 {
            bail!("Cannot read static sticker dimensions");
        }
        rgba.save_with_format(&out_clone, image::ImageFormat::Png)
            .context("Cannot write PNG sticker")?;
        Ok(())
    })
    .await??;

    prepare_shared_temp_file(&output_path);
    Ok(output_path)
}

pub async fn extract_video_thumbnail(video_path: &Path) -> Result<PathBuf> {
    tokio::fs::create_dir_all(tmp_dir()).await?;
    let output_path = create_shared_temp_path("zalo-tg", "thumb", ".jpg");
    let in_str = video_path.to_string_lossy();
    let out_str = output_path.to_string_lossy();
    run_ffmpeg(
        &[
            "-y",
            "-i",
            &in_str,
            "-vframes",
            "1",
            "-q:v",
            "5",
            "-vf",
            "scale='min(720,iw)':-2",
            &out_str,
        ],
        "thumb",
    )
    .await?;
    prepare_shared_temp_file(&output_path);
    Ok(output_path)
}

pub fn detect_media_type(file_name_or_url: &str) -> MediaType {
    let lower = file_name_or_url.to_ascii_lowercase();
    let pathname = lower.split(['?', '#']).next().unwrap_or("");
    let ext = Path::new(pathname)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");

    if matches!(ext, "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp") {
        return MediaType::Image;
    }
    if matches!(ext, "mp4" | "mov" | "avi" | "mkv" | "webm" | "flv") {
        return MediaType::Video;
    }

    for seg_ext in ["jpg", "jpeg", "png", "gif", "webp"] {
        let pat = format!(".{seg_ext}");
        if has_ext_token(&lower, &pat) {
            return MediaType::Image;
        }
    }
    for seg_ext in ["mp4", "mov", "avi", "mkv", "webm"] {
        let pat = format!(".{seg_ext}");
        if has_ext_token(&lower, &pat) {
            return MediaType::Video;
        }
    }

    MediaType::Document
}

fn has_ext_token(lower: &str, dot_ext: &str) -> bool {
    let mut start = 0;
    while let Some(idx) = lower[start..].find(dot_ext) {
        let after = start + idx + dot_ext.len();
        if after == lower.len() || matches!(lower.as_bytes()[after], b'?' | b'#') {
            return true;
        }
        start += idx + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_file_name_keeps_unicode_and_bounds_length() {
        assert_eq!(
            sanitize_file_name("Hồ sơ/2026:\"x\"?.pdf", None),
            "Hồ sơ_2026__x__.pdf"
        );
        assert_eq!(
            sanitize_file_name("Phân công \"vội đại\"/2026?.pdf", None),
            "Phân công _vội đại__2026_.pdf"
        );
        assert_eq!(sanitize_file_name("...", None), "_");
        assert_eq!(
            sanitize_file_name("   ", Some("fallback.bin")),
            "fallback.bin"
        );
        assert_eq!(
            sanitize_file_name(&"a".repeat(500), None).chars().count(),
            180
        );
    }

    #[test]
    fn telegram_media_batches_splits_correctly() {
        let empty: Vec<i32> = Vec::new();
        assert!(telegram_media_batches(&empty, 10).is_empty());
        assert_eq!(telegram_media_batches(&[1, 2], 2), vec![vec![1, 2]]);
        assert_eq!(
            telegram_media_batches(&[1, 2, 3], 2),
            vec![vec![1, 2], vec![3]]
        );
        let eleven: Vec<i32> = (1..=11).collect();
        let batches = telegram_media_batches(&eleven, 10);
        assert_eq!(
            batches.iter().map(|b| b.len()).collect::<Vec<_>>(),
            vec![10, 1]
        );
    }

    #[test]
    #[should_panic(expected = "max_batch_size")]
    fn telegram_media_batches_rejects_one() {
        let _ = telegram_media_batches(&[1], 1);
    }

    #[test]
    fn sprite_sheet_layout_resolves_horizontal_and_vertical() {
        let h = get_sprite_sheet_layout(650, 130, 100, Some(5));
        assert_eq!(h.total_frames, 5);
        assert_eq!(h.frame_width, 130);
        assert_eq!(h.frame_height, 130);
        assert_eq!(h.cols, 5);
        assert_eq!(h.rows, 1);

        let v = get_sprite_sheet_layout(130, 520, 100, Some(4));
        assert_eq!(v.total_frames, 4);
        assert_eq!(v.frame_width, 130);
        assert_eq!(v.frame_height, 130);
        assert_eq!(v.cols, 1);
        assert_eq!(v.rows, 4);

        assert_eq!(get_sprite_sheet_layout(390, 130, 100, None).total_frames, 3);
        assert_eq!(get_sprite_sheet_layout(130, 130, 100, None).total_frames, 1);
    }

    #[test]
    fn detect_media_type_handles_case_query_and_unknown() {
        assert_eq!(detect_media_type("PHOTO.JPG?token=1"), MediaType::Image);
        assert_eq!(detect_media_type("clip.WebM#x"), MediaType::Video);
        assert_eq!(detect_media_type("archive.zip"), MediaType::Document);
        assert_eq!(
            detect_media_type("https://x/y.png?download=.bin"),
            MediaType::Image
        );
    }

    #[tokio::test]
    async fn download_to_temp_copies_file_urls_and_falls_back() {
        let dir = std::env::temp_dir().join(format!("zalo-tg-media-test-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let src = dir.join("nguồn.txt");
        tokio::fs::write(&src, b"payload").await.unwrap();

        let file_url = Url::from_file_path(&src).unwrap().to_string();
        let copied = download_to_temp(&file_url, Some("../unsafe?.txt"), 3)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read_to_string(&copied).await.unwrap(), "payload");
        assert_ne!(copied, src);
        clean_temp(&copied).await;

        let missing = Url::from_file_path(dir.join("missing.webm"))
            .unwrap()
            .to_string();
        let err = download_to_temp(&missing, Some("sticker.webm"), 3)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Local Bot API file is not visible"));
        assert!(err.contains("same absolute path"));

        assert!(download_to_temp("https://invalid.example/x", Some("x"), 0)
            .await
            .is_err());

        let fallback = dir.join("fallback.jpg");
        tokio::fs::write(&fallback, b"fallback-image")
            .await
            .unwrap();
        let fb_url = Url::from_file_path(&fallback).unwrap().to_string();
        let downloaded = download_to_temp_from_candidates(
            &[missing, fb_url.clone(), fb_url],
            Some("photo.jpg"),
            3,
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&downloaded).await.unwrap(),
            "fallback-image"
        );
        clean_temp(&downloaded).await;
        clean_temp(&dir.join("nonexistent")).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn convert_sticker_to_png_preserves_dimensions_and_alpha() {
        let dir = std::env::temp_dir().join(format!("zalo-tg-webp-test-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let webp_path = dir.join("sticker.webp");
        let mut rgba = image::RgbaImage::new(16, 16);
        rgba.put_pixel(4, 4, image::Rgba([255, 0, 0, 128]));
        rgba.save_with_format(&webp_path, image::ImageFormat::WebP)
            .unwrap();

        let png_path = convert_sticker_to_png(&webp_path).await.unwrap();
        let bytes = tokio::fs::read(&png_path).await.unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let (w, h) = image::image_dimensions(&png_path).unwrap();
        assert_eq!((w, h), (16, 16));
        clean_temp(&png_path).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
