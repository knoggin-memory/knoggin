# SPDX-License-Identifier: Apache-2.0
"""LangChain's tests send nothing to LangSmith: its tracing is off before LangChain is imported.

LangSmith reads LANGSMITH_TRACING_V2 first, then LANGCHAIN_TRACING_V2, then LANGSMITH_TRACING, and the
first one set decides; all three are false here, so a tracing setting of the developer's own never turns
on its background thread that sends runs.
"""

import os

for name in ("LANGSMITH_TRACING_V2", "LANGCHAIN_TRACING_V2", "LANGSMITH_TRACING"):
    os.environ[name] = "false"
