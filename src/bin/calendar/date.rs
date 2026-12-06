//! Plain Gregorian dates: just enough arithmetic for a month view (adding
//! days and months, weekdays, ISO weeks), on a count of days since
//! 1970-01-01.

use std::fmt;

/// Monday is 0, Sunday is 6.
pub type Weekday = u32;

pub const MONDAY: Weekday = 0;
pub const SUNDAY: Weekday = 6;

const MONTHS: [&str; 12] = [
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

const WEEKDAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    /// 1 – 12.
    pub month: u32,
    /// 1 – 31.
    pub day: u32,
}

impl Date {
    pub fn new(year: i32, month: u32, day: u32) -> Option<Date> {
        ((1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day)).then_some(Date {
            year,
            month,
            day,
        })
    }

    /// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
    pub fn days(self) -> i64 {
        let y = self.year as i64 - (self.month <= 2) as i64;
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = self.month as i64;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + self.day as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// The inverse of [`Date::days`].
    pub fn from_days(days: i64) -> Date {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = (yoe + era * 400 + (month <= 2) as i64) as i32;
        Date { year, month, day }
    }

    pub fn add_days(self, n: i64) -> Date {
        Date::from_days(self.days() + n)
    }

    /// The same day `n` months on, or the month's last day when it's
    /// shorter (Jan 31 + 1 month = Feb 28/29).
    pub fn add_months(self, n: i32) -> Date {
        let index = self.year * 12 + self.month as i32 - 1 + n;
        let (year, month) = (index.div_euclid(12), index.rem_euclid(12) as u32 + 1);
        Date {
            year,
            month,
            day: self.day.min(days_in_month(year, month)),
        }
    }

    pub fn first_of_month(self) -> Date {
        Date { day: 1, ..self }
    }

    pub fn weekday(self) -> Weekday {
        // 1970-01-01 was a Thursday.
        (self.days() + 3).rem_euclid(7) as Weekday
    }

    pub fn is_weekend(self) -> bool {
        self.weekday() >= 5
    }

    /// 1 – 366.
    pub fn ordinal(self) -> u32 {
        (self.days()
            - Date {
                month: 1,
                day: 1,
                ..self
            }
            .days()) as u32
            + 1
    }

    /// The ISO 8601 week: (week-numbering year, week 1 – 53). Weeks start on
    /// Monday, and week 1 is the one with the year's first Thursday.
    pub fn iso_week(self) -> (i32, u32) {
        let thursday = self.add_days(3 - self.weekday() as i64);
        (thursday.year, (thursday.ordinal() - 1) / 7 + 1)
    }

    pub fn month_name(self) -> &'static str {
        MONTHS[self.month as usize - 1]
    }

    pub fn weekday_name(self) -> &'static str {
        WEEKDAYS[self.weekday() as usize]
    }
}

impl Date {
    /// The inverse of the `Display` form: `2026-12-06`.
    pub fn parse(s: &str) -> Option<Date> {
        let mut parts = s.splitn(3, '-');
        let year = parts.next()?.parse().ok()?;
        let month = parts.next()?.parse().ok()?;
        let day = parts.next()?.parse().ok()?;
        Date::new(year, month, day)
    }
}

/// `2026-12-06`.
impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

