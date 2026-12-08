"""Run the Docs web driver in a private, headless Brave process for one sync."""

import asyncio
import shutil
from contextlib import asynccontextmanager, suppress
from importlib.util import find_spec
from pathlib import Path

from .web_docs_transport import DocsWebError, WebDocsTransport

BACKGROUND_SESSION = "background"
_WORKER = Path(__file__).with_name("web_docs_background.cjs")


class BackgroundDocsTransport(WebDocsTransport):
    def __init__(self, storage):
        if not storage:
            from notebooklm.paths import get_storage_path

            storage = get_storage_path()
        self.storage = Path(storage).expanduser()
        self._process = None
        self._native_channel = False
        self._lock = asyncio.Lock()
        self._warm_failure = None

    async def _start_worker(self):
        if not self.storage.is_file():
            raise DocsWebError("docs_web_auth_required", definitely_not_sent=True)
        playwright = find_spec("playwright")
        brave = shutil.which("brave") or shutil.which("brave-browser")
        if not playwright or not playwright.origin or not brave:
            raise DocsWebError(
                "docs_web_unavailable", definitely_not_sent=True, diagnostic="worker_unavailable"
            )
        driver = Path(playwright.origin).parent / "driver"
        # Resolve but never read credentials in the Rust supervisor. The
        # existing pinned browser adapter continues owning authorization.
        from .notebook import NotebookLMError, _inventory_binary

        try:
            native = _inventory_binary()
        except NotebookLMError:
            raise DocsWebError(
                "docs_web_unavailable", definitely_not_sent=True, diagnostic="worker_unavailable"
            ) from None
        args = [
            str((driver / "node").absolute()),
            str(_WORKER.absolute()),
            str((driver / "package").absolute()),
            str(Path(brave).absolute()),
            str(self.storage.absolute()),
        ]
        self._native_channel = native is not None
        if native is not None:
            args[:0] = [str(native), "--docs-worker-channel-v1"]
        try:
            self._process = await asyncio.create_subprocess_exec(
                *args,
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
            )
            async with asyncio.timeout(20):
                ready = await self._process.stdout.readline()
        except (OSError, TimeoutError):
            ready = b""
        if ready != b"ready\n":
            await self._close_worker()
            code = (
                "docs_web_auth_required" if ready == b"auth_required\n" else "docs_web_unavailable"
            )
            raise DocsWebError(code, definitely_not_sent=True, diagnostic="worker_unavailable")

    @asynccontextmanager
    async def overlap_reconciliation_start(self):
        """Boot the local driver during the existing independent inventory read."""

        async def warm():
            async with self._lock:
                if self._process is not None and self._process.returncode is None:
                    return
                try:
                    await self._start_worker()
                except DocsWebError as exc:
                    # Report the original error on the first actual Docs read,
                    # not during the independent NotebookLM request.
                    self._warm_failure = exc
                except asyncio.CancelledError:
                    await self._close_worker()
                    raise
                except Exception:
                    await self._close_worker()
                    self._warm_failure = DocsWebError(
                        "docs_web_unavailable",
                        definitely_not_sent=True,
                        diagnostic="worker_unavailable",
                    )

        task = asyncio.create_task(warm())
        try:
            yield
        finally:
            if not task.done():
                task.cancel()
            with suppress(asyncio.CancelledError):
                await task
            self._warm_failure = None

    async def _run_script(self, file):
        async with self._lock:
            if self._warm_failure is not None:
                failure, self._warm_failure = self._warm_failure, None
                raise failure
            try:
                if self._process is None or self._process.returncode is not None:
                    await self._start_worker()
                self._process.stdin.write(f"{file}\n".encode())
                async with asyncio.timeout(75):
                    await self._process.stdin.drain()
                    output = await self._process.stdout.readline()
                if self._native_channel and output == b"channel_timeout\n":
                    raise TimeoutError
                if not output or (self._native_channel and output == b"channel_fault\n"):
                    await self._close_worker()
                    raise DocsWebError("docs_web_uncertain", diagnostic="save_bridge_failed")
                return output.decode("utf-8", errors="replace"), 0
            except OSError:
                await self._close_worker()
                raise DocsWebError("docs_web_uncertain", diagnostic="save_bridge_failed") from None
            except (TimeoutError, asyncio.CancelledError):
                await self._close_worker()
                raise

    async def _close_worker(self):
        process, self._process = self._process, None
        native, self._native_channel = self._native_channel, False
        if process is None:
            return
        process.stdin.close()
        try:
            # The native owner closes and reaps its child itself: allow
            # both bounded 4s shutdown stages before terminating that owner.
            async with asyncio.timeout(10 if native else 4):
                await process.wait()
        except TimeoutError:
            with suppress(ProcessLookupError):
                process.terminate()
            try:
                async with asyncio.timeout(4):
                    await process.wait()
            except TimeoutError:
                with suppress(ProcessLookupError):
                    process.kill()
                await process.wait()

    async def __aenter__(self):
        return self

    async def __aexit__(self, *_):
        await self.release()

    async def release(self):
        async with self._lock:
            await self._close_worker()


async def require_docs_ready(storage):
    """Probe the existing Docs landing page without publishing or creating a file."""
    client = BackgroundDocsTransport(storage)
    try:
        async with asyncio.timeout(30):
            if (await client.call("ping")).get("status") != "ready":
                raise DocsWebError("docs_web_unavailable")
    except TimeoutError:
        raise DocsWebError(
            "docs_web_unavailable", definitely_not_sent=True, diagnostic="worker_unavailable"
        ) from None
    finally:
        await client.release()


async def probe_docs_login(storage):
    """Report Docs readiness independently from the verified NotebookLM login."""
    try:
        await require_docs_ready(storage)
    except DocsWebError as error:
        return {
            "ready": False,
            "code": (
                "docs_web_auth_required"
                if error.code == "docs_web_auth_required"
                else "docs_web_unavailable"
            ),
        }
    return {"ready": True}
