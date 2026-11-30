//! Time: UTC everywhere in storage, the configured timezone for everything
//! people see and every "which day is it". The zone is passed around as a
//! [`Zone`] instead of being looked up in many places.

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, SecondsFormat, Utc};

/// Stored timestamp text: RFC 3339, UTC, whole seconds (`…Z`), so text
/// order is time order in SQL.
pub fn to_text(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn now_text() -> String {
    to_text(Utc::now())
}

pub fn parse_text(s: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(s)
        .with_context(|| format!("Bad timestamp {s:?}"))?
        .with_timezone(&Utc))
}

pub fn date_text(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

pub fn parse_date(s: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").with_context(|| format!("Bad date {s:?}"))
}

pub fn parse_hm(s: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M").with_context(|| format!("Bad time {s:?} (HH:MM)"))
}

/// The bot's zone: the shared one (`mxbot_common::clock::Zone`, its one DST rule), from
/// `[kummerkasten] timezone`, else `TZ`, else Europe/Berlin.
pub use mxbot_common::clock::Zone;

/// The dates people see, in a [`Zone`].
pub trait Days {
    /// The local date of `t`.
    fn date(&self, t: DateTime<Utc>) -> NaiveDate;
    /// "Sunday, 18 October" (with the year when it isn't `today`'s).
    fn day_label(&self, t: DateTime<Utc>, today: NaiveDate) -> String;
    /// "Sunday, 18 October · 19:00".
    fn day_time_label(&self, t: DateTime<Utc>, today: NaiveDate) -> String;
}

impl Days for Zone {
    fn date(&self, t: DateTime<Utc>) -> NaiveDate {
        self.local(t).date()
    }

    fn day_label(&self, t: DateTime<Utc>, today: NaiveDate) -> String {
        let d = self.date(t);
        if d.year() == today.year() {
            d.format("%A, %-d %B").to_string()
        } else {
            d.format("%A, %-d %B %Y").to_string()
        }
    }

    fn day_time_label(&self, t: DateTime<Utc>, today: NaiveDate) -> String {
        format!(
            "{} · {}",
            self.day_label(t, today),
            self.local(t).format("%H:%M")
        )
    }
}

/// "today", "tomorrow", "in 5 days", "in 3 weeks".
pub fn in_days(today: NaiveDate, day: NaiveDate) -> String {
    match (day - today).num_days() {
        i64::MIN..=-1 => "already past".to_owned(),
        0 => "today".to_owned(),
        1 => "tomorrow".to_owned(),
        n @ 2..=13 => format!("in {n} days"),
        n => format!("in {} weeks", n / 7),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_times_survive_dst_changes() {
        let zone = Zone::DEFAULT;
        // 29 March 2026: 02:00–03:00 doesn't exist in Berlin.
        let d = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let t = zone.at(d.and_time(parse_hm("02:30").unwrap()));
        assert_eq!(zone.local(t).format("%H:%M").to_string(), "03:00");
        // Summer: 19:00 local is 17:00 UTC.
        let t = zone.at(NaiveDate::from_ymd_opt(2026, 7, 5)
            .unwrap()
            .and_time(parse_hm("19:00").unwrap()));
        assert_eq!(to_text(t), "2026-07-05T17:00:00Z");
        assert_eq!(parse_text(&to_text(t)).unwrap(), t);
    }

    #[test]
    fn relative_days_read_naturally() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 5).unwrap();
        let later = |n| today + chrono::Duration::days(n);
        assert_eq!(in_days(today, today), "today");
        assert_eq!(in_days(today, later(1)), "tomorrow");
        assert_eq!(in_days(today, later(13)), "in 13 days");
        assert_eq!(in_days(today, later(21)), "in 3 weeks");
    }
}
