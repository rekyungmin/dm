import argparse
import json
import sqlite3
import subprocess
import tempfile
import uuid
from contextlib import closing
from pathlib import Path


DAY_NS = 86_400_000_000_000
REPO = Path(__file__).resolve().parents[1]


class Fixture:
    def __init__(self, binary, directory):
        self.binary = binary
        self.directory = directory
        directory.mkdir()
        self.database = directory / "mail.sqlite3"

    def run(self, *args, session=None):
        env = {
            "HOME": str(self.directory),
            "DM_HOME": str(self.directory),
            "DM_NO_DISCOVERY": "1",
            "PATH": str(self.directory / "empty-path"),
        }
        if session:
            env["DM_SESSION_ID"] = session
        result = subprocess.run(
            [self.binary, "--json", *args],
            cwd=self.directory,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        if result.returncode:
            raise RuntimeError(result.stdout + result.stderr)
        return json.loads(result.stdout)


def snapshot(fixture, db):
    storage = fixture.run("storage")
    live = {
        key: storage[key]
        for key in ("database_bytes", "wal_bytes", "shared_memory_bytes", "total_bytes")
    }
    checkpoint(db)
    settled = fixture.run("storage")
    page_size = db.execute("PRAGMA page_size").fetchone()[0]
    reusable_pages = db.execute("PRAGMA freelist_count").fetchone()[0]
    return {
        "message_rows": storage["messages"] + storage["retained_receipts"],
        "body_bytes": storage["body_bytes"],
        "redacted_receipts": storage["retained_receipts"],
        "before_checkpoint": live,
        "checkpointed_database_bytes": settled["database_bytes"],
        "reusable_bytes_within_db": reusable_pages * page_size,
    }


def checkpoint(db):
    busy, _, _ = db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
    if busy:
        raise RuntimeError("The isolated checkpoint could not acquire a lock.")


def retained_samples(original, fixture, pairs):
    with closing(sqlite3.connect(fixture.database)) as db:
        original.backup(db)
        db.execute("PRAGMA journal_mode = WAL")
        result = {}
        previous_age = 0
        for age in (31, 91):
            delta = (age - previous_age) * DAY_NS
            with db:
                db.execute(
                    "UPDATE dm_messages SET created_at = created_at - ?, "
                    "completed_at = completed_at - ?, notify_at = notify_at - ?",
                    (delta, delta, delta),
                )
            checkpoint(db)
            fixture.run("cleanup")
            sample = snapshot(fixture, db)
            expected = pairs * 2 if age == 31 else 0
            counts = sample["message_rows"], sample["redacted_receipts"], sample["body_bytes"]
            if counts != (expected, expected, 0):
                raise RuntimeError(f"Unexpected retention result at day {age}: {sample}")
            result[f"day_{age}"] = sample
            previous_age = age
        return result


def measure(binary, root, milestones, body_size):
    fixture = Fixture(binary, root / "live")
    asker, reviewer = (
        fixture.run("connect", "--name", name)["id"] for name in ("asker", "reviewer")
    )
    full, extra = divmod(body_size, len("답".encode()))
    body = "답" * full + "x" * extra
    samples = []
    with closing(sqlite3.connect(fixture.database)) as db:
        if db.execute("PRAGMA journal_mode").fetchone()[0] != "wal":
            raise RuntimeError("Expected SQLite WAL mode.")
        baseline = snapshot(fixture, db)
        for pairs in range(1, max(milestones) + 1):
            question = fixture.run(
                "ask", reviewer, body, "--request-id", str(uuid.uuid4()), session=asker
            )
            fixture.run(
                "reply", body, "--to-message", question["id"],
                "--request-id", str(uuid.uuid4()), session=reviewer,
            )
            if pairs in milestones:
                live = snapshot(fixture, db)
                counts = live["message_rows"], live["body_bytes"]
                if counts != (pairs * 2, pairs * 2 * body_size):
                    raise RuntimeError(f"Unexpected live counts: {live}")
                clone = Fixture(binary, root / f"retention-{pairs}")
                retention = retained_samples(db, clone, pairs)
                samples.append({"pairs": pairs, "live": live, **retention})
    return {"body_bytes_per_message": body_size, "baseline": baseline, "samples": samples}


def main():
    parser = argparse.ArgumentParser(
        description="Measure dm ask/reply traffic and cleanup in temporary databases."
    )
    parser.add_argument("--dm", type=Path, default=REPO / "target/release/dm")
    parser.add_argument("--pairs", type=int, nargs="+", default=[1000, 3000])
    parser.add_argument("--body-bytes", type=int, default=1024)
    args = parser.parse_args()
    if min(args.pairs) < 1 or args.body_bytes < 1:
        parser.error("--pairs and --body-bytes must be positive")
    binary = args.dm.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="dm-capacity-") as directory:
        report = measure(binary, Path(directory), set(args.pairs), args.body_bytes)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
