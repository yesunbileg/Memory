# /// script
# requires-python = ">=3.12"
# dependencies = ["textual==8.2.8"]
# ///
"""AI Memory terminal client. Run with uv run mem.py."""

from __future__ import annotations

import argparse
import asyncio
import json
import math
import re
import sqlite3
import time
import tomllib
from collections import Counter
from collections.abc import Callable
from dataclasses import dataclass, field, replace
from datetime import datetime
from importlib.metadata import PackageNotFoundError
from importlib.metadata import version as distribution_version
from pathlib import Path
from typing import Any, ClassVar

from rich.console import Group, RenderableType
from rich.markdown import Markdown
from rich.text import Text
from rich.theme import Theme
from textual import events, on
from textual.app import App, ComposeResult, SuspendNotSupported
from textual.binding import Binding
from textual.containers import Horizontal, HorizontalScroll, Vertical, VerticalScroll
from textual.css.query import NoMatches
from textual.screen import ModalScreen
from textual.widgets import Button, ContentSwitcher, Input, Static

if __package__ == "ai_memory":
    from ._mem_backend import (
        Backend,
        BackendError,
        Citation,
        rust_progress_keys,
        rust_progress_payload,
    )
    from ._mem_flow import FlowCanvas, flow_status_labels
else:
    from mem_backend import (
        Backend,
        BackendError,
        Citation,
        rust_progress_keys,
        rust_progress_payload,
    )
    from mem_flow import FlowCanvas, flow_status_labels


def project_version(repo: Path | None) -> str:
    if repo is None:
        try:
            return distribution_version("ai-memory-archive")
        except PackageNotFoundError:
            return ""
    try:
        with (repo / "pyproject.toml").open("rb") as source:
            project = tomllib.load(source).get("project")
    except (OSError, ValueError):
        return ""
    version = project.get("version") if isinstance(project, dict) else None
    if isinstance(version, str) and re.fullmatch(r"[0-9][0-9A-Za-z.+!_-]{0,63}", version):
        return version
    return ""


# ───────────────── OpenCode "opencode" theme (dark) ─────────────────
BG, PANEL, ELEM = (10, 10, 10), (20, 20, 20), (30, 30, 30)
PROMPT_BG, BORDER, BORDER_DIM = (28, 28, 28), (72, 72, 72), (50, 50, 50)
TEXT, MUTED = (238, 238, 238), (128, 128, 128)
PEACH, BLUE, PURPLE = (250, 178, 131), (92, 156, 245), (157, 124, 216)
RED, ORANGE, GREEN = (224, 108, 117), (245, 167, 66), (127, 216, 143)
CYAN, YELLOW = (86, 182, 194), (229, 192, 123)
PROV = {"ChatGPT": GREEN, "Claude": ORANGE, "Gemini": CYAN, "Codex": BLUE, "OpenCode": PURPLE}
SPIN = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
WEB_PROVIDERS = ("ChatGPT", "Claude", "Gemini")
SYNC_PHASES = {
    "prepare": "Илгээх багцыг бэлтгэж байна",
    "reconcile": "Одоо байгаа эхийг тулгаж байна",
    "upload": "Шинэ хувилбарыг илгээж байна",
    "readiness": "Эх индексжихийг хүлээж байна",
    "cleanup": "Баталгаажуулж, хуучин хувилбарыг цэвэрлэж байна",
}
AUTO_SYNC_RETRY_DELAY = 60
ASK_ERROR_MESSAGES = {
    "archive_missing": "Архив байхгүй байна. /setup ажиллуулж архив болон NotebookLM-ээ тохируулна уу.",
    "not_configured": "NotebookLM тохируулаагүй байна. /setup ажиллуулна уу.",
    "auth_required": "NotebookLM-ийн нэвтрэлт дууссан. /login ажиллуулна уу.",
    "no_synced_sources": "NotebookLM-д ашиглах баталгаажсан эх сурвалж алга. /dashboard дээр синкийн төлөвийг шалгана уу.",
    "unverified_sources": "Эх сурвалжийг баталгаажуулж чадсангүй.",
}


def _payload_size(amount: int | float) -> str:
    for divisor, unit in ((1024**3, "GiB"), (1024**2, "MiB"), (1024, "KiB")):
        if amount >= divisor:
            return f"{amount / divisor:.1f} {unit}"
    if 0 < amount < 1:
        return "<1 B"
    return f"{amount:.0f} B"


def _upload_payload_line(
    activity: dict, label: str, byte_field: str, time_field: str
) -> str | None:
    amount, seconds = activity.get(byte_field), activity.get(time_field)
    if (
        type(amount) is int
        and 0 < amount <= 2**63 - 1
        and type(seconds) in (int, float)
        and 0 <= seconds <= 2**63 - 1
    ):
        if seconds == 0:
            # Acknowledged bytes remain valid even when the clock cannot measure elapsed time.
            return f"{label} · {_payload_size(amount)}"
        try:
            rate = amount / seconds
        except OverflowError:
            return None
        if math.isfinite(rate):
            return f"{label} · {_payload_size(amount)} · дундаж {_payload_size(rate)}/с"
    return None


def sync_progress_lines(activity: dict, *, show_batch: bool = True) -> list[str]:
    """Batch progress and confirmed application payload rate are independent."""
    lines = []
    if show_batch:
        done, total = activity.get("tasks_processed"), activity.get("tasks_total")
        if type(done) is int and type(total) is int and 0 <= done <= total and total > 0:
            lines.append(f"Багц · {done:,}/{total:,} боловсруулсан · {100 * done // total}%")
            completed = activity.get("tasks_completed")
            if type(completed) is int and 0 <= completed <= done:
                lines.append(f"Дууссан · {completed:,}/{total:,}")
        elif activity.get("phase") == "upload":
            lines.append("Багцын нийт хэмжээ тодорхойгүй")
    measures = (
        _upload_payload_line(activity, "Markdown", "upload_bytes_acknowledged", "upload_seconds"),
        _upload_payload_line(
            activity, "Docs", "docs_write_bytes_acknowledged", "docs_write_seconds"
        ),
    )
    lines.extend(measure for measure in measures if measure is not None)
    if show_batch and activity.get("phase") == "upload" and not any(measures):
        lines.append("Хурд · эхний баталгаажуулалт хүлээж байна")
    return lines


def _sync_phase_label(activity: dict, *, compact: bool = False) -> str:
    if compact:
        return {
            "prepare": "Бэлтгэж байна",
            "reconcile": "Тулгаж байна",
            "upload": "Илгээж байна",
            "readiness": "Индекс хүлээж байна",
            "cleanup": "Баталгаажуулж байна",
        }.get(activity.get("phase"), "Sync явагдаж байна")
    label = SYNC_PHASES.get(activity.get("phase"), "NotebookLM sync явагдаж байна")
    segment = activity.get("segment_id")
    return f"{segment} · {label}" if segment else label


def sync_phase_text(activity: dict) -> str:
    return " · ".join((_sync_phase_label(activity), *sync_progress_lines(activity)))


_SENSITIVE_SYNC_TEXT = (
    "Нууц утга илэрсэн тул синк саатлаа. Эхээсээ нууц утгыг арилгаад дахин импортлоно уу."
)


_DOCS_RECONCILIATION_TEXT = {
    "docs_web_uncertain": "Docs хадгалалтыг батлаагүй. /sync-ээр өмнөх бичилтийг шалгана уу.",
    "docs_web_reconciliation_required": (
        "Docs-ийн өмнөх бичилтийн бүртгэл хадгалагдсан. "
        "Google Docs дээрх хувилбарыг тулгана уу. Шалгалтаар батлагдаагүй бол дахин илгээхгүй."
    ),
}


def sync_failure_text(failure: dict) -> str:
    reason = failure.get("reason")
    if reason == "SensitiveData":
        segment = failure.get("segment_id")
        if isinstance(segment, str) and re.fullmatch(r"SEG-[0-9]{3,32}", segment):
            return f"{segment} · {_SENSITIVE_SYNC_TEXT}"
        return _SENSITIVE_SYNC_TEXT
    label = {
        "docs_web_not_sent": "Google Docs-д бичих хүсэлт эхлээгүй",
        **_DOCS_RECONCILIATION_TEXT,
        "docs_web_auth_required": "Google нэвтрэлтээ /login командаар шинэчилнэ үү",
        "remote_missing": "NotebookLM-д эх сурвалж олдсонгүй",
        "not_ready": "NotebookLM эхээ индексэлж дуусаагүй",
        "outbound_snapshot_conflict": (
            "Баталгаажуулсан хуулбар зөрсөн тул илгээгээгүй. Архивыг хэвээр үлдээсэн."
        ),
    }.get(reason, f"Синк саатсан · {reason or 'operation_failed'}")
    segment = failure.get("segment_id")
    return f"{segment} · {label}" if segment else label


def rgb(k: tuple[int, int, int]) -> str:
    return f"rgb({k[0]},{k[1]},{k[2]})"


def hx(k: tuple[int, int, int]) -> str:
    return "#{:02x}{:02x}{:02x}".format(*k)


def mix(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))


def tx(s: str, k=TEXT, bold: bool = False) -> Text:
    return Text(s, style=("bold " if bold else "") + rgb(k))


def message_markdown(text: str) -> Markdown:
    return Markdown(text, style=rgb(TEXT), hyperlinks=False)


def lr(left: Text, right: Text, w: int) -> Text:
    return Text.assemble(left, " " * max(1, w - left.cell_len - right.cell_len), right)


def clip(s: str, n: int) -> str:
    return s if len(s) <= n else s[: max(1, n - 1)] + "…"


def when_label(ts: float) -> tuple[str, str]:
    """(категори, цаг) — OpenCode-ийн sessions жагсаалт шиг өдрөөр бүлэглэнэ."""
    now = time.time()
    if not ts:
        return "Огноогүй", ""
    d, n = time.localtime(ts), time.localtime(now)
    day = (d.tm_year, d.tm_yday)
    hm = time.strftime("%H:%M", d)
    if day == (n.tm_year, n.tm_yday):
        return "Өнөөдөр", hm
    y = time.localtime(now - 86400)
    if day == (y.tm_year, y.tm_yday):
        return "Өчигдөр", hm
    return time.strftime("%Y-%m-%d", d), hm


# ───────────────── logo: OpenCode-ийн pixel фонтын кодчилол ─────────────────
GLYPHS = {
    "m": ["       ", "█▀▀▄▀▀▄", "█__█__█", "▀~~▀~~▀"],
    "e": ["    ", "█▀▀█", "█^^^", "▀▀▀▀"],
    "o": ["    ", "█▀▀█", "█__█", "▀▀▀▀"],
    "r": ["    ", "█▀▀▄", "█___", "▀   "],
    "y": ["    ", "█__█", "▀▄▄█", "▄▄▄▀"],
}


def _word(w: str) -> list[str]:
    return [" ".join(GLYPHS[c][r] for c in w) for r in range(4)]


def _logo_line(line: str, fg, bold: bool) -> Text:
    shadow = mix(BG, fg, 0.25)
    t = Text(no_wrap=True)
    st = "bold " if bold else ""
    for ch in line:
        if ch == "_":
            t.append(" ", style=f"{st}{rgb(fg)} on {rgb(shadow)}")
        elif ch == "^":
            t.append("▀", style=f"{st}{rgb(fg)} on {rgb(shadow)}")
        elif ch == "~":
            t.append("▀", style=f"{st}{rgb(shadow)}")
        elif ch == ",":
            t.append("▄", style=f"{st}{rgb(shadow)}")
        else:
            t.append(ch, style=f"{st}{rgb(fg)}")
    return t


def logo_text(width: int) -> Text:
    if width < 40:
        return Text.assemble(("mem", rgb(MUTED)), ("ory", "bold " + rgb(TEXT)), justify="center")
    left, right = _word("mem"), _word("ory")
    rows = [
        Text.assemble(_logo_line(left_row, MUTED, False), " ", _logo_line(right_row, TEXT, True))
        for left_row, right_row in zip(left, right, strict=True)
    ]
    out = Text("\n").join(rows)
    out.justify = "center"
    return out


# ───────────────── өгөгдөл ─────────────────
@dataclass
class Chat:
    id: str
    ai: str
    title: str
    ts: float
    message_count: int
    account: str = ""
    platform: str = ""
    revision: int = 0
    project: str = ""
    created_at: str | None = None
    updated_at: str | None = None
    local: bool = True
    nb: str = "pending"
    parts: tuple[int, int] = (0, 0)
    error: str = ""
    prog: float = 0.0
    messages: list[tuple[str, str]] | None = None

    @property
    def fully_synced(self) -> bool:
        return self.nb == "done" or (self.nb == "running" and self.parts[0] == self.parts[1] > 0)


# ───────────────── командууд ─────────────────
@dataclass
class Cmd:
    name: str
    title: str
    desc: str
    category: str
    aliases: tuple[str, ...] = ()
    key: str = ""


COMMANDS = [
    Cmd("dashboard", "Хяналтын самбар", "Receiver, NotebookLM, pipeline, үйл явдал", "Санах ой"),
    Cmd("chats", "Чатуудын архив", "Архивын чат хайж унших", "Санах ой", ("archive",)),
    Cmd(
        "reader",
        "Бүтэн дэлгэцийн уншигч",
        "Сонгосон архивын чатыг бүтэн дэлгэцээр унших",
        "Санах ой",
    ),
    Cmd("sources", "Ишлэлүүд", "Хариултын эх мессежийг нээх", "Санах ой", (), "ctrl+o"),
    Cmd("chatgpt", "ChatGPT чатууд", "ChatGPT-ийн чатуудын tab", "Provider"),
    Cmd("claude", "Claude чатууд", "Claude-ийн чатуудын tab", "Provider"),
    Cmd("gemini", "Gemini чатууд", "Gemini-ийн чатуудын tab", "Provider"),
    Cmd("codex", "Codex чатууд", "Codex-ийн чатуудын tab", "Provider"),
    Cmd("opencode", "OpenCode чатууд", "OpenCode-ийн чатуудын tab", "Provider"),
    Cmd("provider", "Provider сонгох", "Архивын шүүлтүүр", "Provider", ("providers",)),
    Cmd("connect", "Холболт", "Extension, Google Docs, NotebookLM", "Холболт", ("status",)),
    Cmd("setup", "NotebookLM тохируулах", "Notebook үүсгэх эсвэл бэлэн notebook холбох", "Холболт"),
    Cmd("login", "Google-д нэвтрэх", "NotebookLM ба Docs-д нэг Brave нэвтрэлт ашиглах", "Холболт"),
    Cmd("docs-connect", "Google Docs холбох", "Brave-ийн Docs нэвтрэлтийг ашиглах", "Холболт"),
    Cmd("check", "Холболт шалгах", "Алхам алхмаар шалгана", "Холболт"),
    Cmd("flow", "Ажлын урсгал", "Архиваас NotebookLM хүрэх урсгал", "Санах ой"),
    Cmd("sync", "Архив sync хийх", "Архивын өөрчлөлтийг NotebookLM рүү илгээнэ", "Sync"),
    Cmd(
        "auto",
        "Автомат sync",
        "Архивын өөрчлөлтийг илгээнэ · /auto on|off",
        "Sync",
    ),
    Cmd("stop", "Ажил зогсоох", "Идэвхтэй sync, шалгалт эсвэл асуултыг зогсоох", "Sync"),
    Cmd("help", "Тусламж", "Товчлуур, командууд", "Систем"),
    Cmd("exit", "Гарах", "mem-ээс гарна", "Систем", ("quit",)),
]


HELP_SHORTCUTS = (
    ("ctrl+p", "командын цонх"),
    ("ctrl+o", "хариултын ишлэл нээх"),
    ("PgUp / PgDn", "унших хэсгийг гүйлгэх"),
    ("ctrl+x", "идэвхтэй ажил зогсоох"),
    ("↑ ↓", "provider tab дээр чат сонгох"),
    ("ctrl+w", "Төлөвөөс буцах"),
    ("ctrl+c ×2", "гарах"),
    ("esc", "цонх хаах / буцах"),
)
HELP_SHORTCUT_TITLE = "Товчлуур"
HELP_NOTE = "Mouse: tab, мөр, товч, hint, статус мөр бүрийг товшиж болно."


def find_cmd(name: str) -> Cmd | None:
    name = name.lower().lstrip("/")
    return next((c for c in COMMANDS if c.name == name or name in c.aliases), None)


# ───────────────── жижиг clickable widget-үүд ─────────────────
class Click(Static):
    def __init__(self, content: Text, cb: Callable[[], None] | None = None, **kw: Any) -> None:
        super().__init__(content, **kw)
        self.cb = cb

    def on_click(self, event: events.Click) -> None:
        if self.cb:
            event.stop()
            self.cb()
            self.app.call_after_refresh(self.app._refocus)


class Hint(Click):
    """`key  label` — OpenCode-ийн footer hint. Товшиж болно."""

    def __init__(
        self, key: str, label: str, cb: Callable[[], None] | None = None, **kw: Any
    ) -> None:
        super().__init__(
            Text.assemble(
                (key, rgb(TEXT)), (" " + label if label else "", rgb(MUTED)), no_wrap=True
            ),
            cb,
            **kw,
        )


