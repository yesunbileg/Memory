"""Regenerate the synthetic v3 publication YAML residual guard oracle."""

import argparse
import hashlib
import json
import sys
import unicodedata
from itertools import product
from pathlib import Path

from ai_memory.privacy import has_unmasked_yaml_default

OUTPUT = Path(__file__).parent / "fixtures" / "yaml_default_python_oracle.json"
CASES = {
    "quoted_password_default": 'db_password:\n  default: "toy example phrase"',
    "quoted_secret_example": "db.secret:\n example: 'toy phrase'",
    "quoted_api_key_uppercase": 'SERVICE-API-KEY:\n DEFAULT:\t"fixture" # comment',
    "nested_credential": 'safe:\n db.secret:\n  config:\n   default: "toy phrase"',
    "same_indent": 'password:\n default: "******"\nexample: "toy phrase"',
    "tab_equals_space_indent": ' password:\n\tdefault: "toy phrase"',
    "tab_increases_indent": ' password:\n\t default: "toy phrase"',
    "comment_does_not_pop_scope": 'password:\n# ignored comment\n default: "toy phrase"',
    "unrelated_unindent_pops_scope": 'password:\nlabel:\n default: "toy phrase"',
    "parent_survives_inner_scope": 'password:\n  secret:\n   # ignored\n  default: "toy phrase"',
    "safe_noncredential_parent": 'theme:\n default: "toy phrase"',
    "nonempty_parent_value": 'password: other\n default: "toy phrase"',
    "parent_comment": 'password:\t # comment: "this does not count"\n default: "toy phrase"',
    "parent_is_a_word_not_key_syntax": '`password`:\n default: "toy phrase"',
    "empty_value": "password:\n example: ''",
    "masked_value": 'password:\n default: "******" # comment',
    "reserved_short_value_has_no_context_exemption": 'password:\n example: "test" # fixture',
    "documentation_phrase_does_not_exempt": 'password:\n default: "toy fixture phrase"',
    "placeholder_env": 'secret:\n default: "YOUR_API_KEY_HERE"',
    "placeholder_unicode_re_case": 'secret:\n default: "your_İſKı_here"',
    "placeholder_angle": 'password:\n default: "<insert token>"',
    "empty_angle_is_value": 'password:\n default: "<>"',
    "nested_angle_is_value": 'password:\n default: "<one<two>>"',
    "literal_escaped_quotes": 'password:\n default: "a\\"payload" # trailing',
    "literal_single_doubling": "password:\n default: 'a''payload' # trailing",
    "unterminated_double": 'password:\n default: "a\\"',
    "unterminated_single": "password:\n default: 'a''",
    "extra_quote": "password:\n default: 'toy phrase''' extra",
    "noncomment_trailing_text": 'password:\n default: "toy phrase" trailing',
    "colon_inside_value": 'password:\n example: "toy: value"',
    "raw_double_escape_is_not_masked": 'password:\n default: "\\*"',
    "inline_literal_not_subkey": 'password: "toy phrase"',
    "unquoted_default_not_this_gate": "password:\n default: toy phrase",
    "nonascii_horizontal_separator": 'password:\n\u00a0default: "toy phrase"',
    "combining_prefix_nonword": 'किपassword:\n default: "toy phrase"',
    "unicode_letter_prefix": '𐐀password:\n default: "toy phrase"',
    "casefold_password_sharp_s_is_not_regex_match": 'paßword:\n default: "toy phrase"',
    "long_s_key": 'ſecret:\n default: "toy phrase"',
    "dotted_i_provides_api_hint": 'apİ_key:\n default: "toy phrase"',
    "dotless_i_lacks_prefilter_hint": 'apı_key:\n default: "toy phrase"',
    "dotless_i_with_hint_in_comment": '# paßword hints\napı_key:\n default: "toy phrase"',
    "unicode_kelvin_in_key": 'api_Key:\n default: "toy phrase"',
    "double_quoted_credential_mapping_key": '"api_key" : # comments\n default: "toy phrase"',
    "space_before_bare_key_delimiter": 'service_api_key : # comment\n default: "toy phrase"',
    "tab_before_bare_key_delimiter": "admin.password\t:\n example: 'toy phrase'",
    "single_quoted_credential_mapping_key": "'admin.password':\n example: 'fictional phrase only'",
    "quoted_public_sibling_keeps_default": "'password':\n default: '******'\n'public':\n default: 'title'",
    "mismatched_credential_mapping_quote": "'admin.password\":\n default: 'title'",
    "combined_docs_shape": 'public:\n title: "safe"\nPASSWORD:\n example: "Your-value-here"\n',
}
for ending in ("\n", "\r\n", "\r", "\v", "\f", "\x1c", "\x1d", "\x1e", "\x85", "\u2028", "\u2029"):
    CASES[f"line_separator_{ending.encode().hex()}"] = ending.join(
        ("password:", ' default: "toy phrase"')
    )


