//! After-close job of the stock-basket account: append the day's bars to the panel, refit when a new half-year starts,
//! write the list for the next session. Started by the daemon a few times every evening and morning; it exits at once
//! when the list is already current.
//!
//!   if-follow nightly                 normal run
//!   if-follow nightly --force         rebuild the list even if it exists
//!   if-follow nightly --stored        build the list from the last day already in the database, fetch nothing
//!   if-follow nightly --asof DATE     print the list from data up to DATE, write nothing
//!   if-follow nightly --refit-check   refit the stored half-year model with this code and print both, write nothing
use crate::bot;
use crate::clock::{self, Bj};
use crate::conf::{self, R};
use crate::net;
use crate::panel::{self, jlog, ListRow};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

fn next_weekday(d: &str) -> String {
    let mut x = clock::parse_date(d).unwrap_or(0) + 1;
    while clock::weekday_of(x) >= 5 {
        x += 1;
    }
    clock::fmt_date(x) // exchange holidays are not known here; only the half-year of this date is used
}

pub struct Snap {
    pub name: String,
    pub open: f64,
    pub prev: f64,
    pub px: f64,
    pub vol: f64,
    pub amount: f64,
    pub day: String,
}

/// Sina quote snapshot, a dozen requests for the whole market. After the close it holds the day's open, official previous close
/// (already adjusted on ex-dividend days), close, volume and turnover. Codes without an answer are absent.
pub fn snapshot(agent: &ureq::Agent, codes: &[String]) -> HashMap<String, Snap> {
    let mut out = HashMap::new();
    for part in codes.chunks(400) {
        let m: HashMap<String, &String> = part.iter().map(|c| (net::sym(c), c)).collect();
        let list: Vec<String> = part.iter().map(|c| net::sym(c)).collect();
        let Some(b) = net::get_retry(agent, &format!("https://hq.sinajs.cn/list={}", list.join(",")), 4) else { continue };
        for (k, v) in net::parse_hq(&net::gbk(&b)) {
            let f: Vec<&str> = v.split(',').collect();
            let Some(code) = m.get(&k) else { continue };
            if f.len() <= 31 {
                continue;
            }
            let p = |i: usize| f[i].trim().parse::<f64>();
            if let (Ok(open), Ok(prev), Ok(px), Ok(vol), Ok(amount)) = (p(1), p(2), p(3), p(8), p(9)) {
                out.insert((*code).clone(), Snap { name: f[0].to_string(), open, prev, px, vol, amount, day: f[30].to_string() });
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    out
}

fn clean_name(x: &str) -> String {
    let x: String = x.chars().filter(|c| *c != ' ').collect();
    for p in ["XD", "XR", "DR"] {
        if let Some(rest) = x.strip_prefix(p) {
            return rest.to_string();
        }
    }
    x
}

fn is_st(name: &str) -> bool {
    name.contains("ST") || name.contains('退')
}

/// latest trading day whose close is final, from the quote of the CSI 500 index; None while a session is running
fn complete_date(agent: &ureq::Agent) -> R<Option<String>> {
    let q = snapshot(agent, &["000905.SH".to_string()]);
    let x = q.get("000905.SH").ok_or("index quote unavailable")?;
    let now = Bj::now();
    if x.day == now.date() && now.hm().as_str() < "15:30" {
        return Ok(None);
    }
    Ok(Some(x.day.clone()))
}

/// trading days the daemon recorded strictly between a and b
fn seen_days(a: &str, b: &str) -> Vec<String> {
    let f = || -> R<Vec<String>> {
        let s = bot::open_db(&conf::live_db())?;
        let mut st = s.prepare("select date from nav where date>? and date<? order by date")?;
        let v = st.query_map(params![a, b], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(v)
    };
    f().unwrap_or_default()
}

fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

const EM_REPORT: &str = "https://datacenter-web.eastmoney.com/api/data/v1/get?reportName=RPT_VALUEANALYSIS_DET&columns=SECUCODE,TRADE_DATE,CLOSE_PRICE,CHANGE_RATE&source=WEB&client=WEB&sortTypes=1";

/// one page (500 rows) of the Eastmoney data-centre valuation report: every A share of one day with its close and its change
/// against the official previous close. (rows, pages); None when the host does not answer
fn em_page(agent: &ureq::Agent, filt: &str, page: usize, sort: &str) -> Option<(Vec<Value>, usize)> {
    let u = format!("{EM_REPORT}&sortColumns={sort}&pageSize=500&pageNumber={page}&filter={}", quote(filt));
    for wait in [0u64, 3, 8] {
        std::thread::sleep(Duration::from_secs(wait));
        let Some(b) = net::get_retry(agent, &u, 2) else { continue };
        let Ok(j) = serde_json::from_slice::<Value>(&b) else { continue };
        match j.get("result") {
            Some(r) if !r.is_null() => {
                let rows = r.get("data").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                let pages = r.get("pages").and_then(|x| x.as_u64()).unwrap_or(1) as usize;
                return Some((rows, pages));
            }
            _ => {
                if j.get("code").and_then(|x| x.as_i64()) == Some(9201) {
                    return Some((Vec::new(), 0)); // "no data"
                }
            }
        }
    }
    None
}

/// trading days after `after` (and before `before`) that the report holds, oldest first; None when the host does not answer
pub fn report_days(agent: &ureq::Agent, after: &str, before: Option<&str>) -> Option<Vec<String>> {
    let (rows, _) = em_page(agent, &format!("(SECUCODE in (\"000001.SZ\",\"600000.SH\",\"600519.SH\",\"000858.SZ\"))(TRADE_DATE>'{after}')"), 1, "TRADE_DATE")?;
    let mut d: Vec<String> = rows.iter().filter_map(|r| r.get("TRADE_DATE")?.as_str()?.get(..10).map(String::from)).filter(|d| before.map_or(true, |b| d.as_str() < b)).collect();
    d.sort();
    d.dedup();
    d.truncate(30);
    Some(d)
}

/// Missed days from the valuation report, about 12 requests a day. Such a row has the close, the official previous close and the
/// adjusted close; turnover and open stay empty (the features take medians over the days that have them; the open falls back to
/// the previous close). A suspended stock is listed with an empty change and is left out. Stops at the first day that is not
/// complete, because the adjusted prices are chained day by day. Returns the days written.
pub fn update_from_report(c: &mut Connection, agent: &ureq::Agent, days: &[String]) -> R<Vec<String>> {
    let mut adj: HashMap<String, f64> = {
        let mut st = c.prepare("select code,last_adj from stock where active=1 and last_adj is not null")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        v
    };
    let st_codes = st_codes(c)?;
    let mut done: Vec<(String, usize)> = Vec::new();
    for d in days {
        let mut got: Vec<(String, f64, f64)> = Vec::new();
        let (mut page, mut pages) = (1usize, 1usize);
        let mut complete = true;
        while page <= pages {
            let Some((rows, pg)) = em_page(agent, &format!("(TRADE_DATE='{d}')"), page, "SECUCODE") else {
                complete = false;
                break;
            };
            pages = pg;
            for r in &rows {
                if let (Some(code), Some(cl), Some(ch)) = (r.get("SECUCODE").and_then(|x| x.as_str()), r.get("CLOSE_PRICE").and_then(|x| x.as_f64()), r.get("CHANGE_RATE").and_then(|x| x.as_f64())) {
                    if cl != 0.0 {
                        got.push((code.to_string(), cl, ch / 100.0));
                    }
                }
            }
            page += 1;
            std::thread::sleep(Duration::from_secs(1));
        }
        let mut rows: Vec<(String, f64, f64, f64)> = Vec::new();
        for (code, cl, ch) in got {
            let Some(a) = adj.get(&code) else { continue };
            if cl <= 0.0 || ch <= -0.5 {
                continue;
            }
            rows.push((code, cl, crate::engine::round2(cl / (1.0 + ch)), a * (1.0 + ch)));
        }
        if !complete || rows.len() <= 3000 {
            jlog(c, "warn", &format!("{d}: report incomplete ({} usable rows), day not written", rows.len()));
            break;
        }
        let tx = c.transaction()?;
        {
            let mut ins = tx.prepare("insert or ignore into daily values(?,?,?,?,?,?,?,?)")?;
            let mut flag = tx.prepare("insert or ignore into st_flag values(?,?)")?;
            let mut upd = tx.prepare("update stock set last_date=?, last_adj=? where code=?")?;
            for (code, cl, pc, ac) in &rows {
                ins.execute(params![d, code, cl, pc, Option::<f64>::None, ac, Option::<f64>::None, "e"])?;
                upd.execute(params![d, ac, code])?;
            }
            for x in &st_codes {
                flag.execute(params![d, x])?;
            }
        }
        tx.commit()?;
        for (code, _, _, ac) in &rows {
            adj.insert(code.clone(), *ac);
        }
        done.push((d.clone(), rows.len()));
    }
    if !done.is_empty() {
        jlog(c, "data", &format!("filled from the valuation report {done:?}"));
    }
    Ok(done.into_iter().map(|x| x.0).collect())
}

fn st_codes(c: &Connection) -> R<Vec<String>> {
    let mut st = c.prepare("select code from stock where st=1")?;
    let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(v)
}

fn max_date(c: &Connection) -> R<String> {
    Ok(panel::last_date(c)?.ok_or("the daily table is empty: load the seed first")?)
}

/// day D from the quote snapshot. Trading days between the last stored day and D (seed older than the first night, or a night
/// without a run) are filled from the valuation report first: a dozen requests a day instead of one per stock.
fn update_daily(c: &mut Connection, agent: &ureq::Agent, last: &str, day: &str) -> R<()> {
    let codes: Vec<String> = {
        let mut st = c.prepare("select code from stock where active=1 order by code")?;
        let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        v
    };
    let gap = report_days(agent, last, Some(day));
    let seen = seen_days(last, day);
    let mut last = last.to_string();
    if let Some(g) = gap.as_ref().filter(|g| !g.is_empty()) {
        jlog(c, "warn", &format!("days {g:?} are missing, filling from the valuation report"));
        update_from_report(c, agent, g)?;
        last = max_date(c)?;
    }
    let unfilled = match &gap {
        None => !seen.is_empty(),
        Some(g) => g.last().map_or(false, |x| last.as_str() < x.as_str()),
    };
    if unfilled {
        jlog(c, "warn", &format!("days between {last} and {day} could not be filled; their returns are missing from the adjusted prices and the list will differ until they are (if-follow catchup-panel)"));
    }
    let adj: HashMap<String, f64> = {
        let mut st = c.prepare("select code,last_adj from stock where last_adj is not null")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        v
    };
    let q = snapshot(agent, &codes);
    if q.len() + 30 < codes.len() {
        return Err(format!("snapshot has {} of {} codes, nothing written", q.len(), codes.len()).into());
    }
    let stamp = Bj::now().stamp();
    let tx = c.transaction()?;
    let mut nrows = 0usize;
    {
        let mut nm = tx.prepare("update stock set name=?, st=?, updated=? where code=?")?;
        for (code, x) in &q {
            if !x.name.is_empty() {
                nm.execute(params![clean_name(&x.name), is_st(&x.name) as i64, stamp, code])?;
            }
        }
    }
    let rows: Vec<(&String, &Snap, f64)> = q.iter().filter_map(|(code, x)| adj.get(code).map(|a| (code, x, *a))).filter(|(_, x, _)| x.day == day && x.open > 0.0 && x.px > 0.0 && x.prev > 0.0 && x.vol > 0.0).collect();
    if rows.len() <= 1000 {
        return Err(format!("{day}: only {} stocks traded in the snapshot, nothing written", rows.len()).into());
    }
    let st: Vec<String> = {
        let mut s = tx.prepare("select code from stock where st=1")?;
        let v = s.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        v
    };
    {
        let mut ins = tx.prepare("insert or ignore into daily values(?,?,?,?,?,?,?,?)")?;
        let mut upd = tx.prepare("update stock set last_date=?, last_adj=? where code=?")?;
        let mut flag = tx.prepare("insert or ignore into st_flag values(?,?)")?;
        for (code, x, a) in &rows {
            let ac = a * x.px / x.prev;
            ins.execute(params![day, code, x.px, x.prev, x.amount, ac, a * x.open / x.prev, "s"])?;
            upd.execute(params![day, ac, code])?;
            nrows += 1;
        }
        for x in &st {
            flag.execute(params![day, x])?;
        }
    }
    tx.commit()?;
    jlog(c, "data", &format!("{day}: {nrows} rows from the quote snapshot ({} quotes, {} ST)", q.len(), st.len()));
    Ok(())
}

/// copy of the list for the daemon and the page
fn to_live(rows: &[ListRow], day: &str, meta: Value) -> R<()> {
    let mut s = bot::open_db(&conf::live_db())?;
    let tx = s.transaction()?;
    tx.execute("delete from combo_list where data_date=?", [day])?;
    {
        let mut ins = tx.prepare("insert into combo_list values(?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
        for r in rows {
            ins.execute(params![day, r.ord, r.code, r.name, r.tail_prob, r.score_rank, r.close, r.limit_up, r.ret20, r.vol, r.beta, r.turnover20, r.role])?;
        }
    }
    let old = clock::fmt_date(clock::parse_date(day).unwrap_or(0) - 400);
    tx.execute("delete from combo_list where data_date < ?", [old])?;
    tx.execute("insert or replace into kv values(?,?)", params!["combo_list_meta", meta.to_string()])?;
    let top: Vec<&str> = rows.iter().take(panel::K).map(|r| &r.code[..r.code.len().min(6)]).collect();
    tx.execute("insert into events values(?,?,?)", params![Bj::now().stamp(), "nightly", format!("list from data to {day}: {} | model {}", top.join(" "), meta.get("model").and_then(|x| x.as_str()).unwrap_or(""))])?;
    tx.commit()?;
    Ok(())
}

fn show(rows: &[ListRow], n: usize) {
    for r in rows.iter().take(n) {
        println!(
            "{:>3} {} {:<8} p={:6.3}% score_rank={:<3} close={:<8.2} up={:<8.2} ret20={:7.2}% turnover20={:6.2}yi {}",
            r.ord,
            r.code,
            r.name,
            r.tail_prob * 100.0,
            r.score_rank,
            r.close,
            r.limit_up,
            r.ret20 * 100.0,
            r.turnover20 / 1e8,
            r.role
        );
    }
}

fn names(c: &Connection) -> R<HashMap<String, String>> {
    let mut st = c.prepare("select code,name from stock")?;
    let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))?.collect::<Result<_, _>>()?;
    Ok(v)
}

fn mstr<'a>(m: &'a Value, k: &str) -> &'a str {
    m.get(k).and_then(|x| x.as_str()).unwrap_or("")
}

fn main(args: &[String]) -> R<()> {
    let mut c = panel::connect(&conf::panel_db())?;
    let has = |f: &str| args.iter().any(|a| a == f);
    if let Some(p) = args.iter().position(|a| a == "--asof") {
        let d = args.get(p + 1).ok_or("--asof needs a date")?;
        let b = panel::load(&c, Some(135), Some(d))?;
        let day = b.dates[b.t - 1].clone();
        let nd = next_weekday(&day);
        let m = panel::get_model(&c, &panel::half_of(&nd))?.ok_or("no model for that half-year")?;
        let (rows, ne) = panel::make_list(&b, b.t, &nd, &m, &names(&c)?)?;
        println!("data to {day} model {} eligible {ne}", mstr(&m, "refit"));
        show(&rows, 50);
        return Ok(());
    }
    if has("--refit-check") {
        let h: String = c.query_row("select max(half) from model", [], |r| r.get::<_, Option<String>>(0))?.ok_or("no stored model")?;
        let old = panel::get_model(&c, &h)?.ok_or("no stored model")?;
        let b = panel::load(&c, None, None)?;
        let m = panel::fit(&b, &h)?;
        println!("half {h} rows {} stored {} refit {} {}", m["train_rows"], old["train_rows"], mstr(&m, "refit"), mstr(&old, "refit"));
        let g = |m: &Value, a: &str, k: &str| m.get(a).and_then(|x| x.get(k)).and_then(|x| x.as_f64()).unwrap_or(f64::NAN);
        for k in &panel::FN[..4] {
            println!("score4 {k} {:.6} {:.6}", g(&m, "score4", k), g(&old, "score4", k));
        }
        for k in &panel::FN {
            println!("tail   {k} {:.5} {:.5}", g(&m, "tail", k), g(&old, "tail", k));
        }
        println!("intercept {:.5} {:.5}", m["tail_intercept"].as_f64().unwrap_or(f64::NAN), old["tail_intercept"].as_f64().unwrap_or(f64::NAN));
        let nd = next_weekday(&b.dates[b.t - 1]);
        let nm = names(&c)?;
        let (a, _) = panel::make_list(&b, b.t, &nd, &m, &nm)?;
        let (o, _) = panel::make_list(&b, b.t, &nd, &old, &nm)?;
        println!("list with this refit : {:?}", a.iter().take(10).map(|r| &r.code[..6]).collect::<Vec<_>>());
        println!("list with stored model: {:?}", o.iter().take(10).map(|r| &r.code[..6]).collect::<Vec<_>>());
        return Ok(());
    }
    let mut last = max_date(&c)?;
    if !has("--stored") {
        let agent = net::agent();
        let have: Option<String> = c.query_row("select max(data_date) from combo_list", [], |r| r.get(0))?;
        let Some(day) = complete_date(&agent)? else {
            println!("{} session not closed yet", Bj::now().stamp());
            return Ok(());
        };
        if !has("--force") && have.as_deref().map_or(false, |h| h >= day.as_str()) {
            println!("{} list is current {}", Bj::now().stamp(), have.unwrap_or_default());
            return Ok(());
        }
        if day > last {
            update_daily(&mut c, &agent, &last, &day)?;
            last = max_date(&c)?;
        }
        if last < day {
            return Err(format!("daily data ends {last}, expected {day}").into());
        }
    }
    let nd = next_weekday(&last);
    let half = panel::half_of(&nd);
    let m = match panel::get_model(&c, &half)? {
        Some(m) => m,
        None => {
            jlog(&c, "refit", &format!("new half-year {half}, fitting on all history"));
            let m = {
                let full = panel::load(&c, None, None)?;
                panel::fit(&full, &half)?
            };
            panel::put_model(&c, &m, &half)?;
            jlog(&c, "refit", &format!("{half}: rows {}, score4 {}", m["train_rows"], m["score4"]));
            m
        }
    };
    let b = panel::load(&c, Some(135), None)?;
    let (rows, ne) = panel::make_list(&b, b.t, &nd, &m, &names(&c)?)?;
    {
        let tx = c.transaction()?;
        tx.execute("delete from combo_list where data_date=?", [&last])?;
        {
            let mut ins = tx.prepare("insert into combo_list values(?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
            for r in &rows {
                ins.execute(params![last, r.ord, r.code, r.name, r.tail_prob, r.score_rank, r.close, r.limit_up, r.ret20, r.vol, r.beta, r.turnover20, r.role])?;
            }
        }
        tx.commit()?;
    }
    to_live(&rows, &last, json!({"data_date": last, "model": mstr(&m, "refit"), "half": half, "eligible": ne, "made": Bj::now().stamp()}))?;
    let top: Vec<&str> = rows.iter().take(panel::K).map(|r| &r.code[..r.code.len().min(6)]).collect();
    jlog(&c, "list", &format!("data to {last}, model {}, eligible {ne}: {}", mstr(&m, "refit"), top.join(" ")));
    show(&rows, 20);
    Ok(())
}

/// the `nightly` command
pub fn run(args: &[String]) -> i32 {
    match main(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{} nightly failed: {e}", Bj::now().stamp());
            if let Ok(s) = bot::open_db(&conf::live_db()) {
                let m: String = e.to_string().chars().take(200).collect();
                let _ = s.execute("insert into events values(?,?,?)", params![Bj::now().stamp(), "warn", format!("nightly failed: {m}")]);
            }
            1
        }
    }
}

/// the `catchup-panel` command: fill the trading days between the end of the panel and the latest day of the valuation report
pub fn catchup(args: &[String]) -> i32 {
    let f = || -> R<i32> {
        let mut c = panel::connect(&conf::panel_db())?;
        let last = max_date(&c)?;
        let now = Bj::now();
        let today = now.date();
        let agent = net::agent();
        let before = if now.hm().as_str() >= "15:30" { None } else { Some(today.as_str()) };
        let Some(days) = report_days(&agent, &last, before) else {
            println!("the report host does not answer from this address; the panel stays at {last}");
            return Ok(1);
        };
        println!("panel ends {last} | days to fill: {}", if days.is_empty() { "none".to_string() } else { days.join(" ") });
        if days.is_empty() || args.iter().any(|a| a == "--check") {
            return Ok(0);
        }
        let done = update_from_report(&mut c, &agent, &days)?;
        println!("written: {} | panel now ends {}", if done.is_empty() { "none".to_string() } else { done.join(" ") }, max_date(&c)?);
        if done.len() < days.len() {
            println!("not every day could be written; run it again later");
            return Ok(1);
        }
        Ok(0)
    };
    match f() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("catchup-panel failed: {e}");
            1
        }
    }
}
