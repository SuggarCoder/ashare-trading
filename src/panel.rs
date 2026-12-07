//! Stock-basket side of IF-follow: the daily panel (SQLite), features, half-yearly refit, the nightly list.
//! Rule (spec/combo_spec.json): pool = top 50 by the 4-feature mean score, buy the 20 pool names with the highest tail probability;
//! weights from all history, refit when a new half-year starts (first session of January and July), 5-day label embargo.
use crate::clock::Bj;
use crate::conf::R;
use crate::engine::round2;
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub const FN: [&str; 11] = ["beta", "vol", "liq", "ret20", "max20", "nlu20", "logp", "ret5", "liqsurge", "dd60", "gem20"];
pub const NF: usize = 11;
pub const G20: &str = "2020-08-24"; // ChiNext price limit 20% from this day
pub const K: usize = 20;
pub const POOL: usize = 50;

pub const SCHEMA: &str = "
create table if not exists daily(date text not null, code text not null, close real, pre_close real, amount real, adj_close real, adj_open real, src text, primary key(date, code)) without rowid;
create table if not exists st_flag(date text not null, code text not null, primary key(date, code)) without rowid;
create table if not exists stock(code text primary key, name text, st integer default 0, active integer default 0, last_date text, last_adj real, updated text);
create table if not exists model(half text primary key, refit text, train_rows integer, body text, created text);
create table if not exists combo_list(data_date text not null, ord integer not null, code text, name text, tail_prob real, score_rank integer, close real, limit_up real, ret20 real, vol real, beta real, turnover20 real, role text, primary key(data_date, ord));
create table if not exists job_log(ts text, kind text, msg text);
";

pub fn connect(path: &Path) -> R<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let c = Connection::open(path)?;
    c.busy_timeout(Duration::from_secs(60))?;
    c.execute_batch(SCHEMA)?;
    Ok(c)
}

/// log line of the nightly job: printed and kept in job_log
pub fn jlog(c: &Connection, kind: &str, msg: &str) {
    let t = Bj::now().stamp();
    println!("{t} {kind} {msg}");
    let m: String = msg.chars().take(600).collect();
    let _ = c.execute("insert into job_log values(?,?,?)", params![t, kind, m]);
}

pub fn last_date(c: &Connection) -> R<Option<String>> {
    Ok(c.query_row("select max(date) from daily", [], |r| r.get(0))?)
}

pub struct Panel {
    pub dates: Vec<String>,
    pub codes: Vec<String>,
    pub t: usize,
    pub n: usize,
    pub gem: Vec<bool>,
    pub cl: Vec<f64>,
    pub am: Vec<f64>,
    pub ac: Vec<f64>,
    pub aox: Vec<f64>,
    pub ret: Vec<f64>,
    pub st: Vec<bool>,
    pub lu: Vec<bool>,
    pub mkt: Vec<f64>,
}

