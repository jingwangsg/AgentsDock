"""Record an action intent before an RPC and an append-only receipt after it."""
import argparse
import datetime
import os
import re
from pathlib import Path
import sqlite3

PHASES = ("intent", "submitted", "verifying", "unknown", "blocked", "verified", "superseded")


def ledger(book):
    os.umask(0o077)
    book.mkdir(mode=0o700, parents=True, exist_ok=True)
    db = sqlite3.connect(book / "actions.sqlite3", timeout=20, isolation_level=None)
    db.executescript("""
        CREATE TABLE IF NOT EXISTS actions (
            action_key TEXT PRIMARY KEY, resource TEXT NOT NULL, phase TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS one_open ON actions(resource)
            WHERE phase NOT IN ('verified','superseded');
        CREATE TABLE IF NOT EXISTS reviewed_rounds (round_id TEXT PRIMARY KEY, at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS receipts (
            id INTEGER PRIMARY KEY, action_key TEXT NOT NULL,
            at TEXT NOT NULL, phase TEXT NOT NULL, evidence TEXT NOT NULL);
    """)
    return db


def record(db, key, phase, note, *, resource=None):
    now = datetime.datetime.now(datetime.timezone.utc).isoformat()
    db.execute("BEGIN IMMEDIATE")
    try:
        if resource is not None:
            db.execute("INSERT INTO actions VALUES(?,?,?)", (key, resource, "intent"))
        elif db.execute("UPDATE actions SET phase=? WHERE action_key=? AND phase NOT IN ('verified','superseded')",
                        (phase, key)).rowcount != 1:
            raise ValueError("no open intent with this key")
        db.execute("INSERT INTO receipts(action_key,at,phase,evidence) VALUES(?,?,?,?)",
                   (key, now, phase, note))
        db.commit()
    except BaseException:
        db.rollback()
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="op", required=True)
    claim = sub.add_parser("claim")
    claim.add_argument("resource")
    claim.add_argument("key")
    claim.add_argument("evidence")
    update = sub.add_parser("record")
    update.add_argument("key")
    update.add_argument("phase", choices=PHASES[1:])
    update.add_argument("evidence")
    sub.add_parser("open")
    sub.add_parser("unreviewed")
    review = sub.add_parser("reviewed")
    review.add_argument("round_id")
    args = parser.parse_args()
    book = Path.home() / ".agentsdock/nightwatch"
    db = ledger(book)
    if args.op == "unreviewed":
        reviewed = {r[0] for r in db.execute("SELECT round_id FROM reviewed_rounds")}
        for path in sorted((book / "rounds").glob("*.json.gz")):
            label = path.name.removesuffix(".json.gz")
            if label not in reviewed:
                print(label)
    elif args.op == "reviewed":
        label = args.round_id
        if not re.fullmatch(r"\d{8}T\d{6}Z-[a-f0-9]{8}", label) or not (book / "rounds" / (label + ".json.gz")).is_file():
            raise SystemExit("Unknown round")
        db.execute("INSERT OR IGNORE INTO reviewed_rounds VALUES(?,?)",
                   (label, datetime.datetime.now(datetime.timezone.utc).isoformat()))
    elif args.op == "open":
        for row in db.execute("SELECT a.resource,a.action_key,a.phase,r.at,r.evidence FROM actions a "
                              "JOIN receipts r ON r.id=(SELECT MAX(id) FROM receipts WHERE action_key=a.action_key) "
                              "WHERE a.phase NOT IN ('verified','superseded') ORDER BY r.id"):
            print(*row, sep="\t")
    else:
        try:
            record(db, args.key, "intent" if args.op == "claim" else args.phase, args.evidence,
                   resource=getattr(args, "resource", None))
        except sqlite3.IntegrityError:
            raise SystemExit("Existing intent for this key or resource. Reconcile its receipt before issuing an RPC.")
