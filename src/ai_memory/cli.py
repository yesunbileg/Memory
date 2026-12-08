"""Small explicit CLI; personal conversations are never collected implicitly."""

import argparse
import asyncio
import errno
import json
import os
import sys
import time
from contextlib import suppress
from pathlib import Path

from .archive_files import backup_archive, export_segments, restore_archive
from .archive_lock import ArchiveBusyError
from .diagnostics import SAFE_FAILURES, PublicInputError, failure_code, provider_failure
from .importer import collect_into
from .segments import SegmentBuilder
from .store import Store


class _PrivateArgumentParser(argparse.ArgumentParser):
    def error(self, message):
        # argparse's default inserts raw argv, including private questions or credentials.
        self.print_usage(sys.stderr)
        self.exit(2, f"{self.prog}: invalid arguments. Run {self.prog} --help for syntax.\n")


def parser():
    p = _PrivateArgumentParser(
        prog="ai-memory", description="Lossless AI archive → NotebookLM → MCP"
    )
    p.add_argument(
        "--db", type=Path, default=Path(os.environ.get("AI_MEMORY_DB", "data/conversations.sqlite"))
    )
    sub = p.add_subparsers(dest="command", required=True)
    init = sub.add_parser("init", help="Create an archive and optionally bind one notebook")
    init.add_argument("--notebook-id")
    init.add_argument("--storage", type=Path)
    collect = sub.add_parser("collect", help="Import an explicitly selected local history")
    collect.add_argument("platform", choices=["codex", "opencode"])
    collect.add_argument("path", type=Path)
    collect.add_argument("--account", default="local")
    preview = sub.add_parser("preview", help="Review exact unfiltered Markdown locally")
    preview.add_argument("conversation_id")
    backup = sub.add_parser(
        "backup", help="Make a portable private SQLite backup including pending snapshots"
    )
    backup.add_argument("destination", type=Path)
    catalog = sub.add_parser(
        "rust-catalog", help="Read metadata from a closed backup (opt-in Rust)"
    )
    catalog.add_argument(
        "--snapshot", type=Path, required=True, help="Closed portable backup; does not use --db"
    )
    catalog.add_argument(
        "--rust-bin", type=Path, required=True, help="Absolute path to your trusted Rust catalog"
    )
    catalog.add_argument("--limit", type=int, choices=range(1, 101), default=50, metavar="1..100")
    runtime = sub.add_parser(
        "rust-runtime-install",
        help="Install a pinned Linux Rust runtime without opening an archive",
        description="Pin and install v2 for protected native show, or choose a separate destination.",
    )
    runtime.add_argument("--bundle", required=True, type=Path, help="Local Linux runtime TAR")
    runtime.add_argument(
        "--destination",
        type=Path,
        help="New private absolute path for a standalone install; omit for the managed v2 location",
    )
    runtime.add_argument("--sha256", required=True, help="Independently trusted bundle SHA-256")
    runtime.add_argument("--commit", required=True, help="Independently trusted full commit SHA")
    import_copy = sub.add_parser(
        "rust-import-copy", help="Import normalized records into a new detached backup copy"
    )
    import_copy.add_argument(
        "--snapshot", required=True, type=Path, help="Closed v3 portable backup"
    )
    import_copy.add_argument("--records", required=True, type=Path, help="Normalized JSON records")
    import_copy.add_argument(
        "--output", required=True, type=Path, help="New destination; never overwritten"
    )
    import_copy.add_argument(
        "--rust-bin", required=True, type=Path, help="Absolute path to your trusted Rust writer"
    )
    sync_plan = sub.add_parser("sync-plan", help="Check local sync need from a closed backup")
    sync_plan.add_argument(
        "--snapshot", type=Path, required=True, help="Closed portable backup; does not use --db"
    )
    sync_plan.add_argument(
        "--rust-bin", type=Path, required=True, help="Absolute path to your trusted Rust adviser"
    )
    sync_plan.add_argument("--mode", choices=("automatic", "manual"), default="automatic")
    migration = sub.add_parser(
        "masking-migration-plan",
        help="Preview local masking migration holds without applying them",
        description="Read-only assessment of a closed backup. Does not migrate or publish.",
    )
    migration.add_argument(
        "--snapshot", type=Path, required=True, help="Closed private backup; does not use --db"
    )
    restore = sub.add_parser("restore", help="Restore a backup into a new --db archive path")
    restore.add_argument("backup", type=Path)
    build = sub.add_parser("build", help="Generate Markdown segments, without networking")
    build.add_argument("--output", type=Path)
    recover = sub.add_parser(
        "republish", help="Authorize republishing a confirmed missing cloud source"
    )
    recover.add_argument("segment_id")
    sync = sub.add_parser("sync", help="Upload changed segments, verify, then retire old sources")
    mode = sync.add_mutually_exclusive_group()
    mode.add_argument(
        "--automatic", action="store_true", help="Sync due work only when /auto on is enabled"
    )
    mode.add_argument(
        "--archive-cold",
        action="store_true",
        help="Enable 30-day Markdown archiving and compact eligible NotebookLM sources",
    )
    google_login = sub.add_parser(
        "google-login", help="Brave-ээр NotebookLM болон Google Docs-ийн нэвтрэлтийг шинэчлэх"
    )
    google_login.add_argument("--profile", default="", help="Brave профайл (сонголтоор)")
    google_login.add_argument("--account", default="", help="Google имэйл (сонголтоор)")
    sub.add_parser("docs-web-enable", help="Publish through linked Google Docs in the background")
    docs_recovery = sub.add_parser(
        "docs-recovery", help="Inspect Google Docs publication recovery state locally"
    )
    docs_recovery.add_argument("--segment-id", help="Limit recovery information to one segment")
    source_names = sub.add_parser(
        "source-names", help="Apply readable labels to NotebookLM sources"
    )
    source_names.add_argument("--docs-only", action="store_true", help="Rename linked Docs only")
    cleanup = sub.add_parser("cleanup-legacy", help="Review superseded sources from older archives")
    cleanup.add_argument(
        "--delete",
        nargs="+",
        default=[],
        metavar="SOURCE_ID",
        help="Delete only these verified legacy source IDs",
    )
    ask = sub.add_parser(
        "ask", help="Retrieve prior context from NotebookLM through the memory gateway"
    )
    ask.add_argument("question")
    auto = sub.add_parser("auto", help="Inspect or explicitly enable/disable automatic publication")
    auto.add_argument("mode", choices=["status", "on", "off"], nargs="?", default="status")
    sub.add_parser("status", help="Local archive and sync counts (no network)")
    sub.add_parser("check", help="Check NotebookLM connectivity via memory_status")
    show = sub.add_parser("show", help="Read the original conversation by archive ID")
    show.add_argument("conversation_id")
    show.add_argument("--snapshot", type=Path, help="Page a closed v3 backup via Rust (not --db)")
    show.add_argument("--rust-bin", type=Path, help="Absolute path to a trusted local Rust catalog")
    show.add_argument("--limit", type=int, choices=range(1, 101), metavar="1..100")
    show.add_argument("--after-sequence", type=int)
    show.add_argument(
        "--include-body", action="store_true", help="Include message text in Rust pages"
    )
    serve = sub.add_parser(
        "serve", help="Authenticated loopback ingest for the hstry browser extension"
    )
    serve.add_argument("--port", type=int, default=41770)
    serve.add_argument("--token-file", type=Path)
    connect = sub.add_parser(
        "connect", help="Register a browser extension with a local AI Memory archive"
    )
    connect.add_argument(
        "--extension-id",
        help="Register the installed browser extension ID for private Native Messaging",
    )
    connect.add_argument("--browser", choices=["brave", "chrome", "chromium"], default="brave")
    connect.add_argument(
        "--browser-user-data-dir",
        type=Path,
        help="Optional browser user-data root (not a profile subdirectory)",
    )
    connect.add_argument(
        "--repair-native",
        action="store_true",
        help="Refresh a verified existing host launcher after moving the Python environment",
    )
    connect.add_argument("--port", type=int, default=41770)
    connect.add_argument(
        "--reviewed-isolated-writer",
        action="store_true",
        help="Enroll a new browser host against a reviewed, preprovisioned Rust writer",
    )
    connect.add_argument("--isolated-socket", type=Path, help="Local reviewed writer socket")
    connect.add_argument(
        "--isolated-service-uid", type=int, help="Expected distinct Linux service UID"
    )
    connect.add_argument("--isolated-archive-id", help="Expected archive instance ID")
    sub.add_parser("mcp", help="Serve the three memory MCP tools over stdio")
    hook = sub.add_parser("hook", help="Import one completed session from a native hook on stdin")
    clients = hook.add_subparsers(dest="platform", required=True)
    for platform in ("codex", "opencode"):
        client = clients.add_parser(platform)
        client.add_argument("--account", default="local")
        if platform == "opencode":
            client.add_argument(
                "--source", type=Path, required=True, help="Absolute OpenCode SQLite path"
            )
    demo = sub.add_parser(
        "demo", help="Run repeatable synthetic Codex/OpenCode → SQLite → Markdown demo"
    )
    demo.add_argument("--output", type=Path, default=Path("data/demo"))
    return p


