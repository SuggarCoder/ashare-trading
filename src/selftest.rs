//! Drives the real Bot through fake sessions to cover paths that may not occur live for weeks. Temporary databases, no network.
use crate::bot::{self, Bot, CK};
use crate::conf::R;
use crate::engine;
use crate::net::{Feed, Quote, StockQuote};
use crate::page;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

const FIXTURE: &str = include_str!("../testdata/sim_fixture.json");
const STRENGTH: &str = include_str!("../seed/strength_seed.json");

#[derive(Default)]
struct World {
    mode: &'static str,
    etf: Vec<(String, f64)>,
    sq: HashMap<String, StockQuote>,
    sq_fail: bool,
    sq_calls: usize,
}

struct Fake(Rc<RefCell<World>>);

impl Feed for Fake {
    fn quotes(&mut self, _: &str) -> R<Quote> {
        Err("no live quotes in the self-test".into())
    }
    fn stock_quotes(&mut self, codes: &[String]) -> R<HashMap<String, StockQuote>> {
        let mut w = self.0.borrow_mut();
        w.sq_calls += 1;
        if w.sq_fail {
            return Err("quote source down".into());
        }
        Ok(codes.iter().filter_map(|c| w.sq.get(c).map(|x| (c.clone(), x.clone()))).collect())
    }
    fn daily(&mut self, sym: &str, _: usize) -> R<Vec<(String, f64)>> {
        let w = self.0.borrow();
        if sym == "sh000905" {
            // share of the last 1000 below the prior close
            let target = match w.mode {
                "high" => 1200.0,
                "low" => 10.5,
                _ => 500.5,
            };
            let mut v: Vec<(String, f64)> = (0..1100).map(|i| (format!("2023-{i:04}"), (i + 1) as f64)).collect();
            v.push(("2026-11-01".into(), target));
            return Ok(v);
        }
        Ok(w.etf.clone())
    }
    fn history_bars(&mut self, _: &str, _: &str) -> R<Option<Vec<engine::Bar>>> {
        Ok(None)
    }
    fn pause(&mut self, _: f64) {}
}

struct T {
    world: Rc<RefCell<World>>,
    dir: PathBuf,
    count: usize,
    ok: usize,
    bad: Vec<String>,
    seed_days: Vec<Value>,
    strength: Vec<(String, f64)>,
    slots: Vec<String>,
}

fn q(day: &str, hm: &str, c: f64, oi: f64, etf: f64, eopen: f64, qt: Option<&str>) -> Quote {
    Quote { day: day.into(), qt: qt.map(String::from).unwrap_or_else(|| format!("{hm}:00")), c, oi, pc: 4000.0, poi: 50000.0, eday: day.into(), eqt: format!("{hm}:00"), eopen, etf, idx: 6000.0 }
}

fn sq(day: &str, px: f64, prev: f64, op: Option<f64>) -> StockQuote {
    StockQuote { name: "n".into(), open: op.unwrap_or(prev), prev, px, ask: px + 0.01, day: day.into(), qt: "13:45:03".into() }
}

struct St {
    cash: f64,
    shares: i64,
    pb: Value,
    ps: Value,
}

fn st(b: &Bot) -> R<St> {
    Ok(St { cash: bot::kv(&b.c, "cash")?.as_f64().unwrap_or(f64::NAN), shares: bot::kv(&b.c, "shares")?.as_i64().unwrap_or(0), pb: bot::kv(&b.c, "pending_buy")?, ps: bot::kv(&b.c, "pending_sell")? })
}

struct Cst {
    cash: f64,
    pos: serde_json::Map<String, Value>,
    ps: Value,
    pb: Value,
}

fn cst(b: &Bot) -> R<Cst> {
    Ok(Cst {
        cash: bot::kv(&b.c, "combo_cash")?.as_f64().unwrap_or(f64::NAN),
        pos: bot::kv(&b.c, "combo_pos")?.as_object().cloned().unwrap_or_default(),
        ps: bot::kv(&b.c, "combo_pending_sell")?,
        pb: bot::kv(&b.c, "combo_pending_buy")?,
    })
}

fn exists(c: &Connection, sql: &str) -> bool {
    c.query_row(sql, [], |_| Ok(())).optional().ok().flatten().is_some()
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap_or(-1)
}

impl T {
    fn check(&mut self, name: &str, cond: bool, info: String) {
        println!("{} {name} {info}", if cond { "PASS" } else { "FAIL" });
        if cond {
            self.ok += 1;
        } else {
            self.bad.push(name.to_string());
        }
    }

    fn open(&mut self, path: &PathBuf) -> R<Bot> {
        Bot::open(path, &self.dir.join("www"), Box::new(Fake(self.world.clone())), true)
    }