def fit_dialog(screen: ModalScreen, cols: int, top_divisor: int) -> int:
    width, height = screen.app.size
    top = max(1, height // top_divisor) if height >= 16 else 0
    dlg = screen.query_one("#dlg")
    dlg.styles.width = min(cols, max(1, width - 4))
    dlg.styles.margin = (top, 0, 0, 0)
    return height - top


# ───────────────── жагсаалтын мөр ─────────────────
@dataclass
class Opt:
    value: Any
    title: str
    desc: str = ""
    desc_color: tuple = MUTED
    category: str = ""
    footer: str = ""
    footer_color: tuple = MUTED
    glyph: tuple[str, tuple] | None = None
    disabled: bool = False


class Row(Static):
    """Dialog болон slash-popup-ийн мөр. Идэвхтэй мөр = peach дэвсгэр, бараан текст."""

    def __init__(self, owner: Any, idx: int, opt: Opt) -> None:
        super().__init__("", classes="row")
        self.owner, self.idx, self.opt = owner, idx, opt
        self.active = False
        self.marked = False

    def on_mount(self) -> None:
        self.paint()

    def on_resize(self, event: events.Resize) -> None:
        self.paint()

    def paint(self) -> None:
        o, a = self.opt, self.active
        fg = BG if a else TEXT
        mu = BG if a else MUTED
        w = max(20, (self.size.width or 58) - 2)
        left = Text(no_wrap=True, overflow="ellipsis")
        if getattr(self.owner, "markable", False):
            left.append(
                "◼ " if self.marked else "◻ ",
                style=rgb(BG if a else (PEACH if self.marked else BORDER)),
            )
        if o.glyph:
            left.append(o.glyph[0] + " ", style=rgb(BG if a else o.glyph[1]))
        left.append(o.title, style=("bold " if a else "") + rgb(fg if not o.disabled else mu))
        if o.desc:
            left.append("  " + o.desc, style=rgb(BG if a else o.desc_color))
        right = Text(o.footer, style=rgb(BG if a else o.footer_color), no_wrap=True)
        room = max(4, w - right.cell_len - 1)
        if left.cell_len > room:
            left.truncate(room, overflow="ellipsis")
        self.update(lr(left, right, w))

    def set_active(self, on: bool) -> None:
        if self.active != on:
            self.active = on
            self.set_class(on, "active")
            self.paint()

    def on_mouse_move(self, event: events.MouseMove) -> None:
        if not self.opt.disabled:
            self.owner.hover(self.idx)

    def on_click(self, event: events.Click) -> None:
        event.stop()
        if not self.opt.disabled:
            self.owner.pick(self.idx)


# ───────────────── dialog-ууд ─────────────────
class DialogSelect(ModalScreen):
    """OpenCode-ийн DialogSelect: гарчиг, хайлт, ангилал, мөр, footer hint. Mouse + keyboard."""

    BINDINGS: ClassVar[list[Binding]] = [
        Binding("up", "move(-1)", show=False),
        Binding("down", "move(1)", show=False),
        Binding("pageup", "move(-8)", show=False),
        Binding("pagedown", "move(8)", show=False),
        Binding("escape", "close", show=False),
        Binding("tab", "mark", show=False),
        Binding("enter", "enter", show=False),
    ]

    def __init__(
        self,
        title: str,
        options: list[Opt] | Callable[[], list[Opt]],
        *,
        size: int = 60,
        multi: bool = False,
        marks: set | None = None,
        placeholder: str = "Хайх",
        searchable: bool = True,
        hints: list[tuple[str, str, Callable]] | None = None,
        current: Any = None,
        query: str = "",
        empty: str = "Үр дүн олдсонгүй",
        fallback: bool = True,
    ) -> None:
        super().__init__()
        self.dtitle, self.size_cols = title, size
        self.options = options if callable(options) else None
        self.opts_all = options() if callable(options) else options
        self.markable = multi
        self.multi = multi
        self.marks: set = set(marks or ())
        self.placeholder, self.searchable = placeholder, searchable
        self.hint_spec = hints or []
        self.current, self.qtext, self.empty, self.fallback = current, query, empty, fallback
        self.shown: list[Opt] = []
        self.rows: list[Row] = []
        self.active = -1

    def compose(self) -> ComposeResult:
        with Vertical(id="dlg"):
            with Horizontal(id="dhead"):
                yield Static(Text(self.dtitle, style="bold " + rgb(TEXT)), id="dtitle")
                yield Click(tx("esc", MUTED), self.action_close, id="desc")
            if self.searchable:
                yield SearchInput(
                    value=self.qtext, placeholder=self.placeholder, id="dsearch", compact=True
                )
            yield VerticalScroll(id="dlist")
            yield Static(id="dnote")
            with Horizontal(id="dhints"):
                for key, label, fn in self.hint_spec:
                    yield Hint(key, label, (lambda f=fn: f(self)))

    def on_mount(self) -> None:
        self.fit()
        if not self.hint_spec:
            self.query_one("#dhints").display = False
        self.rebuild()
        if self.searchable:
            self.query_one("#dsearch", Input).focus()

    def on_resize(self, event: events.Resize) -> None:
        if self.is_mounted:
            self.fit()

    def fit(self) -> None:
        height = fit_dialog(self, self.size_cols, 8)
        chrome = 5 + (2 if self.searchable else 0) + (2 if self.hint_spec else 0)
        self.query_one("#dlist").styles.max_height = max(2, height - chrome)

    def refresh_live(self) -> None:
        if self.options is None or not self.query("#dlist"):
            return
        options = self.options()
        if options != self.opts_all:
            selected = self.current_opt()
            self.current = selected.value if selected else self.current
            self.opts_all = options
            self.marks.intersection_update(o.value for o in options)
            self.rebuild()

    # — жагсаалт —
    def rebuild(self) -> None:
        q = self.qtext.strip().casefold()
        self.shown = [
            o
            for o in self.opts_all
            if not q or q in f"{o.title} {o.desc} {o.category} {o.footer}".casefold()
        ]
        box = self.query_one("#dlist", VerticalScroll)
        box.remove_children()
        widgets: list[Any] = []
        self.rows, last = [], None
        for i, o in enumerate(self.shown):
            if o.category and o.category != last and not q:
                widgets.append(Static(Text(o.category, style="bold " + rgb(PURPLE)), classes="cat"))
                last = o.category
            r = Row(self, i, o)
            r.marked = o.value in self.marks
            self.rows.append(r)
            widgets.append(r)
        if widgets:
            box.mount(*widgets)
        self.query_one("#dnote", Static).update(tx(self.empty, MUTED) if not self.shown else "")
        self.active = -1
        start = next(
            (i for i, o in enumerate(self.shown) if o.value == self.current and not o.disabled),
            None,
        )
        if start is None:
            start = next((i for i, o in enumerate(self.shown) if not o.disabled), -1)
        self.call_after_refresh(lambda: self.set_active(start, scroll=True))

    def set_active(self, i: int, scroll: bool = False) -> None:
        if not (0 <= i < len(self.rows)):
            return
        if 0 <= self.active < len(self.rows):
            self.rows[self.active].set_active(False)
        self.active = i
        self.rows[i].set_active(True)
        if scroll:
            self.rows[i].scroll_visible(animate=False)

    def hover(self, idx: int) -> None:
        if idx != self.active:
            self.set_active(idx)

    def action_move(self, d: int) -> None:
        n = len(self.rows)
        if not n:
            return
        if abs(d) == 1:
            i = self.active
            for _ in range(n):
                i = (i + d) % n
                if not self.shown[i].disabled:
                    break
        else:
            i = max(0, min(n - 1, self.active + d))
        self.set_active(i, scroll=True)

    def current_opt(self) -> Opt | None:
        return self.shown[self.active] if 0 <= self.active < len(self.shown) else None

    # — үйлдэл —
    def pick(self, idx: int) -> None:
        if not (0 <= idx < len(self.shown)):
            return
        if self.multi:
            self.set_active(idx)
            self.toggle(idx)
        else:
            self.dismiss(("pick", self.shown[idx].value))

    def toggle(self, idx: int) -> None:
        v = self.shown[idx].value
        self.marks.symmetric_difference_update({v})
        self.rows[idx].marked = v in self.marks
        self.rows[idx].paint()

    def action_mark(self) -> None:
        if self.markable and 0 <= self.active < len(self.rows):
            i = self.active
            self.toggle(i)
            if i + 1 < len(self.rows):
                self.set_active(i + 1, scroll=True)

    def mark_all(self) -> None:
        vals = {o.value for o in self.shown if not o.disabled}
        if vals <= self.marks:
            self.marks -= vals
        else:
            self.marks |= vals
        for r in self.rows:
            r.marked = r.opt.value in self.marks
            r.paint()

    def action_close(self) -> None:
        self.dismiss(None)

    @on(Input.Changed, "#dsearch")
    def _changed(self, e: Input.Changed) -> None:
        self.qtext = e.value
        self.rebuild()

    def confirm(self) -> None:
        if self.multi:
            picked = [o.value for o in self.opts_all if o.value in self.marks]
            if not picked and self.fallback and (o := self.current_opt()):
                picked = [o.value]
            self.dismiss(("ok", picked))
        elif o := self.current_opt():
            self.dismiss(("pick", o.value))

    def action_enter(self) -> None:
        self.confirm()

    @on(Input.Submitted, "#dsearch")
    def _submitted(self, e: Input.Submitted) -> None:
        self.confirm()


class JobDialog(ModalScreen):
    """Sync / шалгалтын явц. Esc дарвал арын горимд үргэлжилнэ."""

    BINDINGS: ClassVar[list[Binding]] = [Binding("escape,enter,q", "close", show=False)]

    def __init__(self, get_job: Callable[[], Any]) -> None:
        super().__init__()
        self.get_job = get_job
        self._native_frame_request = None
        self._native_frame = None
        self._native_frame_busy = False
        self._native_frame_disabled = False

    def compose(self) -> ComposeResult:
        with Vertical(id="dlg"):
            with Horizontal(id="dhead"):
                yield Static(id="dtitle")
                yield Click(tx("esc", MUTED), self.action_close, id="desc")
            with VerticalScroll(classes="dialog-scroll"):
                yield Static(id="jbody")
            yield Static(id="jbar")
            with Horizontal(classes="nb-actions"):
                yield Button("Зогсоох", id="job-stop", compact=True)
                yield Button("Нэвтрэх", id="job-login", compact=True)
                yield Button("Нуух", id="job-close", compact=True)

    def on_mount(self) -> None:
        self.fit()
        self.query_one(".dialog-scroll").focus()
        self.set_interval(1 / 12, self.refresh_job)
        self.refresh_job()

    def on_resize(self, event: events.Resize) -> None:
        if self.is_mounted:
            self.fit()

    def fit(self) -> None:
        height = fit_dialog(self, 78, 6)
        self.query_one(".dialog-scroll").styles.max_height = max(2, height - 8)

    def _current_sync_frame(self, job, width: int) -> dict | None:
        if (
            self._native_frame_disabled
            or getattr(self.app.backend, "rust_progress_bin", None) is not None
            or getattr(job, "kind", "") not in ("sync", "auto")
            or not 30 <= width <= 160
            or len(job.steps) > 16
        ):
            return None
        steps = []
        for step in job.steps:
            progress = rust_progress_payload(step.progress)
            # Unknown numeric input retains the original complete Python view.
            if len(progress) != len(rust_progress_keys(step.progress)):
                return None
            steps.append(
                {
                    "state": step.state,
                    "label_cells": tx(step.label).cell_len,
                    "detail_cells": tx(step.detail).cell_len,
                    "phase_detail": bool(progress.get("phase"))
                    and step.detail == _sync_phase_label(step.progress),
                    "metrics": progress,
                }
            )
        request = {
            "version": 1,
            "width": width,
            "status": job.status,
            "auth_required": job.error_code == "auth_required",
            "steps": steps,
        }
        if request == self._native_frame_request:
            return self._native_frame
        if not self._native_frame_busy:
            self._native_frame_busy = True
            self.run_worker(
                self._load_sync_frame(request), group="sync-render", exit_on_error=False
            )
        return None

    async def _load_sync_frame(self, request: dict) -> None:
        from ai_memory.rust_terminal_session import render_sync_frame

        try:
            frame = await asyncio.to_thread(render_sync_frame, request)
            if frame is not None:
                self._native_frame_request = request
                self._native_frame = frame
            else:
                self._native_frame_disabled = True
        finally:
            self._native_frame_busy = False

    def refresh_job(self) -> None:
        job = self.get_job()
        if job is None:
            return
        fitted = min(78, max(1, self.app.size.width - 4))
        w = max(30, (self.query_one("#dlg").size.width or fitted - 4) - 4)
        native = self._current_sync_frame(job, w)
        frame = SPIN[int(time.monotonic() * 12) % len(SPIN)]
        self.query_one("#dtitle", Static).update(Text(job.title, style="bold " + rgb(TEXT)))
        rows: list[Text] = [Text("")]
        stopping = job.status == "stopping"
        for index, s in enumerate(job.steps):
            layout = native["steps"][index] if native is not None else None
            state = s.state if layout is None else layout["state"]
            stopping_step = (
                stopping and state == "running" if layout is None else layout["hide_detail"]
            )
            g = {
                "pending": ("·", MUTED),
                "running": ("–", MUTED) if stopping_step else (frame, BLUE),
                "done": ("✔", GREEN),
                "fail": ("✕", RED),
                "skip": ("–", MUTED),
            }[state]
            left = Text.assemble(
                (g[0] + " ", rgb(g[1])),
                (s.label, rgb(TEXT if state in ("running", "done", "fail") else MUTED)),
            )
            detail = "" if stopping_step else s.detail
            if layout is not None and (phase := layout["phase"]):
                # The segment label is kept in the UI owner, never in the worker.
                segment = s.progress.get("segment_id")
                detail = f"{segment} · {phase}" if segment else phase
            right = tx(detail, RED if state == "fail" else MUTED)
            split = (
                bool(right) and left.cell_len + right.cell_len + 2 > w
                if layout is None
                else layout["gap"] is None
            )
            if split:
                rows.extend((left, Text.assemble("  ", right)))
            elif layout is not None:
                rows.append(Text.assemble(left, " " * layout["gap"], right))
            else:
                rows.append(lr(left, right, w))
            if not stopping:
                metrics = (
                    self.app.project_sync_progress(s.progress, show_batch=state == "running")
                    if layout is None
                    else layout["metrics"]
                )
                rows.extend(tx(f"  {metric}", BLUE) for metric in metrics)
        if job.notes:
            rows.append(Text(""))
            rows.extend(job.notes)
        self.query_one("#jbody", Static).update(Text("\n").join(rows))
        if native is None:
            completed = sum(s.state == "done" for s in job.steps)
            label = {
                "running": "Ажиллаж байна",
                "done": "Дууссан",
                "partial": "Дахин илгээх ажил үлдсэн",
                "failed": "Алдаа гарлаа",
                "cancelled": "Зогсоосон",
                "stopping": "Зогсоож байна…",
            }[job.status]
            active = job.status in ("running", "stopping")
            stop_disabled = stopping
            done_style = job.status == "done"
            login = job.status == "failed" and job.error_code == "auth_required"
            count = (completed, len(job.steps)) if job.status == "running" else None
            close_label = "Нуух" if active else "Хаах"
        else:
            label = native["banner"]
            active = native["show_elapsed"]
            stop_disabled = native["stop_disabled"]
            done_style = native["done_style"]
            login = native["login"]
            count = native["step_count"]
            close_label = native["close"]
        if job.status == "partial" and job.partial_label:
            label = job.partial_label
        if active:
            label += f" · {int(time.monotonic() - job.started)}с"
        if count is not None:
            label += f" · {count[0]}/{count[1]} алхам"
        bar = tx(label, GREEN if done_style else TEXT)
        self.query_one("#jbar", Static).update(bar)
        self.query_one("#job-stop", Button).display = active if native is None else native["stop"]
        self.query_one("#job-stop", Button).disabled = stop_disabled
        self.query_one("#job-login", Button).display = login
        close = self.query_one("#job-close", Button)
        label = close_label
        if str(close.label) != label:
            close.label = label

    @on(Button.Pressed)
    def choose(self, event: Button.Pressed) -> None:
        if event.button.id == "job-stop":
            self.app.stop_job()
        elif event.button.id == "job-login":
            self.dismiss(None)
            self.app.call_after_refresh(lambda: self.app.open_notebook_form("login"))
        else:
            self.action_close()

    def action_close(self) -> None:
        self.dismiss(None)


class DialogInfo(ModalScreen):
    BINDINGS: ClassVar[list[Binding]] = [Binding("escape,enter,q", "close", show=False)]

    def __init__(
        self,
        title: str,
        body_fn: Callable[[int], Text],
        hints: list[tuple[str, str, Callable]] | None = None,
        size: int = 72,
    ) -> None:
        super().__init__()
        self.dtitle, self.body_fn, self.hint_spec, self.size_cols = (
            title,
            body_fn,
            hints or [],
            size,
        )

    def compose(self) -> ComposeResult:
        with Vertical(id="dlg"):
            with Horizontal(id="dhead"):
                yield Static(Text(self.dtitle, style="bold " + rgb(TEXT)), id="dtitle")
                yield Click(tx("esc", MUTED), self.action_close, id="desc")
            with VerticalScroll(classes="dialog-scroll"):
                yield Static(id="ibody")
            with Horizontal(id="dhints"):
                for key, label, fn in self.hint_spec:
                    yield Hint(key, label, (lambda f=fn: f(self)))

    def on_mount(self) -> None:
        self.fit()
        self.query_one(".dialog-scroll").focus()
        self.set_interval(1.0, self.refresh_body)
        self.refresh_body()

    def on_resize(self, event: events.Resize) -> None:
        if self.is_mounted:
            self.fit()
            self.call_after_refresh(self.refresh_body)

    def fit(self) -> None:
        height = fit_dialog(self, self.size_cols, 6)
        self.query_one("#dhints").display = bool(self.hint_spec)
        footer = 2 if self.hint_spec else 0
        self.query_one(".dialog-scroll").styles.max_height = max(2, height - 5 - footer)

    def refresh_body(self) -> None:
        w = max(30, (self.query_one("#dlg").size.width or 70) - 4)
        self.query_one("#ibody", Static).update(self.body_fn(w))

    def action_close(self) -> None:
        self.dismiss(None)


class HelpDialog(DialogInfo):
    def refresh_body(self) -> None:
        # The initial general dialog fallback width is calculated before CSS
        # layout. Estimate its width after both pairs of horizontal padding
        # so opening Help does not start an unnecessary intermediate frame.
        fitted = min(self.size_cols, max(1, self.app.size.width - 4))
        actual = self.query_one("#dlg").size.width or fitted - 4
        self.query_one("#ibody", Static).update(self.body_fn(max(30, actual - 4)))


class NotebookDialog(ModalScreen[str]):
    BINDINGS = [Binding("escape", "cancel", show=False)]

    def __init__(self, details: Callable[[], tuple[Text, bool]]) -> None:
        super().__init__()
        self.details = details
        self.configured = None

    ACTIONS = (
        ("login", "Google нэвтрэх", True),
        ("docs-connect", "Docs идэвхжүүлэх", True),
        ("check", "Шалгах", True),
        ("flow", "Урсгал", True),
        ("create", "Notebook үүсгэх", False),
        ("attach", "Бэлэн notebook", False),
    )

    def compose(self) -> ComposeResult:
        with Vertical(id="dlg"):
            yield Static("Холболт", classes="nb-heading")
            with VerticalScroll(id="nb-scroll"):
                yield Static(classes="nb-text")
            with Horizontal(classes="nb-actions"):
                for action, label, _ in self.ACTIONS:
                    yield Button(label, id=action, compact=True)

    def on_mount(self) -> None:
        self.fit()
        self.refresh_live()

    def refresh_live(self) -> None:
        content = self.query(".nb-text")
        if not content:
            return
        body, configured = self.details()
        content.first(Static).update(body)
        if configured != self.configured:
            self.configured = configured
            for action, _, requires_configured in self.ACTIONS:
                self.query_one(f"#{action}", Button).display = configured == requires_configured
            first_action = "login" if configured else "create"
            self.query_one(f"#{first_action}", Button).focus(scroll_visible=False)

    def on_resize(self, event: events.Resize) -> None:
        if self.query("#nb-scroll"):
            self.fit()

    def fit(self) -> None:
        height = fit_dialog(self, 68, 6)
        actions = self.query_one(".nb-actions")
        narrow = self.size.width < 62
        actions.set_class(narrow, "nb-grid")
        self.query_one("#docs-connect", Button).label = (
            "Docs sync" if narrow else "Docs идэвхжүүлэх"
        )
        self.query_one("#nb-scroll").styles.max_height = max(3, height - (8 if narrow else 6))

    @on(Button.Pressed)
    def choose(self, event: Button.Pressed) -> None:
        self.dismiss(event.button.id)

    def action_cancel(self) -> None:
        self.dismiss(None)


class NotebookForm(ModalScreen[dict[str, str]]):
    BINDINGS = [Binding("escape", "cancel", show=False)]
    TITLES = {
        "create": "Notebook үүсгэх",
        "attach": "Бэлэн notebook холбох",
        "login": "Google-д Brave-ээр нэвтрэх",
    }

    def __init__(self, mode: str, account: str = "") -> None:
        super().__init__()
        self.mode, self.account = mode, account

    def compose(self) -> ComposeResult:
        with Vertical(id="dlg"):
            yield Static(self.TITLES[self.mode], classes="nb-heading")
            with VerticalScroll(id="nb-scroll"):
                yield Static(
                    "Brave-д NotebookLM болон Docs ашигладаг Google аккаунтаараа нэвтэрнэ. Memory нэг нэвтрэлтийг хоёуланд нь ашиглана.",
                    classes="nb-text",
                )
                if self.mode != "login":
                    heading = (
                        "Notebook-ийн нэр"
                        if self.mode == "create"
                        else "Notebook-ийн линк эсвэл ID"
                    )
                    yield Static(heading, classes="nb-field")
                    yield Input(
                        "AI Memory" if self.mode == "create" else "",
                        placeholder=(
                            "Notebook-ийн нэр"
                            if self.mode == "create"
                            else "https://notebooklm.google.com/notebook/…"
                        ),
                        id="nb-value",
                        max_length=150 if self.mode == "create" else 512,
                    )
                yield Static("Brave профайл · сонголтоор", classes="nb-field")
                yield Input(placeholder="Жишээ нь Profile 1", id="nb-profile", max_length=256)
                yield Static("Google имэйл · сонголтоор", classes="nb-field")
                yield Input(
                    self.account,
                    placeholder="Нэг профайлд олон аккаунттай бол",
                    id="nb-account",
                    max_length=256,
                )
            yield Static("", id="nb-validation", classes="nb-text")
            with Horizontal(classes="nb-actions"):
                label = {"login": "Нэвтрэх", "create": "Үүсгэх", "attach": "Холбох"}[self.mode]
                yield Button(label, id="nb-submit", compact=True)
                yield Button("Буцах", id="nb-cancel", compact=True)

    def on_mount(self) -> None:
        self.fit()
        self.query_one(Input).focus(scroll_visible=False)

    def on_resize(self, event: events.Resize) -> None:
        if self.is_mounted:
            self.fit()

    def fit(self) -> None:
        height = fit_dialog(self, 68, 6)
        self.query_one("#nb-scroll").styles.max_height = max(3, height - 7)

    @on(Button.Pressed)
    def choose(self, event: Button.Pressed) -> None:
        if event.button.id == "nb-cancel":
            self.dismiss(None)
        else:
            self.submit()

    @on(Input.Submitted)
    def submit(self) -> None:
        fields = {
            "profile": self.query_one("#nb-profile", Input).value.strip(),
            "account": self.query_one("#nb-account", Input).value.strip(),
        }
        if self.mode != "login":
            field = self.query_one("#nb-value", Input)
            if not field.value.strip():
                self.query_one("#nb-validation", Static).update(tx("Талбарыг бөглөнө үү.", RED))
                field.focus()
                return
            fields.update(mode=self.mode, value=field.value.strip())
        self.dismiss(fields)

    @on(Input.Changed, "#nb-value")
    def clear_validation(self) -> None:
        self.query_one("#nb-validation", Static).update("")

    def action_cancel(self) -> None:
        self.dismiss(None)


# ───────────────── slash autocomplete popup ─────────────────
class Popup(VerticalScroll, can_focus=False):
    markable = False
    multi = False

    def __init__(self) -> None:
        super().__init__(id="popup")
        self.display = False
        self.rows: list[Row] = []
        self.items: list[Opt] = []
        self.active = 0
        self.on_pick: Callable[[Opt], None] | None = None

    def show(self, items: list[Opt], region: Any, on_pick: Callable[[Opt], None]) -> None:
        self.on_pick = on_pick
        self.items = items
        self.remove_children()
        self.rows = [Row(self, i, o) for i, o in enumerate(items)]
        self.mount(*self.rows)
        h = min(len(items), 8)
        self.styles.height = h
        self.styles.width = region.width
        self.styles.offset = (region.x, max(0, region.y - h))
        self.display = True
        self.active = 0
        self.call_after_refresh(lambda: self.set_active(0))

    def hide(self) -> None:
        self.display = False
        self.items, self.rows = [], []

    @property
    def is_open(self) -> bool:
        return bool(self.display and self.items)

    def set_active(self, i: int) -> None:
        if not self.rows:
            return
        i %= len(self.rows)
        self.rows[self.active % len(self.rows)].set_active(False)
        self.active = i
        self.rows[i].set_active(True)
        self.rows[i].scroll_visible(animate=False)

    def move(self, d: int) -> None:
        if self.rows:
            self.set_active(self.active + d)

    def hover(self, idx: int) -> None:
        if idx != self.active:
            self.set_active(idx)

    def pick(self, idx: int) -> None:
        if self.on_pick and 0 <= idx < len(self.items):
            self.on_pick(self.items[idx])

    def chosen(self) -> Opt | None:
        return self.items[self.active] if 0 <= self.active < len(self.items) else None


# ───────────────── prompt ─────────────────
class PromptInput(Input):
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("up", "p_up", show=False),
        Binding("down", "p_down", show=False),
        Binding("pageup", "p_page(-1)", show=False),
        Binding("pagedown", "p_page(1)", show=False),
        Binding("tab", "p_tab", show=False),
        Binding("escape", "p_esc", show=False),
        Binding("enter", "p_enter", show=False),
    ]

    def __init__(self, prompt: Prompt, **kw: Any) -> None:
        super().__init__(**kw)
        self.prompt = prompt

    def action_p_up(self) -> None:
        self.prompt.kb_up()

    def action_p_down(self) -> None:
        self.prompt.kb_down()

    def action_p_page(self, direction: int) -> None:
        app = self.app
        if app.popup.is_open:
            app.popup.move(direction * 8)
        else:
            app.scroll_content(direction)

    def action_p_tab(self) -> None:
        self.prompt.kb_tab()

    def action_p_esc(self) -> None:
        self.prompt.kb_esc()

    def action_p_enter(self) -> None:
        self.prompt.kb_enter()


