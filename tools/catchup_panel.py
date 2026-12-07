#!/usr/bin/env python3
"""Fill the trading days between the end of the stock panel and the latest day of the Eastmoney valuation report (every A share
of a day in about 12 requests, one per second). install.sh runs it once after loading the seed; the nightly job does the same
before it appends a new day, so this is only needed by hand after a failure.

  python tools/catchup_panel.py --check    only print what is missing
  python tools/catchup_panel.py            fill

A day that is still running is never written: the report gets a day only after its close."""
import os, sys
from datetime import datetime
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'app')); os.chdir(os.path.join(ROOT, 'app'))
argv = sys.argv[1:]; sys.argv = sys.argv[:1]
import combo_core as cc
import nightly

c = cc.connect(); last = str(cc.q(c, 'select max(date) from daily')[0][0]); now = datetime.now(nightly.TZ)
days = nightly.report_days(last, None if now.strftime('%H:%M') >= '15:30' else now.strftime('%Y-%m-%d'))
if days is None:
    sys.exit('the report host does not answer from this address; the panel stays at ' + last)
print('panel ends', last, '| days to fill:', days or 'none', flush=True)
if days and '--check' not in argv:
    done = nightly.update_from_report(c, days)
    print('written', done, '| rows per day:', cc.q(c, 'select date,count(*),sum(amount is null) from daily where date>%s group by date order by date', (last,)))
    if len(done) < len(days):
        sys.exit('not every day could be written; run it again later')
