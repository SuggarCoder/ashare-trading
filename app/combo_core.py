"""Stock-basket ("combo") side of IF-follow: market data in a database (SQLite file by default, MySQL optional), features, half-yearly refit, nightly list.
Rule fixed by the user on 2026-12-02: pool = top 50 by the 4-feature mean score, buy the 20 pool names with the highest tail probability (5 until 2026-12-03);
weights from all history, refit when a new half-year starts (first session of January and July), 5-day label embargo.
The numerics repeat scripts/combo_lib.py of the research tree; only numpy is needed (vendored under ./vendor)."""
import os, sys, json, time, socket, urllib.request, warnings
from types import SimpleNamespace as NS
from concurrent.futures import ThreadPoolExecutor
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, 'vendor'))
import numpy as np
warnings.filterwarnings('ignore')

FN = ['beta', 'vol', 'liq', 'ret20', 'max20', 'nlu20', 'logp', 'ret5', 'liqsurge', 'dd60', 'gem20']
G20 = '2020-08-24'
K, POOL = 20, 50
SCHEMA = """
create table if not exists daily(date date not null, code char(9) character set ascii not null, close double, pre_close double, amount double, adj_close double, adj_open double, src char(1), primary key(date, code));
create table if not exists st_flag(date date not null, code char(9) character set ascii not null, primary key(date, code));
create table if not exists stock(code char(9) character set ascii primary key, name varchar(32), st tinyint default 0, active tinyint default 0, last_date date, last_adj double, updated datetime);
create table if not exists model(half char(6) primary key, refit date, train_rows int, body json, created datetime);
create table if not exists combo_list(data_date date not null, ord int not null, code char(9) character set ascii, name varchar(32), tail_prob double, score_rank int, close double, limit_up double, ret20 double, vol double, beta double, turnover20 double, role varchar(8), primary key(data_date, ord));
create table if not exists job_log(ts datetime, kind varchar(16), msg varchar(600))
"""


SCHEMA_SQLITE = """
create table if not exists daily(date text not null, code text not null, close real, pre_close real, amount real, adj_close real, adj_open real, src text, primary key(date, code)) without rowid;
create table if not exists st_flag(date text not null, code text not null, primary key(date, code)) without rowid;
create table if not exists stock(code text primary key, name text, st integer default 0, active integer default 0, last_date text, last_adj real, updated text);
create table if not exists model(half text primary key, refit text, train_rows integer, body text, created text);
create table if not exists combo_list(data_date text not null, ord integer not null, code text, name text, tail_prob real, score_rank integer, close real, limit_up real, ret20 real, vol real, beta real, turnover20 real, role text, primary key(data_date, ord));
create table if not exists job_log(ts text, kind text, msg text);
"""


# ---------------------------------------------------------------- database
def env():
    """settings: app/.env, then the repository's .env, then the process environment (later wins)"""
    out = {}
    for p in (os.path.join(HERE, '.env'), os.path.join(os.path.dirname(HERE), '.env')):
        if os.path.exists(p):
            for line in open(p, encoding='utf-8'):
                if '=' in line and not line.startswith('#'):
                    k, v = line.strip().split('=', 1); out[k] = v
    for k in ('PANEL_DB', 'DB_BACKEND', 'MYSQL_HOST', 'MYSQL_PORT', 'MYSQL_USER', 'MYSQL_PASSWORD', 'MYSQL_DB'):
        if os.environ.get(k):
            out[k] = os.environ[k]
    return out


class _Cur:
    """sqlite3 cursor that accepts the MySQL-flavoured statements used in this file and in nightly.py"""
    def __init__(s, con):
        s.k = con.cursor()

    @staticmethod
    def tr(sql):
        return sql.replace('%s', '?').replace('insert ignore into', 'insert or ignore into').replace('now()', "datetime('now', '+8 hours')")

    def execute(s, sql, a=None):
        return s.k.execute(s.tr(sql), tuple(a) if a else ())

    def executemany(s, sql, rows):
        return s.k.executemany(s.tr(sql), rows)

    def fetchall(s):
        return s.k.fetchall()

    def fetchmany(s, n):
        return s.k.fetchmany(n)

    def close(s):
        s.k.close()

    def __enter__(s):
        return s

    def __exit__(s, *a):
        s.k.close()


class _Lite:
    """the panel database as one SQLite file (default backend: nothing to install on the server)"""
    backend = 'sqlite'

    def __init__(s, path):
        import sqlite3
        os.makedirs(os.path.dirname(path), exist_ok=True); s.con = sqlite3.connect(path, timeout=60); s.con.executescript(SCHEMA_SQLITE); s.con.commit()

    def cursor(s, *a):
        return _Cur(s.con)

    def commit(s):
        s.con.commit()

    def close(s):
        s.con.close()


