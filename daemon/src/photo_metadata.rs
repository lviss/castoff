//! Reading a photo's own embedded capture date (EXIF `DateTimeOriginal`, or
//! `DateTimeDigitized` as the closest equivalent) for idle-screen display --
//! see `idle_screen.rs`'s wallpaper date label. Deliberately never the
//! file's filesystem creation/modification time: that reflects when the
//! daemon stored the upload, not when the photo was taken.

use std::path::Path;

use exif::{In, Tag, Value};

/// Earliest capture year treated as plausible. Conservatively before
/// consumer digital cameras/phones with EXIF support existed, so this never
/// rejects a genuine digital photo while still catching the
/// hardware-clock-reset placeholder dates cameras commonly write when their
/// clock battery has died (`1970:01:01`, `1980:01:01`, `2000:01:01`, or an
/// all-zero date, all at `00:00:00`).
const MIN_PLAUSIBLE_YEAR: u16 = 1995;

const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// A human-readable capture date for the photo at `path` (e.g.
/// "June 8, 2024"), read from its own embedded EXIF `DateTimeOriginal` field
/// (falling back to `DateTimeDigitized` when only that is present). `None`
/// if the file has no such metadata, the field fails to parse, or it looks
/// like a placeholder/garbage value rather than a real capture date -- the
/// caller must show nothing in that case, not a fallback file date.
pub(crate) fn capture_date_label(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let field = exif
        .get_field(Tag::DateTimeOriginal, In::PRIMARY)
        .or_else(|| exif.get_field(Tag::DateTimeDigitized, In::PRIMARY))?;
    let Value::Ascii(ref values) = field.value else {
        return None;
    };
    let raw = values.first()?;
    let dt = exif::DateTime::from_ascii(raw).ok()?;
    if !is_plausible(&dt) {
        return None;
    }
    Some(format_date(&dt))
}

/// Whether `dt` looks like a real capture date rather than a missing/blank
/// value `DateTime::from_ascii` already rejects (it doesn't check this), a
/// hardware-clock-reset placeholder, or a calendar value that cannot exist
/// (`DateTime::from_ascii`'s own doc comment: it does not validate the range
/// of any field, e.g. month 13 can come back unrejected).
fn is_plausible(dt: &exif::DateTime) -> bool {
    if dt.year < MIN_PLAUSIBLE_YEAR || u32::from(dt.year) > current_year() + 1 {
        return false;
    }
    if !(1..=12).contains(&dt.month) {
        return false;
    }
    if dt.day < 1 || dt.day > days_in_month(dt.year, dt.month) {
        return false;
    }
    dt.hour <= 23 && dt.minute <= 59 && dt.second <= 59
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// The current local year, for rejecting a capture date in the future (a
/// broken camera clock). Reuses the same `libc::localtime_r` pattern
/// `idle_screen.rs`'s clock text uses, rather than pulling in a date/time
/// crate just for this one field.
fn current_year() -> u32 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `tm` is a plain-old-data struct `localtime_r` fully populates.
    unsafe { libc::localtime_r(&secs, &mut tm) };
    (tm.tm_year + 1900) as u32
}

/// Formats as "June 8, 2024": full month name, no leading zero on the day.
fn format_date(dt: &exif::DateTime) -> String {
    let month = MONTH_NAMES[(dt.month - 1) as usize];
    format!("{month} {}, {}", dt.day, dt.year)
}

/// `DateTimeOriginal`'s tag number, exposed for tests elsewhere (see
/// `build_tiff_with_date_field`) that need to build a fixture carrying it.
#[cfg(test)]
pub(crate) const DATE_TIME_ORIGINAL_TAG: u16 = 0x9003;
/// `DateTimeDigitized`'s tag number -- see `DATE_TIME_ORIGINAL_TAG`.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) const DATE_TIME_DIGITIZED_TAG: u16 = 0x9004;

