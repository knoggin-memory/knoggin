<!-- Checked against the LiteLLM Proxy 1.110 source (its MCP server config, the stdio switch and the Responses MCP tool) on 2026-11-29. -->

# LiteLLM Proxy

The LiteLLM Proxy's MCP gateway hands Knoggin's tools to every model and agent behind the proxy. Merge one of the two files into the proxy's `config.yaml`, with your server's address in place of `memory.example.com`, and restart the proxy.

- `per-user.yaml`: each user of the proxy reaches their own Knoggin store. Each user enters their own Knoggin API key (`KNOGGIN_API_KEY`, a variable of scope `user`), and the proxy sends it to Knoggin as the bearer token.
- `team.yaml`: everyone shares one team store, through a key of a shared Knoggin app in the proxy's environment (`KNOGGIN_TEAM_API_KEY`). For a team store that should only be read, use a read-only key.

Always set `transport`. For a Knoggin on the proxy's own machine, use the stdio bridge instead of an address, and set `LITELLM_ENABLE_MCP_STDIO=true` in the proxy's environment, without which LiteLLM does not start stdio servers:

```yaml
mcp_servers:
  knoggin:
    transport: "stdio"
    command: "knoggin"
    args: ["mcp"]
```

The bridge reaches the store of the account the proxy runs as, which every user of the proxy then shares.

An expired or revoked Knoggin key shows up as an error of the tool call. Make a new key and enter it again.

**Saving.** Knoggin saves when a tool call reaches it. Whether a person approves each call first is LiteLLM's setting: `require_approval` on the MCP tool of a request. Unless every MCP tool of a request says `"never"`, LiteLLM hands the model's tool calls back to the caller, who runs them once approved, and Knoggin sees nothing until then. To let an agent recall but never save, change or forget, give it a read-only key: on a local install `knoggin keys create --read-only --name <agent>`, on a server a read-only key from the web UI's API keys page.

To put each user's memories in front of the model without tools, load Knoggin's callback in the proxy instead: `litellm_settings: callbacks: ["knoggin.litellm.callback"]`, from the Python package `knoggin[litellm]` (see the Python SDK guide).
