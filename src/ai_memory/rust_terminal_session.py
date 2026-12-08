"""Rust projections and explicit read-only browsing for the Mem terminal."""

import json
import os
import re
import stat
import sys
from pathlib import Path

from ._native_helpers import bundled_helper

_TRANSCRIPT_CONTROL = re.compile(r"[\x00-\x08\x0b-\x1f\x7f-\x9f\ud800-\udfff]")


_PICKER_PROTOCOLS = frozenset(f"memory-rust-terminal {n}\n".encode() for n in (5, 6, 7))
_READER_PROTOCOLS = _PICKER_PROTOCOLS | {b"memory-rust-terminal 4\n"}


def launch_protected_archive(path: str) -> None:
    """Replace the process only for an explicit, interactive local archive request."""
    if sys.platform != "linux" or not sys.stdin.isatty() or not sys.stdout.isatty():
        raise ValueError("Rust archive browsing requires an interactive Linux terminal.")
    archive = Path(path)
    if not archive.is_absolute() or ".." in archive.parts:
        raise ValueError("Rust archive browsing requires an absolute --db path.")
    try:
        binary = bundled_helper("memory-rust-terminal")
        if binary is not None:
            # Do not forward HOME, provider credentials, Python injection variables,
            # PATH overrides, or archive-controlled configuration to the child.
            env = {"TERM": os.environ.get("TERM", "dumb"), "LC_ALL": "C.UTF-8"}
            os.execve(binary, [str(binary), "--protected-live", str(archive)], env)
    except (OSError, ValueError):
        pass
    raise ValueError("The bundled Rust archive terminal is unavailable.")


def archive_identity(path: Path) -> tuple[int, int] | None:
    """Identity fence for ordinary Mem's leased native transcript."""
    if sys.platform != "linux":
        return None
    try:
        record = path.lstat()
    except OSError:
        return None
    if (
        not stat.S_ISREG(record.st_mode)
        or record.st_nlink != 1
        or record.st_mode & 0o077
        or record.st_uid != os.geteuid()
    ):
        return None
    return record.st_dev, record.st_ino


def read_leased_transcript(
    path: Path, identity: tuple[int, int] | None, cid: str, revision: int
) -> list[tuple[str, str]] | None:
    """Read a complete same-revision transcript while the caller retains its WAL owner."""
    from .rust_catalog import _ID, _BridgeError, _run_local_rust, _unique_keys

    if (
        sys.platform != "linux"
        or identity is None
        or type(cid) is not str
        or not _ID.fullmatch(cid)
    ):
        return None
    if type(revision) is not int or not 1 <= revision <= (1 << 63) - 1:
        return None
    try:
        binary = bundled_helper("memory-rust-terminal")
        if binary is None or archive_identity(path) != identity:
            return None
        raw = _run_local_rust(
            [str(binary), "--leased-transcript", str(path), cid, str(revision)],
            child_errors={"transcript_requires_legacy"},
            timeout=0.75,
            response_limit=512 * 1024,
        )
        if archive_identity(path) != identity:
            return None
        record = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_keys)
        if not (
            type(record) is dict
            and record.keys() == {"version", "conversation", "revision", "messages"}
            and type(record["version"]) is int
            and record["version"] == 1
            and record["conversation"] == cid
            and type(record["revision"]) is int
            and record["revision"] == revision
            and type(record["messages"]) is list
            and len(record["messages"]) <= 500
        ):
            return None
        messages = []
        for row in record["messages"]:
            if not (
                type(row) is list
                and len(row) == 2
                and type(row[0]) is bool
                and type(row[1]) is str
                and not _TRANSCRIPT_CONTROL.search(row[1])
            ):
                return None
            messages.append(("Та" if row[0] else "AI", row[1]))
        return messages
    except (ValueError, RecursionError, OverflowError, _BridgeError):
        return None


def provider_view(
    rows: list[tuple[float, bool]],
    view_filter: str,
    citation: int | None,
    previous: int | None,
) -> tuple[list[int], int, int | None] | None:
    """Return a complete provider panel plan; keep all private metadata in the caller."""
    import math
    import struct

    from .rust_catalog import _BridgeError, _run_local_rust, _unique_keys

    if len(rows) > 512 or view_filter not in {"all", "wait", "done"}:
        return None
    if any(type(synced) is not bool or not math.isfinite(ts) for ts, synced in rows):
        return None
    try:
        binary = bundled_helper("memory-rust-terminal")
        if binary is None:
            return None
        packet = json.dumps(
            {
                "version": 1,
                "rows": [(int.from_bytes(struct.pack(">d", ts)), synced) for ts, synced in rows],
                "filter": view_filter,
                "citation": citation,
                "previous": previous,
            },
            separators=(",", ":"),
        ).encode("ascii")
        raw = _run_local_rust(
            [str(binary), "--provider-view-v1"],
            child_errors={"invalid_provider_view"},
            request=packet,
            request_limit=32 * 1024,
            response_limit=8 * 1024,
            timeout=0.15,
        )
        record = json.loads(raw.decode("ascii"), object_pairs_hook=_unique_keys)
        if not (
            type(record) is dict
            and record.keys() == {"version", "total", "waiting", "rows", "selected"}
            and type(record["version"]) is int
            and record["version"] == 1
            and type(record["total"]) is int
            and record["total"] == len(rows)
            and type(record["waiting"]) is int
            and type(record["rows"]) is list
        ):
            return None
        ordered = record["rows"]
        wait = sum(not synced for _, synced in rows)
        expected_len = {"all": len(rows), "wait": wait, "done": len(rows) - wait}[view_filter]
        if len(ordered) != expected_len or record["waiting"] != wait:
            return None
        seen: set[int] = set()
        last = None
        for index in ordered:
            if type(index) is not int or not 0 <= index < len(rows) or index in seen:
                return None
            ts, synced = rows[index]
            if (
                (view_filter == "done" and not synced)
                or (view_filter == "wait" and synced)
                or (last is not None and (-ts, index) < last)
            ):
                return None
            seen.add(index)
            last = (-ts, index)
        expected_selection = next(
            (index for index in (citation, previous) if index in seen),
            ordered[0] if ordered else None,
        )
        chosen = record["selected"]
        if chosen != expected_selection or (chosen is not None and type(chosen) is not int):
            return None
        return ordered, wait, chosen
    except (ValueError, RecursionError, OverflowError, _BridgeError):
        return None


