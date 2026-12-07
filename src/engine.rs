//! Pure calculations of the live rule (spec/live_spec.json). Bars are end-labelled 5-minute slots.
use crate::clock;

pub const TAU30: f64 = 2.191; // fallback when the rolling value cannot be computed
pub const TAU_SHARE: f64 = 0.04; // the threshold is the value that this share of the previous TAU_N sessions reaches
pub const TAU_N: usize = 1000;
pub const TAU_MIN: usize = 500;
pub const WINDOW: (&str, &str) = ("13:05", "14:30");
pub const LEVEL_N: usize = 1000;
pub const HIGH: f64 = 2.0 / 3.0;
pub const LOW: f64 = 1.0 / 3.0;
pub const EXCLUDE: [&str; 2] = ["09:35", "09:40"];

/// the 48 slots of a session
pub fn slots() -> Vec<String> {
    let mut s = Vec::with_capacity(48);
    for m in (35..60).step_by(5) {
        s.push(format!("09:{m:02}"));
    }
    for m in (0..60).step_by(5) {
        s.push(format!("10:{m:02}"));
    }
    for m in (0..35).step_by(5) {
        s.push(format!("11:{m:02}"));
    }
    for m in (5..60).step_by(5) {
        s.push(format!("13:{m:02}"));
    }
    for m in (0..60).step_by(5) {
        s.push(format!("14:{m:02}"));
    }
    s.push("15:00".to_string());
    debug_assert_eq!(s.len(), 48);
    s
}

pub fn slot_index(hm: &str) -> Option<usize> {
    let t = clock::hms_secs(hm)? / 60;
    if t % 5 != 0 {
        return None;
    }
    let i = if (9 * 60 + 35..=11 * 60 + 30).contains(&t) {
        (t - (9 * 60 + 35)) / 5
    } else if (13 * 60 + 5..=15 * 60).contains(&t) {
        24 + (t - (13 * 60 + 5)) / 5
    } else {
        return None;
    };
    Some(i as usize)
}

fn third_friday(y: i64, m: u32) -> i64 {
    let d = clock::days_from_civil(y, m, 1);
    d + ((4 + 7 - clock::weekday_of(d) as i64) % 7) + 14
}

/// nearest expiry that is not on its expiry day; `days` = days since 1970-01-01
pub fn front_contract_days(days: i64) -> String {
    let (mut y, mut m, _) = clock::civil_from_days(days);
    loop {
        if days < third_friday(y, m) {
            return format!("IF{:02}{:02}", y % 100, m);
        }
        m += 1;
        if m == 13 {
            y += 1;
            m = 1;
        }
    }
}

pub fn front_contract(date: &str) -> String {
    front_contract_days(clock::parse_date(date).unwrap_or(0))
}

pub type Bar = (String, f64, f64); // hm, close, open interest
pub type Ret = (String, Option<f64>, Option<f64>); // hm, log return, change of open interest

/// r / doi are None when the previous value is unknown (first bar missing or a gap)
pub fn returns(bars: &[Bar], pc: f64, poi: f64) -> Vec<Ret> {
    let mut out = Vec::with_capacity(bars.len());
    let (mut pcl, mut po) = (pc, poi);
    let mut prev: Option<usize> = None;
    for (hm, c, oi) in bars {
        let i = slot_index(hm).unwrap_or(usize::MAX);
        let contiguous = match prev {
            None => i == 0,
            Some(p) => i == p.wrapping_add(1),
        };
        let r = if pcl != 0.0 && contiguous { Some((c / pcl).ln()) } else { None };
        let d = if contiguous { Some(oi - po) } else { None };
        out.push((hm.clone(), r, d));
        pcl = *c;
        po = *oi;
        prev = Some(i);
    }
    out
}

