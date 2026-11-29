# SPDX-License-Identifier: Apache-2.0
"""LiteLLM's tests reach nothing outside the machine: its switches are set before LiteLLM is imported.

- `LITELLM_LOCAL_MODEL_COST_MAP` and `LITELLM_LOCAL_ANTHROPIC_BETA_HEADERS`: the cost map and the Anthropic
  beta headers that ship with LiteLLM, not the ones it would fetch from GitHub at import.
- `LITELLM_OFFLINE_MODE`: nothing else LiteLLM fetches on its own (catalogs, tokenizers).
- `LITELLM_TELEMETRY_DISABLED`: the proxy's usage telemetry stays off whatever its database says.

LiteLLM has no tracing of its own that is on by default: its loggers (Langfuse, OpenTelemetry and the
others) run only when named, and these tests name none.

The model is `scripted/<name>`, a LiteLLM custom provider that answers from a script with LiteLLM's own
`mock_completion` and keeps what each call sent.
"""

import json
import os
import queue

os.environ["LITELLM_LOCAL_MODEL_COST_MAP"] = "True"
os.environ["LITELLM_LOCAL_ANTHROPIC_BETA_HEADERS"] = "True"
os.environ["LITELLM_OFFLINE_MODE"] = "true"
os.environ["LITELLM_TELEMETRY_DISABLED"] = "true"

from collections.abc import Iterator  # after the switches above
from dataclasses import dataclass
from typing import Any

import litellm
import pytest
from litellm.integrations.custom_logger import CustomLogger
from litellm.llms.custom_llm import CustomLLM

from knoggin._fake import FakeServer
from knoggin.litellm import _own
from knoggin.testing import FakeMemory, fake


@dataclass
class Call:
    """One call the scripted model got."""

    model: str
    messages: list[dict[str, Any]]
    optional_params: dict[str, Any]
    metadata: dict[str, Any]


class Scripted(CustomLLM):
    """A model that answers from `answers` in turn (an exception is raised), and the calls it got."""

    def __init__(self) -> None:
        super().__init__()  # pyright: ignore[reportUnknownMemberType]
        self.answers: list[str | Exception] = []
        self.calls: list[Call] = []

    def _answer(self, model: str, messages: list[Any], optional_params: dict[str, Any], litellm_params: Any) -> Any:
        params: dict[str, Any] = litellm_params or {}
        self.calls.append(Call(model, [dict(m) for m in messages], dict(optional_params), params.get("metadata") or {}))
        answer = self.answers.pop(0) if self.answers else "Done."
        if isinstance(answer, Exception):
            raise answer
        return litellm.mock_completion(model, messages, mock_response=answer)  # pyright: ignore[reportUnknownMemberType]

    def completion(self, model: str, messages: list[Any], *args: Any, **kwargs: Any) -> Any:
        return self._answer(model, messages, kwargs["optional_params"], kwargs.get("litellm_params"))

    async def acompletion(self, model: str, messages: list[Any], *args: Any, **kwargs: Any) -> Any:
        return self._answer(model, messages, kwargs["optional_params"], kwargs.get("litellm_params"))


class Finished(CustomLogger):
    """Says when LiteLLM has run the success events of a call, the extraction model's own left out. LiteLLM runs
    the events of one call in the order of `litellm.callbacks`, on a thread or a task of its own."""

    def __init__(self) -> None:
        super().__init__()  # pyright: ignore[reportUnknownMemberType]
        self.done: queue.Queue[None] = queue.Queue()

    def log_success_event(self, kwargs: Any, response_obj: Any, start_time: Any, end_time: Any) -> None:
        if not _own(kwargs):
            self.done.put(None)

    async def async_log_success_event(self, kwargs: Any, response_obj: Any, start_time: Any, end_time: Any) -> None:
        self.log_success_event(kwargs, response_obj, start_time, end_time)

    def wait(self) -> None:
        self.done.get(timeout=10)


@pytest.fixture
def finished() -> Finished:
    return Finished()


@pytest.fixture
def scripted() -> Iterator[Scripted]:
    model = Scripted()
    litellm.custom_provider_map = [{"provider": "scripted", "custom_handler": model}]
    yield model
    litellm.custom_provider_map = []


@pytest.fixture(autouse=True)
def no_callbacks_left() -> Iterator[None]:
    """Each test sets its own `litellm.callbacks`; none outlives it."""
    yield
    litellm.logging_callback_manager._reset_all_callbacks()  # type: ignore[no-untyped-call]
    litellm.turn_off_message_logging = False


@pytest.fixture
def recalls(monkeypatch: pytest.MonkeyPatch) -> list[dict[str, Any]]:
    """The body of every recall the fake is sent, with the namespace it names."""
    seen: list[dict[str, Any]] = []
    route = FakeServer.route

    def recording(self: FakeServer, request: Any, headers: dict[str, str]) -> Any:
        if request.url.path == "/v1/recall":
            seen.append({**json.loads(request.content), "namespace": request.headers.get("Knoggin-Namespace")})
        return route(self, request, headers)

    monkeypatch.setattr(FakeServer, "route", recording)
    return seen


@pytest.fixture
def memory() -> Iterator[FakeMemory]:
    with fake() as m:
        yield m
