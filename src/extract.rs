use crate::format::{Cue, render_ass, render_srt};
use anyhow::{Context, bail};
use flate2::read::ZlibDecoder;
use matroska_demuxer::{
    ContentCompAlgo, ContentEncodingValue, MatroskaFile, TrackEntry, TrackType,
};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// 256 KiB buffer: small seeks stay in-buffer (0 syscalls), large video blocks lseek straight over.
const READ_BUF_BYTES: usize = 256 * 1024;

// Matroska / EBML element IDs
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCK_DURATION: u32 = 0x9B;
const ID_SIMPLE_BLOCK: u32 = 0xA3;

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

// --- Zero-copy EBML Cluster scanner (seeks past all video/audio blocks!) ---

fn read_byte<R: Read>(r: &mut R) -> std::io::Result<Option<u8>> {
    let mut b = [0u8; 1];
    match r.read(&mut b)? {
        0 => Ok(None),
        _ => Ok(Some(b[0])),
    }
}

/// Read an EBML element ID (1..=4 bytes). Returns `Ok(None)` cleanly at EOF.
fn read_ebml_id<R: Read>(r: &mut R) -> anyhow::Result<Option<(u32, usize)>> {
    let Some(first) = read_byte(r)? else {
        return Ok(None);
    };
    let lz = first.leading_zeros() as usize;
    if lz > 3 {
        bail!("invalid EBML element ID byte 0x{first:02x}");
    }
    let len = lz + 1;
    let mut id = u32::from(first);
    if len > 1 {
        let mut rest = [0u8; 3];
        r.read_exact(&mut rest[..len - 1])?;
        for &byte in &rest[..len - 1] {
            id = (id << 8) | u32::from(byte);
        }
    }
    Ok(Some((id, len)))
}

/// Read an EBML VINT value (1..=8 bytes). Returns `(Some(val), len)` or `(None, len)` if unknown/all-1s.
fn read_vint<R: Read>(r: &mut R) -> anyhow::Result<(Option<u64>, usize)> {
    let first = read_byte(r)?.context("unexpected EOF reading EBML VINT")?;
    let lz = first.leading_zeros() as usize;
    if lz > 7 {
        bail!("invalid EBML VINT byte 0x{first:02x}");
    }
    let len = lz + 1;
    let mask = if len == 8 { 0 } else { (1u8 << (7 - lz)) - 1 };
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    if len > 1 {
        let mut rest = [0u8; 7];
        r.read_exact(&mut rest[..len - 1])?;
        for &byte in &rest[..len - 1] {
            if byte != 0xFF {
                all_ones = false;
            }
            val = (val << 8) | u64::from(byte);
        }
    }
    if all_ones {
        Ok((None, len))
    } else {
        Ok((Some(val), len))
    }
}

fn read_uint_be<R: Read>(r: &mut R, size: u64) -> anyhow::Result<u64> {
    if size > 8 {
        bail!("EBML uint too large: {size}");
    }
    let mut buf = [0u8; 8];
    let n = size as usize;
    r.read_exact(&mut buf[8 - n..])?;
    Ok(u64::from_be_bytes(buf))
}

trait FastSeek: Read + Seek {
    fn skip_rel(&mut self, n: i64) -> std::io::Result<()>;
}

impl<R: Read + Seek> FastSeek for BufReader<R> {
    fn skip_rel(&mut self, n: i64) -> std::io::Result<()> {
        self.seek_relative(n)
    }
}

#[cfg(test)]
impl FastSeek for std::io::Cursor<Vec<u8>> {
    fn skip_rel(&mut self, n: i64) -> std::io::Result<()> {
        self.seek(SeekFrom::Current(n))?;
        Ok(())
    }
}

fn skip_bytes<R: FastSeek>(r: &mut R, n: u64) -> anyhow::Result<()> {
    if n > 0 {
        r.skip_rel(i64::try_from(n).context("skip offset overflow")?)?;
    }
    Ok(())
}

struct RawSubBlock {
    track: u64,
    timestamp: u64,
    duration: Option<u64>,
    data: Vec<u8>,
}

/// Read a Block/SimpleBlock header; if track is NOT in `wanted`, seek straight over its payload!
fn parse_or_skip_block<R: FastSeek>(
    r: &mut R,
    size: u64,
    cluster_ts: u64,
    wanted: &HashSet<u64>,
) -> anyhow::Result<Option<RawSubBlock>> {
    if size < 4 {
        skip_bytes(r, size)?;
        return Ok(None);
    }
    let (track_opt, vint_len) = read_vint(r)?;
    let remaining_after_track = size.saturating_sub(vint_len as u64);
    let Some(track) = track_opt else {
        skip_bytes(r, remaining_after_track)?;
        return Ok(None);
    };

    if !wanted.contains(&track) {
        // Fast path: skip 99.98% of the MKV (video & audio frames) via lseek!
        skip_bytes(r, remaining_after_track)?;
        return Ok(None);
    }

    if remaining_after_track < 3 {
        skip_bytes(r, remaining_after_track)?;
        return Ok(None);
    }
    let mut hdr = [0u8; 3];
    r.read_exact(&mut hdr)?;
    let rel_ts = i16::from_be_bytes([hdr[0], hdr[1]]);
    let payload_len = (remaining_after_track - 3) as usize;
    let mut data = vec![0u8; payload_len];
    r.read_exact(&mut data)?;

    let abs_ts = (cluster_ts as i64).saturating_add(i64::from(rel_ts)).max(0) as u64;
    Ok(Some(RawSubBlock {
        track,
        timestamp: abs_ts,
        duration: None,
        data,
    }))
}

