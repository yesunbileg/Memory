"""Capture original Memory witness outputs from disposable, synthetic SQLite data."""

import sqlite3
import sys
from contextlib import closing
from pathlib import Path
from tempfile import TemporaryDirectory

from ai_memory.archive_writer_admission import WriterAdmissionRefused, _state

HERE = Path(__file__).resolve().parent
SCHEMA = (HERE / "import_writer_v3.sql").read_text(encoding="utf-8")
EXAMPLE = (HERE / "archive_state_witness.sql").read_text(encoding="utf-8")

CASES = {
    "original": "",
    "after_nul": """UPDATE "odd "" table" SET name='Монгол'||char(0)||'different' WHERE rowid=-2""",
    "changed_type": """UPDATE "odd "" table" SET value=CAST(value AS TEXT) WHERE rowid=-2""",
    "without_rowid": "CREATE TABLE unqualified(id TEXT PRIMARY KEY) WITHOUT ROWID",
    "view": 'CREATE VIEW unqualified AS SELECT name FROM "odd "" table"',
    "hidden_column": "CREATE TABLE unqualified(x INT, y INT GENERATED ALWAYS AS (x+1))",
    "rowid_shadow": """CREATE TABLE unqualified("_RoWiD_" INT)""",
    "invalid_text": """UPDATE "odd "" table" SET name=CAST(x'ff' AS TEXT) WHERE rowid=-2""",
}


def run(case):
    with TemporaryDirectory(prefix="memory-archive-witness-oracle-") as scratch:
        path = Path(scratch) / "fixture.sqlite"
        with closing(sqlite3.connect(path)) as writer:
            writer.executescript(SCHEMA)
            writer.execute("PRAGMA journal_mode=WAL")
            writer.executescript(EXAMPLE)
            writer.executescript(CASES[case])
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as reader:
            reader.executescript("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN")
            try:
                return _state(reader).hex()
            except (WriterAdmissionRefused, UnicodeError, sqlite3.Error):
                return "archive_state_unverified"


if __name__ == "__main__":
    if len(sys.argv) == 2:
        print(run(sys.argv[1]))
    else:
        for case in CASES:
            print(f"{case} {run(case)}")
