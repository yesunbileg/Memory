"""Regenerate synthetic v3 entropy decisions with the production Python oracle."""

import argparse
import json
from pathlib import Path

from ai_memory.privacy import _entropy_spans

OUTPUT = Path(__file__).parent / "fixtures" / "entropy_python_oracle.json"
BALANCED = "0123456789GHIJKLMNOPQRSTUVWXYZabcdef"
TOKEN = "g0Q1r2S3t4U5v6W7x8Y9zAaBbCcDdEeFfGgHh"
REGULAR = {
    "explicit_high": TOKEN,
    "utf8_adjacent_anchoring": f"☃{TOKEN}界",
    "minimum_short_token": TOKEN[:27],
    "minimum_length_token": TOKEN[:28],
    "pure_hex_exclusion": "aB01cDeF2345aB01cDeF2345aB01cDeF2345",
    "no_ascii_digit_exclusion": "AbCdEfGhIjKlMnOpQrStUvWxYz-_-_-abcdefgh",
    "no_ascii_letter_exclusion": "1234567890________--------1234567890",
    "low_entropy": "g" * 30 + "01234",
    "exact_threshold_power_of_two_counts": BALANCED[:16] * 2,
    "threshold_below": BALANCED[:15] * 3,
    "threshold_above": BALANCED[:17] * 3,
    "fully_closed_public_pem": f"-----BEGIN SSH PUBLIC KEY-----\n{TOKEN}\n-----END PUBLIC KEY-----",
    "unterminated_public_pem": f"-----BEGIN PUBLIC KEY-----\n{TOKEN}\n",
    "private_pem_not_entropy_exempt": (
        f"-----BEGIN RSA PRIVATE KEY-----\n{TOKEN}\n-----END RSA PRIVATE KEY-----"
    ),
    "public_label_case_sensitive": (
        f"-----BEGIN ssh PUBLIC KEY-----\n{TOKEN}\n-----END PUBLIC KEY-----"
    ),
    "first_public_end_may_be_differently_labeled": (
        f"-----BEGIN RSA PUBLIC KEY-----\n{TOKEN}\n-----END OTHER PUBLIC KEY-----\n{TOKEN}"
    ),
    "two_public_blocks_with_one_gap": (
        f"-----BEGIN PUBLIC KEY-----\n{TOKEN}\n-----END PUBLIC KEY-----\n {TOKEN} \n"
        f"-----BEGIN PUBLIC KEY-----\n{TOKEN}\n-----END PUBLIC KEY-----"
    ),
    "path_excludes_entire_item_not_only_nearest_run": f"{TOKEN};{TOKEN}/trailer {TOKEN}",
    "windows_path_and_native_delimiters": f"α\\{TOKEN} ({TOKEN})[{TOKEN}]{{{TOKEN}}}|{TOKEN}",
    "unicode_spaces_are_not_token_item_delimiters": f"{TOKEN}\u2003/path {TOKEN}\t/path",
    "unicode_newline_is_not_a_token_item_delimiter": f"{TOKEN}\u2028/path {TOKEN}\n/path",
    "bare_punctuation_inside_item": f"{TOKEN};{TOKEN},{TOKEN}",
    "known_delimiters_break_item": f"\a<{TOKEN}>/ `{TOKEN}`/ \"{TOKEN}\"/ '{TOKEN}'/",
}
BORDERLINE = {
    "threshold_non_power_of_two_python_included": BALANCED[:16] * 3,
    "threshold_non_power_of_two_python_excluded": BALANCED[:16] * 7,
}


def positions(text):
    def as_bytes(position):
        return len(text[:position].encode("utf-8"))

    return [[as_bytes(start), as_bytes(end)] for start, end in _entropy_spans(text)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    cases = []
    for name, text in REGULAR.items():
        cases.append([name, text, positions(text), []])
    for name, text in BORDERLINE.items():
        cases.append([name, text, positions(text), [[0, len(text.encode("utf-8"))]]])
    expected = json.dumps(cases, indent=2) + "\n"
    if args.check:
        if OUTPUT.read_text(encoding="utf-8") != expected:
            parser.error("The checked-in fixture differs from the production Python entropy oracle")
    else:
        OUTPUT.write_text(expected, encoding="utf-8")


if __name__ == "__main__":
    main()
