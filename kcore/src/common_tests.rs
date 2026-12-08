//! Host-side checks for the civil-time helpers in `common`.

use common::{civil_from_days, civil_from_epoch, days_from_civil, epoch_from_civil};

#[test]
fn epoch_zero_and_known_dates() {
    assert_eq!(civil_from_epoch(0), (1970, 1, 1, 0, 0, 0));
    assert_eq!(epoch_from_civil(1970, 1, 1, 0, 0, 0), 0);
    assert_eq!(civil_from_epoch(951_782_400), (2000, 2, 29, 0, 0, 0));
    assert_eq!(epoch_from_civil(2000, 2, 29, 0, 0, 0), 951_782_400);
    assert_eq!(epoch_from_civil(2038, 1, 19, 3, 14, 8), 2_147_483_648);
    assert_eq!(civil_from_epoch(2_147_483_648), (2038, 1, 19, 3, 14, 8));
}

#[test]
fn leap_rules_include_century() {
    assert_eq!(
        days_from_civil(2100, 3, 1) - days_from_civil(2100, 2, 28),
        1
    );
    assert_eq!(
        days_from_civil(2000, 2, 29) - days_from_civil(2000, 2, 28),
        1
    );
    assert_eq!(civil_from_days(days_from_civil(2100, 2, 28)), (2100, 2, 28));
    assert_eq!(civil_from_days(days_from_civil(2000, 2, 29)), (2000, 2, 29));
}

#[test]
fn round_trip_over_a_range() {
    let mut t = 0u64;
    while t < 4_100_000_000 {
        let (y, mo, d, h, mi, s) = civil_from_epoch(t);
        assert_eq!(epoch_from_civil(y, mo, d, h, mi, s), t);
        t += 2_592_000; // 30 days
    }
}