def prepare_inline_reader(
    title: str, provider: str, messages: list[tuple[str, str]]
) -> tuple[Path, bytes] | None:
    """Prepare a complete local transcript, not a path or partial excerpt."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or not hasattr(os, "memfd_create")
        or not os.isatty(0)
        or not os.isatty(1)
        or len(messages) > 500
    ):
        return None
    try:
        size = os.get_terminal_size()
        if size.columns < 24 or size.lines < 8:
            return None
        if len(title.encode("utf-8")) > 4096 or len(provider.encode("utf-8")) > 256:
            return None
        if any(role not in ("Та", "AI") or type(body) is not str for role, body in messages):
            return None
        # Cheap precheck before encoding JSON. The encoded byte cap below is
        # authoritative, because UTF-8/escaping can expand Python strings.
        if sum(len(body) for _, body in messages) > 256 * 1024:
            return None
        binary = bundled_helper("memory-rust-terminal")
        if binary is None:
            return None
        if (
            _run_local_rust(
                [str(binary), "--terminal-protocol"],
                child_errors=set(),
                timeout=0.2,
                response_limit=64,
            )
            not in _READER_PROTOCOLS
        ):
            return None
        packet = json.dumps(
            {
                "version": 1,
                "title": title,
                "provider": provider,
                "messages": [(role == "Та", body) for role, body in messages],
            },
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode("utf-8")
        return (binary, packet) if len(packet) <= 256 * 1024 else None
    except (OSError, ValueError, _BridgeError):
        return None


def run_inline_reader(prepared: tuple[Path, bytes], suspend) -> bool | None:
    return _run_inline(prepared, suspend, "--inline-reader-v1")


def _run_inline(
    prepared: tuple[Path, bytes], suspend, command: str, result: int | None = None
) -> bool | None:
    """None = not launched; False = child launched but failed, never replay input."""
    import subprocess
    import termios
    from contextlib import suppress

    binary, packet = prepared
    try:
        fd = os.memfd_create("memory-reader", os.MFD_CLOEXEC)
    except OSError:
        return None
    try:
        try:
            pending = memoryview(packet)
            while pending:
                count = os.write(fd, pending)
                if count < 1:
                    return None
                pending = pending[count:]
            readonly = os.open(f"/proc/self/fd/{fd}", os.O_RDONLY | os.O_CLOEXEC)
            os.close(fd)
            fd = readonly
        except OSError:
            return None
        with suspend():
            # Textual can only resume its driver on normal context exit. Catch
            # launch/status errors here so it resumes even on failed exec.
            initial = None
            child = None
            try:
                initial = termios.tcgetattr(0)
                descriptors = (fd,) if result is None else (fd, result)
                child = subprocess.Popen(
                    [binary, command, *map(str, descriptors)],
                    pass_fds=descriptors,
                    stderr=subprocess.DEVNULL,
                    env={"TERM": os.environ.get("TERM", "dumb"), "LC_ALL": "C.UTF-8"},
                )
                succeeded = child.wait() == 0
                if not succeeded and command in {
                    "--archive-search-v1",
                    "--command-palette-v1",
                    "--help-terminal-v1",
                }:
                    with suppress(termios.error):
                        termios.tcflush(0, termios.TCIFLUSH)
                return succeeded
            except (OSError, termios.error, KeyboardInterrupt) as error:
                if child is not None:
                    with suppress(OSError):
                        child.kill()
                        child.wait()
                    return False
                return False if isinstance(error, KeyboardInterrupt) else None
            finally:
                if child is not None and command in {
                    "--local-flow-v1",
                    "--local-connect-v1",
                    "--citation-picker-v1",
                    "--citation-picker-v2",
                    "--citation-passage-v1",
                }:
                    # Drop any queued input before opening a form or returning to
                    # the prompt, including after an interrupted raw interaction.
                    with suppress(termios.error):
                        termios.tcflush(0, termios.TCIFLUSH)
                if initial is not None:
                    try:
                        termios.tcsetattr(0, termios.TCSANOW, initial)
                    except termios.error:
                        pass
    finally:
        os.close(fd)


def prepare_provider_picker(
    options: list[tuple[str, int, bool]],
) -> tuple[Path, bytes] | None:
    """Prepare only the normal local provider titles, counts and checked state."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or not hasattr(os, "memfd_create")
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
        or not 1 <= len(options) <= 64
    ):
        return None
    try:
        size = os.get_terminal_size()
        if size.columns < 30 or size.lines < 8:
            return None
        if any(
            len(name.encode("utf-8")) > 128
            or type(count) is not int
            or not 0 <= count < (1 << 32)
            or type(marked) is not bool
            for name, count, marked in options
        ):
            return None
        binary = bundled_helper("memory-rust-terminal")
        if (
            binary is None
            or _run_local_rust(
                [str(binary), "--terminal-protocol"],
                child_errors=set(),
                timeout=0.2,
                response_limit=64,
            )
            not in _PICKER_PROTOCOLS
        ):
            return None
        packet = json.dumps(
            {"version": 1, "options": options}, separators=(",", ":"), ensure_ascii=False
        ).encode("utf-8")
        return (binary, packet) if len(packet) <= 16 * 1024 else None
    except (OSError, ValueError, _BridgeError):
        return None


