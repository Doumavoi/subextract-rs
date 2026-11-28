use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub payload: String,
}

/// Format milliseconds as SRT timestamp `HH:MM:SS,mmm`.
pub fn format_srt_ts(ms: u64) -> String {
    let hours = ms / 3_600_000;
    let mins = (ms % 3_600_000) / 60_000;
    let secs = (ms % 60_000) / 1_000;
    let millis = ms % 1_000;
    format!("{hours:02}:{mins:02}:{secs:02},{millis:03}")
}

/// Format milliseconds as ASS timestamp `H:MM:SS.cc` (centiseconds).
pub fn format_ass_ts(ms: u64) -> String {
    let cs_total = ms / 10;
    let hours = cs_total / 360_000;
    let mins = (cs_total % 360_000) / 6_000;
    let secs = (cs_total % 6_000) / 100;
    let cs = cs_total % 100;
    format!("{hours}:{mins:02}:{secs:02}.{cs:02}")
}

/// Render a full `.srt` file from sorted subtitle cues.
pub fn render_srt(mut cues: Vec<Cue>) -> String {
    cues.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut out = String::with_capacity(cues.len() * 64);
    let mut index = 1usize;
    for cue in cues {
        let text = cue.payload.trim_end_matches(['\0', '\r', '\n']);
        if text.trim().is_empty() {
            continue;
        }
        let end_ms = if cue.end_ms > cue.start_ms {
            cue.end_ms
        } else {
            cue.start_ms + 2_000
        };
        let _ = writeln!(out, "{index}");
        let _ = writeln!(
            out,
            "{} --> {}",
            format_srt_ts(cue.start_ms),
            format_srt_ts(end_ms)
        );
        out.push_str(text);
        out.push_str("\n\n");
        index += 1;
    }
    out
}

/// Render a full `.ass`/`.ssa` file from Matroska `CodecPrivate` header and ASS blocks.
///
/// In Matroska `S_TEXT/ASS`, each block payload has the form:
/// `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`
/// which maps to standard ASS:
/// `Dialogue: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text`.
pub fn render_ass(codec_private: Option<&[u8]>, mut cues: Vec<Cue>) -> String {
    cues.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut out = String::with_capacity(cues.len() * 96 + 1024);

    if let Some(hdr_bytes) = codec_private {
        let hdr = String::from_utf8_lossy(hdr_bytes);
        out.push_str(hdr.trim_end_matches(['\0', '\r', '\n']));
        out.push('\n');
        if !hdr.contains("[Events]") {
            out.push_str("\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
        }
    } else {
        out.push_str("[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");
    }

    for cue in cues {
        let raw = cue.payload.trim_end_matches(['\0', '\r', '\n']);
        if raw.is_empty() {
            continue;
        }
        let end_ms = if cue.end_ms > cue.start_ms {
            cue.end_ms
        } else {
            cue.start_ms + 2_000
        };
        let start = format_ass_ts(cue.start_ms);
        let end = format_ass_ts(end_ms);

        // Split: ReadOrder, Layer, Rest (Style,Name,MarginL,MarginR,MarginV,Effect,Text)
        let mut parts = raw.splitn(3, ',');
        let _read_order = parts.next();
        if let (Some(layer), Some(rest)) = (parts.next(), parts.next()) {
            let _ = writeln!(out, "Dialogue: {layer},{start},{end},{rest}");
        } else {
            let _ = writeln!(out, "Dialogue: 0,{start},{end},Default,,0,0,0,,{raw}");
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_srt_properly() {
        let srt = render_srt(vec![
            Cue {
                start_ms: 65_123,
                end_ms: 68_456,
                payload: "Bonjour\nle monde".into(),
            },
            Cue {
                start_ms: 1_000,
                end_ms: 3_500,
                payload: "Premier".into(),
            },
        ]);
        assert!(srt.starts_with("1\n00:00:01,000 --> 00:00:03,500\nPremier\n\n"));
        assert!(srt.contains("2\n00:01:05,123 --> 00:01:08,456\nBonjour\nle monde\n\n"));
    }

    #[test]
    fn formats_ass_from_matroska_block() {
        let hdr = b"[Script Info]\nTitle: Test\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
        let ass = render_ass(
            Some(hdr),
            vec![Cue {
                start_ms: 12_340,
                end_ms: 15_670,
                payload: "42,0,Default,Spike,0,0,0,,See you, space cowboy...".into(),
            }],
        );
        assert!(ass.contains("Title: Test"));
        assert!(ass.contains(
            "Dialogue: 0,0:00:12.34,0:00:15.67,Default,Spike,0,0,0,,See you, space cowboy...\n"
        ));
    }
}