class Edge(Static):
    """Prompt-ийн доод ирмэг: `╹▀▀▀▀`."""

    def __init__(self) -> None:
        super().__init__("", classes="pedge")
        self.color = BLUE

    def on_resize(self, event: events.Resize) -> None:
        self.paint()

    def paint(self) -> None:
        w = self.size.width or 40
        self.update(
            Text.assemble(
                ("╹", rgb(self.color)), ("▀" * max(0, w - 1), rgb(PROMPT_BG)), no_wrap=True
            )
        )


class Prompt(Vertical):
    """Команд ба асуулт хоёрыг нэг дор авдаг prompt (OpenCode-ийн prompt-той адил)."""

    def __init__(self, pid: str) -> None:
        super().__init__(id=pid, classes="prompt")
        self.history: list[str] = []
        self.hist_i = -1

    def compose(self) -> ComposeResult:
        with Vertical(classes="pbox"):
            yield PromptInput(
                self,
                placeholder="NotebookLM-ээс асуух…",
                compact=True,
                classes="pinput",
            )
            with Horizontal(classes="pmeta"):
                yield Static(tx("NotebookLM", BLUE, True))
        yield Edge()
        with Horizontal(classes="pfoot"):
            yield Static(Text(""), classes="pstatus")
            with Horizontal(classes="phints"):
                yield Hint("Ctrl+O", "ишлэл", self.app.cmd_sources, classes="source-hint")
                yield Hint("Ctrl+P", "команд", self.app.cmd_palette)
        yield Static(Text(""), classes="ptransfer")

    def on_mount(self) -> None:
        self.refresh_meta()

    # — харагдац —
    def refresh_meta(self) -> None:
        app = self.app
        self.query_one(".source-hint", Hint).display = self.id == "p-home" and bool(
            app.ask_citations()
        )

    def refresh_status(self) -> None:
        app = self.app
        st = self.query_one(".pstatus", Static)
        transfer = self.query_one(".ptransfer", Static)
        metrics = []
        job = app.job
        active_job = job is not None and job.status in ("running", "stopping")
        active = active_job or bool(app.sync_activity)
        has_source_hint = self.query_one(".source-hint").display
        crowded = app.size.width < 54 and has_source_hint
        st.display = not crowded or active
        self.query_one(".pfoot").set_class(crowded and active, "stacked")

        def phase_label(progress: dict, reserved: int = 0) -> str:
            full = _sync_phase_label(progress)
            # Sidebar and shortcut hints change during layout. Keep the phase
            # visible from the first render, even if st.size is still stale.
            if (
                has_source_hint
                or app.size.width < 75
                or Text(full).cell_len + reserved > st.size.width
            ):
                return _sync_phase_label(progress, compact=True)
            return full

        if active_job:
            frame = SPIN[int(time.monotonic() * 12) % len(SPIN)]
            done = sum(1 for s in job.steps if s.state in ("done", "skip", "fail"))
            elapsed = int(time.monotonic() - job.started)
            step = next((s for s in job.steps if s.state == "running"), None)
            suffix = f" · {elapsed}с"
            detail = (
                phase_label(step.progress, Text(f"{frame} {suffix}").cell_len)
                if step and step.progress
                else step.detail
                if step
                else ""
            )
            label = detail or f"{job.title} · {done}/{len(job.steps)}"
            if step:
                metrics = app.project_sync_progress(step.progress)
            if job.status == "stopping":
                label = "Зогсоож байна…"
                metrics = []
            st.update(
                Text.assemble(
                    (frame + " ", rgb(BLUE)),
                    (f"{label}{suffix}", rgb(TEXT)),
                )
            )
        elif app.sync_activity:
            st.update(tx(phase_label(app.sync_activity), BLUE))
            metrics = app.project_sync_progress(app.sync_activity)
        else:
            st.update(tx(app.archive_state, MUTED))
        transfer.display = bool(metrics)
        if metrics:
            transfer.update(tx("\n".join(metrics), BLUE))

    @property
    def inp(self) -> PromptInput:
        return self.query_one(PromptInput)

    def focus_input(self) -> None:
        self.screen.set_focus(self.inp, scroll_visible=False)

    # — popup —
    def update_popup(self, value: str) -> None:
        popup = self.app.popup
        if not value.startswith("/") or " " in value:
            popup.hide()
            return
        q = value[1:].lower()
        items = [
            Opt(c.name, ("/" + c.name).ljust(15), c.desc, MUTED)
            for c in COMMANDS
            if not q or q in c.name or any(q in a for a in c.aliases) or q in c.title.lower()
        ]
        if not items:
            popup.hide()
            return
        popup.show(items, self.region, self._popup_pick)

    def _popup_pick(self, opt: Opt) -> None:
        self.app.popup.hide()
        self.inp.value = ""
        self.app.run_cmd(opt.value, "")

    @on(Input.Changed)
    def _changed(self, e: Input.Changed) -> None:
        e.stop()
        self.update_popup(e.value)

    # — товчлуурууд —
    def kb_up(self) -> None:
        if self.app.popup.is_open:
            self.app.popup.move(-1)
        elif self.app.route == "prov" and not self.inp.value:
            self.app.prov_move(-1)
        elif self.history:
            self.hist_i = min(len(self.history) - 1, self.hist_i + 1)
            self.inp.value = self.history[-1 - self.hist_i]
            self.inp.cursor_position = len(self.inp.value)

    def kb_down(self) -> None:
        if self.app.popup.is_open:
            self.app.popup.move(1)
        elif self.app.route == "prov" and not self.inp.value:
            self.app.prov_move(1)
        elif self.hist_i >= 0:
            self.hist_i -= 1
            self.inp.value = self.history[-1 - self.hist_i] if self.hist_i >= 0 else ""
            self.inp.cursor_position = len(self.inp.value)

    def kb_tab(self) -> None:
        popup = self.app.popup
        if popup.is_open and (o := popup.chosen()):
            self.inp.value = f"/{o.value} "
            self.inp.cursor_position = len(self.inp.value)
            popup.hide()
        else:
            self.app.screen.focus_next()

    def kb_esc(self) -> None:
        if self.app.popup.is_open:
            self.app.popup.hide()
        elif self.inp.value:
            self.inp.value = ""
        else:
            self.app.on_escape()

    def kb_enter(self) -> None:
        app, popup = self.app, self.app.popup
        text = self.inp.value.strip()
        if popup.is_open and (o := popup.chosen()):
            popup.hide()
            self.inp.value = ""
            app.run_cmd(o.value, "")
            return
        if not text:
            if app.route == "prov" and app.size.width < 100:
                app.show_chat(app.sel.get(app.cur_prov), dialog=True)
            return
        self.history.append(text)
        self.hist_i = -1
        self.inp.value = ""
        if text.startswith("/"):
            name, _, args = text[1:].partition(" ")
            app.run_cmd(name, args.strip())
        else:
            app.ask(text)


# ───────────────── tab bar ─────────────────
class Tab(Static):
    def __init__(self, route: str, title: str, active: bool) -> None:
        label = Text(no_wrap=True, overflow="ellipsis")
        label.append(title, style=("bold " if active else "") + rgb(TEXT if active else MUTED))
        super().__init__(label, classes="tab" + (" active" if active else ""))
        self.route = route

    def on_click(self, event: events.Click) -> None:
        event.stop()
        if event.button == 1:
            self.app.nav_tab(self.route)
            self.app.call_after_refresh(self.app._refocus)


# ───────────────── мессежийн блокууд ─────────────────
class UserBlock(Static):
    def __init__(
        self, body: RenderableType, color=BLUE, cited: bool = False, label: Text | None = None
    ) -> None:
        if isinstance(body, str):
            body = tx(body)
        super().__init__(
            Group(label, body) if label else body, classes="ublock" + (" cited" if cited else "")
        )
        if not cited:
            self.styles.border_left = ("heavy", hx(color))


class AiBlock(Static):
    def __init__(self, body: RenderableType, cited: bool = False) -> None:
        super().__init__(body, classes="ablock" + (" cited" if cited else ""))


class SourceRow(Static):
    def __init__(self, citation: Citation) -> None:
        ok = bool(citation.message_id or citation.passage)
        prefix = f"↳ #{citation.number:04d} · " if citation.message_id else "↳ Ишлэл · "
        t = Text.assemble(
            (prefix, rgb(GREEN if ok else MUTED)),
            (citation.label, rgb(TEXT if ok else MUTED)),
            (" · хуучин хувилбар", rgb(YELLOW)) if citation.stale else "",
            no_wrap=True,
            overflow="ellipsis",
        )
        super().__init__(t, classes="srow" + ("" if ok else " dim"))
        self.citation = citation

    def on_click(self, event: events.Click) -> None:
        event.stop()
        self.app.open_citation(self.citation)


class Panel(Static):
    def __init__(self, color=BLUE, **kw: Any) -> None:
        super().__init__("", classes="panel", **kw)
        self.styles.border_left = ("heavy", hx(color))


class ChatList(VerticalScroll):
    """Provider tab-ын чатуудын жагсаалт (OpenCode-ийн sessions мөртэй адил). ↑↓ + mouse."""

    markable = False
    multi = False

    def __init__(self, **kw: Any) -> None:
        super().__init__(**kw)
        self.rows: list[Row] = []
        self.items: list[Opt] = []
        self.active = -1
        self.on_select: Callable[[Any, bool], None] | None = None

    def set_items(self, opts: list[Opt], active_value: Any) -> None:
        if (
            opts == self.items
            and 0 <= self.active < len(opts)
            and opts[self.active].value == active_value
        ):
            return
        self.items = opts
        self.remove_children()
        widgets: list[Any] = []
        self.rows, last = [], None
        for i, o in enumerate(opts):
            if o.category and o.category != last:
                widgets.append(Static(Text(o.category, style="bold " + rgb(PURPLE)), classes="cat"))
                last = o.category
            r = Row(self, i, o)
            self.rows.append(r)
            widgets.append(r)
        if widgets:
            self.mount(*widgets)
        self.active = -1
        idx = next((i for i, o in enumerate(opts) if o.value == active_value), 0 if opts else -1)
        self.call_after_refresh(lambda: self._activate(idx))

    def _activate(self, i: int) -> None:
        if not (0 <= i < len(self.rows)):
            return
        if 0 <= self.active < len(self.rows):
            self.rows[self.active].set_active(False)
        self.active = i
        self.rows[i].set_active(True)
        self.rows[i].scroll_visible(animate=False)

    def hover(self, idx: int) -> None:
        pass

    def pick(self, idx: int) -> None:
        self.choose(idx, True)
        self.app.call_after_refresh(self.app._refocus)

    def choose(self, idx: int, click: bool) -> None:
        if 0 <= idx < len(self.items):
            self._activate(idx)
            if self.on_select:
                self.on_select(self.items[idx].value, click)

    def move(self, d: int) -> None:
        if self.rows:
            self.choose(max(0, min(len(self.rows) - 1, max(self.active, 0) + d)), False)


class ChatDialog(ModalScreen):
    """Нарийн terminal-д чатыг бүтэн дэлгэцээр уншина."""

    BINDINGS: ClassVar[list[Binding]] = [Binding("escape,q", "close", show=False)]

    def __init__(self, chat: Chat, cite: int = 0) -> None:
        super().__init__()
        self.chat, self.cite = chat, cite

    def compose(self) -> ComposeResult:
        with Vertical(id="cdlg"):
            with Horizontal(id="dhead"):
                yield Static(
                    Text(clip(self.chat.title, 40), style="bold " + rgb(TEXT)), id="dtitle"
                )
                yield Click(tx("esc", MUTED), self.action_close, id="desc")
            yield VerticalScroll(id="cmsgs")

    def on_mount(self) -> None:
        ws, cited = self.app.chat_widgets(self.chat, self.cite)
        content = self.query_one("#cmsgs", VerticalScroll)
        content.mount(*ws)
        content.focus()
        if cited is not None:
            self.set_timer(0.25, lambda: cited.scroll_visible(animate=True))

    def refresh_live(self) -> None:
        if titles := self.query("#dtitle"):
            title = titles.first(Static)
            busy = self.app.archive_error_code == "archive_busy"
            title.update(
                tx(
                    "Өмнөх · " + clip(self.chat.title, 28) if busy else clip(self.chat.title, 40),
                    YELLOW if busy else TEXT,
                    True,
                )
            )
        current = self.app.chat(self.chat.id)
        if current != replace(self.chat, messages=None) and self.query("#cmsgs"):
            self.run_worker(self.reload(current), group="chat-dialog", exclusive=True)

    async def reload(self, current: Chat | None) -> None:
        generation = self.app.archive_generation
        try:
            messages = (
                await asyncio.to_thread(self.app.backend.messages, current.id) if current else []
            )
        except BackendError:
            return
        if (
            not self.is_mounted
            or generation != self.app.archive_generation
            or self.app.chat(self.chat.id) != current
        ):
            return
        content = self.query_one("#cmsgs", VerticalScroll)
        scroll_y = content.scroll_y
        await content.remove_children()
        if current is None:
            await content.mount(Static(tx("Чат архиваас олдсонгүй.", MUTED)))
            return
        self.chat = replace(current, messages=messages)
        self.query_one("#dtitle", Static).update(tx(clip(current.title, 40), TEXT, True))
        widgets, _ = self.app.chat_widgets(self.chat, self.cite)
        await content.mount(*widgets)
        self.call_after_refresh(lambda: content.scroll_to(y=scroll_y, animate=False))

    def action_close(self) -> None:
        self.dismiss(None)


# ───────────────── ажил (sync, шалгалт) ─────────────────
@dataclass
class Step:
    label: str
    state: str = "pending"  # pending | running | done | fail | skip
    detail: str = ""
    progress: dict = field(default_factory=dict)


@dataclass
class Job:
    title: str
    steps: list[Step] = field(default_factory=list)
    status: str = "running"
    error_code: str = ""
    partial_label: str = ""
    notes: list[Text] = field(default_factory=list)
    started: float = field(default_factory=time.monotonic)
    automatic: bool = False
    progress_generation: int | None = None
    kind: str = ""


class SearchInput(Input):
    """Dialog-ийн хайлт: ctrl+a = бүгдийг сонгох (Input-ийн home-ыг дарна)."""

    BINDINGS: ClassVar[list[Binding]] = [Binding("ctrl+a", "all", show=False)]

    def action_all(self) -> None:
        fn = getattr(self.screen, "mark_all", None)
        if fn:
            fn()


