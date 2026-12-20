#![forbid(unsafe_code)]
//! Pure-Rust ISO-BMFF (`ftyp`/`moov`/`moof`/`mdat`) parser and fMP4 HLS VOD playlist
//! and segment remuxer.

use std::path::{Component, Path};

use anyhow::{Context, Result, anyhow, bail};
use ninjanvr_db::RecordingRow;

pub mod iso_bmff;
pub use iso_bmff::*;
use iso_bmff::{make_box, make_full_box};

const MAX_MOOV_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SEGMENT_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SAMPLES_PER_TRACK: usize = 65_536;
const MAX_TABLE_ENTRIES: usize = 65_536;
const MAX_TRAK_BOXES: usize = 16;
const MAX_TRACKS: usize = 8;

#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const O_NOFOLLOW_FLAG: i32 = 0o100000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "arm", target_arch = "aarch64"))
))]
const O_NOFOLLOW_FLAG: i32 = 0o400000;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
const O_NOFOLLOW_FLAG: i32 = 0x0100;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))
))]
const O_NOFOLLOW_FLAG: i32 = 0;

fn open_validated_segment_file(path: &Path) -> Result<(std::fs::File, u64)> {
    if path.as_os_str().is_empty() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("unsafe segment path {}", path.display());
    }
    let lmeta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat MP4 segment {}", path.display()))?;
    if !lmeta.file_type().is_file() {
        bail!("MP4 segment {} is not a regular file", path.display());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(O_NOFOLLOW_FLAG);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("failed to open MP4 segment {}", path.display()))?;
    let fd_meta = file
        .metadata()
        .with_context(|| format!("failed to fstat MP4 segment {}", path.display()))?;
    if !fd_meta.file_type().is_file() {
        bail!("MP4 segment {} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fd_meta.dev() != lmeta.dev() || fd_meta.ino() != lmeta.ino() {
            bail!("MP4 segment {} inode changed during open", path.display());
        }
    }
    let len = fd_meta.len();
    if len > MAX_SEGMENT_FILE_BYTES {
        bail!(
            "MP4 segment {} exceeds maximum allowed size ({} bytes)",
            path.display(),
            len
        );
    }
    Ok((file, len))
}

/// Probes the `(width, height)` video dimensions from an MP4 file's `vide` `tkhd` box in pure Rust.
pub fn probe_mp4_resolution(mp4_path: &Path) -> Option<(u32, u32)> {
    let (moov_bytes, _) = read_moov_from_file(mp4_path).ok()?;
    let moov_boxes = iter_boxes(&moov_bytes);
    for b in &moov_boxes {
        if &b.box_type == b"trak" {
            let trak_boxes = iter_boxes(b.payload);
            let Some(tkhd) = find_box(&trak_boxes, b"tkhd") else {
                continue;
            };
            let Some(mdia) = find_box(&trak_boxes, b"mdia") else {
                continue;
            };
            let mdia_boxes = iter_boxes(mdia);
            let Some(hdlr) = find_box(&mdia_boxes, b"hdlr") else {
                continue;
            };
            let min_tkhd_len = match tkhd.first().copied() {
                Some(0) => 84usize,
                Some(1) => 96usize,
                _ => continue,
            };
            if hdlr.len() >= 12 && &hdlr[8..12] == b"vide" && tkhd.len() >= min_tkhd_len {
                let w = u32::from_be_bytes([
                    tkhd[min_tkhd_len - 8],
                    tkhd[min_tkhd_len - 7],
                    tkhd[min_tkhd_len - 6],
                    tkhd[min_tkhd_len - 5],
                ]) >> 16;
                let h = u32::from_be_bytes([
                    tkhd[min_tkhd_len - 4],
                    tkhd[min_tkhd_len - 3],
                    tkhd[min_tkhd_len - 2],
                    tkhd[min_tkhd_len - 1],
                ]) >> 16;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
        }
    }
    None
}

/// Stream codec and resolution metadata probed from an MP4 segment's `moov` box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VodStreamProfile {
    pub width: u32,
    pub height: u32,
    pub video_codec: String,
    pub audio_codec: Option<String>,
}

