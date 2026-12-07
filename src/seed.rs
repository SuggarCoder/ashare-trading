//! Seed data: loading the stock panel and the signal state into fresh databases, filling the futures days since the seed,
//! and writing a new seed from the databases of a running installation.
use crate::bot;
use crate::clock::{self, Bj};
use crate::conf::{self, R};
use crate::engine;
use crate::net;
use crate::panel;
use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const PART: usize = 45 * 1024 * 1024;

/// the pieces panel.npz.00, .01, ... read as one file
struct Parts {
    files: Vec<(PathBuf, u64, u64)>, // path, start, length
    total: u64,
    pos: u64,
    cur: Option<(usize, File)>,
}

impl Parts {
    fn open(dir: &Path) -> R<Parts> {
        let mut paths: Vec<PathBuf> = Vec::new();
        let one = dir.join("panel.npz");
        if one.exists() {
            paths.push(one);
        } else {
            for i in 0..100 {
                let p = dir.join(format!("panel.npz.{i:02}"));
                if !p.exists() {
                    break;
                }
                paths.push(p);
            }
        }
        if paths.is_empty() {
            return Err(format!("no panel.npz and no panel.npz.NN parts in {}", dir.display()).into());
        }
        let mut files = Vec::new();
        let mut total = 0u64;
        for p in paths {
            let len = std::fs::metadata(&p)?.len();
            files.push((p, total, len));
            total += len;
        }
        Ok(Parts { files, total, pos: 0, cur: None })
    }
}

impl Read for Parts {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.total || buf.is_empty() {
            return Ok(0);
        }
        let i = self.files.iter().position(|(_, s, l)| self.pos >= *s && self.pos < s + l).ok_or_else(|| io::Error::new(io::ErrorKind::Other, "offset outside the parts"))?;
        let (start, len) = (self.files[i].1, self.files[i].2);
        if self.cur.as_ref().map(|c| c.0) != Some(i) {
            self.cur = Some((i, File::open(&self.files[i].0)?));
        }
        let off = self.pos - start;
        let f = &mut self.cur.as_mut().unwrap().1;
        f.seek(SeekFrom::Start(off))?;
        let want = buf.len().min((len - off) as usize);
        let got = f.read(&mut buf[..want])?;
        self.pos += got as u64;
        Ok(got)
    }
}

impl Seek for Parts {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(x) => x as i128,
            SeekFrom::End(x) => self.total as i128 + x as i128,
            SeekFrom::Current(x) => self.pos as i128 + x as i128,
        };
        if p < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/// one array of a .npy stream, read in pieces
struct Npy<T: Read> {
    r: io::BufReader<T>,
    kind: u8,
    size: usize,
    pub len: usize,
}

impl<T: Read> Npy<T> {
    fn new(inner: T) -> R<Npy<T>> {
        let mut r = io::BufReader::with_capacity(1 << 20, inner);
        let mut head = [0u8; 8];
        r.read_exact(&mut head)?;
        if &head[..6] != b"\x93NUMPY" {
            return Err("not a numpy array".into());
        }
        let hl = if head[6] == 1 {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            u16::from_le_bytes(b) as usize
        } else {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            u32::from_le_bytes(b) as usize
        };
        let mut h = vec![0u8; hl];
        r.read_exact(&mut h)?;
        let h = String::from_utf8_lossy(&h).to_string();
        let field = |k: &str| -> Option<String> {
            let p = h.find(k)? + k.len();
            Some(h[p..].trim_start_matches([':', ' ']).to_string())
        };
        let descr = field("'descr'").ok_or("numpy header without descr")?;
        let descr = descr.trim_start_matches('\'');
        let d = &descr[..descr.find('\'').ok_or("bad descr")?];
        let b = d.as_bytes();
        if b.len() < 3 || (b[0] != b'<' && b[0] != b'|') {
            return Err(format!("unsupported numpy type {d}").into());
        }
        let size: usize = d[2..].parse()?;
        let shape = field("'shape'").ok_or("numpy header without shape")?;
        let inner = &shape[shape.find('(').ok_or("bad shape")? + 1..shape.find(')').ok_or("bad shape")?];
        let len: usize = inner.split(',').next().unwrap_or("").trim().parse()?;
        if !matches!((b[1], size), (b'i', 1 | 2 | 4 | 8) | (b'u', 1 | 2 | 4 | 8) | (b'f', 8)) {
            return Err(format!("unsupported numpy type {d}").into());
        }
        Ok(Npy { r, kind: b[1], size, len })
    }