/// wide arrays from the daily table. last_n: only the most recent n dates (enough for the nightly list); upto: ignore later dates
pub fn load(c: &Connection, last_n: Option<usize>, upto: Option<&str>) -> R<Panel> {
    let mut dates: Vec<String> = {
        let (sql, a): (&str, Vec<String>) = match upto {
            Some(u) => ("select distinct date from daily where date<=? order by date", vec![u.to_string()]),
            None => ("select distinct date from daily order by date", vec![]),
        };
        let mut st = c.prepare(sql)?;
        let v = st.query_map(rusqlite::params_from_iter(a.iter()), |r| r.get(0))?.collect::<Result<_, _>>()?;
        v
    };
    if let Some(k) = last_n {
        if dates.len() > k {
            dates.drain(..dates.len() - k);
        }
    }
    if dates.is_empty() {
        return Err("the daily table is empty: load the seed first".into());
    }
    let codes: Vec<String> = {
        let mut st = c.prepare("select code from stock order by code")?;
        let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        v
    };
    let (t, n) = (dates.len(), codes.len());
    let di: HashMap<&str, usize> = dates.iter().enumerate().map(|(i, d)| (d.as_str(), i)).collect();
    let ci: HashMap<&str, usize> = codes.iter().enumerate().map(|(i, x)| (x.as_str(), i)).collect();
    let mut cl = vec![f64::NAN; t * n];
    let mut pc = vec![f64::NAN; t * n];
    let mut am = vec![f64::NAN; t * n];
    let mut ac = vec![f64::NAN; t * n];
    let mut ao = vec![f64::NAN; t * n];
    {
        let mut st = c.prepare("select date,code,close,pre_close,amount,adj_close,adj_open from daily where date>=? and date<=?")?;
        let mut q = st.query(params![dates[0], dates[t - 1]])?;
        while let Some(r) = q.next()? {
            let d = r.get_ref(0)?.as_str()?;
            let x = r.get_ref(1)?.as_str()?;
            let (Some(&a), Some(&b)) = (di.get(d), ci.get(x)) else { continue };
            let k = a * n + b;
            let g = |i: usize| -> rusqlite::Result<f64> { Ok(r.get::<_, Option<f64>>(i)?.unwrap_or(f64::NAN)) };
            cl[k] = g(2)?;
            pc[k] = g(3)?;
            am[k] = g(4)?;
            ac[k] = g(5)?;
            ao[k] = g(6)?;
        }
    }
    let gem: Vec<bool> = codes.iter().map(|x| x.starts_with("30")).collect();
    // carry the last adjusted close; the open falls back to the previous (carried) adjusted close
    for r in 0..t {
        for j in 0..n {
            let k = r * n + j;
            let prev = if r > 0 { ac[k - n] } else { f64::NAN };
            if !ac[k].is_finite() {
                ac[k] = if r > 0 { prev } else { ac[k] };
            }
            if !ao[k].is_finite() {
                ao[k] = if r > 0 { prev } else { ac[k] };
            }
        }
    }
    let mut lu = vec![false; t * n];
    let mut mkt = vec![f64::NAN; t];
    for r in 0..t {
        let wide = dates[r].as_str() >= G20;
        let (mut s, mut cnt) = (0.0, 0usize);
        for j in 0..n {
            let k = r * n + j;
            let lim = if gem[j] && wide { 0.2 } else { 0.1 };
            lu[k] = cl[k] >= round2(pc[k] * (1.0 + lim) + 1e-6) - 0.0051;
            let x = (cl[k] / pc[k] - 1.0).clamp(-0.21, 0.21);
            pc[k] = x; // the buffer becomes the daily return
            if !x.is_nan() {
                s += x;
                cnt += 1;
            }
        }
        if cnt > 0 {
            mkt[r] = s / cnt as f64;
        }
    }
    let mut st = vec![false; t * n];
    {
        let mut q = c.prepare("select date,code from st_flag where date>=? and date<=?")?;
        let mut rows = q.query(params![dates[0], dates[t - 1]])?;
        while let Some(r) = rows.next()? {
            if let (Some(&a), Some(&b)) = (di.get(r.get_ref(0)?.as_str()?), ci.get(r.get_ref(1)?.as_str()?)) {
                st[a * n + b] = true;
            }
        }
    }
    drop(di);
    drop(ci);
    Ok(Panel { dates, codes, t, n, gem, cl, am, ac, aox: ao, ret: pc, st, lu, mkt })
}

fn nanmedian(v: &mut Vec<f64>) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let m = v.len();
    if m % 2 == 1 {
        v[m / 2]
    } else {
        (v[m / 2 - 1] + v[m / 2]) / 2.0
    }
}

impl Panel {
    fn col_median(&self, m: &[f64], a: usize, b: usize, j: usize, buf: &mut Vec<f64>) -> f64 {
        buf.clear();
        for r in a..b {
            let x = m[r * self.n + j];
            if !x.is_nan() {
                buf.push(x);
            }
        }
        nanmedian(buf)
    }

