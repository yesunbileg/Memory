"""Find and mask credential values before cloud upload.

Redaction is performed on upload snapshots only. Callers must keep the original
text in the local archive.
"""

import hashlib
import re
from bisect import bisect_left
from collections import Counter, defaultdict
from math import log2

from . import (
    clean_prose,
    rust_assignment_guard,
    rust_assignment_mask,
    rust_cookie_guard,
    rust_entropy_proof,
    rust_env_profile,
    rust_json_profile,
    rust_mask_pair,
    rust_mask_shape,
    rust_mixed_profiles,
    rust_pem_guard,
    rust_provider_guard,
    rust_provider_url,
    rust_residual_proof,
    rust_policy_batch,
    rust_query_rule,
    rust_jwt_rule,
    rust_webhook_rule,
    rust_yaml_guard,
    rust_yaml_profile,
)

# Increment for any change to the outbound field allowlist or masking semantics.
MASKING_POLICY = 3


def snapshot_sha256(text: str | bytes) -> str:
    return hashlib.sha256(text.encode("utf-8") if isinstance(text, str) else text).hexdigest()


# Explicit provider token formats take precedence over the entropy fallback.
_PROVIDER_TOKEN = (
    r"(?<![A-Za-z0-9_-])(?:"
    r"sk_(?:live|test)_[A-Za-z0-9]{10,}"
    r"|sk-[A-Za-z0-9_-]{20,}"
    r"|rk_(?:live|test)_[A-Za-z0-9]{10,}"
    r"|whsec_[A-Za-z0-9]{10,}"
    r"|xox[abcdprs]-[A-Za-z0-9-]{10,}"
    r"|AIza[0-9A-Za-z_-]{10,}"
    r"|ya29\.[0-9A-Za-z_-]{10,}"
    r"|SG\.[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{16,}"
    r"|hvs\.[A-Za-z0-9_-]{20,}"
    r"|[0-9]{8,12}:AA[A-Za-z0-9_-]{24,}"
    r"|github_pat_[A-Za-z0-9_]{10,}"
    r"|glpat-[A-Za-z0-9_-]{10,}"
    r"|npm_[A-Za-z0-9]{10,}"
    r"|gh[pousr]_[A-Za-z0-9]{20,}"
    r"|AKIA[A-Z0-9]{16}"
    r")(?![A-Za-z0-9_-])"
)

_PROVIDER_TOKEN_BYTES = re.compile(_PROVIDER_TOKEN.encode("ascii"))

PATTERNS = {
    "private_key": re.compile(r"-----BEGIN (?:[A-Z0-9]+ )?PRIVATE KEY-----"),
    "api_key": re.compile(_PROVIDER_TOKEN),
    "google_cookie": re.compile(r"\b(?:__Secure-[13]PSID|SID|HSID|SAPISID)=(?P<value>[^\s;,\"']+)"),
    "jwt": re.compile(r"\beyJ[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{12,}"),
    "url_password": re.compile(
        r"(?i)\b(?P<scheme>[a-z][a-z0-9+.-]*://)(?P<userinfo>[^\s/@:]*):"
        r"(?P<value>[^\s/@]+)@"
    ),
    "database_password_flag": re.compile(
        r"(?m)^[ \t]*(?:\$[ \t]+)?(?:mysql|mysqldump|mariadb)[ \t]+"
        r"[^\r\n;|]*?[ \t]-p(?P<value>[^\s$'\"`;&|][^\s;&|]*)"
    ),
    "webhook": re.compile(
        r"https://(?:hooks\.slack\.com/services/[A-Za-z0-9]+/[A-Za-z0-9]+/[A-Za-z0-9_-]+"
        r"|discord(?:app)?\.com/api/webhooks/[0-9]+/[A-Za-z0-9_-]+)"
    ),
    "credential_query": re.compile(
        r"(?i)[?&](?:token|access_token|auth_token|api_key|sig)=(?P<value>[^\s&<>\"'`]+)"
    ),
    "command_password": re.compile(
        r"(?im)^[ \t]*(?:curl[ \t]+[^\r\n]*?(?:-u|--user)[ \t]+[^:\s]+:"
        r"|sqlplus[ \t]+[^/\s]+/)(?P<value>[^\s$@\"'`]+)"
    ),
    "pgpass": re.compile(r"(?m)^[\w.-]+:\d{2,5}:[\w.-]+:[\w.-]+:(?P<value>[^\s]+)$"),
    "sql_password": re.compile(
        r"(?im)^\s*(?:(?:create|alter)[ \t]+(?:user|role)[^\r\n]+?[ \t]+(?:with[ \t]+)?password"
        r"|[^\r\n]*--[ \t]+(?:temp|temporary)[ \t]+password)[ \t]+['\"]?"
        r"(?P<value>[^\s;'\"]+)"
    ),
    "credential_default": re.compile(
        r"(?im)(?:variable[ \t]+[\"'][\w.-]*(?:password|secret|api[_-]?key)[\"'][ \t]*\{[^}]*?"
        r"|^(?P<indent>[ \t]*)[\w.-]*(?:password|secret|api[_-]?key):[ \t]*\n"
        r"(?:(?P=indent)[ \t]+[^\r\n]*\n)*?(?=(?P=indent)[ \t]+))"
        r"[ \t]*(?:default|example)[ \t]*[:=][ \t]*[\"']?(?P<value>[^\s,;'\"]+)"
    ),
}

_TOKEN_HINTS = {
    "api_key": (
        "sk_",
        "sk-",
        "rk_",
        "whsec_",
        "xox",
        "AIza",
        "ya29.",
        "SG.",
        "hvs.",
        ":AA",
        "github_pat_",
        "glpat-",
        "npm_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "AKIA",
    ),
    "google_cookie": ("SID=",),
    "jwt": ("eyJ",),
    "url_password": ("://",),
    "database_password_flag": ("mysql", "mariadb"),
    "webhook": ("hooks.slack.com/", "/api/webhooks/"),
    "credential_query": ("?", "&"),
    "command_password": ("curl ", "sqlplus ", "curl\t", "sqlplus\t"),
    "pgpass": (":",),
}


_CREDENTIAL_SUFFIXES = (
    "secretaccesskey",
    "encryptionkey",
    "integrationkey",
    "clientsecret",
    "privatekey",
    "passphrase",
    "refreshtoken",
    "sessiontoken",
    "authorization",
    "password",
    "passwd",
    "secretkey",
    "apikey",
    "authtoken",
    "bottoken",
    "vaulttoken",
    "accesstoken",
    "secret",
    "cookie",
)
_ASSIGNMENT_CANDIDATE = re.compile(
    r"(?:password|passwd|passphrase|secret|authorization|cookie|token|key)[\"' \t]*[=:]"
)
_PROSE_CANDIDATES = (
    "password",
    "passwd",
    "passphrase",
    "secret",
    "api key",
    "api_key",
    "api-key",
    "apikey",
    "private key",
    "private_key",
    "private-key",
    "privatekey",
    "token",
)
_PROSE_OPERATORS = (":", " is", " was", " were", " are", "\tis", "\twas", "\twere", "\tare")

