"""Console entry point for the wheel's local terminal interfaces."""

import argparse
import os
import sqlite3
import sys
from pathlib import Path


def main() -> int | None:
    return _main(portable_launcher=True)


def compat_main() -> int | None:
    """The native launcher already made the snapshot admission decision."""
    return _main(portable_launcher=False)


def _main(*, portable_launcher: bool) -> int | None:
    args = sys.argv[1:]
    handoff = None
    if not portable_launcher and args[:1] == ["--native-command-handoff"]:
        from .tui_handoff import read_handoff

        try:
            if len(args) != 4 or args[2] != "--db":
                raise ValueError("Invalid installed TUI handoff")
            handoff = read_handoff(args[1], args[3])
        except (OSError, ValueError, RuntimeError, sqlite3.Error, RecursionError):
            print("mem: archive changed or compatibility action unavailable; action not run.", file=sys.stderr)
            return 2
        args = args[2:]
        sys.argv[1:] = args
    if not portable_launcher and args == ["--native-prompt-sync-worker"]:
        from .rust_prompt_sync import worker_main

        return worker_main()
    if not portable_launcher and args == ["--native-prompt-effect"]:
        from .rust_prompt_effect import worker_main

        return worker_main()
    if not portable_launcher and args == ["--offline-help-view"]:
        if (
            sys.platform == "linux"
            and os.environ.get("AI_MEMORY_FORCE_TEXTUAL") != "1"
            and os.isatty(0)
            and os.isatty(1)
        ):
            from ._native_helpers import bundled_helper

            try:
                binary = bundled_helper("memory-rust-terminal")
                if binary is not None:
                    os.execv(str(binary), [str(binary), "--offline-help-view"])
            except (OSError, ValueError):
                # No admitted offline Rust view started.
                pass
        try:
            from ._mem_ui import run_offline_help_view
        except ModuleNotFoundError as error:
            if error.name != "textual":
                raise
            print("mem: install the 'tui' extra for portable Help.", file=sys.stderr)
            return 2
        run_offline_help_view()
        return None
    if (
        args[:1] == ["--isolated-socket"]
        or "--enroll-isolated-reader" in args
        or "--forget-isolated-reader" in args
        or (not args and portable_launcher)
    ):
        from .rust_terminal_session import (
            launch_enrolled_service,
            launch_isolated_reader,
            set_isolated_reader_enrollment,
        )

        parser = argparse.ArgumentParser(
            prog="mem",
            allow_abbrev=False,
            description="Read explicitly selected chats from a reviewed isolated service",
        )
        try:
            if not args:
                launch_enrolled_service()
            elif args == ["--forget-isolated-reader"]:
                set_isolated_reader_enrollment(None)
                print("Isolated reader enrollment removed.")
                return None
            else:
                parser.add_argument("--enroll-isolated-reader", action="store_true")
                parser.add_argument("--isolated-socket", required=True)
                parser.add_argument("--isolated-service-uid", required=True)
                parser.add_argument("--isolated-archive-id", required=True)
                parser.add_argument("--chat-id", required=True, action="append")
                selected = parser.parse_args(args)
                binding = (
                    selected.isolated_socket,
                    selected.isolated_service_uid,
                    selected.isolated_archive_id,
                    selected.chat_id,
                )
                if selected.enroll_isolated_reader:
                    set_isolated_reader_enrollment(binding)
                    print(
                        "Enrolled: bare mem opens the scoped Rust reader. Use mem --textual to bypass."
                    )
                else:
                    launch_isolated_reader(*binding)
                return None
        except ValueError as error:
            parser.exit(1, f"mem: {error}\n")

    if "--enroll-native-archive" in args or "--forget-native-archive" in args:
        parser = argparse.ArgumentParser(prog="mem", allow_abbrev=False)
        mode = parser.add_mutually_exclusive_group(required=True)
        mode.add_argument("--enroll-native-archive", action="store_true")
        mode.add_argument("--forget-native-archive", action="store_true")
        parser.add_argument("--db", required=True, help="Absolute path to an isolated backup")
        selected = parser.parse_args(args)
        from .rust_terminal_session import set_native_archive_enrollment

        try:
            set_native_archive_enrollment(selected.db, enabled=selected.enroll_native_archive)
        except ValueError as error:
            parser.exit(1, f"mem: {error}\n")
        if selected.enroll_native_archive:
            print(
                "Enrolled: ordinary mem --db opens the Rust read-only browser. Use --textual to bypass."
            )
        else:
            print("Native archive enrollment removed.")
        return None

    explicit_db = None
    if len(args) == 2 and args[0] == "--db":
        explicit_db = args[1]
    elif len(args) == 1 and args[0].startswith("--db="):
        explicit_db = args[0].partition("=")[2]
    if explicit_db and portable_launcher:
        from .rust_terminal_session import launch_enrolled_archive

        launch_enrolled_archive(explicit_db)

    # The explicit no-write Rust browser is usable without the Textual extra.
    # Non-enrolled sessions still get the same full Textual command set.
    if "--rust-archive" in sys.argv[1:]:
        parser = argparse.ArgumentParser(prog="mem", allow_abbrev=False)
        parser.add_argument("--rust-archive", action="store_true")
        parser.add_argument("--db", required=True, help="Absolute path to a protected SQLite WAL")
        args = parser.parse_args()
        from .rust_terminal_session import launch_protected_archive

        try:
            launch_protected_archive(args.db)
        except ValueError as error:
            parser.exit(1, f"mem: {error}\n")
        return None

    try:
        import textual  # noqa: F401
    except ModuleNotFoundError as error:
        if error.name != "textual":
            raise
        print("mem: install the 'tui' extra (ai-memory-archive[tui]).", file=sys.stderr)
        return 2

    try:
        from ._mem_ui import main as run
    except ModuleNotFoundError as error:
        if error.name != "ai_memory._mem_ui":
            raise
        # Hatch's editable install points to src/ without mapping the wheel's
        # private UI modules. Use the existing checkout launcher code, never
        # an arbitrary module name searched from the working directory.
        if handoff is not None:
            print("mem: installed compatibility UI unavailable; action not run.", file=sys.stderr)
            return 2
        module = Path(__file__).resolve()
        checkout = module.parents[2]
        script = checkout / "mem.py"
        if module != checkout / "src" / "ai_memory" / "tui.py" or not script.is_file():
            raise
        os.execv(sys.executable, [sys.executable, str(script), *sys.argv[1:]])
        return None
    return run(handoff=handoff) if handoff is not None else run()
