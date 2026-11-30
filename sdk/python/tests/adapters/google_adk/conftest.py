# SPDX-License-Identifier: Apache-2.0
"""Google ADK's tests export nothing. ADK sends spans, metrics and logs only through an OpenTelemetry SDK
provider with an exporter: the endpoints it would export to are cleared, and OpenTelemetry's own switch
turns every SDK provider off, before ADK is imported, so no exporter thread is made whatever the
environment says."""

import os

os.environ["OTEL_SDK_DISABLED"] = "true"
for name in (
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
):
    os.environ.pop(name, None)
