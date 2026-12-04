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
import xml.etree.ElementTree as ET
from datetime import datetime, timezone

# How many years of history to keep, including the current year.
YEARS_BACK = 5

# ── Adjust this to wherever index.html actually lives in the repo ──
# e.g. "journal/yields.json" if index.html is under a journal/ folder.
OUTPUT_PATH = "data/yields.json"

# Treasury CSV column name -> compact key used in yields.json
FIELD_MAP = {"3 Mo": "m3", "2 Yr": "y2", "5 Yr": "y5", "10 Yr": "y10", "30 Yr": "y30"}


def year_url(year):
    return (
        "https://home.treasury.gov/resource-center/data-chart-center/interest-rates/"
        f"daily-treasury-rates.csv/{year}/all?type=daily_treasury_yield_curve"
        f"&field_tdr_date_value={year}&page&_format=csv"
    )


# Fallback: Treasury's XML feed, used when the CSV download fails for a year.
XML_MAP = {"BC_3MONTH": "m3", "BC_2YEAR": "y2", "BC_5YEAR": "y5", "BC_10YEAR": "y10", "BC_30YEAR": "y30"}


def xml_url(year):
    return (
        "https://home.treasury.gov/resource-center/data-chart-center/interest-rates/"
        f"pages/xml?data=daily_treasury_yield_curve&field_tdr_date_value={year}"
    )


def parse_xml(text):
    rows = []
    for node in ET.fromstring(text).iter():
        if not node.tag.endswith("}properties"):
            continue
        f = {c.tag.split("}")[-1]: (c.text or "").strip() for c in node}
        try:
            out = {"d": datetime.strptime(f.get("NEW_DATE", "")[:10], "%Y-%m-%d").date().isoformat()}
            for src, dst in XML_MAP.items():
                out[dst] = float(f.get(src, ""))
        except ValueError:
            continue
        rows.append(out)
    return rows


def fetch_year(year):
    for name, url, parser in (("CSV", year_url(year), parse), ("XML", xml_url(year), parse_xml)):
        try:
            rows = parser(fetch_csv(url))
        except (urllib.error.URLError, TimeoutError, ET.ParseError) as e:
            print(f"{year} {name} failed: {e}", file=sys.stderr)
            continue
        if rows:
            print(f"{year}: {len(rows)} rows from {name}")
            return rows
        print(f"{year} {name}: no rows parsed", file=sys.stderr)
    return []


# Backup: FRED's keyless CSV (same constant-maturity series, can post a day later).
FRED_MAP = {"DGS3MO": "m3", "DGS2": "y2", "DGS5": "y5", "DGS10": "y10", "DGS30": "y30"}


def fetch_fred(start_year):
    by_date = {}
    for sid, key in FRED_MAP.items():
        url = f"https://fred.stlouisfed.org/graph/fredgraph.csv?id={sid}&cosd={start_year}-01-01"
        try:
            lines = list(csv.reader(io.StringIO(fetch_csv(url))))
        except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
            print(f"FRED {sid} failed: {e}", file=sys.stderr)
            return []
        n = 0
        for line in lines[1:]:
            try:
                d = datetime.strptime(line[0], "%Y-%m-%d").date().isoformat()
                val = float(line[1])
            except (ValueError, IndexError):
                continue  # holidays are blank or "."
            by_date.setdefault(d, {"d": d})[key] = val
            n += 1
        if not n:
            print(f"FRED {sid}: no rows parsed", file=sys.stderr)
            return []
    return [r for r in by_date.values() if len(r) == len(FRED_MAP) + 1]


def fetch_csv(url):
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return resp.read().decode("utf-8")


def parse(text):
    reader = csv.DictReader(io.StringIO(text))
    rows = []
    for row in reader:
        date_str = row.get("Date", "")
        try:
            d = datetime.strptime(date_str, "%m/%d/%Y").date()
        except ValueError:
            continue
        out = {"d": d.isoformat()}
        ok = True
        for src, dst in FIELD_MAP.items():
            val = (row.get(src) or "").strip()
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
    years_ok = 0
    for year in years:
        # One bad year shouldn't block updating the rest.
        rows = fetch_year(year)
        if not rows:
            continue
        years_ok += 1
        for r in rows:
            by_date[r["d"]] = r  # dedupe by date; later years win on overlap

    fred_rows = []
    if years_ok < len(years):
        fred_rows = fetch_fred(years[0])
        print(f"FRED backup: {len(fred_rows)} rows")
        for r in fred_rows:
            by_date.setdefault(r["d"], r)  # Treasury wins where both have a date

    if not by_date:
        # Don't overwrite a good file with an empty one if every fetch
        # failed or Treasury's page format changed.
        print("No rows parsed for any year — aborting without touching " + OUTPUT_PATH, file=sys.stderr)
        sys.exit(1)

    if years_ok < len(years):
        # keep history already on disk for any year that failed this run
        try:
            with open(OUTPUT_PATH) as f:
                for r in json.load(f).get("rows", []):
                    if r["d"][:4] >= str(years[0]):
                        by_date.setdefault(r["d"], r)
        except (OSError, ValueError):
            pass

    rows = sorted(by_date.values(), key=lambda r: r["d"])
    payload = {"fetchedAt": datetime.now(timezone.utc).isoformat(), "rows": rows}
    with open(OUTPUT_PATH, "w") as f:
        json.dump(payload, f, separators=(",", ":"))
    print(f"Wrote {len(rows)} rows across {years_ok}/{len(years)} years to {OUTPUT_PATH}")


if __name__ == "__main__":
    main()
