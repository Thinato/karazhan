//! Pure slot math: which scheduled time, if any, should fire at `now`.

use chrono::{DateTime, Datelike, Days, FixedOffset, TimeZone};

use super::config::Automation;

/// The latest scheduled local datetime at or before `now`, in `now`'s zone.
/// Local times that do not exist (DST gap) are skipped; ambiguous ones (DST
/// overlap) take the earliest instant.
pub fn latest_slot<Tz: TimeZone>(a: &Automation, now: &DateTime<Tz>) -> Option<DateTime<Tz>> {
    let tz = now.timezone();
    let today = now.date_naive();
    (0..=7)
        .filter_map(|back| today.checked_sub_days(Days::new(back)))
        .filter(|day| a.days.contains(&day.weekday()))
        .flat_map(|day| a.at.iter().map(move |t| day.and_time(*t)))
        .filter_map(|local| tz.from_local_datetime(&local).earliest())
        .filter(|slot| slot <= now)
        .max()
}

/// The earliest scheduled local datetime strictly after `now`, with the same
/// DST handling as [`latest_slot`].
pub fn next_slot<Tz: TimeZone>(a: &Automation, now: &DateTime<Tz>) -> Option<DateTime<Tz>> {
    let tz = now.timezone();
    let today = now.date_naive();
    (0..=7)
        .filter_map(|ahead| today.checked_add_days(Days::new(ahead)))
        .filter(|day| a.days.contains(&day.weekday()))
        .flat_map(|day| a.at.iter().map(move |t| day.and_time(*t)))
        .filter_map(|local| tz.from_local_datetime(&local).earliest())
        .filter(|slot| slot > now)
        .min()
}

