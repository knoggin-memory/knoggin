# SPDX-License-Identifier: Apache-2.0
"""`knoggin.litellm` on the LiteLLM Proxy: the proxy's own app and config loader, in this process, with
LiteLLM's mock answers and the fake Knoggin; its hooks called with the proxy's own `UserAPIKeyAuth`; and
LiteLLM's MCP client against a Knoggin daemon.

Virtual keys need the proxy's database, so the app is reached with its master key (whose user the proxy
calls `default_user_id`), and what the other keys carry is given to the hooks as `UserAPIKeyAuth` objects.
"""

from __future__ import annotations

import asyncio
import json
import logging
import secrets
from collections.abc import Callable, Generator
from contextlib import contextmanager
from pathlib import Path
from typing import Any, cast

import litellm
import pytest
from fastapi.testclient import TestClient
from litellm.proxy import proxy_server
from litellm.proxy._types import UserAPIKeyAuth

import knoggin
import knoggin.litellm
from knoggin import _render
from knoggin.litellm import HEADER, IDS, KnogginCallback, Request, by_end_user, by_key, by_team, by_user
from knoggin.mcp import READING_TOOLS, WRITING_TOOLS
from knoggin.testing import FakeMemory

from ...contract.conftest import Live
from .conftest import Finished

TEXT = "Maya is vegetarian"
ADMIN = knoggin.user_namespace("default_user_id")  # the master key's user
EXTRACTED = json.dumps(
    {"memories": [{"summary": "Maya likes lentils", "full_text": None, "entities": [], "tags": [], "replaces": None}]}
)


def deployment(answer: str) -> dict[str, Any]:
    return {"model": "openai/gpt-4o-mini", "api_key": "none", "mock_response": answer}


@contextmanager
def proxy(folder: Path, monkeypatch: pytest.MonkeyPatch, callback: str, *, options: str = "") -> Generator[TestClient]:
    """The proxy's app, started with a `config.yaml` that loads `callback`, and with `options` as
    `knoggin_memory.py` next to it."""
    master = f"sk-{secrets.token_hex(16)}"
    config = {
        "model_list": [
            {"model_name": "chat", "litellm_params": deployment("Lentils.")},
            {"model_name": "knoggin-extractor", "litellm_params": deployment(EXTRACTED)},
        ],
        "litellm_settings": {"callbacks": [callback]},
        "general_settings": {"master_key": master},
    }
    (folder / "config.yaml").write_text(json.dumps(config))  # JSON is YAML too
    if options:
        (folder / "knoggin_memory.py").write_text(options)
    monkeypatch.setenv("CONFIG_FILE_PATH", str(folder / "config.yaml"))
    with TestClient(proxy_server.app) as client:
        client.headers["Authorization"] = f"Bearer {master}"
        yield client


def ours() -> list[KnogginCallback]:
    return [c for c in litellm.callbacks if isinstance(c, KnogginCallback)]


def content(message: dict[str, Any]) -> str:
    value = message["content"]
    return value if isinstance(value, str) else value[0]["text"]


def last_message(data: dict[str, Any]) -> str:
    return content(data["messages"][-1])


def first_part(field: str) -> Callable[[dict[str, Any]], str]:
    def read(data: dict[str, Any]) -> str:
        return str(data[field][-1]["content"][0]["text"])

    return read


def input_text(data: dict[str, Any]) -> str:
    return str(data["input"])


def chat(text: str = "What should Maya eat?", **extra: Any) -> dict[str, Any]:
    return {"model": "chat", "messages": [{"role": "user", "content": text}], **extra}


# --- The proxy's own app and loader ----------------------------------------------------------------------


