//! Static status page of the two paper accounts (stock basket = main, 510500 = control). Written atomically.
use crate::bot::{kv, START_CASH};
use crate::clock::{self, Bj};
use crate::conf::R;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

const CSS: &str = r#"
:root{--bg:#f7f7f4;--card:#fff;--ink:#1d1f21;--mute:#666b70;--line:#e3e2dc;--up:#c0392b;--down:#1e8449;--warn:#a86400;--accent:#1f5fa8}
@media (prefers-color-scheme:dark){:root{--bg:#16181a;--card:#1f2225;--ink:#e8e8e6;--mute:#9aa0a6;--line:#33373b;--up:#ec7063;--down:#58d68d;--warn:#e0a84a;--accent:#7fb0e6}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--ink);font:15px/1.55 -apple-system,"PingFang SC","Microsoft YaHei",sans-serif}
main{max-width:1040px;margin:0 auto;padding:20px 16px 48px}h1{font-size:22px;margin:0 0 4px}h2{font-size:16px;margin:28px 0 8px}
.sub{color:var(--mute);font-size:13px}.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(170px,1fr));gap:10px;margin-top:16px}
.tile{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:12px 14px}.tile b{display:block;font-size:21px;font-weight:600;margin-top:2px;font-variant-numeric:tabular-nums}
.tile span{color:var(--mute);font-size:13px}.note{background:var(--card);border:1px solid var(--line);border-left:3px solid var(--accent);border-radius:6px;padding:10px 14px;margin-top:14px}
.bad{border-left-color:var(--up)}.wrap{overflow-x:auto;background:var(--card);border:1px solid var(--line);border-radius:8px}table{border-collapse:collapse;width:100%;font-variant-numeric:tabular-nums}
th,td{padding:7px 12px;border-bottom:1px solid var(--line);text-align:right;white-space:nowrap;font-size:14px}th{color:var(--mute);font-weight:500}
th:first-child,td:first-child,td.l,th.l{text-align:left}tr:last-child td{border-bottom:0}.up{color:var(--up)}.down{color:var(--down)}.warn{color:var(--warn)}.hit{font-weight:600;color:var(--accent)}.empty{color:var(--mute);padding:12px 14px}
.tile span.up{color:var(--up)}.tile span.down{color:var(--down)}.small{font-size:13px;color:var(--mute);margin:6px 2px 0}
"#;

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

/// 1234567.891 -> "1,234,567.89"
pub fn commas(x: f64, n: usize) -> String {
    let s = format!("{x:.n$}");
    let (sign, body) = match s.strip_prefix('-') {
        Some(b) => ("-", b),
        None => ("", s.as_str()),
    };
    let (int, frac) = match body.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (body, None),
    };
    let mut out = String::new();
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    match frac {
        Some(f) => format!("{sign}{out}.{f}"),
        None => format!("{sign}{out}"),
    }
}

fn num(x: Option<f64>, n: usize) -> String {
    match x {
        Some(v) => commas(v, n),
        None => "—".to_string(),
    }
}

fn cls(x: f64) -> &'static str {
    if x > 0.0 {
        "up"
    } else if x < 0.0 {
        "down"
    } else {
        ""
    }
}

fn pct(x: Option<f64>, n: usize) -> String {
    match x {
        Some(v) => format!("<span class=\"{}\">{v:+.n$}%</span>", cls(v)),
        None => "—".to_string(),
    }
}

fn table(head: &[&str], rows: &[Vec<String>], left: &[usize]) -> String {
    if rows.is_empty() {
        return "<div class=\"wrap\"><div class=\"empty\">暂无记录</div></div>".to_string();
    }
    let mut h = String::new();
    for (i, x) in head.iter().enumerate() {
        h.push_str(&if left.contains(&i) { format!("<th class=\"l\">{x}</th>") } else { format!("<th>{x}</th>") });
    }
    let mut b = String::new();
    for r in rows {
        b.push_str("<tr>");
        for (i, x) in r.iter().enumerate() {
            b.push_str(&if left.contains(&i) { format!("<td class=\"l\">{x}</td>") } else { format!("<td>{x}</td>") });
        }
        b.push_str("</tr>");
    }
    format!("<div class=\"wrap\"><table><thead><tr>{h}</tr></thead><tbody>{b}</tbody></table></div>")
}