MATRIX = {
    "keys": [
        "password:",
        "password : # comment",
        "admin.password\t:",
        "db-ſecret: # comment",
        "123apİkey:",
        "apı_key:",
        "paßword:",
        "pass-word:",
        "file_password: other",
        "🧱password:",
        "SECRET:\t",
        "apıkey:",
        "'admin.password':",
        '"API_KEY" : # comment',
        "\"admin.password':",
    ],
    "indents": [["", " "], [" ", "\t"], [" ", "\t "], ["\t", "\t\t"], [" ", ""]],
    "clauses": [
        'default: "toy phrase"',
        "EXAMPLE: 'a''b'",
        "Default: 'your-key-here'",
        'default: "<use sample>"',
        'default: "*****"',
        'example: "fixture"',
        'DEFAULT: "x" # api',
        'default: "x" trailing',
        'default "x"',
        'default:\t"x" ',
        'default: "a\\"b" ',
        "default: 'a'' ",
        "example: null",
        "default: ''",
        'default: "YOUR__KEY_HERE"',
    ],
    "line_endings": [
        "\n",
        "\r\n",
        "\r",
        "\v",
        "\f",
        "\x1c",
        "\x1d",
        "\x1e",
        "\x85",
        "\u2028",
        "\u2029",
    ],
}


def matrix_oracle():
    outcomes = [
        has_unmasked_yaml_default(f"{parent}{key}{ending}{child}{clause}")
        for key, (parent, child), clause, ending in product(*MATRIX.values())
    ]
    return {
        **MATRIX,
        "cases": len(outcomes),
        "holds": sum(outcomes),
        "outcomes_sha256": hashlib.sha256(bytes(outcomes)).hexdigest(),
    }


def cutoff_oracle():
    row = "é" * 63 + "\n"
    cap = 2 * 1024 * 1024
    cases = []
    for literal in ["fictional phrase only", "*" * 21]:
        tail = f'\napi_key:\n  default: "{literal}"\n'
        results = []
        for size in (cap, cap + 1):
            count, spaces = divmod(size - len(tail.encode()), len(row.encode()))
            text = row * count + " " * spaces + tail
            assert len(text.encode()) == size
            results.append(has_unmasked_yaml_default(text))
        cases.append({"tail": tail, "holds": results})
    return {"size_bytes": cap, "row": row, "cases": cases}


def casefold_projection_sha256():
    # Normalized projection for ASCII substring queries. Use a sentinel for any
    # non-letter; adjacent separators are equivalent for ASCII substring
    # matching. Separating input scalars keeps the digest unambiguous.
    digest = hashlib.sha256()
    for cp in range(sys.maxunicode + 1):
        projection = "".join(ch if "a" <= ch <= "z" else "." for ch in chr(cp).casefold())
        while ".." in projection:
            projection = projection.replace("..", ".")
        digest.update(projection.encode("ascii"))
        digest.update(b"\0")
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if (
        sys.implementation.name != "cpython"
        or sys.version_info[:2] != (3, 12)
        or unicodedata.unidata_version != "15.0.0"
    ):
        parser.error("Regeneration requires CPython 3.12 and Unicode 15.0.0")
    result = {
        "casefold_projection_sha256": casefold_projection_sha256(),
        "cases": [[name, text, has_unmasked_yaml_default(text)] for name, text in CASES.items()],
        "matrix": matrix_oracle(),
        "cutoff": cutoff_oracle(),
    }
    expected = json.dumps(result, indent=2) + "\n"
    if args.check:
        if OUTPUT.read_text(encoding="utf-8") != expected:
            parser.error("The checked-in oracle differs from the production Python 3.12 guard")
    else:
        OUTPUT.write_text(expected, encoding="utf-8")


if __name__ == "__main__":
    main()