    /// prior-day features for decisions on day i (rows < i only); date_i is the date of day i
    pub fn feat(&self, i: usize, date_i: &str) -> (Vec<[f64; NF]>, Vec<bool>) {
        let n = self.n;
        let mut f = vec![[f64::NAN; NF]; n];
        let mut el = vec![false; n];
        if i < 120 || i > self.t {
            return (f, el);
        }
        let wide = date_i >= G20;
        let mut buf: Vec<f64> = Vec::with_capacity(64);
        for j in 0..n {
            let (mut nn, mut sr, mut sm, mut srm, mut smm) = (0usize, 0.0, 0.0, 0.0, 0.0);
            for r in i - 120..i {
                let x = self.ret[r * n + j];
                if x.is_finite() {
                    let m = self.mkt[r];
                    nn += 1;
                    sr += x;
                    sm += m;
                    srm += x * m;
                    smm += m * m;
                }
            }
            let d = nn.max(1) as f64;
            let (mr, mx) = (sr / d, sm / d);
            let beta = (srm / d - mr * mx) / (smm / d - mx * mx);
            // population standard deviation of the last 60 daily returns
            let (mut s, mut cnt) = (0.0, 0usize);
            for r in i - 60..i {
                let x = self.ret[r * n + j];
                if !x.is_nan() {
                    s += x;
                    cnt += 1;
                }
            }
            let vol = if cnt == 0 {
                f64::NAN
            } else {
                let avg = s / cnt as f64;
                let mut q = 0.0;
                for r in i - 60..i {
                    let x = self.ret[r * n + j];
                    if !x.is_nan() {
                        q += (x - avg) * (x - avg);
                    }
                }
                (q / cnt as f64).sqrt()
            };
            let liq = self.col_median(&self.am, i - 20, i, j, &mut buf);
            let last = self.ac[(i - 1) * n + j];
            let r20 = last / self.ac[(i - 21) * n + j] - 1.0;
            let mut max20 = f64::NAN;
            let mut nlu = 0.0;
            for r in i - 20..i {
                let x = self.ret[r * n + j];
                if !x.is_nan() && (max20.is_nan() || x > max20) {
                    max20 = x;
                }
                if self.lu[r * n + j] {
                    nlu += 1.0;
                }
            }
            let logp = self.cl[(i - 1) * n + j].ln();
            let r5 = last / self.ac[(i - 6) * n + j] - 1.0;
            let liqs = (self.col_median(&self.am, i - 5, i, j, &mut buf) / self.col_median(&self.am, i - 60, i, j, &mut buf)).ln();
            let mut top = f64::NAN;
            for r in i - 60..i {
                let x = self.ac[r * n + j];
                if !x.is_nan() && (top.is_nan() || x > top) {
                    top = x;
                }
            }
            let dd = last / top - 1.0;
            let g = if self.gem[j] && wide { 1.0 } else { 0.0 };
            let row = [beta, vol, liq.ln(), r20, max20, nlu, logp, r5, liqs, dd, g];
            el[j] = nn >= 100 && !self.st[(i - 1) * n + j] && liq >= 3e7 && row.iter().all(|x| x.is_finite());
            f[j] = row;
        }
        (f, el)
    }
}

/// z-scores across the rows marked in k, clipped at +-3; the last column (the ChiNext flag) stays as it is. Other rows are NaN.
pub fn zs(f: &[[f64; NF]], k: &[bool]) -> Vec<[f64; NF]> {
    let m = k.iter().filter(|x| **x).count() as f64;
    let mut mean = [0.0; NF];
    for (row, _) in f.iter().zip(k).filter(|(_, k)| **k) {
        for c in 0..NF {
            mean[c] += row[c];
        }
    }
    for x in mean.iter_mut() {
        *x /= m;
    }
    let mut sd = [0.0; NF];
    for (row, _) in f.iter().zip(k).filter(|(_, k)| **k) {
        for c in 0..NF {
            sd[c] += (row[c] - mean[c]) * (row[c] - mean[c]);
        }
    }
    for x in sd.iter_mut() {
        *x = (*x / m).sqrt();
        if *x == 0.0 {
            *x = 1.0;
        }
    }
    let mut z = vec![[f64::NAN; NF]; f.len()];
    for j in 0..f.len() {
        if k[j] {
            for c in 0..NF - 1 {
                z[j][c] = ((f[j][c] - mean[c]) / sd[c]).clamp(-3.0, 3.0);
            }
            z[j][NF - 1] = f[j][NF - 1];
        }
    }
    z
}