fn scan_clusters<R: FastSeek>(
    r: &mut R,
    wanted: &HashSet<u64>,
    timestamp_scale: u64,
    planned: &HashMap<u64, PlannedTrack>,
    cues_by_track: &mut HashMap<u64, Vec<Cue>>,
    file_label: &Path,
) -> anyhow::Result<()> {
    r.seek(SeekFrom::Start(0))?;

    // Locate Segment container
    loop {
        let Some((id, _)) = read_ebml_id(r)? else {
            return Ok(());
        };
        let (size_opt, _) = read_vint(r)?;
        if id == ID_SEGMENT {
            break;
        }
        if id == ID_EBML
            && let Some(sz) = size_opt
        {
            skip_bytes(r, sz)?;
        } else if let Some(sz) = size_opt {
            skip_bytes(r, sz)?;
        }
    }

    // Iterate top-level children of Segment
    while let Some((id, _)) = read_ebml_id(r)? {
        let (size_opt, _) = read_vint(r)?;
        if id != ID_CLUSTER {
            let Some(sz) = size_opt else {
                break;
            };
            skip_bytes(r, sz)?;
            continue;
        }

        let cluster_end = match size_opt {
            Some(sz) => Some(r.stream_position()? + sz),
            None => None,
        };
        let mut cluster_ts: u64 = 0;

        loop {
            if let Some(end) = cluster_end
                && r.stream_position()? >= end
            {
                break;
            }
            let elem_start = r.stream_position()?;
            let Some((cid, _)) = read_ebml_id(r)? else {
                return Ok(());
            };
            // Unknown-size Cluster ends when a new Segment-level element begins.
            if cluster_end.is_none() && (cid == ID_CLUSTER || cid == ID_SEGMENT) {
                r.seek(SeekFrom::Start(elem_start))?;
                break;
            }
            let (csize_opt, _) = read_vint(r)?;
            let Some(csize) = csize_opt else {
                break;
            };

            match cid {
                ID_CLUSTER_TIMESTAMP => {
                    cluster_ts = read_uint_be(r, csize)?;
                }
                ID_SIMPLE_BLOCK => {
                    if let Some(block) = parse_or_skip_block(r, csize, cluster_ts, wanted)? {
                        push_cue(block, timestamp_scale, planned, cues_by_track, file_label);
                    }
                }
                ID_BLOCK_GROUP => {
                    let bg_end = r.stream_position()? + csize;
                    let mut pending: Option<RawSubBlock> = None;
                    let mut duration: Option<u64> = None;
                    while r.stream_position()? < bg_end {
                        let Some((bg_id, _)) = read_ebml_id(r)? else {
                            break;
                        };
                        let (bg_sz_opt, _) = read_vint(r)?;
                        let Some(bg_sz) = bg_sz_opt else {
                            break;
                        };
                        match bg_id {
                            ID_BLOCK => {
                                pending = parse_or_skip_block(r, bg_sz, cluster_ts, wanted)?;
                            }
                            ID_BLOCK_DURATION => {
                                duration = Some(read_uint_be(r, bg_sz)?);
                            }
                            _ => skip_bytes(r, bg_sz)?,
                        }
                    }
                    if let Some(mut block) = pending {
                        block.duration = duration;
                        push_cue(block, timestamp_scale, planned, cues_by_track, file_label);
                    }
                }
                _ => skip_bytes(r, csize)?,
            }
        }
    }

    Ok(())
}