_ASSIGNMENT = re.compile(
    r"(?i)(?<![\w.-])(?P<name>[A-Za-z0-9][A-Za-z0-9_.-]{0,79})[\"']?[ \t]*"
    r"(?P<sep>:=|=>|=(?!=)|:(?!=))[ \t]*"
    r"(?:(?P<scheme>bearer|basic|token)[ \t]+)?"
)
_PROSE_ASSIGNMENT = re.compile(
    r"(?i)(?<![A-Za-z0-9])(?P<name>"
    r"api[ _-]?key|private[ _-]?key|secret[ _-]?key|client[ _-]?secret"
    r"|(?:auth|access|refresh|session|vault|bot)[ _-]?token|password|passwd|passphrase|secret)"
    r"(?:[ \t]*(?P<sep>:)[ \t]*|[ \t]+(?:is|was|were|are)[ \t]*:?[ \t]*"
    r"(?:(?:set|changed)[ \t]+to[ \t]+)?(?=(?:[rubf]{0,2})?[\"'`\\]))"
)
_MONGOLIAN_NAME = (
    r"(?:нууц[ \t]*үг(?:ээ|ийг|ийн)?"
    r"|нэвтрэх[ \t]*үг"
    r"|нууц[ \t]*түлхүүр"
    r"|api[ \t]*түлхүүр"
    r"|түлхүүр"
    r"|токен"
    r"|нууц(?:[ \t]+код)?)"
)
_SUBSCRIPT_ASSIGNMENT = re.compile(
    r"(?i)\[\s*[\"'](?P<name>[A-Za-z0-9][A-Za-z0-9_.-]{0,79})[\"']\s*\]\s*"
    r"(?P<sep>:=|=(?!=))\s*"
)
_MONGOLIAN_ASSIGNMENT = re.compile(
    rf"(?i)(?<!\w)(?P<name>{_MONGOLIAN_NAME})[ \t]*(?P<sep>:=|=>|=(?!=)|:(?!=))[ \t]*"
)
_MONGOLIAN_PROSE = re.compile(
    rf"(?i)(?<![\w.-])(?P<name>{_MONGOLIAN_NAME})[ \t]+(?:нь|бол)[ \t]*:?[ \t]*"
    r"(?=(?:[rubf]{0,2})?[\"'`\\])"
)
_EXPRESSION = re.compile(r"[A-Za-z_][A-Za-z_0-9]*(?:\s*\(|\s*\[|\.[A-Za-z_])")
_PRIVATE_KEY_BEGIN = re.compile(r"-----BEGIN (?P<label>(?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?)-----")
_PRIVATE_KEY_END = re.compile(r"-----END (?P<label>(?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?)-----")
_TERMINAL_PUNCTUATION = ".,!?)]}"
_EXPRESSION_SUFFIX = re.compile(
    r"[ \t]*(?:===|!==|==|!=|<=|>=|&&|\|\||\?\?|\+|-|\*|/|%|\?(?=[ \t]*\S)|"
    r"\b(?:and|or|if|else|is|in)\b|\.[A-Za-z_]|\[|\()",
    re.IGNORECASE,
)
_COOKIE_PAIR = re.compile(r"(?P<name>[!#$%&'*+.^_`|~0-9A-Za-z-]+)=(?P<value>[^;\s,\"']+)")
_STRING_PREFIX = re.compile(r"(?i)(?P<prefix>[rubf]{1,2})(?P<quote>[\"'])")
_ESCAPED_QUOTE_OPEN = re.compile(r"(?P<slashes>\\+)(?P<quote>[\"'])")
_ESCAPED_QUOTE = re.compile(r"(?P<slashes>\\+)(?P<quote>[\"'])")
_INTERPOLATION = re.compile(r"\$\{[^}]*\}|\$\([^()]*\)|\$[A-Za-z_][A-Za-z_0-9]*|\{\{.*?\}\}")
_DOTTED_PASSPHRASE = re.compile(
    r"(?:[A-Z][A-Za-z0-9_]*(?:\.[A-Z][A-Za-z0-9_]*){2,}"
    r"|[a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*){3,})"
)
_BARE_VALUE = re.compile(r"(?!#)[^ \t\r\n,;&\"'`]+")
_PLAIN_LINE_VALUE = re.compile(r"[A-Za-z0-9_*-]+(?=[ \t]*(?:\r?\n|\Z))")
_AUTH_VALUE = re.compile(r"[A-Za-z0-9_~+/.=*-]+")
_PLACEHOLDER = re.compile(r"(?i)your(?:[_-][A-Za-z0-9]+)*[_-]here|<[^<>\r\n]+>")
_PUBLIC_KEY = re.compile(
    r"-----BEGIN (?:[A-Z0-9]+ )*PUBLIC KEY-----[\s\S]*?-----END (?:[A-Z0-9]+ )*PUBLIC KEY-----"
)
_LONG_TOKEN = re.compile(r"(?<![A-Za-z0-9_-])[A-Za-z0-9_-]{28,}")
_HEX_TOKEN = re.compile(r"[a-fA-F0-9-]+")
_TOKEN_DELIMITERS = " \t\r\n\"'`<>|(){}[]"
_DIGIT = re.compile(r"[0-9]")
_LETTER = re.compile(r"[A-Za-z]")
_NON_SECRET_LITERAL = re.compile(r"(?i)(?:none|null|undefined|nil|true|false)")
_TYPE_TOKEN = re.compile(r"[A-Za-z_][A-Za-z0-9_.]*")
_TYPE_NAMES = {
    "any",
    "annotated",
    "bool",
    "boolean",
    "bytearray",
    "bytes",
    "decimal",
    "dict",
    "final",
    "float",
    "int",
    "integer",
    "list",
    "never",
    "nil",
    "none",
    "number",
    "object",
    "optional",
    "secretbytes",
    "secretstr",
    "set",
    "str",
    "string",
    "text",
    "tuple",
    "union",
    "unknown",
    "void",
}
_WHITESPACE = re.compile(r"\s*")
_LINE_END = re.compile(r"[\r\n]")
_MASKED_CHARACTER = re.compile(r"[^\r\n]")
_BRACES = re.compile(r"[{}]")
_CODE_CONTROL_START = re.compile(
    r"[ \t]*(?:if|elif|while|for|with|except|def|class|match|case|else|try|finally)\b"
)
_CODE_COMPARISON = re.compile(r"(?:==|!=|<=|>=|\b(?:in|is|and|or)\b)")