pub fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Two-letter weekday names, starting from `first`.
pub fn weekday_initials(first: Weekday) -> [(&'static str, Weekday); 7] {
    std::array::from_fn(|i| {
        let wd = (first + i as u32) % 7;
        (&WEEKDAYS[wd as usize][..2], wd)
    })
}

/// The 6 × 7 days a month view shows: whole weeks starting on `first`, from
/// the week with the 1st on (always six rows, so the panel doesn't change
/// height from month to month).
pub fn month_grid(month: Date, first: Weekday) -> [Date; 42] {
    let first_of_month = month.first_of_month();
    let lead = (first_of_month.weekday() + 7 - first) % 7;
    let start = first_of_month.add_days(-(lead as i64));
    std::array::from_fn(|i| start.add_days(i as i64))
}

/// "today", "tomorrow", "in 3 days", "2 days ago", …
pub fn relative(from: Date, to: Date) -> String {
    match to.days() - from.days() {
        0 => "today".into(),
        1 => "tomorrow".into(),
        -1 => "yesterday".into(),
        n if n > 0 => format!("in {n} days"),
        n => format!("{} days ago", -n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> Date {
        Date::new(y, m, day).unwrap()
    }

    #[test]
    fn days_round_trip() {
        assert_eq!(d(1970, 1, 1).days(), 0);
        assert_eq!(d(2000, 3, 1).days(), 11_017);
        for n in -800_000..800_000i64 {
            if n % 997 == 0 {
                assert_eq!(Date::from_days(n).days(), n);
            }
        }
        assert_eq!(d(2024, 2, 28).add_days(1), d(2024, 2, 29));
        assert_eq!(d(2023, 12, 31).add_days(1), d(2024, 1, 1));
    }

    #[test]
    fn validates() {
        assert!(Date::new(2023, 2, 29).is_none());
        assert!(Date::new(2024, 2, 29).is_some());
        assert!(Date::new(1900, 2, 29).is_none());
        assert!(Date::new(2000, 2, 29).is_some());
        assert!(Date::new(2026, 13, 1).is_none());
        assert!(Date::new(2026, 4, 31).is_none());
    }

    #[test]
    fn weekdays() {
        assert_eq!(d(1970, 1, 1).weekday_name(), "Thursday");
        assert_eq!(d(2026, 12, 6).weekday(), SUNDAY);
        assert_eq!(d(2026, 12, 7).weekday(), MONDAY);
        assert!(d(2026, 12, 5).is_weekend() && !d(2026, 12, 4).is_weekend());
    }

    #[test]
    fn months_clamp() {
        assert_eq!(d(2026, 1, 31).add_months(1), d(2026, 2, 28));
        assert_eq!(d(2024, 1, 31).add_months(1), d(2024, 2, 29));
        assert_eq!(d(2026, 12, 15).add_months(1), d(2027, 1, 15));
        assert_eq!(d(2026, 1, 15).add_months(-1), d(2025, 12, 15));
        assert_eq!(d(2026, 3, 31).add_months(-13), d(2025, 2, 28));
    }

    #[test]
    fn iso_weeks() {
        assert_eq!(d(2026, 12, 6).iso_week(), (2026, 49));
        // Years whose first days belong to the previous year's last week…
        assert_eq!(d(2021, 1, 3).iso_week(), (2020, 53));
        assert_eq!(d(2027, 1, 1).iso_week(), (2026, 53));
        // …and whose last days are already week 1 of the next.
        assert_eq!(d(2024, 12, 30).iso_week(), (2025, 1));
        assert_eq!(d(2026, 1, 1).iso_week(), (2026, 1));
        assert_eq!(d(2026, 12, 31).ordinal(), 365);
        assert_eq!(d(2024, 12, 31).ordinal(), 366);
    }

    #[test]
    fn grid_starts_on_the_first_weekday() {
        // December 2026 starts on a Tuesday.
        let g = month_grid(d(2026, 12, 20), MONDAY);
        assert_eq!(g[0], d(2026, 11, 30));
        assert_eq!(g[1], d(2026, 12, 1));
        assert_eq!(g[41], d(2027, 1, 10));
        let g = month_grid(d(2026, 12, 20), SUNDAY);
        assert_eq!(g[0], d(2026, 11, 29));
        // A month starting on the first weekday starts the grid itself.
        assert_eq!(month_grid(d(2027, 2, 10), MONDAY)[0], d(2027, 2, 1));
        assert_eq!(weekday_initials(SUNDAY)[0], ("Su", SUNDAY));
        assert_eq!(weekday_initials(MONDAY)[6], ("Su", SUNDAY));
    }

    #[test]
    fn relative_days() {
        let t = d(2026, 12, 6);
        assert_eq!(relative(t, t), "today");
        assert_eq!(relative(t, d(2026, 12, 7)), "tomorrow");
        assert_eq!(relative(t, d(2026, 12, 5)), "yesterday");
        assert_eq!(relative(t, d(2027, 1, 1)), "in 26 days");
        assert_eq!(relative(t, d(2026, 11, 30)), "6 days ago");
        assert_eq!(d(2026, 1, 2).to_string(), "2026-01-02");
        assert_eq!(Date::parse("2026-01-02"), Some(d(2026, 1, 2)));
        assert_eq!(Date::parse("2026-02-30"), None);
        assert_eq!(Date::parse("nope"), None);
    }
}