    /// the next n values as f64 (integers of this file are far below 2^53)
    fn take(&mut self, n: usize, out: &mut Vec<f64>) -> R<()> {
        out.clear();
        let mut raw = vec![0u8; n * self.size];
        self.r.read_exact(&mut raw)?;
        for ch in raw.chunks_exact(self.size) {
            let v = match (self.kind, self.size) {
                (b'f', 8) => f64::from_le_bytes(ch.try_into().unwrap()),
                (b'i', 1) => ch[0] as i8 as f64,
                (b'i', 2) => i16::from_le_bytes(ch.try_into().unwrap()) as f64,
                (b'i', 4) => i32::from_le_bytes(ch.try_into().unwrap()) as f64,
                (b'i', 8) => i64::from_le_bytes(ch.try_into().unwrap()) as f64,
                (b'u', 1) => ch[0] as f64,
                (b'u', 2) => u16::from_le_bytes(ch.try_into().unwrap()) as f64,
                (b'u', 4) => u32::from_le_bytes(ch.try_into().unwrap()) as f64,
                _ => u64::from_le_bytes(ch.try_into().unwrap()) as f64,
            };
            out.push(v);
        }
        Ok(())
    }
}

fn sha_file(p: &Path) -> R<String> {
    let mut f = File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn verify(dir: &Path) -> R<usize> {
    let Ok(text) = std::fs::read_to_string(dir.join("SHA256SUMS")) else { return Ok(0) };
    let mut n = 0;
    for line in text.lines() {
        let Some((sum, name)) = line.split_once("  ") else { continue };
        let p = dir.join(name.trim());
        if !p.exists() {
            return Err(format!("seed file {} is missing (was the download interrupted?)", p.display()).into());
        }
        if sha_file(&p)? != sum.trim() {
            return Err(format!("seed file {} is damaged (checksum differs)", p.display()).into());
        }
        n += 1;
    }
    Ok(n)
}

fn strs(v: &Value, k: &str) -> R<Vec<String>> {
    Ok(v.get(k).and_then(|x| x.as_array()).ok_or_else(|| format!("meta.json has no {k}"))?.iter().map(|x| x.as_str().unwrap_or("").to_string()).collect())
}

fn is_st(name: &str) -> bool {
    name.contains("ST") || name.contains('退')
}

/// the `load-panel` command: one-time load of the stock panel into the basket database
pub fn load_panel(args: &[String]) -> R<()> {
    let dir = args.first().map(PathBuf::from).unwrap_or_else(|| conf::seed_dir().join("panel"));
    let mut c = panel::connect(&conf::panel_db())?;
    let have: i64 = c.query_row("select count(*) from daily", [], |r| r.get(0))?;
    if have > 0 {
        let (a, b): (String, String) = c.query_row("select min(date),max(date) from daily", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        println!("daily is not empty, nothing loaded: {have} rows {a} .. {b}");
        return Ok(());
    }
    let t0 = std::time::Instant::now();
    let checked = verify(&dir)?;
    println!("seed files checked: {checked}");
    let meta: Value = serde_json::from_slice(&std::fs::read(dir.join("meta.json"))?)?;
    let (dates, codes, names) = (strs(&meta, "dates")?, strs(&meta, "codes")?, strs(&meta, "names")?);
    let cols = ["di", "ci", "close", "pre_close", "amount", "adj_close", "adj_open", "src"];
    let mut arch = Vec::new();
    for _ in 0..cols.len() {
        arch.push(zip::ZipArchive::new(Parts::open(&dir)?)?);
    }
    let has_src = arch[0].file_names().any(|n| n == "src.npy");
    let ncol = if has_src { 8 } else { 7 };
    let mut rd = Vec::new();
    for (a, name) in arch.iter_mut().zip(cols.iter()).take(ncol) {
        rd.push(Npy::new(a.by_name(&format!("{name}.npy"))?)?);
    }
    let n = rd[0].len;
    if rd.iter().any(|r| r.len != n) {
        return Err("the arrays of the panel differ in length".into());
    }
    println!("rows {n} {} .. {}", dates.first().cloned().unwrap_or_default(), dates.last().cloned().unwrap_or_default());
    c.execute_batch("pragma synchronous=off; pragma journal_mode=memory;").ok();
    let mut ld = vec![-1i64; codes.len()];
    let mut la = vec![f64::NAN; codes.len()];
    let local_last = meta.get("local_last").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let step = 200_000usize;
    let mut buf: Vec<Vec<f64>> = vec![Vec::new(); ncol];
    let mut done = 0usize;
    while done < n {
        let m = step.min(n - done);
        for (r, b) in rd.iter_mut().zip(buf.iter_mut()) {
            r.take(m, b)?;
        }
        let tx = c.transaction()?;
        {
            let mut ins = tx.prepare("insert into daily values(?,?,?,?,?,?,?,?)")?;
            let nul = |x: f64| if x.is_nan() { None } else { Some(x) };
            for j in 0..m {
                let (d, k) = (buf[0][j] as usize, buf[1][j] as usize);
                let (date, code) = (dates.get(d).ok_or("date index outside meta.json")?, codes.get(k).ok_or("code index outside meta.json")?);
                let src = if has_src {
                    (buf[7][j] as u8 as char).to_string()
                } else if date.as_str() <= local_last.as_str() {
                    "r".to_string()
                } else {
                    "t".to_string()
                };
                ins.execute(params![date, code, nul(buf[2][j]), nul(buf[3][j]), nul(buf[4][j]), nul(buf[5][j]), nul(buf[6][j]), src])?;
                ld[k] = d as i64; // rows are in date order: the last write per code is its latest row
                la[k] = buf[5][j];
            }
        }
        tx.commit()?;
        done += m;
        if done % 2_000_000 < step {
            println!("  {done} rows {} s", t0.elapsed().as_secs());
        }
    }
    drop(rd);
    drop(arch);
    let uni: HashSet<String> = strs(&meta, "universe")?.into_iter().collect();
    let idx = |k: &str| -> R<Vec<usize>> { Ok(meta.get(k).and_then(|x| x.as_array()).ok_or_else(|| format!("meta.json has no {k}"))?.iter().map(|x| x.as_u64().unwrap_or(0) as usize).collect()) };
    let (sd, sc) = (idx("st_di")?, idx("st_ci")?);
    let stamp = Bj::now().stamp();
    let tx = c.transaction()?;
    {
        let mut flag = tx.prepare("insert or ignore into st_flag values(?,?)")?;
        for (a, b) in sd.iter().zip(sc.iter()) {
            if let (Some(d), Some(x)) = (dates.get(*a), codes.get(*b)) {
                flag.execute(params![d, x])?;
            }
        }
        let mut st = tx.prepare("replace into stock values(?,?,?,?,?,?,?)")?;
        for (j, code) in codes.iter().enumerate() {
            let name = names.get(j).cloned().unwrap_or_default();
            let last = if ld[j] >= 0 { dates.get(ld[j] as usize).cloned() } else { None };
            let adj = if ld[j] < 0 || la[j].is_nan() { None } else { Some(la[j]) };
            st.execute(params![code, name, is_st(&name) as i64, uni.contains(code) as i64, last, adj, stamp])?;
        }
    }
    tx.commit()?;
    let models: Value = serde_json::from_slice(&std::fs::read(dir.join("models.json"))?)?;
    for m in models.as_array().ok_or("models.json is not a list")? {
        let half = m.get("half").and_then(|x| x.as_str()).ok_or("a model without its half-year")?;
        panel::put_model(&c, m, half)?;
    }
    c.execute_batch("pragma synchronous=full; pragma journal_mode=delete;").ok();
    let (cnt, a, b): (i64, String, String) = c.query_row("select count(*),min(date),max(date) from daily", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let nst: i64 = c.query_row("select count(*) from st_flag", [], |r| r.get(0))?;
    let (ns, na, nt): (i64, i64, i64) = c.query_row("select count(*),sum(active),sum(st) from stock", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let halves: Vec<String> = {
        let mut st = c.prepare("select half||' '||refit||' '||train_rows from model order by half")?;
        let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        v
    };
    println!("daily {cnt} rows {a} .. {b} | st flags {nst} | stocks {ns} (active {na}, ST {nt}) | models {halves:?} | {} s", t0.elapsed().as_secs());
    Ok(())
}

/// the `init-state` command: cold start of the daemon's own database from seed/. Existing rows and values are kept.
pub fn init_state() -> R<()> {
    let c = bot::open_db(&conf::live_db())?;
    let seed: Value = serde_json::from_slice(&std::fs::read(conf::seed_dir().join("state_seed.json"))?)?;
    let strength: Value = serde_json::from_slice(&std::fs::read(conf::seed_dir().join("strength_seed.json"))?)?;
    for d in seed.get("days").and_then(|x| x.as_array()).ok_or("state_seed.json has no days")? {
        c.execute(
            "insert or ignore into days values(?,?,?,?,?)",
            params![d["date"].as_str(), d["contract"].as_str(), d["v2"].as_f64(), d["o2"].as_f64(), d["src"].as_str()],
        )?;
    }
    c.execute_batch("begin")?;
    for r in strength.get("rows").and_then(|x| x.as_array()).ok_or("strength_seed.json has no rows")? {
        c.execute("insert or ignore into strength values(?,?,'seed')", params![r[0].as_str(), r[1].as_f64()])?;
    }
    c.execute_batch("commit")?;
    for k in ["idx_closes", "etf_closes"] {
        if bot::kv(&c, k)?.is_null() {
            bot::setkv(&c, k, seed.get(k).cloned().unwrap_or(Value::Null))?;
        }
    }
    let year = Bj::now().date()[..4].to_string();
    let key = format!("tau30_{year}");
    if bot::kv(&c, &key)?.is_null() {
        let x: Vec<f64> = {
            let mut st = c.prepare("select s from strength where date<? order by date")?;
            let v = st.query_map([format!("{year}-01-01")], |r| r.get(0))?.collect::<Result<_, _>>()?;
            v
        };
        match engine::rolling_tau(&x) {
            Some(t) => bot::setkv(&c, &key, json!(t))?,
            None => println!("WARNING: only {} sessions of threshold history, the daemon will fall back to the fixed {}", x.len(), engine::TAU30),
        }
    }
    let (nd, d0, d1): (i64, Option<String>, Option<String>) = c.query_row("select count(*),min(date),max(date) from days", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let (ns, s0, s1): (i64, Option<String>, Option<String>) = c.query_row("select count(*),min(date),max(date) from strength", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    println!(
        "scale days {nd} {} .. {} | threshold history {ns} {} .. {} | threshold {year} {} | index closes {} | 510500 closes to {}",
        d0.unwrap_or_default(),
        d1.unwrap_or_default(),
        s0.unwrap_or_default(),
        s1.unwrap_or_default(),
        bot::kv(&c, &key)?,
        bot::kv_pairs(&c, "idx_closes")?.len(),
        bot::kv_pairs(&c, "etf_closes")?.last().map(|x| x.0.clone()).unwrap_or_default()
    );
    Ok(())
}

type Kl = (BTreeMap<String, Vec<engine::Bar>>, BTreeMap<String, (f64, f64)>);

/// the `catchup-futures` command: fill the sessions between the seed and today in the daemon's database from the Sina 5-minute
/// K-line of the IF front contract: the day's (v2, o2) for the 20-day scales and its signal strength for the threshold history.
/// Best effort: the host keeps only about 21 sessions per contract and does not answer from every address; a day that cannot be
/// rebuilt is left out (the scales then use the last 20 days on record).
pub fn catchup_futures() -> R<()> {
    let c = bot::open_db(&conf::live_db())?;
    let start: String = c.query_row("select max(date) from days", [], |r| r.get::<_, Option<String>>(0))?.unwrap_or_else(|| "2000-01-01".into());
    let now = Bj::now();
    let today = now.date();
    let done = now.hm().as_str() >= "15:30";
    let agent = net::agent();
    let mut cache: HashMap<String, Kl> = HashMap::new();
    let fetch = |ct: &str, cache: &mut HashMap<String, Kl>| {
        if !cache.contains_key(ct) {
            let mut by: BTreeMap<String, Vec<engine::Bar>> = BTreeMap::new();
            let mut last: BTreeMap<String, (f64, f64)> = BTreeMap::new();
            match net::kline_rows(&agent, ct, 15) {
                Ok(rows) => {
                    for (d, hm, cl, oi) in rows {
                        if engine::slot_index(&hm).is_some() {
                            by.entry(d.clone()).or_default().push((hm.clone(), cl, oi));
                        }
                        if hm == "15:00" {
                            last.insert(d, (cl, oi));
                        }
                    }
                }
                Err(e) => println!("K-line {ct} unavailable: {e}"),
            }
            cache.insert(ct.to_string(), (by, last));
        }
    };
    let mut cand: BTreeSet<String> = BTreeSet::new();
    for back in [0i64, 25] {
        let ct = engine::front_contract_days(now.days() - back);
        fetch(&ct, &mut cache);
        cand.extend(cache[&ct].0.keys().cloned());
    }
    let (mut added, mut skipped) = (Vec::new(), Vec::new());
    for d in cand.into_iter().filter(|d| d.as_str() > start.as_str() && (d.as_str() < today.as_str() || done)) {
        let ct = engine::front_contract(&d);
        fetch(&ct, &mut cache);
        let (by, last) = &cache[&ct];
        let mut bars = by.get(&d).cloned().unwrap_or_default();
        bars.sort_by(|a, b| a.0.cmp(&b.0));
        let prev = last.range(..d.clone()).next_back();
        let (Some((_, (pc, poi))), true) = (prev, bars.len() == 48) else {
            skipped.push(format!("{d} {ct} {} bars", bars.len()));
            continue;
        };
        let Some(st) = engine::day_stats(&bars, *pc, *poi) else {
            skipped.push(format!("{d} {ct} no stats"));
            continue;
        };
        let prior: Vec<(f64, f64)> = {
            let mut q = c.prepare("select v2,o2 from days where date<? order by date")?;
            let v = q.query_map([&d], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            v
        };
        c.execute("insert or ignore into days values(?,?,?,?,?)", params![d, ct, st.0, st.1, "kline"])?;
        if let Some((sig, soi)) = engine::scales(&prior) {
            let rets = engine::returns(&bars, *pc, *poi);
            let pairs: Vec<(Option<f64>, Option<f64>)> = bars.iter().filter(|b| engine::in_window(&b.0)).filter_map(|b| engine::z30(&rets, &b.0, sig, soi)).map(|(z, o)| (Some(z), Some(o))).collect();
            if let Some(s) = engine::day_strength(&pairs) {
                c.execute("insert or ignore into strength values(?,?,'kline')", params![d, s])?;
            }
        }
        added.push(d);
    }
    let (n, mx): (i64, Option<String>) = c.query_row("select count(*),max(date) from days", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let show = |v: &Vec<String>| if v.is_empty() { "none".to_string() } else { v.join(", ") };
    println!("scale days ended {start} | added {} | could not rebuild {} | now {n} days to {}", show(&added), show(&skipped), mx.unwrap_or_default());
    Ok(())
}

fn npy_header(descr: &str, n: usize) -> Vec<u8> {
    let mut dict = format!("{{'descr': '{descr}', 'fortran_order': False, 'shape': ({n},), }}");
    while (10 + dict.len() + 1) % 64 != 0 {
        dict.push(' ');
    }
    dict.push('\n');
    let mut out = b"\x93NUMPY\x01\x00".to_vec();
    out.extend_from_slice(&(dict.len() as u16).to_le_bytes());
    out.extend_from_slice(dict.as_bytes());
    out
}

fn sha_bytes(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// the `export-seed` command (maintenance): write the databases back out as seed/ so that a new server starts from today's data
pub fn export_seed() -> R<()> {
    let c = panel::connect(&conf::panel_db())?;
    let out = conf::seed_dir().join("panel");
    std::fs::create_dir_all(&out)?;
    let dates: Vec<String> = {
        let mut st = c.prepare("select distinct date from daily order by date")?;
        let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        v
    };
    if dates.is_empty() {
        return Err("the panel is empty, nothing to export".into());
    }
    let stock: Vec<(String, String, i64)> = {
        let mut st = c.prepare("select code,name,active from stock order by code")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get::<_, Option<i64>>(2)?.unwrap_or(0))))?.collect::<Result<_, _>>()?;
        v
    };
    let di: HashMap<&str, i32> = dates.iter().enumerate().map(|(i, d)| (d.as_str(), i as i32)).collect();
    let ci: HashMap<&str, i32> = stock.iter().enumerate().map(|(i, s)| (s.0.as_str(), i as i32)).collect();
    let (mut a_di, mut a_ci, mut a_src) = (Vec::<i32>::new(), Vec::<i32>::new(), Vec::<u8>::new());
    let mut vals: Vec<Vec<f64>> = vec![Vec::new(); 5];
    {
        let mut st = c.prepare("select date,code,close,pre_close,amount,adj_close,adj_open,src from daily order by date,code")?;
        let mut q = st.query([])?;
        while let Some(r) = q.next()? {
            let (Some(&d), Some(&k)) = (di.get(r.get_ref(0)?.as_str()?), ci.get(r.get_ref(1)?.as_str()?)) else { continue };
            a_di.push(d);
            a_ci.push(k);
            for (j, v) in vals.iter_mut().enumerate() {
                v.push(r.get::<_, Option<f64>>(2 + j)?.unwrap_or(f64::NAN));
            }
            a_src.push(r.get::<_, Option<String>>(7)?.and_then(|s| s.bytes().next()).unwrap_or(b'r'));
        }
    }
    let n = a_di.len();
    let tmp = out.join("panel.npz.tmp");
    {
        let mut z = zip::ZipWriter::new(File::create(&tmp)?);
        let opt = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).large_file(true);
        let ints = |v: &Vec<i32>| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
        z.start_file("di.npy", opt)?;
        z.write_all(&npy_header("<i4", n))?;
        z.write_all(&ints(&a_di))?;
        z.start_file("ci.npy", opt)?;
        z.write_all(&npy_header("<i4", n))?;
        z.write_all(&ints(&a_ci))?;
        for (name, v) in ["close", "pre_close", "amount", "adj_close", "adj_open"].iter().zip(&vals) {
            z.start_file(format!("{name}.npy"), opt)?;
            z.write_all(&npy_header("<f8", n))?;
            for ch in v.chunks(1 << 16) {
                let b: Vec<u8> = ch.iter().flat_map(|x| x.to_le_bytes()).collect();
                z.write_all(&b)?;
            }
        }
        z.start_file("src.npy", opt)?;
        z.write_all(&npy_header("|u1", n))?;
        z.write_all(&a_src)?;
        z.finish()?;
    }
    for i in 0..100 {
        let _ = std::fs::remove_file(out.join(format!("panel.npz.{i:02}")));
    }
    let _ = std::fs::remove_file(out.join("panel.npz"));
    let mut sums: Vec<(String, String)> = Vec::new();
    {
        let mut f = File::open(&tmp)?;
        let mut buf = vec![0u8; PART];
        let mut i = 0;
        loop {
            let mut got = 0;
            while got < PART {
                let k = f.read(&mut buf[got..])?;
                if k == 0 {
                    break;
                }
                got += k;
            }
            if got == 0 {
                break;
            }
            let name = format!("panel.npz.{i:02}");
            std::fs::write(out.join(&name), &buf[..got])?;
            sums.push((sha_bytes(&buf[..got]), name));
            i += 1;
        }
    }
    std::fs::remove_file(&tmp)?;
    let flags: Vec<(i32, i32)> = {
        let mut st = c.prepare("select date,code from st_flag order by date,code")?;
        let mut q = st.query([])?;
        let mut v = Vec::new();
        while let Some(r) = q.next()? {
            if let (Some(&d), Some(&k)) = (di.get(r.get_ref(0)?.as_str()?), ci.get(r.get_ref(1)?.as_str()?)) {
                v.push((d, k));
            }
        }
        v
    };
    let meta = json!({
        "dates": dates,
        "codes": stock.iter().map(|s| &s.0).collect::<Vec<_>>(),
        "names": stock.iter().map(|s| &s.1).collect::<Vec<_>>(),
        "universe": stock.iter().filter(|s| s.2 != 0).map(|s| &s.0).collect::<Vec<_>>(),
        "st_di": flags.iter().map(|x| x.0).collect::<Vec<_>>(),
        "st_ci": flags.iter().map(|x| x.1).collect::<Vec<_>>(),
    });
    let mb = serde_json::to_vec(&meta)?;
    std::fs::write(out.join("meta.json"), &mb)?;
    sums.push((sha_bytes(&mb), "meta.json".into()));
    let models: Vec<Value> = {
        let mut st = c.prepare("select body from model order by half")?;
        let v: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        v.iter().filter_map(|s| serde_json::from_str(s).ok()).collect()
    };
    let jb = serde_json::to_vec_pretty(&models)?;
    std::fs::write(out.join("models.json"), &jb)?;
    sums.push((sha_bytes(&jb), "models.json".into()));
    std::fs::write(out.join("SHA256SUMS"), sums.iter().map(|(h, n)| format!("{h}  {n}\n")).collect::<String>())?;
    println!("panel: rows {n} {} .. {} | stocks {} | ST flags {} | models {} | parts {}", dates[0], dates[dates.len() - 1], stock.len(), flags.len(), models.len(), sums.len() - 2);
    // signal state, when this installation has one
    let live = conf::live_db();
    if !live.exists() {
        println!("state: no {} here, seed/state_seed.json and seed/strength_seed.json are left as they are", live.display());
        return Ok(());
    }
    let s = bot::open_db(&live)?;
    let days: Vec<Value> = {
        let mut st = s.prepare("select date,contract,v2,o2,src from (select * from days order by date desc limit 40) order by date")?;
        let v = st
            .query_map([], |r| Ok(json!({"date": r.get::<_, String>(0)?, "contract": r.get::<_, Option<String>>(1)?, "v2": r.get::<_, f64>(2)?, "o2": r.get::<_, f64>(3)?, "src": r.get::<_, Option<String>>(4)?})))?
            .collect::<Result<_, _>>()?;
        v
    };
    let rows: Vec<Value> = {
        let mut st = s.prepare("select date,s from strength order by date")?;
        let v = st.query_map([], |r| Ok(json!([r.get::<_, String>(0)?, r.get::<_, f64>(1)?])))?.collect::<Result<_, _>>()?;
        v
    };
    let (idx, etf) = (bot::kv(&s, "idx_closes")?, bot::kv(&s, "etf_closes")?);
    if days.len() < 15 || rows.len() < engine::TAU_MIN || idx.as_array().map_or(0, |a| a.len()) < engine::LEVEL_N + 1 {
        println!("state: this installation has too little history ({} scale days, {} strengths), seed files left as they are", days.len(), rows.len());
        return Ok(());
    }
    let made = Bj::now().stamp();
    std::fs::write(conf::seed_dir().join("state_seed.json"), serde_json::to_vec(&json!({"made": made, "days": days, "idx_closes": idx, "etf_closes": etf}))?)?;
    std::fs::write(conf::seed_dir().join("strength_seed.json"), serde_json::to_vec(&json!({"made": made, "source": "export-seed of a running installation", "rows": rows}))?)?;
    println!("state: {} scale days to {} | {} strengths | {} index closes", days.len(), days.last().and_then(|d| d["date"].as_str()).unwrap_or(""), rows.len(), idx.as_array().map_or(0, |a| a.len()));
    Ok(())
}

/// the `status` command
pub fn status() -> R<()> {
    let p = conf::live_db();
    if !p.exists() {
        return Err("no database yet: run install.sh".into());
    }
    let c = bot::open_db(&p)?;
    let k = |key: &str| bot::kv(&c, key).unwrap_or(Value::Null);
    let now = Bj::now();
    println!("Beijing time  {}", now.stamp());
    let hb = k("heartbeat");
    match hb.get("ts").and_then(|x| x.as_str()) {
        Some(ts) => println!("heartbeat     {ts} ({} s ago)", clock::stamp_unix(ts).map(|t| now.unix - t).unwrap_or(0)),
        None => println!("heartbeat     none yet (quotes are polled 09:20-15:20 Beijing time on trading days)"),
    }
    let t = k("today");
    if !t.is_null() {
        println!("trading day   {} | contract {} | level {} {} | threshold {:.3}", t["date"].as_str().unwrap_or(""), t["contract"].as_str().unwrap_or(""), t["level"], t["tag"].as_str().unwrap_or("?"), t["tau"].as_f64().unwrap_or(f64::NAN));
    }
    let (nd, d1): (i64, Option<String>) = c.query_row("select count(*),max(date) from days", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (ns, s1): (i64, Option<String>) = c.query_row("select count(*),max(date) from strength", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    println!("scale days    {nd} to {} | threshold history {ns} to {}", d1.unwrap_or_default(), s1.unwrap_or_default());
    println!("510500 acct   cash {} shares {} | pending buy {} | pending sell {}", k("cash"), k("shares"), k("pending_buy"), k("pending_sell"));
    println!("basket acct   cash {} names held {} | pending sell {}", k("combo_cash"), k("combo_pos").as_object().map_or(0, |m| m.len()), k("combo_pending_sell"));
    println!("stock list    {}", k("combo_list_meta"));
    let sig: Option<String> = {
        use rusqlite::OptionalExtension;
        c.query_row("select date||' '||hm||' z='||round(z30,2)||' oi='||round(oi30,2)||' '||coalesce(tag,'')||' '||coalesce(action,'') from signals order by date desc limit 1", [], |r| r.get(0)).optional()?
    };
    println!("last signal   {}", sig.unwrap_or_else(|| "none".into()));
    println!("last events:");
    let ev: Vec<(String, String, String)> = {
        let mut st = c.prepare("select ts,kind,msg from (select rowid r,* from events order by rowid desc limit 8) order by r")?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        v
    };
    for (ts, kind, msg) in ev {
        println!("   {ts} {kind} {}", msg.chars().take(150).collect::<String>());
    }
    Ok(())
}
