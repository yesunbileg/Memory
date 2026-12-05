"""Regenerate raw synthetic v3 command-password and pgpass byte-span fixtures."""

import argparse
import json
from pathlib import Path

from ai_memory.privacy import _token_patterns, _token_span

OUTPUT = Path(__file__).parent / "fixtures" / "legacy_password_python_oracle.json"
LABELS = ("command_password", "pgpass")
CASES = {
    "curl_short_long_flags": (
        "curl -u api:toy-short https://example.invalid\n"
        "  curl --user operator:toy-long https://example.invalid"
    ),
    "casefold_without_raw_hint": "CURL -U x:toy-uppercase\nSQLPLUS app/toy-plain",
    "casefold_with_raw_hint": (
        "# curl and sqlplus are valid hints\nCURL --UſER user:toy-token\nſqlpluſ operator/toy-still"
    ),
    "earliest_valid_flag_after_invalid": (
        "curl -u user:$VAR -u other:toy-next\ncurl -u empty: --user other:toy-later"
    ),
    "earliest_of_multiple_valid_flags": "curl -u a:toy-first --user b:toy-second",
    "embedded_flag_pattern": "curl --metadata=prefix-u user:toy-raw-regex",
    "prompt_noncommand_and_cross_line": (
        "$ curl -u name:skip\ncurl-tool -u name:skip\ncurl --empty\n-u name:skip"
    ),
    "cr_stops_lazy_options": "curl option\r -u name:skip\n\tcurl -u name:toy-before\rtrail",
    "not_a_line_after_carriage_return": "ignored\rsqlplus user/skip\n sqlplus user/toy-lf",
    "quote_value_at_space": "curl -u name:toy/value'quote\nsqlplus app/toy@example.invalid",
    "non_ascii_prefix_username_and_value": "  curl -u үйл:утга\n\tsqlplus 😀/токен",
    "python_only_whitespace_range": "curl -u name:toy\x1cother\ncurl -u no\x1fyes:skip",
    "curl_missing_delimiters": 'curl -u :skip\ncurl --user name skip\ncurl -u a:"skip',
    "sqlplus_missing_delimiters": "sqlplus /skip\nsqlplus app/$VAR\nsqlplus app/\tignored",
    "pgpass_host_and_fields": (
        "db.example.invalid:5432:demo-db:owner:toy:colon:pass\n"
        "CONTAINER-02:21:fixture:_user:toypass"
    ),
    "pgpass_cpython_decimal_not_numeric": (
        "db:１２:demo:user:toy-fullwidth\n"
        "db:٢٤:demo:user:toy-arabic\n"
        "db:\U0001d7d8\U0001d7d9:demo:user:toy-supplementary\n"
        "db:²²:demo:user:skip\n"
        "db:ⅢⅣ:demo:user:skip"
    ),
    "pgpass_unicode_word_classes": (
        "db:22:данс:хүн:утга\n"
        "शि:22:demo:user:skip-mark\n"
        "𐐀:22:demo:user:toy-supplementary\n"
        "²:22:demo:user:toy-numeric-host"
    ),
    "pgpass_min_max_and_missing": (
        "db:1:x:y:skip\ndb:12:x:y:toy-min\ndb:12345:x:y:toy-max\n"
        "db:123456:x:y:skip\ndb:12::y:skip\ndb:12:x::skip\ndb:12:x:y:"
    ),
    "pgpass_excludes_crlf_and_trailing_space": (
        "db:20:x:y:skip\r\ndb:20:x:y:skip \ndb:20:x:y:toy-lf\ndb:20:x:y:toy-eof"
    ),
    "pgpass_no_unanchored_match": (
        " db:22:x:y:skip\nserver=outer:22:x:y:skip\ndb:33:x:y:skip\vnext\rdb:22:x:y:skip"
    ),
}


def expected_spans(text):
    def as_bytes(position):
        return len(text[:position].encode("utf-8"))

    checks = dict(_token_patterns(text, text.casefold()))
    return {
        label: [
            [as_bytes(start), as_bytes(end)]
            for start, end in map(_token_span, checks[label].finditer(text))
        ]
        if label in checks
        else []
        for label in LABELS
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    expected = (
        json.dumps([[name, text, expected_spans(text)] for name, text in CASES.items()], indent=2)
        + "\n"
    )
    if args.check:
        if OUTPUT.read_text(encoding="utf-8") != expected:
            parser.error("The checked-in fixture differs from the production Python raw scanner")
    else:
        OUTPUT.write_text(expected, encoding="utf-8")


if __name__ == "__main__":
    main()