fn tag_cn(t: Option<&str>) -> &str {
    match t {
        Some("high") => "高位",
        Some("mid") => "中位",
        Some("low") => "低位",
        Some(x) => x,
        None => "未知",
    }
}

fn short(code: &str) -> &str {
    &code[..code.len().min(6)]
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str())
}

fn f(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64())
}

type Row8 = (String, String, Option<f64>, Option<f64>, Option<f64>, Option<String>, Option<String>, Option<f64>);

pub fn render(c: &Connection) -> R<String> {
    let now = Bj::now();
    let cash = kv(c, "cash")?.as_f64().unwrap_or(0.0);
    let n = kv(c, "shares")?.as_i64().unwrap_or(0);
    let hb = kv(c, "heartbeat")?;
    let td = kv(c, "today")?;
    let entry = kv(c, "entry")?;
    let ps = kv(c, "pending_sell")?;
    let pb = kv(c, "pending_buy")?;
    let px = f(&hb, "etf");
    let nav = cash + n as f64 * px.unwrap_or(0.0);
    let ret = (nav / START_CASH - 1.0) * 100.0;
    // ---- stock basket
    let ccash = kv(c, "combo_cash")?.as_f64().unwrap_or(START_CASH);
    let pos = kv(c, "combo_pos")?.as_object().cloned().unwrap_or_default();
    let cpx = kv(c, "combo_px")?;
    let cps = kv(c, "combo_pending_sell")?;
    let cpb = kv(c, "combo_pending_buy")?;
    let meta = kv(c, "combo_list_meta")?;
    let ct = kv(c, "combo_today")?;
    let df = kv(c, "combo_sell_close")?;
    let today = s(&td, "date");
    let df_codes: Vec<&str> = if s(&df, "date").is_some() && s(&df, "date") == today { df.get("codes").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default() } else { Vec::new() };
    let mut mv = 0.0;
    let mut prows: Vec<Vec<String>> = Vec::new();
    for (k, h) in &pos {
        let p = cpx.get(k).cloned().unwrap_or(Value::Null);
        let price = f(h, "price").unwrap_or(0.0);
        let shares = h.get("shares").and_then(|x| x.as_i64()).unwrap_or(0);
        let last = f(&p, "px").filter(|v| *v != 0.0).unwrap_or(price);
        let prev = f(&p, "prev").filter(|v| *v != 0.0);
        mv += shares as f64 * last;
        prows.push(vec![
            format!("{} {}", short(k), esc(s(h, "name").unwrap_or(""))),
            commas(shares as f64, 0),
            num(Some(price), 2),
            s(h, "date").unwrap_or("").to_string(),
            num(Some(last), 2),
            match prev {
                Some(pv) => pct(Some((last / pv - 1.0) * 100.0), 2),
                None => "—".into(),
            },
            pct(if price != 0.0 { Some((last / price - 1.0) * 100.0) } else { None }, 2),
            num(Some(shares as f64 * last), 0),
            if df_codes.contains(&k.as_str()) { "收盘卖出".into() } else { String::new() },
        ]);
    }
    let cnav = ccash + mv;
    let cret = (cnav / START_CASH - 1.0) * 100.0;
    let fresh = s(&hb, "ts").and_then(clock::stamp_unix).map(|t| now.unix - t);
    let tag = s(&td, "tag");
    let lv = f(&td, "level");
    let gate = match tag {
        Some("high") => "高位：提示只记录，不开仓",
        Some("mid") => "中位：提示后买入",
        Some("low") => "低位：提示后买入",
        _ => "位置数据未就绪",
    };
    let action = if !ps.is_null() || !cps.is_null() {
        "510500 收盘已跌破 5 日线，下一交易日开盘卖出（个股组合和 510500 同时卖）".to_string()
    } else if !pb.is_null() || !cpb.is_null() {
        let at = s(&pb, "at").or_else(|| s(&cpb, "at")).unwrap_or("");
        format!("等待 {at} 这根 K 线收盘买入：个股组合买名单前 20 只，对照账户买 510500")
    } else if n != 0 || !pos.is_empty() {
        match s(&entry, "date") {
            Some(d) => format!("持仓中（{d} 买入），等待 510500 收盘跌破 5 日线"),
            None => "持仓中，等待 510500 收盘跌破 5 日线".to_string(),
        }
    } else {
        "空仓，等待 13:05–14:30 的提示".to_string()
    };
    let sig: Vec<Row8> = {
        let mut st = c.prepare("select date,hm,z30,oi30,level,tag,action,etf from signals order by date desc limit 60")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?.collect::<Result<_, _>>()?;
        v
    };
    type Tr = (String, String, String, f64, i64, f64, f64, Option<String>);
    let tr: Vec<Tr> = {
        let mut st = c.prepare("select date,time,side,price,shares,fee,cash,note from trades order by id desc limit 60")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?.collect::<Result<_, _>>()?;
        v
    };
    // date -> (close, nav, note)
    let nv: HashMap<String, (f64, f64, Option<String>)> = {
        let mut st = c.prepare("select date,close,nav,note from nav order by date desc limit 60")?;
        let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?.collect::<Result<_, _>>()?;
        v
    };
    type Ctr = (String, String, String, String, Option<String>, f64, i64, f64, f64, Option<String>);
    let ctr: Vec<Ctr> = {
        let mut st = c.prepare("select date,time,side,code,name,price,shares,fee,cash,note from combo_trades order by id desc limit 120")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))?.collect::<Result<_, _>>()?;
        v
    };
    // date -> (nav, note)
    let cnv: HashMap<String, (f64, Option<String>)> = {
        let mut st = c.prepare("select date,nav,note from combo_nav order by date desc limit 60")?;
        let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?.collect::<Result<_, _>>()?;
        v
    };
    type Br = (String, Option<f64>, Option<f64>, Option<f64>, Option<f64>);
    let bars: Vec<Br> = match today {
        Some(d) => {
            let mut st = c.prepare("select hm,c,oi,z30,oi30 from bars where date=? and hm>='13:05' and hm<='14:30' order by hm desc")?;
            let v = st.query_map([d], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
            v
        }
        None => Vec::new(),
    };
    let ev: Vec<(String, String, String)> = {
        let mut st = c.prepare("select ts,kind,msg from events where kind in ('fault','error','warn') order by ts desc limit 8")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        v
    };
    // ---- list for the next entry
    let ld = s(&meta, "data_date");
    let mut lrows: Vec<Vec<String>> = Vec::new();
    if let Some(ld) = ld {
        let mut st = c.prepare("select ord,code,name,tail_prob,score_rank,close,limit_up,ret20,turnover20,role from combo_list where data_date=? and ord<=30 order by ord")?;
        let mut q = st.query([ld])?;
        while let Some(r) = q.next()? {
            let (o, code, name, p, sr, cl, up, r20, tv, role): (i64, String, Option<String>, f64, i64, f64, f64, f64, f64, Option<String>) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?);
            lrows.push(vec![
                o.to_string(),
                format!("{} {}", short(&code), esc(&name.unwrap_or_default())),
                if role.as_deref() == Some("BUY") { "<span class=\"hit\">买入</span>".into() } else { "替补".into() },
                num(Some(cl), 2),
                num(Some(up), 2),
                pct(Some(r20 * 100.0), 1),
                num(Some(tv / 1e8), 2),
                sr.to_string(),
                format!("{:.2}%", p * 100.0),
            ]);
        }
    }
    let th = f(&td, "tau").filter(|v| *v != 0.0).unwrap_or(2.191);
    let cell = |v: Option<f64>| match v {
        None => "—".to_string(),
        Some(v) if v >= th => format!("<span class=\"hit\">{v:.2}</span>"),
        Some(v) => format!("{v:.2}"),
    };
    let zrows: Vec<Vec<String>> = bars
        .iter()
        .map(|(hm, cl, oi, z, o)| {
            let hit = matches!((z, o), (Some(z), Some(o)) if *z >= th && *o >= th);
            vec![hm.clone(), num(*cl, 1), num(*oi, 0), cell(*z), cell(*o), if hit { "<span class=\"hit\">满足</span>".into() } else { String::new() }]
        })
        .collect();
    let srows: Vec<Vec<String>> = sig
        .iter()
        .map(|(a, b, z, o, l, t, x, e)| vec![a.clone(), b.clone(), num(*z, 2), num(*o, 2), num(*l, 2), tag_cn(t.as_deref()).to_string(), esc(x.as_deref().unwrap_or("")), num(*e, 3)])
        .collect();
    let side = |x: &str| if x == "buy" { "买入".to_string() } else { "卖出".to_string() };
    let trows: Vec<Vec<String>> = tr
        .iter()
        .map(|(a, b, sd, p, q, fe, k, m)| vec![a.clone(), b.clone(), side(sd), num(Some(*p), 3), commas(*q as f64, 0), num(Some(*fe), 2), num(Some(*k), 2), esc(m.as_deref().unwrap_or(""))])
        .collect();
    let crows: Vec<Vec<String>> = ctr
        .iter()
        .map(|(a, b, sd, code, nm, p, q, fe, k, m)| {
            vec![
                a.clone(),
                b.clone(),
                side(sd),
                format!("{} {}", short(code), esc(nm.as_deref().unwrap_or(""))),
                num(Some(*p), 2),
                commas(*q as f64, 0),
                num(Some(p * *q as f64), 0),
                num(Some(*fe), 2),
                num(Some(*k), 2),
                esc(m.as_deref().unwrap_or("")),
            ]
        })
        .collect();
    let dates: BTreeSet<&String> = nv.keys().chain(cnv.keys()).collect();
    let mut nrows: Vec<Vec<String>> = Vec::new();
    for a in dates.iter().rev().take(40) {
        let x = cnv.get(*a);
        let y = nv.get(*a);
        let note = format!("{} {}", x.and_then(|v| v.1.clone()).unwrap_or_default(), y.and_then(|v| v.2.clone()).unwrap_or_default());
        nrows.push(vec![
            (*a).clone(),
            num(x.map(|v| v.0), 2),
            pct(x.map(|v| (v.0 / START_CASH - 1.0) * 100.0), 2),
            num(y.map(|v| v.1), 2),
            pct(y.map(|v| (v.1 / START_CASH - 1.0) * 100.0), 2),
            match (x, y) {
                (Some(x), Some(y)) => pct(Some((x.0 - y.1) / START_CASH * 100.0), 2),
                _ => "—".into(),
            },
            num(y.map(|v| v.0), 3),
            esc(note.trim()),
        ]);
    }
    let erows: Vec<Vec<String>> = ev.iter().map(|(a, b, m)| vec![a.clone(), b.clone(), esc(&m.chars().take(110).collect::<String>())]).collect();
    let hm = now.hm();
    let in_session = ("09:30" <= hm.as_str() && hm.as_str() <= "11:30") || ("13:00" <= hm.as_str() && hm.as_str() <= "15:00");
    let stale = matches!(fresh, Some(x) if x > 120) && now.weekday() < 5 && in_session;
    let lnote = match ld {
        Some(ld) => format!(
            "数据截至 {ld} 收盘，{} 生成，模型重训日 {}，可选股票 {} 只。",
            s(&meta, "made").unwrap_or(""),
            s(&meta, "model").unwrap_or("—"),
            meta.get("eligible").and_then(|x| x.as_i64()).map(|x| x.to_string()).unwrap_or_else(|| "—".into())
        ),
        None => "名单尚未生成。".to_string(),
    };
    let lwarn = if ct.get("stale").and_then(|x| x.as_bool()) == Some(true) && s(&ct, "date").is_some() && s(&ct, "date") == today {
        format!("<div class=\"note bad\">今天使用的名单数据截至 {}，不是上一交易日的最新名单；如有提示仍按这份名单买入。</div>", s(&ct, "list_date").unwrap_or("—"))
    } else {
        String::new()
    };
    let started = kv(c, "started")?.as_str().map(|x| x[..x.len().min(10)].to_string()).unwrap_or_else(|| "—".into());
    let mut h = String::with_capacity(32768);
    h.push_str(&format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta http-equiv=\"refresh\" content=\"60\"><title>IF 跟随模拟盘</title><style>{CSS}</style></head><body><main>\n"
    ));
    h.push_str(&format!(
        "<h1>IF 跟随模拟盘</h1><div class=\"sub\">模拟交易，不是真实成交，也不构成投资建议。页面生成于 {}（北京时间），行情时间 {}。</div>\n",
        now.stamp(),
        s(&hb, "qt").unwrap_or("—")
    ));
    if stale {
        h.push_str("<div class=\"note bad\">行情已超过 2 分钟没有更新，当前信号和成交暂停。</div>\n");
    }
    // a basket sale due at today's open that is not booked yet (quote outage or suspended names): say so instead of "next session"
    let waiting_close: Vec<&str> = if s(&df, "date") == today { df.get("codes").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default() } else { Vec::new() };
    let overdue = match (cps.as_str(), today) {
        (Some(p), Some(t)) if p < t && t == now.date().as_str() && hm.as_str() >= "09:31" => pos.keys().filter(|k| !waiting_close.contains(&k.as_str())).count(),
        _ => 0,
    };
    if overdue > 0 {
        h.push_str(&format!(
            "<div class=\"note bad\">个股组合今天应按开盘价卖出，还有 {overdue} 只没有记成交（行情没有取到，或个股没有开盘成交）。程序每 30 秒重试一次，成交价仍是当天的开盘价。</div>\n"
        ));
    }
    h.push_str("<div class=\"grid\">\n");
    h.push_str(&format!("<div class=\"tile\"><span>个股组合净值（主账户）</span><b>{}</b><span class=\"{}\">{cret:+.2}%（起始 200,000）</span></div>\n", commas(cnav, 2), cls(cret)));
    h.push_str(&format!(
        "<div class=\"tile\"><span>510500 净值（对照）</span><b>{}</b><span class=\"{}\">{ret:+.2}%，{}，现价 {}</span></div>\n",
        commas(nav, 2),
        cls(ret),
        if n != 0 { format!("{} 股", commas(n as f64, 0)) } else { "空仓".to_string() },
        num(px, 3)
    ));
    h.push_str(&format!(
        "<div class=\"tile\"><span>今日位置（{} 收盘）</span><b>{} {}</b><span>中证 500，1000 日分位</span></div>\n",
        s(&td, "level_date").unwrap_or("—"),
        tag_cn(tag),
        num(lv, 2)
    ));
    h.push_str(&format!(
        "<div class=\"tile\"><span>IF 合约</span><b>{}</b><span>现价 {}，持仓 {}</span></div>\n</div>\n",
        s(&hb, "contract").unwrap_or("—"),
        num(f(&hb, "c"), 1),
        num(f(&hb, "oi"), 0)
    ));
    h.push_str(&format!("<div class=\"note\"><b>当前状态：</b>{}。{}。</div>\n", esc(&action), esc(gate)));
    h.push_str(&format!("<h2>个股组合持仓（现金 {}）</h2>{}\n", commas(ccash, 2), table(&["股票", "股数", "买入价", "买入日", "现价", "今日", "持仓盈亏", "市值", ""], &prows, &[0])));
    h.push_str(&format!(
        "<h2>下一次提示时买入的名单</h2>{lwarn}{}\n",
        table(&["顺序", "股票", "角色", "收盘", "涨停价", "20 日涨幅", "20 日成交额（亿）", "打分名次", "暴涨概率"], &lrows, &[1])
    ));
    h.push_str(&format!(
        "<div class=\"small\">{lnote}出现提示且位置不在高位时，按顺序买前 20 只，各占约二十分之一（按剩余现金均分，100 股整数倍）；买入那一刻停牌、无成交或涨停的跳过，由下一只替补。</div>\n"
    ));
    h.push_str(&format!("<h2>今日 IF 30 分钟信号（13:05–14:30，两项都 ≥{th:.2} 才提示）</h2>{}\n", table(&["时间", "IF 收盘", "持仓", "价格 z", "持仓 z", ""], &zrows, &[0])));
    h.push_str(&format!("<h2>提示记录</h2>{}\n", table(&["日期", "时间", "价格 z", "持仓 z", "分位", "位置", "处理", "510500"], &srows, &[0, 6])));
    h.push_str(&format!("<h2>每日净值</h2>{}\n", table(&["日期", "个股组合", "累计", "510500 对照", "累计", "领先", "510500 收盘", "备注"], &nrows, &[0, 7])));
    h.push_str(&format!("<h2>个股组合成交</h2>{}\n", table(&["日期", "时间", "方向", "股票", "价格", "股数", "金额", "费用", "成交后现金", "备注"], &crows, &[0, 3, 9])));
    h.push_str(&format!("<h2>510500 对照账户成交</h2>{}\n", table(&["日期", "时间", "方向", "价格", "股数", "费用", "成交后现金", "备注"], &trows, &[0, 7])));
    h.push_str(&format!(
        "<h2>规则</h2><div class=\"note\"><b>信号和出场（两个账户相同）：</b>13:05–14:30，IF 最近 30 分钟价格 z 和持仓 z 都达到当年阈值（现为 {th:.2}）时提示，当日只取第一次。阈值每年第一个交易日重算一次：取此前 1000 个交易日里信号强度排在前 4% 的分界值，全年不变（按年滚动）。中证 500 前一日收盘的 1000 日分位高于 2/3 不开仓。提示后下一根 5 分钟收盘买入，510500 收盘低于 5 日线后次日开盘卖出。\n"
    ));
    h.push_str("<br><b>个股组合（主账户）：</b>每晚用全市场日线给股票打分，取打分前 50 只，再按暴涨概率取前 20 只，等权买入；个股开盘跌停的改在当日收盘卖，停牌的等复牌。权重用全部历史数据估计，每年 1 月和 7 月的第一个交易日重训。单边成本 0.15%，100 股整数倍，现金不计利息。\n");
    h.push_str("<br><b>510500 对照账户：</b>同一信号全仓买 510500，单边成本 0.05%。\n");
    h.push_str(&format!("<br><b>账本说明：</b>本机两个账户自 {started} 起各以 200,000 现金开始实时模拟。\n"));
    h.push_str("<br><b>回测：</b>个股组合 84 笔（2017-05 至 2025-07，每次预测都只用当时之前的数据）：买 20 只每笔 1.83%，同期 510500 每笔 1.00%；年化 17.7%，夏普 1.41，最大回撤 −11.7%；2017 年跑输 510500；领先 510500 的部分约 45% 来自最好的 3 笔交易，一半左右的交易不赚钱。510500 规则本身回测 2015-01 至 2026-10：年化 6.44%，夏普 0.83，最大回撤 −10.7%。两者都是事后挑选的结果，未通过验收，实盘预期应明显低于回测。</div>\n");
    h.push_str(&format!("<h2>数据异常</h2>{}\n</main></body></html>", table(&["时间", "类型", "内容"], &erows, &[0, 2])));
    Ok(h)
}

pub fn write(c: &Connection, web: &Path) -> R<()> {
    std::fs::create_dir_all(web)?;
    let p = web.join("index.html");
    let t = web.join("index.html.tmp");
    std::fs::write(&t, render(c)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&t, std::fs::Permissions::from_mode(0o644));
    }
    std::fs::rename(&t, &p)?;
    Ok(())
}
