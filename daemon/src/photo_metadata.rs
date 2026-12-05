//! Reading a photo's own embedded capture date (EXIF `DateTimeOriginal`, or
//! `DateTimeDigitized` as the closest equivalent) and GPS location for
//! idle-screen display -- see `idle_screen.rs`'s wallpaper detail label. The
//! date is deliberately never the file's filesystem creation/modification
//! time: that reflects when the daemon stored the upload, not when the
//! photo was taken. The location is resolved offline via `geocode.rs`; see
//! `location_label`.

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

/// A human-readable "nearest big city" label for the photo at `path` (e.g.
/// "Monterey, CA", "near Paris, FR"), derived from its own embedded GPS EXIF
/// (`GPSLatitude`/`GPSLongitude`, under the same `In::PRIMARY` context
/// `capture_date_label` already queries) and resolved fully offline (see
/// `geocode::nearest_city`) -- no network lookup, no API key. `None` if the
/// file has no such metadata, the fields fail to parse, the coordinates are
/// the common `(0, 0)` "no GPS fix" placeholder some cameras/phones write
/// rather than omitting the tag outright, or the nearest big city is
/// implausibly far from the coordinates -- the caller must show nothing in
/// any of those cases, not a fallback location, the same contract
/// `capture_date_label` already documents for a missing/implausible date.
pub(crate) fn location_label(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let lat = gps_coordinate(&exif, Tag::GPSLatitude, Tag::GPSLatitudeRef, b'S')?;
    let lon = gps_coordinate(&exif, Tag::GPSLongitude, Tag::GPSLongitudeRef, b'W')?;
    if !is_plausible_coordinate(lat, lon) || (lat == 0.0 && lon == 0.0) {
        return None;
    }
    crate::geocode::nearest_city(lat, lon)
}

/// Reads one signed GPS coordinate (latitude or longitude) from `exif`:
/// `value_tag`'s three-entry degrees/minutes/seconds `Rational` triple
/// (`GPSLatitude`/`GPSLongitude`'s value shape), negated when `ref_tag`'s
/// single ASCII byte equals `negative_ref` ('S' for latitude, 'W' for
/// longitude).
fn gps_coordinate(
    exif: &exif::Exif,
    value_tag: Tag,
    ref_tag: Tag,
    negative_ref: u8,
) -> Option<f64> {
    let Value::Rational(ref dms) = exif.get_field(value_tag, In::PRIMARY)?.value else {
        return None;
    };
    let [d, m, s] = dms.as_slice() else { return None };

    let Value::Ascii(ref refs) = exif.get_field(ref_tag, In::PRIMARY)?.value else {
        return None;
    };
    let is_negative = refs.first()?.first().copied() == Some(negative_ref);

    Some(dms_to_signed_degrees(d.to_f64(), m.to_f64(), s.to_f64(), is_negative))
}

/// Converts a degrees/minutes/seconds magnitude to a signed decimal-degree
/// value, negated when `is_negative` (`GPSLatitudeRef == 'S'` or
/// `GPSLongitudeRef == 'W'`) -- not provided by the `exif` crate as a single
/// float.
fn dms_to_signed_degrees(degrees: f64, minutes: f64, seconds: f64, is_negative: bool) -> f64 {
    let magnitude = degrees + minutes / 60.0 + seconds / 3600.0;
    if is_negative {
        -magnitude
    } else {
        magnitude
    }
}

