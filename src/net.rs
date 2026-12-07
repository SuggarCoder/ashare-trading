//! Market data over HTTP. Only instrument codes are sent.
use crate::conf::R;
use crate::engine;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Quote {
    pub day: String,
    pub qt: String,
    pub c: f64,
    pub oi: f64,
    pub pc: f64,
    pub poi: f64,
    pub eday: String,
    pub eqt: String,
    pub eopen: f64,
    pub etf: f64,
    pub idx: f64,
}

#[derive(Clone, Debug)]
pub struct StockQuote {
    pub name: String,
    pub open: f64,
    pub prev: f64,
    pub px: f64,
    pub ask: f64,
    pub day: String,
    pub qt: String,
}

/// what the daemon needs from the outside world; the self-test replaces it
pub trait Feed {
    fn quotes(&mut self, contract: &str) -> R<Quote>;
    fn stock_quotes(&mut self, codes: &[String]) -> R<HashMap<String, StockQuote>>;
    /// (date, close) of daily bars, oldest first
    fn daily(&mut self, sym: &str, n: usize) -> R<Vec<(String, f64)>>;
    /// 5-minute bars of one day from the K-line endpoint, if it answers
    fn history_bars(&mut self, contract: &str, day: &str) -> R<Option<Vec<engine::Bar>>>;
    fn pause(&mut self, secs: f64);
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(8)).build()
}

pub fn get_bytes(agent: &ureq::Agent, url: &str, timeout: u64) -> R<Vec<u8>> {
    let resp = agent
        .get(url)
        .timeout(Duration::from_secs(timeout))
        .set("User-Agent", "Mozilla/5.0")
        .set("Referer", "https://finance.sina.com.cn/")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("HTTP {code}"),
            other => format!("transport: {other}"),
        })?;
    let mut buf = Vec::new();
    resp.into_reader().take(64 << 20).read_to_end(&mut buf)?;
    Ok(buf)
}

pub fn gbk(b: &[u8]) -> String {
    encoding_rs::GBK.decode(b).0.into_owned()
}

