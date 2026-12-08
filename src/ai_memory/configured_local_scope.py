"""A read-only admission hint for local writes with remote configuration off."""

import hashlib
import re


def configured_local_scope(connection):
    """Find the exact unpublished NotebookLM settings shape, without credentials."""
    effects = connection.execute(
        """SELECT EXISTS(SELECT 1 FROM main.segments)
          OR EXISTS(SELECT 1 FROM main.segment_messages)
          OR EXISTS(SELECT 1 FROM main.segment_metadata)
          OR EXISTS(SELECT 1 FROM main.segment_parents)
          OR EXISTS(SELECT 1 FROM main.source_map)
          OR EXISTS(SELECT 1 FROM main.sync_jobs)
          OR EXISTS(SELECT 1 FROM main.source_receipts)
          OR EXISTS(SELECT 1 FROM main.registered_sources)
          OR EXISTS(SELECT 1 FROM main.outbound_revisions)
          OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
          OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type IN ('trigger','view') OR
             (type='table' AND (name GLOB 'google_docs_*' OR sql LIKE 'CREATE VIRTUAL TABLE%')))
          OR EXISTS(SELECT 1 FROM temp.sqlite_schema)"""
    ).fetchone()[0]
    if effects:
        return None
    rules = {
        "archive_instance_id": r'"[0-9a-f]{32}"',
        "receipt_key": r'"[0-9a-f]{64}"',
        "notebook_id": r'"[a-zA-Z0-9][a-zA-Z0-9_-]{0,127}"',
        "tui_auto_sync": "false",
        "import_failures": r"\[\]",
    }
    observed = set()
    digest = hashlib.sha256(b"memory-configured-local-scope-v1\0")
    for key, value in connection.execute(
        """SELECT key,CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=256
           THEN value END FROM main.settings ORDER BY key COLLATE BINARY LIMIT 7"""
    ):
        if key not in rules or not isinstance(value, str) or not re.fullmatch(rules[key], value):
            return None
        observed.add(key)
        if key != "import_failures":
            for field in (key, value):
                data = field.encode()
                digest.update(len(data).to_bytes(8, "big"))
                digest.update(data)
    if {"notebook_id", "receipt_key", "tui_auto_sync"} <= observed:
        return digest.hexdigest()
    return None
