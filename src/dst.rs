//! Correcting EAB's daylight-saving bug.
//!
//! EAB shows recorded check-in/out times using *today's* UTC offset rather than the offset in
//! effect on the appointment's date. So in winter, visits from the summer (EDT) months show an
//! hour early, and in summer, visits from the winter (EST) months show an hour late. The fix is to
//! add (offset on that date − offset today), which is +60, 0, or −60 minutes.
//!
//! Uses the US rule since 2007: DST runs from the second Sunday of March to the first Sunday of
//! November, at day granularity.

use std::time::{SystemTime, UNIX_EPOCH};

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as i32;
    (y, m, d)
}

/// Day number of the `n`th Sunday of a month. 1970-01-01 was a Thursday.
fn nth_sunday(y: i32, m: u32, n: i64) -> i64 {
    let first = days_from_civil(y, m, 1);
    let weekday = (first + 4).rem_euclid(7);
    first + (7 - weekday) % 7 + 7 * (n - 1)
}

fn is_us_dst(y: i32, m: u32, d: u32) -> bool {
    let day = days_from_civil(y, m, d);
    nth_sunday(y, 3, 2) <= day && day < nth_sunday(y, 11, 1)
}

/// Today's date (UTC; only matters on the two changeover days).
pub fn today() -> (i32, u32, u32) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    civil_from_days(secs.div_euclid(86_400))
}

/// Minutes to add to an EAB-displayed time on `date` ("MM/DD/YYYY"), as seen on `today`.
pub fn correction(date: &str, today: (i32, u32, u32)) -> i32 {
    let mut parts = date.split('/').map(|p| p.trim().parse::<u32>().ok());
    let (Some(Some(m)), Some(Some(d)), Some(Some(y))) = (parts.next(), parts.next(), parts.next())
    else {
        return 0;
    };
    let then = is_us_dst(y as i32, m, d);
    let now = is_us_dst(today.0, today.1, today.2);
    (then as i32 - now as i32) * 60
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dst_boundaries() {
        assert!(!is_us_dst(2026, 3, 7));
        assert!(is_us_dst(2026, 3, 8));
        assert!(is_us_dst(2026, 10, 31));
        assert!(!is_us_dst(2026, 11, 1));
        assert!(!is_us_dst(2027, 3, 13));
        assert!(is_us_dst(2027, 3, 14));
        assert!(is_us_dst(2027, 11, 6));
        assert!(!is_us_dst(2027, 11, 7));
    }

    #[test]
    fn corrections() {
        let nov21 = (2026, 11, 21);
        assert_eq!(correction("10/28/2026", nov21), 60);
        assert_eq!(correction("10/31/2026", nov21), 60);
        assert_eq!(correction("11/01/2026", nov21), 0);
        assert_eq!(correction("11/19/2026", nov21), 0);
        let jul = (2027, 7, 1);
        assert_eq!(correction("01/15/2027", jul), -60);
        assert_eq!(correction("06/15/2027", jul), 0);
        assert_eq!(correction("garbage", nov21), 0);
    }

    #[test]
    fn civil_round_trip() {
        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2026, 11, 21), (2027, 3, 14)] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }
}