def connect():
    """DB_BACKEND=sqlite (default): app/data/panel.db. DB_BACKEND=mysql: the MYSQL_* settings; when MYSQL_HOST is an address on an internal
    Docker network that can change, the rest of that subnet is tried as well."""
    e = env()
    if e.get('DB_BACKEND', 'sqlite').lower() != 'mysql':
        return _Lite(e.get('PANEL_DB') or os.path.join(HERE, 'data', 'panel.db'))
    import pymysql
    first = e.get('MYSQL_HOST', '127.0.0.1'); port = int(e.get('MYSQL_PORT', 3306)); hosts = [first]; err = None
    if first.replace('.', '').isdigit() and first.startswith('172.'):
        base = first.rsplit('.', 1)[0]; hosts += [f'{base}.{i}' for i in range(2, 20) if f'{base}.{i}' != first]
    for h in hosts:
        s = socket.socket(); s.settimeout(1.5)
        try:
            s.connect((h, port))
        except Exception as x:
            err = x; continue
        finally:
            s.close()
        try:
            c = pymysql.connect(host=h, port=port, user=e['MYSQL_USER'], password=e['MYSQL_PASSWORD'], database=e['MYSQL_DB'], charset='utf8mb4', connect_timeout=8, autocommit=False)
            with c.cursor() as k:
                for st in SCHEMA.split(';'):
                    if st.strip():
                        k.execute(st)
            c.commit(); return c
        except Exception as x:
            err = x
    raise RuntimeError(f'MySQL not reachable: {err}')


def stream(c):
    """cursor for a large read"""
    if getattr(c, 'backend', '') == 'sqlite':
        return c.cursor()
    import pymysql.cursors
    return c.cursor(pymysql.cursors.SSCursor)


def q(c, sql, a=None):
    with c.cursor() as k:
        k.execute(sql, a); return k.fetchall()


def many(c, sql, rows, step=4000):
    with c.cursor() as k:
        for i in range(0, len(rows), step):
            k.executemany(sql, rows[i:i + step])
    c.commit()


def jlog(c, kind, msg):
    from datetime import datetime, timezone, timedelta
    print(datetime.now(timezone(timedelta(hours=8))).strftime('%Y-%m-%d %H:%M:%S'), kind, msg, flush=True)       # Beijing time, like the daemon's log
    try:
        many(c, 'insert into job_log values(now(),%s,%s)', [(kind, str(msg)[:600])])
    except Exception:
        pass


# ---------------------------------------------------------------- panel
def panel(c, last_n=None, upto=None):
    """wide arrays from the daily table. last_n: only the most recent n dates (enough for the nightly list); upto: ignore later dates."""
    w = 'where date<=%s' if upto else ''; a = (upto,) if upto else ()
    ds = [str(r[0]) for r in q(c, f'select distinct date from daily {w} order by date', a)]
    if last_n:
        ds = ds[-last_n:]
    codes = [r[0] for r in q(c, 'select code from stock order by code')]
    di = {d: i for i, d in enumerate(ds)}; ci = {x: i for i, x in enumerate(codes)}; T, N = len(ds), len(codes)
    CL, PC, AM, AC, AO = (np.full((T, N), np.nan) for _ in range(5))
    k = stream(c); k.execute('select date,code,close,pre_close,amount,adj_close,adj_open from daily where date>=%s and date<=%s', (ds[0], ds[-1]))
    while True:
        rows = k.fetchmany(200000)
        if not rows:
            break
        a_ = np.array([di[str(r[0])] for r in rows]); b_ = np.array([ci[r[1]] for r in rows])
        for j, M in enumerate((CL, PC, AM, AC, AO)):
            M[a_, b_] = np.array([np.nan if r[2 + j] is None else r[2 + j] for r in rows], dtype=float)
    k.close()
    idx = np.where(np.isfinite(AC), np.arange(T)[:, None], 0); np.maximum.accumulate(idx, axis=0, out=idx); AC = AC[idx, np.arange(N)[None, :]]      # carry the last adjusted close
    ACp = np.vstack([AC[:1], AC[:-1]]); AOx = np.where(np.isfinite(AO), AO, ACp); del AO
    RET = np.clip(CL / PC - 1, -.21, .21); ST = np.zeros((T, N), bool)
    for d, x in q(c, 'select date,code from st_flag where date>=%s and date<=%s', (ds[0], ds[-1])):
        if x in ci:
            ST[di[str(d)], ci[x]] = True
    dates = np.array(ds); cd = np.array(codes); GEM = np.array([x.startswith('30') for x in codes])
    lim = np.where(GEM[None, :] & (dates[:, None] >= G20), .2, .1)
    B = NS(dates=dates, codes=cd, GEM=GEM, CL=CL, PC=PC, AM=AM, AC=AC, AOx=AOx, RET=RET, ST=ST)
    B.MKT = np.nanmean(RET, axis=1); B.LU = CL >= np.round(PC * (1 + lim) + 1e-6, 2) - .0051
    return B