fn push_cue(
    block: RawSubBlock,
    timestamp_scale: u64,
    planned: &HashMap<u64, PlannedTrack>,
    cues_by_track: &mut HashMap<u64, Vec<Cue>>,
    file_label: &Path,
) {
    let Some(plan) = planned.get(&block.track) else {
        return;
    };
    let payload_bytes = match decode_payload(&block.data, plan) {
        Ok(b) => b,
        Err(err) => {
            warn!(file = %file_label.display(), track = plan.track_number, error = %err, "bad subtitle frame");
            return;
        }
    };
    let text = String::from_utf8_lossy(&payload_bytes).into_owned();
    let start_ms = block.timestamp.saturating_mul(timestamp_scale) / 1_000_000;
    let dur_ms = block
        .duration
        .map(|d| d.saturating_mul(timestamp_scale) / 1_000_000)
        .unwrap_or(2_000);
    if let Some(list) = cues_by_track.get_mut(&block.track) {
        list.push(Cue {
            start_ms,
            end_ms: start_ms.saturating_add(dur_ms),
            payload: text,
        });
    }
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
    let mut reader = BufReader::with_capacity(READ_BUF_BYTES, file);
    let mkv = MatroskaFile::open(&mut reader)
        .with_context(|| format!("failed to parse MKV header {}", mkv_path.display()))?;

    let timestamp_scale = mkv.info().timestamp_scale().get();
    let mut report = FileReport::default();

    let mut selected_keys: HashSet<(String, SubVariant)> = HashSet::new();
    let mut planned: HashMap<u64, PlannedTrack> = HashMap::new();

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

    drop(mkv);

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
        "scanning MKV clusters (zero-copy skip over video/audio)"
    );

    let wanted: HashSet<u64> = planned.keys().copied().collect();
    let mut cues_by_track: HashMap<u64, Vec<Cue>> = planned
        .keys()
        .map(|&id| (id, Vec::with_capacity(512)))
        .collect();

    scan_clusters(
        &mut reader,
        &wanted,
        timestamp_scale,
        &planned,
        &mut cues_by_track,
        mkv_path,
    )?;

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
    use std::io::Cursor;

    fn ebml_vint_size(val: usize) -> Vec<u8> {
        if val < 127 {
            vec![0x80 | (val as u8)]
        } else {
            let v = 0x4000u16 | (val as u16);
            v.to_be_bytes().to_vec()
        }
    }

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

    #[test]
    fn scans_cluster_skipping_video_and_extracting_subtitle_blockgroup() {
        // Build a synthetic Segment -> Cluster with:
        //  - Timestamp = 1000
        //  - SimpleBlock on track 1 (video, 500 zero bytes) -> skipped
        //  - BlockGroup on track 3 (subtitle "Hello", rel_ts=500, duration=2500)
        let mut cluster_body = Vec::new();
        // Timestamp = 1000 (0x03E8)
        cluster_body.push(0xE7);
        cluster_body.extend(ebml_vint_size(2));
        cluster_body.extend(1000u16.to_be_bytes());

        // Video SimpleBlock on track 1
        let mut vid_blk = vec![0x81, 0x00, 0x00, 0x80];
        vid_blk.resize(4 + 500, 0xAA);
        cluster_body.push(0xA3);
        cluster_body.extend(ebml_vint_size(vid_blk.len()));
        cluster_body.extend(vid_blk);

        // Subtitle BlockGroup on track 3
        let mut sub_blk = vec![0x83]; // track 3
        sub_blk.extend(500i16.to_be_bytes()); // rel_ts = 500 -> abs 1500
        sub_blk.push(0x00); // flags
        sub_blk.extend(b"Hello world");

        let mut bg_body = Vec::new();
        bg_body.push(0xA1);
        bg_body.extend(ebml_vint_size(sub_blk.len()));
        bg_body.extend(sub_blk);
        bg_body.push(0x9B); // BlockDuration = 2500
        bg_body.extend(ebml_vint_size(2));
        bg_body.extend(2500u16.to_be_bytes());

        cluster_body.push(0xA0);
        cluster_body.extend(ebml_vint_size(bg_body.len()));
        cluster_body.extend(bg_body);

        let mut seg_body = Vec::new();
        seg_body.extend(ID_CLUSTER.to_be_bytes());
        seg_body.extend(ebml_vint_size(cluster_body.len()));
        seg_body.extend(cluster_body);

        let mut raw = Vec::new();
        raw.extend(ID_SEGMENT.to_be_bytes());
        raw.extend(ebml_vint_size(seg_body.len()));
        raw.extend(seg_body);

        let mut cursor = Cursor::new(raw);
        let wanted: HashSet<u64> = [3].into_iter().collect();
        let mut planned = HashMap::new();
        planned.insert(
            3,
            PlannedTrack {
                track_number: 3,
                codec: SubCodec::Srt,
                codec_private: None,
                output_path: PathBuf::from("test.en.srt"),
                zlib_compressed: false,
                header_strip: None,
            },
        );
        let mut cues_by_track = HashMap::from([(3, Vec::new())]);
        scan_clusters(
            &mut cursor,
            &wanted,
            1_000_000,
            &planned,
            &mut cues_by_track,
            Path::new("test.mkv"),
        )
        .unwrap();

        assert_eq!(cues_by_track[&3].len(), 1);
        assert_eq!(cues_by_track[&3][0].start_ms, 1500);
        assert_eq!(cues_by_track[&3][0].end_ms, 4000);
        assert_eq!(cues_by_track[&3][0].payload, "Hello world");
    }
}