class _EmptyUnterminatedQuote:
    """Marker for an opening quote with no value characters left to mask."""


_EMPTY_UNTERMINATED = _EmptyUnterminatedQuote()


def _assignment_name(assignment: re.Match[str], pattern: re.Pattern[str]) -> str:
    name = assignment.group("name").casefold()
    if pattern in (_MONGOLIAN_ASSIGNMENT, _MONGOLIAN_PROSE):
        return name
    name = name.replace("_", "").replace(".", "").replace("-", "").replace(" ", "")
    return name if name.endswith(_CREDENTIAL_SUFFIXES) else ""


def _private_key_payload_spans(text: str) -> list[tuple[int, int]]:
    spans = []
    for begin in _PRIVATE_KEY_BEGIN.finditer(text):
        end_marker = f"-----END {begin.group('label')}-----"
        end_start = text.find(end_marker, begin.end())
        if end_start < 0:
            # A later document-level check must not pair this malformed
            # opening marker with a different message's closing marker.
            spans.append((begin.start(), len(text)))
            break
        if end_start > begin.end():
            spans.append((begin.end(), end_start))
    return spans


def _private_key_payload_union(text: str) -> list[tuple[int, int]]:
    """Indexed equivalent of the legacy PEM spans followed by interval union."""
    endings: dict[str, list[int]] = defaultdict(list)
    marker = "-----END "
    cursor = 0
    while (at := text.find(marker, cursor)) >= 0:
        match = _PRIVATE_KEY_END.match(text, at)
        if match:
            endings[match["label"]].append(at)
        # Do not advance across the complete match: the same dashes may
        # introduce another exact END marker with different semantics.
        cursor = at + len(marker)
    merged: list[tuple[int, int]] = []
    for begin in _PRIVATE_KEY_BEGIN.finditer(text):
        options = endings.get(begin["label"], ())
        at = bisect_left(options, begin.end())
        open_key = at == len(options)
        start, end = (begin.start(), len(text)) if open_key else (begin.end(), options[at])
        if start < end:
            if merged and start <= merged[-1][1]:
                merged[-1] = (merged[-1][0], max(merged[-1][1], end))
            else:
                merged.append((start, end))
        if open_key:
            break
    return merged


def _is_fully_masked(text: str, span: tuple[int, int]) -> bool:
    start, end = span
    return start < end and all(char in "*\r\n" for char in text[start:end])


def _line_end(text: str, start: int) -> int:
    match = _LINE_END.search(text, start)
    return match.start() if match else len(text)


def _quoted_value(text: str, start: int) -> tuple[int, int, int, str] | None:
    """Return string content bounds, end position, and delimiter at ``start``."""
    if start >= len(text):
        return None
    escaped_open = _ESCAPED_QUOTE_OPEN.match(text, start)
    if escaped_open:
        quote = escaped_open.group("quote")
        content_start = escaped_open.end()
        for close in _ESCAPED_QUOTE.finditer(text, content_start, _line_end(text, content_start)):
            if close.group("quote") != quote:
                continue
            close_start = close.start()
            close_end = close.end()
            if close_end >= len(text) or text[close_end] in "\"'\r\n,;)}#":
                return content_start, close_start, close_end, "\\" + quote
            if text[close_end].isspace():
                tail = _WHITESPACE.match(text, close_end)
                next_start = tail.end() if tail else close_end
                if next_start >= len(text) or text[next_start] in ",;)}#":
                    return content_start, close_start, close_end, "\\" + quote
        return None

    quote = text[start]
    if quote not in "\"'`":
        return None
    delimiter = quote * 3 if quote in "\"'" and text.startswith(quote * 3, start) else quote
    content_start = start + len(delimiter)
    cursor = content_start
    while cursor < len(text):
        if text[cursor] == "\\":
            cursor += 2
            continue
        if text.startswith(delimiter, cursor):
            return content_start, cursor, cursor + len(delimiter), delimiter
        if quote != "`" and len(delimiter) == 1 and text[cursor] in "\r\n":
            return None
        cursor += 1
    return None


def _unterminated_quote_span(
    text: str, start: int, prefix: re.Match[str] | None
) -> tuple[int, int] | _EmptyUnterminatedQuote | None:
    """Return a bounded fallback span for a literal with no closing quote.

    A single-line quote consumes the rest of its line; a triple quote or an
    unclosed backtick consumes the rest of the input. Interpolated values stay
    intact because they describe a source rather than a literal secret.
    """
    escaped = _ESCAPED_QUOTE_OPEN.match(text, start)
    if escaped:
        quote = escaped.group("quote")
        content_start = escaped.end()
        multiline = False
    elif start < len(text) and text[start] in "\"'`":
        quote = text[start]
        delimiter = quote * 3 if quote in "\"'" and text.startswith(quote * 3, start) else quote
        content_start = start + len(delimiter)
        multiline = len(delimiter) == 3 or quote == "`"
    else:
        return None

    content_end = len(text)
    if not multiline:
        content_end = _line_end(text, content_start)
        # A quote at the end of an otherwise unclosed literal is usually an
        # outer serialization delimiter (for example YAML around a clipped
        # literal), not part of the credential value.
        if content_end > content_start and text[content_end - 1] in "\"'":
            content_end -= 1

    if content_end <= content_start:
        if multiline:
            return (prefix.start() if prefix else start), content_end
        return _EMPTY_UNTERMINATED
    if _INTERPOLATION.search(text, content_start, content_end) or (
        prefix
        and "f" in prefix.group("prefix").casefold()
        and _BRACES.search(text, content_start, content_end)
    ):
        return None
    if multiline:
        return (prefix.start() if prefix else start), content_end
    return content_start, content_end


def _looks_like_expression(text: str, start: int, end: int) -> bool:
    if _EXPRESSION.match(text, start):
        return True
    # A following Markdown separator/list or another message is not part of
    # this assignment. Never let its operators hide a literal on this line.
    # Only the immediate suffix matters, so cap the scan for very long lines.
    line_end = min(len(text), end + 256)
    for newline in ("\r", "\n"):
        found = text.find(newline, end, line_end)
        if 0 <= found < line_end:
            line_end = found
    cursor = end
    while cursor < line_end and text[cursor] in " \t":
        cursor += 1
    if cursor < line_end and (text[cursor] == "#" or text.startswith("//", cursor)):
        return False
    return bool(_EXPRESSION_SUFFIX.match(text, end, line_end))


