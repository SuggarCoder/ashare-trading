"""Static status page for the paper accounts (stock basket = main, 510500 = control). Written atomically into the nginx web root."""
import html, json, os
from datetime import datetime
from zoneinfo import ZoneInfo

TZ = ZoneInfo('Asia/Shanghai')
TAG = {'high': '高位', 'mid': '中位', 'low': '低位', None: '未知'}
START = 200000.0
CSS = """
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
"""


def kv(c, k, d=None):
    r = c.execute('select v from kv where k=?', (k,)).fetchone()
    return json.loads(r[0]) if r else d


def table(head, rows, left=()):
    if not rows:
        return '<div class="wrap"><div class="empty">暂无记录</div></div>'
    h = ''.join(f'<th class="l">{x}</th>' if i in left else f'<th>{x}</th>' for i, x in enumerate(head))
    b = ''.join('<tr>' + ''.join(f'<td class="l">{x}</td>' if i in left else f'<td>{x}</td>' for i, x in enumerate(r)) + '</tr>' for r in rows)
    return f'<div class="wrap"><table><thead><tr>{h}</tr></thead><tbody>{b}</tbody></table></div>'


def num(x, n=2):
    return '—' if x is None else f'{x:,.{n}f}'


def pct(x, n=2):
    if x is None:
        return '—'
    return f'<span class="{"up" if x > 0 else ("down" if x < 0 else "")}">{x:+.{n}f}%</span>'


def cls(x):
    return 'up' if x > 0 else ('down' if x < 0 else '')


def has(c, t):
    return c.execute("select 1 from sqlite_master where type='table' and name=?", (t,)).fetchone() is not None


