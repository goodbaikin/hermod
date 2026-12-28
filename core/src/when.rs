//! Times of day, and when a schedule is due.
use anyhow::{Context, Result, bail, ensure};
use jiff::{SignedDuration, Timestamp, ToSpan, civil, tz::TimeZone};
use std::sync::OnceLock;

static ZONE: OnceLock<TimeZone> = OnceLock::new();

/// The zone of the user, which need not be that of this machine.
pub fn set_zone(name: &str) -> Result<()> { let _ = ZONE.set(TimeZone::get(name).with_context(|| format!("timezone: there is no {name}"))?); Ok(()) }
fn zone() -> TimeZone { ZONE.get_or_init(TimeZone::system).clone() }

pub fn now() -> f64 { seconds(Timestamp::now()) }
fn seconds(t: Timestamp) -> f64 { t.as_millisecond() as f64 / 1000.0 }

/// Such as "2026-12-28 09:30".
pub fn clock(epoch: f64) -> String { Timestamp::from_millisecond((epoch * 1000.0) as i64).map(|t| t.to_zoned(zone()).strftime("%Y-%m-%d %H:%M").to_string()).unwrap_or_default() }
pub fn today() -> String { clock(now())[..10].into() }

/// The five fields of cron, as bits. For the days, whether both are given: then either is enough, as in cron.
#[derive(Debug, PartialEq)]
pub enum Plan { Once(Timestamp), Cron { minutes: u64, hours: u64, days: u64, months: u64, weekdays: u64, either: bool } }

const MONTHS: [&str; 13] = ["", "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

fn field(text: &str, least: u64, most: u64, names: &[&str]) -> Result<u64> {
    let number = |t: &str| -> Result<u64> {
        let n = names.iter().position(|n| !n.is_empty() && t.eq_ignore_ascii_case(n)).map_or_else(|| t.parse().with_context(|| format!("{t} is not a number")), |n| Ok(n as u64))?;
        ensure!((least..=most).contains(&n), "{n} is not from {least} to {most}");
        Ok(n)
    };
    let mut bits = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') { Some((r, s)) => (r, Some(s.parse::<usize>().ok().filter(|s| *s > 0).context("a step is a number from 1")?)), None => (part, None) };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (least, most),
            Some((a, b)) => (number(a)?, number(b)?),
            None => { let n = number(range)?; (n, if step.is_some() { most } else { n }) }
        };
        ensure!(from <= to, "{range} runs backwards");
        for n in (from..=to).step_by(step.unwrap_or(1)) { bits |= 1 << n }
    }
    Ok(bits)
}

impl Plan {
    /// Five fields of cron; a date and time; or how long from now, such as +90m, +2h or +1d.
    pub fn parse(text: &str) -> Result<Plan> {
        let text = text.trim();
        if let Some(rest) = text.strip_prefix('+') {
            let at = rest.find(|c: char| !c.is_ascii_digit()).context("such as +90m, +2h or +1d")?;
            let n: i64 = rest[..at].parse()?;
            let minutes = match &rest[at..] { "m" => 1, "h" => 60, "d" => 1440, u => bail!("{u} is not m, h or d") };
            return Ok(Plan::Once(Timestamp::now().checked_add(SignedDuration::from_mins(n.checked_mul(minutes).context("too far away")?))?));
        }
        let f: Vec<&str> = text.split_whitespace().collect();
        if let [m, h, d, mo, w] = f[..] {
            let weekdays = field(w, 0, 7, &WEEKDAYS)?;
            let plan = Plan::Cron { minutes: field(m, 0, 59, &[])?, hours: field(h, 0, 23, &[])?, days: field(d, 1, 31, &[])?, months: field(mo, 1, 12, &MONTHS)?,
                weekdays: weekdays | weekdays >> 7 & 1, either: !d.starts_with('*') && !w.starts_with('*') };
            ensure!(plan.next(now()).is_some(), "{text} never comes");
            return Ok(plan);
        }
        if let Ok(t) = text.parse::<Timestamp>() { return Ok(Plan::Once(t)) }
        let t: civil::DateTime = text.parse().with_context(|| format!("{text} is neither five fields of cron, nor a time such as 2026-12-28 09:30 or +2h"))?;
        Ok(Plan::Once(t.to_zoned(zone())?.timestamp()))
    }

    /// As it is kept: a time from now becomes a time.
    pub fn text(&self, given: &str) -> String { match self { Plan::Once(t) => t.to_string(), Plan::Cron { .. } => given.trim().into() } }

    /// The first time after `after`.
    pub fn next(&self, after: f64) -> Option<f64> { self.next_in(Timestamp::from_millisecond((after * 1000.0) as i64).ok()?, zone()).map(seconds) }

    fn next_in(&self, after: Timestamp, zone: TimeZone) -> Option<Timestamp> {
        let Plan::Cron { minutes, hours, days, months, weekdays, either } = self else { let Plan::Once(t) = self else { unreachable!() }; return (*t > after).then_some(*t) };
        let has = |bits: &u64, n: i8| bits >> n & 1 == 1;
        let first = after.to_zoned(zone.clone()).date();
        for n in 0..366 * 8 { // 29 February can be so far away
            let date = first.checked_add(n.days()).ok()?;
            let (d, w) = (has(days, date.day()), has(weekdays, date.weekday().to_sunday_zero_offset()));
            if !has(months, date.month()) || !(if *either { d || w } else { d && w }) { continue }
            for h in (0..24).filter(|h| has(hours, *h)) {
                for m in (0..60).filter(|m| has(minutes, *m)) {
                    let t = date.at(h, m, 0, 0).to_zoned(zone.clone()).ok()?.timestamp();
                    if t > after { return Some(t) }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_come_when_cron_would_run_them() {
        let zone = || TimeZone::get("Asia/Tokyo").unwrap();
        let next = |plan: &str, after: &str| Plan::parse(plan).unwrap().next_in(after.parse().unwrap(), zone()).unwrap().to_zoned(zone()).strftime("%F %H:%M %a").to_string();
        let at = "2026-12-27T18:15:04Z"; // 03:15 on Monday the 28th there
        assert_eq!(next("0 9 * * *", at), "2026-12-28 09:00 Mon");
        assert_eq!(next("*/15 * * * *", at), "2026-12-28 03:30 Mon");
        assert_eq!(next("30 18 * * mon-fri", "2027-01-01T10:00:00Z"), "2027-01-04 18:30 Mon");
        assert_eq!(next("0 0 1 * 0", at), "2027-01-01 00:00 Fri"); // the first, or a Sunday
        assert_eq!(next("0 0 */2 * 7", at), "2027-01-03 00:00 Sun"); // both, for one starts with *
        assert_eq!(next("5 4 29 feb *", at), "2028-02-29 04:05 Tue");
        for bad in ["61 * * * *", "* * * *", "0 0 30 2 *", "5-1 * * * *", "*/0 * * * *", "tomorrow", "+2y"] { assert!(Plan::parse(bad).is_err(), "{bad}") }
        let Plan::Once(t) = Plan::parse("+2h").unwrap() else { panic!() };
        assert!((seconds(t) - now() - 7200.0).abs() < 5.0);
        assert_eq!(Plan::parse("2026-12-28T00:30:00Z").unwrap().text(""), "2026-12-28T00:30:00Z");
        assert_eq!(Plan::parse("2020-01-01 00:00").unwrap().next(now()), None);
    }
}