async def _gateway_call(db_path, name, arguments):
    from .gateway import MemoryApplication

    return await MemoryApplication(db_path).call(name, arguments)


async def _run_automatic_sync(engine):
    """Observe /auto off even when it comes from another process."""
    from .auto_publish import STARTED_AT, archive_is_current

    def still_enabled():
        return (
            archive_is_current(engine.store)
            and engine.store.get_setting("tui_auto_sync", False) is True
        )

    async def start_if_enabled():
        # The preference can change after the due check, including while
        # initializing adapters or before this task first gets to run.
        if not still_enabled():
            return None
        engine.store.set_setting(STARTED_AT, time.time())
        return await engine._run_once_locked(automatic=True)

    worker = asyncio.create_task(start_if_enabled())
    try:
        while not worker.done():
            await asyncio.wait({worker}, timeout=1)
            if not worker.done() and not still_enabled():
                return None
        return worker.result()
    finally:
        if not worker.done():
            worker.cancel()
            with suppress(asyncio.CancelledError):
                await worker


async def sync_archive(
    store, *, progress=None, automatic=False, archive_cold=False, docs_client=None,
    expected_prompt_archive=None,
):
    from .archive_lock import archive_lock
    from .auto_publish import archive_is_current
    from .cold_archive import ENABLED, NEXT_CHECK
    from .notebook import NotebookLMAdapter
    from .sync import SyncEngine
    from .web_docs_publication import DOCS_SETTING

    # Hold the same lock as notebook rebinding before reading its settings.
    with archive_lock(store.path):
        if expected_prompt_archive is not None:
            from .rust_prompt_sync import guard_store

            guard_store(store, expected_prompt_archive)
        if automatic:
            if not archive_is_current(store):
                return {"automatic": "stopped"}
            due = store.auto_sync_due()
            if not archive_is_current(store):
                return {"automatic": "stopped"}
            if (
                due is None
                or due > time.time()
                or store.get_setting("tui_auto_sync", False) is not True
            ):
                return {"automatic": "idle"}
        notebook_id = store.get_setting("notebook_id")
        if not notebook_id:
            raise PublicInputError("Set a notebook ID with init --notebook-id before syncing")
        if archive_cold:
            if not store.get_setting(DOCS_SETTING):
                raise PublicInputError("Connect Google Docs before enabling hybrid publication")
            store.set_setting(ENABLED, True)
            store.set_setting(NEXT_CHECK, 0)
        storage = store.get_setting("storage_path")
        adapter = None
        engine = None
        owns_docs_client = docs_client is None
        try:
            adapter = NotebookLMAdapter(notebook_id, Path(storage) if storage else None)
            if store.get_setting(DOCS_SETTING) and docs_client is None:
                from .web_docs_background import BackgroundDocsTransport

                docs_client = BackgroundDocsTransport(storage)
            engine = SyncEngine(
                store,
                SegmentBuilder(store),
                adapter,
                store.workspace / "sync",
                progress=progress,
                docs_client=docs_client,
            )
            result = (
                await _run_automatic_sync(engine)
                if automatic
                else await engine._run_once_locked(archive_only=archive_cold)
            )
            if result is None:
                return {"automatic": "stopped"}
            errors = _preflight_errors(result)
            store.set_setting("sync_preflight_errors", errors)
            result["status"]["sync_preflight_errors"] = errors
            return result
        except Exception as error:
            if automatic and engine is None and store.get_setting("tui_auto_sync", False) is True:
                from .auto_publish import STARTED_AT

                # Failed initialization is still an attempt for the detached
                # publisher's debounce, unless automatic sync was turned off.
                store.set_setting(STARTED_AT, time.time())
            store.set_setting("sync_preflight_errors", [{"reason": failure_code(error)}])
            raise
        finally:
            if owns_docs_client and docs_client is not None:
                with suppress(Exception):
                    await docs_client.release()
            if adapter is not None:
                await adapter.close()


