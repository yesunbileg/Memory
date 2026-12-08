"""Private local policy-3 oracle for native owners.

No archive, provider, account, transport, or MCP request handling here. Raw
fields are accepted only over the local worker's anonymous stdin. Replies
contain coordinates, booleans, wall-clock components, or exact byte receipts;
never field text or authority to approve, enqueue, or publish a snapshot.
"""

import hashlib
import json
import os
import sys
from datetime import datetime
from zoneinfo import ZoneInfo

POLICY = 3
GRAMMAR = bytes.fromhex("cae90a0f239d52d0f3e77bb7b8d54c894e364d5ca501356c7e9d11bc9464289e")
MAX_FIELD = 2 * 1024 * 1024
MAX_OUTBOUND_WORDS = 500_000
MAX_REQUEST = 6 * MAX_FIELD + 1024
MAX_RESPONSE = 2 * 1024 * 1024
MAX_SPANS = 100_000
MAX_TIMESTAMP = 4096
MAX_CALLS = 65_536
MAX_SESSION_BYTES = 64 * 1024 * 1024


class Refused(Exception):
    pass


def _unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise Refused()
        result[key] = value
    return result


def _invalid_constant(_):
    raise Refused()


def _complete_oracle():
    # Use the authoritative policy, including all already-integrated native
    # rule families and their canonical fallbacks. Never a partial detector.
    from . import privacy

    if (type(privacy.MASKING_POLICY) is not int or privacy.MASKING_POLICY != POLICY
            or privacy._residual_proof_grammar() != GRAMMAR):
        raise Refused()
    return privacy


def _spans(text, masked):
    """Losslessly project canonical redaction to Unicode scalar coordinates.

    The renderer applies stars, preserving CR/LF. Any output not representable
    in that exact form is unsupported; never invent a partial span plan.
    """
    if type(masked) is not str or len(masked) != len(text):
        raise Refused()
    result = []
    start = None
    for pos, (old, new) in enumerate(zip(text, masked, strict=True)):
        if old != new:
            if new != "*" or old in "\r\n":
                raise Refused()
            if start is None:
                start = pos
        elif start is not None:
            result.append([start, pos])
            start = None
            if len(result) > MAX_SPANS:
                raise Refused()
    if start is not None:
        result.append([start, len(text)])
    if len(result) > MAX_SPANS:
        raise Refused()
    return result


def _clock(stamp):
    # Same fromisoformat, Z handling, tzinfo check and zone as
    # SegmentBuilder.compact_message_heading. Invalid/naive values have no
    # timestamp suffix; unavailable tzdata is an oracle failure, not UTC.
    if not stamp:
        return None
    try:
        value = datetime.fromisoformat(stamp.replace("Z", "+00:00"))
        if value.tzinfo is not None:
            value = value.astimezone(ZoneInfo("Asia/Ulaanbaatar"))
            return [value.month, value.day, value.hour, value.minute]
    except (ValueError, OverflowError):
        pass
    return None


def _verify_outbound(text):
    """Return positive evidence for these bytes only, never publish authority."""
    if type(text) is not str:
        raise Refused()
    try:
        raw = text.encode("utf-8")
        if not 0 < len(raw) <= MAX_FIELD or len(text.split()) > MAX_OUTBOUND_WORDS:
            raise Refused()
        oracle = _complete_oracle()
        # The complete publication fence, including the structured YAML gate
        # before checking the redaction fixed point and independent findings.
        if oracle.reject_unmasked_yaml_default(text) is not None:
            raise Refused()
        redacted = oracle.redact_sensitive(text)
        if type(redacted) is not str or redacted != text:
            raise Refused()
        findings = oracle.find_sensitive(text)
        if type(findings) is not list or findings:
            raise Refused()
        return {"snapshot_sha256": hashlib.sha256(raw).hexdigest(), "byte_length": len(raw)}
    except Exception:
        # Do not leak failure details, and never emit a negative-looking
        # successful reply that a native caller might mistake for a verdict.
        raise Refused() from None


def evaluate(raw):
    if not 0 < len(raw) <= MAX_REQUEST:
        raise Refused()
    request = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique,
                         parse_constant=_invalid_constant)
    if (type(request) is not dict
            or request.keys() != {"version", "policy", "operation", "text"}
            or type(request["version"]) is not int or request["version"] != 1
            or type(request["policy"]) is not int or request["policy"] != POLICY
            or type(request["operation"]) is not str):
        raise Refused()
    operation, text = request["operation"], request["text"]
    if operation == "compact_clock":
        if text is not None and (type(text) is not str or len(text.encode("utf-8")) > MAX_TIMESTAMP):
            raise Refused()
        result = _clock(text)
    elif operation == "verify_outbound":
        result = _verify_outbound(text)
    elif operation in ("spans", "finds_secret"):
        if type(text) is not str or len(text.encode("utf-8")) > MAX_FIELD:
            raise Refused()
        oracle = _complete_oracle()
        if operation == "spans":
            result = _spans(text, oracle.redact_sensitive(text))
        else:
            findings = oracle.find_sensitive(text)
            if type(findings) is not list or any(type(label) is not str for label in findings):
                raise Refused()
            result = bool(findings)
    else:
        raise Refused()
    reply = json.dumps({"version": 1, "policy": POLICY, "operation": operation,
                        "sha256": hashlib.sha256(raw).hexdigest(), "result": result},
                       separators=(",", ":")).encode("ascii")
    if len(reply) > MAX_RESPONSE:
        raise Refused()
    return reply


def _deny_external_effects(event, _args):
    # Defense in depth for trusted installed Python code, not an OS sandbox.
    # The complete portable oracle needs neither subprocesses nor networking.
    if event.startswith(("subprocess.", "socket.", "os.exec", "os.spawn", "os.posix_spawn", "os.fork")) or event == "os.system":
        raise PermissionError("local oracle only")


def _portable_only():
    # Before importing privacy, select its existing missing-helper fallback.
    # Importing the package is side-effect free at the pinned baseline.
    # No changes to policy functions or grammar; all canonical checks still run.
    from . import _native_helpers

    _native_helpers.bundled_helper = lambda _name: None
    sys.addaudithook(_deny_external_effects)


def serve(reader, writer):
    """One serial session. EOF ends it; any refusal poisons the entire worker."""
    calls = total = 0
    while True:
        raw = reader.readline(MAX_REQUEST + 2)
        if not raw:
            return
        if not raw.endswith(b"\n") or len(raw) > MAX_REQUEST + 1:
            raise Refused()
        calls += 1
        total += len(raw)
        if calls > MAX_CALLS or total > MAX_SESSION_BYTES:
            raise Refused()
        reply = evaluate(raw[:-1]) + b"\n"
        total += len(reply)
        if total > MAX_SESSION_BYTES:
            raise Refused()
        writer.write(reply)
        writer.flush()


def main():
    try:
        if expected := os.environ.get("AI_MEMORY_PRIVATE_WORKER_PARENT"):
            from .rust_worker_parent import bind

            if not bind(expected):
                return 1
        # Save the private reply fd, then silence BOTH Python and native-fd
        # diagnostics before importing the canonical masking implementation.
        with os.fdopen(os.dup(sys.stdout.fileno()), "wb") as replies:
            with open(os.devnull, "wb") as sink:
                os.dup2(sink.fileno(), sys.stdout.fileno())
                os.dup2(sink.fileno(), sys.stderr.fileno())
                _portable_only()
                serve(sys.stdin.buffer, replies)
        return 0
    except Exception:
        # No partial verdict on this frame, no exception strings, no retry.
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
