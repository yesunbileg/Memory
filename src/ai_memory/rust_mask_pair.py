"""Combine provider, Google-cookie, and query replacements in one bounded child."""

import os
import re
import struct
import subprocess

from . import rust_cookie_guard as cookies
from . import rust_provider_guard as providers
from ._native_helpers import bundled_helper

_OFFSET = struct.Struct("<I")
# Keep the extended default within the document-scale range measured faster
# end to end. Larger documents keep the established pair plus Python query.
_MAX_TRIPLE_CHARS = 1536 * 1024


def _required_supported_spans(text, cut, pattern, requires_mask):
    result = []
    for span in cookies._required_spans(text, cut, pattern, requires_mask):
        # A short value can rely on context outside the native subwindow.
        # If legacy requires it, this batch is incomplete by construction.
        if span[1] - span[0] in {4, 8} or len(result) >= cookies._MAX_RECORDS:
            return None
        result.append(span)
    return result


def _combined_patches(cookies_patches, query_patches):
    merged = []
    for start, end, stars in sorted((*cookies_patches, *query_patches)):
        if merged and start <= merged[-1][1]:
            first, last, previous = merged[-1]
            if end > last:
                merged[-1] = (first, end, previous + stars[last - start :])
        else:
            merged.append((start, end, stars))
    return merged


def _mask_tail(
    text: str,
    provider_hints: tuple[str, ...],
    provider_pattern: re.Pattern[bytes],
    cookie_pattern: re.Pattern[str],
    requires_mask,
    query_pattern: re.Pattern[str] | None = None,
) -> str | None:
    cookie_cut = cookies._cookie_tail_start(text, cookies._MIN_MASK_CHARS)
    if cookie_cut is None:
        return None
    provider_cut = providers._provider_tail_start(text, provider_hints)
    if provider_cut is None or provider_cut > cookie_cut:
        return None
    expected = _required_supported_spans(text, cookie_cut, cookie_pattern, requires_mask)
    if expected is None:
        return None
    if query_pattern is not None:
        # The hard space/tab/CR/LF cut cannot split a query match. If the
        # prefix has both kinds of required syntax, don't assume it's clean.
        if text.find("=", 0, provider_cut) >= 0 and (
            text.find("?", 0, provider_cut) >= 0 or text.find("&", 0, provider_cut) >= 0
        ):
            return None
        expected_queries = _required_supported_spans(
            text, provider_cut, query_pattern, requires_mask
        )
        if not expected_queries:
            return None
    else:
        expected_queries = []
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return None
        tail = text[provider_cut:].encode("utf-8")
        offset = len(text[provider_cut:cookie_cut].encode("utf-8"))
        request = b"PCQ2" if query_pattern is not None else b"PCQ1"
        result = subprocess.run(
            [binary, "--mask-provider-cookie-tail"],
            input=request + _OFFSET.pack(offset) + tail,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        reply = result.stdout
        magic = b"PCM2" if query_pattern is not None else b"PCM1"
        header = 12 if query_pattern is not None else 8
        if result.returncode or result.stderr or len(reply) < header or not reply.startswith(magic):
            return None
        cookie_packet_from = header + _OFFSET.unpack_from(reply, 4)[0]
        query_packet_from = (
            cookie_packet_from + _OFFSET.unpack_from(reply, 8)[0]
            if query_pattern is not None
            else len(reply)
        )
        if not cookie_packet_from <= query_packet_from <= len(reply):
            return None
        provider = providers._checked_mask(tail, reply[header:cookie_packet_from], provider_pattern)
        if provider is None:
            return None
        patches = cookies._verified_cookie_patches(
            text,
            text[cookie_cut:],
            cookie_cut,
            reply[cookie_packet_from:query_packet_from],
            cookie_pattern,
            requires_mask,
            expected=expected,
        )
        if patches is None:
            return None
        if query_pattern is not None:
            query_patches = cookies._verified_cookie_patches(
                text,
                text[provider_cut:],
                provider_cut,
                reply[query_packet_from:],
                query_pattern,
                requires_mask,
                expected=expected_queries,
                magic=b"QRM1",
            )
            if query_patches is None:
                return None
            patches = _combined_patches(patches, query_patches)
        return cookies._overlay(text[:provider_cut] + provider, patches)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None


def mask_tail_pair(text, provider_hints, provider_pattern, cookie_pattern, requires_mask):
    return _mask_tail(text, provider_hints, provider_pattern, cookie_pattern, requires_mask)


def mask_tail_triple(
    text, provider_hints, provider_pattern, cookie_pattern, query_pattern, requires_mask
):
    if len(text) > _MAX_TRIPLE_CHARS:
        return None
    return _mask_tail(
        text, provider_hints, provider_pattern, cookie_pattern, requires_mask, query_pattern
    )