async def rename_notebook_sources(store, *, docs_only=False):
    from .archive_lock import archive_lock
    from .notebook import NotebookLMAdapter
    from .source_names import ENABLED, apply_source_names

    with archive_lock(store.path):
        notebook_id = store.get_setting("notebook_id")
        if not notebook_id:
            raise PublicInputError("Connect NotebookLM before renaming sources")
        adapter = NotebookLMAdapter(notebook_id, store.get_setting("storage_path"))
        try:
            result = await apply_source_names(
                store, adapter, include_legacy=not docs_only, docs_only=docs_only
            )
            if not docs_only:
                store.set_setting(ENABLED, True)
            return result
        finally:
            await adapter.close()


async def cleanup_legacy_archive(store, source_ids):
    from .archive_lock import archive_lock
    from .notebook import NotebookLMAdapter
    from .publication import cleanup_legacy_sources

    with archive_lock(store.path):
        notebook_id = store.get_setting("notebook_id")
        if not notebook_id:
            raise PublicInputError("Set a notebook ID with init --notebook-id before cleanup")
        adapter = NotebookLMAdapter(notebook_id, store.get_setting("storage_path"))
        try:
            return await cleanup_legacy_sources(store, adapter, source_ids)
        finally:
            await adapter.close()


def _preflight_errors(result):
    """Persist safe blockers when the affected job does not record a retry error."""
    reasons = {
        blocker.get("reason")
        if isinstance(blocker.get("reason"), str) and blocker["reason"] in SAFE_FAILURES
        else "operation_failed"
        for blocker in result.get("blocked", [])
        if not blocker.get("segment_id") or blocker.get("reason") == "outbound_snapshot_conflict"
    }
    return [{"reason": reason} for reason in sorted(reasons)]