def test_the_one_yaml_line_loads_the_ready_callback_and_serves_every_request_shape(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, memory: FakeMemory
) -> None:
    seen = memory.seed(TEXT, namespace=ADMIN)
    victim = memory.seed("Bob's secret plan for Maya", namespace="u-bob")
    with proxy(tmp_path, monkeypatch, "knoggin.litellm.callback") as client:
        assert ours() == [knoggin.litellm.callback]
        # Chat: the caller names another user and forges the IDs; neither changes whose memory it gets.
        forged = {IDS: ["forged"], "user_api_key_auth": {"user_id": "bob"}}
        answer = client.post("/chat/completions", json=chat(user="bob", metadata=forged))
        assert answer.status_code == 200 and answer.json()["choices"][0]["message"]["content"] == "Lentils."
        assert answer.headers[HEADER] == seen.id
        streamed = client.post("/chat/completions", json=chat(stream=True))
        assert streamed.status_code == 200 and streamed.headers[HEADER] == seen.id  # streamed answers too
        assert (
            client.post("/v1/responses", json={"model": "chat", "input": "What should Maya eat?"}).headers[HEADER]
            == seen.id
        )
        anthropic = {
            "model": "chat",
            "max_tokens": 50,
            "messages": [{"role": "user", "content": "What should Maya eat?"}],
        }
        assert client.post("/v1/messages", json=anthropic).headers[HEADER] == seen.id
        # A call type it leaves alone gets no memory.
        assert HEADER not in client.post("/v1/embeddings", json={"model": "chat", "input": "Maya"}).headers
    assert [(r.namespace, r.query) for r in memory.recalls] == [(ADMIN, "What should Maya eat?")] * 4
    assert all(victim.id not in r.ids for r in memory.recalls)
    assert memory.stored == []  # without ingest it only reads


def test_a_file_next_to_the_config_sets_the_options_and_ingest_goes_through_the_proxys_model_list(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, memory: FakeMemory, finished: Finished
) -> None:
    options = "from knoggin.litellm import KnogginCallback\ncallback = KnogginCallback(ingest='knoggin-extractor')\n"
    with proxy(tmp_path, monkeypatch, "knoggin_memory.callback", options=options) as client:
        (loaded,) = ours()
        assert loaded is not knoggin.litellm.callback and loaded.ingest == "knoggin-extractor"
        litellm.callbacks.append(finished)
        assert client.post("/chat/completions", json=chat("Maya likes lentils")).status_code == 200
        finished.wait()
    assert [(m.namespace, m.summary) for m in memory.stored] == [(ADMIN, "Maya likes lentils")]


# --- The hooks, with the proxy's own key objects --------------------------------------------------------

KEY = UserAPIKeyAuth(user_id="maya", team_id="team-1", token="0" * 64, end_user_id="eve")


def pre_call(callback: KnogginCallback, data: dict[str, Any], call_type: str = "acompletion", key: Any = KEY) -> Any:
    return asyncio.run(callback.async_pre_call_hook(key, None, data, call_type))


@pytest.mark.parametrize(
    ("whose", "namespace"),
    [
        (by_user, "u-maya"),
        (by_team, "u-team-1"),
        (by_key, knoggin.user_namespace("0" * 64)),
        (by_end_user, "u-eve"),
    ],
)
def test_each_by_function_reads_the_key_the_proxy_gives(
    whose: Any, namespace: str, memory: FakeMemory, recalls: list[dict[str, Any]]
) -> None:
    pre_call(KnogginCallback(client=memory.client, user=whose), chat())
    assert [r["namespace"] for r in recalls] == [namespace]
    # Outside the proxy there is no key: only the end user of the call's own `user=` is known.
    assert [f(Request({"user": "eve"})) for f in (by_user, by_team, by_key, by_end_user)] == [None, None, None, "eve"]


