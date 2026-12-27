//! Display-aware, hardware-decode-aware `ytdl-format` selection.
//!
//! mpv's built-in `ytdl_hook` (see docs/DEVELOPMENT.md's "How YouTube playback works") resolves a
//! YouTube (or other yt-dlp-supported) URL using mpv's own default `ytdl-format`,
//! `bestvideo+bestaudio/best`, which has no resolution ceiling and, at matched
//! resolutions, actively prefers AV1 over H.264 even where H.264 is available at
//! far higher bitrate. On a board whose hardware video decoder only understands
//! a narrow set of codecs (e.g. the Odroid C2's H.264/H.265-only `v4l2m2m`
//! path), that AV1 (or VP9) stream decodes entirely in software -- `dav1d` -- and
//! saturates a weak CPU, which is what the stutter this module fixes actually
//! was (confirmed live on real hardware; see
//! `/ai/firstmate/data/castoff-odroid-c2-youtube-stutter/report.md`).
//!
//! Two independent caps, each skipped when there's nothing to cap to:
//!
//! * **Resolution**, capped to the display actually in use. Reusing
//!   `overlay.rs`'s own established signal for "the real output size":
//!   mpv's `osd-width`/`osd-height` properties, which already reflect
//!   whatever the compositor actually negotiated (including a live resize --
//!   see `AGENTS.md`'s NixOS-VM `wlr-randr` follow-resize note) rather than a
//!   hardcoded constant. Read fresh on every `play_media` call, not cached,
//!   for the same reason `overlay.rs` rereads it on every draw. Before the
//!   window is mapped this reads back `0`; unlike `overlay.rs`'s drawing
//!   code (which needs *some* canvas to declare and falls back to a fixed
//!   1920x1080), there is no such requirement here -- an unknown display
//!   just means no resolution cap is applied, never a guessed one.
//! * **Codec**, capped to what this board's hardware decoder can actually
//!   decode, detected at runtime via the V4L2 M2M decoder devices under
//!   `/dev/video*` (`VIDIOC_QUERYCAP`/`VIDIOC_ENUM_FMT`) -- the same kind of
//!   on-device signal the diagnostic investigation used (`fuser -v
//!   /dev/video0`, `mpv --hwdec=help`). This generalizes to any board: one
//!   with a V4L2 M2M decoder that lists AV1 or VP9 support gets those
//!   codecs allowed, not force-limited to H.264. A board with *no* V4L2 M2M
//!   decoder device at all (a desktop/VM using VAAPI/NVDEC instead, or this
//!   project's own CI sandbox) reports no codecs found, and the codec cap is
//!   skipped entirely -- absence of a V4L2 M2M node is not evidence that
//!   nothing hardware-decodes, so it must never be read as "assume
//!   H.264-only"; it is read as "nothing is known, leave ytdl-format's codec
//!   choice alone."
//!
//! Both caps are env-overridable per the existing `CASTOFF_MPV_*`
//! troubleshooting-knob pattern (`player.rs`'s `vo`/`gpu-context`/`hwdec`):
//! `CASTOFF_MPV_HW_CODECS` (comma-separated codec names, same shape as
//! `CASTOFF_MPV_HWDEC`'s try-list) overrides the V4L2 probe outright, and
//! `CASTOFF_MPV_YTDL_FORMAT` overrides the whole constructed selector,
//! verbatim, bypassing both caps -- for a host this module's heuristics get
//! wrong, or content that isn't YouTube at all.
//!
//! **Not validated against real V4L2 hardware.** The ioctl request numbers
//! are computed from the same `_IOC` encoding formula the Linux kernel uses
//! for every V4L2 ioctl (checked below against the long-published
//! `VIDIOC_QUERYCAP`/`VIDIOC_ENUM_FMT` literal values), and the struct
//! layouts and buffer-type/fourcc constants are transcribed from
//! `videodev2.h`, but none of it has run against a real V4L2 M2M decoder
//! device in this pipeline (no such hardware is available here -- see the
//! task brief). A wrong assumption here fails safe: any ioctl error on a
//! given `/dev/video*` node just drops that device from consideration, so
//! the worst case is under-detecting hardware codec support (falling back to
//! today's unrestricted `ytdl-format`), never a crash and never a false
//! restriction tighter than today's behavior.

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::OnceLock;

use libmpv2::Mpv;
use tracing::{debug, warn};

