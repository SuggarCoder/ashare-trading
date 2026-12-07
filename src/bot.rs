//! Paper-trading daemon for spec/live_spec.json: polls Sina quotes, builds 5-minute bars, simulates fills, writes the status page.
//! All times are Beijing time whatever the server's time zone is.
//!
//! Two accounts follow the same signal, level gate and exit day:
//!   main    : stock basket (spec/combo_spec.json): the first 20 buyable names of the nightly list, equal weight, 0.15% per side
//!   control : 510500, 0.05% per side
//! The nightly list is made by the `nightly` command, which this daemon starts as a child process after the close; the daemon only
//! reads the copy of the list in its own database. Every basket step is wrapped so that a fault there cannot disturb the 510500 account.
use crate::clock::{self, Bj};
use crate::conf::{self, R};
use crate::engine;
use crate::net::{Feed, Quote, StockQuote};
use crate::page;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub const START_CASH: f64 = 200000.0;
pub const SIDE_COST: f64 = 0.0005; // half of the 0.10% round trip in the backtest
pub const LOT: f64 = 100.0;
pub const POLL: u64 = 3;
pub const STALE: i64 = 90; // seconds; older quotes count as a data fault
pub const CK: usize = 20; // names in the basket
pub const CFEE: f64 = 0.0015; // per side for stocks, 0.30% round trip as in the backtest
/// Beijing time windows in which the nightly job is started once
const NIGHT: [(&str, &str); 5] = [("16:35", "17:00"), ("19:05", "19:30"), ("21:35", "22:00"), ("07:35", "08:00"), ("08:50", "09:10")];

pub const SCHEMA: &str = "
create table if not exists bars(date text, hm text, contract text, c real, oi real, etf real, idx real, qt text, n int, z30 real, oi30 real, primary key(date,hm));
create table if not exists days(date text primary key, contract text, v2 real, o2 real, src text);
create table if not exists signals(date text primary key, hm text, z30 real, oi30 real, level real, tag text, action text, etf real);
create table if not exists trades(id integer primary key, date text, time text, side text, price real, shares int, fee real, cash real, note text);
create table if not exists nav(date text primary key, close real, shares int, cash real, nav real, note text);
create table if not exists kv(k text primary key, v text);
create table if not exists events(ts text, kind text, msg text);
create table if not exists strength(date text primary key, s real, src text);
create table if not exists combo_list(data_date text, ord int, code text, name text, tail_prob real, score_rank int, close real, limit_up real, ret20 real, vol real, beta real, turnover20 real, role text, primary key(data_date, ord));
create table if not exists combo_trades(id integer primary key, date text, time text, side text, code text, name text, price real, shares int, fee real, cash real, note text);
create table if not exists combo_nav(date text primary key, cash real, mv real, nav real, note text);
";

pub fn open_db(path: &Path) -> R<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let c = Connection::open(path)?;
    c.busy_timeout(Duration::from_secs(30))?;
    let _: String = c.query_row("pragma journal_mode=wal", [], |r| r.get(0))?;
    c.execute_batch("pragma synchronous=normal;")?;
    c.execute_batch(SCHEMA)?;
    Ok(c)
}

