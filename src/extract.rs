use crate::format::{Cue, render_ass, render_srt};
use anyhow::Context;
use flate2::read::ZlibDecoder;
use matroska_demuxer::{
    ContentCompAlgo, ContentEncodingValue, Frame, MatroskaFile, TrackEntry, TrackType,
};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

const READ_BUF_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubCodec {
    Srt,
    Ass,
}

impl SubCodec {
    pub fn from_codec_id(id: &str) -> Option<Self> {
        match id {
            "S_TEXT/UTF8" => Some(Self::Srt),
            "S_TEXT/ASS" | "S_TEXT/SSA" => Some(Self::Ass),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Ass => "ass",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubVariant {
    Normal,
    Forced,
    HearingImpaired,
}

impl SubVariant {
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Normal => "",
            Self::Forced => ".forced",
            Self::HearingImpaired => ".hi",
        }
    }
}

/// Normalize Matroska ISO 639-2 / BCP-47 language tags to compact 2-letter codes
/// matching Jellyfin / Infuse / Bazarr naming (e.g. `fre`/`fra`/`fr-FR` -> `fr`).
pub fn normalize_lang(raw: &str) -> String {
    let primary = raw
        .trim()
        .to_ascii_lowercase()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_string();
    match primary.as_str() {
        "fre" | "fra" | "fr" => "fr".to_string(),
        "eng" | "en" => "en".to_string(),
        "spa" | "es" => "es".to_string(),
        "ger" | "deu" | "de" => "de".to_string(),
        "ita" | "it" => "it".to_string(),
        "jpn" | "ja" => "ja".to_string(),
        "por" | "pt" => "pt".to_string(),
        other => other.to_string(),
    }
}

fn detect_variant(track: &TrackEntry) -> SubVariant {
    let name_lc = track.name().unwrap_or("").to_ascii_lowercase();
    if track.flag_forced() || name_lc.contains("forced") || name_lc.contains("forcé") {
        SubVariant::Forced
    } else if track.flag_hearing_impaired()
        || name_lc.contains("sdh")
        || name_lc.contains("hearing")
        || name_lc.contains("malentendant")
        || name_lc.contains(" cc")
        || name_lc == "cc"
    {
        SubVariant::HearingImpaired
    } else {
        SubVariant::Normal
    }
}

fn is_commentary(track: &TrackEntry) -> bool {
    if track.flag_commentary() {
        return true;
    }
    let name_lc = track.name().unwrap_or("").to_ascii_lowercase();
    name_lc.contains("commentary") || name_lc.contains("commentaire")
}

#[derive(Debug, Clone)]
struct PlannedTrack {
    track_number: u64,
    codec: SubCodec,
    codec_private: Option<Vec<u8>>,
    output_path: PathBuf,
    zlib_compressed: bool,
    header_strip: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
pub struct FileReport {
    pub tracks_extracted: usize,
    pub skipped_existing: usize,
}

fn has_existing_external(dir: &Path, stem: &str, lang: &str, variant: SubVariant) -> bool {
    let prefix = format!("{stem}.{lang}");
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let lc = name.to_ascii_lowercase();
        if !(lc.ends_with(".srt") || lc.ends_with(".ass") || lc.ends_with(".ssa")) {
            continue;
        }
        if !name.starts_with(&prefix) {
            continue;
        }
        // Ensure next char after `<stem>.<lang>` is `.` (avoid matching `.fr` with `.fre` inconsistently)
        let rest = &lc[prefix.len()..];
        if !rest.starts_with('.') {
            continue;
        }
        let is_forced = rest.contains(".forced.");
        let is_hi = rest.contains(".hi.") || rest.contains(".sdh.");
        let matches = match variant {
            SubVariant::Forced => is_forced,
            SubVariant::HearingImpaired => is_hi && !is_forced,
            SubVariant::Normal => !is_forced && !is_hi,
        };
        if matches {
            return true;
        }
    }
    false
}

fn decode_payload(raw: &[u8], plan: &PlannedTrack) -> anyhow::Result<Vec<u8>> {
    if plan.zlib_compressed {
        let mut decoder = ZlibDecoder::new(raw);
        let mut out = Vec::with_capacity(raw.len() * 2);
        decoder
            .read_to_end(&mut out)
            .context("zlib subtitle decompression failed")?;
        return Ok(out);
    }
    if let Some(prefix) = &plan.header_strip {
        let mut out = Vec::with_capacity(prefix.len() + raw.len());
        out.extend_from_slice(prefix);
        out.extend_from_slice(raw);
        return Ok(out);
    }
    Ok(raw.to_vec())
}

pub fn extract_file(
    mkv_path: &Path,
    target_langs: &HashSet<String>,
    dry_run: bool,
) -> anyhow::Result<FileReport> {
    let dir = mkv_path.parent().context("mkv path has no parent dir")?;
    let stem = mkv_path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("invalid UTF-8 filename")?;

    let file =
        File::open(mkv_path).with_context(|| format!("failed to open {}", mkv_path.display()))?;
    let reader = BufReader::with_capacity(READ_BUF_BYTES, file);
    let mut mkv = MatroskaFile::open(reader)
        .with_context(|| format!("failed to parse MKV header {}", mkv_path.display()))?;

    let timestamp_scale = mkv.info().timestamp_scale().get();
    let mut report = FileReport::default();

    // Pick at most one best track per (lang, variant) to avoid creating duplicates.
    let mut selected_keys: HashSet<(String, SubVariant)> = HashSet::new();
    let mut planned: HashMap<u64, PlannedTrack> = HashMap::new();

    // Prefer default tracks first when multiple tracks share the same (lang, variant).
    let mut candidates: Vec<&TrackEntry> = mkv
        .tracks()
        .iter()
        .filter(|t| t.track_type() == TrackType::Subtitle && !is_commentary(t))
        .collect();
    candidates.sort_by_key(|t| (!t.flag_default(), t.track_number().get()));

    for track in candidates {
        let Some(codec) = SubCodec::from_codec_id(track.codec_id()) else {
            continue;
        };
        let raw_lang = track
            .language_bcp47()
            .or_else(|| track.language())
            .unwrap_or("und");
        let lang = normalize_lang(raw_lang);
        if !target_langs.contains(&lang) {
            continue;
        }
        let variant = detect_variant(track);
        let key = (lang.clone(), variant);
        if !selected_keys.insert(key) {
            continue;
        }

        if has_existing_external(dir, stem, &lang, variant) {
            report.skipped_existing += 1;
            continue;
        }

        let mut zlib_compressed = false;
        let mut header_strip = None;
        let mut unsupported_encoding = false;
        if let Some(encs) = track.content_encodings() {
            for enc in encs {
                match enc.encoding() {
                    ContentEncodingValue::Compression(comp) => match comp.algo() {
                        ContentCompAlgo::Zlib => zlib_compressed = true,
                        ContentCompAlgo::Stripping => {
                            header_strip = comp.settings().map(|s| s.to_vec());
                        }
                        other => {
                            warn!(
                                file = %mkv_path.display(),
                                track = track.track_number().get(),
                                algo = ?other,
                                "skipping subtitle track with unsupported compression"
                            );
                            unsupported_encoding = true;
                        }
                    },
                    ContentEncodingValue::Encryption(_) | ContentEncodingValue::Unknown => {
                        unsupported_encoding = true;
                    }
                }
            }
        }
        if unsupported_encoding {
            continue;
        }

        let out_name = format!("{stem}.{lang}{}.{}", variant.suffix(), codec.extension());
        let output_path = dir.join(out_name);
        let track_num = track.track_number().get();
        planned.insert(
            track_num,
            PlannedTrack {
                track_number: track_num,
                codec,
                codec_private: track.codec_private().map(|b| b.to_vec()),
                output_path,
                zlib_compressed,
                header_strip,
            },
        );
    }

    if planned.is_empty() {
        return Ok(report);
    }

    if dry_run {
        for plan in planned.values() {
            info!(
                source = %mkv_path.display(),
                output = %plan.output_path.display(),
                codec = ?plan.codec,
                "[dry-run] would extract subtitle"
            );
            report.tracks_extracted += 1;
        }
        return Ok(report);
    }

    debug!(
        file = %mkv_path.display(),
        tracks = planned.len(),
        "streaming MKV to extract subtitles"
    );

    let mut cues_by_track: HashMap<u64, Vec<Cue>> = planned
        .keys()
        .map(|&id| (id, Vec::with_capacity(512)))
        .collect();

    let mut frame = Frame::default();
    while mkv
        .next_frame(&mut frame)
        .with_context(|| format!("failed reading frames from {}", mkv_path.display()))?
    {
        let Some(plan) = planned.get(&frame.track) else {
            continue;
        };
        let payload_bytes = match decode_payload(&frame.data, plan) {
            Ok(b) => b,
            Err(err) => {
                warn!(file = %mkv_path.display(), track = plan.track_number, error = %err, "bad subtitle frame");
                continue;
            }
        };
        let text = String::from_utf8_lossy(&payload_bytes).into_owned();
        let start_ms = frame.timestamp.saturating_mul(timestamp_scale) / 1_000_000;
        let dur_ms = frame
            .duration
            .map(|d| d.saturating_mul(timestamp_scale) / 1_000_000)
            .unwrap_or(2_000);
        if let Some(list) = cues_by_track.get_mut(&frame.track) {
            list.push(Cue {
                start_ms,
                end_ms: start_ms.saturating_add(dur_ms),
                payload: text,
            });
        }
    }

    for (track_id, plan) in planned {
        let cues = cues_by_track.remove(&track_id).unwrap_or_default();
        if cues.is_empty() {
            debug!(output = %plan.output_path.display(), "track had 0 subtitle cues, skipping write");
            continue;
        }
        let content = match plan.codec {
            SubCodec::Srt => render_srt(cues),
            SubCodec::Ass => render_ass(plan.codec_private.as_deref(), cues),
        };
        if content.trim().is_empty() {
            continue;
        }
        let tmp_path = plan.output_path.with_extension("subextract.tmp");
        fs::write(&tmp_path, content.as_bytes())
            .with_context(|| format!("failed writing {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &plan.output_path).with_context(|| {
            format!(
                "failed renaming {} -> {}",
                tmp_path.display(),
                plan.output_path.display()
            )
        })?;
        info!(output = %plan.output_path.display(), "extracted external subtitle");
        report.tracks_extracted += 1;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_languages() {
        assert_eq!(normalize_lang("fre"), "fr");
        assert_eq!(normalize_lang("fra"), "fr");
        assert_eq!(normalize_lang("fr-FR"), "fr");
        assert_eq!(normalize_lang("ENG"), "en");
        assert_eq!(normalize_lang("en-US"), "en");
    }

    #[test]
    fn detects_existing_external_subtitles() {
        let dir = std::env::temp_dir().join("subextract_test_existing");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Movie (2024).fr.hi.srt"), "1\n").unwrap();
        fs::write(dir.join("Movie (2024).en.srt"), "1\n").unwrap();

        assert!(has_existing_external(
            &dir,
            "Movie (2024)",
            "fr",
            SubVariant::HearingImpaired
        ));
        assert!(!has_existing_external(
            &dir,
            "Movie (2024)",
            "fr",
            SubVariant::Normal
        ));
        assert!(!has_existing_external(
            &dir,
            "Movie (2024)",
            "fr",
            SubVariant::Forced
        ));
        assert!(has_existing_external(
            &dir,
            "Movie (2024)",
            "en",
            SubVariant::Normal
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
