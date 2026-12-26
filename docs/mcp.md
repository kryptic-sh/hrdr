# MCP

Connecting Model Context Protocol servers and their tools.

## MCP servers

Connect [Model Context Protocol](https://modelcontextprotocol.io) servers to add
their tools to the model's tool set. Each `[[mcp]]` entry connects at startup;
its tools are namespaced `<name>_<tool>` and a status line is shown per server.
A server that fails to connect is skipped (the rest still load). Three
transports — set `command` for a local **stdio** server, or `url` for a remote
HTTP one (**Streamable-HTTP** by default, or the legacy two-endpoint
**HTTP+SSE** with `transport = "sse"`):

```toml
# stdio: a spawned local process
[[mcp]]
name = "fs"                                                    # tools appear as fs_*
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]
[mcp.env]                   # extra env for the server process
FOO = "bar"

# HTTP: a remote Streamable-HTTP endpoint
[[mcp]]
name = "remote"
url = "https://mcp.example.com/mcp"
[mcp.headers]               # sent with every request (auth, etc.)
Authorization = "Bearer ghp_…"

# legacy HTTP+SSE: a persistent SSE stream + server-advertised POST endpoint
[[mcp]]
name = "sse"
url = "https://mcp.example.com/sse"
transport = "sse"

[[mcp]]
name = "github"
command = "github-mcp-server"
disabled = true             # keep the entry but skip connecting
```

If a server advertises `resources` or `prompts` capabilities, hrdr exposes them
as extra tools too: `<name>_list_resources` / `<name>_read_resource` and
`<name>_list_prompts` / `<name>_get_prompt`. Tools flagged `readOnlyHint` are
batched concurrently like the built-in read tools; everything else runs
sequentially. (The Streamable-HTTP transport handles both `application/json` and
SSE responses and carries the server's session id.)

When the effective sandbox mode is `jail`, no MCP server is started or
connected, even when `[[mcp]]` entries are configured; one notice says so when
an enabled server is configured (a `disabled = true` entry alone prints
nothing). A jailed session also refuses an ACP provider (see
[ACP providers](provider-setup.md#acp-providers)); the full jail rule is in
[docs/sandbox.md](sandbox.md#jail).
