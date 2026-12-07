//! Beijing time (UTC+8, no daylight saving) and plain calendar arithmetic. No time-zone database is needed.
use std::time::{SystemTime, UNIX_EPOCH};

/// days since 1970-01-01 of a civil date
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 0 = Monday
pub fn weekday_of(days: i64) -> u32 {
    (days + 3).rem_euclid(7) as u32
}

/// "YYYY-MM-DD" -> days since 1970-01-01
pub fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let m: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

pub fn fmt_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// "HH:MM" or "HH:MM:SS" -> seconds of the day
pub fn hms_secs(s: &str) -> Option<i64> {
    let mut it = s.split(':');
    let h: i64 = it.next()?.trim().parse().ok()?;
    let m: i64 = it.next()?.trim().parse().ok()?;
    let sec: i64 = match it.next() {
        Some(x) => x.trim().parse().ok()?,
        None => 0,
    };
    Some(h * 3600 + m * 60 + sec)
}

#[derive(Clone, Copy)]
pub struct Bj {
    /// seconds since the epoch
    pub unix: i64,
}

impl Bj {
    pub fn now() -> Bj {
        Bj { unix: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }
    }
    fn local(&self) -> i64 {
        self.unix + 8 * 3600
    }
    pub fn days(&self) -> i64 {
        self.local().div_euclid(86400)
    }
    /// seconds of the Beijing day
    pub fn sod(&self) -> i64 {
        self.local().rem_euclid(86400)
    }
    pub fn date(&self) -> String {
        fmt_date(self.days())
    }
    pub fn hms(&self) -> String {
        let s = self.sod();
        format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    }
    pub fn hm(&self) -> String {
        let s = self.sod();
        format!("{:02}:{:02}", s / 3600, s / 60 % 60)
    }
    pub fn stamp(&self) -> String {
        format!("{} {}", self.date(), self.hms())
    }
    pub fn weekday(&self) -> u32 {
        weekday_of(self.days())
    }
}

/// seconds since the epoch of a Beijing "YYYY-MM-DD HH:MM:SS"
pub fn stamp_unix(s: &str) -> Option<i64> {
    let d = parse_date(s.get(0..10)?)?;
    let t = hms_secs(s.get(11..)?)?;
    Some(d * 86400 + t - 8 * 3600)
}