/// mean squared bar return and open-interest change over the core bars; None unless all 48 bars exist
pub fn day_stats(bars: &[Bar], pc: f64, poi: f64) -> Option<(f64, f64)> {
    if bars.len() != 48 {
        return None;
    }
    let x: Vec<(f64, f64)> = returns(bars, pc, poi)
        .into_iter()
        .filter(|(hm, _, _)| !EXCLUDE.contains(&hm.as_str()))
        .filter_map(|(_, r, d)| Some((r?, d?)))
        .collect();
    if x.is_empty() {
        return None;
    }
    let n = x.len() as f64;
    Some((x.iter().map(|a| a.0 * a.0).sum::<f64>() / n, x.iter().map(|a| a.1 * a.1).sum::<f64>() / n))
}

/// sig and soi from the last 20 earlier days (oldest first); needs at least 15
pub fn scales(prior: &[(f64, f64)]) -> Option<(f64, f64)> {
    let p = &prior[prior.len().saturating_sub(20)..];
    if p.len() < 15 {
        return None;
    }
    let n = p.len() as f64;
    Some(((p.iter().map(|a| a.0).sum::<f64>() / n).sqrt(), (p.iter().map(|a| a.1).sum::<f64>() / n).sqrt()))
}

/// the last six bars ending at hm must all exist
pub fn z30(rets: &[Ret], hm: &str, sig: f64, soi: f64) -> Option<(f64, f64)> {
    let i = rets.iter().position(|x| x.0 == hm)?;
    if i < 5 {
        return None;
    }
    let w = &rets[i - 5..=i];
    let mut sr = 0.0;
    let mut sd = 0.0;
    for (_, r, d) in w {
        sr += (*r)?;
        sd += (*d)?;
    }
    let k = 6f64.sqrt();
    Some((sr / (sig * k), sd / (soi * k)))
}

pub fn in_window(hm: &str) -> bool {
    WINDOW.0 <= hm && hm <= WINDOW.1
}

/// strengths: one number per earlier session, oldest first. The value that TAU_SHARE of the last TAU_N sessions reach.
pub fn rolling_tau(strengths: &[f64]) -> Option<f64> {
    let mut x: Vec<f64> = strengths[strengths.len().saturating_sub(TAU_N)..].to_vec();
    if x.len() < TAU_MIN {
        return None;
    }
    x.sort_by(|a, b| a.total_cmp(b));
    let i = ((1.0 - TAU_SHARE) * (x.len() - 1) as f64 - 1e-9).ceil() as usize;
    x.get(i).copied()
}

/// largest min(z30, oi30) of the window bars of one session
pub fn day_strength(pairs: &[(Option<f64>, Option<f64>)]) -> Option<f64> {
    pairs.iter().filter_map(|(z, o)| Some(z.as_ref()?.min(*o.as_ref()?))).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |x| x.max(v))))
}

pub fn fires(z: f64, o: f64, tau: f64) -> bool {
    z >= tau && o >= tau
}

/// closes oldest first, the last one is the prior close: share of the previous 1000 below it
pub fn level(closes: &[f64]) -> Option<f64> {
    if closes.len() < LEVEL_N + 1 {
        return None;
    }
    let p = closes[closes.len() - 1];
    let w = &closes[closes.len() - LEVEL_N - 1..closes.len() - 1];
    Some(w.iter().filter(|x| **x < p).count() as f64 / LEVEL_N as f64)
}

pub fn level_tag(q: f64) -> &'static str {
    if q > HIGH {
        "high"
    } else if q < LOW {
        "low"
    } else {
        "mid"
    }
}

/// closes oldest first, the last is today
pub fn below_ma5(closes: &[f64]) -> bool {
    closes.len() >= 5 && closes[closes.len() - 1] < closes[closes.len() - 5..].iter().sum::<f64>() / 5.0
}

/// numpy-style rounding to two decimals (ties to even on the scaled value)
pub fn round2(x: f64) -> f64 {
    (x * 100.0).round_ties_even() / 100.0
}

/// upper and lower price limit of a stock for the day
pub fn limits(code: &str, prev: f64) -> (f64, f64) {
    let lim = if code.starts_with("30") { 0.2 } else { 0.1 };
    (round2(prev * (1.0 + lim) + 1e-6), round2(prev * (1.0 - lim) + 1e-6))
}