    fn fresh(&mut self) -> R<(Bot, PathBuf)> {
        self.count += 1;
        let path = self.dir.join(format!("t{}.db", self.count));
        let b = self.open(&path)?;
        for d in &self.seed_days {
            b.c.execute("insert or replace into days values(?,?,?,?,?)", params![d["date"].as_str(), d["contract"].as_str(), d["v2"].as_f64(), d["o2"].as_f64(), d["src"].as_str()])?;
        }
        Ok((b, path))
    }

    fn seeded(&mut self) -> R<(Bot, PathBuf)> {
        let (b, p) = self.fresh()?;
        b.c.execute_batch("begin")?;
        for (d, s) in &self.strength {
            b.c.execute("insert or ignore into strength values(?,?,'seed')", params![d, s])?;
        }
        b.c.execute_batch("commit")?;
        Ok((b, p))
    }

    /// flat market, then a jump in price and open interest (scaled by k) in the bars from 13:15 to fire_at
    fn session(&self, b: &mut Bot, day: &str, fire_at: Option<&str>, stop: &str, etf: f64, k: f64) -> R<Quote> {
        let (mut c, mut oi) = (4000.0, 50000.0);
        let mut x = q(day, "09:35", c, oi, etf, 6.5, None);
        for hm in &self.slots {
            if hm.as_str() > stop {
                break;
            }
            if let Some(f) = fire_at {
                if "13:15" <= hm.as_str() && hm.as_str() <= f {
                    c += 12.0 * k;
                    oi += 700.0 * k;
                }
            }
            x = q(day, hm, c, oi, etf, 6.5, None);
            b.snaps.push(x.clone());
            b.close_bar(hm)?;
        }
        Ok(x)
    }

    fn etf(&self, px: f64) {
        self.world.borrow_mut().etf = (1..=5).map(|i| (format!("2026-11-0{i}"), px)).collect();
    }

    fn mode(&self, m: &'static str) {
        self.world.borrow_mut().mode = m;
    }
}

