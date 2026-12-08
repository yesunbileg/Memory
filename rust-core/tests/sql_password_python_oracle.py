"""Generate synthetic policy-3 SQL span fixtures from active CPython policy."""

import json
from itertools import product
from pathlib import Path

from ai_memory.privacy import _token_patterns, _token_span

TARGET = Path(__file__).with_name("fixtures") / "sql_password_python_oracle.json"


def examples():
    yield from (
        "",
        " \n\r\t\x1c\n  CREATE USER Zh WITH PASSWORD 'буруу😀';\r\n",
        "ordinary\r -- temp password no\n-- temporary password yes",
        "\n\n-- temp password first -- temporary password second",
        "-- temporary password first -- temporary password '';",
        "CREATE USER Fixture WITH PASSWORD 'first'; -- temp password second",
        "CREATE USER Fixture WITH PASSWORD ''; -- temp password second",
        "CREATE USER PASSWORD this-does-not-match",
        "CREATE USER  PASSWORD fixture",
        "alter rolEX password user-fixture",
        "ALTER ROLE Ж pAſSWORD \"тест😀\"",
        "ALTER ROLE Ж WİTH PASSWORd data;",
        "ALTER ROLE Ж WıTH PASSWORd data;",
        "ŻCREATE USERFixture PASSWORD test",
        "CREATE USER Fixture PASSWORD test",
        "create user Demo password Ж--\ncreate user Another password Z",
        "-- temp password Ж--\n-- temporary password Ч",
        "\x1c\u0085CREATE USER test password candidate\x1dmore",
        "CREATE USER test password;\n-- TEMP PASSWORD key",
        "Код😀 -pfeature\r\nALTER РОЛЬ test password skipped",
    )
    for command, target, sep, modifier, value in product(
        ("create", "aLTeR"),
        ("user A", "role-f", "user", "users"),
        (" ", "\t", "  ", "\u00A0"),
        ("password", "with password", "WİTH pAſſWord", "without password"),
        (" 'тест😀';", "\tfoo", "'bad'", " ''", " \u0085none"),
    ):
        yield f"{command}{sep}{target} {modifier}{value}\r\n"
    for first, last, sep, value in product(
        ("-- temp password base ", "unrelated ", "CREATE USER Ж PASSWORD original "),
        ("temp", "temporary", "template", "tEmP", "temporAry"),
        (" ", "\t", "\u2009", ""),
        ("'дата😀'", '"word"', "data;other", "''", "", " data\x1celse"),
    ):
        yield f"\n{first}---{sep}{last}{sep}password {value}"


def spans(text):
    pattern = dict(_token_patterns(text, text.casefold())).get("sql_password")
    if pattern is None:
        return []
    return [
        [len(text[:start].encode()), len(text[:end].encode())]
        for result in pattern.finditer(text)
        for start, end in [_token_span(result)]
    ]


if __name__ == "__main__":
    rows = [[text, spans(text)] for text in examples()]
    TARGET.write_text(json.dumps(rows, ensure_ascii=False, separators=(",", ":")) + "\n")