def execute(args, *, progress=None, expected_prompt_archive=None):
    if args.command == "show" and (
        any(
            getattr(args, key, None) is not None
            for key in ("snapshot", "rust_bin", "limit", "after_sequence")
        )
        or getattr(args, "include_body", False)
    ):
        from .rust_show import backup_message_page

        if args.snapshot is None or args.rust_bin is None:
            raise PublicInputError("Rust message paging requires both --snapshot and --rust-bin.")
        return backup_message_page(
            args.snapshot,
            args.rust_bin,
            args.conversation_id,
            limit=50 if args.limit is None else args.limit,
            after=0 if args.after_sequence is None else args.after_sequence,
            include_body=args.include_body,
        )
    if args.command == "rust-runtime-install":
        from .rust_runtime_install import (
            RuntimeInstallError,
            RuntimeTrustError,
            install_runtime_bundle,
        )

        destination = args.destination
        managed = destination is None
        if managed:
            from .entrypoint import managed_runtime

            destination = managed_runtime()
        try:
            runtime = install_runtime_bundle(
                args.bundle,
                destination,
                expected_sha256=args.sha256,
                expected_commit=args.commit,
                required_format=2 if managed else None,
            )
        except (RuntimeInstallError, RuntimeTrustError) as error:
            code = str(error)
            if code in {
                "runtime_install_durability_unconfirmed",
                "runtime_install_location_unconfirmed",
            }:
                message = "Installation may be visible. Inspect the destination before retrying."
            else:
                message = "Runtime was not installed. Check the bundle, pins and destination."
            return {"error": {"code": code, "message": message}}
        return {
            "commit": runtime.commit,
            "archive_sha256": runtime.archive_sha256,
            "installed_binaries": len(runtime.binaries),
        }
    if args.command == "rust-import-copy":
        from .rust_import_copy import import_copy

        return import_copy(args.snapshot, args.records, args.output, args.rust_bin)
    if args.command == "sync-plan":
        from .rust_sync_bridge import sync_plan

        return sync_plan(args.snapshot, args.rust_bin, args.mode)
    if args.command == "masking-migration-plan":
        from .mask_policy_migration import snapshot_plan

        return snapshot_plan(args.snapshot)
    if args.command == "rust-catalog":
        from .rust_catalog import chronological_backup

        return chronological_backup(args.snapshot, args.rust_bin, args.limit)
    if args.command == "restore":
        return restore_archive(args.db, args.backup)
    if args.command == "demo":
        from .demo import run_demo

        return run_demo(args.output)
    if args.command == "mcp":
        from .entrypoint import isolated_mcp_requested
        from .gateway import stdio_main

        if isolated_mcp_requested():
            raise PublicInputError("Reviewed isolated MCP requires the installed native command")
        asyncio.run(stdio_main(args.db))
        return None
    if args.command == "hook":
        from .auto_publish import kick_sync
        from .hooks import capture_event

        with Store(args.db, existing=True) as store:
            capture_event(
                store, args.platform, args.account, getattr(args, "source", None), sys.stdin.buffer
            )
            kick_sync(store)
        return None
    if args.command == "connect":
        socket_path = getattr(args, "isolated_socket", None)
        service_uid = getattr(args, "isolated_service_uid", None)
        archive_id = getattr(args, "isolated_archive_id", None)
        reviewed = getattr(args, "reviewed_isolated_writer", False)
        if reviewed or any(x is not None for x in (socket_path, service_uid, archive_id)):
            if (
                not reviewed
                or socket_path is None
                or service_uid is None
                or not archive_id
                or not args.extension_id
                or args.repair_native
                or args.port != 41770
            ):
                raise PublicInputError(
                    "Reviewed writer enrollment requires the socket, service UID, "
                    "archive ID and extension ID, without --repair-native or a custom port."
                )
            from .native import register_isolated

            return register_isolated(
                archive_id,
                args.extension_id,
                args.browser,
                socket_path,
                service_uid,
                reviewed=True,
                user_data_dir=args.browser_user_data_dir,
            )
    if args.command == "connect" and args.repair_native and not args.extension_id:
        raise PublicInputError("--repair-native requires --extension-id.")
    if args.command == "connect" and args.extension_id:
        from .native import register

        if args.repair_native:
            return register(
                args.db, args.extension_id, args.browser, args.browser_user_data_dir, repair=True
            )
        return register(args.db, args.extension_id, args.browser, args.browser_user_data_dir)
    if args.command == "connect":
        from .connection import (
            check_running_receiver,
            prepare_connection,
            write_connection_file,
        )
        from .ingest import make_server

        files = prepare_connection(args.db, args.port, write_config=False)
        try:
            server = make_server(args.db, files.token, port=files.port)
        except OSError as error:
            if error.errno != errno.EADDRINUSE:
                raise
            status = check_running_receiver(files.port, files.token, args.db)
            if status == "ok":
                write_connection_file(files)
                print(
                    "AI Memory is already running.\n"
                    "Legacy HTTP client configuration (for browser pairing, run connect --extension-id ID):\n"
                    f"{files.connection_file}\n"
                    "Keep the receiver's terminal open while you use the extension.",
                    flush=True,
                )
                return None
            if status == "different_archive":
                raise PublicInputError(
                    f"Port {files.port} is serving a different archive. "
                    "Stop that receiver before selecting this archive, or use a separate data directory and port."
                ) from None
            if status == "unauthorized":
                raise PublicInputError(
                    f"Port {files.port} is using a different connection token. "
                    "Use that receiver's connection file, or choose another port with --port."
                ) from None
            raise PublicInputError(
                f"Port {files.port} is already in use by an incompatible receiver. "
                "Stop it before running connect, or choose another port with --port."
            ) from None
        try:
            write_connection_file(files)
            print(
                "AI Memory is ready.\n"
                "Legacy HTTP client configuration (for browser pairing, run connect --extension-id ID):\n"
                f"{files.connection_file}\n"
                "Keep this terminal open while you use the extension. Press Ctrl+C to stop.",
                flush=True,
            )
            server.serve_forever()
        finally:
            server.server_close()
        return None
    if args.command == "serve":
        from .ingest import make_server

        token = (
            args.token_file.read_text().strip()
            if args.token_file
            else os.environ.get("AI_MEMORY_INGEST_TOKEN", "")
        )
        if len(token) < 24:
            raise PublicInputError(
                "Provide a private token of at least 24 characters via --token-file or AI_MEMORY_INGEST_TOKEN"
            )
        server = make_server(args.db, token, port=args.port)
        try:
            server.serve_forever()
        finally:
            server.server_close()
        return None
    if args.command in {"ask", "check"}:
        tool = "memory_ask" if args.command == "ask" else "memory_status"
        arguments = {"question": args.question} if args.command == "ask" else {}
        from .rust_configured_once import configured_tool_once

        native = configured_tool_once(args.db, tool, arguments)
        if native is not None:
            return native
        return asyncio.run(_gateway_call(args.db, tool, arguments))
    if args.command == "google-login":
        from .notebook import login_from_brave

        return login_from_brave(args.db, profile=args.profile, account=args.account)
    try:
        archive = Store(args.db, existing=args.command not in {"init", "collect"})
    except FileNotFoundError:
        if args.command == "sync" and args.automatic:
            return {"automatic": "idle"}
        return {"error": {"code": "archive_not_found", "message": "Archive does not exist."}}
    with archive as store:
        if args.command == "docs-recovery":
            from .web_docs_publication import docs_recovery

            return docs_recovery(store, args.segment_id)
        if args.command == "docs-web-enable":
            from .archive_lock import archive_lock
            from .rust_sync_direct_reconciliation import capture_inventory_binding
            from .web_docs_background import BACKGROUND_SESSION, require_docs_ready
            from .web_docs_publication import enable_web_docs

            with archive_lock(store.path):
                binding = capture_inventory_binding(store.connection)
                if not store.get_setting("notebook_id"):
                    raise PublicInputError(
                        "Bind the existing NotebookLM notebook before enabling Google Docs"
                    )
                storage = json.loads(binding[2][3]) if binding[2][3] is not None else None
                asyncio.run(require_docs_ready(storage))
                enable_web_docs(store, BACKGROUND_SESSION, expected_binding=binding)
            return {"docs_web_enabled": True, "status": store.status()}
        if args.command == "init":
            if args.notebook_id:
                store.set_setting("notebook_id", args.notebook_id)
            if args.storage:
                store.set_setting("storage_path", str(args.storage.expanduser().resolve()))
            if args.notebook_id and store.get_setting("tui_auto_sync") is True:
                from .auto_publish import kick_sync

                kick_sync(store)
            return store.status()
        if args.command == "auto":
            if args.mode == "status":
                from .rust_cli_status import native_auto_status

                status = native_auto_status(store)
                if status is not None:
                    return status
            if args.mode != "status":
                from .auto_publish import kick_sync

                enabled = args.mode == "on"
                store.set_setting("tui_auto_sync", enabled)
                if enabled:
                    kick_sync(store)
            return {
                "automatic_publication": store.get_setting("tui_auto_sync") is True,
                "notebook_configured": bool(store.get_setting("notebook_id")),
            }
        if args.command == "collect":
            from .auto_publish import kick_sync

            result = collect_into(store, args.platform, args.path, args.account)
            if getattr(store, "_local_collect_no_publish", False) is not True:
                kick_sync(store)
            return result
        if args.command == "preview":
            from .preview import preview

            return preview(store, args.conversation_id)
        if args.command == "backup":
            return backup_archive(store, args.destination)
        if args.command == "build":
            builder = SegmentBuilder(store)
            builder.build()
            return export_segments(store, builder, args.output)
        if args.command == "republish":
            from .sync import republish

            return republish(store, args.segment_id)
        if args.command == "sync":
            try:
                return asyncio.run(
                    sync_archive(
                        store,
                        progress=progress,
                        automatic=args.automatic,
                        archive_cold=args.archive_cold,
                        **({"expected_prompt_archive": expected_prompt_archive}
                           if expected_prompt_archive is not None else {}),
                    )
                )
            except ArchiveBusyError:
                if args.automatic:
                    return {"automatic": "busy"}
                raise
        if args.command == "cleanup-legacy":
            return asyncio.run(cleanup_legacy_archive(store, args.delete))
        if args.command == "source-names":
            return asyncio.run(rename_notebook_sources(store, docs_only=args.docs_only))
        if args.command == "show":
            from .rust_cli_status import native_show

            conversation = native_show(store, args.conversation_id)
            if conversation is not None:
                return conversation
            return store.get_conversation(args.conversation_id)
        if args.command == "status":
            from .rust_cli_status import native_status

            report = native_status(store)
            if report is not None:
                return report
        return store.status()