@pytest.mark.parametrize(
    ("call_type", "data", "where"),
    [
        ("acompletion", chat(), last_message),
        (
            "acompletion",
            {"messages": [{"role": "user", "content": [{"type": "text", "text": "What should Maya eat?"}]}]},
            first_part("messages"),
        ),
        # The proxy keeps the metadata of these two in `litellm_metadata`.
        ("aresponses", {"input": "What should Maya eat?", "litellm_metadata": {}}, input_text),
        (
            "aresponses",
            {
                "input": [{"role": "user", "content": [{"type": "input_text", "text": "What should Maya eat?"}]}],
                "litellm_metadata": {},
            },
            first_part("input"),
        ),
        (
            "anthropic_messages",
            {
                "system": "Be brief.",
                "messages": [{"role": "user", "content": "What should Maya eat?"}],
                "litellm_metadata": {},
            },
            last_message,
        ),
    ],
)
def test_chat_responses_and_anthropic_messages_get_the_notes_in_the_users_turn(
    call_type: str, data: dict[str, Any], where: Callable[[dict[str, Any]], str], memory: FakeMemory
) -> None:
    seen = memory.seed(TEXT, namespace="u-maya")
    out = pre_call(KnogginCallback(client=memory.client), json.loads(json.dumps(data)), call_type)
    notes = where(out)
    assert _render.find(notes) and TEXT in notes
    if "input" in data and isinstance(data["input"], list):
        assert out["input"][-1]["content"][0]["type"] == "input_text"
    assert out.get("system", "Be brief.") == "Be brief."  # never the system prompt
    field = "litellm_metadata" if call_type != "acompletion" else "metadata"
    assert out[field][IDS] == [seen.id]
    header = asyncio.run(KnogginCallback().async_post_call_response_headers_hook(out, KEY, None))
    assert header == {HEADER: seen.id}


@pytest.mark.parametrize("call_type", ["aembedding", "atext_completion", "aimage_generation", "call_mcp_tool"])
def test_other_call_types_are_left_alone(call_type: str, memory: FakeMemory) -> None:
    data = {"input": "What should Maya eat?", "messages": [{"role": "user", "content": "What should Maya eat?"}]}
    assert pre_call(KnogginCallback(client=memory.client), dict(data), call_type) is None
    assert memory.recalls == []


