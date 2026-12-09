"""Real loopback HTTP requests and SQLite, using only synthetic transcripts."""

import hmac
import http.client
import json
import subprocess
import threading
from pathlib import Path

import pytest

TOKEN = "synthetic-ingest-token"
ORIGIN = "chrome-extension://" + "a" * 32
RAW = "  Сайн уу\n```py\n  print('漢字 🦦')\n```\n\t"


def payload(text=RAW):
    return {
        "source": "chatgpt-web",
        "adapter": "chatgpt-web",
        "conversations": [
            {
                "externalId": "synthetic-web",
                "title": "Synthetic browser conversation",
                "createdAt": None,
                "updatedAt": None,
                "metadata": {
                    "accountId": "synthetic-account",
                    "url": "https://chatgpt.com/c/synthetic-web",
                },
                "messages": [
                    {
                        "role": "user",
                        "content": text,
                        "createdAt": None,
                        "metadata": {"id": "user-native"},
                        "parts": [{"id": "p-1", "type": "text", "text": text}],
                    },
                    {
                        "role": "assistant",
                        "content": "DO NOT IMPORT",
                        "metadata": {"id": "hidden"},
                        "parts": [{"type": "thinking", "text": "DO NOT IMPORT"}],
                    },
                    {"role": "tool", "content": "DO NOT IMPORT", "metadata": {"id": "tool"}},
                    {
                        "role": "assistant",
                        "content": "",
                        "createdAt": None,
                        "metadata": {"id": "assistant-native"},
                        "parts": [
                            {
                                "type": "thinking",
                                "visibility": "ui",
                                "text": "  Visible summary.\n",
                            },
                            {"type": "text", "text": "  Final answer.\n"},
                        ],
                    },
                ],
            }
        ],
    }


@pytest.fixture
def running_server(tmp_path):
    from ai_memory.ingest import make_server

    database = tmp_path / "archive.sqlite3"
    server = make_server(database, TOKEN, port=0)
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        yield server, database
    finally:
        server.shutdown()
        server.server_close()
        worker.join(timeout=5)


def request(server, method="POST", path="/ingest", data=None, headers=None):
    body = json.dumps(data if data is not None else payload(), ensure_ascii=False).encode()
    defaults = {"Content-Type": "application/json", "Authorization": f"Bearer {TOKEN}"}
    defaults.update(headers or {})
    connection = http.client.HTTPConnection(*server.server_address, timeout=5)
    connection.request(method, path, body=body if method == "POST" else None, headers=defaults)
    response = connection.getresponse()
    result = response.status, dict(response.getheaders()), response.read()
    connection.close()
    return result


def archived(database):
    from ai_memory.store import Store

    with Store(database) as store:
        ids = [
            row[0] for row in store.connection.execute("SELECT id FROM conversations ORDER BY id")
        ]
        return [store.get_conversation(cid) for cid in ids]