def _annotation_value_start(text: str, start: int) -> int | None | _EmptyUnterminatedQuote:
    """Skip a type annotation after a colon, returning where the value starts."""
    token = _TYPE_TOKEN.match(text, start)
    if not token:
        return None
    token_end = token.end()
    line_end = min(len(text), start + 256)
    for newline in ("\r", "\n"):
        found = text.find(newline, start, line_end)
        if 0 <= found < line_end:
            line_end = found
    cursor = token_end
    while cursor < line_end and text[cursor] in " \t":
        cursor += 1
    if cursor < line_end and text[cursor] == "=" and not text.startswith("==", cursor):
        if text.startswith("=>", cursor):
            return None
        cursor += 1
        while cursor < line_end and text[cursor] in " \t":
            cursor += 1
        return cursor
    if token.group().casefold() in _TYPE_NAMES:
        return _EMPTY_UNTERMINATED
    return None


def _cookie_value_spans(text: str, start: int, end: int) -> list[tuple[int, int]]:
    spans = []
    for match in _COOKIE_PAIR.finditer(text, start, end):
        name, value = match.group("name", "value")
        if name == "theme" and value in {"dark", "light", "system"}:
            continue
        if name == "lang" and re.fullmatch(r"[a-z]{2}(?:-[A-Z]{2})?", value):
            continue
        spans.append(match.span("value"))
    return spans


def _expression_literal_spans(text: str, start: int) -> list[tuple[int, int]]:
    """Find top-level literal operands, not function arguments or lookup keys."""
    spans = []
    depth = 0
    cursor = start
    while cursor < len(text):
        char = text[cursor]
        if char in "\r\n;#" or text.startswith("//", cursor):
            break
        if char == "," and depth == 0:
            break
        prefix = _STRING_PREFIX.match(text, cursor)
        quoted_start = cursor + len(prefix.group("prefix")) if prefix else cursor
        quoted = _quoted_value(text, quoted_start) if prefix or char in "\"'`\\" else None
        if quoted:
            value_start, value_end, after, _ = quoted
            interpolated = _INTERPOLATION.search(text, value_start, value_end) or (
                prefix
                and "f" in prefix.group("prefix").casefold()
                and _BRACES.search(text, value_start, value_end)
            )
            if depth == 0 and value_end > value_start and not interpolated:
                spans.append((value_start, value_end))
            cursor = after
            continue
        if prefix or char in "\"'`\\":
            fallback = _unterminated_quote_span(text, quoted_start, prefix)
            if isinstance(fallback, tuple):
                spans.append(fallback)
            break
        if char in "([{":
            depth += 1
        elif char in ")]}":
            if depth == 0:
                break
            depth -= 1
        cursor += 1
    return spans


def _assignment_value_spans(
    text: str, assignment: re.Match[str], name: str
) -> list[tuple[int, int]] | None:
    """Return literal spans when the assignment has a credential value."""
    start = assignment.end()
    separator = assignment.group("sep") if "sep" in assignment.re.groupindex else ""
    if separator == "=" and (plain := _PLAIN_LINE_VALUE.match(text, start)):
        return None if _NON_SECRET_LITERAL.fullmatch(text, start, plain.end()) else [plain.span()]
    if (
        name.endswith("authorization")
        and assignment.re is _ASSIGNMENT
        and assignment.group("scheme")
    ):
        auth = _AUTH_VALUE.match(text, start)
        return [(start, start + len(auth.group().rstrip(".")))] if auth else None

    if separator == ":" and name != "cookie":
        annotation_start = _annotation_value_start(text, start)
        if annotation_start is _EMPTY_UNTERMINATED:
            return None
        if annotation_start is not None:
            start = annotation_start
        else:
            # A colon that terminates an ``if``/``for``/``def`` condition or a
            # comparison is syntax, not a credential assignment. A literal
            # mapping before the candidate means the colon belongs to that
            # mapping, even when the line also starts with a control keyword.
            line_start = assignment.start()
            while line_start and text[line_start - 1] not in "\r\n":
                line_start -= 1
            has_mapping = text.find("{", line_start, assignment.start()) >= 0
            if not has_mapping and (
                _CODE_CONTROL_START.match(text, line_start, assignment.start())
                or (
                    assignment.re is _ASSIGNMENT
                    and _CODE_COMPARISON.search(text, line_start, assignment.start())
                )
            ):
                return None

    # Python and JavaScript string prefixes are syntax; f-strings and
    # interpolation are expressions and must stay intact.
    prefix = _STRING_PREFIX.match(text, start)
    if prefix:
        start += len(prefix.group("prefix"))

    quoted = _quoted_value(text, start)
    if quoted:
        value_start, value_end, after, delimiter = quoted
        expression_spans = (
            _expression_literal_spans(text, after)
            if _looks_like_expression(text, start, after)
            else []
        )
        if (
            prefix
            and "f" in prefix.group("prefix").casefold()
            and _BRACES.search(text, value_start, value_end)
        ):
            return expression_spans or None
        interpolation = (
            _INTERPOLATION.fullmatch(text, value_start, value_end)
            if delimiter == "'"
            else _INTERPOLATION.search(text, value_start, value_end)
        )
        if interpolation:
            return expression_spans or None
        if name == "authorization":
            bearer = re.match(r"(?i)(?:Bearer|Basic|Token)\s+", text[value_start:value_end])
            if bearer:
                value_start += bearer.end()
        if name == "cookie":
            pairs = _cookie_value_spans(text, value_start, value_end)
            if pairs:
                return pairs
        return ([(value_start, value_end)] + expression_spans) if value_end > value_start else None

    if start < len(text) and (text[start] in "\"'`" or _ESCAPED_QUOTE_OPEN.match(text, start)):
        # An opening delimiter without a closing delimiter is still an actual
        # literal when it has value characters. Dynamic templates stay intact.
        fallback = _unterminated_quote_span(text, start, prefix)
        return [fallback] if isinstance(fallback, tuple) else None

    if start < len(text) and text[start] in "$@{([<":
        return None
    value = _BARE_VALUE.match(text, start)
    if not value:
        return None
    token_end = value.end()
    while token_end > start and text[token_end - 1] in _TERMINAL_PUNCTUATION:
        token_end -= 1
    if token_end <= start:
        return None
    token = text[start:token_end]
    # Three title-case or four lowercase dotted words can be a passphrase. They
    # are valid values now, not an unclosed source expression.
    dotted = "." in token
    if dotted and _DOTTED_PASSPHRASE.fullmatch(token):
        return [(start, token_end)]
    if _NON_SECRET_LITERAL.fullmatch(token):
        return None
    if name == "cookie":
        pairs = _cookie_value_spans(text, start, _line_end(text, start))
        if pairs:
            return pairs
    if (
        dotted
        or "(" in token
        or "[" in token
        or (token_end < len(text) and text[token_end] not in "\r\n")
    ) and _looks_like_expression(text, start, token_end):
        return _expression_literal_spans(text, start) or None
    return [(start, token_end)]