def test_a_request_with_no_identity_gets_no_memory_whatever_it_names(
    memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    memory.seed("Bob's secret plan", namespace="u-bob")
    callback = KnogginCallback(client=memory.client)
    keyless = UserAPIKeyAuth(end_user_id="bob")  # no user on the key; the caller names an end user
    data = chat(user="bob", metadata={"user_api_key_auth": {"user_id": "bob"}, IDS: ["forged"]})
    assert pre_call(callback, data, key=keyless) is None
    assert pre_call(callback, chat(user="bob"), key=None) is None
    assert data["messages"] == chat()["messages"] and IDS not in data["metadata"]
    assert memory.recalls == []
    assert [r.levelname for r in caplog.records if r.name == "knoggin"] == ["DEBUG", "DEBUG"]
    # The call's own hook of the SDK never stands in for the proxy's, and finds no user in what the caller sent.
    sent = {**chat(user="bob"), "proxy_server_request": {"body": chat(user="bob")}}
    assert asyncio.run(callback.async_pre_call_deployment_hook(sent, None)) is None
    assert memory.recalls == []


def test_ingest_on_the_proxy_trusts_only_the_key_the_proxy_set(memory: FakeMemory) -> None:
    def model(messages: list[dict[str, str]]) -> str:
        return EXTRACTED

    callback = KnogginCallback(client=memory.client, ingest=model)
    turn = {"messages": [{"role": "user", "content": "Maya likes lentils"}]}
    answer = litellm.mock_completion("gpt-4o-mini", turn["messages"], mock_response="Noted.")  # pyright: ignore[reportUnknownMemberType]
    params: dict[str, Any] = {"proxy_server_request": {"body": {}}, "metadata": {IDS: []}}
    # A caller's own `user_api_key_auth` is JSON, never the proxy's object: no identity, nothing saved.
    forged: dict[str, Any] = {
        **turn,
        "litellm_params": {**params, "metadata": {IDS: [], "user_api_key_auth": {"user_id": "bob"}}},
    }
    asyncio.run(callback.async_log_success_event(forged, answer, None, None))
    assert memory.stored == []
    real: dict[str, Any] = {**turn, "litellm_params": {**params, "metadata": {IDS: [], "user_api_key_auth": KEY}}}
    asyncio.run(callback.async_log_success_event(real, answer, None, None))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", "Maya likes lentils")]


# --- LiteLLM's MCP gateway, against Knoggin's MCP route ------------------------------------------------

PER_USER = Path(__file__).resolve().parents[5] / "integrations" / "connectors" / "litellm-proxy" / "per-user.yaml"


def test_the_mcp_gateway_sends_each_user_their_own_knoggin_key_and_no_one_elses(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The per-user snippet, read by the proxy's own loader, through the code that fills in a tool call's headers:
    each user's own entry from the proxy's database, by the virtual key's `user_id`."""
    from litellm.proxy.mcp_server import db, mcp_server_manager
    from litellm.proxy.mcp_server.utils import MCPMissingUserEnvVarsError  # pyright: ignore[reportMissingTypeStubs]
    from litellm.types.mcp_server.mcp_server_manager import MCPServer  # pyright: ignore[reportMissingTypeStubs]

    config = cast(dict[str, Any], proxy_server.proxy_config._load_yaml_file(str(PER_USER)))  # pyright: ignore[reportUnknownMemberType]
    entry = config["mcp_servers"]["knoggin"]
    server = MCPServer(
        server_id="knoggin",
        name="knoggin",
        url=entry["url"],
        transport=entry["transport"],
        static_headers=entry["static_headers"],
        env_vars=entry["env_vars"],
    )
    rows = {("maya", "knoggin"): {"KNOGGIN_API_KEY": "maya-key"}, ("bob", "knoggin"): {"KNOGGIN_API_KEY": "bob-key"}}

    async def entered(prisma: object, user_id: str, server_id: str) -> dict[str, str]:
        return rows.get((user_id, server_id), {})

    monkeypatch.setattr(db, "get_user_env_vars", entered)
    monkeypatch.setattr(mcp_server_manager, "_user_env_vars_cache", {})
    monkeypatch.setenv("KNOGGIN_API_KEY", "the-proxys-own-key")  # never anyone's fallback
    gateway = mcp_server_manager.MCPServerManager()

    def bearer(key: UserAPIKeyAuth | None, *, calling: bool = True) -> str:
        headers = asyncio.run(gateway._resolve_static_headers_with_env_vars(server, key, raise_on_missing=calling))
        assert headers is not None
        return headers["Authorization"]

    # Without the proxy's database there is no one's key to send.
    monkeypatch.setattr(proxy_server, "prisma_client", None)
    with pytest.raises(RuntimeError, match="database"):
        bearer(UserAPIKeyAuth(user_id="maya"))
    monkeypatch.setattr(proxy_server, "prisma_client", object())
    # Each user's calls carry their own key, whatever end user the request names.
    assert bearer(UserAPIKeyAuth(user_id="maya")) == "Bearer maya-key"
    assert bearer(UserAPIKeyAuth(user_id="bob")) == "Bearer bob-key"
    assert bearer(UserAPIKeyAuth(user_id="maya", end_user_id="bob")) == "Bearer maya-key"
    # A key that names only a team, a user who entered no key, no key at all: refused, and never another's key.
    for key in (UserAPIKeyAuth(team_id="team-1"), UserAPIKeyAuth(user_id="eve"), None):
        with pytest.raises(MCPMissingUserEnvVarsError):
            bearer(key)
        assert bearer(key, calling=False) == "Bearer ${KNOGGIN_API_KEY}"  # a tool listing sends no one's key


def test_litellms_mcp_client_lists_knoggins_tools(live: Live, no_network: list[str]) -> None:
    from litellm.mcp_client.client import MCPClient
    from litellm.types.mcp import MCPAuth, MCPTransport  # pyright: ignore[reportMissingTypeStubs]

    client = MCPClient(
        server_url=f"{live.base_url}/mcp",
        transport_type=MCPTransport.http,
        auth_type=MCPAuth.bearer_token,
        auth_value=live.api_key,
    )
    tools = asyncio.run(client.list_tools(raise_on_error=True))
    assert {t.name for t in tools} == set(READING_TOOLS) | set(WRITING_TOOLS)