/// A video codec `ytdl-format` can select for, and that a V4L2 M2M decoder
/// device can advertise support for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Codec {
    H264,
    Hevc,
    Vp8,
    Vp9,
    Av1,
}

impl Codec {
    const fn v4l2_fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
        (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
    }

    /// Map a V4L2 `pixelformat` fourcc (from `VIDIOC_ENUM_FMT` on a decoder's
    /// output/bitstream queue) to the codec it represents. Unrecognized
    /// fourccs (raw pixel formats, or a compressed format this module has no
    /// `ytdl-format` mapping for) are `None`, not an error.
    fn from_v4l2_fourcc(fourcc: u32) -> Option<Codec> {
        match fourcc {
            f if f == Self::v4l2_fourcc(b'H', b'2', b'6', b'4') => Some(Codec::H264),
            f if f == Self::v4l2_fourcc(b'H', b'E', b'V', b'C') => Some(Codec::Hevc),
            f if f == Self::v4l2_fourcc(b'V', b'P', b'8', b'0') => Some(Codec::Vp8),
            f if f == Self::v4l2_fourcc(b'V', b'P', b'9', b'0') => Some(Codec::Vp9),
            f if f == Self::v4l2_fourcc(b'A', b'V', b'0', b'1') => Some(Codec::Av1),
            _ => None,
        }
    }

    /// Parse a `CASTOFF_MPV_HW_CODECS` token (case-insensitive; accepts a
    /// couple of common aliases alongside the canonical name).
    fn from_env_name(s: &str) -> Option<Codec> {
        match s.trim().to_ascii_lowercase().as_str() {
            "h264" | "avc" | "avc1" => Some(Codec::H264),
            "h265" | "hevc" | "hvc1" => Some(Codec::Hevc),
            "vp8" => Some(Codec::Vp8),
            "vp9" => Some(Codec::Vp9),
            "av1" | "av01" => Some(Codec::Av1),
            _ => None,
        }
    }

    /// The yt-dlp `vcodec` regex fragment (without the `^(...)` wrapper) that
    /// matches this codec's format ids, e.g. `avc1.640028` for H.264.
    fn yt_dlp_vcodec_pattern(self) -> &'static str {
        match self {
            Codec::H264 => "avc1|h264",
            Codec::Hevc => "hvc1|hev1|h265|hevc",
            Codec::Vp8 => "vp8",
            Codec::Vp9 => "vp9",
            Codec::Av1 => "av01",
        }
    }
}

/// Build mpv's `ytdl-format` selector for the given display-height cap
/// (`None` to not cap resolution) and hardware-decodable codec list (empty
/// to not restrict codec selection). Pure decision logic -- no mpv handle, no
/// I/O -- so it's unit-testable without a display or any hardware.
///
/// With a non-empty codec list, the result prefers a format matching both
/// caps, falls back to just the resolution cap with any codec (content with
/// no matching-codec variant, e.g. a source with only AV1 available), and
/// falls back to mpv's plain `best` as a last resort -- mirroring the
/// diagnostic investigation's own validated selector
/// (`bestvideo[vcodec~='^(avc1|h264)'][height<=?1080]+bestaudio/best/best`),
/// generalized to any codec list.
pub fn build_ytdl_format(max_height: Option<i64>, hw_codecs: &[Codec]) -> String {
    let height_filter = match max_height {
        Some(h) if h > 0 => format!("[height<=?{h}]"),
        _ => String::new(),
    };
    match hw_codecs {
        [] => format!("bestvideo{height_filter}+bestaudio/best"),
        codecs => {
            let pattern = codecs
                .iter()
                .map(|c| c.yt_dlp_vcodec_pattern())
                .collect::<Vec<_>>()
                .join("|");
            format!(
                "bestvideo[vcodec~='^({pattern})']{height_filter}+bestaudio/best/\
                 bestvideo{height_filter}+bestaudio/best/best"
            )
        }
    }
}

/// mpv's own current OSD render-target height (`osd-height`), i.e. the
/// display actually in use -- see this module's doc comment. `None` when mpv
/// reports it as not yet available (read back as `0`, e.g. before the window
/// is mapped), in which case no resolution cap is applied.
fn display_height_cap(mpv: &Mpv) -> Option<i64> {
    let height: i64 = mpv.get_property("osd-height").unwrap_or(0);
    (height > 0).then_some(height)
}

