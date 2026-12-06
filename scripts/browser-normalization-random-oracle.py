"""Seeded provider-shape browser frames and legacy normalization, synthetic only."""

import json
import os
import random
import struct
import subprocess
import sys
from pathlib import Path

from ai_memory.ingest import _normalize_packet


def frame(value, indent):
    body = json.dumps(value, ensure_ascii=False, indent=indent, allow_nan=False).encode()
    return struct.pack("=I", len(body)) + body


def generate():
    rng = random.Random(0x439A)
    samples = ["Q\r\n", "Монгол ", "🦀", "\u0000control\t", "\u200b"]
    for adapter in ("chatgpt-web", "claude-web", "dot-web"):
        for i in range(64):
            dot = adapter == "dot-web"
            room = f"{i + 1:064x}~{rng.randrange(1 << 128):032x}"
            account = f"SyntheticAccount-{rng.randrange(999_999)}"
            messages = []
            for j in range(1 + rng.randrange(12)):
                ms = rng.randrange(4_102_444_800_001)
                text = rng.choice(samples) + str(j)
                row = {
                    "role": rng.choice(["user", "assistant"]),
                    "content": text,
                    "createdAt": ms,
                    "updatedAt": rng.choice([None, ms + 10 if ms < 4_102_444_799_990 else ms]),
                    "model": None if dot else rng.choice([None, "basic", "other"]),
                    "metadata": {"id": f"Stable_{i}~{j}"},
                }
                if not dot:
                    if rng.randrange(4) == 0:
                        row["metadata"]["channel"] = "analysis"
                    if rng.randrange(3) == 0:
                        row["metadata"]["kind"] = "progress"
                    if rng.randrange(2) == 0:
                        row["parts"] = [
                            {
                                "type": rng.choice(["text", "thinking"]),
                                "visibility": rng.choice(["ui", "hidden", "public"]),
                                "text": rng.choice(samples),
                            }
                            for _ in range(1 + rng.randrange(4))
                        ]
                messages.append(row)
            metadata = {
                "orgId" if adapter == "claude-web" else "accountId": account,
                "capturePrincipal": [f"SyntheticPrincipal_{i}", account],
                "url": f"https://chatgpt.com/dots/{room}" if dot else "https://example.test",
            }
            yield {
                "adapter": adapter,
                "source": adapter,
                "archive_instance_id": "a" * 32,
                "account": rng.choice([None, "higher-level-account-not-used"]),
                "conversations": [
                    {
                        "externalId": f"dot:{room}" if dot else f"stable-{i}",
                        "provider": "openai" if adapter != "claude-web" else "anthropic",
                        "title": rng.choice(samples),
                        "metadata": metadata,
                        "messages": messages,
                    }
                ],
            }


def canonical_chatgpt():
    rng = random.Random(0x43554E)
    sample = ["a", "Монгол ", "🦀", "\r\n", "\u0000t"]
    for i in range(64):
        ident = f"026871df-2ec9-308f-80af-{i:012x}"
        account = f"acct-verified-{rng.randrange(800000)}"
        messages = []
        for j in range(1 + rng.randrange(10)):
            parts = [rng.choice(sample) for _ in range(1 + rng.randrange(4))]
            info = {"id": f"source-{i}-{j}"}
            if j % 3 == 0:
                info["kind"] = "progress"
            messages.append(
                {
                    "role": rng.choice(["assistant", "user"]),
                    "createdAt": rng.choice([None, rng.randrange(4_102_444_800_001)]),
                    "model": rng.choice([None, "shown-model", "second"]),
                    "content": "".join(parts),
                    "metadata": info,
                    "parts": [
                        {"id": f"p-{j * 4 + k + 1}", "type": "text", "text": text}
                        for k, text in enumerate(parts)
                    ],
                }
            )
        yield {
            "adapter": "chatgpt-web",
            "source": "chatgpt-web",
            "archive_instance_id": "a" * 32,
            "account": "untrusted-fallback-account",
            "conversations": [
                {
                    "externalId": ident,
                    "provider": "openai",
                    "title": rng.choice(sample),
                    "createdAt": rng.randrange(4_102_444_800_001),
                    "updatedAt": rng.randrange(4_102_444_800_001),
                    "model": next(
                        (message["model"] for message in reversed(messages) if message["model"]),
                        None,
                    ),
                    "metadata": {
                        "url": f"https://chatgpt.com/c/{ident}",
                        "accountId": account,
                        "capturePrincipal": [f"user-{i}", account],
                    },
                    "messages": messages,
                }
            ],
        }


def canonical_claude():
    rng = random.Random(0x434C41)
    clock_fixtures = [1700000000123, 1700000000456, None, None]
    if node := os.environ.get("AI_MEMORY_NODE_PROVIDER_ORACLE_BIN"):
        provider = Path(__file__).resolve().parents[1] / "vendor/hstry/extension/lib/common.js"
        source = f"""
          import {{toMs}} from {json.dumps(provider.as_uri())};
          process.stdout.write(JSON.stringify([
              toMs("2023-11-14T23:13:20.123456+01:00"),
              toMs(1700000000.4567), toMs(null), toMs("not-a-timestamp")
          ]));
        """
        actual = json.loads(
            subprocess.check_output([node, "--input-type=module", "-e", source], timeout=5)
        )
        assert actual == clock_fixtures
        clock_fixtures = actual
    sample = ["Visible", "Монгол ", "🦀", "\r\n", "\u0000t"]
    for i in range(192):
        ident = f"6f9401a2-d6ec-4c97-8ec9-{i:012x}"
        org = f"{rng.randrange(1 << 32):08X}-Verified_Org-{i}"
        short = "".join(ch for ch in org if ch.isascii() and ch.isalnum())[:8].lower()
        messages = []
        for j in range(1 + rng.randrange(10)):
            parts = [
                rng.choice(sample) + str(j) for _ in range(1 if i < 64 else rng.randrange(2, 5))
            ]
            text = "".join(parts)
            messages.append(
                {
                    "role": rng.choice(["assistant", "user"]),
                    "createdAt": rng.choice([*clock_fixtures, rng.randrange(4_102_444_800_001)]),
                    "model": rng.choice([None, "shown-model", "second"]),
                    "content": text,
                    "metadata": {"id": f"claude-stable-source-{i}-{j}"},
                    "parts": [
                        {"id": f"p-{4 * j + k + 1}", "type": "text", "text": value}
                        for k, value in enumerate(parts)
                    ],
                }
            )
        yield {
            "adapter": "claude-web",
            "source": f"claude-web-{short}" if i >= 128 else "claude-web",
            "archive_instance_id": "a" * 32,
            "account": "untrusted-fallback-account",
            "conversations": [
                {
                    "externalId": ident,
                    "provider": "anthropic",
                    "title": rng.choice(sample),
                    "createdAt": clock_fixtures[i % len(clock_fixtures)],
                    "updatedAt": rng.randrange(4_102_444_800_001),
                    "model": rng.choice([None, "conversation-model-not-derived"]),
                    "metadata": {
                        "url": f"https://claude.ai/chat/{ident}",
                        "orgId": org,
                        "capturePrincipal": [f"claude-user-{i}", org],
                    },
                    "messages": messages,
                }
            ],
        }


if __name__ == "__main__":
    for payload in [*generate(), *canonical_chatgpt(), *canonical_claude()]:
        sys.stdout.buffer.write(frame(payload, 1) + frame(_normalize_packet(payload), None))