/// Whether `(lat, lon)` is a real-world coordinate rather than a garbage/
/// corrupt value -- `exif::Rational`'s own fields are plain `u32`s with no
/// range validation, so a malformed file could otherwise produce a
/// out-of-range or non-finite result that `geocode::nearest_city` was never
/// designed to receive.
fn is_plausible_coordinate(lat: f64, lon: f64) -> bool {
    lat.is_finite() && lon.is_finite() && (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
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

/// Builds a minimal little-endian TIFF file whose IFD0 holds a single
/// `GPSInfoIFDPointer` (tag `0x8825`) entry pointing to a GPS sub-IFD with
/// `GPSLatitudeRef`/`GPSLatitude`/`GPSLongitudeRef`/`GPSLongitude` --
/// mirrors `build_tiff_with_date_field`'s byte-level construction, with the
/// GPS sub-IFD taking the Exif sub-IFD's place (both live directly off
/// IFD0, at the same nesting depth -- see `gps_coordinate`'s doc comment on
/// how `kamadak-exif` flattens GPS fields into `In::PRIMARY` regardless).
/// `lat_dms`/`lon_dms` are each a degrees/minutes/seconds triple of
/// `(numerator, denominator)` rational pairs; `lat_ref`/`lon_ref` are the
/// single ASCII reference bytes (`b'N'`/`b'S'`, `b'E'`/`b'W'`).
#[cfg(test)]
pub(crate) fn build_tiff_with_gps_field(
    lat_dms: [(u32, u32); 3],
    lat_ref: u8,
    lon_dms: [(u32, u32); 3],
    lon_ref: u8,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"II");
    buf.extend_from_slice(&42u16.to_le_bytes());
    buf.extend_from_slice(&8u32.to_le_bytes());

    // IFD0 at offset 8: one entry, the pointer to the GPS sub-IFD.
    let gps_ifd_offset: u32 = 26;
    buf.extend_from_slice(&1u16.to_le_bytes()); // entry count.
    buf.extend_from_slice(&0x8825u16.to_le_bytes()); // tag: GPSInfoIFDPointer.
    buf.extend_from_slice(&4u16.to_le_bytes()); // type: LONG.
    buf.extend_from_slice(&1u32.to_le_bytes()); // count.
    buf.extend_from_slice(&gps_ifd_offset.to_le_bytes()); // value: offset.
    buf.extend_from_slice(&0u32.to_le_bytes()); // no next IFD.
    assert_eq!(buf.len() as u32, gps_ifd_offset, "IFD0 layout drifted");

    // GPS IFD at `gps_ifd_offset`: GPSLatitudeRef, GPSLatitude,
    // GPSLongitudeRef, GPSLongitude, in ascending tag order. The two ASCII
    // ref fields are 2 bytes each (char + NUL) -- at or under the TIFF
    // inline-value threshold of 4 bytes, so (per `kamadak-exif`'s own
    // `parse_ifd_entry`: `vallen <= 4` reads straight from the entry's own
    // value slot rather than dereferencing it as an offset) their value
    // bytes live directly in the entry, not in the out-of-line data area
    // the two RATIONAL fields (24 bytes each, always out-of-line) still
    // need.
    let entry_count: u32 = 4;
    let data_offset = gps_ifd_offset + 2 + 12 * entry_count + 4;
    let lat_offset = data_offset;
    let lon_offset = lat_offset + 24; // 3 rationals * 8 bytes each.

    buf.extend_from_slice(&(entry_count as u16).to_le_bytes());
    buf.extend_from_slice(&0x1u16.to_le_bytes()); // tag: GPSLatitudeRef.
    buf.extend_from_slice(&2u16.to_le_bytes()); // type: ASCII.
    buf.extend_from_slice(&2u32.to_le_bytes()); // count ('N'/'S' + NUL).
    buf.extend_from_slice(&[lat_ref, 0, 0, 0]); // value: inline.
    buf.extend_from_slice(&0x2u16.to_le_bytes()); // tag: GPSLatitude.
    buf.extend_from_slice(&5u16.to_le_bytes()); // type: RATIONAL.
    buf.extend_from_slice(&3u32.to_le_bytes()); // count: deg, min, sec.
    buf.extend_from_slice(&lat_offset.to_le_bytes()); // value: offset.
    buf.extend_from_slice(&0x3u16.to_le_bytes()); // tag: GPSLongitudeRef.
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&2u32.to_le_bytes()); // count ('E'/'W' + NUL).
    buf.extend_from_slice(&[lon_ref, 0, 0, 0]); // value: inline.
    buf.extend_from_slice(&0x4u16.to_le_bytes()); // tag: GPSLongitude.
    buf.extend_from_slice(&5u16.to_le_bytes());
    buf.extend_from_slice(&3u32.to_le_bytes());
    buf.extend_from_slice(&lon_offset.to_le_bytes()); // value: offset.
    buf.extend_from_slice(&0u32.to_le_bytes()); // no next IFD.
    assert_eq!(buf.len() as u32, data_offset, "GPS IFD layout drifted");

    for (num, denom) in lat_dms {
        buf.extend_from_slice(&num.to_le_bytes());
        buf.extend_from_slice(&denom.to_le_bytes());
    }
    for (num, denom) in lon_dms {
        buf.extend_from_slice(&num.to_le_bytes());
        buf.extend_from_slice(&denom.to_le_bytes());
    }
    assert_eq!(buf.len() as u32, lon_offset + 24, "GPS data layout drifted");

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

    #[test]
    fn dms_to_signed_degrees_converts_and_applies_the_sign() {
        assert_eq!(dms_to_signed_degrees(36.0, 30.0, 0.0, false), 36.5);
        assert_eq!(dms_to_signed_degrees(121.0, 30.0, 0.0, true), -121.5);
        assert_eq!(dms_to_signed_degrees(0.0, 0.0, 0.0, true), 0.0, "-0.0 is still 0.0");
    }

    #[test]
    fn location_label_reads_valid_gps_coordinates_and_resolves_a_city() {
        let bytes = build_tiff_with_gps_field(
            [(36, 1), (30, 1), (0, 1)],
            b'N',
            [(121, 1), (30, 1), (0, 1)],
            b'W',
        );
        let path = write_temp_tiff("gps-valid", &bytes);

        let expected = crate::geocode::nearest_city(36.5, -121.5);
        assert!(expected.is_some(), "test coordinate must resolve to a real city");
        assert_eq!(location_label(&path), expected);

        let _ = std::fs::remove_file(&path);
    }

    /// `GPSLatitudeRef == 'S'`/`GPSLongitudeRef == 'E'` must negate latitude
    /// and leave longitude positive respectively -- the opposite sign
    /// mapping from the 'N'/'W' case above, so a bug that always negates (or
    /// never negates) can't pass both tests.
    #[test]
    fn location_label_applies_negative_sign_for_south_and_east_refs() {
        let bytes = build_tiff_with_gps_field(
            [(33, 1), (30, 1), (0, 1)],
            b'S',
            [(151, 1), (0, 1), (0, 1)],
            b'E',
        );
        let path = write_temp_tiff("gps-south-east", &bytes);

        let expected = crate::geocode::nearest_city(-33.5, 151.0);
        assert!(expected.is_some(), "test coordinate must resolve to a real city");
        assert_eq!(location_label(&path), expected);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn location_label_is_none_for_a_zero_zero_placeholder() {
        let bytes = build_tiff_with_gps_field(
            [(0, 1), (0, 1), (0, 1)],
            b'N',
            [(0, 1), (0, 1), (0, 1)],
            b'E',
        );
        let path = write_temp_tiff("gps-zero-zero", &bytes);

        assert_eq!(location_label(&path), None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn location_label_is_none_when_the_file_has_no_exif_data_at_all() {
        let path = write_temp_tiff("gps-no-exif", b"not a real image file");

        assert_eq!(location_label(&path), None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn location_label_is_none_for_a_missing_file() {
        let path = std::env::temp_dir().join("castoff-photo-metadata-test-gps-does-not-exist.tiff");
        assert_eq!(location_label(&path), None);
    }
}