/// Builds a minimal little-endian TIFF file whose Exif sub-IFD holds a
/// single ASCII field (`DateTimeOriginal` or `DateTimeDigitized`) with
/// `date`. TIFF is itself one of `exif::Reader`'s supported containers, so
/// this needs no JPEG/HEIF wrapping -- see the TIFF/Exif layout this mirrors
/// byte-for-byte (header -> IFD0 -> Exif IFD -> field data). Asserts keep
/// each hand-computed offset honest as the structure is built, rather than
/// risking silently-wrong fixture bytes. `pub(crate)` (test-only) so
/// `player.rs`'s wallpaper-rotation integration test can embed this same
/// raw Exif/TIFF blob inside a PNG's own `eXIf` chunk, rather than
/// duplicating this byte-level construction.
#[cfg(test)]
pub(crate) fn build_tiff_with_date_field(tag: u16, date: &[u8; 19]) -> Vec<u8> {
    let mut value = date.to_vec();
    value.push(0); // ASCII fields are NUL-terminated.

    let mut buf = Vec::new();
    buf.extend_from_slice(b"II"); // little-endian byte order marker.
    buf.extend_from_slice(&42u16.to_le_bytes()); // TIFF magic number.
    buf.extend_from_slice(&8u32.to_le_bytes()); // offset of IFD0.

    // IFD0 at offset 8: one entry, the pointer to the Exif sub-IFD.
    let exif_ifd_offset: u32 = 26;
    buf.extend_from_slice(&1u16.to_le_bytes()); // entry count.
    buf.extend_from_slice(&0x8769u16.to_le_bytes()); // tag: ExifIFDPointer.
    buf.extend_from_slice(&4u16.to_le_bytes()); // type: LONG.
    buf.extend_from_slice(&1u32.to_le_bytes()); // count.
    buf.extend_from_slice(&exif_ifd_offset.to_le_bytes()); // value: offset.
    buf.extend_from_slice(&0u32.to_le_bytes()); // no next IFD.
    assert_eq!(buf.len() as u32, exif_ifd_offset, "IFD0 layout drifted");

    // Exif IFD at `exif_ifd_offset`: one entry, the date field.
    let string_offset: u32 = exif_ifd_offset + 2 + 12 + 4;
    buf.extend_from_slice(&1u16.to_le_bytes()); // entry count.
    buf.extend_from_slice(&tag.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes()); // type: ASCII.
    buf.extend_from_slice(&(value.len() as u32).to_le_bytes()); // count.
    buf.extend_from_slice(&string_offset.to_le_bytes()); // value: offset.
    buf.extend_from_slice(&0u32.to_le_bytes()); // no next IFD.
    assert_eq!(buf.len() as u32, string_offset, "Exif IFD layout drifted");

    buf.extend_from_slice(&value);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date_time(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> exif::DateTime {
        exif::DateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            nanosecond: None,
            offset: None,
        }
    }

    #[test]
    fn format_date_uses_full_month_name_and_no_leading_zero() {
        assert_eq!(format_date(&date_time(2024, 6, 8, 12, 0, 0)), "June 8, 2024");
        assert_eq!(format_date(&date_time(2024, 12, 31, 23, 59, 59)), "December 31, 2024");
    }

    #[test]
    fn is_plausible_accepts_an_ordinary_date() {
        assert!(is_plausible(&date_time(2024, 6, 8, 12, 34, 56)));
    }

    #[test]
    fn is_plausible_accepts_a_leap_day_only_in_a_leap_year() {
        assert!(is_plausible(&date_time(2024, 2, 29, 0, 0, 0)));
        assert!(!is_plausible(&date_time(2023, 2, 29, 0, 0, 0)));
    }

    #[test]
    fn is_plausible_rejects_hardware_clock_reset_placeholders() {
        assert!(!is_plausible(&date_time(0, 0, 0, 0, 0, 0)));
        assert!(!is_plausible(&date_time(1970, 1, 1, 0, 0, 0)));
        assert!(!is_plausible(&date_time(1980, 1, 1, 0, 0, 0)));
    }

    #[test]
    fn is_plausible_rejects_a_future_capture_date() {
        let implausibly_future_year = (current_year() + 5) as u16;
        assert!(!is_plausible(&date_time(implausibly_future_year, 1, 1, 0, 0, 0)));
    }

    #[test]
    fn is_plausible_rejects_out_of_range_calendar_fields() {
        assert!(!is_plausible(&date_time(2024, 13, 1, 0, 0, 0)), "month 13");
        assert!(!is_plausible(&date_time(2024, 4, 31, 0, 0, 0)), "April has 30 days");
        assert!(!is_plausible(&date_time(2024, 1, 1, 24, 0, 0)), "hour 24");
        assert!(!is_plausible(&date_time(2024, 1, 1, 0, 60, 0)), "minute 60");
        assert!(!is_plausible(&date_time(2024, 1, 1, 0, 0, 60)), "second 60");
    }

    fn write_temp_tiff(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "castoff-photo-metadata-test-{name}-{}.tiff",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write temp fixture");
        path
    }

    #[test]
    fn capture_date_label_reads_a_valid_date_time_original() {
        let bytes =
            build_tiff_with_date_field(DATE_TIME_ORIGINAL_TAG, b"2024:06:08 12:34:56");
        let path = write_temp_tiff("valid", &bytes);

        assert_eq!(capture_date_label(&path), Some("June 8, 2024".to_string()));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn capture_date_label_falls_back_to_date_time_digitized() {
        let bytes =
            build_tiff_with_date_field(DATE_TIME_DIGITIZED_TAG, b"2019:11:02 08:15:00");
        let path = write_temp_tiff("digitized", &bytes);

        assert_eq!(
            capture_date_label(&path),
            Some("November 2, 2019".to_string())
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn capture_date_label_is_none_for_a_placeholder_date() {
        let bytes =
            build_tiff_with_date_field(DATE_TIME_ORIGINAL_TAG, b"1980:01:01 00:00:00");
        let path = write_temp_tiff("placeholder", &bytes);

        assert_eq!(capture_date_label(&path), None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn capture_date_label_is_none_when_the_file_has_no_exif_data_at_all() {
        let path = write_temp_tiff("no-exif", b"not a real image file");

        assert_eq!(capture_date_label(&path), None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn capture_date_label_is_none_for_a_missing_file() {
        let path = std::env::temp_dir().join("castoff-photo-metadata-test-does-not-exist.tiff");
        assert_eq!(capture_date_label(&path), None);
    }
}
