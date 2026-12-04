#!/usr/bin/env python3
"""Fetch the U.S. Treasury daily par yield curve CSV and write a compact
yields.json for the trading journal's Analyst tab to read same-origin.

Runs server-side (in a GitHub Action), so there's no CORS to work around —
this is the whole reason to do it this way instead of a client-side proxy.

Pulls a rolling multi-year window (YEARS_BACK) every run rather than just
the current year, so the chart has real history (like FRED's 5Y view)
instead of resetting every January. Treasury's per-year CSVs are small —
a few hundred KB each at most — so re-fetching the whole window each run
is trivial for a GitHub Action and self-heals if any single day was ever
parsed wrong, no need to read back the previous output and merge.

Stdlib only (urllib/csv/json) — no pip install needed in the workflow.
"""
import csv
import io
import json
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone

# How many years of history to keep, including the current year.
YEARS_BACK = 5

# ── Adjust this to wherever index.html actually lives in the repo ──
# e.g. "journal/yields.json" if index.html is under a journal/ folder.
OUTPUT_PATH = "data/yields.json"

# Treasury CSV column name -> compact key used in yields.json
FIELD_MAP = {"3 Mo": "m3", "2 Yr": "y2", "5 Yr": "y5", "10 Yr": "y10", "30 Yr": "y30"}


# Treasury moved these files around 2026-12-01; the old daily-treasury-rates.csv URL now 404s.
BASE = "https://home.treasury.gov/resource-center/data-chart-center/interest-rates/"
ARCHIVE = BASE + "daily-treasury-rate-archives/par-yield-curve-rates-{}.csv"
CURRENT_MONTH = BASE + "current-month/par-yield-curve/csv/current-month.csv"


def source_urls(years):
    """2023 and older live in one combined file; 2024 on has a file per year."""
    urls = []
    if years[0] <= 2023:
        urls.append(("1990-2023", ARCHIVE.format("1990-2023")))
    urls += [(str(y), ARCHIVE.format(y)) for y in years if y >= 2024]
    urls.append(("current month", CURRENT_MONTH))  # last, so it wins on overlap
    return urls


def fetch_csv(url):
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return resp.read().decode("utf-8")


def parse(text):
    reader = csv.DictReader(io.StringIO(text))
    rows = []
    for raw in reader:
        # the combined archive uses lowercase headers ("date", "10 yr")
        row = {(k or "").strip().lower(): v for k, v in raw.items()}
        date_str = row.get("date") or ""
        try:
            d = datetime.strptime(date_str, "%m/%d/%Y").date()
        except ValueError:
            continue
        out = {"d": d.isoformat()}
        ok = True
        for src, dst in FIELD_MAP.items():
            val = (row.get(src.lower()) or "").strip()
            if not val:
                ok = False
                break
            try:
                out[dst] = float(val)
            except ValueError:
                ok = False
                break
        if ok:
            rows.append(out)
    return rows


def main():
    current_year = datetime.now().year
    years = range(current_year - YEARS_BACK + 1, current_year + 1)
    by_date = {}
    fresh = False  # did this run get any current-year data?
    failed = []
    for name, url in source_urls(years):
        try:
            rows = parse(fetch_csv(url))
        except (urllib.error.URLError, TimeoutError) as e:
            print(f"Skipping {name}: {e}", file=sys.stderr)
            failed.append(name)
            continue
        rows = [r for r in rows if int(r["d"][:4]) >= years[0]]
        if not rows:
            print(f"Skipping {name}: no rows parsed", file=sys.stderr)
            failed.append(name)
            continue
        print(f"{name}: {len(rows)} rows, latest {max(r['d'] for r in rows)}")
        if name in (str(current_year), "current month"):
            fresh = True
        for r in rows:
            by_date[r["d"]] = r  # dedupe by date; later sources win on overlap

    if not by_date:
        # Don't overwrite a good file with an empty one if every fetch
        # failed or Treasury's page format changed.
        print("No rows parsed for any year — aborting without touching " + OUTPUT_PATH, file=sys.stderr)
        sys.exit(1)
    if not fresh:
        # fail loudly instead of committing a "new" file with no new data
        print("No current-year data — aborting without touching " + OUTPUT_PATH, file=sys.stderr)
        sys.exit(1)

    if failed:
        # keep history already on disk for anything that failed this run
        try:
            with open(OUTPUT_PATH) as f:
                for r in json.load(f).get("rows", []):
                    if int(r["d"][:4]) >= years[0]:
                        by_date.setdefault(r["d"], r)
        except (OSError, ValueError):
            pass

    rows = sorted(by_date.values(), key=lambda r: r["d"])
    payload = {"fetchedAt": datetime.now(timezone.utc).isoformat(), "rows": rows}
    with open(OUTPUT_PATH, "w") as f:
        json.dump(payload, f, separators=(",", ":"))
    print(f"Wrote {len(rows)} rows to {OUTPUT_PATH}, latest {rows[-1]['d']}")


if __name__ == "__main__":
    main()
