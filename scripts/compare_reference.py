#!/usr/bin/env python3
"""Compare undiscounted cfcalc cashflows with a reference ZIP (standard library only)."""

import argparse
import csv
from collections import Counter
from datetime import date, datetime
from decimal import Decimal, InvalidOperation
import io
from pathlib import Path
import subprocess
import sys
import tempfile
from zipfile import BadZipFile, ZipFile


ROOT = Path(__file__).resolve().parents[1]
REFERENCE_TYPES = {
    "interest_payment": "INTEREST",
    "principal_payment": "PRINCIPAL",
    "close_payment": "PRINCIPAL",
    "prepayment": "PREPAYMENT",
    "repricing": "REPRICING",
    "sub_payment": "sub_payment",
    "sub_repricing": "sub_repricing",
}
AMOUNTS = ("amount", "balance_before", "balance_after")


def rows(source):
    return csv.DictReader(source, delimiter=";")


def read_reference(archive_path):
    files = {}
    with ZipFile(archive_path) as archive:
        for member in archive.infolist():
            if member.is_dir() or not member.filename.lower().endswith(".csv"):
                continue
            with archive.open(member) as source:
                names = set(rows(io.TextIOWrapper(source, encoding="utf-8-sig")).fieldnames or [])
            if {"deal_id", "payment_type", "payment_dttm", "in_principal_amt", "out_principal_amt"} <= names:
                kind = "expected"
            elif {"deal_id", "discriminator", "report_dttm", "rate_type_cd"} <= names:
                kind = "deals"
            else:
                continue
            if kind in files:
                raise ValueError(f"multiple {kind} CSVs in archive")
            files[kind] = archive.read(member)
    if files.keys() != {"deals", "expected"}:
        raise ValueError("archive must contain one input deals CSV and one reference cashflow CSV")
    return files


def decimal(value):
    number = Decimal(value or "0")
    if not number.is_finite():
        raise ValueError(f"non-finite amount: {value}")
    return number


def aggregate(records, reference, deal_ids):
    result = {}
    for row in records:
        deal_id = int(row["deal_id"])
        if deal_id not in deal_ids:
            continue
        if reference:
            kind = row["payment_type"]
            if kind == "time_bucket_end":
                continue
            event_type = REFERENCE_TYPES[kind]
            when = datetime.strptime(row["payment_dttm"], "%d.%m.%Y").date()
            before, after = map(decimal, (row["in_principal_amt"], row["out_principal_amt"]))
            amount = decimal(row["princpl_payment_amt"] if kind == "close_payment" else row["payment_amt"])
            if kind == "close_payment" and amount == 0:
                continue
        else:
            event_type = row["event_type"]
            when = date.fromisoformat(row["cashflow_date"])
            before, after = map(decimal, (row["balance_before"], row["balance_after"]))
            amount = decimal(row["total_cf"])
        key = (deal_id, when, event_type)
        if key in result:
            old_amount, before, _ = result[key]
            amount += old_amount
        result[key] = amount, before, after
    return result


def compare(expected, actual, tolerance, detail_path):
    counts = {}
    differences = []
    for key in sorted(expected.keys() | actual.keys()):
        deal_id, when, kind = key
        count = counts.setdefault(kind, Counter())
        want, got = expected.get(key), actual.get(key)
        count["expected"] += want is not None
        count["actual"] += got is not None
        if want is None or got is None:
            status = "extra" if want is None else "missing"
            count[status] += 1
            differences.append([deal_id, when, kind, status, "", *(want or ("",) * 3), *(got or ("",) * 3)])
            continue
        count["paired"] += 1
        failed = [name for name, a, b in zip(AMOUNTS, want, got) if abs(a - b) > tolerance]
        count["amount_ok"] += "amount" not in failed
        count["balances_ok"] += all(name not in failed for name in AMOUNTS[1:])
        if failed:
            differences.append([deal_id, when, kind, "value", ",".join(failed), *want, *got])
    fields = ("expected", "actual", "paired", "missing", "extra", "amount_ok", "balances_ok")
    print("event_type;" + ";".join(fields))
    for kind, count in sorted(counts.items()):
        print(kind + ";" + ";".join(str(count[name]) for name in fields))
    if detail_path:
        with detail_path.open("x", encoding="utf-8", newline="") as handle:
            writer = csv.writer(handle, delimiter=";")
            writer.writerow(
                ["deal_id", "date", "event_type", "difference", "fields"]
                + [f"{side}_{name}" for side in ("expected", "actual") for name in AMOUNTS]
            )
            writer.writerows(differences)
    return bool(differences)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--cfcalc", type=Path, default=ROOT / "target/debug/cfcalc")
    parser.add_argument("--discount-curve", type=Path, default=ROOT / "data/demo_curves.csv")
    parser.add_argument("--indicator", action="append", metavar="CODE=CSV",
                        help="override indicator history; repeat for multiple indicators")
    parser.add_argument("--fixed-only", action="store_true",
                        help="only fixed main/subsidy rates, excluding reference prepayments")
    parser.add_argument("--details", type=Path, help="write mismatches to a new CSV")
    parser.add_argument("--tolerance", type=Decimal, default=Decimal("0.01"))
    parser.add_argument("--strict", action="store_true", help="exit 1 for mismatches")
    args = parser.parse_args()
    if not args.tolerance.is_finite() or args.tolerance < 0:
        parser.error("--tolerance must be finite and nonnegative")
    try:
        files = read_reference(args.archive)
        deals = list(rows(io.StringIO(files["deals"].decode("utf-8-sig"))))
        reference = list(rows(io.StringIO(files["expected"].decode("utf-8-sig"))))
        prepays = {int(row["deal_id"]) for row in reference if row["payment_type"] == "prepayment"}
        ids = {
            int(row["deal_id"]) for row in deals
            if not args.fixed_only
            or (row["rate_type_cd"].strip().upper() == "FIXED"
                and (row.get("sub_rate_type_cd") or "").strip().upper() in {"", "FIXED"}
                and int(row["deal_id"]) not in prepays)
        }
        if not ids:
            raise ValueError("no deals selected")
        # A final settlement can add to a same-day principal payment, e.g. after capitalization.
        reference.sort(key=lambda row: row["payment_type"] == "close_payment")
        expected = aggregate(reference, True, ids)
        with tempfile.TemporaryDirectory() as work:
            input_path = Path(work) / "deals.csv"
            input_path.write_bytes(files["deals"])
            command = [str(args.cfcalc.resolve()), "--deals", str(input_path),
                       "--discount-curve", str(args.discount_curve.resolve())]
            for indicator in args.indicator or [f"CBKEY1M={ROOT / 'data/cbkey1m.csv'}"]:
                command.extend(("--indicator", indicator))
            if args.fixed_only:
                command.extend(("--deal-id", ",".join(map(str, sorted(ids)))))
            run = subprocess.run(command, capture_output=True, text=True, encoding="utf-8")
        sys.stderr.write(run.stderr)
        output = rows(io.StringIO(run.stdout))
        if not {"deal_id", "cashflow_date", "event_type", "total_cf", "balance_before", "balance_after"} <= set(output.fieldnames or []):
            raise ValueError(f"cfcalc returned no usable cashflow CSV (exit {run.returncode})")
        actual = aggregate(output, False, ids)
        print(f"deals={len(ids)} tolerance={args.tolerance}", file=sys.stderr)
        different = compare(expected, actual, args.tolerance, args.details)
        return 2 if run.returncode else int(args.strict and different)
    except (OSError, ValueError, KeyError, InvalidOperation, BadZipFile, csv.Error) as error:
        print(f"compare_reference: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
