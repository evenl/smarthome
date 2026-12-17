//! Sunrise and sunset for a place and date (the "sunrise equation", as used
//! by NOAA; good to a minute or two away from the poles).

use chrono::NaiveDate;

/// The sun on one day at one place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sun {
    /// It rises and sets (unix seconds, UTC).
    RisesAndSets { rise: i64, set: i64 },
    /// Midnight sun: up all day.
    AlwaysUp,
    /// Polar night: down all day.
    AlwaysDown,
}

/// Sunrise and sunset on `date` at `latitude`, `longitude` (degrees,
/// north and east positive). "Up" is the sun's upper edge above the
/// horizon, with the usual allowance for refraction.
pub fn sun(date: NaiveDate, latitude: f64, longitude: f64) -> Sun {
    let noon = date
        .and_hms_opt(12, 0, 0)
        .expect("noon")
        .and_utc()
        .timestamp();
    // Days since 1 January 2000, 12:00 UTC.
    let n = (noon as f64 / 86_400.0 + 2_440_587.5 - 2_451_545.0).round() + 0.0008;
    let mean_noon = n - longitude / 360.0;
    let m = (357.5291 + 0.985_600_28 * mean_noon).rem_euclid(360.0);
    let mr = m.to_radians();
    let center = 1.9148 * mr.sin() + 0.02 * (2.0 * mr).sin() + 0.0003 * (3.0 * mr).sin();
    let lambda = (m + center + 180.0 + 102.9372)
        .rem_euclid(360.0)
        .to_radians();
    let transit = 2_451_545.0 + mean_noon + 0.0053 * mr.sin() - 0.0069 * (2.0 * lambda).sin();
    let declination = (lambda.sin() * 23.4397_f64.to_radians().sin()).asin();
    let phi = latitude.to_radians();
    let cos_hour = ((-0.833_f64).to_radians().sin() - phi.sin() * declination.sin())
        / (phi.cos() * declination.cos());
    if cos_hour > 1.0 {
        return Sun::AlwaysDown;
    }
    if cos_hour < -1.0 {
        return Sun::AlwaysUp;
    }
    let half_day = cos_hour.acos().to_degrees() / 360.0;
    let unix = |julian: f64| ((julian - 2_440_587.5) * 86_400.0).round() as i64;
    Sun::RisesAndSets {
        rise: unix(transit - half_day),
        set: unix(transit + half_day),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minutes after midnight UTC.
    fn utc_minutes(t: i64) -> i64 {
        t.rem_euclid(86_400) / 60
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn oslo_summer_and_winter() {
        // Oslo, from almanacs: 21 June rises 03:54, sets 22:44 (CEST);
        // 21 December rises 09:18, sets 15:12 (CET).
        let Sun::RisesAndSets { rise, set } = sun(day(2026, 6, 21), 59.91, 10.75) else {
            panic!()
        };
        assert!(
            (utc_minutes(rise) - (60 + 54)).abs() <= 4,
            "{}",
            utc_minutes(rise)
        );
        assert!(
            (utc_minutes(set) - (20 * 60 + 44)).abs() <= 4,
            "{}",
            utc_minutes(set)
        );
        let Sun::RisesAndSets { rise, set } = sun(day(2026, 12, 21), 59.91, 10.75) else {
            panic!()
        };
        assert!(
            (utc_minutes(rise) - (8 * 60 + 18)).abs() <= 4,
            "{}",
            utc_minutes(rise)
        );
        assert!(
            (utc_minutes(set) - (14 * 60 + 12)).abs() <= 4,
            "{}",
            utc_minutes(set)
        );
    }

    #[test]
    fn tromso_has_midnight_sun_and_polar_night() {
        assert_eq!(sun(day(2026, 6, 21), 69.65, 18.96), Sun::AlwaysUp);
        assert_eq!(sun(day(2026, 12, 21), 69.65, 18.96), Sun::AlwaysDown);
    }
}