def render(c):
    now = datetime.now(TZ); cash = kv(c, 'cash', 0.); n = kv(c, 'shares', 0); hb = kv(c, 'heartbeat') or {}; td = kv(c, 'today') or {}
    entry = kv(c, 'entry'); ps = kv(c, 'pending_sell'); pb = kv(c, 'pending_buy')
    px = hb.get('etf'); nav = cash + n * (px or 0); ret = (nav / START - 1) * 100
    # ---- stock basket
    ccash = kv(c, 'combo_cash', START); pos = kv(c, 'combo_pos') or {}; cpx = kv(c, 'combo_px') or {}; cps = kv(c, 'combo_pending_sell'); cpb = kv(c, 'combo_pending_buy')
    meta = kv(c, 'combo_list_meta') or {}; ct = kv(c, 'combo_today') or {}; df = kv(c, 'combo_sell_close') or {}
    mv = sum(h['shares'] * (cpx.get(k, {}).get('px') or h['price']) for k, h in pos.items()); cnav = ccash + mv; cret = (cnav / START - 1) * 100
    prows = []
    for k, h in pos.items():
        p = cpx.get(k, {}); last = p.get('px') or h['price']; prev = p.get('prev')
        prows.append([f'{k[:6]} {html.escape(h["name"])}', f'{h["shares"]:,}', num(h['price']), h['date'], num(last), pct((last / prev - 1) * 100) if prev else '—', pct((last / h['price'] - 1) * 100), num(h['shares'] * last, 0),
                      '收盘卖出' if k in df.get('codes', []) and df.get('date') == td.get('date') else ''])
    fresh = None
    if hb.get('ts'):
        fresh = (now.replace(tzinfo=None) - datetime.strptime(hb['ts'], '%Y-%m-%d %H:%M:%S')).total_seconds()
    tag = td.get('tag'); lv = td.get('level')
    gate = {'high': '高位：提示只记录，不开仓', 'mid': '中位：提示后买入', 'low': '低位：提示后买入'}.get(tag, '位置数据未就绪')
    if ps or cps:
        action = '510500 收盘已跌破 5 日线，下一交易日开盘卖出（个股组合和 510500 同时卖）'
    elif pb or cpb:
        action = f'等待 {(pb or cpb)["at"]} 这根 K 线收盘买入：个股组合买名单前 20 只，对照账户买 510500'
    elif n or pos:
        action = f'持仓中（{entry["date"]} 买入），等待 510500 收盘跌破 5 日线' if entry else '持仓中，等待 510500 收盘跌破 5 日线'
    else:
        action = '空仓，等待 13:05–14:30 的提示'
    sig = c.execute('select date,hm,z30,oi30,level,tag,action,etf from signals order by date desc limit 60').fetchall()
    tr = c.execute('select date,time,side,price,shares,fee,cash,note from trades order by id desc limit 60').fetchall()
    nv = dict((r[0], r) for r in c.execute('select date,close,shares,cash,nav,note from nav order by date desc limit 60').fetchall())
    ctr = c.execute('select date,time,side,code,name,price,shares,fee,cash,note from combo_trades order by id desc limit 120').fetchall() if has(c, 'combo_trades') else []
    cnv = dict((r[0], r) for r in c.execute('select date,cash,mv,nav,note from combo_nav order by date desc limit 60').fetchall()) if has(c, 'combo_nav') else {}
    d = td.get('date'); bars = c.execute("select hm,c,oi,z30,oi30 from bars where date=? and hm>='13:05' and hm<='14:30' order by hm desc", (d,)).fetchall() if d else []
    ev = c.execute("select ts,kind,msg from events where kind in ('fault','error','warn') order by ts desc limit 8").fetchall()
    # ---- list for the next entry
    ld = meta.get('data_date'); lrows = []
    if ld and has(c, 'combo_list'):
        for o, code, name, p, sr, cl, up, r20, tv, role in c.execute('select ord,code,name,tail_prob,score_rank,close,limit_up,ret20,turnover20,role from combo_list where data_date=? and ord<=30 order by ord', (ld,)):
            lrows.append([o, f'{code[:6]} {html.escape(name or "")}', '<span class="hit">买入</span>' if role == 'BUY' else '替补', num(cl), num(up), pct(r20 * 100, 1), num(tv / 1e8), sr, f'{p * 100:.2f}%'])
    th = td.get('tau') or 2.191
    zrows = []
    for hm, cl, oi, z, o in bars:
        hit = z is not None and o is not None and z >= th and o >= th
        f = lambda v: '—' if v is None else (f'<span class="hit">{v:.2f}</span>' if v >= th else f'{v:.2f}')
        zrows.append([hm, num(cl, 1), num(oi, 0), f(z), f(o), '<span class="hit">满足</span>' if hit else ''])
    srows = [[a, b, num(z), num(o), num(l), TAG.get(t, t), html.escape(x), num(e, 3)] for a, b, z, o, l, t, x, e in sig]
    trows = [[a, b, '买入' if s == 'buy' else '卖出', num(p, 3), f'{q:,}', num(f), num(k), html.escape(m or '')] for a, b, s, p, q, f, k, m in tr]
    crows = [[a, b, '买入' if s == 'buy' else '卖出', f'{code[:6]} {html.escape(nm or "")}', num(p), f'{q:,}', num(p * q, 0), num(f), num(k), html.escape(m or '')] for a, b, s, code, nm, p, q, f, k, m in ctr]
    nrows = []
    for a in sorted(set(nv) | set(cnv), reverse=True)[:40]:
        x = cnv.get(a); y = nv.get(a)
        nrows.append([a, num(x[3]) if x else '—', pct((x[3] / START - 1) * 100) if x else '—', num(y[4]) if y else '—', pct((y[4] / START - 1) * 100) if y else '—',
                      pct((x[3] - y[4]) / START * 100) if x and y else '—', num(y[1], 3) if y else '—', html.escape(((x[4] if x else '') + ' ' + (y[5] if y else '')).strip())])
    erows = [[a, b, html.escape(m[:110])] for a, b, m in ev]
    stale = fresh is not None and fresh > 120 and now.weekday() < 5 and ('09:30' <= now.strftime('%H:%M') <= '11:30' or '13:00' <= now.strftime('%H:%M') <= '15:00')
    lnote = f'数据截至 {ld} 收盘，{meta.get("made", "")} 生成，模型重训日 {meta.get("model", "—")}，可选股票 {meta.get("eligible", "—")} 只。' if ld else '名单尚未生成。'
    lwarn = f'<div class="note bad">今天使用的名单数据截至 {ct.get("list_date")}，不是上一交易日的最新名单；如有提示仍按这份名单买入。</div>' if ct.get('stale') and ct.get('date') == d else ''
    return f"""<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta http-equiv="refresh" content="60"><title>IF 跟随模拟盘</title><style>{CSS}</style></head><body><main>
<h1>IF 跟随模拟盘</h1><div class="sub">模拟交易，不是真实成交，也不构成投资建议。页面生成于 {now.strftime('%F %T')}（北京时间），行情时间 {hb.get('qt', '—')}。</div>
{'<div class="note bad">行情已超过 2 分钟没有更新，当前信号和成交暂停。</div>' if stale else ''}
<div class="grid">
<div class="tile"><span>个股组合净值（主账户）</span><b>{cnav:,.2f}</b><span class="{cls(cret)}">{cret:+.2f}%（起始 200,000）</span></div>
<div class="tile"><span>510500 净值（对照）</span><b>{nav:,.2f}</b><span class="{cls(ret)}">{ret:+.2f}%，{f'{n:,} 股' if n else '空仓'}，现价 {num(px, 3)}</span></div>
<div class="tile"><span>今日位置（{td.get('level_date', '—')} 收盘）</span><b>{TAG.get(tag, tag)} {num(lv)}</b><span>中证 500，1000 日分位</span></div>
<div class="tile"><span>IF 合约</span><b>{hb.get('contract', '—')}</b><span>现价 {num(hb.get('c'), 1)}，持仓 {num(hb.get('oi'), 0)}</span></div>
</div>
<div class="note"><b>当前状态：</b>{html.escape(action)}。{html.escape(gate)}。</div>
<h2>个股组合持仓（现金 {ccash:,.2f}）</h2>{table(['股票', '股数', '买入价', '买入日', '现价', '今日', '持仓盈亏', '市值', ''], prows, (0,))}
<h2>下一次提示时买入的名单</h2>{lwarn}{table(['顺序', '股票', '角色', '收盘', '涨停价', '20 日涨幅', '20 日成交额（亿）', '打分名次', '暴涨概率'], lrows, (1,))}
<div class="small">{lnote}出现提示且位置不在高位时，按顺序买前 20 只，各占约二十分之一（按剩余现金均分，100 股整数倍）；买入那一刻停牌、无成交或涨停的跳过，由下一只替补。</div>
<h2>今日 IF 30 分钟信号（13:05–14:30，两项都 ≥{th:.2f} 才提示）</h2>{table(['时间', 'IF 收盘', '持仓', '价格 z', '持仓 z', ''], zrows, (0,))}
<h2>提示记录</h2>{table(['日期', '时间', '价格 z', '持仓 z', '分位', '位置', '处理', '510500'], srows, (0, 6))}
<h2>每日净值</h2>{table(['日期', '个股组合', '累计', '510500 对照', '累计', '领先', '510500 收盘', '备注'], nrows, (0, 7))}
<h2>个股组合成交</h2>{table(['日期', '时间', '方向', '股票', '价格', '股数', '金额', '费用', '成交后现金', '备注'], crows, (0, 3, 9))}
<h2>510500 对照账户成交</h2>{table(['日期', '时间', '方向', '价格', '股数', '费用', '成交后现金', '备注'], trows, (0, 7))}
<h2>规则</h2><div class="note"><b>信号和出场（两个账户相同）：</b>13:05–14:30，IF 最近 30 分钟价格 z 和持仓 z 都达到当年阈值（现为 {th:.2f}）时提示，当日只取第一次。阈值每年第一个交易日重算一次：取此前 1000 个交易日里信号强度排在前 4% 的分界值，全年不变（2026-12-04 起由固定的 2.19 改为按年滚动）。中证 500 前一日收盘的 1000 日分位高于 2/3 不开仓。提示后下一根 5 分钟收盘买入，510500 收盘低于 5 日线后次日开盘卖出。
<br><b>个股组合（主账户，2026-12-02 定规则，2026-12-03 由 5 只改为 20 只）：</b>每晚用全市场日线给股票打分，取打分前 50 只，再按暴涨概率取前 20 只，等权买入；个股开盘跌停的改在当日收盘卖，停牌的等复牌。权重用全部历史数据估计，每年 1 月和 7 月的第一个交易日重训。单边成本 0.15%，100 股整数倍，现金不计利息。
<br><b>510500 对照账户：</b>同一信号全仓买 510500，单边成本 0.05%。
<br><b>账本说明：</b>个股组合 2026-11-23、11-27 两笔是 2026-12-03 按 20 只的规则事后重算的（当时的 5 分钟收盘价），不是当时的实时模拟；12-03 午后起为实时模拟。改为 20 只的原因：模型和候选池不变，只是不再押 5 只，减少单只股票运气对结果的影响。
<br><b>回测：</b>个股组合 84 笔（2017-05 至 2025-07，每次预测都只用当时之前的数据）：买 20 只每笔 1.83%，同期 510500 每笔 1.00%；年化 17.7%，夏普 1.41，最大回撤 −11.7%；2017 年跑输 510500；领先 510500 的部分约 45% 来自最好的 3 笔交易，一半左右的交易不赚钱（原先买 5 只：每笔 1.94%，夏普 1.20，最大回撤 −13.4%，约 60% 来自最好的 3 笔）。510500 规则本身回测 2015-01 至 2026-10：年化 6.44%，夏普 0.83，最大回撤 −10.7%。两者都是事后挑选的结果，未通过验收，实盘预期应明显低于回测。计数从 2026-11-05 起。</div>
<h2>数据异常</h2>{table(['时间', '类型', '内容'], erows, (0, 2))}
</main></body></html>"""


def write(c, web):
    os.makedirs(web, exist_ok=True); p = os.path.join(web, 'index.html'); t = p + '.tmp'
    with open(t, 'w', encoding='utf-8') as f:
        f.write(render(c))
    os.chmod(t, 0o644); os.replace(t, p)