/// value of a key; Null when it is absent
pub fn kv(c: &Connection, k: &str) -> R<Value> {
    let r: Option<String> = c.query_row("select v from kv where k=?", [k], |r| r.get(0)).optional()?;
    Ok(match r {
        Some(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
        None => Value::Null,
    })
}

pub fn setkv(c: &Connection, k: &str, v: Value) -> R<()> {
    c.execute("insert or replace into kv values(?,?)", params![k, v.to_string()])?;
    Ok(())
}

/// [[date, close], ...] stored under a key
pub fn kv_pairs(c: &Connection, k: &str) -> R<Vec<(String, f64)>> {
    let v = kv(c, k)?;
    Ok(v.as_array().map(|a| a.iter().filter_map(|x| Some((x.get(0)?.as_str()?.to_string(), x.get(1)?.as_f64()?))).collect()).unwrap_or_default())
}

fn pairs_json(p: &[(String, f64)]) -> Value {
    Value::Array(p.iter().map(|(d, x)| json!([d, x])).collect())
}

fn tail<T: Clone>(v: &[T], n: usize) -> Vec<T> {
    v[v.len().saturating_sub(n)..].to_vec()
}

pub struct Bot {
    pub c: Connection,
    pub feed: Box<dyn Feed>,
    pub web: PathBuf,
    pub quiet: bool,
    pub snaps: Vec<Quote>,
    pub day: Option<String>,
    skipped: HashSet<String>,
    pub contract: String,
    pub sc: Option<(f64, f64)>,
    pub tau: f64,
    pub level: Option<f64>,
    pub tag: Option<String>,
    pub level_date: Option<String>,
    pub fault: Option<String>,
    night: Option<Child>,
    slots: Vec<String>,
    /// second of the day of the last basket-sale attempt; -1 = none today
    sell_try: i64,
}

impl Bot {
    pub fn open(db: &Path, web: &Path, feed: Box<dyn Feed>, quiet: bool) -> R<Bot> {
        let c = open_db(db)?;
        if kv(&c, "cash")?.is_null() {
            setkv(&c, "cash", json!(START_CASH))?;
            setkv(&c, "shares", json!(0))?;
            setkv(&c, "started", json!(Bj::now().stamp()))?;
        }
        if kv(&c, "combo_cash")?.is_null() {
            setkv(&c, "combo_cash", json!(START_CASH))?;
            setkv(&c, "combo_pos", json!({}))?;
        }
        Ok(Bot {
            c,
            feed,
            web: web.to_path_buf(),
            quiet,
            snaps: Vec::new(),
            day: None,
            skipped: HashSet::new(),
            contract: String::new(),
            sc: None,
            tau: engine::TAU30,
            level: None,
            tag: None,
            level_date: None,
            fault: None,
            night: None,
            slots: engine::slots(),
            sell_try: -1,
        })
    }

    pub fn log(&self, kind: &str, msg: &str) {
        let t = Bj::now().stamp();
        if !self.quiet {
            conf::say(&format!("{t} {kind} {msg}"));
        }
        let _ = self.c.execute("insert into events values(?,?,?)", params![t, kind, msg]);
    }

    fn kv(&self, k: &str) -> R<Value> {
        kv(&self.c, k)
    }

    fn set(&self, k: &str, v: Value) -> R<()> {
        setkv(&self.c, k, v)
    }

    fn today(&self) -> String {
        self.day.clone().unwrap_or_default()
    }

    fn page(&self) {
        if let Err(e) = page::write(&self.c, &self.web) {
            if !self.quiet {
                conf::say(&format!("{} warn page not written: {e}", Bj::now().stamp()));
            }
        }
    }

    /// a basket step: an error is logged and goes no further
    fn safe<T>(&mut self, name: &str, f: impl FnOnce(&mut Bot) -> R<T>) -> Option<T> {
        match f(self) {
            Ok(v) => Some(v),
            Err(e) => {
                let m: String = e.to_string().chars().take(300).collect();
                self.log("error", &format!("{name}: {m}"));
                None
            }
        }
    }

    // ---- daily context
    pub fn open_day(&mut self, d: &str) -> R<()> {
        self.day = Some(d.to_string());
        self.snaps.clear();
        self.skipped.clear();
        self.sell_try = -1;
        self.contract = engine::front_contract(d);
        let rows: Vec<(f64, f64)> = {
            let mut st = self.c.prepare("select v2,o2 from days where date<? order by date")?;
            let x = st.query_map([d], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            x
        };
        self.sc = engine::scales(&rows);
        self.tau = self.year_tau(d)?;
        let fetched: R<Vec<(String, f64)>> = self.feed.daily("sh000905", 1100).and_then(|all| {
            let cl: Vec<(String, f64)> = all.into_iter().filter(|x| x.0.as_str() < d).collect();
            if cl.is_empty() {
                Err("no earlier closes in the answer".into())
            } else {
                Ok(cl)
            }
        });
        match fetched {
            Ok(cl) => {
                let q = engine::level(&cl.iter().map(|x| x.1).collect::<Vec<_>>());
                self.level = q;
                self.tag = q.map(|x| engine::level_tag(x).to_string());
                self.level_date = cl.last().map(|x| x.0.clone());
                self.set("idx_closes", pairs_json(&tail(&cl, 1100)))?;
            }
            Err(e) => {
                // own record of index closes: the history kept from earlier fetches plus the closes this daemon saw itself
                let cl: Vec<(String, f64)> = kv_pairs(&self.c, "idx_closes")?.into_iter().filter(|x| x.0.as_str() < d).collect();
                let q = if cl.is_empty() { None } else { engine::level(&cl.iter().map(|x| x.1).collect::<Vec<_>>()) };
                if let Some(q) = q {
                    self.level = Some(q);
                    self.tag = Some(engine::level_tag(q).to_string());
                    self.level_date = cl.last().map(|x| x.0.clone());
                    self.log("warn", &format!("level fetch failed ({e}), computed from stored closes to {}", self.level_date.clone().unwrap_or_default()));
                } else {
                    self.level = self.kv("last_level")?.as_f64();
                    self.tag = self.level.map(|x| engine::level_tag(x).to_string());
                    self.level_date = self.kv("last_level_date")?.as_str().map(String::from);
                    self.log("warn", &format!("level fetch failed, using stored value: {e}"));
                }
            }
        }
        self.set("last_level", json!(self.level))?;
        self.set("last_level_date", json!(self.level_date))?;
        let scales = self.sc.map(|s| json!([s.0, s.1])).unwrap_or(Value::Null);
        self.set("today", json!({"date": d, "contract": self.contract, "level": self.level, "tag": self.tag, "level_date": self.level_date, "scales": scales, "tau": self.tau}))?;
        self.log(
            "day",
            &format!(
                "{d} contract {} level {} {} scales {} prior days {} threshold {:.3}",
                self.contract,
                self.level.map(|x| format!("{x}")).unwrap_or_else(|| "None".into()),
                self.tag.clone().unwrap_or_else(|| "None".into()),
                self.sc.map(|s| format!("({}, {})", s.0, s.1)).unwrap_or_else(|| "None".into()),
                rows.len(),
                self.tau
            ),
        );
        self.safe("combo_open_day", |s| s.combo_open_day());
        Ok(())
    }

    /// signal threshold of the year of d: fixed on the year's first session from the sessions before 1 January, then read back
    fn year_tau(&mut self, d: &str) -> R<f64> {
        let year = &d[..4];
        let k = format!("tau30_{year}");
        if let Some(t) = self.kv(&k)?.as_f64() {
            return Ok(t);
        }
        let x: Vec<f64> = {
            let mut st = self.c.prepare("select s from strength where date<? order by date")?;
            let v = st.query_map([format!("{year}-01-01")], |r| r.get(0))?.collect::<Result<_, _>>()?;
            v
        };
        match engine::rolling_tau(&x) {
            None => {
                self.log("warn", &format!("threshold for {year}: only {} earlier sessions on record, the fixed {} is used and NOT stored", x.len(), engine::TAU30));
                Ok(engine::TAU30)
            }
            Some(t) => {
                self.set(&k, json!(t))?;
                self.log("threshold", &format!("{year}: {t:.3} = the value reached on {:.0}% of the previous {} sessions", engine::TAU_SHARE * 100.0, x.len().min(engine::TAU_N)));
                Ok(t)
            }
        }
    }

    fn today_rows(&self) -> R<Vec<engine::Bar>> {
        let mut st = self.c.prepare("select hm,c,oi from bars where date=? order by hm")?;
        let v = st.query_map([self.today()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        Ok(v)
    }

    // ---- bars
    /// close of the slot = last snapshot stamped at or before the boundary
    pub fn close_bar(&mut self, hm: &str) -> R<()> {
        let day = self.today();
        if self.c.query_row("select 1 from bars where date=? and hm=?", params![day, hm], |_| Ok(())).optional()?.is_some() {
            return Ok(());
        }
        if self.skipped.contains(hm) {
            return Ok(());
        }
        let b = format!("{hm}:00");
        let upto: Vec<&Quote> = self.snaps.iter().filter(|q| q.qt <= b).collect();
        let Some(q) = upto.last().map(|q| (*q).clone()) else {
            self.skipped.insert(hm.to_string());
            self.log("fault", &format!("{hm} no snapshot, bar skipped"));
            return Ok(());
        };
        let n = upto.len() as i64;
        let age = clock::hms_secs(&b).unwrap_or(0) - clock::hms_secs(&q.qt).unwrap_or(0);
        if age > STALE {
            self.skipped.insert(hm.to_string());
            self.log("fault", &format!("{hm} stale quote {}, bar skipped", q.qt));
            return Ok(());
        }
        self.c.execute(
            "insert into bars(date,hm,contract,c,oi,etf,idx,qt,n) values(?,?,?,?,?,?,?,?,?)",
            params![day, hm, self.contract, q.c, q.oi, q.etf, q.idx, q.qt, n],
        )?;
        let mut keep = vec![q.clone()];
        keep.extend(self.snaps.iter().filter(|y| y.qt > b).cloned());
        self.snaps = keep;
        self.fill_buy(hm, &q)?;
        self.safe("combo_buy", |s| s.combo_buy(hm));
        self.evaluate(hm, &q)?;
        if hm == "15:00" {
            self.safe("combo_sell_close", |s| s.combo_sell_close());
        }
        self.page();
        Ok(())
    }

    fn evaluate(&mut self, hm: &str, q: &Quote) -> R<()> {
        let Some((sig, soi)) = self.sc else { return Ok(()) };
        if !engine::in_window(hm) {
            return Ok(());
        }
        let day = self.today();
        let rets = engine::returns(&self.today_rows()?, q.pc, q.poi);
        let Some((z, o)) = engine::z30(&rets, hm, sig, soi) else { return Ok(()) };
        self.c.execute("update bars set z30=?,oi30=? where date=? and hm=?", params![z, o, day, hm])?;
        if !engine::fires(z, o, self.tau) || self.c.query_row("select 1 from signals where date=?", [&day], |_| Ok(())).optional()?.is_some() {
            return Ok(());
        }
        let shares = self.kv("shares")?.as_i64().unwrap_or(0);
        let pend = !self.kv("pending_buy")?.is_null();
        let act = match self.tag.as_deref() {
            None => "无位置数据，不开仓".to_string(),
            Some("high") => "高位，不开仓".to_string(),
            _ if shares > 0 || pend => "已持仓，不加仓".to_string(),
            _ => {
                let i = engine::slot_index(hm).ok_or("bar outside the session")?;
                let nxt = self.slots.get(i + 1).ok_or("no later bar")?.clone();
                self.set("pending_buy", json!({"date": day, "at": nxt}))?;
                self.set("combo_pending_buy", json!({"date": day, "at": nxt}))?;
                format!("{nxt} 买入")
            }
        };
        self.c.execute("insert into signals values(?,?,?,?,?,?,?,?)", params![day, hm, z, o, self.level, self.tag, act, q.etf])?;
        self.log(
            "signal",
            &format!("{day} {hm} z30={z:.2} oi30={o:.2} level={} {} -> {act}", self.level.map(|x| x.to_string()).unwrap_or_else(|| "None".into()), self.tag.clone().unwrap_or_else(|| "None".into())),
        );
        Ok(())
    }

    fn pending_matches(&self, key: &str, hm: &str) -> R<bool> {
        let p = self.kv(key)?;
        Ok(p.get("date").and_then(|x| x.as_str()) == self.day.as_deref() && p.get("at").and_then(|x| x.as_str()) == Some(hm))
    }

    fn fill_buy(&mut self, hm: &str, q: &Quote) -> R<()> {
        if !self.pending_matches("pending_buy", hm)? {
            return Ok(());
        }
        self.set("pending_buy", Value::Null)?;
        let mut cash = self.kv("cash")?.as_f64().ok_or("cash is not on record")?;
        let px = q.etf;
        if !(px > 0.0) {
            self.log("warn", "buy skipped, no price");
            return Ok(());
        }
        let n = (cash / (px * (1.0 + SIDE_COST)) / LOT).floor() * LOT;
        if n <= 0.0 {
            self.log("warn", "buy skipped, no cash");
            return Ok(());
        }
        let fee = n * px * SIDE_COST;
        cash -= n * px + fee;
        let day = self.today();
        self.set("cash", json!(cash))?;
        self.set("shares", json!(n as i64))?;
        self.set("entry", json!({"date": day, "price": px}))?;
        self.c.execute(
            "insert into trades(date,time,side,price,shares,fee,cash,note) values(?,?,?,?,?,?,?,?)",
            params![day, hm, "buy", px, n as i64, fee, cash, format!("quote {}", q.eqt)],
        )?;
        self.log("trade", &format!("buy {} 510500 at {px}", n as i64));
        Ok(())
    }

    /// the sell belongs to the open after the close that set it, never the same day's open
    pub fn fill_sell(&mut self, q: &Quote) -> R<()> {
        let day = self.today();
        let ps = self.kv("pending_sell")?;
        let Some(ps) = ps.as_str() else { return Ok(()) };
        if ps >= day.as_str() || q.eday != day || q.eopen <= 0.0 {
            return Ok(());
        }
        let n = self.kv("shares")?.as_i64().unwrap_or(0);
        self.set("pending_sell", Value::Null)?;
        if n <= 0 {
            return Ok(());
        }
        let px = q.eopen;
        let fee = n as f64 * px * SIDE_COST;
        let cash = self.kv("cash")?.as_f64().ok_or("cash is not on record")? + n as f64 * px - fee;
        self.set("cash", json!(cash))?;
        self.set("shares", json!(0))?;
        self.set("entry", Value::Null)?;
        self.c.execute(
            "insert into trades(date,time,side,price,shares,fee,cash,note) values(?,?,?,?,?,?,?,?)",
            params![day, "09:30", "sell", px, n, fee, cash, "open after close below MA5"],
        )?;
        self.log("trade", &format!("sell {n} 510500 at open {px}"));
        self.page();
        Ok(())
    }

    // ---- end of day
    pub fn close_day(&mut self, q: &Quote) -> R<()> {
        let day = self.today();
        if self.kv("closed")?.as_str() == Some(day.as_str()) {
            return Ok(());
        }
        let mut rows = self.today_rows()?;
        let mut src = "quotes";
        match self.feed.history_bars(&self.contract, &day) {
            Ok(Some(h)) if h.len() == 48 => {
                let d = if rows.len() == 48 { Some(h.iter().zip(rows.iter()).map(|(a, b)| (a.1 - b.1).abs()).fold(0.0, f64::max)) } else { None };
                self.log("check", &format!("{day} own bars {}, K-line bars 48, max close diff {}", rows.len(), d.map(|x| format!("{x:.4}")).unwrap_or_else(|| "None".into())));
                rows = h;
                src = "kline";
            }
            Ok(_) => {}
            Err(e) => self.log("warn", &format!("K-line check unavailable: {e}")),
        }
        match engine::day_stats(&rows, q.pc, q.poi) {
            Some(st) => {
                self.c.execute("insert or replace into days values(?,?,?,?,?)", params![day, self.contract, st.0, st.1, src])?;
            }
            None => self.log("warn", &format!("{day} only {} bars, day left out of the 20-day scale", rows.len())),
        }
        let pairs: Vec<(Option<f64>, Option<f64>)> = {
            let mut st = self.c.prepare("select z30,oi30 from bars where date=? and hm>=? and hm<=?")?;
            let v = st.query_map(params![day, engine::WINDOW.0, engine::WINDOW.1], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            v
        };
        match engine::day_strength(&pairs) {
            Some(s) => {
                self.c.execute("insert or replace into strength values(?,?,?)", params![day, s, "live"])?;
            }
            None => self.log("warn", &format!("{day} no complete 30-minute window, day left out of the threshold history")),
        }
        let fetched = match self.feed.daily("sh510500", 12) {
            Ok(x) => x,
            Err(e) => {
                self.log("warn", &format!("ETF daily failed: {e}"));
                kv_pairs(&self.c, "etf_closes")?
            }
        };
        let mut cl: Vec<(String, f64)> = fetched.into_iter().filter(|x| x.0 < day).collect();
        cl.push((day.clone(), q.etf));
        self.set("etf_closes", pairs_json(&tail(&cl, 12)))?;
        let mut ic: Vec<(String, f64)> = kv_pairs(&self.c, "idx_closes")?.into_iter().filter(|x| x.0 < day).collect();
        if !ic.is_empty() && q.idx > 0.0 {
            ic.push((day.clone(), q.idx));
            self.set("idx_closes", pairs_json(&tail(&ic, 1100)))?;
        }
        let closes: Vec<f64> = cl.iter().map(|x| x.1).collect();
        let below = engine::below_ma5(&closes);
        let ma = closes[closes.len().saturating_sub(5)..].iter().sum::<f64>() / 5.0;
        let n = self.kv("shares")?.as_i64().unwrap_or(0);
        let cash = self.kv("cash")?.as_f64().ok_or("cash is not on record")?;
        if n > 0 && below {
            self.set("pending_sell", json!(day))?;
            self.log("exit", &format!("close {} below MA5 {ma:.3}, sell next open", q.etf));
        }
        let nav = cash + n as f64 * q.etf;
        self.c.execute("insert or replace into nav values(?,?,?,?,?,?)", params![day, q.etf, n, cash, nav, format!("MA5 {ma:.3}")])?;
        self.safe("combo_close_day", |s| s.combo_close_day(below));
        self.set("closed", json!(day))?;
        self.set("ma5", json!(ma))?;
        self.page();
        self.log("close", &format!("{day} nav {nav:.2}"));
        Ok(())
    }

    // ---- stock basket (main account)
    /// latest list made from data before today
    fn combo_rows(&self) -> R<(Option<String>, Vec<(i64, String, String)>)> {
        let dd: Option<String> = self.c.query_row("select max(data_date) from combo_list where data_date<?", [self.today()], |r| r.get(0))?;
        let Some(dd) = dd else { return Ok((None, Vec::new())) };
        let mut st = self.c.prepare("select ord,code,name from combo_list where data_date=? order by ord")?;
        let rows = st.query_map([&dd], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default())))?.collect::<Result<_, _>>()?;
        Ok((Some(dd), rows))
    }

    fn combo_open_day(&mut self) -> R<()> {
        let (dd, rows) = self.combo_rows()?;
        let stale = dd != self.level_date;
        self.set("combo_today", json!({"date": self.today(), "list_date": dd, "stale": stale, "n": rows.len()}))?;
        if stale {
            self.log(
                "warn",
                &format!("basket list is from data to {}, last trading day is {}", dd.unwrap_or_else(|| "None".into()), self.level_date.clone().unwrap_or_else(|| "None".into())),
            );
        }
        Ok(())
    }

    fn combo_quotes(&mut self, codes: &[String]) -> R<HashMap<String, StockQuote>> {
        let mut err: Box<dyn std::error::Error> = "no answer".into();
        for _ in 0..3 {
            match self.feed.stock_quotes(codes) {
                Ok(q) => return Ok(q),
                Err(e) => {
                    err = e;
                    self.feed.pause(1.0);
                }
            }
        }
        Err(err)
    }

    fn pos(&self) -> R<Map<String, Value>> {
        Ok(self.kv("combo_pos")?.as_object().cloned().unwrap_or_default())
    }

    fn combo_cash(&self) -> R<f64> {
        Ok(self.kv("combo_cash")?.as_f64().ok_or("basket cash is not on record")?)
    }

    #[allow(clippy::too_many_arguments)]
    fn combo_trade(&self, hm: &str, side: &str, code: &str, name: &str, px: f64, n: i64, cash: f64, note: &str) -> R<f64> {
        let fee = n as f64 * px * CFEE;
        let cash = if side == "buy" { cash - n as f64 * px - fee } else { cash + n as f64 * px - fee };
        self.c.execute(
            "insert into combo_trades(date,time,side,code,name,price,shares,fee,cash,note) values(?,?,?,?,?,?,?,?,?,?)",
            params![self.today(), hm, side, code, name, px, n, fee, cash, note],
        )?;
        Ok(cash)
    }

    fn combo_buy(&mut self, hm: &str) -> R<()> {
        if !self.pending_matches("combo_pending_buy", hm)? {
            return Ok(());
        }
        self.set("combo_pending_buy", Value::Null)?;
        let (dd, rows) = self.combo_rows()?;
        if rows.is_empty() {
            self.log("fault", "basket buy skipped, no list");
            return Ok(());
        }
        let day = self.today();
        let codes: Vec<String> = rows.iter().map(|r| r.1.clone()).collect();
        let quotes = self.combo_quotes(&codes)?;
        let mut cash = self.combo_cash()?;
        let mut pos = self.pos()?;
        let mut got: Vec<String> = Vec::new();
        let mut skip: Vec<String> = Vec::new();
        for (o, code, name) in &rows {
            if pos.contains_key(code) {
                continue;
            }
            let short = &code[..code.len().min(6)];
            let x = match quotes.get(code) {
                Some(x) if x.day == day && x.open > 0.0 && x.px > 0.0 => x,
                _ => {
                    skip.push(format!("{short} 无成交"));
                    continue;
                }
            };
            if x.px >= engine::limits(code, x.prev).0 - 0.0051 {
                skip.push(format!("{short} 涨停"));
                continue;
            }
            // what is left over the names still to buy, so whole-lot rounding does not pile up as idle cash
            let alloc = cash / (CK - got.len()) as f64;
            let n = (alloc / (x.px * (1.0 + CFEE)) / LOT).floor() * LOT;
            if n <= 0.0 {
                skip.push(format!("{short} 不足一手"));
                continue;
            }
            let nm = if name.is_empty() { x.name.clone() } else { name.clone() };
            cash = self.combo_trade(hm, "buy", code, &nm, x.px, n as i64, cash, &format!("名单第 {o}，行情 {}，卖一 {:.2}", x.qt, x.ask))?;
            pos.insert(code.clone(), json!({"name": nm, "shares": n as i64, "price": x.px, "date": day}));
            got.push(short.to_string());
            self.set("combo_cash", json!(cash))?;
            self.set("combo_pos", Value::Object(pos.clone()))?;
            if got.len() == CK {
                break;
            }
        }
        self.safe("combo_mark", |s| s.combo_mark(Some(quotes)));
        self.log("trade", &format!("basket buy {got:?} from the list of {}; skipped {skip:?}", dd.unwrap_or_default()));
        if got.len() < CK {
            self.log("fault", &format!("basket bought only {} of {CK} names", got.len()));
        }
        Ok(())
    }

    /// the open after the close that set the sell; a name that opens at its lower limit is sold at that day's close,
    /// a name without an opening trade waits
    pub fn combo_sell_open(&mut self) -> R<()> {
        let day = self.today();
        let ps = self.kv("combo_pending_sell")?;
        let Some(ps) = ps.as_str() else { return Ok(()) };
        if ps >= day.as_str() {
            return Ok(());
        }
        let mut pos = self.pos()?;
        let mut held: Vec<String> = self.sell_close_codes(&day)?;
        let todo: Vec<String> = pos.keys().filter(|c| !held.contains(c)).cloned().collect();
        if todo.is_empty() {
            if pos.is_empty() {
                self.set("combo_pending_sell", Value::Null)?;
            }
            return Ok(());
        }
        let quotes = self.combo_quotes(&todo)?;
        let mut cash = self.combo_cash()?;
        let mut sold: Vec<String> = Vec::new();
        for code in &todo {
            let x = match quotes.get(code) {
                Some(x) if x.day == day && x.open > 0.0 => x,
                _ => continue,
            };
            if x.open <= engine::limits(code, x.prev).1 + 0.0051 {
                held.push(code.clone());
                self.set("combo_sell_close", json!({"date": day, "codes": held}))?;
                self.log("exit", &format!("{code} opened at the lower limit, to be sold at the close"));
                continue;
            }
            let Some(h) = pos.shift_remove(code) else { continue };
            let name = h.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let shares = h.get("shares").and_then(|v| v.as_i64()).unwrap_or(0);
            cash = self.combo_trade("09:30", "sell", code, name, x.open, shares, cash, "open after close below MA5")?;
            sold.push(code[..code.len().min(6)].to_string());
            self.set("combo_cash", json!(cash))?;
            self.set("combo_pos", Value::Object(pos.clone()))?;
        }
        self.set("combo_sell_close", json!({"date": day, "codes": held}))?;
        if pos.is_empty() {
            self.set("combo_pending_sell", Value::Null)?;
        }
        if !sold.is_empty() {
            self.log("trade", &format!("basket sold at the open {sold:?}"));
            self.page();
        }
        Ok(())
    }

    /// The basket sale books each name's official open, and the quote carries that price all day, so the sale is tried until it
    /// is done: on every poll up to 09:35, every 30 seconds after that. Until 2026-12-07 it was only tried up to 09:35; a quote
    /// outage in those minutes left the whole basket unsold for the day while the 510500 account had sold.
    pub fn combo_sell_tick(&mut self, hms: &str) {
        let day = self.today();
        let due = matches!(self.kv("combo_pending_sell"), Ok(Value::String(ps)) if ps.as_str() < day.as_str());
        if !due || hms < "09:30:05" {
            return;
        }
        let sod = clock::hms_secs(hms).unwrap_or(0);
        if hms > "09:35:00" && self.sell_try >= 0 && (0..30).contains(&(sod - self.sell_try)) {
            return;
        }
        self.sell_try = sod;
        let held = |s: &Bot| s.pos().map(|p| p.len()).unwrap_or(0);
        let n0 = held(self);
        self.safe("combo_sell_open", |s| s.combo_sell_open());
        if hms >= "15:00:30" {
            // a lower-limit open that was only found after the closing bar
            self.safe("combo_sell_close", |s| s.combo_sell_close());
        }
        let n1 = held(self);
        if n1 < n0 && hms > "09:35:00" {
            self.log("warn", &format!("basket sale booked late at {} ({} names, at the official open)", &hms[..hms.len().min(5)], n0 - n1));
            if self.kv("closed").ok().and_then(|v| v.as_str().map(|x| x == day)) == Some(true) {
                // the day's value was already written with the holdings in it
                self.safe("combo_nav_row", |s| s.combo_nav_row());
            }
            self.page();
        }
    }

    /// the basket's value row of today from the last prices on record
    fn combo_nav_row(&mut self) -> R<f64> {
        let day = self.today();
        let pos = self.pos()?;
        let cash = self.combo_cash()?;
        let px = self.kv("combo_px")?.as_object().cloned().unwrap_or_default();
        let mut mv = 0.0;
        for (code, h) in &pos {
            let last = px.get(code).and_then(|p| p.get("px")).and_then(|v| v.as_f64()).filter(|v| *v != 0.0).or_else(|| h.get("price").and_then(|v| v.as_f64())).unwrap_or(0.0);
            mv += h.get("shares").and_then(|v| v.as_f64()).unwrap_or(0.0) * last;
        }
        let note = if pos.is_empty() { String::new() } else { format!("{} 只", pos.len()) };
        self.c.execute("insert or replace into combo_nav values(?,?,?,?,?)", params![day, cash, mv, cash + mv, note])?;
        Ok(cash + mv)
    }

    /// names waiting for today's close because they opened at the lower limit
    fn sell_close_codes(&self, day: &str) -> R<Vec<String>> {
        let df = self.kv("combo_sell_close")?;
        if df.get("date").and_then(|x| x.as_str()) != Some(day) {
            return Ok(Vec::new());
        }
        Ok(df.get("codes").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default())
    }

    fn combo_sell_close(&mut self) -> R<()> {
        let day = self.today();
        let mut pos = self.pos()?;
        let todo: Vec<String> = self.sell_close_codes(&day)?.into_iter().filter(|c| pos.contains_key(c)).collect();
        if todo.is_empty() {
            return Ok(());
        }
        let quotes = self.combo_quotes(&todo)?;
        let mut cash = self.combo_cash()?;
        for code in &todo {
            if let Some(x) = quotes.get(code) {
                if x.day == day && x.px > 0.0 {
                    let Some(h) = pos.shift_remove(code) else { continue };
                    let name = h.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let shares = h.get("shares").and_then(|v| v.as_i64()).unwrap_or(0);
                    cash = self.combo_trade("15:00", "sell", code, name, x.px, shares, cash, "close, opened at the lower limit")?;
                    self.set("combo_cash", json!(cash))?;
                    self.set("combo_pos", Value::Object(pos.clone()))?;
                }
            }
        }
        self.set("combo_sell_close", json!({"date": day, "codes": []}))?;
        if pos.is_empty() {
            self.set("combo_pending_sell", Value::Null)?;
        }
        Ok(())
    }

    /// last prices of the holdings for the page and the daily value
    fn combo_mark(&mut self, quotes: Option<HashMap<String, StockQuote>>) -> R<Map<String, Value>> {
        let pos = self.pos()?;
        let mut px = self.kv("combo_px")?.as_object().cloned().unwrap_or_default();
        if !pos.is_empty() {
            let quotes = match quotes {
                Some(q) if !q.is_empty() => q,
                _ => {
                    let codes: Vec<String> = pos.keys().cloned().collect();
                    self.combo_quotes(&codes)?
                }
            };
            for code in pos.keys() {
                if let Some(x) = quotes.get(code) {
                    if x.px > 0.0 {
                        px.insert(code.clone(), json!({"px": x.px, "prev": x.prev, "qt": format!("{} {}", x.day, x.qt)}));
                    }
                }
            }
        }
        px.retain(|k, _| pos.contains_key(k));
        self.set("combo_px", Value::Object(px.clone()))?;
        Ok(px)
    }

    fn combo_close_day(&mut self, below: bool) -> R<()> {
        let day = self.today();
        let pos = self.pos()?;
        if !pos.is_empty() && below && self.kv("combo_pending_sell")?.is_null() {
            self.set("combo_pending_sell", json!(day))?;
        }
        self.safe("combo_mark", |s| s.combo_mark(None)); // on a failure the last prices on record stand
        let nav = self.combo_nav_row()?;
        self.log("close", &format!("{day} basket nav {nav:.2}"));
        Ok(())
    }

    /// start the nightly job once in each window; it leaves at once when the list is already current
    fn maybe_nightly(&mut self, t: &Bj) -> R<()> {
        if let Some(child) = self.night.as_mut() {
            if child.try_wait()?.is_none() {
                return Ok(());
            }
            self.night = None;
        }
        let hm = t.hm();
        let Some(w) = NIGHT.iter().find(|(a, b)| *a <= hm.as_str() && hm.as_str() < *b).map(|x| x.0) else { return Ok(()) };
        let key = format!("{} {w}", t.date());
        if self.kv("nightly_slot")?.as_str() == Some(key.as_str()) {
            return Ok(());
        }
        self.set("nightly_slot", json!(key))?;
        std::fs::create_dir_all(conf::data_dir())?;
        let logf = std::fs::OpenOptions::new().create(true).append(true).open(conf::data_dir().join("nightly.log"))?;
        // after an upgrade the running file may have been replaced: fall back to the installed path
        let mut exe = std::env::current_exe()?;
        if !exe.exists() {
            exe = conf::root().join("bin").join("if-follow");
        }
        let child = Command::new(exe).arg("nightly").current_dir(conf::root()).stdin(Stdio::null()).stdout(logf.try_clone()?).stderr(logf).spawn()?;
        self.night = Some(child);
        Ok(())
    }

    // ---- main loop
    fn nap(&self, secs: u64) {
        std::thread::sleep(Duration::from_secs(secs));
    }

    pub fn step(&mut self) -> R<()> {
        let t = Bj::now();
        let hms = t.hms();
        let d = t.date();
        self.safe("maybe_nightly", |s| s.maybe_nightly(&t));
        if t.weekday() >= 5 || !("09:20:00" <= hms.as_str() && hms.as_str() <= "15:20:00") {
            self.nap(30);
            return Ok(());
        }
        if "11:32:00" < hms.as_str() && hms.as_str() < "12:58:00" {
            self.nap(20);
            return Ok(());
        }
        let contract = engine::front_contract_days(t.days());
        let q = match self.feed.quotes(&contract) {
            Ok(q) => q,
            Err(e) => {
                let f = format!("{hms} quote error {e}");
                conf::say(&f);
                self.fault = Some(f);
                self.nap(POLL);
                return Ok(());
            }
        };
        if q.day != d {
            self.nap(20); // holiday or not open yet
            return Ok(());
        }
        if self.day.as_deref() != Some(d.as_str()) {
            self.open_day(&d)?;
        }
        self.fault = None;
        self.snaps.push(q.clone());
        if self.snaps.len() > 400 {
            let cut = self.snaps.len() - 400;
            self.snaps.drain(..cut);
        }
        if hms.as_str() >= "09:30:05" {
            self.fill_sell(&q)?;
            self.combo_sell_tick(&hms);
        }
        let sod = t.sod();
        for hm in self.slots.clone() {
            let wait = if hm == "15:00" { 30 } else { 4 };
            let b = clock::hms_secs(&hm).unwrap_or(0);
            if b + wait <= sod && sod < b + 240 {
                self.close_bar(&hm)?;
            }
        }
        if hms.as_str() >= "15:03:00" {
            self.close_day(&q)?;
        }
        self.set("heartbeat", json!({"ts": t.stamp(), "qt": q.qt, "c": q.c, "oi": q.oi, "etf": q.etf, "idx": q.idx, "contract": contract, "pc": q.pc, "poi": q.poi}))?;
        if t.unix % 60 < POLL as i64 {
            self.safe("combo_mark", |s| s.combo_mark(None));
            self.page();
        }
        self.nap(POLL);
        Ok(())
    }
}

/// the `daemon` command
pub fn run() -> i32 {
    let web = conf::web_dir();
    if let Err(e) = std::fs::create_dir_all(&web) {
        conf::say(&format!("cannot create {}: {e}", web.display()));
        return 1;
    }
    let mut bot = match Bot::open(&conf::live_db(), &web, Box::new(crate::net::Live::new()), false) {
        Ok(b) => b,
        Err(e) => {
            conf::say(&format!("cannot open the database {}: {e}", conf::live_db().display()));
            return 1;
        }
    };
    bot.log("start", &format!("pid {} version {}", std::process::id(), env!("CARGO_PKG_VERSION")));
    bot.page();
    crate::web::spawn(web, conf::port());
    loop {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bot.step()));
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let m: String = e.to_string().chars().take(400).collect();
                bot.log("error", &m);
                std::thread::sleep(Duration::from_secs(10));
            }
            Err(p) => {
                let m = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "panic".into());
                bot.log("error", &format!("panic: {}", m.chars().take(400).collect::<String>()));
                std::thread::sleep(Duration::from_secs(10));
            }
        }
    }
}
