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

```powershell
claude-proxy.exe --config C:\path\to\claude-proxy.toml install-service
sc start claude-proxy
```

The service runs as LocalSystem, starts at boot and restarts itself after a failure. `uninstall-service` removes it.
Set `log.dir`, because a service has no console.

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