/// Probes `(width, height)`, RFC 6381 video codec string (`avc1.*` / `hvc1.*` / `hev1.*`), and
/// optional audio codec (`mp4a.40.2` / `opus`) from an MP4 file's `moov` box in pure Rust.
/// Validates `soun` sample tables against `file_len` identically to [`build_init_mp4`] so
/// `master.m3u8` never advertises an audio codec when a corrupted `soun` track is stripped.
pub fn probe_mp4_stream_profile(mp4_path: &Path) -> Option<VodStreamProfile> {
    let (moov_bytes, file_len) = read_moov_from_file(mp4_path).ok()?;
    let valid_soun = parse_tracks_from_moov(&moov_bytes, file_len)
        .ok()
        .is_some_and(|(_, tracks)| tracks.iter().any(|t| &t.handler_type == b"soun"));
    let moov_boxes = iter_boxes(&moov_bytes);
    let mut video_res: Option<(u32, u32)> = None;
    let mut video_codec: Option<String> = None;
    let mut audio_codec: Option<String> = None;

    for b in &moov_boxes {
        if &b.box_type != b"trak" {
            continue;
        }
        let trak_boxes = iter_boxes(b.payload);
        let Some(mdia) = find_box(&trak_boxes, b"mdia") else {
            continue;
        };
        let mdia_boxes = iter_boxes(mdia);
        let Some(hdlr) = find_box(&mdia_boxes, b"hdlr") else {
            continue;
        };
        if hdlr.len() < 12 {
            continue;
        }
        let handler_kind = &hdlr[8..12];

        if handler_kind == b"vide" && video_codec.is_none() {
            if let Some(tkhd) = find_box(&trak_boxes, b"tkhd") {
                let min_tkhd_len = match tkhd.first().copied() {
                    Some(0) => Some(84usize),
                    Some(1) => Some(96usize),
                    _ => None,
                };
                if let Some(mlen) = min_tkhd_len
                    && tkhd.len() >= mlen
                {
                    let w = u32::from_be_bytes([
                        tkhd[mlen - 8],
                        tkhd[mlen - 7],
                        tkhd[mlen - 6],
                        tkhd[mlen - 5],
                    ]) >> 16;
                    let h = u32::from_be_bytes([
                        tkhd[mlen - 4],
                        tkhd[mlen - 3],
                        tkhd[mlen - 2],
                        tkhd[mlen - 1],
                    ]) >> 16;
                    if w > 0 && h > 0 {
                        video_res = Some((w, h));
                    }
                }
            }

            if let Some(minf) = find_box(&mdia_boxes, b"minf") {
                let minf_boxes = iter_boxes(minf);
                if let Some(stbl) = find_box(&minf_boxes, b"stbl") {
                    let stbl_boxes = iter_boxes(stbl);
                    if let Some(stsd) = find_box(&stbl_boxes, b"stsd")
                        && stsd.len() > 8
                    {
                        for entry in iter_boxes(&stsd[8..]) {
                            if entry.payload.len() >= 28 && video_res.is_none() {
                                let ew = u16::from_be_bytes([entry.payload[24], entry.payload[25]])
                                    as u32;
                                let eh = u16::from_be_bytes([entry.payload[26], entry.payload[27]])
                                    as u32;
                                if ew > 0 && eh > 0 {
                                    video_res = Some((ew, eh));
                                }
                            }
                            match &entry.box_type {
                                b"avc1" | b"avc3" => {
                                    let codec_str = if entry.payload.len() > 78 {
                                        let children = iter_boxes(&entry.payload[78..]);
                                        if let Some(avcc) = find_box(&children, b"avcC")
                                            && avcc.len() >= 4
                                        {
                                            format!(
                                                "avc1.{:02x}{:02x}{:02x}",
                                                avcc[1], avcc[2], avcc[3]
                                            )
                                        } else {
                                            "avc1.640028".to_string()
                                        }
                                    } else {
                                        "avc1.640028".to_string()
                                    };
                                    video_codec = Some(codec_str);
                                }
                                b"hvc1" | b"hev1" => {
                                    let prefix = if &entry.box_type == b"hev1" {
                                        "hev1"
                                    } else {
                                        "hvc1"
                                    };
                                    let codec_str = if entry.payload.len() > 78 {
                                        let children = iter_boxes(&entry.payload[78..]);
                                        if let Some(hvcc) = find_box(&children, b"hvcC")
                                            && hvcc.len() >= 13
                                        {
                                            let profile_idc = (hvcc[1] & 0x1F).max(1);
                                            let tier_char =
                                                if (hvcc[1] & 0x20) != 0 { 'H' } else { 'L' };
                                            let compat = match profile_idc {
                                                2 => "4",
                                                _ => "6",
                                            };
                                            let lvl = hvcc[12].max(30);
                                            format!(
                                                "{prefix}.{profile_idc}.{compat}.{tier_char}{lvl}.B0"
                                            )
                                        } else {
                                            format!("{prefix}.1.6.L93.B0")
                                        }
                                    } else {
                                        format!("{prefix}.1.6.L93.B0")
                                    };
                                    video_codec = Some(codec_str);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        } else if handler_kind == b"soun"
            && valid_soun
            && audio_codec.is_none()
            && let Some(minf) = find_box(&mdia_boxes, b"minf")
        {
            let minf_boxes = iter_boxes(minf);
            if let Some(stbl) = find_box(&minf_boxes, b"stbl") {
                let stbl_boxes = iter_boxes(stbl);
                let has_samples = find_box(&stbl_boxes, b"stsz").is_some_and(|stsz| {
                    stsz.len() >= 12
                        && u32::from_be_bytes([stsz[8], stsz[9], stsz[10], stsz[11]]) > 0
                });
                if has_samples
                    && let Some(stsd) = find_box(&stbl_boxes, b"stsd")
                    && stsd.len() > 8
                {
                    for entry in iter_boxes(&stsd[8..]) {
                        match &entry.box_type {
                            b"mp4a" => {
                                audio_codec = Some("mp4a.40.2".to_string());
                            }
                            b"Opus" => {
                                audio_codec = Some("opus".to_string());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    let (width, height) = video_res?;
    Some(VodStreamProfile {
        width,
        height,
        video_codec: video_codec.unwrap_or_else(|| "avc1.640028".to_string()),
        audio_codec,
    })
}

/// Generates an HLS master playlist (`master.m3u8`) tailored to a probed [`VodStreamProfile`]
/// (supporting HEVC `hvc1`/`hev1` cold-tier segments and video-only streams without `mp4a` audio),
/// falling back to the standard 1080p H.264 + AAC declaration when `profile` is `None`.
pub fn build_master_playlist_for_profile(profile: Option<&VodStreamProfile>) -> String {
    let Some(p) = profile else {
        return build_master_playlist();
    };
    let w = p.width.clamp(16, 7680);
    let h = p.height.clamp(16, 4320);
    let codecs = match p.audio_codec.as_deref() {
        Some(aud) if !aud.is_empty() => format!("{},{aud}", p.video_codec),
        _ => p.video_codec.clone(),
    };
    let stream_inf = format!(
        "#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=1500000,RESOLUTION={w}x{h},FRAME-RATE=20.000,CODECS=\"{codecs}\",VIDEO-RANGE=SDR"
    );
    ["#EXTM3U", stream_inf.as_str(), "index-v1-a1.m3u8", ""].join("\n")
}

/// Generates an HLS master playlist (`master.m3u8`).
///
/// # Examples
///
/// ```
/// use ninjanvr_vod::build_master_playlist;
///
/// let m3u8 = build_master_playlist();
/// assert!(m3u8.starts_with("#EXTM3U\n"));
/// assert!(m3u8.contains("index-v1-a1.m3u8"));
/// ```
pub fn build_master_playlist() -> String {
    [
        "#EXTM3U",
        "#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=1500000,RESOLUTION=1920x1080,FRAME-RATE=20.000,CODECS=\"avc1.640028,mp4a.40.2\",VIDEO-RANGE=SDR",
        "index-v1-a1.m3u8",
        "",
    ]
    .join("\n")
}

/// Generates an HLS master playlist (`master.m3u8`).
pub fn build_master_m3u8() -> String {
    build_master_playlist()
}

/// Generates a VOD media playlist (`index-v1-a1.m3u8`) from a slice of recording segments.
pub fn build_media_playlist(segments: &[RecordingRow]) -> Result<String> {
    build_media_playlist_with_resolutions(segments, None)
}

/// Generates a VOD media playlist (`index-v1-a1.m3u8`) from a slice of recording segments.
pub fn build_media_m3u8(segments: &[RecordingRow]) -> Result<String> {
    build_media_playlist(segments)
}

fn format_program_date_time_utc(epoch_sec: f64) -> String {
    let safe_sec = if epoch_sec.is_finite() {
        epoch_sec.clamp(0.0, 253_402_300_799.0)
    } else {
        0.0
    };
    let total_ms = (safe_sec * 1000.0).round() as i64;
    let secs = total_ms.div_euclid(1000);
    let ms = total_ms.rem_euclid(1000);
    let days = secs.div_euclid(86400);
    let day_secs = secs.rem_euclid(86400);
    let hh = day_secs / 3600;
    let mm = (day_secs % 3600) / 60;
    let ss = day_secs % 60;

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

/// Generates a VOD media playlist (`index-v1-a1.m3u8`) supporting hybrid sub-stream / main-stream
/// resolution switches via `#EXT-X-DISCONTINUITY` and updated `#EXT-X-MAP` tags.
pub fn build_media_playlist_with_resolutions(
    segments: &[RecordingRow],
    resolutions: Option<&[(u32, u32)]>,
) -> Result<String> {
    match resolutions {
        Some(slice) => {
            let mapped: Vec<Option<(u32, u32)>> = slice.iter().copied().map(Some).collect();
            build_media_playlist_with_optional_resolutions(segments, &mapped)
        }
        None => build_media_playlist_with_optional_resolutions(segments, &[]),
    }
}

/// Generates a VOD media playlist (`index-v1-a1.m3u8`) supporting sparse per-segment `(width, height)`
/// probes (`Option<(u32, u32)>`) so unprobed segments still trigger bitrate-tier discontinuities.
pub fn build_media_playlist_with_optional_resolutions(
    segments: &[RecordingRow],
    resolutions: &[Option<(u32, u32)>],
) -> Result<String> {
    let max_dur = segments
        .iter()
        .map(|s| {
            let d = if s.duration.is_finite() && s.duration > 0.0 {
                s.duration.clamp(0.1, 3600.0)
            } else {
                10.0
            };
            d.ceil() as u64
        })
        .max()
        .unwrap_or(10)
        .max(1);

    let mut lines = vec![
        "#EXTM3U".to_string(),
        format!("#EXT-X-TARGETDURATION:{max_dur}"),
        "#EXT-X-ALLOW-CACHE:YES".to_string(),
        "#EXT-X-PLAYLIST-TYPE:VOD".to_string(),
        "#EXT-X-VERSION:7".to_string(),
        "#EXT-X-MEDIA-SEQUENCE:1".to_string(),
        "#EXT-X-MAP:URI=\"init-v1-a1.mp4\"".to_string(),
    ];

    let mut prev_end: Option<f64> = None;
    let mut map_resolution = resolutions.first().copied().flatten();
    let mut prev_rate: Option<f64> = None;
    for (idx, seg) in segments.iter().enumerate() {
        let cur_res = resolutions.get(idx).copied().flatten();
        let dur = if seg.duration.is_finite() && seg.duration > 0.0 {
            seg.duration.clamp(0.1, 3600.0)
        } else {
            10.0
        };
        let safe_size = if seg.segment_size.is_finite() && seg.segment_size >= 0.0 {
            seg.segment_size
        } else {
            0.0
        };
        let cur_rate = safe_size / dur;

        let time_gap = prev_end.is_some_and(|pe| (seg.start_time - pe).abs() > 1.5);
        let tier_switched = (map_resolution.is_none() || cur_res.is_none())
            && prev_rate.is_some_and(|pr| {
                pr > 0.001 && cur_rate > 0.001 && ((cur_rate / pr) > 3.2 || (pr / cur_rate) > 3.2)
            });
        let update_map = (cur_res.is_some() && cur_res != map_resolution) || tier_switched;

        if time_gap || update_map {
            lines.push("#EXT-X-DISCONTINUITY".to_string());
        }
        if update_map {
            lines.push(format!("#EXT-X-MAP:URI=\"init-v1-a1.mp4?seg={}\"", idx + 1));
            // The new init segment may have an unknown resolution even if a prior one was known.
            map_resolution = cur_res;
        }
        lines.push(format!(
            "#EXT-X-PROGRAM-DATE-TIME:{}",
            format_program_date_time_utc(seg.start_time)
        ));
        lines.push(format!("#EXTINF:{dur:.3},"));
        lines.push(format!("seg-{}-v1-a1.m4s", idx + 1));
        prev_end = Some(seg.end_time);
        prev_rate = Some(cur_rate);
    }

    lines.push("#EXT-X-ENDLIST".to_string());
    lines.push(String::new());
    Ok(lines.join("\n"))
}

#[derive(Debug, Clone, Copy)]
struct ParsedSample {
    offset: usize,
    size: u32,
    duration: u32,
    cts_offset: i32,
    is_sync: bool,
}

#[derive(Debug, Clone)]
struct ParsedTrack {
    track_id: u32,
    handler_type: [u8; 4],
    timescale: u32,
    tkhd_payload: Vec<u8>,
    mdhd_payload: Vec<u8>,
    hdlr_payload: Vec<u8>,
    media_header_box: Vec<u8>,
    dinf_box: Vec<u8>,
    stsd_payload: Vec<u8>,
    samples: Vec<ParsedSample>,
}

fn read_moov_from_open_file(
    file: &mut std::fs::File,
    file_len: u64,
    path: &Path,
) -> Result<(Vec<u8>, usize)> {
    use std::io::{Read, Seek, SeekFrom};
    let file_len_usize = usize::try_from(file_len).map_err(|_| {
        anyhow!(
            "MP4 segment {} exceeds addressable size ({} bytes)",
            path.display(),
            file_len
        )
    })?;
    let mut pos = 0u64;
    let mut hdr = [0u8; 8];
    let mut boxes_seen = 0usize;
    while pos.checked_add(8).is_some_and(|end| end <= file_len) {
        if boxes_seen >= MAX_BOXES_PER_LEVEL {
            break;
        }
        boxes_seen += 1;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut hdr)?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let btype = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, hdr_len) = if size32 == 1 {
            if pos.checked_add(16).is_none_or(|end| end > file_len) {
                break;
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext)?;
            (u64::from_be_bytes(ext), 16u64)
        } else if size32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (size32, 8u64)
        };
        let Some(next_pos) = pos.checked_add(box_size) else {
            break;
        };
        if box_size < hdr_len || next_pos > file_len {
            break;
        }
        if &btype == b"moov" {
            let payload_u64 = box_size - hdr_len;
            if payload_u64 > MAX_MOOV_BYTES {
                bail!(
                    "moov box exceeds maximum allowed size in {}",
                    path.display()
                );
            }
            let payload_len = payload_u64 as usize;
            let mut buf = vec![0u8; payload_len];
            file.read_exact(&mut buf)?;
            return Ok((buf, file_len_usize));
        }
        pos = next_pos;
    }
    bail!("no moov box found in {}", path.display())
}

fn read_moov_from_file(path: &Path) -> Result<(Vec<u8>, usize)> {
    let (mut file, file_len) = open_validated_segment_file(path)?;
    read_moov_from_open_file(&mut file, file_len, path)
}

fn parse_tracks_from_moov(
    moov_payload: &[u8],
    file_len: usize,
) -> Result<(Vec<u8>, Vec<ParsedTrack>)> {
    let moov_boxes = iter_boxes(moov_payload);
    let mvhd_payload = find_box(&moov_boxes, b"mvhd")
        .ok_or_else(|| anyhow!("missing mvhd inside moov"))?
        .to_vec();
    let min_mvhd_len = match mvhd_payload.first().copied() {
        Some(0) => 20usize,
        Some(1) => 32usize,
        _ => bail!("unsupported or empty mvhd version"),
    };
    if mvhd_payload.len() < min_mvhd_len {
        bail!("mvhd payload too short for version");
    }

    let mut tracks = Vec::new();
    let mut trak_boxes_seen = 0usize;
    for b in &moov_boxes {
        if &b.box_type != b"trak" {
            continue;
        }
        trak_boxes_seen += 1;
        if trak_boxes_seen > MAX_TRAK_BOXES {
            bail!("moov contains too many trak boxes (exceeds maximum allowed {MAX_TRAK_BOXES})");
        }
        if let Ok(mut t) = parse_single_trak(b.payload) {
            // Sanitize sample bounds; if an audio (`soun`) track has corrupted or out-of-bounds
            // samples or an empty sample table, strip the corrupted audio samples/track cleanly
            // so video (`vide`) fMP4 fragment generation never fails.
            if &t.handler_type == b"soun" {
                t.samples.retain(|s| {
                    s.size > 0
                        && s.duration > 0
                        && s.offset
                            .checked_add(s.size as usize)
                            .is_some_and(|end| end <= file_len)
                });
                let soun_bytes: Option<usize> = t
                    .samples
                    .iter()
                    .try_fold(0usize, |acc, s| acc.checked_add(s.size as usize));
                let Some(soun_total) = soun_bytes else {
                    continue;
                };
                if t.samples.is_empty() || soun_total > file_len {
                    continue;
                }
            } else {
                t.samples.retain(|s| {
                    s.size > 0
                        && s.offset
                            .checked_add(s.size as usize)
                            .is_some_and(|end| end <= file_len)
                });
                if t.samples.is_empty() {
                    continue;
                }
            }
            tracks.push(t);
            if tracks.len() >= MAX_TRACKS {
                break;
            }
        }
    }
    if tracks.iter().any(|t| &t.handler_type != b"soun") {
        let total_all: Option<usize> = tracks
            .iter()
            .flat_map(|t| t.samples.iter())
            .try_fold(0usize, |acc, s| acc.checked_add(s.size as usize));
        if total_all.is_none_or(|tot| tot > file_len) {
            tracks.retain(|t| &t.handler_type != b"soun");
        }
    }
    if tracks.is_empty() {
        bail!("no valid tracks found in moov");
    }
    Ok((mvhd_payload, tracks))
}

fn parse_single_trak(trak_payload: &[u8]) -> Result<ParsedTrack> {
    let trak_boxes = iter_boxes(trak_payload);
    let tkhd = find_box(&trak_boxes, b"tkhd").ok_or_else(|| anyhow!("missing tkhd"))?;
    if tkhd.len() < 24 {
        bail!("tkhd too short");
    }
    let tkhd_ver = tkhd[0];
    let track_id = if tkhd_ver == 1 {
        if tkhd.len() < 36 {
            bail!("tkhd v1 too short");
        }
        u32::from_be_bytes([tkhd[20], tkhd[21], tkhd[22], tkhd[23]])
    } else if tkhd_ver == 0 {
        u32::from_be_bytes([tkhd[12], tkhd[13], tkhd[14], tkhd[15]])
    } else {
        bail!("unsupported tkhd version {tkhd_ver}");
    };

    let mdia = find_box(&trak_boxes, b"mdia").ok_or_else(|| anyhow!("missing mdia"))?;
    let mdia_boxes = iter_boxes(mdia);
    let mdhd = find_box(&mdia_boxes, b"mdhd").ok_or_else(|| anyhow!("missing mdhd"))?;
    if mdhd.len() < 20 {
        bail!("mdhd too short");
    }
    let mdhd_ver = mdhd[0];
    let timescale = if mdhd_ver == 1 {
        if mdhd.len() < 32 {
            bail!("mdhd v1 too short");
        }
        u32::from_be_bytes([mdhd[20], mdhd[21], mdhd[22], mdhd[23]])
    } else if mdhd_ver == 0 {
        u32::from_be_bytes([mdhd[12], mdhd[13], mdhd[14], mdhd[15]])
    } else {
        bail!("unsupported mdhd version {mdhd_ver}");
    }
    .max(1);

    let hdlr = find_box(&mdia_boxes, b"hdlr").ok_or_else(|| anyhow!("missing hdlr"))?;
    if hdlr.len() < 12 {
        bail!("hdlr too short");
    }
    let handler_type = [hdlr[8], hdlr[9], hdlr[10], hdlr[11]];

    let minf = find_box(&mdia_boxes, b"minf").ok_or_else(|| anyhow!("missing minf"))?;
    let minf_boxes = iter_boxes(minf);

    let media_header_box = if let Some(vmhd) = find_box(&minf_boxes, b"vmhd") {
        make_box(b"vmhd", vmhd)
    } else if let Some(smhd) = find_box(&minf_boxes, b"smhd") {
        make_box(b"smhd", smhd)
    } else {
        make_full_box(b"nmhd", 0, 0, &[])
    };

    let dinf_box = if let Some(dinf) = find_box(&minf_boxes, b"dinf") {
        make_box(b"dinf", dinf)
    } else {
        let dref = make_full_box(
            b"dref",
            0,
            0,
            &[
                0, 0, 0, 1, // entry_count = 1
                0, 0, 0, 12, b'u', b'r', b'l', b' ', 0, 0, 0, 1,
            ],
        );
        make_box(b"dinf", &dref)
    };

    let stbl = find_box(&minf_boxes, b"stbl").ok_or_else(|| anyhow!("missing stbl"))?;
    let stbl_boxes = iter_boxes(stbl);
    let stsd = find_box(&stbl_boxes, b"stsd").ok_or_else(|| anyhow!("missing stsd"))?;
    if stsd.len() < 8 {
        bail!("stsd too short");
    }

    let samples = parse_sample_table(&stbl_boxes, &handler_type)?;

    Ok(ParsedTrack {
        track_id,
        handler_type,
        timescale,
        tkhd_payload: tkhd.to_vec(),
        mdhd_payload: mdhd.to_vec(),
        hdlr_payload: hdlr.to_vec(),
        media_header_box,
        dinf_box,
        stsd_payload: stsd.to_vec(),
        samples,
    })
}

fn parse_sample_table(
    stbl_boxes: &[Mp4BoxSlice<'_>],
    handler_type: &[u8; 4],
) -> Result<Vec<ParsedSample>> {
    // 1. Parse stsz (sample sizes)
    let stsz = find_box(stbl_boxes, b"stsz").ok_or_else(|| anyhow!("missing stsz"))?;
    if stsz.len() < 12 {
        bail!("stsz too short");
    }
    let fixed_size = u32::from_be_bytes([stsz[4], stsz[5], stsz[6], stsz[7]]);
    let sample_count = u32::from_be_bytes([stsz[8], stsz[9], stsz[10], stsz[11]]) as usize;
    if sample_count > MAX_SAMPLES_PER_TRACK {
        bail!(
            "stsz sample_count ({sample_count}) exceeds maximum allowed ({MAX_SAMPLES_PER_TRACK})"
        );
    }
    let mut sizes = Vec::with_capacity(sample_count);
    if fixed_size != 0 {
        sizes.resize(sample_count, fixed_size);
    } else {
        let needed = 12usize
            .checked_add(
                sample_count
                    .checked_mul(4)
                    .ok_or_else(|| anyhow!("stsz size overflow"))?,
            )
            .ok_or_else(|| anyhow!("stsz size overflow"))?;
        if stsz.len() < needed {
            bail!("stsz table truncated");
        }
        for i in 0..sample_count {
            let p = 12 + i * 4;
            sizes.push(u32::from_be_bytes([
                stsz[p],
                stsz[p + 1],
                stsz[p + 2],
                stsz[p + 3],
            ]));
        }
    }

    // 2. Parse stts (sample durations)
    let stts = find_box(stbl_boxes, b"stts").ok_or_else(|| anyhow!("missing stts"))?;
    let mut durations = Vec::with_capacity(sample_count);
    if stts.len() >= 8 {
        let entry_count = u32::from_be_bytes([stts[4], stts[5], stts[6], stts[7]]) as usize;
        for i in 0..entry_count.min(MAX_TABLE_ENTRIES) {
            let Some(p) = i.checked_mul(8).and_then(|o| o.checked_add(8)) else {
                break;
            };
            if p + 8 > stts.len() || durations.len() >= sample_count {
                break;
            }
            let count =
                u32::from_be_bytes([stts[p], stts[p + 1], stts[p + 2], stts[p + 3]]) as usize;
            let delta = u32::from_be_bytes([stts[p + 4], stts[p + 5], stts[p + 6], stts[p + 7]]);
            let take = count.min(sample_count.saturating_sub(durations.len()));
            durations.extend(std::iter::repeat_n(delta, take));
        }
    }
    if durations.len() < sample_count {
        let pad_val = durations.last().copied().unwrap_or(1024);
        durations.resize(sample_count, pad_val);
    }

    // 3. Parse ctts (optional composition time offsets)
    let mut cts_offsets = vec![0i32; sample_count];
    if let Some(ctts) = find_box(stbl_boxes, b"ctts")
        && ctts.len() >= 8
    {
        let entry_count = u32::from_be_bytes([ctts[4], ctts[5], ctts[6], ctts[7]]) as usize;
        let mut idx = 0usize;
        for i in 0..entry_count.min(MAX_TABLE_ENTRIES) {
            let Some(p) = i.checked_mul(8).and_then(|o| o.checked_add(8)) else {
                break;
            };
            if p + 8 > ctts.len() || idx >= sample_count {
                break;
            }
            let count =
                u32::from_be_bytes([ctts[p], ctts[p + 1], ctts[p + 2], ctts[p + 3]]) as usize;
            let offset = i32::from_be_bytes([ctts[p + 4], ctts[p + 5], ctts[p + 6], ctts[p + 7]]);
            let take = count.min(sample_count.saturating_sub(idx));
            cts_offsets[idx..idx + take].fill(offset);
            idx += take;
        }
    }

    // 4. Parse stss (sync samples / keyframes)
    let stss = find_box(stbl_boxes, b"stss");
    // ISO-BMFF defines every sample as sync when the optional stss box is absent.
    // An explicitly empty (or truncated) table must not receive that default.
    let mut sync_flags = vec![handler_type != b"vide" || stss.is_none(); sample_count];
    if let Some(stss) = stss
        && stss.len() >= 8
    {
        let entry_count = u32::from_be_bytes([stss[4], stss[5], stss[6], stss[7]]) as usize;
        for i in 0..entry_count.min(MAX_TABLE_ENTRIES) {
            let Some(p) = i.checked_mul(4).and_then(|o| o.checked_add(8)) else {
                break;
            };
            if p + 4 > stss.len() {
                break;
            }
            let sample_num =
                u32::from_be_bytes([stss[p], stss[p + 1], stss[p + 2], stss[p + 3]]) as usize;
            if sample_num >= 1 && sample_num <= sample_count {
                sync_flags[sample_num - 1] = true;
            }
        }
    }

    // 5. Parse stco / co64 (chunk offsets) and stsc (sample-to-chunk)
    let mut chunk_offsets = Vec::new();
    if let Some(stco) = find_box(stbl_boxes, b"stco")
        && stco.len() >= 8
    {
        let entry_count = u32::from_be_bytes([stco[4], stco[5], stco[6], stco[7]]) as usize;
        for i in 0..entry_count.min(MAX_TABLE_ENTRIES) {
            let Some(p) = i.checked_mul(4).and_then(|o| o.checked_add(8)) else {
                break;
            };
            if p + 4 > stco.len() {
                break;
            }
            chunk_offsets.push(
                u32::from_be_bytes([stco[p], stco[p + 1], stco[p + 2], stco[p + 3]]) as usize,
            );
        }
    } else if let Some(co64) = find_box(stbl_boxes, b"co64")
        && co64.len() >= 8
    {
        let entry_count = u32::from_be_bytes([co64[4], co64[5], co64[6], co64[7]]) as usize;
        for i in 0..entry_count.min(MAX_TABLE_ENTRIES) {
            let Some(p) = i.checked_mul(8).and_then(|o| o.checked_add(8)) else {
                break;
            };
            if p + 8 > co64.len() {
                break;
            }
            let raw_off = u64::from_be_bytes([
                co64[p],
                co64[p + 1],
                co64[p + 2],
                co64[p + 3],
                co64[p + 4],
                co64[p + 5],
                co64[p + 6],
                co64[p + 7],
            ]);
            let off = usize::try_from(raw_off).map_err(|_| anyhow!("co64 offset overflow"))?;
            chunk_offsets.push(off);
        }
    }

    let stsc = find_box(stbl_boxes, b"stsc").ok_or_else(|| anyhow!("missing stsc"))?;
    let mut stsc_entries: Vec<(usize, usize)> = Vec::new();
    if stsc.len() >= 8 {
        let entry_count = u32::from_be_bytes([stsc[4], stsc[5], stsc[6], stsc[7]]) as usize;
        for i in 0..entry_count.min(MAX_TABLE_ENTRIES) {
            let Some(p) = i.checked_mul(12).and_then(|o| o.checked_add(8)) else {
                break;
            };
            if p + 12 > stsc.len() {
                break;
            }
            let first_chunk =
                u32::from_be_bytes([stsc[p], stsc[p + 1], stsc[p + 2], stsc[p + 3]]) as usize;
            let samples_per_chunk =
                u32::from_be_bytes([stsc[p + 4], stsc[p + 5], stsc[p + 6], stsc[p + 7]]) as usize;
            let norm_first = first_chunk.max(1);
            if let Some(last) = stsc_entries.last_mut() {
                if norm_first == last.0 {
                    last.1 = samples_per_chunk;
                } else if norm_first > last.0 {
                    stsc_entries.push((norm_first, samples_per_chunk));
                }
            } else {
                stsc_entries.push((norm_first, samples_per_chunk));
            }
        }
    }

    let mut samples = Vec::with_capacity(sample_count);
    let mut sample_idx = 0usize;
    let mut stsc_cursor = 0usize;
    let mut spc = 1usize;
    for (chunk_idx_0, &chunk_offset) in chunk_offsets.iter().enumerate() {
        let chunk_num_1 = chunk_idx_0 + 1;
        while stsc_cursor < stsc_entries.len() && chunk_num_1 >= stsc_entries[stsc_cursor].0 {
            spc = stsc_entries[stsc_cursor].1;
            stsc_cursor += 1;
        }
        let mut cur_offset = chunk_offset;
        let take = spc.min(sample_count.saturating_sub(sample_idx));
        for _ in 0..take {
            let sz = sizes[sample_idx];
            samples.push(ParsedSample {
                offset: cur_offset,
                size: sz,
                duration: durations[sample_idx],
                cts_offset: cts_offsets[sample_idx],
                is_sync: sync_flags[sample_idx],
            });
            cur_offset = cur_offset
                .checked_add(sz as usize)
                .ok_or_else(|| anyhow!("sample offset overflow"))?;
            sample_idx += 1;
        }
        if sample_idx >= sample_count {
            break;
        }
    }

    Ok(samples)
}

/// Synthesizes an HLS fMP4 initialization segment (`init-v1-a1.mp4`: `ftyp` + `moov` with `mvex`)
/// from the `moov` atom of a standard MP4 recording file.
pub fn build_init_mp4(first_segment_path: &Path) -> Result<Vec<u8>> {
    let (moov_payload, file_len) = read_moov_from_file(first_segment_path)?;
    let (mut mvhd, tracks) = parse_tracks_from_moov(&moov_payload, file_len)?;

    // Zero out duration in mvhd so players treat this as a fragmented stream
    if mvhd[0] == 1 && mvhd.len() >= 32 {
        mvhd[24..32].fill(0);
    } else if mvhd[0] == 0 && mvhd.len() >= 20 {
        mvhd[16..20].fill(0);
    }

    let mut moov_children = Vec::new();
    moov_children.extend_from_slice(&make_box(b"mvhd", &mvhd));

    let mut mvex_children = Vec::new();

    for t in &tracks {
        let mut tkhd = t.tkhd_payload.clone();
        if tkhd[0] == 1 && tkhd.len() >= 36 {
            tkhd[28..36].fill(0);
        } else if tkhd[0] == 0 && tkhd.len() >= 24 {
            tkhd[20..24].fill(0);
        }
        let mut mdhd = t.mdhd_payload.clone();
        if mdhd[0] == 1 && mdhd.len() >= 32 {
            mdhd[24..32].fill(0);
        } else if mdhd[0] == 0 && mdhd.len() >= 20 {
            mdhd[16..20].fill(0);
        }

        // Empty sample table boxes required by ISO-BMFF for fragmented MP4 init segments
        let mut stbl_children = Vec::new();
        stbl_children.extend_from_slice(&make_box(b"stsd", &t.stsd_payload));
        stbl_children.extend_from_slice(&make_full_box(b"stts", 0, 0, &[0, 0, 0, 0]));
        stbl_children.extend_from_slice(&make_full_box(b"stsc", 0, 0, &[0, 0, 0, 0]));
        stbl_children.extend_from_slice(&make_full_box(b"stsz", 0, 0, &[0, 0, 0, 0, 0, 0, 0, 0]));
        stbl_children.extend_from_slice(&make_full_box(b"stco", 0, 0, &[0, 0, 0, 0]));
        let stbl_box = make_box(b"stbl", &stbl_children);

        let mut minf_children = Vec::new();
        minf_children.extend_from_slice(&t.media_header_box);
        minf_children.extend_from_slice(&t.dinf_box);
        minf_children.extend_from_slice(&stbl_box);
        let minf_box = make_box(b"minf", &minf_children);

        let mut mdia_children = Vec::new();
        mdia_children.extend_from_slice(&make_box(b"mdhd", &mdhd));
        mdia_children.extend_from_slice(&make_box(b"hdlr", &t.hdlr_payload));
        mdia_children.extend_from_slice(&minf_box);
        let mdia_box = make_box(b"mdia", &mdia_children);

        let mut trak_children = Vec::new();
        trak_children.extend_from_slice(&make_box(b"tkhd", &tkhd));
        trak_children.extend_from_slice(&mdia_box);
        moov_children.extend_from_slice(&make_box(b"trak", &trak_children));

        // Build trex entry for mvex
        let mut trex_body = Vec::with_capacity(20);
        trex_body.extend_from_slice(&t.track_id.to_be_bytes());
        trex_body.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index = 1
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration = 0
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size = 0
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags = 0
        mvex_children.extend_from_slice(&make_full_box(b"trex", 0, 0, &trex_body));
    }

    moov_children.extend_from_slice(&make_box(b"mvex", &mvex_children));

    let ftyp_payload = b"isom\x00\x00\x02\x00isomiso6dashmp41";
    let mut out = make_box(b"ftyp", ftyp_payload);
    out.extend_from_slice(&make_box(b"moov", &moov_children));
    Ok(out)
}

/// Synthesizes an HLS fMP4 media segment (`seg-N-v1-a1.m4s`: `moof` + `mdat`)
/// from a standard MP4 recording file on disk without loading the full source MP4 into heap twice.
pub fn build_media_segment_m4s(
    segment_path: &Path,
    sequence_number: u32,
    base_time_seconds: f64,
) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let (mut file, expected_len) = open_validated_segment_file(segment_path)?;
    let (moov_payload, file_len) = read_moov_from_open_file(&mut file, expected_len, segment_path)?;
    let (_mvhd, tracks) = parse_tracks_from_moov(&moov_payload, file_len)?;
    drop(moov_payload);

    // Two-pass moof construction so `data_offset` in each `trun` points accurately into `mdat`
    let build_moof = |data_offsets: &[i32]| -> Vec<u8> {
        let mut moof_children = Vec::new();
        moof_children.extend_from_slice(&make_full_box(
            b"mfhd",
            0,
            0,
            &sequence_number.to_be_bytes(),
        ));

        for (idx, t) in tracks.iter().enumerate() {
            let mut traf_children = Vec::new();
            // tfhd: flags = 0x020000 (default-base-is-moof)
            traf_children.extend_from_slice(&make_full_box(
                b"tfhd",
                0,
                0x020000,
                &t.track_id.to_be_bytes(),
            ));

            // tfdt v1: 64-bit baseMediaDecodeTime in track timescale units
            let safe_base_sec = if base_time_seconds.is_finite() {
                base_time_seconds.clamp(0.0, 315_360_000.0)
            } else {
                0.0
            };
            let base_dts = (safe_base_sec * (t.timescale as f64)).round() as u64;
            traf_children.extend_from_slice(&make_full_box(b"tfdt", 1, 0, &base_dts.to_be_bytes()));

            let has_cts = t.samples.iter().any(|s| s.cts_offset != 0);
            // trun flags:
            // 0x000001 = data-offset-present
            // 0x000100 = sample-duration-present
            // 0x000200 = sample-size-present
            // 0x000400 = sample-flags-present
            // 0x000800 = sample-composition-time-offsets-present
            let trun_flags = if has_cts { 0x000F01 } else { 0x000701 };
            let mut trun_body =
                Vec::with_capacity(8 + t.samples.len() * if has_cts { 16 } else { 12 });
            trun_body.extend_from_slice(&(t.samples.len() as u32).to_be_bytes());
            trun_body.extend_from_slice(&data_offsets[idx].to_be_bytes());

            for s in &t.samples {
                trun_body.extend_from_slice(&s.duration.to_be_bytes());
                trun_body.extend_from_slice(&s.size.to_be_bytes());
                let flags: u32 = if s.is_sync {
                    0x0200_0000 // depends_on=2 (does not depend on others / I-frame)
                } else {
                    0x0101_0000 // depends_on=1, is_non_sync=1
                };
                trun_body.extend_from_slice(&flags.to_be_bytes());
                if has_cts {
                    trun_body.extend_from_slice(&s.cts_offset.to_be_bytes());
                }
            }

            let trun_version = if has_cts { 1 } else { 0 };
            traf_children.extend_from_slice(&make_full_box(
                b"trun",
                trun_version,
                trun_flags,
                &trun_body,
            ));
            moof_children.extend_from_slice(&make_box(b"traf", &traf_children));
        }

        make_box(b"moof", &moof_children)
    };

    let dummy_offsets = vec![0i32; tracks.len()];
    let initial_moof = build_moof(&dummy_offsets);
    let moof_len = initial_moof.len();

    let mut real_offsets = Vec::with_capacity(tracks.len());
    let mut total_mdat_payload = 0usize;
    for t in &tracks {
        // +8 for the mdat box header (size + 'mdat')
        let data_off_usize = moof_len
            .checked_add(8)
            .and_then(|v| v.checked_add(total_mdat_payload))
            .ok_or_else(|| anyhow!("trun data_offset overflow"))?;
        let data_off_i32 =
            i32::try_from(data_off_usize).map_err(|_| anyhow!("trun data_offset exceeds i32"))?;
        real_offsets.push(data_off_i32);
        for s in &t.samples {
            total_mdat_payload = total_mdat_payload
                .checked_add(s.size as usize)
                .ok_or_else(|| anyhow!("mdat payload size overflow"))?;
        }
    }
    if total_mdat_payload > file_len {
        bail!(
            "mdat sample table payload ({total_mdat_payload} bytes) exceeds source segment file size ({file_len} bytes)"
        );
    }

    let final_moof = build_moof(&real_offsets);
    let mdat_box_size = u32::try_from(
        8usize
            .checked_add(total_mdat_payload)
            .ok_or_else(|| anyhow!("mdat box size overflow"))?,
    )
    .map_err(|_| anyhow!("mdat box size exceeds u32"))?;
    let total_out_cap = final_moof
        .len()
        .checked_add(8)
        .and_then(|v| v.checked_add(total_mdat_payload))
        .ok_or_else(|| anyhow!("output buffer size overflow"))?;
    let mut out = Vec::with_capacity(total_out_cap);
    out.extend_from_slice(&final_moof);
    out.extend_from_slice(&mdat_box_size.to_be_bytes());
    out.extend_from_slice(b"mdat");

    // Coalesce contiguous sample runs per track so sequential chunks read in one syscall directly into `out`.
    for t in &tracks {
        let mut idx = 0usize;
        while idx < t.samples.len() {
            let run_start = t.samples[idx].offset;
            let mut run_end = run_start
                .checked_add(t.samples[idx].size as usize)
                .ok_or_else(|| anyhow!("sample offset overflow"))?;
            if run_end > file_len {
                bail!("sample offset out of bounds in {}", segment_path.display());
            }
            idx += 1;
            while idx < t.samples.len() && t.samples[idx].offset == run_end {
                let next_end = run_end
                    .checked_add(t.samples[idx].size as usize)
                    .ok_or_else(|| anyhow!("sample offset overflow"))?;
                if next_end > file_len {
                    bail!("sample offset out of bounds in {}", segment_path.display());
                }
                run_end = next_end;
                idx += 1;
            }
            let run_len = run_end - run_start;
            if run_len == 0 {
                continue;
            }
            let dst_offset = out.len();
            out.resize(dst_offset + run_len, 0u8);
            file.seek(SeekFrom::Start(run_start as u64))?;
            file.read_exact(&mut out[dst_offset..dst_offset + run_len])
                .with_context(|| {
                    format!(
                        "failed to read sample range {run_start}..{run_end} from {}",
                        segment_path.display()
                    )
                })?;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_sample_fixture(sync_samples: Option<&[u32]>) -> Vec<u8> {
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
        let mdat = make_box(b"mdat", &[0x65; 12]);
        let mut tkhd_body = vec![0; 80];
        tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes());
        let mut mdhd_body = vec![0; 20];
        mdhd_body[8..12].copy_from_slice(&90_000u32.to_be_bytes());
        let mut hdlr_body = vec![0; 20];
        hdlr_body[4..8].copy_from_slice(b"vide");
        let mut stbl = Vec::new();
        // Three fixed-size samples in one chunk, each lasting 3,000 ticks.
        for (kind, fields) in [
            (b"stsz", vec![4u32, 3]),
            (b"stts", vec![1, 3, 3_000]),
            (b"stsc", vec![1, 1, 3, 1]),
            (b"stco", vec![1, (ftyp.len() + 8) as u32]),
        ] {
            let body: Vec<_> = fields.iter().flat_map(|v| v.to_be_bytes()).collect();
            stbl.extend_from_slice(&make_full_box(kind, 0, 0, &body));
        }
        stbl.extend_from_slice(&make_full_box(b"stsd", 0, 0, &1u32.to_be_bytes()));
        if let Some(entries) = sync_samples {
            let mut body = (entries.len() as u32).to_be_bytes().to_vec();
            for entry in entries {
                body.extend_from_slice(&entry.to_be_bytes());
            }
            stbl.extend_from_slice(&make_full_box(b"stss", 0, 0, &body));
        }
        let minf = make_box(b"minf", &make_box(b"stbl", &stbl));
        let mdia = make_box(
            b"mdia",
            &[
                make_full_box(b"mdhd", 0, 0, &mdhd_body),
                make_full_box(b"hdlr", 0, 0, &hdlr_body),
                minf,
            ]
            .concat(),
        );
        let trak = make_box(
            b"trak",
            &[make_full_box(b"tkhd", 0, 3, &tkhd_body), mdia].concat(),
        );
        let moov = make_box(
            b"moov",
            &[make_full_box(b"mvhd", 0, 0, &[0; 96]), trak].concat(),
        );
        [ftyp, mdat, moov].concat()
    }

    #[test]
    fn remux_preserves_sync_samples_for_absent_explicit_and_empty_stss() {
        let cases: [(Option<&[u32]>, [u32; 3]); 3] = [
            (None, [0x0200_0000; 3]),
            (Some(&[1, 3]), [0x0200_0000, 0x0101_0000, 0x0200_0000]),
            (Some(&[]), [0x0101_0000; 3]),
        ];
        for (idx, (sync_samples, expected_flags)) in cases.into_iter().enumerate() {
            let path = std::env::temp_dir().join(format!(
                "ninjanvr-vod-sync-samples-{}-{idx}.mp4",
                std::process::id()
            ));
            std::fs::write(&path, sync_sample_fixture(sync_samples)).unwrap();
            let result = build_media_segment_m4s(&path, 1, 0.0);
            std::fs::remove_file(&path).unwrap();
            let fragment = result.unwrap();
            let boxes = iter_boxes(&fragment);
            let moof = iter_boxes(find_box(&boxes, b"moof").unwrap());
            let traf = iter_boxes(find_box(&moof, b"traf").unwrap());
            let trun = find_box(&traf, b"trun").unwrap();
            assert_eq!(u32::from_be_bytes(trun[4..8].try_into().unwrap()), 3);
            let flags: Vec<_> = trun[12..]
                .as_chunks::<12>()
                .0
                .iter()
                .map(|sample| u32::from_be_bytes(sample[8..12].try_into().unwrap()))
                .collect();
            assert_eq!(flags, expected_flags, "stss entries: {sync_samples:?}");
            assert_eq!(find_box(&boxes, b"mdat").unwrap(), &[0x65; 12]);
        }
    }

    #[test]
    fn master_and_media_playlists_include_discontinuity_on_gap() {
        let master = build_master_playlist();
        assert!(master.contains("index-v1-a1.m3u8"));

        let segs = vec![
            RecordingRow {
                id: "1".to_string(),
                camera: "cam".to_string(),
                path: "/a.mp4".to_string(),
                start_time: 100.0,
                end_time: 110.0,
                duration: 10.0,
                motion: 0,
                objects: 0,
                dbfs: 0,
                segment_size: 1.0,
                regions: 0,
                motion_heatmap: None,
            },
            RecordingRow {
                id: "2".to_string(),
                camera: "cam".to_string(),
                path: "/b.mp4".to_string(),
                start_time: 120.0,
                end_time: 130.0,
                duration: 10.0,
                motion: 0,
                objects: 0,
                dbfs: 0,
                segment_size: 1.0,
                regions: 0,
                motion_heatmap: None,
            },
        ];
        let m3u8 = build_media_playlist(&segs).unwrap();
        assert!(m3u8.contains("#EXT-X-MAP:URI=\"init-v1-a1.mp4\""));
        assert!(m3u8.contains("#EXT-X-DISCONTINUITY"));
        assert!(m3u8.contains("seg-1-v1-a1.m4s"));
        assert!(m3u8.contains("seg-2-v1-a1.m4s"));
    }

    #[test]
    fn remuxes_video_when_soun_track_is_corrupted_or_out_of_bounds() {
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
        let video_sample = vec![0x65u8; 64];
        let mdat_offset = (ftyp.len() + 8) as u32;
        let mdat = make_box(b"mdat", &video_sample);

        let build_trak =
            |track_id: u32, handler: &[u8; 4], sample_offset: u32, sample_size: u32| {
                let mut tkhd_body = vec![0u8; 80];
                tkhd_body[8..12].copy_from_slice(&track_id.to_be_bytes());
                let tkhd = make_full_box(b"tkhd", 0, 3, &tkhd_body);

                let mut mdhd_body = vec![0u8; 20];
                mdhd_body[8..12].copy_from_slice(&90000u32.to_be_bytes());
                mdhd_body[12..16].copy_from_slice(&90000u32.to_be_bytes());
                let mdhd = make_full_box(b"mdhd", 0, 0, &mdhd_body);

                let mut hdlr_body = vec![0u8; 20];
                hdlr_body[4..8].copy_from_slice(handler);
                let hdlr = make_full_box(b"hdlr", 0, 0, &hdlr_body);

                let stsd = make_full_box(b"stsd", 0, 0, &[0, 0, 0, 1]);
                let mut stsz_body = Vec::new();
                stsz_body.extend_from_slice(&sample_size.to_be_bytes());
                stsz_body.extend_from_slice(&1u32.to_be_bytes());
                let stsz = make_full_box(b"stsz", 0, 0, &stsz_body);

                let mut stts_body = Vec::new();
                stts_body.extend_from_slice(&1u32.to_be_bytes());
                stts_body.extend_from_slice(&1u32.to_be_bytes());
                stts_body.extend_from_slice(&3000u32.to_be_bytes());
                let stts = make_full_box(b"stts", 0, 0, &stts_body);

                let mut stsc_body = Vec::new();
                stsc_body.extend_from_slice(&1u32.to_be_bytes());
                stsc_body.extend_from_slice(&1u32.to_be_bytes());
                stsc_body.extend_from_slice(&1u32.to_be_bytes());
                stsc_body.extend_from_slice(&1u32.to_be_bytes());
                let stsc = make_full_box(b"stsc", 0, 0, &stsc_body);

                let mut stco_body = Vec::new();
                stco_body.extend_from_slice(&1u32.to_be_bytes());
                stco_body.extend_from_slice(&sample_offset.to_be_bytes());
                let stco = make_full_box(b"stco", 0, 0, &stco_body);

                let mut stbl_children = Vec::new();
                stbl_children.extend_from_slice(&stsd);
                stbl_children.extend_from_slice(&stsz);
                stbl_children.extend_from_slice(&stts);
                stbl_children.extend_from_slice(&stsc);
                stbl_children.extend_from_slice(&stco);
                let stbl = make_box(b"stbl", &stbl_children);
                let minf = make_box(b"minf", &stbl);

                let mut mdia_children = Vec::new();
                mdia_children.extend_from_slice(&mdhd);
                mdia_children.extend_from_slice(&hdlr);
                mdia_children.extend_from_slice(&minf);
                let mdia = make_box(b"mdia", &mdia_children);

                let mut trak_children = Vec::new();
                trak_children.extend_from_slice(&tkhd);
                trak_children.extend_from_slice(&mdia);
                make_box(b"trak", &trak_children)
            };

        let mvhd = make_full_box(b"mvhd", 0, 0, &[0u8; 96]);
        let vide_trak = build_trak(1, b"vide", mdat_offset, video_sample.len() as u32);
        // Corrupted soun track pointing far past EOF (999_999)
        let corrupt_soun_trak = build_trak(2, b"soun", 999_999, 512);

        let mut moov_children = Vec::new();
        moov_children.extend_from_slice(&mvhd);
        moov_children.extend_from_slice(&vide_trak);
        moov_children.extend_from_slice(&corrupt_soun_trak);
        let moov = make_box(b"moov", &moov_children);

        let mut mp4_bytes = Vec::new();
        mp4_bytes.extend_from_slice(&ftyp);
        mp4_bytes.extend_from_slice(&mdat);
        mp4_bytes.extend_from_slice(&moov);

        let tmp_path = std::env::temp_dir().join("ninjanvr-vod-corrupt-soun-test.mp4");
        std::fs::write(&tmp_path, &mp4_bytes).unwrap();

        let init = build_init_mp4(&tmp_path).expect("init mp4 should succeed despite corrupt soun");
        let m4s = build_media_segment_m4s(&tmp_path, 1, 0.0)
            .expect("m4s segment should succeed despite corrupt soun");

        assert!(init.len() > 64);
        assert!(m4s.ends_with(&video_sample));
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn hybrid_substream_and_mainstream_segments_emit_discontinuity_and_map_tags() {
        let segs = vec![
            RecordingRow {
                id: "sub1".to_string(),
                camera: "cam".to_string(),
                path: "/sub1.mp4".to_string(),
                start_time: 100.0,
                end_time: 110.0,
                duration: 10.0,
                motion: 0,
                objects: 0,
                dbfs: 0,
                segment_size: 0.4, // 640x360 substream
                regions: 0,
                motion_heatmap: None,
            },
            RecordingRow {
                id: "main2".to_string(),
                camera: "cam".to_string(),
                path: "/main2.mp4".to_string(),
                start_time: 110.0,
                end_time: 120.0,
                duration: 10.0,
                motion: 120,
                objects: 1,
                dbfs: 0,
                segment_size: 4.5, // 1920x1080 main stream event
                regions: 1,
                motion_heatmap: None,
            },
        ];
        let resolutions = [(640, 360), (1920, 1080)];
        let m3u8 = build_media_playlist_with_resolutions(&segs, Some(&resolutions)).unwrap();
        assert!(m3u8.contains("#EXT-X-DISCONTINUITY"));
        assert!(m3u8.contains("#EXT-X-MAP:URI=\"init-v1-a1.mp4?seg=2\""));
    }

    #[test]
    fn refreshes_init_map_when_resolution_returns_after_unprobed_tier_switch() {
        let segments: Vec<_> = [1.0, 5.0, 5.0, 5.0]
            .into_iter()
            .enumerate()
            .map(|(idx, segment_size)| {
                let start_time = 100.0 + idx as f64 * 10.0;
                RecordingRow {
                    id: idx.to_string(),
                    camera: "cam".to_string(),
                    path: format!("/{idx}.mp4"),
                    start_time,
                    end_time: start_time + 10.0,
                    duration: 10.0,
                    motion: 0,
                    objects: 0,
                    dbfs: 0,
                    segment_size,
                    regions: 0,
                    motion_heatmap: None,
                }
            })
            .collect();
        let resolution = Some((640, 360));
        let resolutions = [resolution, None, resolution, resolution];

        let playlist =
            build_media_playlist_with_optional_resolutions(&segments, &resolutions).unwrap();
        let maps_and_discontinuities: Vec<_> = playlist
            .lines()
            .filter(|line| line.starts_with("#EXT-X-MAP:") || *line == "#EXT-X-DISCONTINUITY")
            .collect();
        assert_eq!(
            maps_and_discontinuities,
            [
                "#EXT-X-MAP:URI=\"init-v1-a1.mp4\"",
                "#EXT-X-DISCONTINUITY",
                "#EXT-X-MAP:URI=\"init-v1-a1.mp4?seg=2\"",
                "#EXT-X-DISCONTINUITY",
                "#EXT-X-MAP:URI=\"init-v1-a1.mp4?seg=3\"",
            ]
        );
    }

    #[test]
    fn probe_mp4_resolution_parses_v0_and_v1_tkhd_fixed_point_dimensions() {
        let build_resolution_mp4 = |version: u8, width: u32, height: u32| -> Vec<u8> {
            let body_len = if version == 1 { 92 } else { 80 };
            let mut tkhd_body = vec![0u8; body_len];
            let track_id_pos = if version == 1 { 16 } else { 8 };
            tkhd_body[track_id_pos..track_id_pos + 4].copy_from_slice(&1u32.to_be_bytes());
            let w_fixed = width << 16;
            let h_fixed = height << 16;
            tkhd_body[body_len - 8..body_len - 4].copy_from_slice(&w_fixed.to_be_bytes());
            tkhd_body[body_len - 4..body_len].copy_from_slice(&h_fixed.to_be_bytes());
            let tkhd = make_full_box(b"tkhd", version, 3, &tkhd_body);

            let mut hdlr_body = vec![0u8; 20];
            hdlr_body[4..8].copy_from_slice(b"vide");
            let hdlr = make_full_box(b"hdlr", 0, 0, &hdlr_body);
            let mdia = make_box(b"mdia", &hdlr);

            let mut trak_children = Vec::new();
            trak_children.extend_from_slice(&tkhd);
            trak_children.extend_from_slice(&mdia);
            let trak = make_box(b"trak", &trak_children);
            let moov = make_box(b"moov", &trak);

            let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
            let mut out = Vec::new();
            out.extend_from_slice(&ftyp);
            out.extend_from_slice(&moov);
            out
        };

        let tmp_v0 = std::env::temp_dir().join("ninjanvr-vod-res-v0-1920x1080.mp4");
        let tmp_v1 = std::env::temp_dir().join("ninjanvr-vod-res-v1-640x360.mp4");
        std::fs::write(&tmp_v0, build_resolution_mp4(0, 1920, 1080)).unwrap();
        std::fs::write(&tmp_v1, build_resolution_mp4(1, 640, 360)).unwrap();

        assert_eq!(probe_mp4_resolution(&tmp_v0), Some((1920, 1080)));
        assert_eq!(probe_mp4_resolution(&tmp_v1), Some((640, 360)));

        let _ = std::fs::remove_file(&tmp_v0);
        let _ = std::fs::remove_file(&tmp_v1);
    }

    #[test]
    fn build_master_m3u8_and_build_media_m3u8_format_hls_v7_tags_and_program_date_time() {
        let master = build_master_m3u8();
        assert!(master.starts_with("#EXTM3U\n"));
        assert!(master.contains("#EXT-X-STREAM-INF:"));
        assert!(master.contains("index-v1-a1.m3u8"));

        let segs = vec![RecordingRow {
            id: "seg_1".to_string(),
            camera: "front_door".to_string(),
            path: "/media/ninjanvr/recordings/2026-11-02/14/front_door/05.10.mp4".to_string(),
            start_time: 1_793_628_310.0, // 2026-11-02T14:05:10.000Z
            end_time: 1_793_628_320.0,
            duration: 10.0,
            motion: 12,
            objects: 1,
            dbfs: -20,
            segment_size: 2.5,
            regions: 1,
            motion_heatmap: None,
        }];

        let media = build_media_m3u8(&segs).unwrap();
        assert!(media.starts_with("#EXTM3U\n"));
        assert!(media.contains("#EXT-X-VERSION:7"));
        assert!(media.contains("#EXT-X-MAP:URI=\"init-v1-a1.mp4\""));
        assert!(media.contains("#EXT-X-PROGRAM-DATE-TIME:2026-11-02T14:05:10.000Z"));
        assert!(media.contains("#EXTINF:10.000,"));
        assert!(media.contains("seg-1-v1-a1.m4s"));
        assert!(media.contains("#EXT-X-ENDLIST"));
    }

    #[test]
    fn build_init_and_m4s_support_co64_multi_entry_stsc_ctts_and_dual_av_interleaving() {
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");

        // Video samples: 3 samples across 2 chunks (chunk 1 has 2 samples, chunk 2 has 1 sample)
        let v_sample_1 = vec![0x11u8; 32];
        let v_sample_2 = vec![0x22u8; 24];
        let v_sample_3 = vec![0x33u8; 40];
        // Audio samples: 2 samples in 1 chunk
        let a_sample_1 = vec![0xAAu8; 16];
        let a_sample_2 = vec![0xBBu8; 16];

        let mdat_header_end = (ftyp.len() + 8) as u64;
        let v_chunk1_offset = mdat_header_end;
        let a_chunk1_offset = v_chunk1_offset + (v_sample_1.len() + v_sample_2.len()) as u64;
        let v_chunk2_offset = a_chunk1_offset + (a_sample_1.len() + a_sample_2.len()) as u64;

        let mut mdat_payload = Vec::new();
        mdat_payload.extend_from_slice(&v_sample_1);
        mdat_payload.extend_from_slice(&v_sample_2);
        mdat_payload.extend_from_slice(&a_sample_1);
        mdat_payload.extend_from_slice(&a_sample_2);
        mdat_payload.extend_from_slice(&v_sample_3);
        let mdat = make_box(b"mdat", &mdat_payload);

        // Build video trak (track_id = 1, handler = vide/avc1, co64, 2-entry stsc, non-zero ctts)
        let mut v_tkhd_body = vec![0u8; 80];
        v_tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes());
        v_tkhd_body[72..76].copy_from_slice(&(1920u32 << 16).to_be_bytes());
        v_tkhd_body[76..80].copy_from_slice(&(1080u32 << 16).to_be_bytes());
        let v_tkhd = make_full_box(b"tkhd", 0, 3, &v_tkhd_body);

        let mut v_mdhd_body = vec![0u8; 20];
        v_mdhd_body[8..12].copy_from_slice(&90_000u32.to_be_bytes());
        v_mdhd_body[12..16].copy_from_slice(&9_000u32.to_be_bytes());
        let v_mdhd = make_full_box(b"mdhd", 0, 0, &v_mdhd_body);

        let mut v_hdlr_body = vec![0u8; 20];
        v_hdlr_body[4..8].copy_from_slice(b"vide");
        let v_hdlr = make_full_box(b"hdlr", 0, 0, &v_hdlr_body);

        let mut v_stsd_body = Vec::new();
        v_stsd_body.extend_from_slice(&1u32.to_be_bytes());
        v_stsd_body.extend_from_slice(&make_box(b"avc1", &[0u8; 24]));
        let v_stsd = make_full_box(b"stsd", 0, 0, &v_stsd_body);

        // Variable stsz (fixed_size = 0, sample_count = 3)
        let mut v_stsz_body = Vec::new();
        v_stsz_body.extend_from_slice(&0u32.to_be_bytes());
        v_stsz_body.extend_from_slice(&3u32.to_be_bytes());
        v_stsz_body.extend_from_slice(&(v_sample_1.len() as u32).to_be_bytes());
        v_stsz_body.extend_from_slice(&(v_sample_2.len() as u32).to_be_bytes());
        v_stsz_body.extend_from_slice(&(v_sample_3.len() as u32).to_be_bytes());
        let v_stsz = make_full_box(b"stsz", 0, 0, &v_stsz_body);

        let mut v_stts_body = Vec::new();
        v_stts_body.extend_from_slice(&1u32.to_be_bytes());
        v_stts_body.extend_from_slice(&3u32.to_be_bytes());
        v_stts_body.extend_from_slice(&3000u32.to_be_bytes());
        let v_stts = make_full_box(b"stts", 0, 0, &v_stts_body);

        // Non-zero ctts composition offsets: sample 1 = +3000, samples 2..3 = +1500
        let mut v_ctts_body = Vec::new();
        v_ctts_body.extend_from_slice(&2u32.to_be_bytes()); // 2 entries
        v_ctts_body.extend_from_slice(&1u32.to_be_bytes());
        v_ctts_body.extend_from_slice(&3000i32.to_be_bytes());
        v_ctts_body.extend_from_slice(&2u32.to_be_bytes());
        v_ctts_body.extend_from_slice(&1500i32.to_be_bytes());
        let v_ctts = make_full_box(b"ctts", 0, 0, &v_ctts_body);

        // stss: only sample 1 is sync
        let mut v_stss_body = Vec::new();
        v_stss_body.extend_from_slice(&1u32.to_be_bytes());
        v_stss_body.extend_from_slice(&1u32.to_be_bytes());
        let v_stss = make_full_box(b"stss", 0, 0, &v_stss_body);

        // Multi-entry stsc: chunk 1 has 2 samples, chunk 2 has 1 sample
        let mut v_stsc_body = Vec::new();
        v_stsc_body.extend_from_slice(&2u32.to_be_bytes()); // 2 entries
        v_stsc_body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk = 1
        v_stsc_body.extend_from_slice(&2u32.to_be_bytes()); // samples_per_chunk = 2
        v_stsc_body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index = 1
        v_stsc_body.extend_from_slice(&2u32.to_be_bytes()); // first_chunk = 2
        v_stsc_body.extend_from_slice(&1u32.to_be_bytes()); // samples_per_chunk = 1
        v_stsc_body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index = 1
        let v_stsc = make_full_box(b"stsc", 0, 0, &v_stsc_body);

        // co64 (64-bit chunk offsets for the 2 video chunks)
        let mut v_co64_body = Vec::new();
        v_co64_body.extend_from_slice(&2u32.to_be_bytes());
        v_co64_body.extend_from_slice(&v_chunk1_offset.to_be_bytes());
        v_co64_body.extend_from_slice(&v_chunk2_offset.to_be_bytes());
        let v_co64 = make_full_box(b"co64", 0, 0, &v_co64_body);

        let mut v_stbl_children = Vec::new();
        v_stbl_children.extend_from_slice(&v_stsd);
        v_stbl_children.extend_from_slice(&v_stsz);
        v_stbl_children.extend_from_slice(&v_stts);
        v_stbl_children.extend_from_slice(&v_ctts);
        v_stbl_children.extend_from_slice(&v_stss);
        v_stbl_children.extend_from_slice(&v_stsc);
        v_stbl_children.extend_from_slice(&v_co64);
        let v_stbl = make_box(b"stbl", &v_stbl_children);
        let v_minf = make_box(b"minf", &v_stbl);
        let mut v_mdia_children = Vec::new();
        v_mdia_children.extend_from_slice(&v_mdhd);
        v_mdia_children.extend_from_slice(&v_hdlr);
        v_mdia_children.extend_from_slice(&v_minf);
        let v_mdia = make_box(b"mdia", &v_mdia_children);
        let mut v_trak_children = Vec::new();
        v_trak_children.extend_from_slice(&v_tkhd);
        v_trak_children.extend_from_slice(&v_mdia);
        let v_trak = make_box(b"trak", &v_trak_children);

        // Build audio trak (track_id = 2, handler = soun/mp4a, co64)
        let mut a_tkhd_body = vec![0u8; 80];
        a_tkhd_body[8..12].copy_from_slice(&2u32.to_be_bytes());
        let a_tkhd = make_full_box(b"tkhd", 0, 3, &a_tkhd_body);

        let mut a_mdhd_body = vec![0u8; 20];
        a_mdhd_body[8..12].copy_from_slice(&48_000u32.to_be_bytes());
        a_mdhd_body[12..16].copy_from_slice(&2048u32.to_be_bytes());
        let a_mdhd = make_full_box(b"mdhd", 0, 0, &a_mdhd_body);

        let mut a_hdlr_body = vec![0u8; 20];
        a_hdlr_body[4..8].copy_from_slice(b"soun");
        let a_hdlr = make_full_box(b"hdlr", 0, 0, &a_hdlr_body);

        let mut a_stsd_body = Vec::new();
        a_stsd_body.extend_from_slice(&1u32.to_be_bytes());
        a_stsd_body.extend_from_slice(&make_box(b"mp4a", &[0u8; 20]));
        let a_stsd = make_full_box(b"stsd", 0, 0, &a_stsd_body);

        let mut a_stsz_body = Vec::new();
        a_stsz_body.extend_from_slice(&(a_sample_1.len() as u32).to_be_bytes());
        a_stsz_body.extend_from_slice(&2u32.to_be_bytes());
        let a_stsz = make_full_box(b"stsz", 0, 0, &a_stsz_body);

        let mut a_stts_body = Vec::new();
        a_stts_body.extend_from_slice(&1u32.to_be_bytes());
        a_stts_body.extend_from_slice(&2u32.to_be_bytes());
        a_stts_body.extend_from_slice(&1024u32.to_be_bytes());
        let a_stts = make_full_box(b"stts", 0, 0, &a_stts_body);

        let mut a_stsc_body = Vec::new();
        a_stsc_body.extend_from_slice(&1u32.to_be_bytes());
        a_stsc_body.extend_from_slice(&1u32.to_be_bytes());
        a_stsc_body.extend_from_slice(&2u32.to_be_bytes());
        a_stsc_body.extend_from_slice(&1u32.to_be_bytes());
        let a_stsc = make_full_box(b"stsc", 0, 0, &a_stsc_body);

        let mut a_co64_body = Vec::new();
        a_co64_body.extend_from_slice(&1u32.to_be_bytes());
        a_co64_body.extend_from_slice(&a_chunk1_offset.to_be_bytes());
        let a_co64 = make_full_box(b"co64", 0, 0, &a_co64_body);

        let mut a_stbl_children = Vec::new();
        a_stbl_children.extend_from_slice(&a_stsd);
        a_stbl_children.extend_from_slice(&a_stsz);
        a_stbl_children.extend_from_slice(&a_stts);
        a_stbl_children.extend_from_slice(&a_stsc);
        a_stbl_children.extend_from_slice(&a_co64);
        let a_stbl = make_box(b"stbl", &a_stbl_children);
        let a_minf = make_box(b"minf", &a_stbl);
        let mut a_mdia_children = Vec::new();
        a_mdia_children.extend_from_slice(&a_mdhd);
        a_mdia_children.extend_from_slice(&a_hdlr);
        a_mdia_children.extend_from_slice(&a_minf);
        let a_mdia = make_box(b"mdia", &a_mdia_children);
        let mut a_trak_children = Vec::new();
        a_trak_children.extend_from_slice(&a_tkhd);
        a_trak_children.extend_from_slice(&a_mdia);
        let a_trak = make_box(b"trak", &a_trak_children);

        let mvhd = make_full_box(b"mvhd", 0, 0, &[0u8; 96]);
        let mut moov_children = Vec::new();
        moov_children.extend_from_slice(&mvhd);
        moov_children.extend_from_slice(&v_trak);
        moov_children.extend_from_slice(&a_trak);
        let moov = make_box(b"moov", &moov_children);

        let mut mp4_bytes = Vec::new();
        mp4_bytes.extend_from_slice(&ftyp);
        mp4_bytes.extend_from_slice(&mdat);
        mp4_bytes.extend_from_slice(&moov);

        let tmp_path = std::env::temp_dir().join("ninjanvr-vod-co64-ctts-av.mp4");
        std::fs::write(&tmp_path, &mp4_bytes).unwrap();

        // 1. Verify build_init_mp4 contains mvex with 2 trex boxes (track 1 and track 2)
        let init_bytes = build_init_mp4(&tmp_path).expect("build_init_mp4");
        let init_boxes = iter_boxes(&init_bytes);
        let init_moov = find_box(&init_boxes, b"moov").expect("moov in init");
        let init_moov_boxes = iter_boxes(init_moov);
        let mvex = find_box(&init_moov_boxes, b"mvex").expect("mvex in init moov");
        let mvex_boxes = iter_boxes(mvex);
        let trex_boxes: Vec<_> = mvex_boxes
            .iter()
            .filter(|b| &b.box_type == b"trex")
            .collect();
        assert_eq!(trex_boxes.len(), 2, "expected 2 trex boxes in mvex");
        assert_eq!(
            u32::from_be_bytes(trex_boxes[0].payload[4..8].try_into().unwrap()),
            1
        );
        assert_eq!(
            u32::from_be_bytes(trex_boxes[1].payload[4..8].try_into().unwrap()),
            2
        );

        // 2. Verify build_media_segment_m4s trun flags (0x000F01 for vide with ctts, 0x000701 for soun)
        // and verify sample payload integrity in mdat
        let m4s_bytes =
            build_media_segment_m4s(&tmp_path, 3, 20.0).expect("build_media_segment_m4s");
        let m4s_boxes = iter_boxes(&m4s_bytes);
        let moof = find_box(&m4s_boxes, b"moof").expect("moof in m4s");
        let m4s_mdat = find_box(&m4s_boxes, b"mdat").expect("mdat in m4s");

        let moof_boxes = iter_boxes(moof);
        let trafs: Vec<_> = moof_boxes
            .iter()
            .filter(|b| &b.box_type == b"traf")
            .collect();
        assert_eq!(trafs.len(), 2, "expected 2 traf boxes (vide + soun)");

        // Video traf (track 1): trun version 1, flags 0x000F01, sample_count = 3
        let v_traf_boxes = iter_boxes(trafs[0].payload);
        let v_trun = find_box(&v_traf_boxes, b"trun").expect("video trun");
        let v_trun_vf = u32::from_be_bytes(v_trun[0..4].try_into().unwrap());
        assert_eq!(
            v_trun_vf >> 24,
            1,
            "video trun version must be 1 when ctts present"
        );
        assert_eq!(
            v_trun_vf & 0x00FF_FFFF,
            0x000F01,
            "video trun flags must be 0x000F01 when ctts present"
        );
        let v_sample_count = u32::from_be_bytes(v_trun[4..8].try_into().unwrap());
        assert_eq!(v_sample_count, 3);
        let v_flags_1 = u32::from_be_bytes(v_trun[20..24].try_into().unwrap());
        let v_cts_1 = i32::from_be_bytes(v_trun[24..28].try_into().unwrap());
        let v_flags_2 = u32::from_be_bytes(v_trun[36..40].try_into().unwrap());
        let v_cts_2 = i32::from_be_bytes(v_trun[40..44].try_into().unwrap());
        assert_eq!(v_flags_1, 0x0200_0000);
        assert_eq!(v_cts_1, 3000);
        assert_eq!(v_flags_2, 0x0101_0000);
        assert_eq!(v_cts_2, 1500);

        // Audio traf (track 2): trun version 0, flags 0x000701, sample_count = 2
        let a_traf_boxes = iter_boxes(trafs[1].payload);
        let a_trun = find_box(&a_traf_boxes, b"trun").expect("audio trun");
        let a_trun_vf = u32::from_be_bytes(a_trun[0..4].try_into().unwrap());
        assert_eq!(a_trun_vf & 0x00FF_FFFF, 0x000701);
        let a_sample_count = u32::from_be_bytes(a_trun[4..8].try_into().unwrap());
        assert_eq!(a_sample_count, 2);

        // Verify reassembled mdat payload integrity (v_sample_1 + v_sample_2 + v_sample_3 + a_sample_1 + a_sample_2)
        let mut expected_mdat = Vec::new();
        expected_mdat.extend_from_slice(&v_sample_1);
        expected_mdat.extend_from_slice(&v_sample_2);
        expected_mdat.extend_from_slice(&v_sample_3);
        expected_mdat.extend_from_slice(&a_sample_1);
        expected_mdat.extend_from_slice(&a_sample_2);
        assert_eq!(m4s_mdat, expected_mdat.as_slice());

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn format_program_date_time_utc_handles_epoch_leap_year_and_ms_rollover() {
        assert_eq!(
            format_program_date_time_utc(0.0),
            "1970-01-01T00:00:00.000Z"
        );
        // Negative timestamp clamps to 0.0
        assert_eq!(
            format_program_date_time_utc(-50.0),
            "1970-01-01T00:00:00.000Z"
        );
        // 2024 leap year Feb 29 23:59:59.500 UTC (1709251199.5)
        assert_eq!(
            format_program_date_time_utc(1_709_251_199.5),
            "2024-02-29T23:59:59.500Z"
        );
        // Sub-millisecond rounding rollover (.9999 -> next second .000)
        assert_eq!(
            format_program_date_time_utc(1709251199.9999),
            "2024-03-01T00:00:00.000Z"
        );
    }

    #[test]
    fn iter_boxes_parses_size64_eof_boxes_and_stops_on_truncated_headers() {
        // 1. 64-bit extended box (size32 == 1, 16-byte header, total size 20 -> 4-byte payload)
        let mut buf = Vec::new();
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(b"mdat");
        buf.extend_from_slice(&20u64.to_be_bytes());
        buf.extend_from_slice(b"ABCD");

        // 2. Box extending to EOF (size32 == 0, 8-byte header -> remaining 3 bytes)
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(b"free");
        buf.extend_from_slice(b"XYZ");

        let boxes = iter_boxes(&buf);
        assert_eq!(boxes.len(), 2);
        assert_eq!(&boxes[0].box_type, b"mdat");
        assert_eq!(boxes[0].payload, b"ABCD");
        assert_eq!(&boxes[1].box_type, b"free");
        assert_eq!(boxes[1].payload, b"XYZ");

        // 3. Invalid header with size32 < 8 (e.g. 4) or truncated size64 stops cleanly without panic
        let mut malformed = Vec::new();
        malformed.extend_from_slice(&4u32.to_be_bytes());
        malformed.extend_from_slice(b"bad!");
        assert!(iter_boxes(&malformed).is_empty());

        let mut truncated_64 = Vec::new();
        truncated_64.extend_from_slice(&1u32.to_be_bytes());
        truncated_64.extend_from_slice(b"mdat");
        truncated_64.extend_from_slice(&[0u8; 4]); // fewer than 16 bytes
        assert!(iter_boxes(&truncated_64).is_empty());
    }

    #[test]
    fn build_media_playlist_handles_empty_segments_and_time_gap_without_map_duplication() {
        let empty_m3u8 = build_media_playlist_with_resolutions(&[], None).unwrap();
        assert!(empty_m3u8.contains("#EXT-X-TARGETDURATION:10"));
        assert!(empty_m3u8.contains("#EXT-X-MAP:URI=\"init-v1-a1.mp4\""));
        assert!(empty_m3u8.contains("#EXT-X-ENDLIST"));
        assert!(!empty_m3u8.contains("#EXT-X-DISCONTINUITY"));

        // Two segments with identical resolution and bitrate but a 10s time gap
        let segs = vec![
            RecordingRow {
                id: "s1".to_string(),
                camera: "cam".to_string(),
                path: "/1.mp4".to_string(),
                start_time: 100.0,
                end_time: 110.0,
                duration: 10.0,
                motion: 0,
                objects: 0,
                dbfs: 0,
                segment_size: 2.0,
                regions: 0,
                motion_heatmap: None,
            },
            RecordingRow {
                id: "s2".to_string(),
                camera: "cam".to_string(),
                path: "/2.mp4".to_string(),
                start_time: 120.0,
                end_time: 130.0,
                duration: 10.0,
                motion: 0,
                objects: 0,
                dbfs: 0,
                segment_size: 2.0,
                regions: 0,
                motion_heatmap: None,
            },
        ];
        let res = [(1920, 1080), (1920, 1080)];
        let m3u8 = build_media_playlist_with_resolutions(&segs, Some(&res)).unwrap();
        assert_eq!(m3u8.matches("#EXT-X-DISCONTINUITY").count(), 1);
        // Only the initial #EXT-X-MAP should be present since neither resolution nor tier changed
        assert_eq!(m3u8.matches("#EXT-X-MAP:").count(), 1);

        // Contiguous segments with identical known resolution (1920x1080) but a >3.2x VBR bitrate spike
        // must NOT emit a false tier_switched discontinuity
        let vbr_segs = vec![
            RecordingRow {
                id: "v1".to_string(),
                camera: "cam".to_string(),
                path: "/v1.mp4".to_string(),
                start_time: 200.0,
                end_time: 210.0,
                duration: 10.0,
                motion: 0,
                objects: 0,
                dbfs: 0,
                segment_size: 1.0,
                regions: 0,
                motion_heatmap: None,
            },
            RecordingRow {
                id: "v2".to_string(),
                camera: "cam".to_string(),
                path: "/v2.mp4".to_string(),
                start_time: 210.0,
                end_time: 220.0,
                duration: 10.0,
                motion: 500,
                objects: 1,
                dbfs: 0,
                segment_size: 5.0,
                regions: 1,
                motion_heatmap: None,
            },
        ];
        let vbr_m3u8 = build_media_playlist_with_resolutions(&vbr_segs, Some(&res)).unwrap();
        assert_eq!(vbr_m3u8.matches("#EXT-X-DISCONTINUITY").count(), 0);
        assert_eq!(vbr_m3u8.matches("#EXT-X-MAP:").count(), 1);
    }

    #[test]
    fn fmp4_classifier_distinguishes_init_segment_sync_keyframe_and_non_sync_fragments() {
        // 1. Synthesize init-v1-a1.mp4 (ftyp + moov)
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso6dashmp41");
        let mvhd = make_full_box(b"mvhd", 0, 0, &[0u8; 96]);
        let moov = make_box(b"moov", &mvhd);
        let mut init_seg = Vec::new();
        init_seg.extend_from_slice(&ftyp);
        init_seg.extend_from_slice(&moov);

        assert!(is_fmp4_init_segment(&init_seg));
        assert!(!is_fmp4_sync_fragment(&init_seg));

        // Helper to build moof+mdat fragment with sample-flags-present (0x000701)
        let build_fragment = |track_id: u32, sample_flags: u32| -> Vec<u8> {
            let mfhd = make_full_box(b"mfhd", 0, 0, &1u32.to_be_bytes());
            let tfhd = make_full_box(b"tfhd", 0, 0x020000, &track_id.to_be_bytes());
            let mut trun_body = Vec::new();
            trun_body.extend_from_slice(&1u32.to_be_bytes()); // sample_count = 1
            trun_body.extend_from_slice(&64i32.to_be_bytes()); // data_offset
            trun_body.extend_from_slice(&3000u32.to_be_bytes()); // sample_duration
            trun_body.extend_from_slice(&128u32.to_be_bytes()); // sample_size
            trun_body.extend_from_slice(&sample_flags.to_be_bytes()); // sample_flags
            let trun = make_full_box(b"trun", 0, 0x000701, &trun_body);
            let mut traf_children = Vec::new();
            traf_children.extend_from_slice(&tfhd);
            traf_children.extend_from_slice(&trun);
            let traf = make_box(b"traf", &traf_children);
            let mut moof_children = Vec::new();
            moof_children.extend_from_slice(&mfhd);
            moof_children.extend_from_slice(&traf);
            let moof_box = make_box(b"moof", &moof_children);
            let mdat_box = make_box(b"mdat", &[0x65u8; 32]);
            let mut frag = Vec::new();
            frag.extend_from_slice(&moof_box);
            frag.extend_from_slice(&mdat_box);
            frag
        };

        // 2. Keyframe moof+mdat (flags = 0x0200_0000 -> sample_depends_on == 2)
        let keyframe_frag = build_fragment(1, 0x0200_0000);
        assert!(!is_fmp4_init_segment(&keyframe_frag));
        assert!(is_fmp4_sync_fragment(&keyframe_frag));

        // 3. Non-sync delta moof+mdat (flags = 0x0101_0000 -> sample_depends_on == 1, is_non_sync == 1)
        let delta_frag = build_fragment(1, 0x0101_0000);
        assert!(!is_fmp4_init_segment(&delta_frag));
        assert!(!is_fmp4_sync_fragment(&delta_frag));

        // 3b. Standalone audio moof+mdat (track_id = 2, flags = 0x0200_0000) must NOT be classified as a video sync keyframe
        let audio_frag = build_fragment(2, 0x0200_0000);
        assert!(!is_fmp4_init_segment(&audio_frag));
        assert!(!is_fmp4_sync_fragment(&audio_frag));

        // 4. Test first-sample-flags-present (0x000004) & tfhd default-sample-flags-present (0x000020)
        let mut trun_first_flag_body = Vec::new();
        trun_first_flag_body.extend_from_slice(&1u32.to_be_bytes()); // sample_count
        trun_first_flag_body.extend_from_slice(&0x0200_0000u32.to_be_bytes()); // first_sample_flags (sync)
        let trun_first_sync = make_full_box(b"trun", 0, 0x000004, &trun_first_flag_body);
        assert_eq!(
            parse_trun_first_sample_is_sync(&trun_first_sync[8..], None),
            Some(true)
        );

        let trun_default_only = make_full_box(b"trun", 0, 0x000000, &1u32.to_be_bytes());
        assert_eq!(
            parse_trun_first_sample_is_sync(&trun_default_only[8..], Some(0x0101_0000)),
            Some(false)
        );
        assert_eq!(
            parse_trun_first_sample_is_sync(&trun_default_only[8..], Some(0x0000_0000)),
            Some(true)
        );
    }

    #[test]
    fn rejects_oom_stsz_billion_spin_tables_chunk_aliasing_overflow_and_traversal() {
        // 1. VOD-01: stsz with fixed_size = 1 and sample_count = u32::MAX must fail immediately without 148 GB OOM
        let mut oom_stsz_body = Vec::new();
        oom_stsz_body.extend_from_slice(&1u32.to_be_bytes()); // fixed_size = 1
        oom_stsz_body.extend_from_slice(&u32::MAX.to_be_bytes()); // sample_count = 4,294,967,295
        let oom_stsz = make_full_box(b"stsz", 0, 0, &oom_stsz_body);
        let oom_stbl = make_box(b"stbl", &oom_stsz);
        let oom_stbl_boxes = iter_boxes(&oom_stbl[8..]);
        let err_oom = parse_sample_table(&oom_stbl_boxes, b"vide")
            .expect_err("oversized stsz sample_count must fail fast");
        assert!(err_oom.to_string().contains("exceeds maximum allowed"));

        // 2. VOD-02 & VOD-03: stts, ctts, stco, co64, and stsc with entry_count = u32::MAX or run count = u32::MAX
        //    must terminate in O(1) without 4.29B iteration spin loops, and co64 offset near u64::MAX must not overflow
        let mut stsz_2_body = Vec::new();
        stsz_2_body.extend_from_slice(&64u32.to_be_bytes()); // fixed_size = 64
        stsz_2_body.extend_from_slice(&2u32.to_be_bytes()); // sample_count = 2
        let stsz_2 = make_full_box(b"stsz", 0, 0, &stsz_2_body);

        let mut stts_spin_body = Vec::new();
        stts_spin_body.extend_from_slice(&u32::MAX.to_be_bytes()); // entry_count = u32::MAX
        stts_spin_body.extend_from_slice(&u32::MAX.to_be_bytes()); // run count = u32::MAX
        stts_spin_body.extend_from_slice(&3000u32.to_be_bytes()); // delta = 3000
        let stts_spin = make_full_box(b"stts", 0, 0, &stts_spin_body);

        let mut ctts_spin_body = Vec::new();
        ctts_spin_body.extend_from_slice(&u32::MAX.to_be_bytes()); // entry_count = u32::MAX
        ctts_spin_body.extend_from_slice(&u32::MAX.to_be_bytes()); // run count = u32::MAX
        ctts_spin_body.extend_from_slice(&1500i32.to_be_bytes()); // offset = 1500
        let ctts_spin = make_full_box(b"ctts", 0, 0, &ctts_spin_body);

        let mut stsc_spin_body = Vec::new();
        stsc_spin_body.extend_from_slice(&u32::MAX.to_be_bytes()); // entry_count = u32::MAX
        stsc_spin_body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk = 1
        stsc_spin_body.extend_from_slice(&u32::MAX.to_be_bytes()); // samples_per_chunk = u32::MAX
        stsc_spin_body.extend_from_slice(&1u32.to_be_bytes());
        let stsc_spin = make_full_box(b"stsc", 0, 0, &stsc_spin_body);

        let mut co64_overflow_body = Vec::new();
        co64_overflow_body.extend_from_slice(&u32::MAX.to_be_bytes()); // entry_count = u32::MAX
        co64_overflow_body.extend_from_slice(&(u64::MAX - 10).to_be_bytes()); // offset near u64::MAX -> cur_offset + 64 overflows!
        let co64_overflow = make_full_box(b"co64", 0, 0, &co64_overflow_body);

        let mut spin_stbl_children = Vec::new();
        spin_stbl_children.extend_from_slice(&stsz_2);
        spin_stbl_children.extend_from_slice(&stts_spin);
        spin_stbl_children.extend_from_slice(&ctts_spin);
        spin_stbl_children.extend_from_slice(&stsc_spin);
        spin_stbl_children.extend_from_slice(&co64_overflow);
        let spin_stbl = make_box(b"stbl", &spin_stbl_children);
        let spin_stbl_boxes = iter_boxes(&spin_stbl[8..]);
        let err_overflow = parse_sample_table(&spin_stbl_boxes, b"vide")
            .expect_err("co64 offset overflow across multi-sample chunk must be rejected");
        assert!(err_overflow.to_string().contains("overflow"));

        // 3. VOD-01b: Chunk-aliasing amplification bomb (100 chunks all pointing to the same 64-byte mdat payload)
        //    must be rejected in build_media_segment_m4s because total_mdat_payload (6400) > file_bytes.len()
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
        let video_sample = vec![0x65u8; 64];
        let mdat_offset = (ftyp.len() + 8) as u32;
        let mdat = make_box(b"mdat", &video_sample);

        let mut tkhd_body = vec![0u8; 80];
        tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes());
        let tkhd = make_full_box(b"tkhd", 0, 3, &tkhd_body);
        let mut mdhd_body = vec![0u8; 20];
        mdhd_body[8..12].copy_from_slice(&90000u32.to_be_bytes());
        mdhd_body[12..16].copy_from_slice(&90000u32.to_be_bytes());
        let mdhd = make_full_box(b"mdhd", 0, 0, &mdhd_body);
        let mut hdlr_body = vec![0u8; 20];
        hdlr_body[4..8].copy_from_slice(b"vide");
        let hdlr = make_full_box(b"hdlr", 0, 0, &hdlr_body);
        let stsd = make_full_box(b"stsd", 0, 0, &[0, 0, 0, 1]);

        let mut alias_stsz_body = Vec::new();
        alias_stsz_body.extend_from_slice(&64u32.to_be_bytes());
        alias_stsz_body.extend_from_slice(&100u32.to_be_bytes()); // 100 samples of 64 bytes = 6400 bytes
        let alias_stsz = make_full_box(b"stsz", 0, 0, &alias_stsz_body);

        let mut alias_stts_body = Vec::new();
        alias_stts_body.extend_from_slice(&1u32.to_be_bytes());
        alias_stts_body.extend_from_slice(&100u32.to_be_bytes());
        alias_stts_body.extend_from_slice(&3000u32.to_be_bytes());
        let alias_stts = make_full_box(b"stts", 0, 0, &alias_stts_body);

        let mut alias_stsc_body = Vec::new();
        alias_stsc_body.extend_from_slice(&1u32.to_be_bytes());
        alias_stsc_body.extend_from_slice(&1u32.to_be_bytes());
        alias_stsc_body.extend_from_slice(&1u32.to_be_bytes()); // 1 sample per chunk
        alias_stsc_body.extend_from_slice(&1u32.to_be_bytes());
        let alias_stsc = make_full_box(b"stsc", 0, 0, &alias_stsc_body);

        let mut alias_stco_body = Vec::new();
        alias_stco_body.extend_from_slice(&100u32.to_be_bytes());
        for _ in 0..100 {
            alias_stco_body.extend_from_slice(&mdat_offset.to_be_bytes());
        }
        let alias_stco = make_full_box(b"stco", 0, 0, &alias_stco_body);

        let mut alias_stbl_children = Vec::new();
        alias_stbl_children.extend_from_slice(&stsd);
        alias_stbl_children.extend_from_slice(&alias_stsz);
        alias_stbl_children.extend_from_slice(&alias_stts);
        alias_stbl_children.extend_from_slice(&alias_stsc);
        alias_stbl_children.extend_from_slice(&alias_stco);
        let alias_stbl = make_box(b"stbl", &alias_stbl_children);
        let alias_minf = make_box(b"minf", &alias_stbl);
        let mut alias_mdia_children = Vec::new();
        alias_mdia_children.extend_from_slice(&mdhd);
        alias_mdia_children.extend_from_slice(&hdlr);
        alias_mdia_children.extend_from_slice(&alias_minf);
        let alias_mdia = make_box(b"mdia", &alias_mdia_children);
        let mut alias_trak_children = Vec::new();
        alias_trak_children.extend_from_slice(&tkhd);
        alias_trak_children.extend_from_slice(&alias_mdia);
        let alias_trak = make_box(b"trak", &alias_trak_children);
        let mvhd = make_full_box(b"mvhd", 0, 0, &[0u8; 96]);
        let mut alias_moov_children = Vec::new();
        alias_moov_children.extend_from_slice(&mvhd);
        alias_moov_children.extend_from_slice(&alias_trak);
        let alias_moov = make_box(b"moov", &alias_moov_children);

        let mut alias_mp4 = Vec::new();
        alias_mp4.extend_from_slice(&ftyp);
        alias_mp4.extend_from_slice(&mdat);
        alias_mp4.extend_from_slice(&alias_moov);

        let alias_path = std::env::temp_dir().join("ninjanvr-vod-alias-bomb.mp4");
        std::fs::write(&alias_path, &alias_mp4).unwrap();
        let err_alias = build_media_segment_m4s(&alias_path, 1, 0.0)
            .expect_err("chunk-aliasing amplification exceeding file size must be rejected");
        assert!(
            err_alias
                .to_string()
                .contains("exceeds source segment file size")
        );
        let _ = std::fs::remove_file(&alias_path);

        // 4. VOD-03 & VOD-04: 64-bit largesize overflow in read_moov_from_file, truncated v1 tkhd/mdhd, and '..' path traversal
        let mut wrap_mp4 = ftyp;
        wrap_mp4.extend_from_slice(&1u32.to_be_bytes());
        wrap_mp4.extend_from_slice(b"free");
        wrap_mp4.extend_from_slice(&(u64::MAX - 10).to_be_bytes());
        wrap_mp4.extend_from_slice(&[0u8; 16]);
        let wrap_path = std::env::temp_dir().join("ninjanvr-vod-wrap-largesize.mp4");
        std::fs::write(&wrap_path, &wrap_mp4).unwrap();
        assert!(build_init_mp4(&wrap_path).is_err());
        assert_eq!(probe_mp4_resolution(&wrap_path), None);
        let _ = std::fs::remove_file(&wrap_path);

        // Path traversal with '..' must be rejected before opening
        let trav_path = Path::new("/tmp/ninjanvr/../etc/passwd");
        assert!(build_init_mp4(trav_path).is_err());
        assert!(build_media_segment_m4s(trav_path, 1, 0.0).is_err());
        assert_eq!(probe_mp4_resolution(trav_path), None);

        // Truncated trun with data-offset-present flag (0x000001) but only 8 bytes must return None
        let truncated_trun = [0, 0, 0, 1, 0, 0, 0, 1];
        assert_eq!(
            parse_trun_first_sample_is_sync(&truncated_trun, Some(0x0200_0000)),
            None
        );
    }

    #[test]
    fn cycle2_vod_linear_stsc_cursor_trak_cap_box_cap_and_soun_alias_strip() {
        // 1. VOD-C2-01: 65,536 stco entries x 65,536 stsc entries (all first_chunk = 1, samples_per_chunk = 0)
        //    must finish in O(N) via monotonic cursor without a 4.29B iteration O(N^2) spin
        let mut stsz_body = Vec::new();
        stsz_body.extend_from_slice(&64u32.to_be_bytes());
        stsz_body.extend_from_slice(&1u32.to_be_bytes());
        let stsz = make_full_box(b"stsz", 0, 0, &stsz_body);

        let mut stts_body = Vec::new();
        stts_body.extend_from_slice(&1u32.to_be_bytes());
        stts_body.extend_from_slice(&1u32.to_be_bytes());
        stts_body.extend_from_slice(&3000u32.to_be_bytes());
        let stts = make_full_box(b"stts", 0, 0, &stts_body);

        let mut stco_body = Vec::with_capacity(4 + MAX_TABLE_ENTRIES * 4);
        stco_body.extend_from_slice(&(MAX_TABLE_ENTRIES as u32).to_be_bytes());
        for _ in 0..MAX_TABLE_ENTRIES {
            stco_body.extend_from_slice(&32u32.to_be_bytes());
        }
        let stco = make_full_box(b"stco", 0, 0, &stco_body);

        let mut stsc_body = Vec::with_capacity(4 + MAX_TABLE_ENTRIES * 12);
        stsc_body.extend_from_slice(&(MAX_TABLE_ENTRIES as u32).to_be_bytes());
        for _ in 0..MAX_TABLE_ENTRIES {
            stsc_body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk = 1
            stsc_body.extend_from_slice(&0u32.to_be_bytes()); // samples_per_chunk = 0
            stsc_body.extend_from_slice(&1u32.to_be_bytes());
        }
        let stsc = make_full_box(b"stsc", 0, 0, &stsc_body);

        let mut stbl_children = Vec::new();
        stbl_children.extend_from_slice(&stsz);
        stbl_children.extend_from_slice(&stts);
        stbl_children.extend_from_slice(&stco);
        stbl_children.extend_from_slice(&stsc);
        let stbl = make_box(b"stbl", &stbl_children);
        let stbl_boxes = iter_boxes(&stbl[8..]);
        let samples = parse_sample_table(&stbl_boxes, b"vide").expect("linear stsc cursor");
        assert!(samples.is_empty());

        // 2. VOD-C2-02a: moov with > MAX_TRAK_BOXES (e.g. 20 trak boxes) must fail fast
        let mvhd = make_full_box(b"mvhd", 0, 0, &[0u8; 96]);
        let mut many_traks_moov = mvhd.clone();
        for _ in 0..(MAX_TRAK_BOXES + 4) {
            many_traks_moov.extend_from_slice(&make_box(b"trak", &[0u8; 16]));
        }
        let err_traks = parse_tracks_from_moov(&many_traks_moov, 4096)
            .expect_err("excessive trak boxes must be rejected");
        assert!(err_traks.to_string().contains("too many trak boxes"));

        // 3. VOD-C2-02b: iter_boxes caps sibling box count at MAX_BOXES_PER_LEVEL
        let mut many_free = Vec::with_capacity((MAX_BOXES_PER_LEVEL + 100) * 8);
        for _ in 0..(MAX_BOXES_PER_LEVEL + 100) {
            many_free.extend_from_slice(&8u32.to_be_bytes());
            many_free.extend_from_slice(b"free");
        }
        assert_eq!(iter_boxes(&many_free).len(), MAX_BOXES_PER_LEVEL);

        // 4. VOD-C2-02c: soun track with chunk-aliasing (each sample fits in file_len, but sum > file_len)
        //    is stripped cleanly so video track remuxing still succeeds
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
        let video_sample = vec![0x65u8; 64];
        let mdat_offset = (ftyp.len() + 8) as u32;
        let mdat = make_box(b"mdat", &video_sample);

        let build_trak_n = |track_id: u32,
                            handler: &[u8; 4],
                            sample_offset: u32,
                            sample_size: u32,
                            chunk_count: u32| {
            let mut tkhd_body = vec![0u8; 80];
            tkhd_body[8..12].copy_from_slice(&track_id.to_be_bytes());
            let tkhd = make_full_box(b"tkhd", 0, 3, &tkhd_body);
            let mut mdhd_body = vec![0u8; 20];
            mdhd_body[8..12].copy_from_slice(&90000u32.to_be_bytes());
            mdhd_body[12..16].copy_from_slice(&90000u32.to_be_bytes());
            let mdhd = make_full_box(b"mdhd", 0, 0, &mdhd_body);
            let mut hdlr_body = vec![0u8; 20];
            hdlr_body[4..8].copy_from_slice(handler);
            let hdlr = make_full_box(b"hdlr", 0, 0, &hdlr_body);
            let stsd = make_full_box(b"stsd", 0, 0, &[0, 0, 0, 1]);

            let mut stsz_b = Vec::new();
            stsz_b.extend_from_slice(&sample_size.to_be_bytes());
            stsz_b.extend_from_slice(&chunk_count.to_be_bytes());
            let stsz_box = make_full_box(b"stsz", 0, 0, &stsz_b);

            let mut stts_b = Vec::new();
            stts_b.extend_from_slice(&1u32.to_be_bytes());
            stts_b.extend_from_slice(&chunk_count.to_be_bytes());
            stts_b.extend_from_slice(&1024u32.to_be_bytes());
            let stts_box = make_full_box(b"stts", 0, 0, &stts_b);

            let mut stsc_b = Vec::new();
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            let stsc_box = make_full_box(b"stsc", 0, 0, &stsc_b);

            let mut stco_b = Vec::new();
            stco_b.extend_from_slice(&chunk_count.to_be_bytes());
            for _ in 0..chunk_count {
                stco_b.extend_from_slice(&sample_offset.to_be_bytes());
            }
            let stco_box = make_full_box(b"stco", 0, 0, &stco_b);

            let mut stbl_c = Vec::new();
            stbl_c.extend_from_slice(&stsd);
            stbl_c.extend_from_slice(&stsz_box);
            stbl_c.extend_from_slice(&stts_box);
            stbl_c.extend_from_slice(&stsc_box);
            stbl_c.extend_from_slice(&stco_box);
            let minf = make_box(b"minf", &make_box(b"stbl", &stbl_c));
            let mut mdia_c = Vec::new();
            mdia_c.extend_from_slice(&mdhd);
            mdia_c.extend_from_slice(&hdlr);
            mdia_c.extend_from_slice(&minf);
            let mut trak_c = Vec::new();
            trak_c.extend_from_slice(&tkhd);
            trak_c.extend_from_slice(&make_box(b"mdia", &mdia_c));
            make_box(b"trak", &trak_c)
        };

        let vide_trak = build_trak_n(1, b"vide", mdat_offset, 64, 1);
        // soun track has 50 aliased chunks of 64 bytes (= 3200 bytes > ~700 byte file_len)
        let aliased_soun_trak = build_trak_n(2, b"soun", mdat_offset, 64, 50);
        let mut moov_c = Vec::new();
        moov_c.extend_from_slice(&mvhd);
        moov_c.extend_from_slice(&vide_trak);
        moov_c.extend_from_slice(&aliased_soun_trak);
        let moov = make_box(b"moov", &moov_c);

        let mut mp4_bytes = Vec::new();
        mp4_bytes.extend_from_slice(&ftyp);
        mp4_bytes.extend_from_slice(&mdat);
        mp4_bytes.extend_from_slice(&moov);

        let tmp_soun_alias = std::env::temp_dir().join("ninjanvr-vod-soun-alias-strip.mp4");
        std::fs::write(&tmp_soun_alias, &mp4_bytes).unwrap();
        let m4s = build_media_segment_m4s(&tmp_soun_alias, 1, 0.0)
            .expect("corrupted soun track with chunk aliasing should be stripped so vide succeeds");
        assert!(m4s.ends_with(&video_sample));
        let _ = std::fs::remove_file(&tmp_soun_alias);

        // 5. soun track appearing BEFORE vide in moov where soun_total <= file_len individually,
        //    but soun_total + vide_total > file_len, must also strip soun so vide remuxing succeeds
        let soun_first_trak = build_trak_n(2, b"soun", mdat_offset, 64, 12);
        let vide_second_trak = build_trak_n(1, b"vide", mdat_offset, 64, 5);
        let mut moov_soun_first = Vec::new();
        moov_soun_first.extend_from_slice(&mvhd);
        moov_soun_first.extend_from_slice(&soun_first_trak);
        moov_soun_first.extend_from_slice(&vide_second_trak);
        let mut mp4_soun_first = Vec::new();
        mp4_soun_first.extend_from_slice(&ftyp);
        mp4_soun_first.extend_from_slice(&make_box(b"mdat", &vec![0x65u8; 320]));
        mp4_soun_first.extend_from_slice(&make_box(b"moov", &moov_soun_first));
        let tmp_soun_first = std::env::temp_dir().join("ninjanvr-vod-soun-first-alias.mp4");
        std::fs::write(&tmp_soun_first, &mp4_soun_first).unwrap();
        let m4s_sf = build_media_segment_m4s(&tmp_soun_first, 1, 0.0)
            .expect("soun-first track pushing total payload over file_len must be stripped");
        assert!(m4s_sf.ends_with(&vec![0x65u8; 320]));

        // 6. TOCTOU-009: Symlink segments and non-regular paths are rejected by open_validated_segment_file (O_NOFOLLOW + fstat)
        #[cfg(unix)]
        {
            let symlink_seg = std::env::temp_dir().join("ninjanvr-vod-symlink-seg-test.mp4");
            let _ = std::fs::remove_file(&symlink_seg);
            std::os::unix::fs::symlink(&tmp_soun_first, &symlink_seg).unwrap();
            assert!(open_validated_segment_file(&symlink_seg).is_err());
            assert!(build_init_mp4(&symlink_seg).is_err());
            assert!(build_media_segment_m4s(&symlink_seg, 1, 0.0).is_err());
            assert_eq!(probe_mp4_resolution(&symlink_seg), None);
            let _ = std::fs::remove_file(&symlink_seg);
        }

        let _ = std::fs::remove_file(&tmp_soun_first);
    }

    #[test]
    fn go2rtc_placeholder_sps_dimensions_and_fmp4_init_patch_roundtrip() {
        assert_eq!(
            parse_h264_sps_dimensions(&GO2RTC_PLACEHOLDER_H264_SPS),
            Some((128, 96))
        );

        // Tapo C200 High L4.0 1920x1080 (with frame_crop_bottom_offset = 4 -> 1088 - 8 = 1080)
        let tapo_1080p_sps: [u8; 23] = [
            0x67, 0x64, 0x00, 0x28, 0xac, 0x3b, 0x50, 0x3c, 0x01, 0x13, 0xf2, 0xc2, 0x00, 0x00,
            0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x3d, 0x08,
        ];
        assert_eq!(
            parse_h264_sps_dimensions(&tapo_1080p_sps),
            Some((1920, 1080))
        );

        // Tapo C200 High L3.1 1280x720
        let tapo_720p_sps: [u8; 22] = [
            0x67, 0x64, 0x00, 0x1f, 0xac, 0x3b, 0x50, 0x28, 0x02, 0xdd, 0x08, 0x00, 0x00, 0x03,
            0x00, 0x08, 0x00, 0x00, 0x03, 0x01, 0x94, 0x20,
        ];
        assert_eq!(parse_h264_sps_dimensions(&tapo_720p_sps), Some((1280, 720)));

        // Build AVCC sync fragment (moof + mdat) containing SPS + PPS + IDR slice
        let mut mdat_payload = Vec::new();
        mdat_payload.extend_from_slice(&(tapo_1080p_sps.len() as u32).to_be_bytes());
        mdat_payload.extend_from_slice(&tapo_1080p_sps);
        let pps = [0x68u8, 0xee, 0x3c, 0xe1];
        mdat_payload.extend_from_slice(&(pps.len() as u32).to_be_bytes());
        mdat_payload.extend_from_slice(&pps);
        let idr = [0x65u8, 0x88, 0x84, 0x00];
        mdat_payload.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        mdat_payload.extend_from_slice(&idr);
        let mut fragment = make_box(b"moof", &[0u8; 8]);
        fragment.extend_from_slice(&make_box(b"mdat", &mdat_payload));
        assert_eq!(
            extract_fmp4_fragment_h264_dimensions(&fragment),
            Some((1920, 1080))
        );

        // Build fMP4 init segment with go2rtc's 128x96 placeholder SPS in avcC + 128x96 tkhd/avc1
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso6");
        let mvhd = make_full_box(b"mvhd", 0, 0, &[0u8; 96]);
        let mut tkhd_body = vec![0u8; 80];
        tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes());
        tkhd_body[72..76].copy_from_slice(&(128u32 << 16).to_be_bytes());
        tkhd_body[76..80].copy_from_slice(&(96u32 << 16).to_be_bytes());
        let tkhd = make_full_box(b"tkhd", 0, 3, &tkhd_body);

        let mut hdlr_body = vec![0u8; 20];
        hdlr_body[4..8].copy_from_slice(b"vide");
        let hdlr = make_full_box(b"hdlr", 0, 0, &hdlr_body);

        let mut avcc_body = vec![1u8, 0x42, 0x00, 0x0a, 0xff, 0xe1];
        avcc_body.extend_from_slice(&(GO2RTC_PLACEHOLDER_H264_SPS.len() as u16).to_be_bytes());
        avcc_body.extend_from_slice(&GO2RTC_PLACEHOLDER_H264_SPS);
        avcc_body.push(1);
        avcc_body.extend_from_slice(&4u16.to_be_bytes());
        avcc_body.extend_from_slice(&[0x68, 0xce, 0x38, 0x80]);
        let avcc = make_box(b"avcC", &avcc_body);

        let mut avc1_body = vec![0u8; 78];
        avc1_body[6..8].copy_from_slice(&1u16.to_be_bytes());
        avc1_body[24..26].copy_from_slice(&128u16.to_be_bytes());
        avc1_body[26..28].copy_from_slice(&96u16.to_be_bytes());
        avc1_body.extend_from_slice(&avcc);
        let avc1 = make_box(b"avc1", &avc1_body);

        let mut stsd_body = Vec::new();
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&avc1);
        let stsd = make_full_box(b"stsd", 0, 0, &stsd_body);
        let stbl = make_box(b"stbl", &stsd);
        let minf = make_box(b"minf", &stbl);
        let mut mdia_c = Vec::new();
        mdia_c.extend_from_slice(&hdlr);
        mdia_c.extend_from_slice(&minf);
        let mdia = make_box(b"mdia", &mdia_c);
        let mut trak_c = Vec::new();
        trak_c.extend_from_slice(&tkhd);
        trak_c.extend_from_slice(&mdia);
        let trak = make_box(b"trak", &trak_c);
        let mut moov_c = Vec::new();
        moov_c.extend_from_slice(&mvhd);
        moov_c.extend_from_slice(&trak);
        let moov = make_box(b"moov", &moov_c);

        let mut init_seg = Vec::new();
        init_seg.extend_from_slice(&ftyp);
        init_seg.extend_from_slice(&moov);

        assert!(fmp4_init_has_placeholder_video_dimensions(&init_seg));
        let patched = patch_fmp4_init_video_dimensions(&init_seg, 1920, 1080)
            .expect("placeholder 128x96 dimensions should be patched");
        assert_eq!(patched.len(), init_seg.len());
        assert!(!fmp4_init_has_placeholder_video_dimensions(&patched));
        assert_eq!(patch_fmp4_init_video_dimensions(&patched, 1920, 1080), None);

        let probe_tmp = std::env::temp_dir().join("ninjanvr-vod-patched-init-probe.mp4");
        std::fs::write(&probe_tmp, &patched).unwrap();
        assert_eq!(probe_mp4_resolution(&probe_tmp), Some((1920, 1080)));
        let prof = probe_mp4_stream_profile(&probe_tmp).expect("stream profile must be probed");
        assert_eq!(prof.width, 1920);
        assert_eq!(prof.height, 1080);
        assert_eq!(prof.video_codec, "avc1.42000a");
        assert_eq!(prof.audio_codec, None);
        let master_no_audio = build_master_playlist_for_profile(Some(&prof));
        assert!(master_no_audio.contains("RESOLUTION=1920x1080"));
        assert!(master_no_audio.contains("CODECS=\"avc1.42000a\""));
        assert!(!master_no_audio.contains("mp4a"));

        let hevc_prof = VodStreamProfile {
            width: 2560,
            height: 1440,
            video_codec: "hvc1.1.6.L120.B0".to_string(),
            audio_codec: Some("mp4a.40.2".to_string()),
        };
        let master_hevc = build_master_playlist_for_profile(Some(&hevc_prof));
        assert!(master_hevc.contains("RESOLUTION=2560x1440"));
        assert!(master_hevc.contains("CODECS=\"hvc1.1.6.L120.B0,mp4a.40.2\""));
        let _ = std::fs::remove_file(&probe_tmp);
    }
}