fn strength_of(b: &Bot, day: &str) -> R<Option<f64>> {
    let mut s = b.c.prepare("select z30,oi30 from bars where date=? and hm>='13:05' and hm<='14:30'")?;
    let v: Vec<(Option<f64>, Option<f64>)> = s.query_map([day], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(engine::day_strength(&v))
}

fn strengths_before(b: &Bot, date: &str) -> R<Vec<f64>> {
    let mut s = b.c.prepare("select s from strength where date<? order by date")?;
    let v = s.query_map([date], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(v)
}

fn with_list(b: &Bot, codes: &[String]) -> R<()> {
    for (i, c) in codes.iter().enumerate() {
        b.c.execute(
            "insert or replace into combo_list values(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params!["2026-11-06", i as i64 + 1, c, format!("股{}", i + 1), 0.02 - i as f64 * 0.001, i as i64 + 1, 10.0, 12.0, -0.2, 0.04, 1.5, 1e8, if i < CK { "BUY" } else { "reserve" }],
        )?;
    }
    Ok(())
}

fn dump_bot(b: &Bot) -> R<Value> {
    let table = |sql: &str| -> R<Value> {
        let mut s = b.c.prepare(sql)?;
        let n = s.column_count();
        let mut rows = Vec::new();
        let mut q = s.query([])?;
        while let Some(r) = q.next()? {
            let mut row = Vec::new();
            for i in 0..n {
                row.push(match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(x) => json!(x),
                    rusqlite::types::ValueRef::Real(x) => json!(x),
                    rusqlite::types::ValueRef::Text(x) => json!(String::from_utf8_lossy(x)),
                    rusqlite::types::ValueRef::Blob(_) => Value::Null,
                });
            }
            rows.push(Value::Array(row));
        }
        Ok(Value::Array(rows))
    };
    let mut kvs = serde_json::Map::new();
    for k in [
        "cash", "shares", "entry", "pending_buy", "pending_sell", "combo_cash", "combo_pos", "combo_px", "combo_pending_buy", "combo_pending_sell", "combo_sell_close", "combo_today", "today", "closed", "ma5", "etf_closes", "last_level",
        "last_level_date", "tau30_2026", "tau30_2027",
    ] {
        kvs.insert(k.to_string(), bot::kv(&b.c, k)?);
    }
    Ok(json!({
        "bars": table("select date,hm,contract,c,oi,etf,idx,qt,n,z30,oi30 from bars order by date,hm")?,
        "days": table("select date,contract,v2,o2,src from days where date>='2026-11-09' order by date")?,
        "signals": table("select date,hm,z30,oi30,level,tag,action,etf from signals order by date")?,
        "trades": table("select date,time,side,price,shares,fee,cash,note from trades order by id")?,
        "nav": table("select date,close,shares,cash,nav,note from nav order by date")?,
        "strength": table("select date,s,src from strength where src='live' order by date")?,
        "combo_trades": table("select date,time,side,code,name,price,shares,fee,cash,note from combo_trades order by id")?,
        "combo_nav": table("select date,cash,mv,nav,note from combo_nav order by date")?,
        "idx_closes_n": bot::kv_pairs(&b.c, "idx_closes")?.len(),
        "kv": kvs,
    }))
}

fn scenarios(t: &mut T, dump: &mut serde_json::Map<String, Value>) -> R<()> {
    let slots = t.slots.clone();
    let slot_after = |hm: &str| slots.get(engine::slot_index(hm).unwrap_or(99) + 1).cloned().unwrap_or_default();
    // 1 mid level: signal, buy on the next bar close
    t.etf(6.6);
    t.mode("mid");
    let (mut b, _) = t.fresh()?;
    b.open_day("2026-11-09")?;
    t.check("level mid", b.tag.as_deref() == Some("mid"), format!("{:?}", b.level));
    let mut x = t.session(&mut b, "2026-11-09", Some("13:40"), "15:00", 6.5, 1.0)?;
    let sig: Vec<(String, String)> = {
        let mut s = b.c.prepare("select hm,action from signals")?;
        let v = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        v
    };
    let tr: Vec<(String, String, f64, i64, f64)> = {
        let mut s = b.c.prepare("select side,time,price,shares,fee from trades")?;
        let v = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
        v
    };
    t.check("one signal only", sig.len() == 1, format!("{sig:?}"));
    let bought = tr.len() == 1 && sig.len() == 1 && tr[0].0 == "buy" && tr[0].1 == slot_after(&sig[0].0);
    t.check("bought next bar", bought, format!("{tr:?}"));
    let n = tr.first().map(|x| x.3).unwrap_or(0);
    t.check("whole lots and cash not negative", n > 0 && n % 100 == 0 && st(&b)?.cash >= 0.0, format!("{n} {}", st(&b)?.cash));
    t.check("fee is 0.05%", tr.first().map_or(false, |x| (x.4 - n as f64 * 6.5 * 0.0005).abs() < 1e-6), String::new());
    // 2 close above MA5 keeps the position
    t.etf(6.4);
    b.close_day(&x)?;
    t.check("above MA5 holds", st(&b)?.ps.is_null() && st(&b)?.shares == n, String::new());
    let nav: f64 = b.c.query_row("select nav from nav", [], |r| r.get(0))?;
    t.check("nav marks position", (nav - (st(&b)?.cash + n as f64 * 6.5)).abs() < 0.01, format!("{nav}"));
    // 3 next day: signal while holding does not add
    b.open_day("2026-11-10")?;
    x = t.session(&mut b, "2026-11-10", Some("13:40"), "15:00", 6.0, 1.0)?;
    let r: Option<String> = b.c.query_row("select action from signals where date='2026-11-10'", [], |r| r.get(0)).optional()?;
    t.check("no add while holding", r.as_deref().map_or(false, |a| a.contains("不加仓")) && st(&b)?.shares == n, format!("{r:?}"));
    // 4 close below MA5 sets the sell, next open sells
    t.etf(6.6);
    b.close_day(&x)?;
    t.check("below MA5 marks sell", st(&b)?.ps.as_str() == Some("2026-11-10"), format!("{}", st(&b)?.ps));
    b.open_day("2026-11-11")?;
    b.fill_sell(&q("2026-11-11", "09:30", 4000.0, 50000.0, 6.1, 6.05, None))?;
    let last: (String, f64, i64, f64) = b.c.query_row("select side,price,shares,fee from trades order by id desc", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    t.check("sold at open", last.0 == "sell" && last.1 == 6.05 && last.2 == n && st(&b)?.shares == 0, format!("{last:?}"));
    t.check("sell fee", (last.3 - n as f64 * 6.05 * 0.0005).abs() < 1e-6, String::new());
    // 5 same day after the sale the account may buy again
    t.session(&mut b, "2026-11-11", Some("13:40"), "15:00", 6.2, 1.0)?;
    t.check("re-entry after sale", st(&b)?.shares > 0, format!("{}", st(&b)?.shares));
    // 6 high level: alert recorded, no trade
    let (mut b2, _) = t.fresh()?;
    t.mode("high");
    b2.open_day("2026-11-09")?;
    t.check("level high", b2.tag.as_deref() == Some("high"), format!("{:?}", b2.level));
    t.session(&mut b2, "2026-11-09", Some("13:40"), "15:00", 6.5, 1.0)?;
    let r: Option<String> = b2.c.query_row("select action from signals", [], |r| r.get(0)).optional()?;
    t.check("high does not open", r.as_deref().map_or(false, |a| a.contains("不开仓")) && st(&b2)?.shares == 0 && !exists(&b2.c, "select 1 from trades"), format!("{r:?}"));
    // 7 price jump without open interest: no alert
    let (mut b3, _) = t.fresh()?;
    t.mode("mid");
    b3.open_day("2026-11-09")?;
    let mut c = 4000.0;
    for hm in &slots {
        if "13:15" <= hm.as_str() && hm.as_str() <= "13:40" {
            c += 12.0;
        }
        b3.snaps.push(q("2026-11-09", hm, c, 50000.0, 6.5, 6.5, None));
        b3.close_bar(hm)?;
    }
    t.check("no OI no alert", !exists(&b3.c, "select 1 from signals"), String::new());
    // 8 stale quote before the would-be fire: bar skipped, logged once, no signal from a window that contains the gap
    let (mut b4, _) = t.fresh()?;
    b4.open_day("2026-11-09")?;
    let (mut c, mut oi) = (4000.0, 50000.0);
    for hm in &slots {
        if hm.as_str() > "13:50" {
            break;
        }
        if "13:15" <= hm.as_str() && hm.as_str() <= "13:40" {
            c += 12.0;
            oi += 700.0;
        }
        let stale = hm == "13:20";
        b4.snaps.push(q("2026-11-09", hm, c, oi, 6.5, 6.5, if stale { Some("13:05:00") } else { None }));
        b4.close_bar(hm)?;
        if stale {
            b4.close_bar(hm)?;
            b4.close_bar(hm)?;
        }
    }
    let f = count(&b4.c, "select count(*) from events where kind='fault'");
    let zrows = count(&b4.c, "select count(*) from bars where date='2026-11-09' and hm>='13:20' and hm<='13:50' and z30 is not null");
    t.check("stale bar skipped and logged once", f == 1 && !exists(&b4.c, "select 1 from bars where hm='13:20'"), format!("faults {f}"));
    t.check("gap blocks signal", !exists(&b4.c, "select 1 from signals") && zrows == 0, format!("z rows {zrows}"));
    // 8b bug of 2026-11-23: buy, close below MA5 the same day, later polls that day must not sell at that day's open
    let (mut b5, _) = t.fresh()?;
    t.mode("mid");
    t.etf(6.6);
    b5.open_day("2026-11-09")?;
    x = t.session(&mut b5, "2026-11-09", Some("13:40"), "15:00", 6.5, 1.0)?;
    let n5 = st(&b5)?.shares;
    b5.close_day(&x)?;
    for _ in 0..3 {
        b5.fill_sell(&q("2026-11-09", "15:03", 4000.0, 50000.0, 6.5, 6.0, None))?;
    }
    t.check("no same-day sell after close", n5 > 0 && st(&b5)?.shares == n5 && st(&b5)?.ps.as_str() == Some("2026-11-09") && !exists(&b5.c, "select 1 from trades where side='sell'"), String::new());
    b5.open_day("2026-11-10")?;
    b5.fill_sell(&q("2026-11-10", "09:30", 4000.0, 50000.0, 6.4, 6.45, None))?;
    let sold: Option<(String, f64)> = b5.c.query_row("select date,price from trades where side='sell'", [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    t.check("sold next day open", sold == Some(("2026-11-10".into(), 6.45)) && st(&b5)?.shares == 0, format!("{sold:?}"));

    // ---------------------------------------------------------------- stock basket account
    let codes: Vec<String> = (1..6).map(|i| format!("30000{i}.SZ")).chain((1..20).map(|i| format!("6000{i:02}.SH"))).collect();
    let nk = CK;
    let bought: Vec<String> = codes.iter().take(nk + 2).enumerate().filter(|(i, _)| *i != 1 && *i != 3).map(|(_, c)| c.clone()).collect();
    let all = |day: &str, px: f64, prev: f64, op: Option<f64>| -> HashMap<String, StockQuote> { codes.iter().map(|c| (c.clone(), sq(day, px, prev, op))).collect() };
    type Ct = (String, f64, i64, f64, f64, String);
    let ctrades = |b: &Bot, wh: &str| -> R<Vec<Ct>> {
        let mut s = b.c.prepare(&format!("select code,price,shares,fee,cash,time from combo_trades {wh} order by id"))?;
        let v = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_, _>>()?;
        Ok(v)
    };
    // c1 signal: basket buys the first NK buyable names; a limit-up name and a name without a trade are replaced by reserves
    let (mut c1, _) = t.fresh()?;
    with_list(&c1, &codes)?;
    t.mode("mid");
    t.etf(6.4);
    let d1 = "2026-11-09";
    {
        let mut w = t.world.borrow_mut();
        w.sq = all(d1, 10.5, 10.0, None);
        w.sq.insert(codes[1].clone(), sq(d1, 12.0, 10.0, None)); // 300002 at the +20% limit
        w.sq.insert(codes[3].clone(), sq(d1, 0.0, 10.0, Some(0.0))); // 300004 suspended
    }
    c1.open_day(d1)?;
    x = t.session(&mut c1, d1, Some("13:40"), "15:00", 6.5, 1.0)?;
    let tt = ctrades(&c1, "")?;
    let mut z = cst(&c1)?;
    t.check("basket bought the first NK buyable", tt.iter().map(|r| r.0.clone()).collect::<Vec<_>>() == bought && bought.len() == nk, format!("{}", tt.len()));
    let lot0 = ((200000.0 / nk as f64 / (10.5 * 1.0015) / 100.0) as f64).floor() as i64 * 100;
    let slices = tt.iter().all(|r| r.2 % 100 == 0 && (r.3 - r.1 * r.2 as f64 * 0.0015).abs() < 1e-6 && (r.2 == lot0 || r.2 == lot0 + 100)) && 0.0 <= z.cash && z.cash < 10.5 * 100.0 * 1.0015;
    t.check("basket near-equal slices, whole lots, 0.15% fee, little idle cash", slices && !tt.is_empty(), format!("{}", z.cash));
    let etf_time: Option<String> = c1.c.query_row("select time from trades", [], |r| r.get(0)).optional()?;
    t.check("basket and ETF filled on the same bar", tt.first().map(|r| r.5.clone()) == etf_time && st(&c1)?.shares > 0, String::new());
    c1.close_day(&x)?;
    let nv: (f64, f64, f64) = c1.c.query_row("select cash,mv,nav from combo_nav", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let held: f64 = z.pos.values().map(|h| h["shares"].as_f64().unwrap_or(0.0) * 10.5).sum();
    t.check("basket nav marks holdings", (nv.2 - (z.cash + held)).abs() < 0.01 && cst(&c1)?.ps.is_null(), format!("{nv:?}"));
    // c2 signal while holding adds nothing; close below MA5 marks the sell for both accounts
    let d2 = "2026-11-10";
    t.world.borrow_mut().sq = all(d2, 10.0, 10.0, None);
    c1.open_day(d2)?;
    x = t.session(&mut c1, d2, Some("13:40"), "15:00", 6.0, 1.0)?;
    t.check("basket no add while holding", count(&c1.c, "select count(*) from combo_trades") == nk as i64, String::new());
    t.etf(6.6);
    c1.close_day(&x)?;
    t.check("basket sell marked with the ETF", cst(&c1)?.ps.as_str() == Some(d2) && st(&c1)?.ps.as_str() == Some(d2), format!("{}", cst(&c1)?.ps));
    c1.combo_sell_open()?;
    t.check("basket no same-day sell", cst(&c1)?.pos.len() == nk, String::new());
    // c3 next open: normal names sold at the open, one opens at the lower limit (sold at the close), one has no opening trade (waits a day)
    let d3 = "2026-11-11";
    {
        let mut w = t.world.borrow_mut();
        w.sq = all(d3, 9.9, 10.0, Some(9.8));
        w.sq.insert(codes[2].clone(), sq(d3, 8.0, 10.0, Some(8.0)));
        w.sq.insert(codes[4].clone(), sq(d3, 0.0, 10.0, Some(0.0)));
    }
    c1.open_day(d3)?;
    c1.fill_sell(&q(d3, "09:30", 4000.0, 50000.0, 6.1, 6.05, None))?;
    c1.combo_sell_open()?;
    c1.combo_sell_open()?;
    z = cst(&c1)?;
    let mut sl = ctrades(&c1, "where side='sell'")?;
    let want: Vec<String> = bought.iter().filter(|c| **c != codes[2] && **c != codes[4]).cloned().collect();
    let mut left: Vec<String> = z.pos.keys().cloned().collect();
    left.sort();
    let mut two = vec![codes[2].clone(), codes[4].clone()];
    two.sort();
    t.check(
        "basket sold the rest at the open",
        sl.iter().map(|r| r.0.clone()).collect::<Vec<_>>() == want && sl.iter().all(|r| r.1 == 9.8) && left == two && z.ps.as_str() == Some(d2),
        format!("{}", sl.len()),
    );
    t.world.borrow_mut().sq.insert(codes[2].clone(), sq(d3, 8.3, 10.0, Some(8.0)));
    x = t.session(&mut c1, d3, None, "15:00", 6.1, 1.0)?;
    sl = ctrades(&c1, "where side='sell'")?;
    z = cst(&c1)?;
    let lastsell = sl.last().cloned();
    t.check(
        "lower-limit open sold at the close",
        lastsell.as_ref().map_or(false, |r| r.0 == codes[2] && r.1 == 8.3 && r.5 == "15:00") && z.pos.keys().cloned().collect::<Vec<_>>() == vec![codes[4].clone()] && z.ps.as_str() == Some(d2),
        format!("{lastsell:?}"),
    );
    c1.close_day(&x)?;
    let d4 = "2026-11-12";
    t.world.borrow_mut().sq = all(d4, 9.5, 10.0, Some(9.4));
    c1.open_day(d4)?;
    c1.combo_sell_open()?;
    z = cst(&c1)?;
    let lastpx: f64 = c1.c.query_row("select price from combo_trades order by id desc", [], |r| r.get(0))?;
    t.check("suspended name sold when it reopens", z.pos.is_empty() && z.ps.is_null() && lastpx == 9.4, String::new());
    let tot: f64 = c1.c.query_row("select sum(case side when 'buy' then -price*shares-fee else price*shares-fee end) from combo_trades", [], |r| r.get(0))?;
    t.check("basket cash equals the fills", (z.cash - (200000.0 + tot)).abs() < 0.01, format!("{}", z.cash));
    // c4 no list: the ETF account trades as before, the basket logs a fault
    let (mut c4, _) = t.fresh()?;
    t.mode("mid");
    t.etf(6.4);
    c4.open_day(d1)?;
    t.session(&mut c4, d1, Some("13:40"), "15:00", 6.5, 1.0)?;
    t.check("no list: ETF buys, basket does not", st(&c4)?.shares > 0 && cst(&c4)?.pos.is_empty() && exists(&c4.c, "select 1 from events where kind='fault' and msg like '%no list%'"), String::new());
    // c5 quote source down at the fill: error logged, ETF account unaffected, daemon keeps running
    let (mut c5, _) = t.fresh()?;
    with_list(&c5, &codes)?;
    t.world.borrow_mut().sq_fail = true;
    c5.open_day(d1)?;
    x = t.session(&mut c5, d1, Some("13:40"), "15:00", 6.5, 1.0)?;
    c5.close_day(&x)?;
    t.check(
        "basket fault does not touch the ETF account",
        st(&c5)?.shares > 0 && cst(&c5)?.pos.is_empty() && exists(&c5.c, "select 1 from events where kind='error' and msg like 'combo_buy%'") && exists(&c5.c, "select nav from nav"),
        String::new(),
    );
    t.world.borrow_mut().sq_fail = false;
    // c6 high level: neither account trades
    let (mut c6, _) = t.fresh()?;
    with_list(&c6, &codes)?;
    t.mode("high");
    c6.open_day(d1)?;
    t.session(&mut c6, d1, Some("13:40"), "15:00", 6.5, 1.0)?;
    t.check("high level: basket does not open", cst(&c6)?.pos.is_empty() && cst(&c6)?.pb.is_null() && st(&c6)?.shares == 0 && st(&c6)?.pb.is_null(), String::new());
    t.mode("mid");
    // c8 quote source down in the first minutes of the sale day (2026-12-07): nothing is sold then, the sale is tried again
    //    later and still books the official open
    let (mut c8, _) = t.fresh()?;
    with_list(&c8, &codes)?;
    t.etf(6.6);
    {
        let mut w = t.world.borrow_mut();
        w.sq = all(d1, 10.5, 10.0, None);
        w.sq.insert(codes[1].clone(), sq(d1, 12.0, 10.0, None));
        w.sq.insert(codes[3].clone(), sq(d1, 0.0, 10.0, Some(0.0)));
    }
    c8.open_day(d1)?;
    x = t.session(&mut c8, d1, Some("13:40"), "15:00", 6.5, 1.0)?;
    c8.close_day(&x)?;
    t.check("c8 bought and marked for sale", cst(&c8)?.pos.len() == nk && cst(&c8)?.ps.as_str() == Some(d1), format!("{}", cst(&c8)?.ps));
    {
        let mut w = t.world.borrow_mut();
        w.sq = all(d2, 9.0, 10.0, Some(9.8));
        w.sq.insert(codes[2].clone(), sq(d2, 8.3, 10.0, Some(8.0))); // opens at the lower limit
        w.sq_fail = true;
    }
    c8.open_day(d2)?;
    t.world.borrow_mut().sq_calls = 0;
    let calls = |t: &T| t.world.borrow().sq_calls;
    c8.combo_sell_tick("09:30:02");
    t.check("no attempt before 09:30:05", calls(t) == 0, String::new());
    c8.combo_sell_tick("09:30:08");
    c8.combo_sell_tick("09:34:50");
    let e8 = count(&c8.c, "select count(*) from events where kind='error' and msg like 'combo_sell_open%'");
    t.check("outage in the first minutes: nothing sold, errors logged, sale still pending", cst(&c8)?.pos.len() == nk && cst(&c8)?.ps.as_str() == Some(d1) && e8 == 2 && calls(t) == 6, format!("{e8} {}", calls(t)));
    c8.combo_sell_tick("10:00:00");
    c8.combo_sell_tick("10:00:03");
    c8.combo_sell_tick("10:00:29");
    let n1 = calls(t);
    c8.combo_sell_tick("10:00:30");
    t.check("after 09:35 one attempt per 30 seconds", n1 == 9 && calls(t) == 12, format!("{n1} {}", calls(t)));
    t.world.borrow_mut().sq_fail = false;
    c8.combo_sell_tick("10:20:00");
    z = cst(&c8)?;
    sl = ctrades(&c8, "where side='sell'")?;
    t.check(
        "late sale books the official open",
        sl.len() == nk - 1 && sl.iter().all(|r| r.1 == 9.8 && r.5 == "09:30") && z.pos.keys().cloned().collect::<Vec<_>>() == vec![codes[2].clone()] && z.ps.as_str() == Some(d1),
        format!("{}", sl.len()),
    );
    t.check("late sale is logged", exists(&c8.c, "select 1 from events where kind='warn' and msg like 'basket sale booked late at 10:20%'"), String::new());
    t.session(&mut c8, d2, None, "15:00", 6.0, 1.0)?;
    z = cst(&c8)?;
    let last8: (f64, String) = c8.c.query_row("select price,time from combo_trades order by id desc", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    t.check("lower-limit open of that day still sold at the close", z.pos.is_empty() && z.ps.is_null() && last8 == (8.3, "15:00".to_string()), format!("{last8:?}"));
    let tot8: f64 = c8.c.query_row("select sum(case side when 'buy' then -price*shares-fee else price*shares-fee end) from combo_trades", [], |r| r.get(0))?;
    t.check("c8 cash equals the fills", (z.cash - (200000.0 + tot8)).abs() < 0.01, format!("{}", z.cash));
    // c9 outage until after the close: the day's value is rewritten once the sale is booked
    let (mut c9, _) = t.fresh()?;
    with_list(&c9, &codes)?;
    t.etf(6.6);
    t.world.borrow_mut().sq = all(d1, 10.5, 10.0, None);
    c9.open_day(d1)?;
    x = t.session(&mut c9, d1, Some("13:40"), "15:00", 6.5, 1.0)?;
    c9.close_day(&x)?;
    t.world.borrow_mut().sq = all(d2, 9.0, 10.0, Some(9.8));
    c9.open_day(d2)?;
    x = t.session(&mut c9, d2, None, "15:00", 6.0, 1.0)?;
    c9.close_day(&x)?;
    let nv0: (f64, f64) = c9.c.query_row("select nav,mv from combo_nav where date=?", [d2], |r| Ok((r.get(0)?, r.get(1)?)))?;
    c9.combo_sell_tick("15:10:00");
    let nv1: (f64, f64, String) = c9.c.query_row("select nav,mv,note from combo_nav where date=?", [d2], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    z = cst(&c9)?;
    t.check(
        "sale after the close rewrites the day value",
        nv0.1 > 0.0 && nv1.1 == 0.0 && (nv1.0 - z.cash).abs() < 0.01 && nv1.2.is_empty() && z.pos.is_empty() && z.ps.is_null() && nv1.0 > nv0.0,
        format!("{nv0:?} {nv1:?}"),
    );
    // c7 stale list is flagged at the open
    let ct = bot::kv(&c1.c, "combo_today")?;
    t.check("stale list flagged", ct["stale"].as_bool() == Some(true) && ct["list_date"].as_str() == Some("2026-11-06"), String::new());
    let h = page::render(&c1.c)?;
    t.check("page shows the basket", h.contains("个股组合成交") && h.contains(&codes[0][..6]) && h.contains("510500 对照账户成交"), String::new());
    let h = page::render(&c4.c)?;
    t.check("page renders without a list", h.contains("名单尚未生成"), String::new());
    // 9 page renders with trades, signals and nav
    let h = page::render(&b.c)?;
    t.check("page has records", h.contains("买入") && h.contains("提示记录") && h.contains("510500"), String::new());

    // ---- yearly rolling threshold: the value reached on 4% of the previous 1000 sessions, set on the year's first session
    t.mode("mid");
    t.etf(6.6);
    let day = "2026-11-09";
    // r1 no history on record: the fixed value is used and nothing is stored
    let (mut r0, _) = t.fresh()?;
    r0.open_day(day)?;
    t.check("no history: fixed 2.191, not stored", r0.tau == engine::TAU30 && bot::kv(&r0.c, "tau30_2026")?.is_null(), format!("{}", r0.tau));
    t.session(&mut r0, day, Some("13:40"), "15:00", 6.5, 1.0)?;
    let full = strength_of(&r0, day)?.ok_or("no strength in the plain session")?;
    let k_mid = 2.45 / full;
    // r2 with history: the 2026 value is computed from the sessions before 1 January and stored
    let (mut r1, db1) = t.seeded()?;
    r1.open_day(day)?;
    let before: Vec<f64> = t.strength.iter().filter(|x| x.0.as_str() < "2026-01-01").map(|x| x.1).collect();
    let want = engine::rolling_tau(&before).ok_or("no rolling value from the seed")?;
    t.check(
        "2026 threshold from the previous 1000 sessions",
        (r1.tau - want).abs() < 1e-12 && (want - 2.719).abs() < 0.002 && bot::kv(&r1.c, "tau30_2026")?.as_f64() == Some(want) && bot::kv(&r1.c, "today")?["tau"].as_f64() == Some(want),
        format!("{}", r1.tau),
    );
    // r3 a signal between the old fixed value and the new one: the old rule fires, the new one does not
    let (mut ra, _) = t.fresh()?;
    ra.open_day(day)?;
    t.session(&mut ra, day, Some("13:40"), "15:00", 6.5, k_mid)?;
    let sa = strength_of(&ra, day)?.unwrap_or(f64::NAN);
    let x1 = t.session(&mut r1, day, Some("13:40"), "15:00", 6.5, k_mid)?;
    let s1 = strength_of(&r1, day)?.unwrap_or(f64::NAN);
    t.check("strength between 2.191 and the 2026 value", engine::TAU30 < s1 && s1 < want && (s1 - sa).abs() < 1e-9, format!("{s1}"));
    t.check("old rule fires, rolling rule does not", exists(&ra.c, "select 1 from signals") && !exists(&r1.c, "select 1 from signals") && st(&r1)?.shares == 0, String::new());
    // r4 the close stores the day's strength for later years
    r1.close_day(&x1)?;
    let row: Option<(f64, String)> = r1.c.query_row("select s,src from strength where date='2026-11-09'", [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    t.check("close stores the day strength", row.as_ref().map_or(false, |r| (r.0 - s1).abs() < 1e-12 && r.1 == "live"), format!("{row:?}"));
    // r5 a strong signal still fires and buys on the next bar
    let (mut r2, _) = t.seeded()?;
    r2.open_day(day)?;
    t.session(&mut r2, day, Some("13:40"), "15:00", 6.5, 1.0)?;
    let sg: Option<(f64, f64)> = r2.c.query_row("select z30,oi30 from signals", [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    t.check("strong signal fires under the rolling rule", full > want && sg.map_or(false, |s| s.0.min(s.1) >= want) && st(&r2)?.shares > 0, format!("{full} {sg:?}"));
    // r6 first session of a new year: a new value from the sessions before 1 January (own rows included), the old year's value untouched
    r1.open_day("2027-01-04")?;
    let w27 = engine::rolling_tau(&strengths_before(&r1, "2027-01-01")?).ok_or("no 2027 value")?;
    t.check(
        "2027 value set on the first session of 2027",
        (r1.tau - w27).abs() < 1e-12 && bot::kv(&r1.c, "tau30_2027")?.as_f64() == Some(w27) && bot::kv(&r1.c, "tau30_2026")?.as_f64() == Some(want) && w27 != want,
        format!("{} {want}", r1.tau),
    );
    r1.open_day("2027-01-05")?;
    t.check("value kept for the rest of the year", r1.tau == w27, String::new());
    // r7 a restart in the middle of the year reads the stored value even when history has changed
    r1.c.execute("insert or replace into strength values('2026-12-30', 99, 'live')", [])?;
    let mut r1b = t.open(&db1)?;
    r1b.open_day("2027-01-06")?;
    let fresh_value = engine::rolling_tau(&strengths_before(&r1b, "2027-01-01")?).unwrap_or(f64::NAN);
    t.check("restart reads the stored value, not a recomputed one", r1b.tau == w27 && fresh_value != w27, format!("{} {fresh_value}", r1b.tau));
    let h = page::render(&r1.c)?;
    t.check("page shows the threshold in force", h.contains(&format!("{w27:.2}")) && h.contains("按年滚动"), String::new());

    for (name, bot) in [("b", &b), ("b2", &b2), ("b3", &b3), ("b4", &b4), ("b5", &b5), ("c1", &c1), ("c4", &c4), ("c5", &c5), ("c6", &c6), ("r0", &r0), ("ra", &ra), ("r1", &r1), ("r2", &r2)] {
        dump.insert(name.to_string(), dump_bot(bot)?);
    }
    Ok(())
}

/// the `selftest` command; `--dump FILE` also writes the final state of every simulated account as JSON
pub fn run(args: &[String]) -> i32 {
    let dir = std::env::temp_dir().join(format!("if-follow-selftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {e}", dir.display());
        return 1;
    }
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap_or(Value::Null);
    let strength: Value = serde_json::from_str(STRENGTH).unwrap_or(Value::Null);
    let mut t = T {
        world: Rc::new(RefCell::new(World { mode: "mid", ..Default::default() })),
        dir: dir.clone(),
        count: 0,
        ok: 0,
        bad: Vec::new(),
        seed_days: fixture["days"].as_array().cloned().unwrap_or_default(),
        strength: strength["rows"].as_array().map(|a| a.iter().filter_map(|r| Some((r.get(0)?.as_str()?.to_string(), r.get(1)?.as_f64()?))).collect()).unwrap_or_default(),
        slots: engine::slots(),
    };
    let mut dump = serde_json::Map::new();
    let r = scenarios(&mut t, &mut dump);
    if let Some(p) = args.iter().position(|a| a == "--dump") {
        if let Some(f) = args.get(p + 1) {
            let _ = std::fs::write(f, Value::Object(dump).to_string());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    match r {
        Err(e) => {
            println!("self-test stopped: {e}");
            1
        }
        Ok(()) if t.bad.is_empty() => {
            println!("all passed {}", t.ok);
            0
        }
        Ok(()) => {
            println!("FAILED {} of {}: {:?}", t.bad.len(), t.ok + t.bad.len(), t.bad);
            1
        }
    }
}