fn hw_codecs_from_env(value: &str) -> Vec<Codec> {
    let mut out = Vec::new();
    for token in value.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        match Codec::from_env_name(token) {
            Some(codec) if !out.contains(&codec) => out.push(codec),
            Some(_) => {}
            None => warn!(
                token,
                "CASTOFF_MPV_HW_CODECS: unrecognized codec name, ignoring"
            ),
        }
    }
    out
}

/// The hardware-decodable codec list this run should restrict `ytdl-format`
/// to: `CASTOFF_MPV_HW_CODECS` if set (even to an empty/all-unrecognized
/// value, which means "no restriction" -- the same explicit-override
/// precedent as `CASTOFF_MPV_HWDEC`), otherwise the V4L2 M2M probe below,
/// run once and cached for the life of the process (the set of decoder
/// devices present cannot change while this server is running).
pub fn resolve_hw_codecs() -> Vec<Codec> {
    if let Ok(value) = std::env::var("CASTOFF_MPV_HW_CODECS") {
        return hw_codecs_from_env(&value);
    }
    static DETECTED: OnceLock<Vec<Codec>> = OnceLock::new();
    DETECTED.get_or_init(detect_hw_decode_codecs).clone()
}

/// The `ytdl-format` mpv should use for the next load:
/// `CASTOFF_MPV_YTDL_FORMAT` verbatim if set (bypassing both caps entirely,
/// same escape-hatch precedent as the other `CASTOFF_MPV_*` knobs), otherwise
/// built from the current display size and detected/configured hardware
/// codec list.
pub fn resolve_ytdl_format(mpv: &Mpv) -> String {
    if let Ok(value) = std::env::var("CASTOFF_MPV_YTDL_FORMAT") {
        return value;
    }
    build_ytdl_format(display_height_cap(mpv), &resolve_hw_codecs())
}

// --- V4L2 M2M codec probe -------------------------------------------------
//
// Stateful V4L2 M2M video decoders (the kernel's standard interface for
// embedded-SoC hardware decode blocks, e.g. the Odroid C2's `meson-vdec`)
// expose a `/dev/video*` node whose capabilities include
// `V4L2_CAP_VIDEO_M2M`/`V4L2_CAP_VIDEO_M2M_MPLANE`, and whose output
// (bitstream-in) queue's supported pixel formats -- enumerated via
// `VIDIOC_ENUM_FMT` -- are exactly the compressed codecs it can hardware
// decode. This is the same signal `fuser -v /dev/video0` plus the driver
// name in the diagnostic investigation's `dmesg`/log output confirmed by
// hand; this probe automates it instead of requiring a per-board hand-tuned
// list.

const V4L2_CAP_VIDEO_M2M: u32 = 0x0000_8000;
const V4L2_CAP_VIDEO_M2M_MPLANE: u32 = 0x0000_4000;
const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
const V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;

/// The Linux kernel's `_IOC` ioctl-request encoding -- identical for every
/// ioctl family, not V4L2-specific. See this module's doc comment for why
/// getting this formula right (rather than the exact byte layout of a V4L2
/// struct this probe never runs against real hardware) is the part worth a
/// correctness test.
const fn ioc(dir: u32, ty: u32, nr: u32, size: u32) -> u32 {
    (dir << IOC_DIRSHIFT) | (ty << IOC_TYPESHIFT) | (nr << IOC_NRSHIFT) | (size << IOC_SIZESHIFT)
}

const fn ior(ty: u32, nr: u32, size: usize) -> u32 {
    ioc(IOC_READ, ty, nr, size as u32)
}

const fn iowr(ty: u32, nr: u32, size: usize) -> u32 {
    ioc(IOC_READ | IOC_WRITE, ty, nr, size as u32)
}

#[repr(C)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct V4l2Fmtdesc {
    index: u32,
    buf_type: u32,
    flags: u32,
    description: [u8; 32],
    pixelformat: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

fn vidioc_querycap() -> u32 {
    ior(b'V' as u32, 0, std::mem::size_of::<V4l2Capability>())
}

fn vidioc_enum_fmt() -> u32 {
    iowr(b'V' as u32, 2, std::mem::size_of::<V4l2Fmtdesc>())
}

