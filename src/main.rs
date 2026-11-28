mod extract;
mod format;

use crate::extract::{extract_file, normalize_lang};
use clap::Parser;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use walkdir::WalkDir;

#[derive(Debug, Parser)]
#[command(
    name = "subextract",
    about = "Pure-Rust MKV subtitle pre-extractor for Jellyfin/Infuse"
)]
struct Args {
    /// Comma-separated root directories to scan for .mkv files.
    #[arg(
        long,
        env = "MEDIA_DIRS",
        value_delimiter = ',',
        default_value = "/media/movies,/media/tv"
    )]
    media_dirs: Vec<PathBuf>,

    /// Comma-separated languages to extract (ISO 639-1/2, normalized).
    #[arg(
        long,
        env = "LANGUAGES",
        value_delimiter = ',',
        default_value = "fr,en"
    )]
    languages: Vec<String>,

    /// Scan and log what would be extracted without writing files.
    #[arg(long, env = "DRY_RUN", default_value_t = false)]
    dry_run: bool,

    /// Optional cap on how many files with missing subtitles to process per run (0 = unlimited).
    #[arg(long, env = "MAX_FILES", default_value_t = 0)]
    max_files: usize,

    /// Optional Jellyfin base URL to trigger a library refresh when new subtitles were extracted.
    #[arg(long, env = "JELLYFIN_URL")]
    jellyfin_url: Option<String>,

    /// Optional Jellyfin API token for triggering library refresh.
    #[arg(long, env = "JELLYFIN_TOKEN")]
    jellyfin_token: Option<String>,
}

async fn refresh_jellyfin(url: &str, token: &str) {
    let endpoint = format!("{}/Library/Refresh", url.trim_end_matches('/'));
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            warn!(error = %err, "failed to build HTTP client for Jellyfin refresh");
            return;
        }
    };
    let auth = format!("MediaBrowser Token=\"{token}\"");
    match client
        .post(&endpoint)
        .header("Authorization", auth)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            info!("triggered Jellyfin library refresh");
        }
        Ok(resp) => {
            warn!(status = %resp.status(), "Jellyfin library refresh returned non-2xx");
        }
        Err(err) => {
            warn!(error = %err, "failed to call Jellyfin library refresh");
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let target_langs: HashSet<String> = args
        .languages
        .iter()
        .map(|l| normalize_lang(l))
        .filter(|l| !l.is_empty())
        .collect();

    let started = Instant::now();
    info!(
        dirs = ?args.media_dirs,
        languages = ?target_langs,
        dry_run = args.dry_run,
        max_files = args.max_files,
        "starting subextract"
    );

    let mut mkvs_scanned = 0usize;
    let mut files_modified = 0usize;
    let mut tracks_extracted = 0usize;
    let mut skipped_existing = 0usize;
    let mut errors = 0usize;

    for root in &args.media_dirs {
        if !root.exists() {
            warn!(dir = %root.display(), "media directory does not exist, skipping");
            continue;
        }
        for entry in WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let is_mkv = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("mkv"))
                .unwrap_or(false);
            if !is_mkv {
                continue;
            }

            mkvs_scanned += 1;
            match extract_file(path, &target_langs, args.dry_run) {
                Ok(report) => {
                    skipped_existing += report.skipped_existing;
                    if report.tracks_extracted > 0 {
                        files_modified += 1;
                        tracks_extracted += report.tracks_extracted;
                        if args.max_files > 0 && files_modified >= args.max_files {
                            info!(
                                max_files = args.max_files,
                                "reached MAX_FILES cap, stopping"
                            );
                            break;
                        }
                    }
                }
                Err(err) => {
                    errors += 1;
                    warn!(file = %path.display(), error = %err, "failed to process MKV");
                }
            }
        }
        if args.max_files > 0 && files_modified >= args.max_files {
            break;
        }
    }

    info!(
        mkvs_scanned,
        files_modified,
        tracks_extracted,
        skipped_existing,
        errors,
        elapsed_secs = started.elapsed().as_secs(),
        "subextract completed"
    );

    if !args.dry_run
        && tracks_extracted > 0
        && let (Some(url), Some(token)) =
            (args.jellyfin_url.as_deref(), args.jellyfin_token.as_deref())
        && !url.is_empty()
        && !token.is_empty()
    {
        refresh_jellyfin(url, token).await;
    }

    Ok(())
}
