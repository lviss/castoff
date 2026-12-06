//! Offline "nearest big city" lookup for a photo's GPS EXIF coordinates (see
//! `photo_metadata.rs`'s `location_label`), used for the idle-screen
//! wallpaper location label -- see docs/DEVELOPMENT.md's "Image uploads
//! (private extension)" ("Wallpaper photo capture date and location"). No
//! network lookup and no API key: resolved against a
//! vendored, trimmed GeoNames `cities15000` extract (minimum population
//! 15,000; name, lat, lon, country code, admin1 code, population --
//! `daemon/assets/cities15000.tsv`, credited in docs/DEVELOPMENT.md's
//! "Credits / prior art"), `include_str!`'d so the Nix sandboxed build (git-tracked sources
//! only, see `AGENTS.md`) can see it. 34,257 rows is small enough that a
//! plain linear haversine scan, computed once per wallpaper rotation, needs
//! no spatial index -- see the scout report this implements,
//! `castoff-castoff-daemon-idle-photo-location`'s `report.md`, for why a
//! hand-rolled lookup against this specific dataset tier was chosen over any
//! maintained reverse-geocoding crate (every one surveyed bundles a far
//! denser "every small town" dataset that works against the "nearest *big*
//! city" goal).

use std::sync::OnceLock;

const CITIES_TSV: &str = include_str!("../assets/cities15000.tsv");

/// Past this distance (km) from the nearest `cities15000` entry, that match
/// is too far to usefully name -- a mid-ocean or remote-region photo shows
/// no location at all rather than naming a distant city, the same "show
/// nothing rather than something misleading" contract
/// `photo_metadata::is_plausible` already follows for implausible dates.
const MAX_DISTANCE_KM: f64 = 200.0;

/// Past this distance (km) but within `MAX_DISTANCE_KM`, the nearest match
/// is framed as "near `<city>`" rather than flatly "`<city>`" -- close
/// enough to be a useful landmark, not close enough to claim the photo was
/// taken in that city.
const NEAR_THRESHOLD_KM: f64 = 20.0;
const _: () = assert!(NEAR_THRESHOLD_KM < MAX_DISTANCE_KM);

struct City {
    name: String,
    country: String,
    /// GeoNames' admin1 code -- for a US city this already *is* the 2-letter
    /// state postal abbreviation (e.g. "CA"), so `"{name}, {admin1}"` covers
    /// the US naming style directly; for any other country this is an
    /// internal GeoNames code, not a human region name, so non-US cities use
    /// `"{name}, {country}"` instead (see `label_for`).
    admin1: String,
    lat: f64,
    lon: f64,
}

fn cities() -> &'static [City] {
    static CITIES: OnceLock<Vec<City>> = OnceLock::new();
    CITIES.get_or_init(|| parse_cities(CITIES_TSV)).as_slice()
}

/// Parses `daemon/assets/cities15000.tsv`'s header-less, tab-separated rows
/// (`name, lat, lon, country code, admin1 code, population` -- population is
/// only present in the vendored file for provenance/potential future use and
/// is not read here). A row that fails to parse is skipped rather than
/// aborting the whole lookup, matching the rest of this crate's tolerant
/// parsing style elsewhere (e.g. `photo_metadata.rs`).
fn parse_cities(tsv: &str) -> Vec<City> {
    tsv.lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let name = cols.next()?.to_string();
            let lat: f64 = cols.next()?.parse().ok()?;
            let lon: f64 = cols.next()?.parse().ok()?;
            let country = cols.next()?.to_string();
            let admin1 = cols.next()?.to_string();
            Some(City { name, country, admin1, lat, lon })
        })
        .collect()
}

/// Great-circle distance between two lat/lon points, in km.
fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_KM: f64 = 6371.0;
    let (lat1, lon1, lat2, lon2) = (
        lat1.to_radians(),
        lon1.to_radians(),
        lat2.to_radians(),
        lon2.to_radians(),
    );
    let dlat = lat2 - lat1;
    let dlon = lon2 - lon1;
    let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_KM * a.sqrt().clamp(0.0, 1.0).asin()
}

/// Scans `cities` for the one nearest to `(lat, lon)`, returning it with its
/// distance in km. The core of `nearest_city`, pulled out so tests can drive
/// it against a small synthetic set of cities instead of the real vendored
/// dataset, and so the distance-cutoff/"near" framing in `label_for` can be
/// tested against exact, known distances rather than real-world city
/// density (which varies by region and would make a test fragile to dataset
/// updates).
fn nearest_among(cities: &[City], lat: f64, lon: f64) -> Option<(&City, f64)> {
    cities
        .iter()
        .map(|city| (city, haversine_km(lat, lon, city.lat, city.lon)))
        .min_by(|(_, a), (_, b)| a.partial_cmp(b).expect("haversine_km never returns NaN"))
}

/// Formats `city` as `"{name}, {admin1}"` (US) or `"{name}, {country}"`
/// (everywhere else), applying the `NEAR_THRESHOLD_KM`/`MAX_DISTANCE_KM`
/// framing from `distance_km` -- `None` past `MAX_DISTANCE_KM`, `"near
/// <place>"` between the two thresholds, flatly `"<place>"` below
/// `NEAR_THRESHOLD_KM`.
fn label_for(city: &City, distance_km: f64) -> Option<String> {
    if distance_km > MAX_DISTANCE_KM {
        return None;
    }
    let place = if city.country == "US" {
        format!("{}, {}", city.name, city.admin1)
    } else {
        format!("{}, {}", city.name, city.country)
    };
    Some(if distance_km > NEAR_THRESHOLD_KM {
        format!("near {place}")
    } else {
        place
    })
}