def _token_patterns(text: str, folded: str):
    for label, hints in _TOKEN_HINTS.items():
        if any(hint in text for hint in hints):
            yield label, PATTERNS[label]
    if "password" in folded and any(word in folded for word in ("--", "create", "alter")):
        yield "sql_password", PATTERNS["sql_password"]
    if ("default" in folded or "example" in folded) and any(
        word in folded for word in ("password", "secret", "api")
    ):
        yield "credential_default", PATTERNS["credential_default"]


def _token_span(match: re.Match[str]) -> tuple[int, int]:
    return match.span("value") if "value" in match.re.groupindex else match.span()


def _assignment_patterns(text: str, folded: str):
    if _ASSIGNMENT_CANDIDATE.search(folded):
        yield _ASSIGNMENT
    if "[" in text and "=" in text:
        yield _SUBSCRIPT_ASSIGNMENT
    if any(key in folded for key in _PROSE_CANDIDATES) and any(
        op in folded for op in _PROSE_OPERATORS
    ):
        yield _PROSE_ASSIGNMENT
    if any(name in folded for name in ("нууц", "нэвтрэх", "түлхүүр", "токен")):
        yield _MONGOLIAN_ASSIGNMENT
        yield _MONGOLIAN_PROSE


def _native_entropy_grammar() -> bool:
    # Native policy-3 entropy semantics require the exact audited grammar.
    patterns = (
        (_LONG_TOKEN, rust_entropy_proof.PYTHON_TOKEN_PATTERN),
        (_HEX_TOKEN, r"[a-fA-F0-9-]+"),
        (_LETTER, r"[A-Za-z]"),
        (_DIGIT, r"[0-9]"),
        (_PUBLIC_KEY, r"-----BEGIN (?:[A-Z0-9]+ )*PUBLIC KEY-----[\s\S]*?-----END (?:[A-Z0-9]+ )*PUBLIC KEY-----"),
    )
    return (
        MASKING_POLICY == rust_entropy_proof.MASKING_POLICY
        and all(p.pattern == expected and p.flags == re.UNICODE for p, expected in patterns)
        and _TOKEN_DELIMITERS == " \t\r\n\"'`<>|(){}[]"
    )


def _entropy_spans(text: str):
    # A candidate must contain an ASCII letter and an ASCII digit. Ordinary
    # prose without digits cannot contribute any entropy findings.
    if not _DIGIT.search(text):
        return
    if _native_entropy_grammar():
        native_spans = rust_entropy_proof.exact_spans(text)
        if native_spans is not None:
            yield from native_spans
            return
    if (
        _LONG_TOKEN.pattern == rust_entropy_proof.PYTHON_TOKEN_PATTERN
        and _LONG_TOKEN.flags == re.UNICODE
        and rust_entropy_proof.no_possible_candidates(text)
    ):
        return
    public = iter(_PUBLIC_KEY.finditer(text))
    public_key = next(public, None)
    item_end, skip_item = 0, False
    for match in _LONG_TOKEN.finditer(text):
        value = match.group()
        if _HEX_TOKEN.fullmatch(value) or not (_LETTER.search(value) and _DIGIT.search(value)):
            continue
        start, end = match.span()
        while public_key and public_key.end() <= start:
            public_key = next(public, None)
        if public_key and public_key.start() < start < public_key.end():
            continue
        if start >= item_end:
            left, item_end = start, end
            while left and text[left - 1] not in _TOKEN_DELIMITERS:
                left -= 1
            while item_end < len(text) and text[item_end] not in _TOKEN_DELIMITERS:
                item_end += 1
            skip_item = "/" in text[left:item_end] or "\\" in text[left:item_end]
        if skip_item:
            continue
        size = len(value)
        entropy = log2(size) - sum(n * log2(n) for n in Counter(value).values()) / size
        if entropy >= 4.0:
            yield start, end


def _clean_prose_scope(text: str) -> bool | None:
    if (
        MASKING_POLICY != clean_prose.MASKING_POLICY
        or getattr(_LONG_TOKEN, "pattern", None) != rust_entropy_proof.PYTHON_TOKEN_PATTERN
        or getattr(_LONG_TOKEN, "flags", None) != re.UNICODE
    ):
        return None
    return clean_prose.entropy_only(text)


def _residual_proof_grammar() -> bytes:
    # A native no-hit can skip the Python detector only for the exact v3
    # grammatical surface audited by the native class proof. This is an
    # additional guard against regex/hint drift without a policy epoch.
    patterns = (
        *PATTERNS.values(),
        _ASSIGNMENT_CANDIDATE,
        _ASSIGNMENT,
        _PROSE_ASSIGNMENT,
        _SUBSCRIPT_ASSIGNMENT,
        _MONGOLIAN_ASSIGNMENT,
        _MONGOLIAN_PROSE,
        _PRIVATE_KEY_BEGIN,
        _PRIVATE_KEY_END,
        _LONG_TOKEN,
    )
    rules = (
        tuple(PATTERNS),
        tuple((pattern.pattern, int(pattern.flags)) for pattern in patterns),
        tuple(_TOKEN_HINTS.items()),
        _CREDENTIAL_SUFFIXES,
        _PROSE_CANDIDATES,
        _PROSE_OPERATORS,
    )
    return hashlib.sha256(repr(rules).encode("utf-8")).digest()


def _residual_clear(text: str) -> bool:
    """Use the existing whole-field native proof only for the audited policy."""
    return (
        MASKING_POLICY == rust_residual_proof.MASKING_POLICY
        and rust_residual_proof.clear_prose(text)
        and _residual_proof_grammar() == rust_residual_proof.POLICY_GRAMMAR
    )