/// The slot to fire at `now`: the latest slot, if it is newer than
/// `last_fired` and no older than the automation's catch-up window.
pub fn due<Tz: TimeZone>(
    a: &Automation,
    now: &DateTime<Tz>,
    last_fired: Option<DateTime<FixedOffset>>,
) -> Option<DateTime<Tz>> {
    let slot = latest_slot(a, now)?;
    let fresh = last_fired.is_none_or(|last| slot > last);
    let recent = now.clone().signed_duration_since(&slot) <= a.catch_up;
    (fresh && recent).then_some(slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::config::{compile, AutomationRule};
    use chrono::{MappedLocalTime, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Weekday};

    fn automation(days: &[&str], at: &[&str]) -> Automation {
        compile(&[AutomationRule {
            name: "t".to_string(),
            project: "p".to_string(),
            prompt: "s".to_string(),
            days: days.iter().map(|d| d.to_string()).collect(),
            at: at.iter().map(|t| t.to_string()).collect(),
            ..AutomationRule::default()
        }])
        .remove(0)
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
    }

    #[test]
    fn weekday_filter_skips_back_to_last_matching_day() {
        let a = automation(&["mon", "tue", "wed", "thu", "fri"], &["09:00"]);
        let saturday = utc(2026, 6, 13, 10, 0);
        assert_eq!(saturday.weekday(), Weekday::Sat);
        assert_eq!(latest_slot(&a, &saturday), Some(utc(2026, 6, 12, 9, 0)));
        assert_eq!(due(&a, &saturday, None), None, "Friday's slot is stale");

        let monday = utc(2026, 6, 15, 9, 30);
        assert_eq!(due(&a, &monday, None), Some(utc(2026, 6, 15, 9, 0)));
    }

    #[test]
    fn several_times_a_day_pick_the_latest_passed() {
        let a = automation(&[], &["13:00", "09:00"]);
        assert_eq!(
            latest_slot(&a, &utc(2026, 6, 15, 12, 59)),
            Some(utc(2026, 6, 15, 9, 0))
        );
        assert_eq!(
            latest_slot(&a, &utc(2026, 6, 15, 14, 0)),
            Some(utc(2026, 6, 15, 13, 0))
        );
        assert_eq!(
            latest_slot(&a, &utc(2026, 6, 15, 8, 0)),
            Some(utc(2026, 6, 14, 13, 0))
        );
    }

    #[test]
    fn catch_up_boundary() {
        let a = automation(&[], &["09:00"]);
        let slot = utc(2026, 6, 15, 9, 0);
        assert_eq!(a.catch_up, TimeDelta::minutes(120));
        assert_eq!(due(&a, &utc(2026, 6, 15, 11, 0), None), Some(slot));
        assert_eq!(due(&a, &utc(2026, 6, 15, 11, 1), None), None);
    }

    #[test]
    fn already_fired_slot_does_not_fire_again() {
        let a = automation(&[], &["09:00"]);
        let now = utc(2026, 6, 15, 9, 1);
        assert_eq!(due(&a, &now, Some(utc(2026, 6, 15, 9, 0))), None);
        assert_eq!(
            due(&a, &now, Some(utc(2026, 6, 14, 9, 0))),
            Some(utc(2026, 6, 15, 9, 0))
        );
    }

    #[test]
    fn no_state_fires_the_current_slot() {
        let a = automation(&[], &["09:00"]);
        let now = utc(2026, 6, 15, 9, 0);
        assert_eq!(due(&a, &now, None), Some(now));
    }

    #[test]
    fn next_slot_is_strictly_after_now() {
        let a = automation(&["mon", "fri"], &["09:00", "13:00"]);
        let monday_nine = utc(2026, 6, 15, 9, 0);
        assert_eq!(monday_nine.weekday(), Weekday::Mon);
        assert_eq!(next_slot(&a, &monday_nine), Some(utc(2026, 6, 15, 13, 0)));
        assert_eq!(
            next_slot(&a, &utc(2026, 6, 15, 13, 0)),
            Some(utc(2026, 6, 19, 9, 0)),
            "after Monday's last time the next run is Friday's first"
        );
        assert_eq!(
            next_slot(&a, &utc(2026, 6, 19, 14, 0)),
            Some(utc(2026, 6, 22, 9, 0))
        );
    }

    /// Europe/London-like zone for 2026: UTC+1 from 03-29 01:00 UTC to
    /// 10-25 01:00 UTC, UTC+0 otherwise.
    #[derive(Debug, Clone, Copy)]
    struct TestZone;

    fn naive(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
    }

    impl TimeZone for TestZone {
        type Offset = FixedOffset;

        fn from_offset(_: &FixedOffset) -> Self {
            TestZone
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            let summer = (naive(2026, 3, 29, 1, 0)..naive(2026, 10, 25, 1, 0)).contains(utc);
            FixedOffset::east_opt(if summer { 3600 } else { 0 }).unwrap()
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> MappedLocalTime<FixedOffset> {
            let fits = |secs: i32| {
                let utc = *local - TimeDelta::seconds(secs.into());
                let offset = FixedOffset::east_opt(secs).unwrap();
                (self.offset_from_utc_datetime(&utc) == offset).then_some(offset)
            };
            match (fits(3600), fits(0)) {
                (Some(early), Some(late)) => MappedLocalTime::Ambiguous(early, late),
                (Some(only), None) | (None, Some(only)) => MappedLocalTime::Single(only),
                (None, None) => MappedLocalTime::None,
            }
        }

        fn offset_from_local_date(&self, local: &NaiveDate) -> MappedLocalTime<FixedOffset> {
            self.offset_from_local_datetime(&local.and_time(NaiveTime::MIN))
        }
    }

    #[test]
    fn dst_gap_time_is_skipped() {
        let a = automation(&[], &["01:30"]);
        let now = TestZone
            .from_local_datetime(&naive(2026, 3, 29, 3, 0))
            .unwrap();
        let slot = latest_slot(&a, &now).unwrap();
        assert_eq!(slot.naive_local(), naive(2026, 3, 28, 1, 30));
        assert_eq!(due(&a, &now, None), None);
    }

    #[test]
    fn next_slot_skips_dst_gap() {
        let a = automation(&[], &["01:30"]);
        let now = TestZone.from_utc_datetime(&naive(2026, 3, 28, 12, 0));
        let next = next_slot(&a, &now).unwrap();
        assert_eq!(next.naive_local(), naive(2026, 3, 30, 1, 30));
    }

    #[test]
    fn dst_overlap_time_takes_the_earliest() {
        let a = automation(&[], &["01:30"]);
        let now = TestZone.from_utc_datetime(&naive(2026, 10, 25, 1, 45));
        let slot = latest_slot(&a, &now).unwrap();
        assert_eq!(slot.naive_utc(), naive(2026, 10, 25, 0, 30));
    }
}
