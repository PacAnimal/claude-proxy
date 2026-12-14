# claude-proxy

Runs [Claude Code](https://docs.claude.com/en/docs/claude-code) against any OpenAI-compatible chat completions API.

Claude Code speaks Anthropic's Messages API. This proxy translates it, both ways, to `/v1/chat/completions` and
fills in the parts an OpenAI-shaped upstream doesn't have:

- **Tools** go as real `tool_calls` and `tool` messages, images as `image_url` parts. Requests without tools
  (compaction, summaries) get their tool history as plain text, which some upstreams require.
- **Streaming** is translated event by event, reasoning (`reasoning_content`) included as a thinking block. Pings keep
  idle streams open, and a refusal mid-stream comes back as an Anthropic `error` event.
- **Routing** is up to the proxy, not the client: a model name only selects a configured route. Replies always name
  the model the client asked for, so Claude Code never sees a different model and switches to it.
- **Auto mode.** The permission classifier gets its own model, an output floor and hedged requests. The server-side
  tool check (`safeguards`) is answered by a judge model you configure.
- **Prompt hooks** such as `/goal`'s stop check get their own model, with long transcripts trimmed to fit.
- **WebSearch** runs as a loop against an MCP search tool, and answers with the blocks Claude Code expects.
- **Upstream limits.** Oversized messages are split. Conversations with too many messages are reported as
  "prompt is too long", so Claude Code compacts them instead of retrying forever.
- **Structured output** (`output_config.format`) maps to a strict `json_schema` response format.

## Run it

```sh
cp claude-proxy.example.toml claude-proxy.toml   # then edit
cargo run --release -- --config claude-proxy.toml
ANTHROPIC_BASE_URL=http://127.0.0.1:8082 claude
```

`claude-proxy check` validates a config without serving.

The API key is read from `upstream.api_key_file`, or from the `UPSTREAM_API_KEY` environment variable, which takes
precedence. It is never accepted on the command line.

### Docker

```sh
docker build -t claude-proxy .
docker run --rm -p 8082:8082 -e UPSTREAM_API_KEY \
  -v "$PWD/claude-proxy.toml:/etc/claude-proxy/claude-proxy.toml:ro" claude-proxy
```

Set `listen = "0.0.0.0:8082"` in the config so the port is reachable from outside the container.

### Windows service

Put `claude-proxy.exe`, your `claude-proxy.toml` and the key file in a folder of their own, for example
`C:\ProgramData\claude-proxy`, and from an elevated prompt:

```powershell
cd C:\ProgramData\claude-proxy
.\claude-proxy.exe --config claude-proxy.toml service install
```

`service install` registers the service for that executable and config, starts it at boot, restarts it after a
crash, and starts it now. Running it again after replacing the executable or editing the config updates the service
and restarts it. The other verbs work the same way:

| Command | Does |
|---|---|
| `service start` | starts it |
| `service stop` | stops it, giving open requests up to 10 seconds to finish |
| `service restart` | stops, then starts |
| `service status` | prints `Running`, `Stopped`, and so on |
| `service uninstall` | stops and removes it |

`sc`, `Start-Service`, `Restart-Service` and the Services console work as well. The service runs as LocalSystem, so
keep the folder writable by administrators only: anyone who can change the config or the executable runs code as
LocalSystem. Set `log.dir`, because a service has no console. To replace the executable, `service stop` first (a
running executable can't be overwritten), copy, then `service install`.

## Configuration

The config is TOML, found by `--config <path>`, then `CLAUDE_PROXY_CONFIG`, then `claude-proxy.toml` in the working
directory. Relative paths in it (the key file, the log directory) resolve against the config file's own directory.
Unknown settings are errors, so a typo stops startup instead of being ignored. Settings are read at startup; restart
after changing them. [claude-proxy.example.toml](claude-proxy.example.toml) has every section.

### Top level

| Setting | Default | Behaviour |
|---|---|---|
| `listen` | `127.0.0.1:8082` | Address the Anthropic Messages API is served on. The proxy has no authentication of its own: anyone who can reach it spends the upstream key, so bind wider only behind something that controls access. |

### `[upstream]` (required)

| Setting | Default | Behaviour |
|---|---|---|
| `base_url` | required | OpenAI-compatible base URL, up to but not including `/chat/completions`, e.g. `https://host/v1`. |
| `api_key_file` | none | File holding the key, trimmed. `UPSTREAM_API_KEY` in the environment wins over it; with neither, startup fails. |
| `max_message_chars` | unlimited | Largest single message the upstream accepts. A longer one (a huge tool result, say) is split into consecutive messages, so nothing is cut. |
| `max_messages` | unlimited | Most messages per request. Over it, the proxy answers with Anthropic's "prompt is too long" error, which makes Claude Code compact the conversation. |
| `context_tokens` | `1000000` | The context window that error reports. Only matters with `max_messages`. |

### `[models]`

The proxy picks the model; the client's model name only selects a route. Replies always name the model the client
asked for, so the client never sees the name change.

| Setting | Behaviour |
|---|---|
| `routes` | `{ contains, model }` entries. The first whose `contains` is in the client's model name (case-insensitive) wins, so order matters. |
| `default` | Used when no route matches. Without it, the client's model name passes through unchanged. |
| `classifier` | Model for auto mode's permission classifier, recognised by its stop sequences or its "You are a security…" system prompt. Overrides routes. |
| `goal_check` | Model for prompt hooks such as `/goal`'s stop check (no tools, a JSON `{ok, reason}` answer). Overrides routes. |

### `[classifier]`

Classifier calls block the user's turn, so they are hedged: an attempt that hasn't answered after
`hedge_after_seconds` is raced by a fresh copy, and the first answer wins.

| Setting | Default | Behaviour |
|---|---|---|
| `min_output_tokens` | `2048` | Floor for the classifier's output limit; reasoning models can otherwise spend a small budget thinking and return nothing. |
| `hedge_after_seconds` | `20` | How long an attempt runs before a copy is started next to it. |
| `budget_seconds` | `55` | Limit for the whole call, all attempts included; then the last error is returned. |
| `max_attempts` | `5` | Most attempts, copies included. The budget usually caps it first (3 fit in 55 s). |
| `retry_pause_seconds` | `1` | Pause before retrying an attempt that failed (rather than one that is slow). A 4xx other than 429 is not retried. |

Each timing must be between 0 and 3600 seconds.

### `[goal_check]`

| Setting | Default | Behaviour |
|---|---|---|
| `max_chars` | `800000` | Transcript kept for a prompt hook, in characters. The oldest messages are dropped first, with a note saying so. |

### `[web_search]` (optional)

Claude Code's WebSearch sends Anthropic's server-side `web_search` tool. With this section the proxy runs the search
loop itself: the model asks for searches, the proxy calls an MCP search tool with the upstream key, and the results go
back to the model until it answers. The tool's `allowed_domains`, `blocked_domains` and `max_uses` are honoured.
Without this section, web searches are refused.

| Setting | Default | Behaviour |
|---|---|---|
| `mcp_url` | required | MCP endpoint, called with a JSON-RPC `tools/call`. |
| `tool` | `search` | MCP tool name. |
| `timeout_seconds` | `30` | Per search. A timeout becomes Anthropic's `unavailable` search error, and the model carries on without results. |

### `[judge]` (optional)

In auto mode, Claude Code asks the API to vet every tool call. With this section a judge model reads the recent
transcript and rules on each pending call, and the verdicts come back as Anthropic's API returns them. Without it,
every call gets no verdict, which Claude Code treats as a denial, so auto mode needs this section.

| Setting | Default | Behaviour |
|---|---|---|
| `models` | required, non-empty | Tried in order; a model that refuses to review hands over to the next. With no verdict at all, the call is denied (fails closed). |
| `skip_tools` | `Read`, `Glob`, `Grep`, `ToolSearch`, `TodoWrite`, `AskUserQuestion` | Tools that only read or plan, approved without asking the judge. |

### `[log]`

| Setting | Default | Behaviour |
|---|---|---|
| `dir` | none | Directory for daily files (`claude-proxy.YYYY-MM-DD.log`). Without it the log goes to stderr only. A Windows service with a broken config logs to `logs` next to the config file. |
| `keep_days` | `30` | Daily files kept; older ones are deleted. |

### Fixed behaviour

These are not settings: streams get a ping after 15 seconds of silence; the proxy waits up to 5 seconds for the
first upstream chunk so an early refusal can become a proper HTTP error; a shutdown gives open requests 10 seconds to
finish; and `count_tokens` is estimated locally (characters / 4, plus a flat amount per image).

## Logging

There is one line per request, written once its outcome is known:

```
stream 200 claude-opus-5 msgs=23 tools=20 5.9s in=81133 out=431 stop=tool_use
```

`CLAUDE_PROXY_LOG` takes a [tracing filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html),
for example `debug`.

## Development

```sh
cargo test
cargo clippy --all-targets
cargo fmt --check
```

## License

MIT, see [LICENSE](LICENSE).