# ---------------------------------------------------------------- features, model
def feat(i, A, date_i=None):
    """prior-day features for decisions on day i (rows < i only). date_i is needed when i is one past the last row."""
    date_i = A.dates[i] if date_i is None else date_i
    R = A.RET[i - 120:i]; m = A.MKT[i - 120:i]; ok = np.isfinite(R); nn = ok.sum(0); Rm = np.where(ok, R, 0); mm = np.where(ok, m[:, None], 0)
    mr, mx = Rm.sum(0) / np.maximum(nn, 1), mm.sum(0) / np.maximum(nn, 1)
    beta = ((Rm * mm).sum(0) / np.maximum(nn, 1) - mr * mx) / ((mm ** 2).sum(0) / np.maximum(nn, 1) - mx ** 2)
    vol = np.nanstd(A.RET[i - 60:i], axis=0); liq = np.nanmedian(A.AM[i - 20:i], axis=0); r20 = A.AC[i - 1] / A.AC[i - 21] - 1
    max20 = np.nanmax(A.RET[i - 20:i], axis=0); nlu = A.LU[i - 20:i].sum(0).astype(float); logp = np.log(A.CL[i - 1]); r5 = A.AC[i - 1] / A.AC[i - 6] - 1
    liqs = np.log(np.nanmedian(A.AM[i - 5:i], axis=0) / np.nanmedian(A.AM[i - 60:i], axis=0)); dd = A.AC[i - 1] / np.nanmax(A.AC[i - 60:i], axis=0) - 1
    gem = (A.GEM & (str(date_i) >= G20)).astype(float)
    F = np.column_stack([beta, vol, np.log(liq), r20, max20, nlu, logp, r5, liqs, dd, gem])
    el = (nn >= 100) & ~A.ST[i - 1] & (liq >= 3e7) & np.isfinite(F).all(1)
    return F, el


def zs(F, k):
    Z = np.full(F.shape, np.nan); x = F[k]; sd = x.std(0); sd[sd == 0] = 1; Z[k] = np.clip((x - x.mean(0)) / sd, -3, 3); Z[k, -1] = x[:, -1]; return Z


def sample(B, upto):
    """every 3rd trading day from 2010-07-01 whose 5-day label ends before row `upto`"""
    i0 = int(np.searchsorted(B.dates, '2010-07-01')); Zs, ys = [], []
    for i in range(i0, len(B.dates) - 5, 3):
        if i + 5 >= upto:
            break
        F, el = feat(i, B); k = el & np.isfinite(B.CL[i]) & ~B.LU[i]
        if k.sum() < 300:
            continue
        y = B.AOx[i + 5] / B.AC[i] - 1; kk = k & np.isfinite(y); Z = zs(F, k); Zs.append(Z[kk]); ys.append(y[kk])
    return np.vstack(Zs), np.concatenate(ys)


def logit(X, y, iters=60):
    """plain maximum-likelihood logistic regression by Newton steps; returns intercept, coefficients"""
    Xb = np.column_stack([np.ones(len(X)), X]); w = np.zeros(Xb.shape[1]); m = y.mean(); w[0] = np.log(m / (1 - m))
    for _ in range(iters):
        p = 1 / (1 + np.exp(-(Xb @ w))); g = Xb.T @ (y - p); H = (Xb * (p * (1 - p))[:, None]).T @ Xb
        d = np.linalg.solve(H + 1e-9 * np.eye(len(w)), g); w += d
        if np.abs(d).max() < 1e-10:
            break
    return float(w[0]), w[1:]


def half_of(d):
    return f'{d[:4]}H{1 if int(d[5:7]) <= 6 else 2}'


def half_start(h):
    return f'{h[:4]}-{"01" if h[5] == "1" else "07"}-01'


def fit(B, half):
    """model in force during `half`: trained on every sample whose label was complete before the first session of that half"""
    ri = int(np.searchsorted(B.dates, half_start(half))); Z, y = sample(B, ri); big = (y >= .2).astype(float)
    w = np.linalg.lstsq(np.column_stack([np.ones(len(Z)), Z[:, :4]]), np.clip(y, -.5, 1), rcond=None)[0]
    use = Z.std(0) > 0; b0, wl = logit(Z[:, use], big); wt = np.zeros(len(FN)); wt[use] = wl
    return dict(refit=str(B.dates[ri]) if ri < len(B.dates) else half_start(half), half=half, rule='expanding window, refit at the first session of Jan/Jul, 5-day label embargo',
                train_rows=int(len(Z)), train_big_rate=float(big.mean()), score4=dict(zip(FN[:4], w[1:].tolist())), tail=dict(zip(FN, wt.tolist())), tail_intercept=b0,
                solver='numpy newton', fitted_on=time.strftime('%Y-%m-%d'), data_last=str(B.dates[min(ri, len(B.dates)) - 1]))


