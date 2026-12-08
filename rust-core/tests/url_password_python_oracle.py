"""Write synthetic URL fixtures using the production Python URL password regex."""

import json
from pathlib import Path

from ai_memory.privacy import PATTERNS

SCHEME_CASES = [
    "https",
    "HTTP",
    "git+http",
    "a.b-2",
    "ſsh",
    "Ks",
    "İs",
    "ı",
    "9https",
    "9.https",
    "+https",
    "-https",
    "Жhttps",
    "Ж.https",
    "Ж\u0345https",
    "_https",
    "9+https",
    "",
]

INPUTS = [
    *(f"{scheme}://demo:páss🙂word@example.invalid" for scheme in SCHEME_CASES),
    "😀 https://:demo-value@example.invalid\r\nssh://x:中文@example.invalid",
    "https://name:@example.invalid",
    "https://no-password@example.invalid",
    "https://a/b:c@",
    "https://a:b/c@",
    "https://a:b c@",
    "https://a:b\x1cc@",
    "https://a\u0085b:c@",
    "https://a:b\u200bc@",
    "https://a:b:c@",
    "https://a:b@c@",
    "https://a:b@https://a:c@",
    "https://a:<b>\u2003http://x:c@",
    "https://a:xhttp://b:second@",
    "https://a: first://b:second@",
    "https://u:p://demo:q@",
    "https://u:p@#https://u:q@",
    "see [https://user:<synthetic>@host.invalid]",
    "http://example.invalid:80/path",
    "a" * 173 + "://demo:" + "b" * 179,
    "a:" * 129 + "//demo:x@",
]


def fixtures():
    pattern = PATTERNS["url_password"]
    return [
        [
            value,
            [
                [len(value[:start].encode()), len(value[:end].encode())]
                for match in pattern.finditer(value)
                for start, end in [match.span("value")]
            ],
        ]
        for value in INPUTS
    ]


if __name__ == "__main__":
    target = Path(__file__).with_name("fixtures") / "url_password_python_oracle.json"
    target.write_text(json.dumps(fixtures(), ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