pub fn utf8(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// several tries with growing pauses; None when every try failed
pub fn get_retry(agent: &ureq::Agent, url: &str, tries: u32) -> Option<Vec<u8>> {
    for k in 0..tries {
        match get_bytes(agent, url, 20) {
            Ok(b) => return Some(b),
            Err(_) => std::thread::sleep(Duration::from_secs(1 + 2 * k as u64)),
        }
    }
    None
}

/// `var hq_str_KEY="VALUE";` lines of a Sina quote answer
pub fn parse_hq(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(p) = rest.find("hq_str_") {
        rest = &rest[p + 7..];
        let Some(eq) = rest.find("=\"") else { break };
        let key = &rest[..eq];
        let after = &rest[eq + 2..];
        let Some(end) = after.find('"') else { break };
        if key.chars().all(|c| c.is_alphanumeric() || c == '_') {
            out.push((key.to_string(), after[..end].to_string()));
        }
        rest = &after[end..];
    }
    out
}

fn num(f: &[&str], i: usize) -> R<f64> {
    let s = f.get(i).ok_or_else(|| format!("field {i} missing"))?;
    Ok(s.trim().parse::<f64>().map_err(|_| format!("field {i} is not a number: {s:?}"))?)
}

fn text(f: &[&str], i: usize) -> R<String> {
    Ok(f.get(i).ok_or_else(|| format!("field {i} missing"))?.to_string())
}

/// 300518.SZ -> sz300518
pub fn sym(code: &str) -> String {
    let n = code.len();
    if n < 9 {
        return code.to_lowercase();
    }
    format!("{}{}", code[n - 2..].to_lowercase(), &code[..6])
}

pub fn parse_quotes(body: &str, contract: &str) -> R<Quote> {
    let v: HashMap<String, String> = parse_hq(body).into_iter().collect();
    let get = |k: &str| v.get(k).ok_or_else(|| format!("{k} missing in the answer"));
    let fs = get(&format!("nf_{contract}"))?;
    let es = get("sh510500")?;
    let is = get("sh000905")?;
    let f: Vec<&str> = fs.split(',').collect();
    let e: Vec<&str> = es.split(',').collect();
    let i: Vec<&str> = is.split(',').collect();
    Ok(Quote {
        day: text(&f, 36)?,
        qt: text(&f, 37)?,
        c: num(&f, 3)?,
        oi: num(&f, 6)?,
        pc: num(&f, 13)?,
        poi: num(&f, 15)?,
        eday: text(&e, 30)?,
        eqt: text(&e, 31)?,
        eopen: num(&e, 1)?,
        etf: num(&e, 3)?,
        idx: num(&i, 3)?,
    })
}

pub fn parse_stock_quotes(body: &str, codes: &[String]) -> HashMap<String, StockQuote> {
    let syms: HashMap<String, &String> = codes.iter().map(|c| (sym(c), c)).collect();
    let mut out = HashMap::new();
    for (k, v) in parse_hq(body) {
        let f: Vec<&str> = v.split(',').collect();
        let Some(code) = syms.get(&k) else { continue };
        if f.len() <= 31 {
            continue;
        }
        let p = |i: usize| f[i].trim().parse::<f64>();
        if let (Ok(open), Ok(prev), Ok(px), Ok(ask)) = (p(1), p(2), p(3), p(7)) {
            out.insert((*code).clone(), StockQuote { name: f[0].to_string(), open, prev, px, ask, day: f[30].to_string(), qt: f[31].to_string() });
        }
    }
    out
}

/// the JSON array inside a JSONP answer `name=([...]);`
pub fn jsonp_array(s: &str) -> Option<Value> {
    let a = s.find("([")?;
    let b = s.rfind("])")?;
    if b <= a {
        return None;
    }
    serde_json::from_str(&s[a + 1..=b]).ok()
}

fn vnum(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// (date, hm, close, open interest) of every bar of the Sina 5-minute K-line of a futures contract
pub fn kline_rows(agent: &ureq::Agent, contract: &str, timeout: u64) -> R<Vec<(String, String, f64, f64)>> {
    let url = format!("https://stock2.finance.sina.com.cn/futures/api/jsonp.php/var%20_x=/InnerFuturesNewService.getFewMinLine?symbol={contract}&type=5");
    let s = utf8(&get_bytes(agent, &url, timeout)?);
    let arr = jsonp_array(&s).ok_or("no K-line in the answer")?;
    let mut out = Vec::new();
    for r in arr.as_array().ok_or("K-line is not a list")? {
        let d = r.get("d").and_then(|x| x.as_str()).unwrap_or("");
        if d.len() < 16 {
            continue;
        }
        if let (Some(c), Some(p)) = (r.get("c").and_then(vnum), r.get("p").and_then(vnum)) {
            out.push((d[..10].to_string(), d[11..16].to_string(), c, p));
        }
    }
    Ok(out)
}

/// (date, close) from Tencent daily bars, oldest first
pub fn tencent_daily(agent: &ureq::Agent, sym: &str, n: usize, timeout: u64) -> R<Vec<(String, f64)>> {
    let url = format!("https://web.ifzq.gtimg.cn/appstock/app/fqkline/get?param={sym},day,,,{n},qfq");
    let j: Value = serde_json::from_slice(&get_bytes(agent, &url, timeout)?)?;
    let d = j.get("data").and_then(|x| x.get(sym)).ok_or("no data in the answer")?;
    let k = match d.get("qfqday").and_then(|x| x.as_array()).filter(|x| !x.is_empty()) {
        Some(x) => x,
        None => d.get("day").and_then(|x| x.as_array()).ok_or("no daily bars in the answer")?,
    };
    let mut out = Vec::with_capacity(k.len());
    for r in k {
        let date = r.get(0).and_then(|x| x.as_str()).ok_or("bad bar")?;
        let close = r.get(2).and_then(vnum).ok_or("bad bar")?;
        out.push((date.to_string(), close));
    }
    Ok(out)
}

/// the real feed
pub struct Live {
    agent: ureq::Agent,
}

impl Live {
    pub fn new() -> Live {
        Live { agent: agent() }
    }
}

impl Feed for Live {
    fn quotes(&mut self, contract: &str) -> R<Quote> {
        let url = format!("https://hq.sinajs.cn/list=nf_{contract},sh510500,sh000905");
        parse_quotes(&gbk(&get_bytes(&self.agent, &url, 6)?), contract)
    }

    fn stock_quotes(&mut self, codes: &[String]) -> R<HashMap<String, StockQuote>> {
        if codes.is_empty() {
            return Ok(HashMap::new());
        }
        let list: Vec<String> = codes.iter().map(|c| sym(c)).collect();
        let url = format!("https://hq.sinajs.cn/list={}", list.join(","));
        Ok(parse_stock_quotes(&gbk(&get_bytes(&self.agent, &url, 6)?), codes))
    }

    fn daily(&mut self, sym: &str, n: usize) -> R<Vec<(String, f64)>> {
        tencent_daily(&self.agent, sym, n, 12)
    }

    fn history_bars(&mut self, contract: &str, day: &str) -> R<Option<Vec<engine::Bar>>> {
        let rows = kline_rows(&self.agent, contract, 12)?;
        Ok(Some(rows.into_iter().filter(|r| r.0 == day && engine::slot_index(&r.1).is_some()).map(|r| (r.1, r.2, r.3)).collect()))
    }

    fn pause(&mut self, secs: f64) {
        std::thread::sleep(Duration::from_secs_f64(secs));
    }
}
