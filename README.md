# claude-proxy

[![test](https://github.com/PacAnimal/claude-proxy/actions/workflows/test.yml/badge.svg)](https://github.com/PacAnimal/claude-proxy/actions/workflows/test.yml)
[![docker](https://github.com/PacAnimal/claude-proxy/actions/workflows/docker.yml/badge.svg)](https://github.com/PacAnimal/claude-proxy/actions/workflows/docker.yml)
[![Docker Hub](https://img.shields.io/badge/docker.io-pacanimal%2Fclaude--proxy-2496ED?logo=docker&logoColor=white)](https://hub.docker.com/r/pacanimal/claude-proxy)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Run [Claude Code](https://docs.claude.com/en/docs/claude-code) against any OpenAI-compatible chat completions API:
OpenRouter, vLLM, LiteLLM, Ollama, or anything else that serves `/v1/chat/completions`.

```mermaid
flowchart LR
    C1["claude"] -->|Messages API| A["Anthropic"]
    C2["claude-proxy<br/>launcher"] -->|"Messages API<br/>127.0.0.1:8082"| P["claude-proxy<br/>server"]
    P -->|"chat completions<br/>+ upstream key"| U["your endpoint<br/>OpenRouter, vLLM,<br/>LiteLLM, Ollama…"]
    P -.->|"WebSearch<br/>(optional)"| M["MCP search tool"]
```

Your normal `claude` stays as it is. You get a second command, `claude-proxy`, that starts the same Claude Code
pointed at the proxy.

## What it does

Claude Code speaks Anthropic's Messages API. The proxy translates it to `/v1/chat/completions` and back, and fills
in what an OpenAI-shaped upstream doesn't have:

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

### Which model answers

Each request is sorted by what it is for, then given a model from the config. The client's model name only picks a
route.

```mermaid
flowchart TD
    R(["request from Claude Code"]) --> W{"web_search tool?"}
    W -->|yes| S["WebSearch loop<br/>(routes)"]
    W -->|no| K{"auto mode classifier?<br/>stop sequences or<br/>#quot;You are a security…#quot;"}
    K -->|yes| KC["models.classifier<br/>hedged"]
    K -->|no| G{"prompt hook?<br/>no tools,<br/>JSON {ok, reason}"}
    G -->|yes| GC["models.goal_check<br/>transcript trimmed"]
    G -->|no| RT
    KC -. unset .-> RT
    GC -. unset .-> RT
    S --> RT{"first route whose<br/>contains is in the name"}
    RT -->|match| RM["route.model"]
    RT -->|none| D{"models.default?"}
    D -->|set| DM["default"]
    D -->|unset| PT["client's name,<br/>unchanged"]
```

The reply names the model the client asked for, whichever one answered.

## Quick start

You need: Docker, Claude Code (`claude`), and from your provider a base URL, an API key and the model names you want.

**1. Config.** Put it in `~/.config/claude-proxy/`:

```sh
mkdir -p ~/.config/claude-proxy && cd ~/.config/claude-proxy
curl -fsSLo claude-proxy.toml https://raw.githubusercontent.com/PacAnimal/claude-proxy/main/claude-proxy.example.toml
printf '%s' 'YOUR-API-KEY' > upstream.key && chmod 600 upstream.key
```

Edit `claude-proxy.toml`: set `listen = "0.0.0.0:8082"` (inside the container; step 2 publishes it on loopback
only), `upstream.base_url`, and the model names under `[models]`. Check it:

```sh
docker run --rm --user "$(id -u):$(id -g)" -v ~/.config/claude-proxy:/etc/claude-proxy:ro \
  pacanimal/claude-proxy check
```

**2. Start the proxy.** It restarts with Docker, so this is once:

```sh
docker run -d --name claude-proxy --restart unless-stopped --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:8082:8082 -v ~/.config/claude-proxy:/etc/claude-proxy:ro \
  pacanimal/claude-proxy
curl -s http://127.0.0.1:8082/        # {"message":"claude-proxy"}
```

`--user` lets the container read your `chmod 600` key file. Keep the `127.0.0.1:` in `-p`: the proxy has no
authentication of its own, and anyone who reaches the port spends your key.

**3. The `claude-proxy` command.** Save as `~/.local/bin/claude-proxy` (any directory in your `PATH`), then
`chmod +x` it:

```sh
#!/bin/sh
# claude-proxy: Claude Code through claude-proxy. Arguments go to claude unchanged.
proxy=http://127.0.0.1:8082
if ! curl -sf -m 2 -o /dev/null "$proxy/"; then
  docker start claude-proxy >/dev/null 2>&1
  for _ in 1 2 3 4 5 6 7 8 9 10; do curl -sf -m 1 -o /dev/null "$proxy/" && break; sleep 1; done
  curl -sf -m 2 -o /dev/null "$proxy/" || { echo "claude-proxy: nothing answers on $proxy (docker logs claude-proxy)" >&2; exit 1; }
fi
export ANTHROPIC_BASE_URL=$proxy
exec claude "$@"
```

Set only `ANTHROPIC_BASE_URL`. **Do not set `ANTHROPIC_AUTH_TOKEN` or `ANTHROPIC_API_KEY`**, not even to a
placeholder: Claude Code then stops using your claude.ai login, and your claude.ai MCP connectors are gone in these
sessions. The proxy needs no client credentials. It does not check, log or forward them; it sends only the upstream
key.

**4. Use it.** `claude-proxy` wherever you would type `claude`: `claude-proxy`, `claude-proxy -c`,
`claude-proxy -p "explain this repo"`. Plain `claude` still goes to Anthropic.

Windows (PowerShell), the same command as a function in your `$PROFILE`:

```powershell
function claude-proxy {
    $proxy = 'http://127.0.0.1:8082'
    try { Invoke-RestMethod "$proxy/" -TimeoutSec 2 | Out-Null } catch { docker start claude-proxy | Out-Null; Start-Sleep 3 }
    $env:ANTHROPIC_BASE_URL = $proxy
    try { claude @args } finally { Remove-Item Env:ANTHROPIC_BASE_URL }
}
```

On Windows, give `docker run` no `--user`, and use `${env:USERPROFILE}\.config\claude-proxy` for the volume.

### Stop, update, remove

```sh
docker logs -f claude-proxy                     # one line per request
docker restart claude-proxy                     # after a config change
docker pull pacanimal/claude-proxy && docker rm -f claude-proxy   # update: then step 2 again
docker rm -f claude-proxy && rm ~/.local/bin/claude-proxy         # remove
```

## Deploying with Claude Code

This section is for an agent asked to "deploy github.com/PacAnimal/claude-proxy locally and tell me how to use it".

1. Ask the user for the upstream **base URL** (up to, not including, `/chat/completions`), the **API key**, and
   which upstream **models** should stand in for Claude's large (opus), medium (sonnet) and small (haiku) models.
   Ask if they want WebSearch (they need an MCP search endpoint) or auto mode (the `[judge]` section). Do not
   guess model names: the upstream's `GET <base_url>/models` lists them, if it has that endpoint.
2. Do the Quick start, steps 1–3. Write the key to `upstream.key` with mode 600 yourself; do not echo it
   back, put it on a command line other than the `printf` into the file, or into the config. Use a different
   host port if 8082 is taken, and change it in both `-p` and the launcher.
   The launcher sets `ANTHROPIC_BASE_URL` and nothing else. Do not add `ANTHROPIC_AUTH_TOKEN`,
   `ANTHROPIC_API_KEY` or a placeholder for them: they replace the user's claude.ai login, which turns off their
   claude.ai MCP connectors. If the user already exports one of them in their shell profile, tell them.
3. If the user has no Docker, do the native install below instead, and make the launcher start the server
   if it doesn't answer.
4. Verify: `curl -s http://127.0.0.1:8082/` answers, `claude-proxy check` is clean, `claude-proxy -p "Say hi"`
   answers, and `docker logs claude-proxy` shows a `200` line for it. If the user has no `curl`, test the port
   another way, and change the launcher too.
5. Tell the user: `claude-proxy` starts Claude Code through the proxy and takes the same arguments as `claude`;
   plain `claude` is unchanged; the config is `~/.config/claude-proxy/claude-proxy.toml`, applied by
   `docker restart claude-proxy`; the log is `docker logs claude-proxy`.

## Other ways to run it

### Native

Rust 1.89 or newer. Install the binary **outside your `PATH`**, so it does not clash with the `claude-proxy`
launcher:

```sh
cargo install --locked --git https://github.com/PacAnimal/claude-proxy --root ~/.local/share/claude-proxy
~/.local/share/claude-proxy/bin/claude-proxy --config ~/.config/claude-proxy/claude-proxy.toml
```

Keep `listen = "127.0.0.1:8082"` then. Start it at login with your service manager (launchd, a systemd user unit),
or have the launcher start it in the background instead of `docker start`.

### From source

```sh
cp claude-proxy.example.toml claude-proxy.toml   # then edit
cargo run --release -- --config claude-proxy.toml
ANTHROPIC_BASE_URL=http://127.0.0.1:8082 claude
```

`claude-proxy check` validates a config without serving. The API key is read from `upstream.api_key_file`, or from
the `UPSTREAM_API_KEY` environment variable, which takes precedence. It is never accepted on the command line.

### Docker image

`docker.io/pacanimal/claude-proxy`, for `linux/amd64` and `linux/arm64`. `latest` follows `main`; releases are
tagged with their version (`0.1.0`, `0.1`). The image reads `/etc/claude-proxy/claude-proxy.toml` and logs to
stderr. To build it yourself: `docker build -t claude-proxy .`

### Windows service

Build `claude-proxy.exe` (`cargo build --release`), and put it, your `claude-proxy.toml` and the key file in a folder of their own, for example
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

```mermaid
sequenceDiagram
    participant C as Claude Code
    participant P as claude-proxy
    participant U as upstream
    C->>P: classifier request
    P->>U: attempt 1
    Note over P,U: 20 s, no answer
    P->>U: attempt 2 (attempt 1 keeps running)
    U-->>P: attempt 2 answers
    Note over P: attempt 1 cancelled
    P-->>C: verdict
```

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

```mermaid
sequenceDiagram
    participant C as Claude Code
    participant P as claude-proxy
    participant U as upstream model
    participant M as MCP search
    C->>P: request with web_search tool
    loop until the model answers, or max_uses
        P->>U: chat completion, web_search as a function
        U-->>P: tool call: web_search("query")
        P->>M: tools/call search
        M-->>P: results (domain filters applied)
    end
    U-->>P: final answer
    P-->>C: server_tool_use + web_search_tool_result + text
```

| Setting | Default | Behaviour |
|---|---|---|
| `mcp_url` | required | MCP endpoint, called with a JSON-RPC `tools/call`. |
| `tool` | `search` | MCP tool name. |
| `timeout_seconds` | `30` | Per search. A timeout becomes Anthropic's `unavailable` search error, and the model carries on without results. |

### `[judge]` (optional)

In auto mode, Claude Code asks the API to vet every tool call. With this section a judge model reads the recent
transcript and rules on each pending call, and the verdicts come back as Anthropic's API returns them. Without it,
every call gets no verdict, which Claude Code treats as a denial, so auto mode needs this section.

```mermaid
flowchart LR
    T["tool calls in the reply"] --> SK{"in skip_tools?"}
    SK -->|yes| OK(["approved"])
    SK -->|no| J1["judge model 1"]
    J1 -->|verdict| V(["flagged / not flagged"])
    J1 -->|refuses to review,<br/>or flags without a reason| J2["judge model 2 …"]
    J2 -->|verdict| V
    J2 -->|no verdict at all| NO(["denied<br/>(fails closed)"])
```

| Setting | Default | Behaviour |
|---|---|---|
| `models` | required, non-empty | Tried in order; a model that refuses to review hands over to the next, and a call flagged without a reason gets the next model's verdict instead. With no verdict at all, the call is denied (fails closed). |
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