def main(argv=None, *, progress=None, expected_prompt_archive=None):
    args = parser().parse_args(argv)
    if args.command == "mcp":
        from .entrypoint import isolated_mcp_requested, refuse_compatibility_mcp

        if isolated_mcp_requested():
            return refuse_compatibility_mcp()
    try:
        if expected_prompt_archive is not None:
            result = execute(args, progress=progress, expected_prompt_archive=expected_prompt_archive)
        else:
            result = execute(args, progress=progress) if progress else execute(args)
    except KeyboardInterrupt:
        return 130
    except Exception as exc:
        if args.command == "hook":
            # Hooks share a host protocol on stdout. Never echo event content or paths.
            print("AI Memory capture failed. Check the archive, event and source.", file=sys.stderr)
            return 1
        from .notebook import NotebookLMError

        if args.command == "connect":
            message = (
                str(exc)
                if isinstance(exc, PublicInputError)
                else "Connection setup failed. Check the archive directory and try again."
            )
            print(f"AI Memory could not connect. {message}", flush=True)
            return 1
        if isinstance(exc, FileNotFoundError) and args.command in {
            "status",
            "check",
            "google-login",
        }:
            result = {"error": {"code": "archive_not_found", "message": "Archive does not exist."}}
        elif isinstance(exc, NotebookLMError):
            login_errors = {
                "not_configured": "Эхлээд энэ архивыг NotebookLM notebook-тэй холбоно уу.",
                "invalid_profile": "Brave профайлын нэрээ шалгана уу.",
                "invalid_account": "Google аккаунтын имэйлээ шалгана уу.",
                "account_unverified": "Сонгосон Google аккаунтыг баталгаажуулж чадсангүй.",
                "auth_required": "NotebookLM ашигладаг Google аккаунтаараа Brave-д нэвтэрнэ үү.",
                "timeout": "Google нэвтрэлтийг шалгах хугацаа хэтэрлээ.",
            }
            if args.command == "google-login" and exc.code in login_errors:
                result = {"error": {"code": exc.code, "message": login_errors[exc.code]}}
            else:
                result = {"error": provider_failure(exc)}
        elif isinstance(exc, ValueError):
            result = {
                "error": {
                    "code": "invalid_configuration",
                    "message": str(exc)
                    if isinstance(exc, PublicInputError)
                    else "Invalid input or configuration; check the selected archive and command arguments.",
                }
            }
        else:
            result = {
                "error": {
                    "code": failure_code(exc),
                    "message": "Operation failed; archive retained. Check configuration and retry.",
                }
            }
        print(json.dumps(result, ensure_ascii=False))
        return 1
    if result is not None:
        if (
            args.command == "sync"
            and args.automatic
            and not progress
            and result.get("automatic") in {"idle", "busy"}
        ):
            return 0
        print(json.dumps(result, ensure_ascii=False, indent=None if progress else 2))
        status = result.get("status", {})
        if (
            "error" in result
            or (args.command == "check" and not result.get("notebook", {}).get("connected"))
            or result.get("blocked")
            or result.get("archive_pending")
            or result.get("failed_files")
            or (args.command == "source-names" and result.get("failed"))
            or (
                args.command == "sync"
                and not args.automatic
                and not args.archive_cold
                and status.get("sync_status") == "pending"
            )
        ):
            return 1
    return 0