/// The nearest `cities15000` city to `(lat, lon)` in short human form (e.g.
/// "Monterey, CA", "near Paris, FR"), or `None` when the nearest city is
/// implausibly far away (`MAX_DISTANCE_KM`) -- a mid-ocean or sparsely
/// populated region. Called once per wallpaper rotation (see
/// `idle_screen.rs`'s `maybe_rotate_wallpaper`), not per redraw tick; a
/// linear scan over 34,257 cities is sub-millisecond work at that cadence.
pub(crate) fn nearest_city(lat: f64, lon: f64) -> Option<String> {
    let (city, distance_km) = nearest_among(cities(), lat, lon)?;
    label_for(city, distance_km)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn city(name: &str, country: &str, admin1: &str, lat: f64, lon: f64) -> City {
        City {
            name: name.to_string(),
            country: country.to_string(),
            admin1: admin1.to_string(),
            lat,
            lon,
        }
    }

    #[test]
    fn haversine_km_is_zero_for_the_same_point() {
        assert_eq!(haversine_km(36.6, -121.9, 36.6, -121.9), 0.0);
    }

    #[test]
    fn haversine_km_matches_a_known_distance() {
        // San Francisco to Los Angeles is a commonly-cited ~559 km
        // great-circle distance -- a sanity check against a known real
        // value, not just internal self-consistency.
        let sf = (37.7749, -122.4194);
        let la = (34.0522, -118.2437);
        let d = haversine_km(sf.0, sf.1, la.0, la.1);
        assert!((d - 559.0).abs() < 5.0, "expected ~559 km, got {d}");
    }

    #[test]
    fn label_for_us_city_uses_admin1_as_the_state_abbreviation() {
        let monterey = city("Monterey", "US", "CA", 36.60024, -121.89468);
        assert_eq!(label_for(&monterey, 0.0), Some("Monterey, CA".to_string()));
    }

    #[test]
    fn label_for_non_us_city_uses_the_country_code() {
        let paris = city("Paris", "FR", "11", 48.85341, 2.3488);
        assert_eq!(label_for(&paris, 0.0), Some("Paris, FR".to_string()));
    }

    #[test]
    fn label_for_is_flat_below_the_near_threshold() {
        let monterey = city("Monterey", "US", "CA", 36.60024, -121.89468);
        assert_eq!(
            label_for(&monterey, NEAR_THRESHOLD_KM - 0.1),
            Some("Monterey, CA".to_string())
        );
    }

    #[test]
    fn label_for_is_framed_as_near_between_the_thresholds() {
        let monterey = city("Monterey", "US", "CA", 36.60024, -121.89468);
        assert_eq!(
            label_for(&monterey, NEAR_THRESHOLD_KM + 0.1),
            Some("near Monterey, CA".to_string())
        );
        assert_eq!(
            label_for(&monterey, MAX_DISTANCE_KM - 0.1),
            Some("near Monterey, CA".to_string())
        );
    }

    #[test]
    fn label_for_is_none_past_the_max_distance() {
        let monterey = city("Monterey", "US", "CA", 36.60024, -121.89468);
        assert_eq!(label_for(&monterey, MAX_DISTANCE_KM + 0.1), None);
    }

    #[test]
    fn nearest_among_picks_the_closer_of_two_cities() {
        let cities = vec![
            city("Near", "US", "CA", 36.60024, -121.89468),
            city("Far", "US", "NV", 39.0, -119.0),
        ];
        let (nearest, _) = nearest_among(&cities, 36.60024, -121.89468).unwrap();
        assert_eq!(nearest.name, "Near");
    }

    #[test]
    fn nearest_among_is_none_for_an_empty_list() {
        assert!(nearest_among(&[], 0.0, 0.0).is_none());
    }

    #[test]
    fn parse_cities_reads_the_real_vendored_dataset() {
        let cities = parse_cities(CITIES_TSV);
        assert!(
            cities.len() > 30_000,
            "expected tens of thousands of cities15000 rows, got {}",
            cities.len()
        );
        let monterey = cities
            .iter()
            .find(|c| c.name == "Monterey" && c.country == "US")
            .expect("Monterey, CA must be in the vendored dataset");
        assert_eq!(monterey.admin1, "CA");
        assert!((monterey.lat - 36.6).abs() < 0.1);
        assert!((monterey.lon - -121.9).abs() < 0.1);
    }

    #[test]
    fn nearest_city_resolves_a_real_coordinate_to_the_expected_city() {
        // Monterey, CA's own coordinates (from the vendored dataset) must
        // resolve back to itself, flatly (not "near") since the distance is
        // ~0.
        assert_eq!(
            nearest_city(36.60024, -121.89468),
            Some("Monterey, CA".to_string())
        );
    }

    #[test]
    fn nearest_city_is_none_for_a_remote_mid_ocean_coordinate() {
        // Open Pacific, far from any `cities15000` entry (nearest is French
        // Polynesia, ~2,200 km away -- well past `MAX_DISTANCE_KM`).
        assert_eq!(nearest_city(0.0, -140.0), None);
    }
}