# ───────────────── апп ─────────────────
class Mem(App):
    TITLE = "mem"
    ENABLE_COMMAND_PALETTE = False
    CSS = """
    Screen { background: #0a0a0a; layers: base popup; color: #eeeeee; }
    * { scrollbar-background: #0a0a0a; scrollbar-background-hover: #0a0a0a; scrollbar-background-active: #0a0a0a;
        scrollbar-color: #2a2a2a; scrollbar-color-hover: #484848; scrollbar-color-active: #808080;
        scrollbar-size-vertical: 1; scrollbar-size-horizontal: 0; }
    #tabs, #views, #statusbar { layer: base; }
    #tabs { height: 1; overflow-y: hidden; }
    .tab { width: auto; max-width: 28; height: 1; padding: 0 1; color: #808080; }
    .tab:hover { background: #141414; }
    .tab.active { background: #1e1e1e; color: #eeeeee; }
    #views { height: 1fr; }
    #statusbar { height: 1; padding: 0 2; }
    #statusbar > Click, #statusbar > Static { width: auto; height: 1; margin-right: 3; }
    #statusbar > #sb-fill { width: 1fr; margin-right: 0; }
    #statusbar.compact > #sb-prov, #statusbar.compact > #sb-ver { display: none; }

    #home { height: 1fr; }
    #ask-main { width: 1fr; align-horizontal: center; }
    #home.empty #ask-main { align-vertical: middle; }
    #home.empty #msgs, #home.empty #sidebar { display: none; }
    #logo { display: none; width: 100%; max-width: 75; height: auto; margin-bottom: 1; text-align: center; }
    #home.empty #logo { display: block; }
    #notice { width: 100%; max-width: 75; height: auto; max-height: 2; margin-bottom: 1; text-align: center; }
    #p-home { padding: 0 2; }
    #home.empty #p-home { max-width: 75; padding: 0; }

    .prompt { height: auto; }
    .pbox { height: auto; background: #1c1c1c; border-left: heavy #5c9cf5; padding: 1 2 0 2; }
    PromptInput.pinput { height: 1; border: none; padding: 0; background: transparent; color: #eeeeee; }
    PromptInput.pinput:focus { background: transparent; border: none; }
    PromptInput.pinput > .input--placeholder { color: #808080; }
    PromptInput.pinput > .input--cursor { background: #eeeeee; color: #0a0a0a; text-style: none; }
    PromptInput.pinput > .input--selection { background: #484848; }
    .pmeta { height: 2; padding-top: 1; }
    .pmeta > * { width: auto; height: 1; }
    #views.tiny .pbox { padding-left: 1; padding-right: 1; }
    #views.tiny .phints > Hint { margin-left: 1; }
    .pedge { height: 1; }
    .pfoot { height: 1; }
    .pfoot.stacked { layout: vertical; height: 2; }
    .pstatus { width: 1fr; height: 1; }
    .ptransfer { width: 1fr; height: auto; display: none; }
    .phints { width: auto; height: 1; }
    .phints > Hint { width: auto; margin-left: 2; }

    #msgs { height: 1fr; padding: 0 2; }
    #sidebar { width: 40; height: 100%; background: #141414; padding: 1 2; }
    #views.narrow #sidebar { display: none; }
    .ublock { background: #141414; padding: 1 2; margin-top: 1; height: auto; }
    .ublock.cited { background: #1e1e1e; border-left: heavy #fab283; }
    .ablock { padding: 0 0 0 3; margin-top: 1; height: auto; }
    .ablock.cited { background: #1e1e1e; border-left: heavy #fab283; padding-left: 2; }
    .srow { height: 1; padding: 0 0 0 0; }
    .srow:hover { background: #141414; }
    .chead { height: auto; margin-top: 1; }
    .chactions { height: 1; margin-top: 1; }
    .chactions > Hint { width: auto; margin-right: 3; }

    #dash { height: 1fr; }
    #d-body { height: 1fr; padding: 1 2 0 2; }
    #d-head { height: 1; margin-bottom: 1; }
    .row2 { height: auto; }
    .row2 > .panel { width: 1fr; margin-right: 1; }
    .row2 > .panel:last-child { margin-right: 0; }
    .panel { background: #141414; padding: 1 2; height: auto; margin-bottom: 1; }
    #views.narrow .row2 { layout: vertical; }
    #views.narrow .row2 > .panel { width: 100%; margin-right: 0; }
    #p-dash { padding: 0 2; }

    DialogSelect, JobDialog, DialogInfo, ChatDialog, NotebookDialog, NotebookForm {
        align: center top; background: #000000 60%;
    }
    #cdlg { width: 96%; height: 90%; margin-top: 1; background: #141414; padding: 1 2; }
    #cmsgs { height: 1fr; }
    #prov { height: 1fr; }
    #prov-body { height: 1fr; }
    #plist-card { width: 46; background: #141414; padding: 1 1 0 2; }
    #plist-head { height: 1; }
    #pfilters { height: 1; margin: 1 0 0 0; }
    #pfilters > Click { width: auto; margin-right: 2; }
    #plist { height: 1fr; margin-top: 0; }
    #pread-card { width: 1fr; padding: 0 2; }
    #pmsgs { height: 1fr; }
    #p-prov { padding: 0 2; }
    #views.narrow #pread-card { display: none; }
    #views.narrow #plist-card { width: 100%; }
    .row:hover { background: #1e1e1e; }
    .row.active, .row.active:hover { background: #fab283; }
    #dlg { background: #141414; height: auto; max-height: 92%; padding: 1 2 1 2; }
    DialogInfo #dlg { max-height: 100%; }
    #dhead { height: 1; }
    #dtitle { width: 1fr; }
    #desc { width: auto; }
    #dsearch, SearchInput { height: 1; border: none; padding: 0; background: transparent; margin-top: 1; color: #eeeeee; }
    #dsearch:focus { background: transparent; border: none; }
    #dsearch > .input--placeholder { color: #808080; }
    #dsearch > .input--cursor { background: #eeeeee; color: #0a0a0a; text-style: none; }
    #dlist, .dialog-scroll { height: auto; margin-top: 1; }
    .cat { height: 1; margin-top: 1; }
    .row { height: 1; padding: 0 1; }
    .row.active { background: #fab283; }
    #dnote { height: auto; }
    #dhints { height: auto; margin-top: 1; }
    #dhints > Hint { width: auto; margin-right: 3; }
    NotebookDialog #dlg, NotebookForm #dlg { max-height: 100%; }
    .nb-heading { height: 1; text-style: bold; }
    #nb-scroll { height: auto; margin-top: 1; }
    .nb-text, .nb-field { height: auto; }
    #nb-validation { color: #e06c75; }
    #nb-scroll Input {
        height: 1; border: none; border-left: solid #484848;
        background: #1c1c1c; padding: 0 1;
    }
    #nb-scroll Input:focus { border-left: solid #fab283; }
    .nb-actions { height: 2; margin-top: 1; }
    .nb-actions Button {
        height: 1; width: auto; min-width: 0; padding: 0 1; margin-right: 1;
        border: none; background: #303030; color: #eeeeee;
    }
    NotebookDialog .nb-actions.nb-grid {
        layout: grid; grid-size: 2; grid-rows: 1; grid-gutter: 1 1; height: 3;
    }
    NotebookDialog .nb-actions.nb-grid Button { width: 1fr; margin-right: 0; }
    .nb-actions Button:focus { background: #fab283; color: #0a0a0a; }
    #ibody, #jbody, #jbar { height: auto; }
    #popup { layer: popup; background: #1e1e1e; height: auto; }

    Toast { background: #141414; color: #eeeeee; border: none; border-left: heavy #56b6c2; border-right: heavy #56b6c2;
            padding: 0 1; width: auto; max-width: 60; }
    Toast.-warning { border-left: heavy #f5a742; border-right: heavy #f5a742; }
    Toast.-error { border-left: heavy #e06c75; border-right: heavy #e06c75; }
    Toast .toast--title { display: none; }
    """
    BINDINGS: ClassVar[list[Binding]] = [
        Binding("ctrl+p", "palette", show=False, priority=True),
        Binding("ctrl+o", "sources", show=False, priority=True),
        Binding("ctrl+w", "close_current", show=False, priority=True),
        Binding("ctrl+x", "stop", show=False, priority=True),
        Binding("ctrl+c", "ctrl_c", show=False, priority=True),
    ]

    def __init__(self, backend: Backend | None = None) -> None:
        super().__init__()
        self._help_frames: dict[int, Text] = {}
        self.console.push_theme(
            Theme(
                {
                    "markdown.h2": f"bold underline {hx(TEXT)}",
                    "markdown.h3": f"bold {hx(TEXT)}",
                    "markdown.h4": f"italic {hx(TEXT)}",
                    "markdown.h6": hx(TEXT),
                }
            )
        )
        self.backend = backend if backend is not None else Backend()
        self._native_handoff: dict | None = None
        self.display_version = project_version(self.backend.repo)
        self.chats: list[Chat] = []
        self._flow_archive_counts: tuple[list[Chat], dict[str, int]] | None = None
        self.chat_index: dict[str, Chat] = {}
        self.available_providers = list(WEB_PROVIDERS)
        self.providers = set(WEB_PROVIDERS)
        self.scope_selected = False
        self.account_counts: dict[str, int] = {}
        self.archive_status: dict[str, Any] = {}
        self.sync_activity: dict[str, Any] = {}
        self._rust_progress_cache: dict[tuple, list[str]] = {}
        self._rust_progress_busy = False
        self._rust_progress_unavailable = False
        self.connection_status: dict[str, Any] = {}
        self.notebook_status: dict[str, Any] = {}
        self.notebook_check_busy = False
        self.last_notebook_check: dict[str, Any] = {}
        self.docs_login_status: dict[str, Any] = {}
        self.archive_error = ""
        self.archive_error_code = ""
        self.archive_loading = True
        self.archive_stamp = None
        self.archive_lock = asyncio.Lock()
        self.auto_sync = False
        self.auto_sync_preference: bool | None = None
        self.sync_timer_active = False
        self.auto_sync_due: float | None = None
        self.auto_retry_after = 0.0
        self.reader_key: tuple[str, int, Citation | None] | None = None
        self.archive_generation = 0
        self.archive_identity = None
        self.ask_messages: list[dict] = []
        self.ask_worker = None
        self.ask_block: AiBlock | None = None
        self.ask_reply_scroll = False
        self.job_worker = None
        self.cur_prov = "ChatGPT"
        self.sel: dict[str, str] = {}
        self.pfilter = "all"
        self.cite_id: str | None = None
        self.citation: Citation | None = None
        self.route, self.prev_route = "home", "home"
        self.job: Job | None = None
        self.spin = 0
        self.quit_armed = 0.0
        self.events: list[tuple[str, float, str]] = []
        self.popup = Popup()

    @property
    def archive_state(self) -> str:
        if self.archive_loading:
            return "Архив уншиж байна…"
        if self.archive_error_code == "archive_missing":
            return "Архивын файл олдсонгүй"
        if self.archive_error_code == "archive_busy" and self.archive_status:
            return "Архив завгүй · өмнөх мэдээлэл"
        if self.archive_error:
            return "Архив · алдаа"
        return f"SQLite · {len(self.chats)} чат"

    def archive_signature(self) -> tuple:
        stamps = []
        db = self.backend.db
        for path in (
            db,
            db.with_name(db.name + "-wal"),
            db.with_name(db.name + ".sync-progress.json"),
        ):
            try:
                st = path.stat()
                stamps.append((st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns))
            except OSError:
                stamps.append(None)
        return tuple(stamps)

    @staticmethod
    def _archive_identity(stamp: tuple) -> tuple[int, int] | None:
        return stamp[0][:2] if stamp[0] is not None else None

    def _clear_archive(self) -> None:
        self.archive_generation += 1
        if self.job and self.job.progress_generation is not None:
            # The previous child may still be settling a provider mutation.
            # Keep its job occupied, but do not show its counters on this archive.
            for step in self.job.steps:
                step.progress = {}
            if self.job.steps:
                self.job.steps[-1].detail = "Архив солигдсон"
        self.workers.cancel_group(self, "reader")
        self.workers.cancel_group(self, "answers")
        if isinstance(self.screen, ChatDialog):
            self.screen.dismiss()
        self.reader_key = None
        self.cite_id = self.citation = None
        self.sel.clear()
        self.chats.clear()
        self._flow_archive_counts = None
        self.chat_index.clear()
        self.account_counts.clear()
        self.available_providers = list(WEB_PROVIDERS)
        if not self.scope_selected:
            self.providers = set(self.available_providers)
        self.archive_status = {}
        self.sync_activity = {}
        self.connection_status = {}
        self.notebook_status = {}
        self.notebook_check_busy = False
        self.last_notebook_check = {}
        self.docs_login_status = {}
        self.auto_sync = False
        self.auto_sync_preference = None
        self.auto_sync_due = None
        self.auto_retry_after = 0.0
        self.ask_messages.clear()
        self.ask_worker = self.ask_block = None
        self.ask_reply_scroll = False
        self.q("#home").add_class("empty")
        self.q("#msgs").remove_children()
        self.q("#pmsgs").remove_children()

    async def refresh_archive(self, force: bool = False) -> bool:
        async with self.archive_lock:
            stamp = self.archive_signature()
            if not force and stamp == self.archive_stamp:
                return not self.archive_error
            identity = self._archive_identity(stamp)
            replaced = identity != self.archive_identity
            if replaced:
                self._clear_archive()
                self.archive_identity = identity
                self.archive_loading = True
                self.refresh_all()
            old_ids = set(self.chat_index)
            had_snapshot = not self.archive_loading
            try:
                snapshot = await asyncio.to_thread(self.backend.snapshot)
                if self._archive_identity(self.archive_signature()) != identity:
                    self._clear_archive()
                    self.archive_identity = None
                    self.archive_stamp = None
                    self.archive_loading = True
                    self.refresh_all()
                    return False
            except BackendError as error:
                if self.archive_error != str(error):
                    self.note("ERR", "Архив · " + error.code)
                self.archive_error = str(error)
                self.archive_error_code = error.code
                if (
                    error.code == "archive_busy"
                    and self._archive_identity(self.archive_signature()) == identity
                ):
                    stamp = None
                elif not replaced:
                    self._clear_archive()
            else:
                visible_id = self.sel.get(self.cur_prov)
                previous = self.chat_index.get(visible_id) if visible_id else None
                self.chats = [Chat(**row) for row in snapshot["chats"]]
                self._flow_archive_counts = None
                self.chat_index = {chat.id: chat for chat in self.chats}
                if visible_id and self.chat_index.get(visible_id) != previous:
                    self.reader_key = None
                accounts: dict[str, set[str]] = {}
                for chat in self.chats:
                    accounts.setdefault(chat.ai, set()).add(chat.account)
                self.account_counts = {name: len(ids) for name, ids in accounts.items()}
                names = set(accounts)
                self.available_providers = list(dict.fromkeys((*WEB_PROVIDERS, *sorted(names))))
                if not self.scope_selected:
                    self.providers = set(self.available_providers)
                self.archive_status = snapshot["status"]
                self.sync_activity = snapshot.get("sync_activity") or {}
                self.auto_sync = snapshot.get("auto_sync", False)
                self.auto_sync_preference = snapshot["auto_sync_preference"]
                self.auto_sync_due = snapshot.get("auto_sync_due")
                self.last_notebook_check = snapshot.get("notebook_identity", {})
                if (
                    self.notebook_status.get("id")
                    and "notebook_id" in snapshot
                    and self.notebook_status["id"] != snapshot["notebook_id"]
                ):
                    self.notebook_status = {}
                    self.notebook_check_busy = False
                    self.docs_login_status = {}
                connection = snapshot["connection"]
                if (
                    connection.get("state") == "configured"
                    and self.connection_status.get("transport") == "http"
                    and connection.get("port") == self.connection_status.get("port")
                    and connection.get("connection_file")
                    == self.connection_status.get("connection_file")
                ):
                    connection["state"] = self.connection_status.get("state", "configured")
                self.connection_status = connection
                self.archive_error = ""
                self.archive_error_code = ""
                added = len(self.chat_index.keys() - old_ids)
                if had_snapshot and added:
                    self.note("NEW", f"Архивт {added} шинэ чат нэмэгдлээ")
            self.archive_stamp = stamp
            self.archive_loading = False
            self.refresh_all()
            self.poll_auto_sync()
            return not self.archive_error

    def poll_archive(self) -> None:
        if self.archive_lock.locked():
            return
        active = bool(self.sync_activity)
        if active or self.archive_signature() != self.archive_stamp:
            self.run_worker(self.refresh_archive(force=active), group="archive")
        else:
            self.poll_auto_sync()

    def poll_auto_sync(self) -> None:
        if (
            not self.auto_sync
            or self.sync_timer_active
            or self.auto_sync_due is None
            or self.auto_sync_due > time.time()
            or time.monotonic() < self.auto_retry_after
            or self.archive_error
            or self.docs_auto_auth_hold()
            or self.sync_activity
            or self._exit
            or not self.is_running
            or (self.job and self.job.status in {"running", "stopping"})
            or isinstance(self.screen, JobDialog)
            or any(worker.group == "auto-setting" for worker in self.workers)
        ):
            return
        if (self.notebook_status.get("error") or {}).get(
            "code"
        ) == "auth_required" or self.notebook_status.get("can_write") is False:
            return
        self.start_job("auto")

    def chat(self, cid: str) -> Chat | None:
        return self.chat_index.get(cid)

    def scoped(self) -> list[Chat]:
        return [c for c in self.chats if c.ai in self.providers]

    def stats(self, *, all_chats: bool = False) -> dict[str, int]:
        cs = self.chats if all_chats else self.scoped()
        return {
            "total": len(cs),
            "inbox": sum(not c.local for c in cs),
            "local": sum(c.local for c in cs),
            "syncable": sum(c.local and c.message_count > 0 for c in cs),
            "failed": sum(c.nb == "failed" for c in cs),
            "done": sum(c.fully_synced for c in cs),
        }

    def note(self, kind: str, msg: str) -> None:
        self.events.insert(0, (kind, time.time(), msg))
        del self.events[12:]

    def toast(self, msg: str, kind: str = "information") -> None:
        self.notify(msg, severity=kind, timeout=4)

    def q(self, selector: str, widget_type: Any = None) -> Any:
        base = self.screen_stack[0]
        return base.query_one(selector, widget_type) if widget_type else base.query_one(selector)

    @property
    def prompts(self) -> list[Prompt]:
        return list(self.screen_stack[0].query(Prompt))

    # ───── layout ─────
    def compose(self) -> ComposeResult:
        yield HorizontalScroll(id="tabs")
        with ContentSwitcher(initial="home", id="views"):
            with Horizontal(id="home", classes="empty"):
                with Vertical(id="ask-main"):
                    yield Static(Text(""), id="logo")
                    yield Click(Text(""), self.run_notice, id="notice")
                    yield VerticalScroll(id="msgs")
                    yield Prompt("p-home")
                yield Static(Text(""), id="sidebar")
            with Vertical(id="prov"):
                with Horizontal(id="prov-body"):
                    with Vertical(id="plist-card"):
                        yield Static(Text(""), id="plist-head")
                        with Horizontal(id="pfilters"):
                            yield Click(Text(""), lambda: self.set_filter("all"), id="pf-all")
                            yield Click(Text(""), lambda: self.set_filter("wait"), id="pf-wait")
                            yield Click(Text(""), lambda: self.set_filter("done"), id="pf-done")
                        yield ChatList(id="plist")
                    with Vertical(id="pread-card"):
                        yield VerticalScroll(id="pmsgs")
                yield Prompt("p-prov")
            with Vertical(id="dash"):
                with VerticalScroll(id="d-body"):
                    yield Static(Text(""), id="d-head")
                    with Horizontal(classes="row2"):
                        yield Panel(CYAN, id="d-recv")
                        yield Panel(PEACH, id="d-nb")
                    with Horizontal(classes="row2"):
                        yield Panel(BLUE, id="d-flow")
                        yield Panel(PURPLE, id="d-feed")
                yield Prompt("p-dash")
        with Horizontal(id="statusbar"):
            yield Click(Text(""), self.cmd_connect, id="sb-conn")
            yield Click(Text(""), self.cmd_provider, id="sb-prov")
            yield Static(Text(""), id="sb-fill")
            yield Static(Text(""), id="sb-auto")
            label = f"mem {self.display_version}" if self.display_version else "mem"
            yield Static(tx(label, MUTED), id="sb-ver")
        yield self.popup

    def project_sync_progress(self, activity: dict, *, show_batch: bool = True) -> list[str]:
        """Use cached verified Rust metrics; never block UI or open another archive."""
        if (
            not activity
            or self._rust_progress_unavailable
            or not getattr(self.backend, "rust_progress_bin", None)
        ):
            return sync_progress_lines(activity, show_batch=show_batch)
        payload = rust_progress_payload(activity)
        # Unrecognized presentation values must use the existing Python view.
        key = (tuple(payload.items()), show_batch)
        eligible = len(payload) == len(rust_progress_keys(activity))
        cached = self._rust_progress_cache.get(key)
        if cached is not None and eligible:
            return cached
        expected = sync_progress_lines(activity, show_batch=show_batch)
        if not self._rust_progress_busy and eligible:
            self._rust_progress_busy = True
            self.run_worker(
                self._fill_rust_progress(key, payload, show_batch, expected),
                group="rust-progress",
                exit_on_error=False,
            )
        return expected

    async def _fill_rust_progress(
        self, key: tuple, payload: dict, show_batch: bool, expected: list[str]
    ) -> None:
        try:
            rendered = await asyncio.to_thread(
                self.backend.render_rust_progress, payload, show_batch=show_batch
            )
            if rendered != expected:
                self._rust_progress_unavailable = True
                return
            if len(self._rust_progress_cache) >= 24:
                self._rust_progress_cache.pop(next(iter(self._rust_progress_cache)))
            self._rust_progress_cache[key] = rendered
        finally:
            self._rust_progress_busy = False

    def on_mount(self) -> None:
        self.refresh_all()
        self._apply_size(self.size.width, self.size.height)
        self.set_interval(1 / 12, self._tick)
        self.set_interval(3, self.poll_archive)
        self.set_interval(10, self.poll_connection)
        self.set_interval(60, self.poll_notebook)
        self.run_worker(self.load_initial_status(), group="archive")
        self.call_after_refresh(self._refocus)
        self.q("#plist", ChatList).on_select = self.on_list_pick

    async def load_initial_status(self) -> None:
        self.sync_timer_active = await asyncio.to_thread(self.backend.background_sync_timer_active)
        available = await self.refresh_archive(force=True)
        ticket, self._native_handoff = self._native_handoff, None
        if available and ticket is not None:
            from ai_memory.tui_handoff import guard_handoff

            try:
                await asyncio.to_thread(guard_handoff, self.backend.db, ticket)
            except (OSError, ValueError, RuntimeError, sqlite3.Error, RecursionError):
                self.toast("Archive or configuration changed; action not run.", "warning")
            else:
                # No startup retry: consume the terminal submission once, only
                # after both initialization and archive verification succeed.
                text = ticket["input"]
                if type(text) is dict:
                    guard = json.dumps(
                        [ticket["dev"], ticket["ino"], text["settings"]], separators=(",", ":")
                    )
                    self.start_job("setup", dict(text["setup"], native_guard=guard))
                elif text == "/palette":
                    self.action_palette()
                elif text.startswith("/"):
                    name, _, args = text[1:].partition(" ")
                    self.run_cmd(name, args.strip())
                elif text:
                    self.ask(text)
        elif ticket is not None:
            self.toast("Archive unavailable; action not run.", "warning")
        if available:
            self.poll_notebook()

    def on_resize(self, event: events.Resize) -> None:
        self._apply_size(event.size.width, event.size.height)
        self.call_after_refresh(self.refresh_all)

    def _apply_size(self, w: int, h: int) -> None:
        try:
            views = self.q("#views", ContentSwitcher)
            views.set_class(w < 100, "narrow")
            views.set_class(w < 48, "tiny")
            self.q("#statusbar").set_class(w < 78, "compact")
        except NoMatches:
            pass

    def _tick(self) -> None:
        # Timers can still fire while Textual is unmounting the prompt widgets.
        if self._exit or not self.is_running:
            return
        self.spin += 1
        active_job = self.job and self.job.status in ("running", "stopping")
        if not isinstance(self.screen, ModalScreen) and (active_job or self.spin % 12 == 0):
            for p in self.prompts:
                p.refresh_status()
        if self.route == "home" and self.spin % 3 == 0 and self.ask_worker and self.ask_block:
            self.ask_block.update(self.ai_text(self.ask_messages[-1]))

    def poll_notebook(self) -> None:
        if (
            not self.archive_status.get("notebook_configured")
            or self.archive_error
            or self.sync_activity
            or (self.job and self.job.status in {"running", "stopping"})
            or any(worker.group == "notebook-status" for worker in self.workers)
        ):
            return
        self.run_worker(self.refresh_notebook_status(), group="notebook-status")

    def poll_connection(self) -> None:
        if (
            self.archive_loading
            or self.archive_error
            or any(worker.group == "connection-status" for worker in self.workers)
        ):
            return
        self.run_worker(self.refresh_connection_status(), group="connection-status")

    async def refresh_connection_status(self) -> None:
        generation = self.archive_generation
        timer_active = await asyncio.to_thread(self.backend.background_sync_timer_active)
        try:
            connection = await asyncio.to_thread(self.backend.connection, probe=True)
        except BackendError:
            connection = self.connection_status
        if generation != self.archive_generation:
            return
        if connection != self.connection_status or timer_active != self.sync_timer_active:
            self.connection_status = connection
            self.sync_timer_active = timer_active
            self.refresh_all()
            self.poll_auto_sync()

    async def refresh_notebook_status(self) -> None:
        generation = self.archive_generation
        try:
            result = await self.backend.call("check")
        except BackendError as error:
            result = {"error": {"code": error.code, "message": str(error)}}
        if generation != self.archive_generation:
            return
        self.update_notebook_status(result)
        await self.refresh_archive(force=True)

    def update_notebook_status(self, result: dict) -> None:
        notebook = result.get("notebook") or {"error": result.get("error")}
        self.notebook_check_busy = (notebook.get("error") or {}).get("code") == "archive_busy"
        if self.notebook_check_busy:
            return
        if notebook.get("connected"):
            self.notebook_status = notebook
        else:
            self.notebook_status.update(notebook, connected=False)

    def dialog(self, dlg: ModalScreen, cb: Callable[[Any], None] | None = None) -> None:
        """Dialog нээж, хаагдсаны дараа prompt руу focus буцаана."""

        def done(res: Any) -> None:
            if cb:
                cb(res)
            self.call_after_refresh(self._refocus)

        self.push_screen(dlg, done)

    def _refocus(self) -> None:
        if not isinstance(self.screen, ModalScreen):
            self._focus_prompt()

    def _focus_prompt(self) -> None:
        pid = {"home": "#p-home", "dash": "#p-dash", "prov": "#p-prov"}[self.route]
        try:
            self.q(pid, Prompt).focus_input()
        except NoMatches:
            pass

    # ───── routes / tabs ─────
    def go(self, route: str) -> None:
        if route != self.route:
            self.prev_route = self.route
            if self.route == "prov":
                self.reader_key = None
                self.workers.cancel_group(self, "reader")
        self.route = route
        self.q("#views", ContentSwitcher).current = route
        self.popup.hide()
        self._refocus()
        self.refresh_all()
        if route == "home" and self.ask_reply_scroll:
            self.call_after_refresh(self.show_ask_reply)

    def nav_tab(self, route: str) -> None:
        if route in {"home", "dash"}:
            self.go(route)
        elif route == "archive":
            self.cmd_chats()
        elif route == "flow":
            self.cmd_flow()
        elif route == "browse":
            self.browse_providers()
        elif route.startswith("prov:"):
            self.open_provider(route[5:])

    def action_close_current(self) -> None:
        if self.route == "dash":
            self.on_escape()

    def on_escape(self) -> None:
        if self.route == "dash":
            self.go(self.prev_route if self.prev_route != "dash" else "home")
        elif self.route != "home":
            self.go("home")

    def scroll_content(self, direction: int) -> None:
        if self.route == "prov" and self.size.width < 100:
            self.prov_move(direction * 8)
            return
        selector = {"home": "#msgs", "dash": "#d-body", "prov": "#pmsgs"}.get(self.route)
        if selector:
            scroll = self.q(selector, VerticalScroll)
            if direction < 0:
                scroll.scroll_page_up(animate=False)
            else:
                scroll.scroll_page_down(animate=False)

    def action_ctrl_c(self) -> None:
        now = time.monotonic()
        if now - self.quit_armed < 2.0:
            self.exit()
        else:
            self.quit_armed = now
            self.toast("Гарахын тулд ctrl+c-г дахин дарна уу", "warning")

    def ask_citations(self) -> list[Citation]:
        if self.route != "home":
            return []
        return list(
            dict.fromkeys(
                citation
                for message in reversed(self.ask_messages)
                for citation in message.get("sources", ())
                if citation.message_id or citation.passage
            )
        )

    # ───── refresh ─────
    def refresh_all(self) -> None:
        if self._exit or not self.is_running:
            return
        self.refresh_tabs()
        self.refresh_home()
        self.refresh_statusbar()
        if self.route == "home" and self.ask_messages:
            self.refresh_sidebar()
        if self.route == "dash":
            self.refresh_dash()
        if self.route == "prov":
            self.render_prov()
        for p in self.prompts:
            p.refresh_meta()
            p.refresh_status()
        for screen in self.screen_stack[1:]:
            if isinstance(screen, FlowCanvas):
                screen.update_status(
                    self.flow_counts(), self.flow_notebook_label(), self.flow_archive_label()
                )
            elif isinstance(screen, (DialogSelect, NotebookDialog, ChatDialog)):
                screen.refresh_live()

    def refresh_tabs(self) -> None:
        bar = self.q("#tabs")
        bar.remove_children()
        ws = [
            Tab("home", "Асуух", self.route == "home"),
            Tab("archive", "Архив", False),
            Tab("dash", "Төлөв", self.route == "dash"),
            Tab("flow", "Урсгал", False),
        ]
        if self.size.width < 80:
            ws.append(Tab("browse", "Үйлчилгээ", self.route == "prov"))
        else:
            ws.extend(
                Tab(f"prov:{p}", p, self.route == "prov" and self.cur_prov == p)
                for p in self.available_providers
                if p in self.providers
            )
        bar.mount(*ws)

    def docs_login_error(self) -> str:
        if self.docs_login_status.get("ready") is True:
            return ""
        code = self.docs_login_status.get("code", "")
        if code == "docs_web_auth_required" or any(
            issue.get("reason") == "docs_web_auth_required"
            for key in ("sync_preflight_errors", "sync_errors")
            for issue in self.archive_status.get(key, ())
        ):
            return "docs_web_auth_required"
        return code

    def docs_auto_auth_hold(self) -> bool:
        return (
            self.archive_status.get("google_docs") is not None
            and self.docs_login_error() == "docs_web_auth_required"
        )

    def _sync_notices(self) -> list[dict]:
        issues = list(self.archive_status.get("sync_errors", ()))
        if not any(issue.get("reason") == "SensitiveData" for issue in issues) and any(
            issue.get("reason") == "SensitiveData"
            for issue in self.archive_status.get("sync_preflight_errors", ())
        ):
            issues.append({"reason": "SensitiveData"})
        return sorted(issues, key=lambda issue: issue.get("reason") != "SensitiveData")

    def notice(self) -> tuple[str, str]:
        if self.archive_loading or self.archive_error_code == "archive_busy":
            return "", ""
        if self.archive_error_code == "archive_missing":
            return "setup", "/setup · NotebookLM болон архив тохируулах"
        if self.archive_error:
            return "dashboard", self.archive_error
        if not self.archive_status.get("notebook_configured"):
            return "setup", "/setup · NotebookLM холбох"
        if self.sync_activity or (self.job and self.job.status in {"running", "stopping"}):
            return "", ""
        error = self.notebook_status.get("error") or {}
        if error.get("code") == "auth_required":
            return "login", "NotebookLM-д дахин нэвтрэх"
        if error:
            return "check", self.notebook_label()[0]
        if self.notebook_status.get("connected") and self.notebook_status.get("can_write") is False:
            return "login", "NotebookLM-д засах эрхтэй аккаунтаар нэвтрэх"
        if (
            self.docs_login_error() == "docs_web_auth_required"
            and self.archive_status.get("google_docs") is not None
        ):
            return "login", "Docs нэвтрэлт шаардлагатай · /login"
        s = self.stats(all_chats=True)
        if failures := self._sync_notices():
            return "dashboard", sync_failure_text(failures[0])
        if s["failed"] or self.archive_status.get("sync_preflight_errors"):
            return "check", "NotebookLM sync-ийн алдаа байна"
        if remaining := s["syncable"] - s["done"]:
            return "dashboard", f"NotebookLM-д бүрэн баталгаажаагүй {remaining} чат байна"
        work = []
        if segments := self.segments_needing_publication():
            work.append(f"{segments} багцын нийтлэл баталгаажаагүй")
        if messages := self.archive_status.get("unassigned_messages"):
            work.append(f"{messages} мессеж нэмэх")
        if work:
            return "dashboard", " · ".join(work)
        if jobs := self.archive_status.get("pending_jobs"):
            return "dashboard", f"{jobs} sync ажил хүлээгдэж байна"
        return "", ""

    def run_notice(self) -> None:
        if command := self.notice()[0]:
            self.run_cmd(command, "")

    def refresh_home(self) -> None:
        w = self.size.width if self.size.height >= 16 else 0
        self.q("#logo", Static).update(logo_text(w))
        _, text = self.notice()
        notice = self.q("#notice", Click)
        notice.display = bool(text)
        if text:
            notice.update(Text(text, style=rgb(PEACH), justify="center"))

    def connection_label(self) -> tuple[str, tuple]:
        conn = self.connection_status
        if conn.get("native_registered"):
            return "Native Messaging бүртгэлтэй", GREEN
        if conn.get("transport") == "http":
            state, port = conn.get("state"), conn.get("port")
            label, color = {
                "online": ("Receiver ажиллаж байна", GREEN),
                "offline": ("Receiver ажиллаж байгаа эсэх батлагдаагүй", MUTED),
                "unverified": ("Receiver ажиллаж байгаа эсэх батлагдаагүй", MUTED),
                "invalid": ("Receiver шалгалт амжилтгүй", RED),
                "configured": ("Receiver тохируулсан", CYAN),
            }.get(state, ("Receiver-ийн төлөв тодорхойгүй", MUTED))
            return f"{label} · :{port}" if port else label, color
        if self.archive_loading:
            return "Холболтын төлөв уншиж байна", MUTED
        return "Extension-ийн төлөв тодорхойгүй · үндсэн профайлаас бүртгэл олдсонгүй", MUTED

    def notebook_label(self) -> tuple[str, tuple]:
        if self.notebook_check_busy:
            if self.notebook_status.get("connected"):
                return "NotebookLM · сүүлд батлагдсан, архив завгүй", YELLOW
            return "NotebookLM · архив завгүй, дахин шалгана", YELLOW
        if self.notebook_status.get("connected"):
            if self.notebook_status.get("can_write") is False:
                return "NotebookLM · зөвхөн унших эрхтэй", YELLOW
            return "NotebookLM шалгалт амжилттай", GREEN
        if error := self.notebook_status.get("error"):
            if error.get("code") == "auth_required":
                return "NotebookLM нэвтрэлт шаардлагатай · /login", YELLOW
            label = {
                "network_error": "Сүлжээний холболт тасарсан",
                "timeout": "Холболтын хугацаа хэтэрсэн",
                "notebook_not_found": "Notebook олдсонгүй",
                "account_unverified": "Google аккаунтыг баталгаажуулж чадсангүй",
            }.get(error.get("code"), "NotebookLM холболт амжилтгүй")
            return label, RED
        if self.archive_status.get("notebook_configured"):
            return "NotebookLM тохируулсан · /check", CYAN
        if self.archive_loading:
            return "NotebookLM тохиргоо уншиж байна", MUTED
        return "NotebookLM тохируулаагүй · /setup", MUTED

    def refresh_statusbar(self) -> None:
        label, color = self.connection_label()
        self.q("#sb-conn", Click).update(
            Text.assemble(
                ("⊙ ", rgb(color)), (clip(label, max(8, min(33, self.size.width - 21))), rgb(TEXT))
            )
        )
        self.q("#sb-prov", Click).update(tx(f"{len(self.providers)} provider", MUTED))
        active = self.job and self.job.automatic and self.job.status in {"running", "stopping"}
        if active or self.sync_activity.get("automatic"):
            auto, auto_color = "Auto …", BLUE
        elif self.archive_loading or (
            self.archive_error and self.archive_error_code != "archive_missing"
        ):
            auto, auto_color = "Auto ?", MUTED
        elif not self.archive_status.get("notebook_configured") or self.archive_error:
            auto, auto_color = "Auto /setup", YELLOW
        elif self.auto_sync and not self.sync_timer_active and self.docs_auto_auth_hold():
            auto, auto_color = "Auto ON · /login", YELLOW
        elif self.auto_sync:
            auto, auto_color = "Auto ON", GREEN
        else:
            auto, auto_color = "Auto OFF", MUTED
        self.q("#sb-auto", Static).update(tx(auto, auto_color))

    def refresh_sidebar(self) -> None:
        st = self.stats()
        t = Text()
        t.append("▾ ", style=rgb(MUTED))
        t.append("Эх сурвалж\n", style="bold " + rgb(TEXT))
        sources = [source for msg in self.ask_messages for source in msg["sources"]]
        for citation in sources[-6:]:
            ok = bool(citation.message_id)
            t.append("  " + ("✔ " if ok else "○ "), style=rgb(GREEN if ok else MUTED))
            t.append(clip(citation.label, 30) + "\n", style=rgb(TEXT if ok else MUTED))
        if not sources:
            t.append("  одоохондоо алга\n", style=rgb(MUTED))
        t.append("\n▾ ", style=rgb(MUTED))
        t.append("Sync\n", style="bold " + rgb(TEXT))
        t.append(f"  Локал       {st['local']}/{st['total']}\n", style=rgb(TEXT))
        t.append(f"  Бүрэн шинэчлэгдсэн  {st['done']}/{st['syncable']}\n", style=rgb(TEXT))
        t.append("\n▾ ", style=rgb(MUTED))
        t.append("Provider\n", style="bold " + rgb(TEXT))
        for p in self.available_providers:
            on = p in self.providers
            t.append("  ● " if on else "  ○ ", style=rgb(PROV.get(p, TEXT) if on else MUTED))
            t.append(p + "\n", style=rgb(TEXT if on else MUTED))
        self.q("#sidebar", Static).update(t)

    def segments_needing_publication(self) -> int:
        status = self.archive_status
        return status.get("segments_needing_publication", status.get("pending_segments", 0))

    def refresh_dash(self) -> None:
        conn, conn_color = self.connection_label()
        notebook, nb_color = self.notebook_label()
        self.q("#d-head", Static).update(tx("Архивын төлөв", TEXT, True))
        recv = Text("\n").join(
            [
                tx("Локал архив", TEXT, True),
                tx(self.archive_state, TEXT),
                tx(self.archive_error or str(self.backend.db), MUTED),
                tx(conn, conn_color),
                tx("Brave · AI Memory → Sync now", MUTED),
            ]
        )
        remote_count = self.notebook_status.get("sources")
        if remote_count is not None:
            remote_label = f"Сүүлд шалгахад Google-д нийт {remote_count} эх"
        else:
            remote_label = "Google-ийн нийт эхийг /check-ээр шалгана"
        eligible = self.archive_status.get("last_verified_remote", {}).get("eligible_sources")
        if eligible is None:
            source_label = "Эх сурвалжийн төлөв тодорхойгүй"
        elif eligible:
            source_label = f"Ашиглах эх сурвалж · {eligible}"
        else:
            source_label = "Ашиглах эх сурвалж алга"
        publication = (
            [
                tx(
                    f"Нийтлэл нь баталгаажаагүй багц · {self.segments_needing_publication()}", MUTED
                ),
                tx(f"Нэмэх мессеж · {self.archive_status.get('unassigned_messages', 0)}", MUTED),
            ]
            if "pending_segments" in self.archive_status
            else []
        )
        nb = Text("\n").join(
            [
                tx("NotebookLM", TEXT, True),
                tx(notebook, nb_color),
                tx(source_label, YELLOW if eligible == 0 else TEXT),
                tx(remote_label, MUTED),
                *([tx(sync_phase_text(self.sync_activity), BLUE)] if self.sync_activity else []),
                *publication,
                *[tx(sync_failure_text(failure), YELLOW) for failure in self._sync_notices()[:3]],
            ]
        )
        preference = "асаалттай" if self.auto_sync_preference else "унтраалттай"
        if self.archive_error_code == "archive_missing":
            auto = "Автомат синк · /setup"
        elif self.archive_loading or self.archive_error:
            auto = "Автомат синкийн тохиргоо тодорхойгүй"
        elif not self.archive_status.get("notebook_configured"):
            auto = f"Автомат синкийн тохиргоо {preference} · /setup"
        else:
            auto = f"Автомат синк {preference}"
        timer = "идэвхтэй" if self.sync_timer_active else "илрээгүй"
        saved = self.archive_status.get("conversations", 0)
        ready = self.archive_status.get("ready_conversations", 0)
        pending = self.archive_status.get("pending_conversations", 0)
        empty = saved - ready - pending
        chats = (
            [
                tx(f"Хадгалсан чат · {saved}", CYAN),
                tx(f"NotebookLM-д бэлэн · {ready}", GREEN),
                tx(f"Хүлээгдэж буй чат · {pending}", YELLOW),
                *([tx(f"Мессежгүй чат · {empty}", MUTED)] if empty > 0 else []),
            ]
            if self.archive_status
            else [tx(self.archive_state, MUTED)]
        )
        flow = Text("\n").join(
            [
                tx("Синкийн төлөв", TEXT, True),
                *chats,
                tx(auto, MUTED),
                *(
                    [tx("Энэ TUI-аас шинэ автомат синк эхлэхгүй · Docs /login", YELLOW)]
                    if self.auto_sync and not self.sync_timer_active and self.docs_auto_auth_hold()
                    else []
                ),
                tx(f"Нэмэлт systemd таймер · {timer}", MUTED),
                *(
                    [tx("Чат хадгалахад mem хаалттай байсан ч синк эхэлж болно.", MUTED)]
                    if self.auto_sync and not self.archive_error
                    else []
                ),
            ]
        )
        col = {"OK": GREEN, "INFO": CYAN, "WARN": ORANGE, "ERR": RED, "NEW": PURPLE}
        events = [
            Text.assemble(
                (f"{k:<4}", "bold " + rgb(col[k])),
                "  ",
                (time.strftime("%H:%M", time.localtime(ts)), rgb(MUTED)),
                "  ",
                message,
            )
            for k, ts, message in self.events[:5]
        ]
        feed = Text("\n").join(
            [
                tx("Энэ ажиллуулалтын үйл явдал", TEXT, True),
                Text(""),
                *(events or [tx("Үйл явдал алга", MUTED)]),
            ]
        )
        for sel, content in (
            ("#d-recv", recv),
            ("#d-nb", nb),
            ("#d-flow", flow),
            ("#d-feed", feed),
        ):
            self.q(sel, Static).update(content)

    # ───── NotebookLM хариулт ─────
    def ai_text(self, msg: dict) -> RenderableType:
        if msg["pending"]:
            frame = SPIN[self.spin % len(SPIN)]
            started = msg["started"]
            elapsed = int(time.monotonic() - started) if started is not None else 0
            action = "Зогсоож байна…" if msg["stopping"] else "Ctrl+X"
            return Text.assemble(
                (frame + " ", rgb(BLUE)),
                (f"NotebookLM · {elapsed}с · {action}", rgb(MUTED)),
            )
        footer = tx(f"NotebookLM · {msg.get('took', 0):.1f}с", MUTED)
        if code := msg.get("error_code"):
            footer.append(f" · {code}", style=rgb(RED))
            return Text.assemble(tx(msg["text"]), "\n\n", footer)
        warnings = []
        if msg.get("uncited"):
            warnings.append(tx("Эх сурвалжгүй хариулт", YELLOW, True))
        elif any(source.stale for source in msg.get("sources", ())):
            warnings.append(tx("Хуучин хувилбарын эх сурвалж ашигласан", YELLOW, True))
        return Group(*warnings, message_markdown(msg["text"]), Text(), footer)

    def show_ask_reply(self) -> None:
        if self.route != "home" or not self.ask_reply_scroll or self.ask_block is None:
            return
        self.q("#msgs", VerticalScroll).scroll_to(
            y=self.ask_block.virtual_region.y, animate=False, immediate=True
        )
        self.ask_reply_scroll = False

    # ───── provider tab: чатуудын жагсаалт + уншигч ─────
    def chat_widgets(self, c: Chat, cite: int = 0) -> tuple[list[Any], Any]:
        ws: list[Any] = list(self._chat_head(c))
        cited_w = None
        if not c.messages:
            ws.append(Static(tx("Энэ чатад хадгалсан мессеж алга.", MUTED)))
        for i, (who, text) in enumerate(c.messages or (), 1):
            is_cited = cite == i
            body = message_markdown(text)
            tag = Text.assemble(
                (f"#{i:04d}", rgb(MUTED)),
                ("  ИШЛЭЛ", "bold " + rgb(PEACH)) if is_cited else ("", ""),
            )
            if who == "Та":
                w: Any = UserBlock(body, BLUE, is_cited, label=tag)
            else:
                footer = Text.assemble(
                    ("▣  ", rgb(PROV.get(c.ai, BLUE))), (f"{c.ai} · ", rgb(MUTED)), tag
                )
                w = AiBlock(Group(body, Text(), footer), is_cited)
            if is_cited:
                cited_w = w
            ws.append(w)
        return ws, cited_w

    def prov_chats(self, name: str) -> list[Chat]:
        chats = sorted((c for c in self.chats if c.ai == name), key=lambda c: -c.ts)
        f = self.pfilter
        if f == "wait":
            return [c for c in chats if not c.fully_synced]
        if f == "done":
            return [c for c in chats if c.fully_synced]
        return chats

    def set_filter(self, f: str) -> None:
        self.pfilter = f
        self.render_prov()

    def _legacy_provider_view(
        self, name: str, allc: list[Chat]
    ) -> tuple[list[Chat], int, str | None]:
        chats = self.prov_chats(name)
        wait = sum(not c.fully_synced for c in allc)
        ids = [c.id for c in chats]
        selected = self.cite_id if self.cite_id in ids else self.sel.get(name)
        return chats, wait, selected if selected in ids else (ids[0] if ids else None)

    def _provider_view(self, name: str, allc: list[Chat]) -> tuple[list[Chat], int, str | None]:
        if len(allc) <= 512:
            from ai_memory.rust_terminal_session import provider_view

            indices = {c.id: i for i, c in enumerate(allc)}
            if len(indices) == len(allc):
                planned = provider_view(
                    [(c.ts, c.fully_synced) for c in allc],
                    self.pfilter,
                    indices.get(self.cite_id),
                    indices.get(self.sel.get(name)),
                )
                if planned is not None:
                    order, waiting, selected = planned
                    return (
                        [allc[i] for i in order],
                        waiting,
                        allc[selected].id if selected is not None else None,
                    )
        return self._legacy_provider_view(name, allc)

    def render_prov(self) -> None:
        name = self.cur_prov
        allc = [c for c in self.chats if c.ai == name]
        chats, wait, sel = self._provider_view(name, allc)
        head = Text.assemble(
            (name, "bold " + rgb(PROV.get(name, TEXT))),
            (f"  {len(allc)} чат", rgb(MUTED)),
            (f" · {wait} хүлээгдэж байна" if wait else "", rgb(YELLOW)),
        )
        self.q("#plist-head", Static).update(head)
        for fid, key, label in (
            ("#pf-all", "all", "Бүгд"),
            ("#pf-wait", "wait", "Хүлээгдэж буй"),
            ("#pf-done", "done", "Орсон"),
        ):
            on = self.pfilter == key
            self.q(fid, Click).update(
                Text(label, style=("bold underline " + rgb(PEACH)) if on else rgb(MUTED))
            )
        opts = []
        for c in chats:
            cat, hm = when_label(c.ts)
            opts.append(
                Opt(c.id, c.title, self.account_label(c), MUTED, cat, hm, MUTED, self.chat_glyph(c))
            )
        if sel:
            self.sel[name] = sel
        else:
            self.sel.pop(name, None)
        self.q("#plist", ChatList).set_items(opts, sel)
        self.show_chat(sel)

    def account_label(self, c: Chat) -> str:
        if self.account_counts.get(c.ai, 0) > 1:
            return clip(c.account, 36)
        return ""

    def show_chat(self, cid: str | None, *, dialog: bool = False) -> None:
        box = self.q("#pmsgs", VerticalScroll)
        c = self.chat(cid) if cid else None
        if not c:
            self.reader_key = None
            box.remove_children()
            choose = (
                "Архив уншиж байна…"
                if self.archive_loading
                else self.archive_error or "Энэ шүүлтүүрт чат алга."
            )
            box.mount(Static(tx(choose, MUTED)))
            return
        cite = self.citation if self.cite_id == c.id else None
        key = (c.id, c.revision, cite)
        if not dialog and (self.size.width < 100 or self.reader_key == key):
            return
        self.reader_key = key
        if not dialog:
            box.remove_children()
            box.mount(Static(tx("Чат уншиж байна…", MUTED)))
        self.run_worker(self.read_chat(c, key, dialog), group="reader", exclusive=True)

    async def read_chat(self, c: Chat, key: tuple[str, int, Citation | None], dialog: bool) -> None:
        generation = self.archive_generation
        try:
            if citation := key[2]:
                messages, number = await asyncio.to_thread(self.backend.cited_messages, citation)
            else:
                messages, number = await asyncio.to_thread(self.backend.messages, c.id), 0
        except BackendError as error:
            if (
                generation == self.archive_generation
                and self.reader_key == key
                and self.route == "prov"
            ):
                self.reader_key = None
                box = self.q("#pmsgs", VerticalScroll)
                await box.remove_children()
                box.mount(Static(tx(str(error), RED)))
                self.toast(str(error), "error")
            return
        if (
            generation != self.archive_generation
            or self.reader_key != key
            or self.route != "prov"
            or self.sel.get(self.cur_prov) != c.id
        ):
            return
        loaded = replace(c, messages=messages)
        if dialog:
            self.reader_key = None
            if not isinstance(self.screen, ModalScreen):
                self.dialog(ChatDialog(loaded, number))
            return
        box = self.q("#pmsgs", VerticalScroll)
        ws, cited = self.chat_widgets(loaded, number)
        await box.remove_children()
        if (
            generation == self.archive_generation
            and self.reader_key == key
            and self.route == "prov"
        ):
            await box.mount(*ws)
            if cited is not None:
                self.call_after_refresh(lambda: cited.scroll_visible(animate=False))
            else:
                self.call_after_refresh(lambda: box.scroll_home(animate=False))

    def on_list_pick(self, cid: str, click: bool) -> None:
        self.sel[self.cur_prov] = cid
        if self.cite_id != cid:
            self.cite_id = None
        self.show_chat(cid, dialog=click and self.size.width < 100)

    def prov_move(self, d: int) -> None:
        self.q("#plist", ChatList).move(d)

    def open_provider(self, name: str) -> None:
        self.providers.add(name)
        self.cur_prov = name
        self.cite_id = None
        self.go("prov")

    def _chat_head(self, c: Chat) -> list[Any]:
        status = Text()
        status.append("● " if c.local else "◌ ", style=rgb(GREEN if c.local else MUTED))
        status.append(
            "компьютерт хадгалсан" if c.local else "inbox · хадгалагдаагүй",
            style=rgb(TEXT if c.local else MUTED),
        )
        status.append("   ")
        glyph, color = self.chat_glyph(c)
        status.append(glyph + " ", style=rgb(color))
        status.append(self.status_word(c), style=rgb(MUTED))
        cat, hm = when_label(c.ts)
        details = " · ".join(
            part
            for part in (c.account, c.project, f"{cat} {hm}".strip(), f"{c.message_count} мессеж")
            if part
        )
        head = Static(
            Text.assemble(
                (c.title + "\n", "bold " + rgb(TEXT)),
                (c.ai, rgb(PROV.get(c.ai, TEXT))),
                (f" · {details}\n", rgb(MUTED)),
                status,
            ),
            classes="chead",
        )
        hints: list[Hint] = []
        if c.local and c.message_count > 0 and not c.fully_synced:
            hints.append(Hint("/sync", "архив sync хийх", self.cmd_sync))
        hints.append(Hint("/chats", "архив", self.cmd_chats))
        hints.append(Hint("/reader", "бүтэн дэлгэцээр унших", self.cmd_reader))
        return [head, Horizontal(*hints, classes="chactions")]

    # ───── асуулт ─────
    def ask(self, text: str) -> None:
        if self.ask_worker is not None:
            self.toast("Энэ асуулт боловсруулагдаж байна · ctrl+x", "warning")
            return
        msg = {
            "text": "",
            "pending": True,
            "stopping": False,
            "sources": [],
            "started": None,
        }
        self.ask_messages.append(msg)
        self.ask_block = AiBlock(self.ai_text(msg))
        self.ask_reply_scroll = False
        self.q("#home").remove_class("empty")
        box = self.q("#msgs", VerticalScroll)
        box.mount(UserBlock(text, BLUE), self.ask_block)
        self.go("home")
        self.call_after_refresh(self.show_pending_question, msg)
        self.ask_worker = self.run_worker(self._answer(msg, text), group="answers")

    def show_pending_question(self, msg: dict) -> None:
        if msg["pending"] and self.route == "home":
            self.q("#msgs", VerticalScroll).scroll_end(animate=False, immediate=True)

    async def _answer(self, msg: dict, text: str) -> None:
        generation = self.archive_generation
        msg["started"] = t0 = time.monotonic()
        citations = []
        kind = "INFO"
        try:
            if msg["stopping"]:
                raise asyncio.CancelledError
            if self.archive_error_code == "archive_missing":
                raise BackendError(ASK_ERROR_MESSAGES["archive_missing"], code="archive_missing")
            if (
                not self.archive_loading
                and not self.archive_error
                and not self.archive_status.get("notebook_configured")
            ):
                raise BackendError(ASK_ERROR_MESSAGES["not_configured"], code="not_configured")
            result = await self.backend.call("ask", question=text)
            if generation != self.archive_generation:
                return
            if error := result.get("error"):
                code = error.get("code") or "operation_failed"
                if code == "auth_required":
                    self.update_notebook_status(result)
                raise BackendError(
                    error.get("message") or "NotebookLM хариулж чадсангүй.", code=code
                )
            body = result.get("answer") or "NotebookLM хоосон хариу өглөө."
            citations = result.get("citations", [])
            msg["uncited"] = not result.get("sources")
        except BackendError as error:
            body = ASK_ERROR_MESSAGES.get(error.code, str(error))
            msg["error_code"] = error.code
            kind = "ERR"
        except asyncio.CancelledError:
            body = "Асуултыг зогсоосон."
            kind = "WARN"
        finally:
            if generation == self.archive_generation:
                self.ask_worker = None
        if generation != self.archive_generation:
            return
        msg.update(text=body, pending=False, sources=citations, took=time.monotonic() - t0)
        if self._exit or not self.is_running:
            return
        self.note(kind, "NotebookLM асуулт")
        if self.ask_block is not None:
            self.ask_block.update(self.ai_text(msg))
        if citations:
            self.q("#msgs").mount(*(SourceRow(citation) for citation in citations))
        self.ask_reply_scroll = True
        self.call_after_refresh(self.show_ask_reply)
        self.refresh_all()

    # ───── командууд ─────
    def run_cmd(self, name: str, args: str = "") -> None:
        cmd = find_cmd(name)
        if not cmd:
            self.toast(f"Тодорхойгүй команд: /{name}", "error")
            return
        getattr(self, "cmd_" + cmd.name.replace("-", "_"))(args)

    def action_palette(self) -> None:
        self.cmd_palette()

    def cmd_palette(self, args: str = "") -> None:
        opts = [Opt(c.name, c.title, "", MUTED, c.category, "/" + c.name) for c in COMMANDS]

        def done(res: Any) -> None:
            if res and res[0] == "pick":
                self.call_after_refresh(lambda: self.run_cmd(res[1], ""))

        if (
            not isinstance(self.screen, ModalScreen)
            and self.ask_worker is None
            and (not self.job or self.job.status not in ("running", "stopping"))
        ):
            from ai_memory.rust_terminal_session import prepare_archive_picker, run_archive_picker

            prepared = prepare_archive_picker(
                "",
                [
                    {
                        "title": o.title,
                        "description": o.desc,
                        "category": o.category,
                        "footer": o.footer,
                        "glyph": "",
                    }
                    for o in opts
                ],
                commands=True,
            )
            if prepared is not None:
                result = None
                try:
                    result = run_archive_picker(prepared, len(opts), self.suspend, commands=True)
                except SuspendNotSupported:
                    pass
                if result is not None:
                    kind, index = result
                    if kind == "pick" and index is not None:
                        done(("pick", opts[index].value))
                    elif kind == "interrupted":
                        self.toast("Командын хайлт тасалдлаа.", "warning")
                    return

        self.dialog(DialogSelect("Командууд", opts, size=64, placeholder="Команд хайх"), done)

    def cmd_chatgpt(self, args: str = "") -> None:
        self.open_provider("ChatGPT")

    def cmd_claude(self, args: str = "") -> None:
        self.open_provider("Claude")

    def cmd_gemini(self, args: str = "") -> None:
        self.open_provider("Gemini")

    def cmd_codex(self, args: str = "") -> None:
        self.open_provider("Codex")

    def cmd_opencode(self, args: str = "") -> None:
        self.open_provider("OpenCode")

    def cmd_dashboard(self, args: str = "") -> None:
        self.go("dash")

    def action_sources(self) -> None:
        if not isinstance(self.screen, ModalScreen):
            self.cmd_sources()

    def source_options(self) -> list[Opt]:
        return [
            Opt(
                citation,
                citation.label,
                footer=(
                    f"#{citation.number:04d}"
                    if citation.message_id
                    else "хуучин ишлэл"
                    if citation.stale
                    else "ишилсэн хэсэг"
                ),
            )
            for citation in self.ask_citations()
        ]

    def _native_citation_context(self) -> bool:
        return (
            not isinstance(self.screen, ModalScreen)
            and not self.archive_loading
            and not self.archive_error
            and not self.sync_activity
            and self.ask_worker is None
            and (not self.job or self.job.status not in ("running", "stopping"))
        )

    def open_citation(self, citation: Citation, *, native: bool = True) -> None:
        if citation.message_id:
            self.open_chat(citation.chat_id, citation)
        elif citation.passage:
            if native and self._native_citation_context():
                from ai_memory.rust_terminal_session import (
                    prepare_citation_passage,
                    run_citation_passage,
                )

                prepared = prepare_citation_passage(citation.passage, citation.stale)
                if prepared is not None:
                    completed = None
                    try:
                        completed = run_citation_passage(prepared, self.suspend)
                    except SuspendNotSupported:
                        pass
                    if completed is not None:
                        if not completed:
                            self.toast("Ишлэлийн уншигч тасалдлаа.", "warning")
                        return
            title = "Хуучин эхээс ишилсэн хэсэг" if citation.stale else "Эхээс ишилсэн хэсэг"
            self.dialog(DialogInfo(title, lambda _: tx(citation.passage)))
        else:
            self.toast("Энэ ишлэл тодорхой нэг мессежтэй холбогдоогүй.", "warning")

    def cmd_sources(self, args: str = "") -> None:
        citations = tuple(self.ask_citations())
        if not citations:
            self.toast("Нээх боломжтой мессежийн ишлэл алга")
            return

        native = args.strip().casefold() != "textual"

        def done(result: Any) -> None:
            if result and result[0] == "pick":
                citation = result[1]
                self.call_after_refresh(lambda: self.open_citation(citation, native=native))

        if native and self._native_citation_context() and len(citations) <= 512:
            from ai_memory.rust_terminal_session import (
                prepare_archive_picker,
                prepare_citation_picker,
                run_archive_picker,
                run_citation_picker,
            )

            stamp = self.archive_signature()
            ownership = self.archive_generation
            if self._archive_identity(stamp) is not None:
                # The ordinary supported path now sends typed citation labels
                # and message numbers. Rust owns the list-row projection and
                # keyboard UI; this owner alone retains the actual identities.
                prepared = prepare_citation_picker(citations)
                typed = prepared is not None
                if not typed:
                    # Old installed helpers retain the v1 path, with the same
                    # snapshot and no second interaction after an interruption.
                    options = self.source_options()
                    if tuple(option.value for option in options) == citations:
                        prepared = prepare_archive_picker(
                            "",
                            [
                                {
                                    "title": option.title,
                                    "description": option.desc,
                                    "category": option.category,
                                    "footer": option.footer,
                                    "glyph": "",
                                }
                                for option in options
                            ],
                            citations=True,
                        )
                if prepared is not None:
                    selected = None
                    try:
                        if typed:
                            selected = run_citation_picker(prepared, len(citations), self.suspend)
                        else:
                            selected = run_archive_picker(
                                prepared, len(citations), self.suspend, citations=True
                            )
                    except SuspendNotSupported:
                        pass
                    if selected is not None:
                        kind, index = selected
                        if kind == "pick" and index is not None:

                            def handoff() -> None:
                                if (
                                    self._native_citation_context()
                                    and self.archive_generation == ownership
                                    and self.archive_signature() == stamp
                                    and tuple(self.ask_citations()) == citations
                                ):
                                    self.open_citation(citations[index])
                                else:
                                    self.toast(
                                        "Архив эсвэл ишлэл өөрчлөгдсөн тул сонголтыг нээгээгүй.",
                                        "warning",
                                    )

                            self.call_after_refresh(handoff)
                        elif kind == "interrupted":
                            self.toast("Ишлэлийн хайлт тасалдлаа.", "warning")
                        return

        self.dialog(DialogSelect("Мессежийн ишлэлүүд", self.source_options), done)

    def cmd_exit(self, args: str = "") -> None:
        self.exit()

    # — чатууд —
    def chat_glyph(self, c: Chat) -> tuple[str, tuple]:
        if not c.local:
            return "◌", MUTED
        return {
            "pending": ("…", MUTED),
            "running": ("▸", BLUE),
            "partial": ("◐", ORANGE),
            "failed": ("✕", RED),
            "done": ("●", GREEN),
        }.get(c.nb, ("…", MUTED))

    def status_word(self, c: Chat) -> str:
        if not c.local:
            return "inbox · хадгалагдаагүй"
        if not c.message_count:
            return "Мессежгүй"
        return {
            "pending": "NotebookLM шинэчлэлт хүлээж байна",
            "running": "тухайн багцыг sync хийж байна…",
            "partial": f"хэсэгчлэн {c.parts[0]}/{c.parts[1]}",
            "failed": f"алдаатай · {c.error or 'operation_failed'}",
            "done": "NotebookLM-д орсон",
        }.get(c.nb, "")

    def chat_options(self) -> list[Opt]:
        opts = []
        for c in sorted(self.scoped(), key=lambda c: -c.ts):
            cat, hm = when_label(c.ts)
            glyph = self.chat_glyph(c)
            opts.append(
                Opt(
                    c.id,
                    c.title,
                    " · ".join(
                        filter(None, (c.ai, self.account_label(c), c.project, self.status_word(c)))
                    ),
                    MUTED,
                    cat,
                    hm,
                    MUTED,
                    glyph,
                )
            )

        return opts

    def cmd_reader(self, args: str = "") -> None:
        chat = self.chat(self.sel.get(self.cur_prov)) if self.route == "prov" else None
        if chat is None or not chat.local:
            self.toast("Архивын чат сонгоод /reader командыг ашиглана уу.", "warning")
            return
        if self.ask_worker is not None or (self.job and self.job.status in ("running", "stopping")):
            self.toast("Идэвхтэй ажил дууссаны дараа /reader командыг ашиглана уу.", "warning")
            return
        self.run_worker(self._open_full_reader(chat), group="full-reader", exclusive=True)

    async def _open_full_reader(self, chat: Chat) -> None:
        from ai_memory.rust_terminal_session import prepare_inline_reader, run_inline_reader

        def current() -> bool:
            return (
                generation == self.archive_generation
                and self.route == "prov"
                and self.sel.get(self.cur_prov) == chat.id
                and self.chat(chat.id) == chat
                and not isinstance(self.screen, ModalScreen)
            )

        generation = self.archive_generation
        try:
            messages = await asyncio.to_thread(self.backend.messages, chat.id)
        except BackendError as error:
            if current():
                self.toast(str(error), "error")
            return
        if not current():
            return
        prepared = prepare_inline_reader(chat.title, chat.ai, messages)
        completed = None
        if (
            prepared is not None
            and self.ask_worker is None
            and (not self.job or self.job.status not in ("running", "stopping"))
        ):
            try:
                completed = run_inline_reader(prepared, self.suspend)
            except SuspendNotSupported:
                pass
        if completed is None:
            self.dialog(ChatDialog(replace(chat, messages=messages)))
        elif not completed:
            self.toast("Уншигч тасалдлаа. /reader командаар дахин нээж болно.", "warning")
        else:
            self.poll_archive()

    def cmd_chats(self, args: str = "") -> None:
        def done(res: Any) -> None:
            if res and res[0] == "pick":
                self.call_after_refresh(lambda: self.open_chat(res[1]))

        if (
            not isinstance(self.screen, ModalScreen)
            and not self.archive_loading
            and not self.archive_error
            and self.ask_worker is None
            and (not self.job or self.job.status not in ("running", "stopping"))
            and len(self.scoped()) <= 4096
        ):
            from ai_memory.rust_terminal_session import prepare_archive_picker, run_archive_picker

            options = self.chat_options()
            payload = prepare_archive_picker(
                args,
                [
                    {
                        "title": option.title,
                        "description": option.desc,
                        "category": option.category,
                        "footer": option.footer,
                        "glyph": option.glyph[0] if option.glyph else "",
                    }
                    for option in options
                ],
            )
            if payload is not None:
                identity = self._archive_identity(self.archive_signature())
                native = None
                try:
                    native = run_archive_picker(payload, len(options), self.suspend)
                except SuspendNotSupported:
                    pass
                if native is not None:
                    kind, row = native
                    if kind == "pick" and row is not None:
                        if identity == self._archive_identity(self.archive_signature()):
                            done(("pick", options[row].value))
                        else:
                            self.toast("Архив солигдсон тул сонголтыг хэрэгжүүлээгүй.", "warning")
                    elif kind == "interrupted":
                        self.toast("Архивын хайлт тасалдлаа.", "warning")
                    return

        self.dialog(
            DialogSelect(
                "Чатууд",
                self.chat_options,
                size=100,
                hints=[("↵", "нээх", lambda dlg: dlg.confirm())],
                query=args,
                placeholder="Чат хайх",
            ),
            done,
        )

    def open_chat(self, cid: str, cite: Citation | None = None) -> None:
        c = self.chat(cid)
        if not c:
            self.toast("Чат энэ архивт олдсонгүй", "warning")
            return
        self.providers.add(c.ai)
        self.cur_prov = c.ai
        self.sel[c.ai] = cid
        self.pfilter = "all"
        self.cite_id, self.citation = (cid, cite) if cite else (None, None)
        self.go("prov")
        if self.size.width < 100:
            self.show_chat(cid, dialog=True)

    # — provider —
    def provider_options(self, *, selected_only: bool = False) -> list[Opt]:
        return [
            Opt(p, p, footer=f"{sum(c.ai == p for c in self.chats)} чат")
            for p in self.available_providers
            if not selected_only or p in self.providers
        ]

    def browse_providers(self) -> None:
        def done(result: Any) -> None:
            if result and result[0] == "pick":
                self.call_after_refresh(lambda: self.open_provider(result[1]))

        self.dialog(
            DialogSelect("Үйлчилгээний чатууд", lambda: self.provider_options(selected_only=True)),
            done,
        )

    def cmd_provider(self, args: str = "") -> None:
        def done(res: Any) -> None:
            if not res:
                return
            picked = set(res[1])
            if not picked:
                self.toast("Дор хаяж нэг provider сонгоно уу", "warning")
                return
            self.scope_selected = picked != set(self.available_providers)
            self.providers = picked
            if self.route == "prov" and self.cur_prov not in picked:
                self.open_provider(next(p for p in self.available_providers if p in picked))
            else:
                self.refresh_all()
            self.toast(f"{len(picked)} provider сонголоо")

        if (
            args.strip().casefold() != "textual"
            and not isinstance(self.screen, ModalScreen)
            and not self.archive_loading
            and not self.archive_error
            and self.ask_worker is None
            and (not self.job or self.job.status not in ("running", "stopping"))
        ):
            from ai_memory.rust_terminal_session import prepare_provider_picker, run_provider_picker

            names = tuple(self.available_providers)
            counts = Counter(chat.ai for chat in self.chats)
            packet = prepare_provider_picker(
                [(name, counts[name], name in self.providers) for name in names]
            )
            if packet is not None:
                native = None
                identity = self._archive_identity(self.archive_signature())
                try:
                    native = run_provider_picker(packet, len(names), self.suspend)
                except SuspendNotSupported:
                    pass
                if native is not None:
                    kind, rows = native
                    if kind == "apply":
                        if identity == self._archive_identity(self.archive_signature()):
                            done(("ok", [names[i] for i in rows]))
                        else:
                            self.toast("Архив солигдсон тул сонголтыг хэрэгжүүлээгүй.", "warning")
                    elif kind == "interrupted":
                        self.toast("Provider сонголт тасалдлаа.", "warning")
                    return

        self.dialog(
            DialogSelect(
                "Provider шүүлтүүр",
                self.provider_options,
                size=60,
                multi=True,
                marks=self.providers,
                searchable=False,
                fallback=False,
                hints=[
                    ("tab", "сонгох", lambda d: d.action_mark()),
                    ("↵", "хэрэгжүүлэх", lambda d: d.confirm()),
                ],
            ),
            done,
        )

    def connection_details(self) -> tuple[Text, bool]:
        connected = bool(self.archive_status.get("notebook_configured"))
        conn, conn_color = self.connection_label()
        notebook, nb_color = self.notebook_label()
        status = self.notebook_status
        identity = status if status.get("checked_at") else self.last_notebook_check
        rows = [tx("NotebookLM", TEXT, True), tx(notebook, nb_color)]
        if connected:
            if title := identity.get("title"):
                rows.append(tx(title, TEXT, True))
            account = identity.get("account") or "Шалгалтаар тодорхойгүй"
            rows.append(tx(f"Google аккаунт · {account}", TEXT))
            if checked_at := identity.get("checked_at"):
                try:
                    checked = (
                        datetime.fromisoformat(checked_at).astimezone().strftime("%Y-%m-%d %H:%M")
                    )
                except (TypeError, ValueError):
                    pass
                else:
                    rows.append(tx(f"Сүүлд амжилттай шалгасан · {checked}", MUTED))
            if status.get("connected") and status.get("can_write") is False:
                rows.append(tx("Унших эрхтэй · илгээхэд засах эрх хэрэгтэй", YELLOW))
            elif status.get("connected") and status.get("can_write") is True:
                rows.append(tx("Эх сурвалж нэмэх эрхтэй", GREEN))
        else:
            rows.append(tx("Шинэ notebook үүсгэх эсвэл бэлэн notebook-ийн линкийг оруулна.", TEXT))
        if error := status.get("error"):
            rows.append(tx(error.get("message", ""), YELLOW))
        if connected:
            docs = self.archive_status.get("google_docs")
            rows.append(Text(""))
            rows.append(tx("Google Docs", TEXT, True))
            if docs is not None:
                rows.append(
                    tx(f"Docs sync тохируулсан · {docs['indexed_parts']} Docs индексжсэн", CYAN)
                )
            rows.append(
                tx("NotebookLM, Docs нэг Google нэвтрэлттэй. /login командаар шинэчилнэ.", MUTED)
            )
            if self.docs_login_status.get("ready") is True:
                rows.append(tx("Сүүлд шалгахад Docs нэвтрэлт батлагдсан", GREEN))
            elif self.docs_login_error() == "docs_web_auth_required":
                rows.append(tx("Docs нэвтрэлт шаардлагатай · /login", YELLOW))
            elif self.docs_login_error():
                rows.append(tx("Docs нэвтрэлтийг баталгаажуулж чадсангүй", YELLOW))
            else:
                rows.append(tx("Docs нэвтрэлт шалгагдаагүй · /login", MUTED))
            if docs is None:
                rows.append(tx("Docs-оор нийтлэхийг тусад нь идэвхжүүлнэ.", MUTED))
        if self.sync_activity:
            rows.append(tx(sync_phase_text(self.sync_activity), BLUE))
        rows += [
            Text(""),
            tx("Вебээс локал архивт", TEXT, True),
            tx(conn, conn_color),
            tx("Brave → AI Memory → Sync now", MUTED),
            tx(str(self.backend.db), MUTED),
        ]

        return Text("\n").join(rows), connected

    def _native_local_dialog_stamp(self) -> tuple | None:
        if (
            isinstance(self.screen, ModalScreen)
            or self.archive_loading
            or self.archive_error
            or self.archive_status.get("notebook_configured") is not False
            or "google_docs" in self.archive_status
            or self.sync_activity
            or self.notebook_status
            or self.notebook_check_busy
            or self.ask_worker is not None
            or (self.job and self.job.status in ("running", "stopping"))
        ):
            return None
        stamp = self.archive_signature()
        # A read-only WAL connection can create an empty sidecar after
        # refresh captured its stamp. An empty WAL cannot change the snapshot.
        snapshot_stamp = stamp
        if stamp[1] is not None and stamp[1][2] == 0:
            snapshot_stamp = (stamp[0], None, stamp[2])
        if (
            self.archive_stamp in (stamp, snapshot_stamp)
            and self._archive_identity(stamp) is not None
        ):
            return stamp
        return None

    def _local_dialog_handoff(self, stamp: tuple, action: Callable[[], None]) -> None:
        def complete() -> None:
            if stamp == self.archive_signature():
                action()
            else:
                self.toast("Архив өөрчлөгдсөн тул сонголтыг хэрэгжүүлээгүй.", "warning")

        self.call_after_refresh(complete)

    def _connection_action(self, action: str | None) -> None:
        if action in {"login", "create", "attach"}:
            self.open_notebook_form(action)
        elif action:
            self.run_cmd(action)

    def _show_textual_connection(self) -> None:
        self.dialog(
            NotebookDialog(self.connection_details),
            lambda action: self.call_after_refresh(lambda: self._connection_action(action)),
        )

    def _configured_connection_frame(self, generation, identity, *, flow=False):
        if (
            self._exit
            or isinstance(self.screen, ModalScreen)
            or self.archive_generation != generation
            or self.archive_loading
            or self.archive_error
            or self.archive_status.get("notebook_configured") is not True
            or self.sync_activity
            or self.ask_worker is not None
            or (self.job and self.job.status in ("running", "stopping"))
        ):
            return None
        stamp = self.archive_signature()
        if self._archive_identity(stamp) != identity:
            return None
        from ai_memory.rust_terminal_session import configured_connection_lines

        if flow:
            counts = self.flow_counts()
            labels = flow_status_labels(
                counts, self.flow_notebook_label(), self.flow_archive_label()
            )
            mode = "docs" if "docs_total" in counts else "notebook"
            lines = configured_connection_lines(f"{mode}\n{labels['archive']}\n{labels['sync']}")
        else:
            details, configured = self.connection_details()
            lines = configured_connection_lines(details.plain) if configured else None
        return (stamp, tuple(lines)) if lines else None

    async def _run_configured_connection(self, binary, generation, identity, *, flow=False) -> None:
        from ai_memory.rust_terminal_session import run_configured_connection_terminal

        fallback = self._show_textual_flow if flow else self._show_textual_connection
        if self._configured_connection_frame(generation, identity, flow=flow) is None:
            if not self._exit and not isinstance(self.screen, ModalScreen):
                fallback()
            return
        queued = ()
        revision = 0

        def snapshot() -> dict:
            nonlocal queued, revision
            current = self._configured_connection_frame(generation, identity, flow=flow)
            if current != queued:
                revision += 1
                queued = current
            return {
                "version": 1,
                "active": current is not None,
                "revision": revision,
                "lines": current[1] if current else [],
            }

        try:
            result = await run_configured_connection_terminal(
                binary, self.suspend, snapshot, flow=flow
            )
        except SuspendNotSupported:
            result = None
        if self._exit or isinstance(self.screen, ModalScreen) or result in ("hide", "finished"):
            return
        if isinstance(result, tuple):
            action, observed = result

            def handoff() -> None:
                current = self._configured_connection_frame(generation, identity, flow=flow)
                if observed == revision and current is not None and current == queued:
                    if flow:
                        self.run_cmd(action)
                    else:
                        self._connection_action(action)
                else:
                    self.toast(
                        ("Урсгалын" if flow else "Холболтын")
                        + " төлөв өөрчлөгдсөн тул сонголтыг хэрэгжүүлээгүй.",
                        "warning",
                    )

            self.call_after_refresh(handoff)
        elif result is None:
            fallback()
        else:
            self.toast("Урсгал тасалдлаа." if flow else "Холболтын цонх тасалдлаа.", "warning")

    def cmd_connect(self, args: str = "") -> None:
        if args.strip().casefold() != "textual":
            from ai_memory.rust_terminal_session import prepare_configured_connection_terminal

            generation = self.archive_generation
            identity = self._archive_identity(self.archive_signature())
            if (
                identity is not None
                and self._configured_connection_frame(generation, identity) is not None
            ):
                binary = prepare_configured_connection_terminal()
                if binary is not None:
                    self.run_worker(
                        self._run_configured_connection(binary, generation, identity),
                        group="configured-connect-ui",
                        exit_on_error=False,
                    )
                    return

        if args.strip().casefold() != "textual" and (stamp := self._native_local_dialog_stamp()):
            from ai_memory.rust_terminal_session import (
                prepare_local_connection,
                run_local_connection,
            )

            details, configured = self.connection_details()
            prepared = None if configured else prepare_local_connection(details.plain)
            if prepared is not None:
                result = None
                try:
                    result = run_local_connection(prepared, self.suspend)
                except SuspendNotSupported:
                    pass
                if result is not None:
                    kind, index = result
                    if kind == "pick" and index is not None:
                        mode = ("create", "attach")[index]
                        self._local_dialog_handoff(stamp, lambda: self.open_notebook_form(mode))
                    elif kind == "interrupted":
                        self.toast("Холболтын цонх тасалдлаа.", "warning")
                    return

        self._show_textual_connection()

    def cmd_setup(self, args: str = "") -> None:
        self.cmd_connect()

    def open_notebook_form(self, mode: str) -> None:
        operation = "login" if mode == "login" else "setup"

        def submitted(options: dict[str, str] | None) -> None:
            if options is not None:
                self.call_after_refresh(lambda: self.start_job(operation, options))

        account = (
            self.notebook_status.get("account") or self.last_notebook_check.get("account") or ""
        )
        self.dialog(NotebookForm(mode, account), submitted)

    def flow_counts(self) -> dict[str, int]:
        # Archive refresh publishes a new list; do not scan it at the terminal poll rate.
        cached = self._flow_archive_counts
        if cached is None or cached[0] is not self.chats:
            cached = (self.chats, self.stats(all_chats=True))
            self._flow_archive_counts = cached
        counts = cached[1].copy()
        if (docs := self.archive_status.get("google_docs")) is not None:
            counts.update(docs_total=docs["documents"], docs_indexed=docs["indexed_parts"])
        return counts

    def flow_archive_label(self) -> str:
        if self.archive_loading or self.archive_error:
            return self.archive_state
        return ""

    def flow_notebook_label(self) -> str:
        return (
            sync_phase_text(self.sync_activity) if self.sync_activity else self.notebook_label()[0]
        )

    def _show_textual_flow(self) -> None:
        def chosen(command: str | None) -> None:
            if command:
                self.call_after_refresh(lambda: self.run_cmd(command))

        self.dialog(
            FlowCanvas(self.flow_counts(), self.flow_notebook_label(), self.flow_archive_label()),
            chosen,
        )

    def cmd_flow(self, args: str = "") -> None:
        if args.strip().casefold() != "textual":
            from ai_memory.rust_terminal_session import prepare_configured_connection_terminal

            generation = self.archive_generation
            identity = self._archive_identity(self.archive_signature())
            if (
                identity is not None
                and self._configured_connection_frame(generation, identity, flow=True) is not None
                and (binary := prepare_configured_connection_terminal(flow=True)) is not None
            ):
                self.run_worker(
                    self._run_configured_connection(binary, generation, identity, flow=True),
                    group="configured-flow-ui",
                    exit_on_error=False,
                )
                return

        if args.strip().casefold() != "textual" and (stamp := self._native_local_dialog_stamp()):
            from ai_memory.rust_terminal_session import prepare_local_flow, run_local_flow

            prepared = prepare_local_flow(self.stats(all_chats=True))
            if prepared is not None:
                selected = None
                try:
                    selected = run_local_flow(prepared, self.suspend)
                except SuspendNotSupported:
                    pass
                if selected is not None:
                    kind, index = selected
                    if kind == "pick" and index is not None:
                        command = ("connect", "chats", "sync")[index]
                        self._local_dialog_handoff(stamp, lambda: self.run_cmd(command))
                    elif kind == "interrupted":
                        self.toast("Урсгалын цонх тасалдлаа.", "warning")
                    return

        self._show_textual_flow()

    # — sync —
    def cmd_check(self, args: str = "") -> None:
        self.start_job("check")

    def cmd_docs_connect(self, args: str = "") -> None:
        if not self.archive_status.get("notebook_configured"):
            self.cmd_setup()
            return
        self.start_job("docs-connect")

    def cmd_login(self, args: str = "") -> None:
        if not self.archive_status.get("notebook_configured"):
            self.cmd_setup()
        else:
            self.start_job("login", args.strip())

    def cmd_sync(self, args: str = "") -> None:
        if self.job and self.job.status in ("running", "stopping"):
            self.toast("Ажил явагдаж байна", "warning")
            return
        if self.sync_activity:
            self.go("dash")
            self.toast(sync_phase_text(self.sync_activity))
            return
        if self.archive_error_code == "archive_missing":
            self.cmd_setup()
            return
        if self.archive_loading:
            self.toast("Архив уншиж байна…", "warning")
            return
        if not self.archive_error and not self.archive_status.get("notebook_configured"):
            self.cmd_setup()
            return
        if self.notebook_status.get("connected") and self.notebook_status.get("can_write") is False:
            self.toast(
                "Энэ Google аккаунт унших эрхтэй. Засах эрхтэй аккаунтаар нэвтэрнэ үү.", "warning"
            )
            self.open_notebook_form("login")
            return

        if args.strip().casefold() == "textual":
            self.start_job("sync", "textual")
        else:
            self.start_job("sync")

    def cmd_auto(self, args: str = "") -> None:
        mode = args.strip().lower()
        if mode == "":
            preference = "асаалттай" if self.auto_sync_preference else "унтраалттай"
            self.toast(f"Auto sync {preference} · /auto on | /auto off")
            return
        if mode not in {"on", "off"}:
            self.toast("/auto, /auto on, /auto off", "warning")
            return
        if any(worker.group == "auto-setting" for worker in self.workers):
            return
        if self.archive_loading:
            self.toast("Архив уншиж байна…", "warning")
            return
        if self.archive_error_code == "archive_missing":
            self.toast(ASK_ERROR_MESSAGES["archive_missing"], "warning")
            return
        enabled = mode == "on"
        self.run_worker(self.set_auto_sync(enabled), group="auto-setting")

    async def set_auto_sync(self, enabled: bool) -> None:
        try:
            await asyncio.to_thread(self.backend.set_auto_sync, enabled)
        except BackendError as error:
            self.toast(str(error), "error")
            return
        self.auto_retry_after = 0.0
        if (
            not enabled
            and self.job
            and self.job.automatic
            and self.job.status == "running"
            and self.job_worker
        ):
            self.job.status = "stopping" if self.job.steps else "cancelled"
            self.job_worker.cancel()
        if not await self.refresh_archive(force=True):
            self.toast("Auto sync тохиргоог хадгаллаа")
        elif not self.archive_status.get("notebook_configured"):
            preference = "асаалттай" if enabled else "унтраалттай"
            self.toast(f"Auto sync тохиргоо {preference} · NotebookLM-ээ /setup-аар холбоно уу")
        else:
            self.toast("Auto sync асаалттай" if enabled else "Auto sync унтраалттай")

    def start_job(self, kind: str, args: str | dict[str, str] = "") -> None:
        if self.job and self.job.status in ("running", "stopping"):
            self.toast("Ажил явагдаж байна", "warning")
            if not isinstance(self.screen, JobDialog):
                self.dialog(JobDialog(lambda: self.job))
            return
        self.workers.cancel_group(self, "notebook-status")
        titles = {
            "sync": "Архивын өөрчлөлтийг sync хийх",
            "auto": "NotebookLM руу автомат sync хийх",
            "check": "Холболт шалгах",
            "login": "Google-д нэвтрэх",
            "docs-connect": "Google Docs холбох",
            "setup": "NotebookLM анх тохируулах",
        }
        self.job = job = Job(titles[kind], automatic=kind == "auto", kind=kind)
        monitor = None
        identity = self._archive_identity(self.archive_signature())
        if (
            kind == "sync"
            and args != "textual"
            and self.ask_worker is None
            and identity is not None
            and not isinstance(self.screen, ModalScreen)
            and getattr(self.backend, "rust_progress_bin", None) is None
        ):
            from ai_memory.rust_terminal_session import prepare_owned_sync_terminal

            monitor = prepare_owned_sync_terminal()
        if not job.automatic and monitor is None:
            self.dialog(JobDialog(lambda: self.job))
        elif job.automatic:
            self.refresh_home()
            self.refresh_statusbar()
        self.job_worker = worker = self.run_worker(self._run_job(kind, job, args), group="jobs")
        if monitor is not None:
            self.run_worker(
                self._show_owned_sync(monitor, job, worker, identity, self.archive_generation),
                group="owned-sync-ui",
                exit_on_error=False,
            )

    async def _show_owned_sync(self, binary, job, worker, identity, generation) -> None:
        from ai_memory.rust_terminal_session import run_owned_sync_terminal

        def same_owner() -> bool:
            return (
                self.job is job
                and self.job_worker is worker
                and self.archive_generation == generation
                and self._archive_identity(self.archive_signature()) == identity
                and self.ask_worker is None
            )

        def snapshot() -> dict:
            ready = bool(job.steps and job.steps[0].state == "done")
            progress = job.steps[1].progress if len(job.steps) == 2 else {}
            metrics = rust_progress_payload(progress)
            return {
                "version": 1,
                "active": (
                    same_owner()
                    and job.status == "running"
                    and len(metrics) == len(rust_progress_keys(progress))
                ),
                "ready": ready,
                "docs": "google_docs" in self.archive_status,
                "elapsed": min(int(time.monotonic() - job.started), 2**32 - 1),
                "metrics": metrics,
            }

        try:
            action = await run_owned_sync_terminal(binary, self.suspend, snapshot)
        except SuspendNotSupported:
            action = None
        if self._exit or self.job is not job or self.job_worker is not worker:
            return
        if action == "stop":
            if same_owner() and job.status == "running":
                self.stop_job()
        if action != "hide":
            self.dialog(JobDialog(lambda: job))

    def cmd_stop(self, args: str = "") -> None:
        self.action_stop()

    def action_stop(self) -> None:
        if self.ask_worker is not None:
            msg = self.ask_messages[-1]
            if not msg["stopping"]:
                msg["stopping"] = True
                if msg["started"] is not None:
                    self.ask_worker.cancel()
                if self.ask_block is not None:
                    self.ask_block.update(self.ai_text(msg))
            return
        self.stop_job()

    def stop_job(self) -> None:
        if self.job and self.job.status == "stopping":
            return
        if self.job and self.job.status == "running" and self.job_worker:
            if self.job.automatic:
                self.cmd_auto("off")
                return
            if not self.job.steps:
                self.job.status = "cancelled"
            else:
                self.job.status = "stopping"
            self.job_worker.cancel()
            return
        if self.sync_activity.get("automatic"):
            self.cmd_auto("off")
            return
        self.toast("Зогсоох ажил алга")

    async def _run_job(self, kind: str, job: Job, args: str | dict[str, str] = "") -> None:
        local_step = Step("Локал архив унших")
        remote_step = Step(
            {
                "check": "NotebookLM холболт",
                "login": "NotebookLM болон Docs-ийн нэвтрэлтийг шалгах",
                "docs-connect": "Brave-ийн Google Docs нэвтрэлтийг шалгах",
                "setup": "NotebookLM тохируулж байна",
            }.get(
                kind,
                "Google Docs → NotebookLM"
                if "google_docs" in self.archive_status
                else "NotebookLM руу илгээх",
            )
        )
        job.steps = [local_step, remote_step]
        current_step = local_step
        deferred = 0
        work_left = False
        completed = 0
        generation = self.archive_generation
        initializing = False

        def show_phase(event: dict) -> None:
            if job.progress_generation != self.archive_generation:
                return
            remote_step.progress = event
            remote_step.detail = _sync_phase_label(event)

        try:
            local_step.state = "running"
            if not await self.refresh_archive(force=True):
                if kind != "setup" or self.archive_error_code != "archive_missing":
                    raise BackendError(self.archive_error, code="archive_error")
                local_step.state, local_step.detail = "skip", "Тохиргоогоор үүсгэнэ"
            else:
                local_step.state, local_step.detail = "done", f"{len(self.chats)} чат"
            if job.automatic and (
                not self.auto_sync
                or self.docs_auto_auth_hold()
                or self.sync_activity
                or self.auto_sync_due is None
                or self.auto_sync_due > time.time()
            ):
                job.status = "cancelled"
                self.refresh_all()
                return
            generation = self.archive_generation
            initializing = kind == "setup" and self.archive_error_code == "archive_missing"
            current_step = remote_step
            remote_step.state = "running"
            if kind == "check":
                connection = await asyncio.to_thread(self.backend.connection, probe=True)
                if generation == self.archive_generation:
                    self.connection_status = connection
                result = await self.backend.call("check")
            elif kind in {"login", "setup"}:
                result = await self.backend.call(kind, args)
            elif kind == "docs-connect":
                result = await self.backend.call(kind)
            else:
                operation = "auto-sync" if job.automatic else "sync"
                job.progress_generation = generation
                result = await self.backend.call(operation, on_progress=show_phase)
                if result.get("automatic") in {"idle", "busy", "stopped"}:
                    remote_step.state = "skip"
                    job.status = "cancelled"
                    await self.refresh_archive(force=True)
                    return
            archive_ready = await self.refresh_archive(force=True)
            if generation != self.archive_generation and not (initializing and archive_ready):
                raise BackendError(
                    "Архив солигдсон байна. Үйлдлийг дахин эхлүүлнэ үү.",
                    code="archive_changed",
                )
            if kind in {"check", "login", "setup"}:
                self.update_notebook_status(result)
                if kind in {"login", "setup"} and self.notebook_status.get("connected"):
                    self.auto_retry_after = 0.0
            if kind == "setup" and archive_ready:
                local_step.state, local_step.detail = "done", f"{len(self.chats)} чат"
            if error := result.get("error"):
                if error.get("code") == "SensitiveData":
                    raise BackendError(_SENSITIVE_SYNC_TEXT, code="SensitiveData")
                if error.get("code") == "docs_web_auth_required":
                    error = {**error, "message": "Google нэвтрэлтээ /login командаар шинэчлээрэй."}
                code = error.get("code")
                if isinstance(code, str) and code in _DOCS_RECONCILIATION_TEXT:
                    error = {**error, "message": _DOCS_RECONCILIATION_TEXT[code]}
                raise BackendError(
                    error.get("message", "Ажил амжилтгүй."),
                    code=error.get("code", "operation_failed"),
                )
            if kind in {"check", "login", "setup"}:
                if not self.notebook_status.get("connected"):
                    error = self.notebook_status.get("error", {})
                    raise BackendError(
                        error.get("message", "NotebookLM тохируулаагүй."),
                        code=error.get("code", "not_configured"),
                    )
                ready = self.notebook_status.get("ready_sources", 0)
                title = self.notebook_status.get("title")
                remote_step.detail = f"{title} · {ready} бэлэн эх" if title else f"{ready} бэлэн эх"
                if kind in {"login", "setup"} and (docs := result.get("google_docs")):
                    self.docs_login_status = docs
                    if docs.get("ready") is not True:
                        job.partial_label = "NotebookLM холбогдсон · Docs батлагдаагүй"
                    if docs.get("ready"):
                        remote_step.detail += " · Docs бэлэн"
                        if not docs.get("enabled"):
                            job.notes.append(
                                tx("Docs sync идэвхжээгүй. /docs-connect-оор идэвхжүүлнэ.", MUTED)
                            )
                    elif docs.get("code") == "docs_web_auth_required":
                        job.notes.append(
                            tx(
                                "Docs нэвтрэлт батлагдаагүй. Ижил Google аккаунтаар Docs-ийг Brave дээр нээгээд /login ажиллуулна уу.",
                                YELLOW,
                            )
                        )
                    else:
                        job.notes.append(
                            tx(
                                "Docs-ийг шалгаж чадсангүй. Brave, Playwright болон сүлжээг шалгана уу.",
                                YELLOW,
                            )
                        )
                    if result.get("google_storage", {}).get("previous_storage_kept"):
                        job.notes.append(
                            tx(
                                "Энэ архив тусдаа нэвтрэлттэй боллоо. Өмнөх storage файлыг өөрчлөөгүй.",
                                MUTED,
                            )
                        )
            elif kind == "docs-connect":
                self.docs_login_status = {"ready": True}
                remote_step.detail = "Google Docs sync идэвхтэй"
            else:
                completed, deferred = result.get("completed", 0), result.get("deferred", 0)
                remote_step.detail = f"{completed} дууссан · {deferred} хойшилсон"
                if type(payload_bytes := result.get("docs_web_write_payload_bytes")) is int:
                    remote_step.detail += f" · Docs хадгалалт {payload_bytes:,} байт"
                status = result.get("status") or {}
                work_left = (
                    status.get("sync_status") == "pending"
                    or self.archive_status.get("sync_status") == "pending"
                )
                if blocked := result.get("blocked"):
                    local_blocker = next(
                        (
                            item
                            for item in blocked
                            if item.get("reason") in {"SensitiveData", "outbound_snapshot_conflict"}
                        ),
                        None,
                    )
                    if local_blocker is not None:
                        raise BackendError(
                            sync_failure_text(local_blocker), code=local_blocker["reason"]
                        )
                    reasons = list(
                        dict.fromkeys(
                            str(item.get("reason", "operation_failed")) for item in blocked
                        )
                    )
                    if "auth_required" in reasons:
                        message = "NotebookLM-ийн нэвтрэлт дууссан. Brave-ээр дахин нэвтэрнэ үү."
                        self.notebook_status.update(
                            connected=False, error={"code": "auth_required", "message": message}
                        )
                        raise BackendError(message, code="auth_required")
                    if "docs_web_auth_required" in reasons:
                        raise BackendError(
                            "Google нэвтрэлтээ /login командаар шинэчлээд дахин синк хийнэ үү.",
                            code="docs_web_auth_required",
                        )
                    docs_recovery = {
                        "docs_web_conflict": "Docs-ийн хувилбар солигдсон. Sync-ийг дахин ажиллуулж архиваас сэргээнэ үү.",
                        "docs_web_title_unconfirmed": "Docs-ийн нэр батлагдсангүй. Дахин sync хийхэд ижил файлаар үргэлжилнэ.",
                        "docs_web_link_uncertain": "NotebookLM-ийн холбоос батлагдсангүй. Эх сурвалжийн жагсаалтыг шалгаад sync хийнэ үү.",
                        **_DOCS_RECONCILIATION_TEXT,
                    }
                    for code, message in docs_recovery.items():
                        if code in reasons:
                            raise BackendError(message, code=code)
                    raise BackendError(
                        f"{len(blocked)} саатсан · {', '.join(reasons)}", code="sync_blocked"
                    )
                if deferred:
                    job.notes.append(tx("Хойшилсон ажлууд архивын дараалалд үлдлээ.", ORANGE))
                elif work_left:
                    job.notes.append(tx("Илгээх ажил архивын дараалалд үлдлээ.", ORANGE))
            remote_step.state = "done"
            job.status = "partial" if deferred or work_left or job.partial_label else "done"
            if job.partial_label:
                self.note("WARN", job.partial_label)
                self.toast(job.partial_label, "warning")
            elif job.status == "partial":
                self.note("WARN", job.title + " · илгээх ажил үлдсэн")
                if not job.automatic:
                    self.toast("Илгээх ажил архивын дараалалд үлдлээ.", "warning")
            else:
                self.note("OK", job.title)
                if not job.automatic:
                    self.toast(job.title + " дууслаа")
        except BackendError as error:
            if error.code == "docs_web_auth_required" and generation == self.archive_generation:
                self.docs_login_status = {"ready": False, "code": error.code}
            if (
                kind == "check"
                and current_step is remote_step
                and generation == self.archive_generation
            ):
                self.update_notebook_status({"error": {"code": error.code, "message": str(error)}})
            current_step.state = "fail"
            for step in job.steps:
                if step.state == "pending":
                    step.state = "skip"
            job.status = "failed"
            job.error_code = error.code
            job.notes.append(tx(str(error), RED))
            self.note("ERR", job.title + " · " + error.code)
            if not job.automatic or error.code == "auth_required":
                self.toast(str(error), "error")
        except asyncio.CancelledError:
            for step in job.steps:
                if step.state in ("running", "pending"):
                    step.state = "skip"
                    step.detail = ""
            job.status = "cancelled"
            self.note("WARN", job.title + " зогслоо")
            if self._exit or not self.is_running:
                return
            self.toast("Ажлыг зогсоолоо")
            await self.refresh_archive(force=True)
        if (
            job.automatic
            and not completed
            and job.status in {"failed", "partial"}
            and (self.auto_sync_due is None or self.auto_sync_due <= time.time())
        ):
            self.auto_retry_after = time.monotonic() + AUTO_SYNC_RETRY_DELAY
        self.refresh_all()

    # — тусламж —
    @staticmethod
    def _legacy_help_body(width: int) -> Text:
        rows: list[Text] = [Text("")]
        last = ""
        for c in COMMANDS:
            if c.category != last:
                rows.append(tx(c.category, PURPLE, True))
                last = c.category
            rows.append(lr(tx("/" + c.name, PEACH), tx(c.desc, MUTED), width))
        rows += [Text(""), tx(HELP_SHORTCUT_TITLE, PURPLE, True)]
        rows.extend(lr(tx(k, TEXT), tx(d, MUTED), width) for k, d in HELP_SHORTCUTS)
        rows.extend([Text(""), tx(HELP_NOTE, MUTED)])
        return Text("\n").join(rows)

    def cmd_help(self, args: str = "") -> None:
        commands = [(c.category, "/" + c.name, c.desc) for c in COMMANDS]
        use_native = args.strip().casefold() != "textual"
        if (
            use_native
            and not isinstance(self.screen, ModalScreen)
            and self.ask_worker is None
            and (not self.job or self.job.status not in ("running", "stopping"))
        ):
            from ai_memory.rust_terminal_session import prepare_help_terminal, run_help_terminal

            prepared = prepare_help_terminal(
                commands, HELP_SHORTCUT_TITLE, HELP_SHORTCUTS, HELP_NOTE
            )
            if prepared is not None:
                completed = None
                try:
                    completed = run_help_terminal(prepared, self.suspend)
                except SuspendNotSupported:
                    pass
                if completed is not None:
                    if not completed:
                        self.toast("Тусламжийн цонх тасалдлаа.", "warning")
                    return

        def body(width: int) -> Text:
            nonlocal use_native
            if use_native and width in self._help_frames:
                return self._help_frames[width]
            if use_native:
                from ai_memory.rust_terminal_session import render_help_frame

                frame = render_help_frame(
                    width, commands, HELP_SHORTCUT_TITLE, HELP_SHORTCUTS, HELP_NOTE
                )
                if frame is None:
                    use_native = False
                else:
                    rows = []
                    for style, left, right in frame:
                        if style == "heading":
                            rows.append(tx(left, PURPLE, True))
                        elif style in ("command", "shortcut"):
                            rows.append(
                                Text.assemble(
                                    tx(left, PEACH if style == "command" else TEXT),
                                    tx(right, MUTED),
                                )
                            )
                        else:
                            rows.append(tx(left, MUTED))
                    if len(self._help_frames) >= 4:
                        self._help_frames.clear()
                    self._help_frames[width] = Text("\n").join(rows)
                    return self._help_frames[width]
            return self._legacy_help_body(width)

        self.dialog(HelpDialog("Тусламж", body, size=76))


