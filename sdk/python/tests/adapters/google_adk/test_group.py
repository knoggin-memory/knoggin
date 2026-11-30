# SPDX-License-Identifier: Apache-2.0
"""The Google ADK dependency group, the network guard of the adapter tests, and telemetry off."""

from __future__ import annotations

import pytest
from google.adk.telemetry.tracing import tracer
from opentelemetry.sdk.trace import TracerProvider

from ..frameworks import check_group, check_no_network


def test_the_group_installs_the_extra_and_import_knoggin_leaves_it_out() -> None:
    check_group("google-adk", "google.adk")


def test_no_connection_leaves_the_machine(no_network: list[str]) -> None:
    check_no_network(no_network)


def test_adk_records_no_span_whatever_the_environment_says(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_ENDPOINT", "http://192.0.2.1:4318")
    with tracer.start_as_current_span("probe") as span:
        assert not span.is_recording()
    # The provider ADK's own set-up (and `adk web`) would install records nothing either.
    assert not TracerProvider().get_tracer("probe").start_span("probe").is_recording()