def find_sensitive(text: str) -> list[str]:
    if (
        (
            MASKING_POLICY == rust_mixed_profiles.MASKING_POLICY
            and rust_mixed_profiles.is_verified_masked_profile(text)
        )
        or (
            MASKING_POLICY == rust_env_profile.MASKING_POLICY
            and rust_env_profile.is_verified_masked_profile(text)
        )
        or (
            MASKING_POLICY == rust_json_profile.MASKING_POLICY
            and rust_json_profile.is_verified_masked_profile(text)
        )
        or (
            MASKING_POLICY == rust_yaml_profile.MASKING_POLICY
            and rust_yaml_profile.is_verified_masked_profile(text)
        )
    ):
        return []
    if _residual_clear(text):
        return []
    prose = _clean_prose_scope(text)
    if prose is not None:
        if prose and next(_entropy_spans(text), None) is not None:
            return ["credential_entropy"]
        return []
    findings = []
    folded = text.casefold()
    for label, pattern in _token_patterns(text, folded):
        if label == "google_cookie" and rust_cookie_guard.has_unmasked_cookie(text):
            findings.append(label)
            continue
        if label == "api_key" and rust_provider_guard.has_unmasked_token(text, _TOKEN_HINTS[label]):
            findings.append(label)
            continue
        if label == "webhook":
            native_spans = rust_webhook_rule.mask_ranges(text, pattern, MASKING_POLICY)
            if native_spans:
                findings.append(label)
                continue
            # Keep the canonical negative/residual check independent.
        for match in pattern.finditer(text):
            span = _token_span(match)
            if _requires_mask(text, span):
                findings.append(label)
                break

    if rust_assignment_guard.has_unmasked_assignment(text):
        findings.append("credential_assignment")
    else:
        for pattern in _assignment_patterns(text, folded):
            found = False
            for assignment in pattern.finditer(text):
                name = _assignment_name(assignment, pattern)
                spans = _assignment_value_spans(text, assignment, name) if name else None
                if spans and any(_requires_mask(text, span) for span in spans):
                    found = True
                    break
            if found:
                findings.append("credential_assignment")
                break

    first_pem_marker = text.find("-----BEGIN ")
    if first_pem_marker >= 0 and (
        rust_pem_guard.has_unmasked_payload(text, first_pem_marker)
        or any(not _is_fully_masked(text, span) for span in _private_key_payload_spans(text))
    ):
        findings.append("private_key")
    if next(_entropy_spans(text), None) is not None:
        findings.append("credential_entropy")
    return findings


def _requires_mask(text: str, span: tuple[int, int]) -> bool:
    start, end = span
    if start >= end:
        return False
    first = text[start]
    if first in "*\r\n" and _is_fully_masked(text, span):
        return False
    if first in "yY<" and _PLACEHOLDER.fullmatch(text, start, end):
        return False
    if end - start in {4, 8} and text[start:end].casefold() in {"password", "changeme", "test"}:
        context = text[max(0, start - 160) : min(len(text), end + 100)].casefold()
        if any(
            marker in context
            for marker in (
                "template",
                "placeholder",
                ".env.example",
                "fixture",
                "your_api_key_here",
            )
        ):
            return False
    return True


# A publication stopgap, not a new masking-policy epoch. Previously certified
# local bytes stay unchanged; known residuals may not leave the machine.
_YAML_CREDENTIAL_KEY = re.compile(
    r"[\w.-]*(?:password|secret|api[_-]?key)[ \t]*:[ \t]*(?:#.*)?", re.IGNORECASE
)
_YAML_QUOTED_CREDENTIAL_KEY = re.compile(
    r"""(?P<quote>["'])[\w.-]*(?:password|secret|api[_-]?key)(?P=quote)[ 	]*:[ 	]*(?:#.*)?""",
    re.IGNORECASE,
)
_YAML_QUOTED_DEFAULT = re.compile(
    r"(?:default|example)[ \t]*:[ \t]*"
    r"""(?:"(?P<double>(?:\\[^\r\n]|[^"\\\r\n])*)"|'(?P<single>(?:''|[^'\r\n])*)')"""
    r"[ \t]*(?:#.*)?",
    re.IGNORECASE,
)


# Routing hint only: omitted shapes still go through the established parser.
# Bound the search so prose full of "default" doesn't start a helper or cause
# another full document parse. CPython's literal search skips unrelated text.
_YAML_NATIVE_TAIL = re.compile(r"""[ \t]*:[ \t]*["'][^*<"'\r\n]""")


def _has_native_yaml_hint(folded: str) -> bool:
    for keyword in ("default", "example"):
        cursor = 0
        for _ in range(16):
            at = folded.find(keyword, cursor)
            if at < 0:
                break
            cursor = at + len(keyword)
            if at > 0 and folded[at - 1] in " \t" and _YAML_NATIVE_TAIL.match(folded, cursor):
                # Ordinary LF/CR sites only; Python still handles other separators.
                begin = at - 1
                while begin > 0 and folded[begin - 1] in " \t":
                    begin -= 1
                if begin > 0 and folded[begin - 1] in "\r\n":
                    return True
    return False


class SensitiveData(RuntimeError):
    """A deliberately content-free refusal before publication."""


def has_unmasked_yaml_default(text: str) -> bool:
    """Detect residual quoted defaults/examples under simple credential keys."""
    folded = text.casefold()
    if not ("default" in folded or "example" in folded) or not any(
        hint in folded for hint in ("password", "secret", "api")
    ):
        return False
    if (
        len(text) >= rust_yaml_guard.MIN_CHARS
        and _has_native_yaml_hint(folded)
        and rust_yaml_guard.blocks_publication(text)
    ):
        return True
    # A native no-hit or unavailable helper never bypasses the established gate.
    credential_indents: list[int] = []
    for line in text.splitlines():
        content = line.lstrip(" \t")
        if not content or content.startswith("#"):
            continue
        width = len(line) - len(content)
        while credential_indents and width <= credential_indents[-1]:
            credential_indents.pop()
        if credential_indents and (match := _YAML_QUOTED_DEFAULT.fullmatch(content)):
            value = match["double"] if match["double"] is not None else match["single"]
            if _requires_mask(value, (0, len(value))):
                return True
        key_pattern = (
            _YAML_QUOTED_CREDENTIAL_KEY if content[0] in ("'", '"') else _YAML_CREDENTIAL_KEY
        )
        if key_pattern.fullmatch(content):
            credential_indents.append(width)
    return False


def reject_unmasked_yaml_default(text: str) -> None:
    if has_unmasked_yaml_default(text):
        raise SensitiveData("Publication blocked: unmasked YAML credential defaults or examples")