def run_offline_help_view() -> None:
    """Display existing portable Help without constructing Mem or any backend."""

    class OfflineHelp(App):
        CSS = Mem.CSS

        def on_mount(self) -> None:
            self.push_screen(
                HelpDialog("Тусламж", Mem._legacy_help_body, size=76),
                lambda _: self.exit(),
            )

    OfflineHelp().run()


def main(*, handoff=None) -> None:
    parser = argparse.ArgumentParser(
        prog="mem",
        description="AI Memory terminal client",
        epilog=(
            "Reviewed service read shell (installed launcher): mem --isolated-socket PATH "
            "--isolated-service-uid UID --isolated-archive-id ID --chat-id CHAT [--chat-id CHAT ...]. "
            "Add --enroll-isolated-reader to make this scope the bare mem default; "
            "remove it with mem --forget-isolated-reader."
        ),
    )
    parser.add_argument("--db", help="Path to the AI Memory SQLite archive")
    parser.add_argument("--repo", help="Path to the local AI Memory repository")
    parser.add_argument(
        "--rust-progress-bin",
        type=Path,
        help="Optional absolute path to a trusted installed memory-rust-progress",
    )
    parser.add_argument(
        "--rust-archive",
        action="store_true",
        help="Browse an explicitly protected SQLite WAL archive with the bundled Rust terminal",
    )
    parser.add_argument(
        "--local-browse",
        action="store_true",
        help="Read-only browser for a private writable WAL (installed native Linux command)",
    )
    parser.add_argument("--textual", action="store_true", help="Bypass native reader enrollment")
    parser.add_argument(
        "--enroll-native-archive",
        action="store_true",
        help="Enroll an isolated read-only backup via the installed mem command",
    )
    parser.add_argument(
        "--forget-native-archive",
        action="store_true",
        help="Remove an enrollment via the installed mem command",
    )
    args = parser.parse_args()
    if args.local_browse:
        parser.error(
            "--local-browse requires an absolute --db and the installed native mem command."
        )
    if args.enroll_native_archive or args.forget_native_archive:
        parser.error("Use the installed mem command for native archive enrollment.")
    if args.rust_archive:
        if not args.db or args.repo is not None or args.rust_progress_bin is not None:
            parser.error(
                "--rust-archive requires --db and cannot use --repo or --rust-progress-bin"
            )
        from ai_memory.rust_terminal_session import launch_protected_archive

        try:
            launch_protected_archive(args.db)
        except ValueError as error:
            parser.exit(1, f"mem: {error}\n")
        return
    try:
        backend = Backend(db=args.db, repo=args.repo, rust_progress_bin=args.rust_progress_bin)
    except BackendError as error:
        parser.exit(1, f"mem: {error}\n")
    client = Mem(backend)
    client._native_handoff = handoff
    client.run()


if __name__ == "__main__":
    main()