def test_authenticated_ingest_preserves_raw_text_and_enables_publication(running_server):
    server, database = running_server
    assert server.server_address[0] == "127.0.0.1"
    status, headers, body = request(server, headers={"Origin": ORIGIN})
    assert status == 200
    assert json.loads(body) == {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
    assert headers["Access-Control-Allow-Origin"] == ORIGIN
    conversation = archived(database)[0]
    assert conversation["platform"] == "chatgpt"
    assert conversation["account"] == "synthetic-account"
    assert conversation["created_at"] is None
    assert [(m["role"], m["kind"], m["text"]) for m in conversation["messages"]] == [
        ("user", "text", RAW),
        ("assistant", "thinking_summary", "  Visible summary.\n"),
        ("assistant", "text", "  Final answer.\n"),
    ]
    assert "DO NOT IMPORT" not in json.dumps(conversation)


@pytest.mark.parametrize("legacy_archive", [False, True])
def test_direct_ingest_retains_legacy_identity_before_and_after_pairing(running_server, legacy_archive):
    from ai_memory.store import Store

    server, database = running_server
    if legacy_archive:
        # Synthetic pre-identity archive fixture, never a real archive.
        with Store(database) as store, store.connection:
            store.connection.execute("DELETE FROM settings WHERE key='archive_instance_id'")
    packet = payload()
    assert "archive_instance_id" not in packet
    assert "capturePrincipal" not in packet["conversations"][0]["metadata"]
    status, _, body = request(server, data=packet)
    assert status == 200
    assert json.loads(body) == {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
    before = archived(database)
    assert before[0]["account"] == "synthetic-account"
    with Store(database, existing=True) as store:
        before_pairing = store.get_setting("archive_instance_id")
        if legacy_archive:
            assert before_pairing is None
        else:
            assert isinstance(before_pairing, str) and len(before_pairing) == 32
    status, _, body = request(server, path="/auth/check", data={})
    assert status == 200
    packet["archive_instance_id"] = json.loads(body)["archive_instance_id"]
    with Store(database, existing=True) as store:
        assert store.get_setting("archive_instance_id") == packet["archive_instance_id"]
    if not legacy_archive:
        assert packet["archive_instance_id"] == before_pairing
    status, _, body = request(server, data=packet)
    assert status == 200
    assert json.loads(body) == {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}
    assert archived(database) == before


def test_reimports_edit_without_duplicates_and_partial_snapshot_keeps_history(running_server):
    server, database = running_server
    assert request(server)[0] == 200
    updated = payload("  edited text\n")
    updated["conversations"][0]["messages"] = [updated["conversations"][0]["messages"][0]]
    status, _, body = request(server, data=updated)
    assert status == 200
    assert json.loads(body) == {"conversations": 1, "created": 0, "updated": 1, "unchanged": 0}
    conversation = archived(database)[0]
    assert len(conversation["messages"]) == 3
    assert conversation["messages"][0]["text"] == "  edited text\n"
    assert request(server, data=updated)[0] == 200
    assert len(archived(database)[0]["messages"]) == 3


def test_later_full_snapshot_places_earlier_native_turns_before_known_suffix(running_server):
    server, database = running_server
    full = payload()
    partial = payload()
    partial["conversations"][0]["messages"] = partial["conversations"][0]["messages"][3:]
    assert request(server, data=partial)[0] == 200
    before = archived(database)[0]
    assert request(server, data=full)[0] == 200
    after = archived(database)[0]
    assert [m["text"] for m in after["messages"]] == [
        RAW,
        "  Visible summary.\n",
        "  Final answer.\n",
    ]
    assert [m["id"] for m in after["messages"][1:]] == [m["id"] for m in before["messages"]]
    receipt = json.loads(request(server, data=full)[2])
    assert receipt == {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}


def test_account_isolation_uses_provider_native_account_not_short_source_id(running_server):
    server, database = running_server
    assert request(server)[0] == 200
    other = payload()
    other["conversations"][0]["metadata"]["accountId"] = "second-synthetic-account"
    assert request(server, data=other)[0] == 200
    assert len(archived(database)) == 2


@pytest.mark.parametrize(
    ("adapter", "account_field"), [("chatgpt-web", "accountId"), ("claude-web", "orgId")]
)
def test_verified_browser_principals_keep_legacy_identities_separate(
    running_server, adapter, account_field
):
    server, database = running_server

    def packet(text, user=None, external_id="shared-test-chat"):
        data = payload(text)
        data["source"] = data["adapter"] = adapter
        chat = data["conversations"][0]
        chat["externalId"] = external_id
        chat["metadata"] = {account_field: "fixture-workspace"}
        if user is not None:
            chat["metadata"]["capturePrincipal"] = [user, "fixture-workspace"]
        return data

    assert request(server, data=packet("legacy"))[0] == 200
    legacy_id = archived(database)[0]["id"]

    for user in ("fixture-user-a", "fixture-user-b"):
        status, _, receipt = request(server, data=packet(user, user))
        assert status == 200
        assert json.loads(receipt)["created"] == 1

    by_text = {entry["messages"][0]["text"]: entry for entry in archived(database)}
    assert by_text["legacy"]["id"] == legacy_id
    assert len({row["id"] for row in by_text.values()}) == 3
    assert len({row["account"] for row in by_text.values()}) == 3
    for user in ("fixture-user-a", "fixture-user-b"):
        assert request(server, data=packet(user, user))[0] == 200
    assert len(archived(database)) == 3

    assert request(server, data=packet("ordinary", "fixture-user-a", "another-chat"))[0] == 200
    ordinary = next(row for row in archived(database) if row["external_id"] == "another-chat")
    ordinary_id = ordinary["id"]
    assert request(server, data=packet("updated", "fixture-user-a", "another-chat"))[0] == 200
    ordinary = next(row for row in archived(database) if row["external_id"] == "another-chat")
    assert ordinary["messages"][0]["text"] == "updated"
    assert ordinary["id"] == ordinary_id


def test_verified_browser_principal_requires_matching_native_workspace(running_server):
    server, database = running_server
    data = payload()
    data["conversations"][0]["metadata"]["capturePrincipal"] = ["fixture-user", "other-workspace"]
    assert request(server, data=data)[0] == 400
    assert archived(database) == []


@pytest.mark.parametrize(
    "authorization",
    ["", "Bearer wrong", "Basic synthetic-ingest-token", "Bearer synthetic-ingest-token-extra"],
)
def test_bad_authentication_cannot_write(running_server, authorization):
    server, database = running_server
    assert request(server, headers={"Authorization": authorization})[0] == 401
    assert archived(database) == []


@pytest.mark.parametrize(
    "headers",
    [
        {"Origin": "https://evil.example"},
        {"Origin": "null"},
        {"Origin": "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.evil"},
        {"Host": "evil.example"},
        {"Host": "127.0.0.1.evil.example"},
    ],
)
def test_untrusted_host_and_browser_origins_cannot_write(running_server, headers):
    server, database = running_server
    status, response_headers, _ = request(server, headers=headers)
    assert status == 403
    assert "Access-Control-Allow-Origin" not in response_headers
    assert archived(database) == []


def test_preflight_is_limited_to_authenticated_json_ingest(running_server):
    server, _ = running_server
    status, headers, _ = request(
        server,
        method="OPTIONS",
        headers={
            "Origin": ORIGIN,
            "Access-Control-Request-Method": "POST",
            "Access-Control-Request-Headers": "authorization, content-type",
            "Access-Control-Request-Private-Network": "true",
        },
    )
    assert status == 204
    assert headers["Access-Control-Allow-Origin"] == ORIGIN
    assert headers["Access-Control-Allow-Methods"] == "POST"
    assert headers["Access-Control-Allow-Private-Network"] == "true"
    assert (
        request(
            server,
            method="OPTIONS",
            headers={"Origin": ORIGIN, "Access-Control-Request-Method": "DELETE"},
        )[0]
        == 403
    )


def test_body_bound_and_input_validation_leave_archive_empty(running_server):
    from ai_memory.ingest import MAX_BODY_BYTES

    server, database = running_server
    assert request(server, headers={"Content-Length": str(MAX_BODY_BYTES + 1)})[0] == 413
    assert request(server, headers={"Content-Type": "text/plain"})[0] == 415
    assert (
        request(
            server,
            data={
                "source": "chatgpt-web",
                "adapter": "chatgpt-web",
                "conversations": [{"messages": []}],
            },
        )[0]
        == 400
    )
    batch = payload()
    batch["conversations"].append({"externalId": "invalid", "messages": "not a list"})
    assert request(server, data=batch)[0] == 400
    assert archived(database) == []


def test_health_reveals_only_status_and_unknown_routes_are_absent(running_server):
    server, _ = running_server
    status, _, body = request(server, method="GET", path="/health", headers={"Authorization": ""})
    assert status == 200
    assert json.loads(body) == {"status": "ok"}
    assert request(server, method="GET", path="/search")[0] == 404
    assert request(server, path="/sources")[0] == 404


def test_missing_server_token_is_rejected(tmp_path):
    from ai_memory.ingest import make_server

    with pytest.raises(ValueError, match="token"):
        make_server(tmp_path / "archive.db", "")


def test_real_extension_providers_roundtrip_to_archive(running_server):
    server, database = running_server
    script = Path(__file__).parents[1] / "vendor/hstry/extension/test/lossless.js"
    process = subprocess.run(
        ["node", str(script), "--json"], capture_output=True, text=True, check=True
    )
    packets = json.loads(process.stdout)
    assert len(packets) == 3
    for packet in packets:
        assert request(server, data=packet)[0] == 200
    conversations = archived(database)
    assert {c["platform"] for c in conversations} == {"chatgpt", "claude", "gemini"}
    for conversation in conversations:
        assert [m["text"] for m in conversation["messages"]] == [RAW, "  Visible answer.\n"]
        assert conversation["created_at"] is None
        assert all(m["timestamp"] is None for m in conversation["messages"])
        assert all(
            m["native_id"] and not m["native_id"].startswith("record:")
            for m in conversation["messages"]
        )


def test_visible_summary_changes_keep_the_native_final_text_identity(running_server):
    server, database = running_server
    assert request(server)[0] == 200
    before = archived(database)[0]
    final_id = next(
        message["native_id"]
        for message in before["messages"]
        if message["text"] == "  Final answer.\n"
    )
    next_packet = payload()
    next_packet["conversations"][0]["messages"][-1]["parts"] = [
        {"type": "text", "text": "  Edited final answer.\n"}
    ]
    assert request(server, data=next_packet)[0] == 200
    after = archived(database)[0]
    assert (
        next(message["text"] for message in after["messages"] if message["native_id"] == final_id)
        == "  Edited final answer.\n"
    )
    assert len(after["messages"]) == 3


def test_hidden_text_parts_are_not_archived(running_server):
    server, database = running_server
    data = payload()
    data["conversations"][0]["messages"][0]["parts"].append(
        {"type": "text", "visibility": "hidden", "text": "DO NOT IMPORT"}
    )
    assert request(server, data=data)[0] == 200
    assert "DO NOT IMPORT" not in json.dumps(archived(database))


def test_invalid_unicode_batch_is_rejected_before_any_conversation_is_written(running_server):
    server, database = running_server
    data = payload()
    invalid = payload("invalid \ud800")["conversations"][0]
    invalid["externalId"] = "invalid-unicode"
    data["conversations"].append(invalid)
    body = json.dumps(data, ensure_ascii=True).encode()
    connection = http.client.HTTPConnection(*server.server_address, timeout=5)
    connection.request(
        "POST",
        "/ingest",
        body,
        {"Content-Type": "application/json", "Authorization": f"Bearer {TOKEN}"},
    )
    response = connection.getresponse()
    assert response.status == 400
    response.read()
    connection.close()
    assert archived(database) == []


def test_extreme_body_length_header_is_rejected_without_parsing_large_integer(running_server):
    server, database = running_server
    assert request(server, headers={"Content-Length": "9" * 5000})[0] == 413
    assert archived(database) == []


def test_legacy_receiver_challenge_proof_wire_format(running_server):
    server, database = running_server
    challenge = "a1" * 32
    status, _, body = request(
        server, path="/auth/probe", data={"challenge": challenge}, headers={"Authorization": ""}
    )
    assert status == 200
    reply = json.loads(body)
    assert set(reply) == {
        "status",
        "service",
        "schema",
        "archive_id",
        "archive_instance_id",
        "proof",
    }
    assert (reply["status"], reply["service"], reply["schema"]) == ("ok", "ai-memory", 1)
    # Use the v1 wire bytes independently of the production encoder. An earlier
    # CLI or receiver must still agree on field order and JSON separators.
    signed = f'["{challenge}", "{reply["archive_id"]}", "{reply["archive_instance_id"]}"]'.encode()
    assert hmac.compare_digest(reply["proof"], hmac.digest(TOKEN.encode(), signed, "sha256").hex())
    assert archived(database) == []


def test_authenticated_connection_probe_initializes_identity_without_archiving(running_server):
    server, database = running_server
    status, headers, body = request(server, path="/auth/check", data={}, headers={"Origin": ORIGIN})
    assert status == 200
    from ai_memory.connection import archive_identity

    data = json.loads(body)
    instance_id = data.pop("archive_instance_id")
    assert isinstance(instance_id, str) and instance_id
    assert data == {
        "status": "ok",
        "service": "ai-memory",
        "schema": 1,
        "archive_id": archive_identity(database),
    }
    assert headers["Access-Control-Allow-Origin"] == ORIGIN
    assert archived(database) == []
    assert request(server)[0] == 200
    before = archived(database)
    assert request(server, path="/auth/check", data={})[0] == 200
    assert archived(database) == before


@pytest.mark.parametrize("authorization", ["", "Bearer wrong", "Basic synthetic-ingest-token"])
def test_connection_probe_requires_the_same_bearer_token(running_server, authorization):
    server, database = running_server
    assert (
        request(server, path="/auth/check", data={}, headers={"Authorization": authorization})[0]
        == 401
    )
    assert not database.exists()


@pytest.mark.parametrize("headers", [{"Host": "evil.example"}, {"Origin": "https://evil.example"}])
def test_connection_probe_rejects_untrusted_host_or_origin(running_server, headers):
    server, database = running_server
    status, response_headers, _ = request(server, path="/auth/check", data={}, headers=headers)
    assert status == 403
    assert "Access-Control-Allow-Origin" not in response_headers
    assert not database.exists()


def test_connection_preflight_is_only_allowed_on_recognized_routes(running_server):
    server, _ = running_server
    headers = {
        "Origin": ORIGIN,
        "Access-Control-Request-Method": "POST",
        "Access-Control-Request-Headers": "authorization, content-type",
    }
    for path in ("/auth/check", "/ingest"):
        assert request(server, method="OPTIONS", path=path, headers=headers)[0] == 204
    for path in ("/auth/check?query=1", "/unknown", "/health"):
        assert request(server, method="OPTIONS", path=path, headers=headers)[0] == 404


def test_connection_probe_rejects_unexpected_payload_without_archiving(running_server):
    server, database = running_server
    assert request(server, path="/auth/check", data=payload())[0] == 400
    assert request(server, path="/auth/check", data=[])[0] == 400
    assert not database.exists()


def test_real_worker_refuses_even_a_working_legacy_receiver_before_sending_credentials(
    running_server,
):
    server, database = running_server
    script = """
import { checkConnection } from './vendor/hstry/extension/worker-auth.js';
const settings = {port: Number(process.argv[1]), token: 'synthetic-ingest-token'};
const accepted = await checkConnection(settings);
const rejected = await checkConnection({...settings, token: 'wrong-private-token'});
process.stdout.write(JSON.stringify({accepted, rejected}));
"""
    result = subprocess.run(
        ["node", "--input-type=module", "-e", script, str(server.server_port)],
        cwd=Path(__file__).parents[1],
        capture_output=True,
        text=True,
        check=True,
        timeout=10,
    )
    data = json.loads(result.stdout)
    assert data["accepted"] == data["rejected"]
    assert data["accepted"]["ok"] is False
    assert data["rejected"]["ok"] is False
    assert data["rejected"]["code"] == "legacy_pairing"
    assert TOKEN not in result.stdout + result.stderr
    assert not database.exists()


def test_unchanged_replay_receipt_tracks_actual_revision(running_server):
    server, database = running_server
    first = json.loads(request(server)[2])
    revision = archived(database)[0]["revision"]
    second = json.loads(request(server)[2])
    assert second["updated"] == 0
    assert second["unchanged"] == 1
    assert first["unchanged"] == 0
    assert archived(database)[0]["revision"] == revision
    changed = json.loads(request(server, data=payload("edited synthetic text"))[2])
    assert changed["updated"] == 1 and changed["unchanged"] == 0


def test_authenticated_identity_survives_restart_but_not_database_replacement(running_server):
    server, database = running_server
    first = json.loads(request(server, path="/auth/check", data={})[2])
    assert isinstance(first.get("archive_instance_id"), str)
    assert first["archive_instance_id"]
    assert request(server)[0] == 200
    same = json.loads(request(server, path="/auth/check", data={})[2])
    assert same["archive_instance_id"] == first["archive_instance_id"]
    database.unlink()
    replaced = json.loads(request(server, path="/auth/check", data={})[2])
    assert replaced["archive_id"] == first["archive_id"]
    assert replaced["archive_instance_id"] != first["archive_instance_id"]
    assert archived(database) == []


def test_ingest_rejects_a_batch_bound_to_replaced_archive(running_server):
    server, database = running_server
    identity = json.loads(request(server, path="/auth/check", data={})[2])["archive_instance_id"]
    packet = payload()
    packet["archive_instance_id"] = identity
    assert request(server, data=packet)[0] == 200
    database.unlink()
    status, _, body = request(server, data=packet)
    assert status == 409
    assert json.loads(body) == {"error": "archive_changed"}
    assert archived(database) == []


def test_real_byte_chunk_transport_preserves_text_order_identity_and_replay(running_server):
    """Exercise shared extension serializer over real local HTTP into SQLite."""
    server, database = running_server
    script = """
import {requestGroups,MAX_BODY_BYTES} from './vendor/hstry/extension/transport.js';
const port=Number(process.argv[1]);
const headers={'Content-Type':'application/json',Authorization:'Bearer synthetic-ingest-token'};
const identity=await (await fetch(`http://127.0.0.1:${port}/auth/check`,{method:'POST',headers,body:'{}'})).json();
const text='漢🦦\\n '.repeat(1_000_000);
const conversation={externalId:'long',title:'Synthetic chunked conversation',updatedAt:1700000000000,metadata:{accountId:'native-account'},messages:Array.from({length:3},(_,i)=>({role:i%2?'assistant':'user',content:text,metadata:{id:`native-${i}`}}))};
const groups=requestGroups('chatgpt-web','chatgpt-web','configured-account',[conversation],identity.archive_instance_id);
const receipts=[];
for(let replay=0;replay<2;replay++){
 const round=[];
 for(const group of groups)for(const body of group.bodies){
  if(new TextEncoder().encode(body).length>MAX_BODY_BYTES)throw new Error('unsafe body');
  const response=await fetch(`http://127.0.0.1:${port}/ingest`,{method:'POST',headers,body});
  if(!response.ok)throw new Error(`unexpected HTTP ${response.status}`);
  round.push(await response.json());
 }
 receipts.push(round);
}
process.stdout.write(JSON.stringify(receipts));
"""
    result = subprocess.run(
        ["node", "--input-type=module", "-e", script, str(server.server_port)],
        cwd=Path(__file__).parents[1],
        capture_output=True,
        text=True,
        check=True,
        timeout=40,
    )
    receipts = json.loads(result.stdout)
    assert len(receipts[0]) == 3
    assert sum(receipt["created"] for receipt in receipts[0]) == 1
    assert all(receipt["unchanged"] == 1 and receipt["updated"] == 0 for receipt in receipts[1])
    conversation = archived(database)[0]
    assert conversation["account"] == "native-account"
    assert [message["native_id"] for message in conversation["messages"]] == [
        "native-0",
        "native-1",
        "native-2",
    ]
    assert [message["sequence"] for message in conversation["messages"]] == [1, 2, 3]
    assert all(message["text"] == "漢🦦\n " * 1_000_000 for message in conversation["messages"])