/// solves a x = b by Gaussian elimination with partial pivoting
fn solve(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> R<Vec<f64>> {
    let n = b.len();
    for c in 0..n {
        let p = (c..n).max_by(|x, y| a[*x][c].abs().total_cmp(&a[*y][c].abs())).unwrap_or(c);
        if a[p][c] == 0.0 || !a[p][c].is_finite() {
            return Err("singular system in the fit".into());
        }
        a.swap(c, p);
        b.swap(c, p);
        for r in c + 1..n {
            let f = a[r][c] / a[c][c];
            if f != 0.0 {
                for k in c..n {
                    a[r][k] -= f * a[c][k];
                }
                b[r] -= f * b[c];
            }
        }
    }
    let mut x = vec![0.0; n];
    for r in (0..n).rev() {
        let mut s = b[r];
        for k in r + 1..n {
            s -= a[r][k] * x[k];
        }
        x[r] = s / a[r][r];
    }
    Ok(x)
}

/// every 3rd trading day from 2010-07-01 whose 5-day label ends before row `upto`: z-scored features and 5-day returns
fn sample(b: &Panel, upto: usize) -> (Vec<[f64; NF]>, Vec<f64>) {
    let i0 = b.dates.partition_point(|d| d.as_str() < "2010-07-01");
    let (mut zz, mut ys) = (Vec::new(), Vec::new());
    let mut i = i0;
    while i + 5 < b.t {
        if i + 5 >= upto {
            break;
        }
        let (f, el) = b.feat(i, &b.dates[i]);
        let k: Vec<bool> = (0..b.n).map(|j| el[j] && b.cl[i * b.n + j].is_finite() && !b.lu[i * b.n + j]).collect();
        if k.iter().filter(|x| **x).count() >= 300 {
            let z = zs(&f, &k);
            for j in 0..b.n {
                if k[j] {
                    let y = b.aox[(i + 5) * b.n + j] / b.ac[i * b.n + j] - 1.0;
                    if y.is_finite() {
                        zz.push(z[j]);
                        ys.push(y);
                    }
                }
            }
        }
        i += 3;
    }
    (zz, ys)
}

/// plain maximum-likelihood logistic regression by Newton steps on the columns in `cols`; returns intercept and coefficients
fn logit(z: &[[f64; NF]], y: &[f64], cols: &[usize]) -> R<(f64, Vec<f64>)> {
    let p = cols.len() + 1;
    let m = y.iter().sum::<f64>() / y.len() as f64;
    if !(m > 0.0 && m < 1.0) {
        return Err("the fit needs both outcomes in the sample".into());
    }
    let mut w = vec![0.0; p];
    w[0] = (m / (1.0 - m)).ln();
    let mut x = vec![0.0; p];
    x[0] = 1.0;
    for _ in 0..60 {
        let mut g = vec![0.0; p];
        let mut h = vec![vec![0.0; p]; p];
        for (row, yy) in z.iter().zip(y) {
            for (a, c) in cols.iter().enumerate() {
                x[a + 1] = row[*c];
            }
            let lin: f64 = x.iter().zip(&w).map(|(a, b)| a * b).sum();
            let pr = 1.0 / (1.0 + (-lin).exp());
            let (e, v) = (yy - pr, pr * (1.0 - pr));
            for a in 0..p {
                g[a] += x[a] * e;
                let xa = x[a] * v;
                for c in a..p {
                    h[a][c] += xa * x[c];
                }
            }
        }
        for a in 0..p {
            for c in 0..a {
                h[a][c] = h[c][a];
            }
            h[a][a] += 1e-9;
        }
        let d = solve(h, g)?;
        let mut big: f64 = 0.0;
        for a in 0..p {
            w[a] += d[a];
            big = big.max(d[a].abs());
        }
        if big < 1e-10 {
            break;
        }
    }
    Ok((w[0], w[1..].to_vec()))
}

pub fn half_of(d: &str) -> String {
    let month: u32 = d.get(5..7).and_then(|x| x.parse().ok()).unwrap_or(1);
    format!("{}H{}", &d[..4], if month <= 6 { 1 } else { 2 })
}

pub fn half_start(h: &str) -> String {
    format!("{}-{}-01", &h[..4], if h.ends_with('1') { "01" } else { "07" })
}

/// model in force during `half`: trained on every sample whose label was complete before the first session of that half
pub fn fit(b: &Panel, half: &str) -> R<Value> {
    let start = half_start(half);
    let ri = b.dates.partition_point(|d| d.as_str() < start.as_str());
    let (z, y) = sample(b, ri);
    if z.len() < 1000 {
        return Err(format!("only {} training rows before {start}", z.len()).into());
    }
    let big: Vec<f64> = y.iter().map(|v| if *v >= 0.2 { 1.0 } else { 0.0 }).collect();
    // least squares of the clipped 5-day return on the first four features
    let mut a = vec![vec![0.0; 5]; 5];
    let mut rhs = vec![0.0; 5];
    for (row, yy) in z.iter().zip(&y) {
        let x = [1.0, row[0], row[1], row[2], row[3]];
        let t = yy.clamp(-0.5, 1.0);
        for i in 0..5 {
            rhs[i] += x[i] * t;
            for j in 0..5 {
                a[i][j] += x[i] * x[j];
            }
        }
    }
    let w = solve(a, rhs)?;
    let m = z.len() as f64;
    let cols: Vec<usize> = (0..NF)
        .filter(|c| {
            let mean = z.iter().map(|r| r[*c]).sum::<f64>() / m;
            z.iter().map(|r| (r[*c] - mean) * (r[*c] - mean)).sum::<f64>() / m > 0.0
        })
        .collect();
    let (b0, wl) = logit(&z, &big, &cols)?;
    let mut wt = [0.0; NF];
    for (a, c) in cols.iter().enumerate() {
        wt[*c] = wl[a];
    }
    let mut score4 = Map::new();
    for i in 0..4 {
        score4.insert(FN[i].to_string(), json!(w[i + 1]));
    }
    let mut tailw = Map::new();
    for i in 0..NF {
        tailw.insert(FN[i].to_string(), json!(wt[i]));
    }
    Ok(json!({
        "refit": if ri < b.t { b.dates[ri].clone() } else { start },
        "half": half,
        "rule": "expanding window, refit at the first session of Jan/Jul, 5-day label embargo",
        "train_rows": z.len(),
        "train_big_rate": big.iter().sum::<f64>() / m,
        "score4": score4,
        "tail": tailw,
        "tail_intercept": b0,
        "solver": "rust newton",
        "fitted_on": Bj::now().date(),
        "data_last": b.dates[ri.min(b.t) - 1],
    }))
}

pub fn get_model(c: &Connection, half: &str) -> R<Option<Value>> {
    use rusqlite::OptionalExtension;
    let body: Option<String> = c.query_row("select body from model where half=?", [half], |r| r.get(0)).optional()?;
    Ok(match body {
        Some(s) => Some(serde_json::from_str(&s)?),
        None => None,
    })
}

pub fn put_model(c: &Connection, m: &Value, half: &str) -> R<()> {
    c.execute(
        "replace into model values(?,?,?,?,?)",
        params![half, m.get("refit").and_then(|x| x.as_str()), m.get("train_rows").and_then(|x| x.as_i64()), m.to_string(), Bj::now().stamp()],
    )?;
    Ok(())
}

fn weights(m: &Value, key: &str, names: &[&str]) -> R<Vec<f64>> {
    names.iter().map(|f| m.get(key).and_then(|x| x.get(*f)).and_then(|x| x.as_f64()).ok_or_else(|| format!("model has no {key}.{f}").into())).collect()
}

#[derive(Clone, Debug)]
pub struct ListRow {
    pub ord: i64,
    pub code: String,
    pub name: String,
    pub tail_prob: f64,
    pub score_rank: i64,
    pub close: f64,
    pub limit_up: f64,
    pub ret20: f64,
    pub vol: f64,
    pub beta: f64,
    pub turnover20: f64,
    pub role: &'static str,
}

/// list for the session after row i-1. Returns the rows in buying order and the number of eligible stocks.
pub fn make_list(b: &Panel, i: usize, date_i: &str, m: &Value, names: &HashMap<String, String>) -> R<(Vec<ListRow>, usize)> {
    let (f, el) = b.feat(i, date_i);
    let z = zs(&f, &el);
    let w4 = weights(m, "score4", &FN[..4])?;
    let wt = weights(m, "tail", &FN)?;
    let b0 = m.get("tail_intercept").and_then(|x| x.as_f64()).ok_or("model has no tail_intercept")?;
    let n = b.n;
    let ne = el.iter().filter(|x| **x).count();
    let sc: Vec<f64> = (0..n).map(|j| if el[j] { (0..4).map(|c| z[j][c] * w4[c]).sum() } else { f64::NEG_INFINITY }).collect();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|x, y| sc[*y].total_cmp(&sc[*x])); // stable: equal scores keep the code order
    let mut rk = vec![0i64; n];
    for (pos, j) in order.iter().enumerate() {
        rk[*j] = pos as i64 + 1;
    }
    let mut pool: Vec<usize> = order[..POOL.min(ne)].to_vec();
    let p: Vec<f64> = (0..n)
        .map(|j| {
            let lin = b0 + (0..NF).map(|c| if z[j][c].is_nan() { 0.0 } else { z[j][c] * wt[c] }).sum::<f64>();
            1.0 / (1.0 + (-lin).exp())
        })
        .collect();
    pool.sort_by(|x, y| p[*y].total_cmp(&p[*x]).then(x.cmp(y)));
    let wide = date_i >= G20;
    let mut out = Vec::with_capacity(pool.len());
    for (k, o) in pool.iter().enumerate() {
        let code = b.codes[*o].clone();
        let pr = b.cl[(i - 1) * n + *o];
        let lim = if b.gem[*o] && wide { 0.2 } else { 0.1 };
        out.push(ListRow {
            ord: k as i64 + 1,
            name: names.get(&code).cloned().unwrap_or_default(),
            code,
            tail_prob: p[*o],
            score_rank: rk[*o],
            close: pr,
            limit_up: round2(pr * (1.0 + lim) + 1e-6),
            ret20: f[*o][3],
            vol: f[*o][1],
            beta: f[*o][0],
            turnover20: f[*o][2].exp(),
            role: if k < K {
                "BUY"
            } else if k < K + 10 {
                "reserve"
            } else {
                "pool"
            },
        });
    }
    Ok((out, ne))
}