def get_model(c, half):
    r = q(c, 'select body from model where half=%s', (half,))
    return json.loads(r[0][0]) if r else None


def put_model(c, M, half):
    many(c, 'replace into model values(%s,%s,%s,%s,now())', [(half, M['refit'], M['train_rows'], json.dumps(M))])


def rank(Z, k, M, pool=POOL):
    sc = np.where(k, Z[:, :4] @ np.array([M['score4'][f] for f in FN[:4]]), -np.inf); order = np.argsort(-sc); pm = np.zeros(len(sc), bool); pm[order[:min(pool, int(k.sum()))]] = True
    lin = M['tail_intercept'] + np.nan_to_num(Z) @ np.array([M['tail'][f] for f in FN]); return pm, 1 / (1 + np.exp(-lin)), sc


def make_list(B, i, date_i, M, names, extra=10):
    """list for the session after row i-1. Returns rows (dicts, in buying order) and the number of eligible stocks."""
    F, el = feat(i, B, date_i); Z = zs(F, el); pm, p, sc = rank(Z, el, M); order = np.argsort(-np.where(pm, p, -1))[:POOL]
    pr = B.CL[i - 1]; lim = np.where(B.GEM & (str(date_i) >= G20), .2, .1); rk = np.empty(len(sc)); rk[np.argsort(-sc, kind='stable')] = np.arange(1, len(sc) + 1); out = []
    for j, o in enumerate(order):
        if not pm[o]:
            break
        code = str(B.codes[o])
        out.append(dict(ord=j + 1, code=code, name=names.get(code, ''), tail_prob=float(p[o]), score_rank=int(rk[o]), close=float(pr[o]), limit_up=float(np.round(pr[o] * (1 + lim[o]) + 1e-6, 2)),
                        ret20=float(F[o, 3]), vol=float(F[o, 1]), beta=float(F[o, 0]), turnover20=float(np.exp(F[o, 2])), role='BUY' if j < K else ('reserve' if j < K + extra else 'pool')))
    return out, int(el.sum())


# ---------------------------------------------------------------- market data (only stock codes are sent)
def http(u, enc=None, tries=4):
    for k in range(tries):
        try:
            b = urllib.request.urlopen(urllib.request.Request(u, headers={'User-Agent': 'Mozilla/5.0', 'Referer': 'https://finance.sina.com.cn/'}), timeout=20).read(); return b.decode(enc, 'replace') if enc else b
        except Exception:
            time.sleep(1 + 2 * k)
    return None


def snapshot(codes, step=400):
    """Sina quote snapshot, a dozen requests for the whole market. After the close it holds the day's open, official previous close (already adjusted
    on ex-dividend days), close, volume and turnover. Returns code -> dict; codes without an answer are absent."""
    import re
    out = {}
    for i in range(0, len(codes), step):
        part = codes[i:i + step]; m = {sym(c): c for c in part}; t = http('https://hq.sinajs.cn/list=' + ','.join(m), 'gbk')
        if t is None:
            continue
        for k, v in re.findall(r'hq_str_(\w+)="(.*?)"', t):
            f = v.split(',')
            if k in m and len(f) > 31:
                try:
                    out[m[k]] = dict(name=f[0], open=float(f[1]), prev=float(f[2]), px=float(f[3]), vol=float(f[8]), amount=float(f[9]), day=f[30], qt=f[31])
                except ValueError:
                    pass
        time.sleep(.3)
    return out


def clean_name(x):
    x = x.replace(' ', '')
    return x[2:] if x[:2] in ('XD', 'XR', 'DR') else x


def sym(c):
    return c[-2:].lower() + c[:6]


def bars(code, n=40):
    """[(date, open, close, vol_lots)] forward-adjusted, oldest first; None on failure"""
    b = http(f'https://web.ifzq.gtimg.cn/appstock/app/fqkline/get?param={sym(code)},day,,,{n},qfq')
    try:
        d = json.loads(b)['data'][sym(code)]; k = d.get('qfqday') or d.get('day') or []
        return [(x[0], float(x[1]), float(x[2]), float(x[5])) for x in k]
    except Exception:
        return None


def fetch_names(codes):
    out = {}
    for i in range(0, len(codes), 60):
        t = http('https://qt.gtimg.cn/q=' + ','.join(sym(c) for c in codes[i:i + 60]), 'gbk') or ''
        for line in t.split(';'):
            f = line.split('~')
            if len(f) > 5:
                out[f[2]] = f[1]
    return out