def run_provider_picker(
    prepared: tuple[Path, bytes], count: int, suspend
) -> tuple[str, list[int]] | None:
    """Return apply/cancel/interrupted, never infer a choice from terminal output."""
    from .rust_catalog import _unique_keys

    try:
        receiver, sender = os.pipe2(os.O_CLOEXEC | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        completed = _run_inline(prepared, suspend, "--provider-picker-v1", sender)
        if completed is None:
            return None
        if not completed:
            return ("interrupted", [])
        try:
            raw = os.read(receiver, 1025)
            if len(raw) > 1024:
                raise ValueError
            packet = json.loads(raw.decode("ascii"), object_pairs_hook=_unique_keys)
            if not (
                type(packet) is dict
                and packet.keys() == {"version", "marked"}
                and type(packet["version"]) is int
                and packet["version"] == 1
            ):
                raise ValueError
            picked = packet["marked"]
            if picked is None:
                return ("cancel", [])
            if not (
                type(picked) is list
                and len(picked) <= count
                and all(type(i) is int and 0 <= i < count for i in picked)
                and picked == sorted(set(picked))
            ):
                raise ValueError
            return ("apply", picked)
        except (OSError, ValueError, RecursionError):
            return ("interrupted", [])
    finally:
        os.close(sender)
        os.close(receiver)


def _help_request(width, commands, shortcut_title, shortcuts, note) -> bytes:
    return json.dumps(
        {
            "version": 1,
            "width": width,
            "commands": commands,
            "shortcut_title": shortcut_title,
            "shortcuts": shortcuts,
            "note": note,
        },
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")


def prepare_help_terminal(commands, shortcut_title, shortcuts, note) -> tuple[Path, bytes] | None:
    """Bounded static registry only; no archive or provider context enters Rust."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or not hasattr(os, "memfd_create")
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
    ):
        return None
    try:
        size = os.get_terminal_size()
        if size.columns < 30 or size.lines < 8:
            return None
        binary = bundled_helper("memory-rust-terminal")
        if (
            binary is None
            or _run_local_rust(
                [str(binary), "--help-terminal-protocol"],
                child_errors=set(),
                # This explicit, static-only view may run during concurrent cold
                # starts. Allow a short scheduler delay before portable fallback.
                timeout=0.5,
                response_limit=64,
            )
            != b"memory-rust-help-terminal 1\n"
        ):
            return None
        packet = _help_request(30, commands, shortcut_title, shortcuts, note)
        return (binary, packet) if len(packet) <= 24 * 1024 else None
    except (OSError, ValueError, _BridgeError):
        return None


def run_help_terminal(prepared: tuple[Path, bytes], suspend) -> bool | None:
    return _run_inline(prepared, suspend, "--help-terminal-v1")


def render_help_frame(
    width: int,
    commands: list[tuple[str, str, str]],
    shortcut_title: str,
    shortcuts: tuple[tuple[str, str], ...],
    note: str,
) -> list[tuple[str, str, str]] | None:
    """Rust owns the ordinary help layout; Textual owns its modal and events."""
    from .rust_catalog import _BridgeError, _run_local_rust, _unique_keys

    if not 30 <= width <= 160:
        return None
    try:
        binary = bundled_helper("memory-rust-terminal")
        if binary is None:
            return None
        request = _help_request(width, commands, shortcut_title, shortcuts, note)
        raw = _run_local_rust(
            [str(binary), "--help-frame-v1"],
            child_errors={"invalid_help_frame"},
            request=request,
            request_limit=24 * 1024,
            response_limit=64 * 1024,
            timeout=0.12,
        )
        packet = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_keys)
        if not (
            type(packet) is dict
            and packet.keys() == {"version", "lines"}
            and type(packet["version"]) is int
            and packet["version"] == 1
            and type(packet["lines"]) is list
            and len(packet["lines"])
            == (
                5
                + len(commands)
                + len(shortcuts)
                + sum(
                    group != (commands[i - 1][0] if i else "")
                    for i, (group, _, _) in enumerate(commands)
                )
            )
        ):
            return None
        lines = []
        for row in packet["lines"]:
            if not (
                type(row) is list
                and len(row) == 3
                and all(
                    type(value) is str and not _TRANSCRIPT_CONTROL.search(value) for value in row
                )
                and row[0] in ("heading", "command", "shortcut", "muted")
                and "\n" not in row[1]
                and "\n" not in row[2]
                and "\t" not in row[1]
                and "\t" not in row[2]
                and (row[0] in ("command", "shortcut") or row[2] == "")
            ):
                return None
            lines.append(tuple(row))
        return lines
    except (ValueError, RecursionError, OverflowError, _BridgeError):
        return None


def render_sync_frame(request: dict) -> dict | None:
    """Read only the bounded numeric/enumerated sync-monitor frame."""
    from .rust_catalog import _BridgeError, _run_local_rust, _unique_keys

    try:
        binary = bundled_helper("memory-rust-terminal")
        if binary is None:
            return None
        raw = _run_local_rust(
            [str(binary), "--sync-frame-v1"],
            child_errors={"invalid_sync_frame"},
            request=json.dumps(request, separators=(",", ":"), allow_nan=False).encode("ascii"),
            request_limit=16 * 1024,
            response_limit=32 * 1024,
            timeout=0.15,
        )
        frame = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_keys)
        if not (
            type(frame) is dict
            and frame.keys()
            == {
                "version",
                "steps",
                "banner",
                "done_style",
                "show_elapsed",
                "step_count",
                "stop",
                "stop_disabled",
                "login",
                "close",
            }
            and type(frame["version"]) is int
            and frame["version"] == 1
            and type(frame["steps"]) is list
            and len(frame["steps"]) == len(request["steps"])
            and _sync_label(frame["banner"])
            and frame["close"] in ("Нуух", "Хаах")
            and all(
                type(frame[k]) is bool
                for k in ("done_style", "show_elapsed", "stop", "stop_disabled", "login")
            )
        ):
            return None
        count = frame["step_count"]
        if count is not None and not (
            type(count) is list
            and len(count) == 2
            and all(type(i) is int for i in count)
            and 0 <= count[0] <= count[1] == len(frame["steps"])
        ):
            return None
        for output, source in zip(frame["steps"], request["steps"], strict=True):
            if not (
                type(output) is dict
                and output.keys() == {"state", "hide_detail", "gap", "phase", "metrics"}
                and output["state"] == source["state"]
                and type(output["hide_detail"]) is bool
                and (
                    output["gap"] is None
                    or type(output["gap"]) is int
                    and 1 <= output["gap"] <= request["width"]
                )
                and (output["phase"] is None or _sync_label(output["phase"]))
                and type(output["metrics"]) is list
                and len(output["metrics"]) <= 4
                and all(_sync_label(line) for line in output["metrics"])
            ):
                return None
        return frame
    except (ValueError, RecursionError, OverflowError, _BridgeError):
        return None


def _sync_label(value) -> bool:
    return (
        type(value) is str
        and 0 < len(value) <= 160
        and not _TRANSCRIPT_CONTROL.search(value)
        and "\n" not in value
        and "\t" not in value
    )


def prepare_archive_picker(
    query: str, rows: list[dict[str, str]], *, commands: bool = False, citations: bool = False
) -> tuple[Path, bytes] | None:
    """Admit a bounded archive, citation or command list already visible to Mem."""
    import unicodedata

    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or (commands and citations)
        # Match the bundled casefold table exactly rather than silently searching
        # a different set of Unicode characters on another Python version.
        or unicodedata.unidata_version != "15.0.0"
        or not hasattr(os, "memfd_create")
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
        or len(rows) > 4096
    ):
        return None
    limits = {"title": 1024, "description": 4096, "category": 128, "footer": 64, "glyph": 32}

    def safe(value: str, n: int) -> bool:
        return (
            len(value.encode("utf-8")) <= n
            and not _TRANSCRIPT_CONTROL.search(value)
            and "\n" not in value
            and "\t" not in value
        )

    try:
        size = os.get_terminal_size()
        if size.columns < 30 or size.lines < 9 or not safe(query, 1024):
            return None
        if any(
            row.keys() != limits.keys() or any(not safe(row[k], n) for k, n in limits.items())
            for row in rows
        ):
            return None
        binary = bundled_helper("memory-rust-terminal")
        kind = (
            "citation-picker" if citations else "command-palette" if commands else "archive-search"
        )
        if binary is None or _run_local_rust(
            [str(binary), f"--{kind}-protocol"],
            child_errors=set(),
            timeout=0.2,
            response_limit=64,
        ) != f"memory-rust-{kind} 1\n".encode("ascii"):
            return None
        packet = json.dumps(
            {"version": 1, "query": query, "rows": rows},
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode("utf-8")
        return (binary, packet) if len(packet) <= 2 * 1024 * 1024 else None
    except (OSError, ValueError, _BridgeError):
        return None


def run_archive_picker(
    prepared: tuple[Path, bytes],
    count: int,
    suspend,
    *,
    commands: bool = False,
    citations: bool = False,
) -> tuple[str, int | None] | None:
    """Return only the selected row index; never replay a started interaction."""
    kind = "citation-picker" if citations else "command-palette" if commands else "archive-search"
    return _run_index_picker(prepared, count, suspend, f"--{kind}-v1")


def prepare_citation_picker(citations) -> tuple[Path, bytes] | None:
    """Native current-answer list, not an archive/source inventory or query."""
    import unicodedata

    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or unicodedata.unidata_version != "15.0.0"
        or not hasattr(os, "memfd_create")
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
        or not 1 <= len(citations) <= 512
    ):
        return None
    try:
        size = os.get_terminal_size()
        if size.columns < 30 or size.lines < 9:
            return None
        rows = []
        for citation in citations:
            label = citation.label
            if (
                type(label) is not str
                or len(label.encode("utf-8")) > 1024
                or _TRANSCRIPT_CONTROL.search(label)
                or "\n" in label
                or "\t" in label
                or not (citation.message_id or citation.passage)
            ):
                return None
            number = citation.number if citation.message_id else None
            if citation.message_id and (type(number) is not int or not 0 <= number < 2**64):
                return None
            rows.append({"label": label, "message_number": number, "stale": bool(citation.stale)})
        binary = bundled_helper("memory-rust-terminal")
        if binary is None or _run_local_rust(
            [str(binary), "--citation-picker-v2-protocol"],
            child_errors=set(),
            timeout=0.2,
            response_limit=64,
        ) != b"memory-rust-citation-picker 2\n":
            return None
        packet = json.dumps(
            {"version": 2, "citations": rows},
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode("utf-8")
        return (binary, packet) if len(packet) <= 2 * 1024 * 1024 else None
    except (OSError, ValueError, _BridgeError):
        return None


def run_citation_picker(prepared, count, suspend) -> tuple[str, int | None] | None:
    return _run_index_picker(prepared, count, suspend, "--citation-picker-v2")


def prepare_citation_passage(passage: str, stale: bool) -> tuple[Path, bytes] | None:
    """Prepare only the selected cached excerpt; never send chat or source identifiers."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or not hasattr(os, "memfd_create")
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
        or type(passage) is not str
        or type(stale) is not bool
        or not passage
    ):
        return None
    try:
        size = os.get_terminal_size()
        if size.columns < 36 or size.lines < 8:
            return None
        if len(passage.encode("utf-8")) > 128 * 1024 or _TRANSCRIPT_CONTROL.search(passage):
            return None
        binary = bundled_helper("memory-rust-terminal")
        if (
            binary is None
            or _run_local_rust(
                [str(binary), "--citation-picker-protocol"],
                child_errors=set(),
                timeout=0.15,
                response_limit=64,
            )
            != b"memory-rust-citation-picker 1\n"
        ):
            return None
        packet = json.dumps(
            {"version": 1, "stale": stale, "text": passage},
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode("utf-8")
        return (binary, packet) if len(packet) <= 256 * 1024 else None
    except (OSError, ValueError, _BridgeError):
        return None


def run_citation_passage(prepared: tuple[Path, bytes], suspend) -> bool | None:
    return _run_inline(prepared, suspend, "--citation-passage-v1")


def _prepare_local_status(kind: str, packet: bytes) -> tuple[Path, bytes] | None:
    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or not hasattr(os, "memfd_create")
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
    ):
        return None
    try:
        size = os.get_terminal_size()
        if size.columns < 30 or size.lines < 8:
            return None
        binary = bundled_helper("memory-rust-terminal")
        if binary is None or _run_local_rust(
            [str(binary), f"--local-{kind}-protocol"],
            child_errors=set(),
            timeout=0.15,
            response_limit=64,
        ) != f"memory-rust-local-{kind} 1\n".encode("ascii"):
            return None
        return binary, packet
    except (OSError, ValueError, _BridgeError):
        return None


def prepare_local_flow(counts: dict[str, int]) -> tuple[Path, bytes] | None:
    """Only bounded aggregate counts cross into the local workflow screen."""
    total, syncable, done = (counts.get(key) for key in ("total", "syncable", "done"))
    if any(type(n) is not int for n in (total, syncable, done)) or not (
        0 <= done <= syncable <= total < 2**64
    ):
        return None
    packet = json.dumps({"version": 1, "total": total, "syncable": syncable, "done": done})
    return _prepare_local_status("flow", packet.encode("ascii"))


def prepare_local_connection(details: str) -> tuple[Path, bytes] | None:
    """Static local status rows already visible in Mem; never account or archive text."""
    try:
        lines = details.split("\n")
        if not 1 <= len(lines) <= 12 or any(
            len(line.encode("utf-8")) > 2048 or _TRANSCRIPT_CONTROL.search(line) or "\t" in line
            for line in lines
        ):
            return None
        packet = json.dumps({"version": 1, "lines": lines}, ensure_ascii=False).encode("utf-8")
        if len(packet) > 8192:
            return None
        return _prepare_local_status("connect", packet)
    except ValueError:
        return None


def run_local_connection(prepared: tuple[Path, bytes], suspend) -> tuple[str, int | None] | None:
    return _run_index_picker(prepared, 2, suspend, "--local-connect-v1")


def run_local_flow(prepared: tuple[Path, bytes], suspend) -> tuple[str, int | None] | None:
    return _run_index_picker(prepared, 3, suspend, "--local-flow-v1")


def _run_index_picker(
    prepared: tuple[Path, bytes], count: int, suspend, verb: str
) -> tuple[str, int | None] | None:
    from .rust_catalog import _unique_keys

    try:
        receiver, sender = os.pipe2(os.O_CLOEXEC | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        completed = _run_inline(prepared, suspend, verb, sender)
        if completed is None:
            return None
        if not completed:
            return ("interrupted", None)
        try:
            blob = os.read(receiver, 129)
            if len(blob) > 128:
                raise ValueError
            packet = json.loads(blob.decode("ascii"), object_pairs_hook=_unique_keys)
            if not (
                type(packet) is dict
                and packet.keys() == {"version", "selected"}
                and type(packet["version"]) is int
                and packet["version"] == 1
            ):
                raise ValueError
            selected = packet["selected"]
            if selected is None:
                return ("cancel", None)
            if type(selected) is int and 0 <= selected < count:
                return ("pick", selected)
        except (OSError, ValueError, RecursionError):
            pass
        return ("interrupted", None)
    finally:
        os.close(sender)
        os.close(receiver)


def _enrollment_path(value: str) -> Path:
    path = Path(value)
    if not path.is_absolute() or ".." in path.parts:
        raise ValueError("Native enrollment requires an absolute archive --db path.")
    return path


def _enrollment_receipt(archive: Path, *, create: bool = False) -> Path:
    import hashlib

    base = os.environ.get("XDG_STATE_HOME")
    state = Path(base) if base else Path.home() / ".local" / "state"
    directory = state / "ai-memory" / "native-archive-enrollment"
    if not directory.is_absolute():
        raise ValueError("Native enrollment state is unavailable.")
    if create:
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    status = directory.lstat()
    if (
        not stat.S_ISDIR(status.st_mode)
        or status.st_uid != os.geteuid()
        or status.st_mode & 0o077
        or directory.resolve(strict=True) != directory
    ):
        raise ValueError("Native enrollment state is unavailable.")
    key = hashlib.sha256(os.fsencode(archive)).hexdigest()
    return directory / f"{key}.json"


def _enrollment_stamp(path: Path) -> str:
    status = path.lstat()
    if (
        not stat.S_ISREG(status.st_mode)
        or status.st_uid != os.geteuid()
        or status.st_nlink != 1
        or status.st_mode & 0o277
        or path.resolve(strict=True) != path
    ):
        raise ValueError("Native enrollment requires an isolated read-only backup.")
    return ":".join(
        str(value)
        for value in (
            status.st_dev,
            status.st_ino,
            status.st_size,
            status.st_mtime_ns,
            status.st_ctime_ns,
        )
    )


def _check_enrolled_binary(path: Path, stamp: str) -> Path:
    from .rust_catalog import _BridgeError, _run_local_rust

    binary = bundled_helper("memory-rust-terminal")
    if binary is None:
        raise ValueError("The bundled Rust archive terminal is unavailable.")
    try:
        marker = _run_local_rust(
            [str(binary), "--enrolled-snapshot-probe", str(path), stamp],
            child_errors=set(),
            timeout=0.8,
            response_limit=64,
        )
    except _BridgeError:
        raise ValueError(
            "Native enrollment requires a small isolated read-only backup without a provider binding."
        ) from None
    if marker != b"memory-rust-enrolled-archive 1\n" or _enrollment_stamp(path) != stamp:
        raise ValueError("Native enrollment could not verify the archive.")
    return binary


def set_native_archive_enrollment(value: str, *, enabled: bool) -> None:
    """Save/remove a local launcher choice. Never write or chmod an archive."""
    from .private_io import write_private_text

    if sys.platform != "linux":
        raise ValueError("Native archive enrollment requires Linux.")
    path = _enrollment_path(value)
    try:
        if enabled:
            stamp = _enrollment_stamp(path)
            _check_enrolled_binary(path, stamp)
            receipt = _enrollment_receipt(path, create=True)
            write_private_text(receipt, json.dumps({"version": 1, "stamp": stamp}))
        else:
            try:
                receipt = _enrollment_receipt(path)
                receipt.unlink(missing_ok=True)
            except FileNotFoundError:
                pass
    except OSError:
        raise ValueError("Native archive enrollment could not be saved or verified.") from None


def launch_enrolled_archive(value: str) -> None:
    """Exec the native shell only if every ordinary-startup gate still holds."""
    from .rust_catalog import _unique_keys

    if (
        sys.platform != "linux"
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
    ):
        return
    try:
        path = _enrollment_path(value)
        receipt = _enrollment_receipt(path)
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
        with os.fdopen(os.open(receipt, flags), "rb") as content:
            status = os.fstat(content.fileno())
            if (
                not stat.S_ISREG(status.st_mode)
                or status.st_uid != os.geteuid()
                or status.st_nlink != 1
                or status.st_mode & 0o077
                or not 0 < status.st_size <= 512
            ):
                return
            blob = content.read(513)
        if len(blob) > 512:
            return
        record = json.loads(blob, object_pairs_hook=_unique_keys)
        stamp = _enrollment_stamp(path)
        if not (
            type(record) is dict
            and record.keys() == {"version", "stamp"}
            and type(record["version"]) is int
            and record["version"] == 1
            and record["stamp"] == stamp
        ):
            return
        binary = _check_enrolled_binary(path, stamp)
        os.execve(
            binary,
            [str(binary), "--enrolled-snapshot", str(path), stamp],
            {"TERM": os.environ["TERM"], "LC_ALL": "C.UTF-8"},
        )
    except (OSError, ValueError, RecursionError):
        # All of this is before the native shell consumes any input.
        return


_ServiceBinding = tuple[str, str, str, list[str]]
_SERVICE_RECEIPT_LIMIT = 4096


def _service_receipt(*, create: bool = False) -> Path:
    base = os.environ.get("XDG_STATE_HOME")
    state = Path(base) if base else Path.home() / ".local" / "state"
    directory = state / "ai-memory" / "isolated-reader-enrollment"
    if not directory.is_absolute():
        raise ValueError("Isolated reader state is not a private absolute path.")
    if create:
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    status = directory.lstat()
    if (
        not stat.S_ISDIR(status.st_mode)
        or status.st_uid != os.geteuid()
        or status.st_mode & 0o077
        or directory.resolve(strict=True) != directory
    ):
        raise ValueError("Isolated reader state is not a private absolute path.")
    return directory / "scope.json"


def _service_args(binary: Path, verb: str, binding: _ServiceBinding) -> list[str]:
    path, uid, archive, chat_ids = binding
    if (
        type(path) is not str
        or not Path(path).is_absolute()
        or ".." in Path(path).parts
        or not 1 <= len(os.fsencode(path)) <= 107
        or "\0" in path
        or type(uid) is not str
        or not re.fullmatch(r"[1-9][0-9]{0,9}", uid)
        or not 0 < int(uid) < 2**32
        or type(archive) is not str
        or not re.fullmatch(r"[0-9a-f]{32}", archive)
        or type(chat_ids) is not list
        or not 1 <= len(chat_ids) <= 32
        or any(
            type(chat) is not str or not re.fullmatch(r"(?:CG|CL|CX|CV|GM|OC)-[0-9A-F]{16}", chat)
            for chat in chat_ids
        )
        or len(set(chat_ids)) != len(chat_ids)
    ):
        raise ValueError("Invalid isolated reader scope.")
    args = [
        str(binary),
        verb,
        path,
        "--isolated-service-uid",
        uid,
        "--isolated-archive-id",
        archive,
    ]
    for chat in chat_ids:
        args.extend(("--chat-id", chat))
    return args


def set_isolated_reader_enrollment(binding: _ServiceBinding | None) -> None:
    """Save one owner-selected socket/peer/instance/ID scope, never an archive path."""
    from .private_io import write_private_text
    from .rust_catalog import _BridgeError, _run_local_rust

    if sys.platform != "linux":
        raise ValueError("Isolated reader enrollment requires Linux.")
    try:
        if binding is None:
            try:
                _service_receipt().unlink(missing_ok=True)
            except FileNotFoundError:
                pass
            return
        binary = bundled_helper("memory-rust-terminal")
        if binary is None:
            raise ValueError("The bundled Rust isolated archive reader is unavailable.")
        marker = _run_local_rust(
            _service_args(binary, "--probe-isolated-socket", binding),
            child_errors=set(),
            timeout=2.5,
            response_limit=64,
        )
        if marker != b"memory-rust-isolated-terminal 1\n":
            raise ValueError("The bundled Rust isolated archive reader is unavailable.")
        write_private_text(
            _service_receipt(create=True),
            json.dumps({"version": 1, "scope": list(binding)}, separators=(",", ":")),
        )
    except (OSError, _BridgeError):
        raise ValueError("Isolated reader enrollment could not be verified or saved.") from None


def launch_enrolled_service() -> None:
    """Bare installed mem: a present receipt opts in and fails closed."""
    from .rust_catalog import _unique_keys

    if sys.platform != "linux":
        return
    try:
        receipt = _service_receipt()
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
        directory = os.open(receipt.parent, flags | os.O_DIRECTORY)
        try:
            parent = os.fstat(directory)
            if parent.st_uid != os.geteuid() or parent.st_mode & 0o077:
                raise ValueError
            descriptor = os.open(receipt.name, flags, dir_fd=directory)
        finally:
            os.close(directory)
        with os.fdopen(descriptor, "rb") as content:
            status = os.fstat(content.fileno())
            if (
                not stat.S_ISREG(status.st_mode)
                or status.st_uid != os.geteuid()
                or status.st_nlink != 1
                or status.st_mode & 0o077
                or not 0 < status.st_size <= _SERVICE_RECEIPT_LIMIT
            ):
                raise ValueError
            blob = content.read(_SERVICE_RECEIPT_LIMIT + 1)
    except FileNotFoundError:
        return
    except (OSError, ValueError):
        raise ValueError(
            "Isolated reader enrollment is unreadable; use mem --textual to bypass."
        ) from None

    try:
        record = json.loads(blob, object_pairs_hook=_unique_keys)
        if not (
            len(blob) <= _SERVICE_RECEIPT_LIMIT
            and type(record) is dict
            and record.keys() == {"version", "scope"}
            and type(record["version"]) is int
            and record["version"] == 1
            and type(record["scope"]) is list
            and len(record["scope"]) == 4
        ):
            raise ValueError
        _service_args(Path("."), "--isolated-socket", tuple(record["scope"]))
    except (ValueError, RecursionError):
        raise ValueError(
            "Isolated reader enrollment is invalid; use mem --textual to bypass."
        ) from None
    launch_isolated_reader(*record["scope"])


def launch_isolated_reader(path: str, uid: str, archive: str, chat_ids: list[str]) -> None:
    """Exec the reviewed socket reader; never fall back to direct storage."""
    term = os.environ.get("TERM")
    if (
        sys.platform != "linux"
        or not os.isatty(0)
        or not os.isatty(1)
        or term in (None, "", "dumb")
    ):
        raise ValueError(
            "Isolated archive reading requires a reviewed socket and interactive Linux tty."
        )
    try:
        binary = bundled_helper("memory-rust-terminal")
        if binary is not None:
            args = _service_args(binary, "--isolated-socket", (path, uid, archive, chat_ids))
            os.execve(binary, args, {"TERM": term, "LC_ALL": "C.UTF-8"})
    except OSError:
        pass
    raise ValueError("The bundled Rust isolated archive reader is unavailable.")


def _prepare_streaming_terminal(name: str, version: int = 1) -> Path | None:
    """Probe before moving foreground ownership away from the installed UI."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if (
        sys.platform != "linux"
        or not os.isatty(0)
        or not os.isatty(1)
        or os.environ.get("TERM") in (None, "", "dumb")
    ):
        return None
    try:
        size = os.get_terminal_size()
        binary = bundled_helper("memory-rust-terminal")
        if (
            binary is not None
            and 36 <= size.columns
            and 8 <= size.lines
            and _run_local_rust(
                [str(binary), f"--{name}-protocol"],
                child_errors=set(),
                timeout=0.15,
                response_limit=64,
            )
            == f"memory-rust-{name} {version}\n".encode("ascii")
        ):
            return binary
    except (OSError, ValueError, _BridgeError):
        pass
    return None


def prepare_owned_sync_terminal() -> Path | None:
    return _prepare_streaming_terminal("owned-sync")


def prepare_configured_connection_terminal(*, flow=False) -> Path | None:
    return _prepare_streaming_terminal("configured-flow", 2) if flow else _prepare_streaming_terminal("configured-connect")


def configured_connection_lines(details: str) -> list[str] | None:
    """Limit native projection to the existing user-visible status rows."""
    try:
        rows = details.split("\n")
        if not 1 <= len(rows) <= 32 or any(
            len(row.encode("utf-8")) > 512 or _TRANSCRIPT_CONTROL.search(row) or "\t" in row
            for row in rows
        ):
            return None
        packet = {"version": 1, "active": True, "revision": 2**64 - 1, "lines": rows}
        size = len(json.dumps(packet, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
        return rows if size < 4096 else None
    except ValueError:
        return None


def configured_flow_snapshot(counts: dict, notebook_label: str, archive_label: str) -> dict | None:
    """Package verified local display state; no authority or rendering enters the packet."""
    projected = {}
    for key in ("total", "done", "syncable", "docs_total", "docs_indexed"):
        if key not in counts and key in ("docs_total", "docs_indexed"):
            continue
        value = counts.get(key, 0)
        if type(value) is not int or not 0 <= value < 2**64:
            return None
        projected[key] = value
    if "docs_indexed" in projected and "docs_total" not in projected:
        return None
    if (
        type(notebook_label) is not str
        or type(archive_label) is not str
        or "\n" in archive_label
    ):
        return None
    rows = (archive_label, *notebook_label.split("\n"))
    if len(rows) > 29 or any(
        _TRANSCRIPT_CONTROL.search(row) or "\t" in row
        or re.search(r"[\u061c\u200e-\u200f\u202a-\u202e\u2066-\u2069]", row)
        or len(row.encode("utf-8")) > 512
        for row in rows
    ):
        return None
    snapshot = {"counts": projected, "notebook_label": notebook_label, "archive_label": archive_label}
    packet = {"version": 2, "active": True, "revision": 2**64 - 1, "flow": snapshot}
    size = len(json.dumps(packet, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
    return snapshot if size < 4096 else None


async def _run_streaming_terminal(binary: Path, suspend, snapshot, *, verb, limit, decode):
    """Stream bounded atomic status frames to the foreground terminal child."""
    import asyncio
    import subprocess
    import termios
    from contextlib import ExitStack, suppress

    from .rust_catalog import _unique_keys

    with ExitStack() as open_fds:
        try:
            reader, writer = os.pipe2(os.O_CLOEXEC | os.O_NONBLOCK)
            for fd in (reader, writer):
                open_fds.callback(os.close, fd)
            receive, send = os.pipe2(os.O_CLOEXEC | os.O_NONBLOCK)
            for fd in (receive, send):
                open_fds.callback(os.close, fd)
        except (OSError, termios.error):
            return None

        child = None
        interrupted = False
        try:
            with suspend():
                tty = None
                try:
                    tty = termios.tcgetattr(0)
                    child = subprocess.Popen(
                        [binary, verb, str(reader), str(send)],
                        pass_fds=(reader, send),
                        stderr=subprocess.DEVNULL,
                        env={"TERM": os.environ["TERM"], "LC_ALL": "C.UTF-8"},
                    )
                    previous = b""
                    while child.poll() is None:
                        packet = (
                            json.dumps(
                                snapshot(),
                                separators=(",", ":"),
                                allow_nan=False,
                                ensure_ascii=False,
                            ).encode("utf-8")
                            + b"\n"
                        )
                        if len(packet) > limit:
                            interrupted = True
                            break
                        if packet != previous:
                            try:
                                written = os.write(writer, packet)
                            except BlockingIOError:
                                pass  # All updates are atomic; only the newest matters.
                            else:
                                if written != len(packet):
                                    interrupted = True
                                    break
                                previous = packet
                        await asyncio.sleep(0.05)
                except (
                    OSError,
                    ValueError,
                    KeyboardInterrupt,
                    asyncio.CancelledError,
                    termios.error,
                ):
                    interrupted = True
                finally:
                    if child is not None:
                        if child.poll() is None:
                            with suppress(OSError, subprocess.TimeoutExpired):
                                child.kill()
                                child.wait(timeout=2)
                        with suppress(termios.error):
                            if tty is not None:
                                termios.tcsetattr(0, termios.TCSANOW, tty)
                            termios.tcflush(0, termios.TCIFLUSH)
        except OSError:
            return "interrupted" if child is not None else None
        if child is None:
            return None
        if interrupted or child.returncode != 0:
            return "interrupted"
        try:
            data = os.read(receive, 129)
            result = json.loads(data.decode("ascii"), object_pairs_hook=_unique_keys)
            if (
                0 < len(data) <= 128
                and type(result) is dict
                and type(result.get("version")) is int
                and result["version"] == 1
            ):
                return decode(result)
        except (OSError, ValueError, RecursionError):
            pass
        return "interrupted"


async def run_owned_sync_terminal(binary: Path, suspend, snapshot) -> str | None:
    """Keep backend work with Mem; Rust can only hide, finish or request Stop."""

    def decode(result):
        if result.keys() == {"version", "action"} and result["action"] in (
            "hide",
            "finished",
            "stop",
        ):
            return result["action"]
        return "interrupted"

    return await _run_streaming_terminal(
        binary, suspend, snapshot, verb="--owned-sync-v1", limit=2048, decode=decode
    )


async def run_configured_connection_terminal(binary: Path, suspend, snapshot, *, flow=False):
    """Return a finite action plus the exact displayed status revision."""

    def decode(result):
        if result.keys() != {"version", "action", "revision"}:
            return "interrupted"
        action, revision = result["action"], result["revision"]
        if type(revision) is not int or not 0 <= revision < 2**64:
            return "interrupted"
        if action in ("hide", "finished"):
            return action
        actions = (
            ("connect", "chats", "sync") if flow else ("login", "docs-connect", "check", "flow")
        )
        if revision > 0 and action in actions:
            return action, revision
        return "interrupted"

    return await _run_streaming_terminal(
        binary,
        suspend,
        snapshot,
        verb="--configured-flow-v2" if flow else "--configured-connect-v1",
        limit=4096,
        decode=decode,
    )