def _mask_spans(text: str, spans: list[tuple[int, int]]) -> str:
    """Mask merged spans while preserving every character's position."""
    if not spans:
        return text
    spans.sort()
    merged: list[tuple[int, int]] = []
    for start, end in spans:
        if not merged or start > merged[-1][1]:
            merged.append((start, end))
        else:
            previous_start, previous_end = merged[-1]
            merged[-1] = (previous_start, max(previous_end, end))

    batch_masks = {}
    if len(merged) >= 2 and sum(end - start for start, end in merged) >= rust_mask_shape.MIN_CHARS:
        candidates = [
            (index, start, end)
            for index, (start, end) in enumerate(merged)
            if rust_mask_shape.MIN_BATCH_SPAN_CHARS <= end - start < rust_mask_shape.MIN_CHARS
            and _LINE_END.search(text, start, end)
        ]
        total = sum(end - start for _, start, end in candidates)
        if len(candidates) >= 2 and rust_mask_shape.MIN_CHARS <= total <= rust_mask_shape.MAX_CHARS:
            masks = rust_mask_shape.render_masks(
                [(end - start, _LINE_END.finditer(text[start:end])) for _, start, end in candidates]
            )
            if masks is not None:
                batch_masks = dict(zip((index for index, _, _ in candidates), masks, strict=True))

    parts = []
    cursor = 0
    for index, (start, end) in enumerate(merged):
        parts.append(text[cursor:start])
        if index in batch_masks:
            parts.append(batch_masks[index])
            cursor = end
            continue
        value = text[start:end]
        if _LINE_END.search(value):
            applied = rust_mask_shape.render_mask(len(value), _LINE_END.finditer(value))
            parts.append(applied if applied is not None else _MASKED_CHARACTER.sub("*", value))
        else:
            parts.append("*" * len(value))
        cursor = end
    parts.append(text[cursor:])
    return "".join(parts)


def _redaction_assignment_spans(
    text: str, pattern: re.Pattern[str], start: int = 0, *, authorization_plan=None
):
    for assignment in pattern.finditer(text, start):
        name = _assignment_name(assignment, pattern)
        if (
            authorization_plan is not None
            and pattern is _ASSIGNMENT
            and name in {"authorization", "proxyauthorization"}
            and assignment.group("sep") == ":"
            and assignment.group("scheme")
            and assignment.span() in authorization_plan
        ):
            # The exact colon+scheme branch precedes annotation/expression
            # handling. Never skip a different canonical assignment match.
            native_span = authorization_plan[assignment.span()]
            if native_span is not None:
                yield native_span
            continue
        found = _assignment_value_spans(text, assignment, name) if name else None
        if found:
            yield from (span for span in found if _requires_mask(text, span))