/// Scan every `/dev/video*` node for a V4L2 M2M decoder and union the
/// codecs its output queue advertises. Returns an empty list when `/dev`
/// can't be read, no node qualifies, or no node advertises a codec this
/// module maps -- the same "nothing known" outcome either way, by design
/// (see this module's doc comment on why that must not be read as
/// "H.264-only").
fn detect_hw_decode_codecs() -> Vec<Codec> {
    let mut codecs: Vec<Codec> = Vec::new();
    let Ok(entries) = std::fs::read_dir("/dev") else {
        debug!("could not read /dev to probe for V4L2 M2M decoders; no hw codec cap applied");
        return codecs;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("video") {
            continue;
        }
        for codec in probe_v4l2_m2m_device(&entry.path()) {
            if !codecs.contains(&codec) {
                codecs.push(codec);
            }
        }
    }
    codecs.sort();
    codecs
}

/// Query one `/dev/video*` node: `None`/empty whenever it isn't a V4L2 M2M
/// decoder, or opening/querying it fails for any reason (permissions, not a
/// V4L2 device at all, etc.) -- every failure here is a silent skip, not a
/// propagated error, since a wrong guess about one node must never stop the
/// probe or restrict playback below today's behavior.
fn probe_v4l2_m2m_device(path: &Path) -> Vec<Codec> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let fd = file.as_raw_fd();

    let mut cap: V4l2Capability = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid, open file descriptor for the duration of this
    // call, and `cap` is a correctly-sized buffer for `VIDIOC_QUERYCAP`'s
    // write-back.
    if unsafe { libc::ioctl(fd, vidioc_querycap() as _, &mut cap as *mut V4l2Capability) } != 0 {
        return Vec::new();
    }
    // Modern drivers populate `device_caps` and set `V4L2_CAP_DEVICE_CAPS`
    // in `capabilities` to say so; legacy drivers only ever populate
    // `capabilities`. `device_caps == 0` covers both: either it was never
    // populated (legacy), or it genuinely has no capabilities (in which case
    // falling back to `capabilities` finds none either).
    let effective_caps = if cap.device_caps != 0 {
        cap.device_caps
    } else {
        cap.capabilities
    };
    if effective_caps & (V4L2_CAP_VIDEO_M2M | V4L2_CAP_VIDEO_M2M_MPLANE) == 0 {
        return Vec::new();
    }

    let mut found = Vec::new();
    for buf_type in [V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, V4L2_BUF_TYPE_VIDEO_OUTPUT] {
        for index in 0.. {
            let mut desc: V4l2Fmtdesc = unsafe { std::mem::zeroed() };
            desc.index = index;
            desc.buf_type = buf_type;
            // SAFETY: same as the `VIDIOC_QUERYCAP` call above.
            if unsafe { libc::ioctl(fd, vidioc_enum_fmt() as _, &mut desc as *mut V4l2Fmtdesc) } != 0
            {
                break;
            }
            if let Some(codec) = Codec::from_v4l2_fourcc(desc.pixelformat) {
                if !found.contains(&codec) {
                    found.push(codec);
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_the_long_published_v4l2_constants() {
        // These exact values are the stable, long-documented kernel ABI
        // constants for VIDIOC_QUERYCAP/VIDIOC_ENUM_FMT (unchanged across
        // kernel versions). Asserting the formula this module computes them
        // with reproduces those literals is the real correctness check for
        // the ioctl plumbing, since nothing in this pipeline can exercise it
        // against a real device -- see this module's doc comment.
        assert_eq!(vidioc_querycap(), 0x8068_5600);
        assert_eq!(vidioc_enum_fmt(), 0xc040_5602);
    }

    #[test]
    fn fourcc_round_trips_known_codecs() {
        assert_eq!(
            Codec::from_v4l2_fourcc(Codec::v4l2_fourcc(b'H', b'2', b'6', b'4')),
            Some(Codec::H264)
        );
        assert_eq!(
            Codec::from_v4l2_fourcc(Codec::v4l2_fourcc(b'H', b'E', b'V', b'C')),
            Some(Codec::Hevc)
        );
        assert_eq!(
            Codec::from_v4l2_fourcc(Codec::v4l2_fourcc(b'V', b'P', b'8', b'0')),
            Some(Codec::Vp8)
        );
        assert_eq!(
            Codec::from_v4l2_fourcc(Codec::v4l2_fourcc(b'V', b'P', b'9', b'0')),
            Some(Codec::Vp9)
        );
        assert_eq!(
            Codec::from_v4l2_fourcc(Codec::v4l2_fourcc(b'A', b'V', b'0', b'1')),
            Some(Codec::Av1)
        );
        // A raw/uncompressed fourcc (NV12), or anything else unmapped, is
        // "unknown", not a wrong guess.
        assert_eq!(
            Codec::from_v4l2_fourcc(Codec::v4l2_fourcc(b'N', b'V', b'1', b'2')),
            None
        );
    }

    #[test]
    fn format_with_no_caps_is_mpvs_own_default_shape() {
        assert_eq!(
            build_ytdl_format(None, &[]),
            "bestvideo+bestaudio/best"
        );
    }

    #[test]
    fn format_applies_height_cap_with_no_codec_restriction() {
        assert_eq!(
            build_ytdl_format(Some(720), &[]),
            "bestvideo[height<=?720]+bestaudio/best"
        );
    }

    #[test]
    fn format_applies_codec_restriction_with_no_height_cap() {
        assert_eq!(
            build_ytdl_format(None, &[Codec::H264]),
            "bestvideo[vcodec~='^(avc1|h264)']+bestaudio/best/bestvideo+bestaudio/best/best"
        );
    }

    #[test]
    fn format_matches_the_diagnostic_investigations_validated_selector() {
        // `/ai/firstmate/data/castoff-odroid-c2-youtube-stutter/report.md`'s
        // own validated fix, for the Odroid C2's exact caps (H.264 only,
        // 1080p display).
        assert_eq!(
            build_ytdl_format(Some(1080), &[Codec::H264]),
            "bestvideo[vcodec~='^(avc1|h264)'][height<=?1080]+bestaudio/best/\
             bestvideo[height<=?1080]+bestaudio/best/best"
        );
    }

    #[test]
    fn format_joins_multiple_codecs_with_an_alternation() {
        let format = build_ytdl_format(Some(2160), &[Codec::H264, Codec::Hevc, Codec::Av1]);
        assert!(format.starts_with(
            "bestvideo[vcodec~='^(avc1|h264|hvc1|hev1|h265|hevc|av01)'][height<=?2160]"
        ));
    }

    #[test]
    fn a_future_board_with_real_av1_hardware_decode_is_not_limited_to_h264() {
        // The whole point of generalizing beyond the Odroid C2: a board
        // whose probe (or `CASTOFF_MPV_HW_CODECS` override) reports AV1
        // support gets AV1 allowed, not force-limited to H.264.
        let format = build_ytdl_format(Some(2160), &[Codec::Av1]);
        assert!(format.contains("av01"));
        assert!(!format.contains("h264"));
    }

    #[test]
    fn non_positive_height_is_treated_as_unknown_not_a_literal_zero_cap() {
        assert_eq!(build_ytdl_format(Some(0), &[]), "bestvideo+bestaudio/best");
        assert_eq!(build_ytdl_format(Some(-1), &[]), "bestvideo+bestaudio/best");
    }

    #[test]
    fn env_codec_list_parses_known_names_case_insensitively() {
        assert_eq!(
            hw_codecs_from_env("h264,HEVC, av1"),
            vec![Codec::H264, Codec::Hevc, Codec::Av1]
        );
    }

    #[test]
    fn env_codec_list_ignores_unrecognized_tokens_and_dedupes() {
        assert_eq!(
            hw_codecs_from_env("h264,bogus,h264,avc1"),
            vec![Codec::H264]
        );
    }

    #[test]
    fn env_codec_list_empty_string_means_no_restriction() {
        assert_eq!(hw_codecs_from_env(""), Vec::<Codec>::new());
        assert_eq!(hw_codecs_from_env(",, "), Vec::<Codec>::new());
    }

    #[test]
    fn probing_a_path_that_is_not_a_v4l2_device_finds_nothing() {
        // No `/dev/video*` assumption needed: any path that fails to open,
        // or isn't a V4L2 device at all, must degrade to "no codecs found"
        // rather than erroring the whole probe.
        assert_eq!(
            probe_v4l2_m2m_device(Path::new("/nonexistent-path-for-test")),
            Vec::<Codec>::new()
        );
    }

    #[test]
    fn detect_on_a_sandbox_with_no_v4l2_decoders_returns_empty_not_an_error() {
        // This pipeline's own sandbox is exactly the "no V4L2 M2M decoder
        // present" case this module must handle safely (see its doc
        // comment): whatever `/dev/video*` nodes (if any) exist here, none
        // of them is a decoder this probe should find, and the call must not
        // panic.
        let _ = detect_hw_decode_codecs();
    }
}
