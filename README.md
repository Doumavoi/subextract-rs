# subextract-rs

Pure-Rust Matroska (`.mkv`) subtitle pre-extractor (`S_TEXT/UTF8` -> `.srt`, `S_TEXT/ASS` -> `.ass`, including zlib & header-stripping decompression) with **zero FFmpeg dependency**.

Designed to run as a Kubernetes CronJob (0 MiB at rest) alongside Jellyfin / Infuse so text subtitles are already external `.fr.srt` / `.en.srt` files on disk — eliminating 10–30 s on-the-fly MKV subtitle extraction stalls on spinning HDDs.