def redact_sensitive(text: str) -> str:
    """Replace recognized credential values with same-length asterisks.

    Labels, quotes, separators, line breaks, and all unrelated text remain
    unchanged. Assignment expressions such as ``password = get_password()``
    are left intact because they describe a credential source, not its value.
    Identifiable literal operands are masked even inside expressions. An
    actual unterminated literal or dotted passphrase is masked using a bounded
    fallback so the upload gate is not left with an unmaskable value. This is a
    bounded detector, not comprehensive secret detection.
    """
    if MASKING_POLICY == rust_mixed_profiles.MASKING_POLICY:
        masked_profile = rust_mixed_profiles.mask_complete_profile(text)
        if masked_profile is not None:
            return masked_profile
    if MASKING_POLICY == rust_env_profile.MASKING_POLICY:
        masked_profile = rust_env_profile.mask_complete_profile(text)
        if masked_profile is not None:
            return masked_profile
    if MASKING_POLICY == rust_json_profile.MASKING_POLICY:
        masked_profile = rust_json_profile.mask_complete_profile(text)
        if masked_profile is not None:
            return masked_profile
    if MASKING_POLICY == rust_yaml_profile.MASKING_POLICY:
        masked_profile = rust_yaml_profile.mask_complete_profile(text)
        if masked_profile is not None:
            return masked_profile
    # The same complete negative proof covers both detection and masking:
    # no recognized credential span exists, so identity preserves all offsets.
    # A refusal or invalid receipt always reaches the canonical masking path.
    if _residual_clear(text):
        return text
    prose = _clean_prose_scope(text)
    if prose is not None:
        return _mask_spans(text, list(_entropy_spans(text))) if prose else text
    spans: list[tuple[int, int]] = []
    folded = text.casefold()

    rendering_source = text
    cookie_pattern = None
    patterns = dict(_token_patterns(text, folded))
    assignment_patterns = tuple(_assignment_patterns(text, folded))
    assignment_plan = (
        rust_assignment_mask.plan(
            text,
            (lambda source, cut: _redaction_assignment_spans(source, _ASSIGNMENT, cut))
            if _ASSIGNMENT in assignment_patterns
            else None,
            patterns,
            _requires_mask,
            folded,
            (lambda source, cut: _redaction_assignment_spans(source, _SUBSCRIPT_ASSIGNMENT, cut))
            if _SUBSCRIPT_ASSIGNMENT in assignment_patterns
            else None,
            (lambda source, cut: _redaction_assignment_spans(source, _MONGOLIAN_PROSE, cut))
            if _MONGOLIAN_PROSE in assignment_patterns
            else None,
            (lambda source, cut: _redaction_assignment_spans(source, _PROSE_ASSIGNMENT, cut))
            if _PROSE_ASSIGNMENT in assignment_patterns
            else None,
            (lambda source, cut: _redaction_assignment_spans(source, _MONGOLIAN_ASSIGNMENT, cut))
            if _MONGOLIAN_ASSIGNMENT in assignment_patterns
            else None,
        )
        if MASKING_POLICY == rust_assignment_mask.MASKING_POLICY
        and (
            _ASSIGNMENT in assignment_patterns
            or (
                "api_key" in patterns
                and (
                    _SUBSCRIPT_ASSIGNMENT in assignment_patterns
                    or _MONGOLIAN_PROSE in assignment_patterns
                    or _MONGOLIAN_ASSIGNMENT in assignment_patterns
                    or _PROSE_ASSIGNMENT in assignment_patterns
                    or not rust_assignment_mask.TOKEN_LABELS.isdisjoint(patterns)
                )
            )
        )
        else None
    )
    covered_assignments = False
    covered_subscripts = False
    covered_mongolian_prose = False
    covered_mongolian_direct = False
    covered_english_prose = False
    used_assignment_plan = False
    native_source = None
    native_labels = set()
    if "api_key" in patterns and "google_cookie" in patterns:
        if "credential_query" in patterns:
            native_source = rust_mask_pair.mask_tail_triple(
                text,
                _TOKEN_HINTS["api_key"],
                _PROVIDER_TOKEN_BYTES,
                patterns["google_cookie"],
                patterns["credential_query"],
                _requires_mask,
            )
            if native_source is not None:
                native_labels.add("credential_query")
        if native_source is None:
            native_source = rust_mask_pair.mask_tail_pair(
                text,
                _TOKEN_HINTS["api_key"],
                _PROVIDER_TOKEN_BYTES,
                patterns["google_cookie"],
                _requires_mask,
            )
        if native_source is not None:
            rendering_source = native_source
            native_labels.update(("api_key", "google_cookie"))
    single_batch_attempt = False
    if (
        assignment_plan is not None
        and "api_key" in patterns
        and "api_key" not in native_labels
        and (
            assignment_plan.assignments
            or assignment_plan.subscripts
            or assignment_plan.mongolian_prose
            or assignment_plan.mongolian_direct
            or assignment_plan.english_prose
            or assignment_plan.token_labels != frozenset({"url_password"})
        )
    ):
        single_batch_attempt = (
            assignment_plan.mongolian_prose
            or assignment_plan.mongolian_direct
            or assignment_plan.english_prose
            or not assignment_plan.token_labels.isdisjoint(
                ("url_password", "credential_query", "credential_default")
            )
        )
        combined = rust_assignment_mask.mask_with_provider(
            text,
            _TOKEN_HINTS["api_key"],
            _PROVIDER_TOKEN_BYTES,
            assignment_plan,
            _ASSIGNMENT,
            _requires_mask,
        )
        if combined is not None:
            rendering_source = combined
            used_assignment_plan = True
            covered_assignments = assignment_plan.assignments
            covered_subscripts = assignment_plan.subscripts
            covered_mongolian_prose = assignment_plan.mongolian_prose
            covered_mongolian_direct = assignment_plan.mongolian_direct
            covered_english_prose = assignment_plan.english_prose
            native_labels.add("api_key")
            if assignment_plan.token_labels:
                native_labels.update(assignment_plan.token_labels)
        elif single_batch_attempt:
            # A rejected mixed receipt returns to the original Python
            # policy rather than starting another helper for each family.
            assignment_plan = None
    if (
        "api_key" in patterns
        and "api_key" not in native_labels
        and not single_batch_attempt
        and "url_password" in patterns
        and "google_cookie" not in patterns
    ):
        native_url = rust_provider_url.mask_provider_url_tail(
            text,
            _TOKEN_HINTS["api_key"],
            _PROVIDER_TOKEN_BYTES,
            patterns["url_password"],
            _requires_mask,
        )
        if native_url is not None:
            rendering_source = native_url
            native_labels.update(("api_key", "url_password"))
    if assignment_plan is not None and not used_assignment_plan and assignment_plan.token_labels:
        if assignment_plan.assignments:
            masked = rust_assignment_mask.mask_standalone(
                text, rendering_source, assignment_plan, _ASSIGNMENT, _requires_mask
            )
            if masked is not None:
                rendering_source = masked
                covered_assignments = True
                covered_subscripts = assignment_plan.subscripts
                covered_mongolian_prose = assignment_plan.mongolian_prose
                covered_mongolian_direct = assignment_plan.mongolian_direct
                covered_english_prose = assignment_plan.english_prose
                native_labels.update(assignment_plan.token_labels)
        else:
            # A token-only receipt does not get a new standalone spawn.
            assignment_plan = None
    batch_patterns = patterns
    if (
        _ASSIGNMENT in assignment_patterns
        and not covered_assignments
        and (assignment_plan is None or not assignment_plan.assignments)
        and _AUTH_VALUE.pattern == r"[A-Za-z0-9_~+/.=*-]+"
        and _AUTH_VALUE.flags == re.UNICODE
    ):
        # Synthetic family key is local to v10, not a new credential pattern.
        # Keep the existing mixed-tail assignment owner and legacy scans intact.
        batch_patterns = {**patterns, "authorization_header": _ASSIGNMENT}
    native_batch = rust_policy_batch.plan(
        text, batch_patterns, native_labels, MASKING_POLICY, _requires_mask
    )
    for label, pattern in patterns.items():
        if label in native_labels:
            continue
        if label == "google_cookie":
            cookie_pattern = pattern
            continue
        if label == "api_key" and not single_batch_attempt:
            masked = rust_provider_guard.mask_token_tail(
                text, _TOKEN_HINTS[label], _PROVIDER_TOKEN_BYTES
            )
            if masked is not None:
                rendering_source = masked
                continue
        if label in native_batch:
            native_spans = native_batch[label]
            if native_spans is not None:
                spans.extend(native_spans)
                continue
            # A failed batch family goes straight to its legacy regex below.
        elif label == "credential_query":
            native_spans = rust_query_rule.mask_ranges(
                text, pattern, MASKING_POLICY, _requires_mask
            )
            if native_spans is not None:
                spans.extend(native_spans)
                continue
        elif label == "jwt":
            native_spans = rust_jwt_rule.mask_ranges(text, pattern, MASKING_POLICY)
            if native_spans is not None:
                spans.extend(native_spans)
                continue
        elif label == "webhook":
            native_spans = rust_webhook_rule.mask_ranges(text, pattern, MASKING_POLICY)
            if native_spans is not None:
                spans.extend(native_spans)
                continue
        spans.extend(
            span
            for match in pattern.finditer(text)
            if _requires_mask(text, span := _token_span(match))
        )

    if cookie_pattern is not None:
        masked = rust_cookie_guard.mask_cookie_tail(
            text, rendering_source, cookie_pattern, _requires_mask
        )
        if masked is not None:
            rendering_source = masked
        else:
            spans.extend(
                span
                for match in cookie_pattern.finditer(text)
                if _requires_mask(text, span := _token_span(match))
            )

    if (
        assignment_plan is not None
        and assignment_plan.assignments
        and not covered_assignments
        and not assignment_plan.token_labels
    ):
        masked = rust_assignment_mask.mask_standalone(
            text, rendering_source, assignment_plan, _ASSIGNMENT, _requires_mask
        )
        if masked is not None:
            rendering_source = masked
            covered_assignments = assignment_plan.assignments
            covered_subscripts = assignment_plan.subscripts
            covered_mongolian_prose = assignment_plan.mongolian_prose
            covered_mongolian_direct = assignment_plan.mongolian_direct
            covered_english_prose = assignment_plan.english_prose
    for pattern in assignment_patterns:
        if (
            (pattern is _ASSIGNMENT and covered_assignments)
            or (pattern is _SUBSCRIPT_ASSIGNMENT and covered_subscripts)
            or (pattern is _MONGOLIAN_PROSE and covered_mongolian_prose)
            or (pattern is _MONGOLIAN_ASSIGNMENT and covered_mongolian_direct)
            or (pattern is _PROSE_ASSIGNMENT and covered_english_prose)
        ):
            continue
        authorization_plan = native_batch.get("authorization_header")
        if pattern is _ASSIGNMENT and authorization_plan is not None:
            spans.extend(_redaction_assignment_spans(
                text, pattern, authorization_plan=authorization_plan
            ))
        else:
            spans.extend(_redaction_assignment_spans(text, pattern))

    pem = rust_pem_guard.mask_pem_tail(text, rendering_source, _private_key_payload_union)
    if pem is None:
        spans.extend(_private_key_payload_spans(text))
    else:
        rendering_source = pem
    spans.extend(_entropy_spans(text))

    return _mask_spans(rendering_source, spans)
