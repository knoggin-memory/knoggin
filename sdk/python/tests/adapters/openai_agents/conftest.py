# SPDX-License-Identifier: Apache-2.0
"""The OpenAI Agents SDK's tests export no traces: tracing is off before the SDK is imported, and off in the
SDK itself, so its exporter thread never sends a run, whatever the environment says."""

import os

os.environ["OPENAI_AGENTS_DISABLE_TRACING"] = "1"

from agents import set_tracing_disabled  # after the switch above

set_tracing_disabled(True)
