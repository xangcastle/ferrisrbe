# FerrisRBE MCP

FerrisRBE serves an MCP server at `/mcp` on its HTTP port: 19 read-only tools
over the build data (`rbe_builds`, `rbe_build`, `rbe_build_events`,
`rbe_build_log`, `rbe_build_profile`, `rbe_build_misses`, `rbe_build_targets`,
`rbe_build_inputs`, `rbe_targets`, `rbe_target_history`, `rbe_tests`,
`rbe_test_history`, `rbe_workers`, `rbe_externals`, `rbe_stats`,
`rbe_metrics`, `rbe_blob`, `rbe_prometheus`, `rbe_warm_profiles`). The transport is streamable
HTTP, stateless, with JSON responses.

`rbe_metrics` shows the counters of the running server, which restart with
it. `rbe_prometheus` runs PromQL against the cluster's Prometheus
(`FERRIS_PROMETHEUS_URL`), which keeps their history: the p90 queue wait over a
week, cancelled operations per day.

`rbe_warm_profiles` (also `GET /api/warm-profiles`) groups the CI builds of a
window into the Bazel servers worth keeping warm: invocations that one
restored server serves, because they agree on the Bazel binary, workspace,
startup options and every option that shapes the analysis. Each profile
carries what a producer replays to warm it and its estimated builds per job,
told apart by the `JOB_NAME` build metadata
(`--build_metadata=JOB_NAME=<job>`); builds without it are not jobs.

With `FERRIS_AUTH_ENABLED=true` every request needs `Authorization: Bearer
<token>`: a JWT of the OIDC issuer (from a client in
`FERRIS_AUTH_ALLOWED_CLIENTS`, when set) or one of `FERRIS_AUTH_STATIC_TOKENS`. The
server also refuses any `Host` other than `localhost`, `127.0.0.1`, `::1` and
`FERRIS_MCP_ALLOWED_HOSTS` (the public host, such as `ferris.example.com`), and any
request carrying an `Origin` header, so a web page cannot call it. A
signed-in user also needs the group in `FERRIS_AUTH_REQUIRED_GROUP`
(the operators' group, for instance). With tenancy on ([tenancy.md](tenancy.md)),
`rbe_workers`, `rbe_externals`, `rbe_metrics` and `rbe_prometheus` answer
operators only, and every other tool shows the caller's tenants only.

The REST API under `/api` has no tool for the endpoints the warm images use
(`POST /api/cas/urls`, `POST /api/warm-leases`, `GET /api/warm-images`, see
[snapshot.md](snapshot.md)), for `GET /api/builds/<id>/timeline` and the
`GET /api/ws` live stream of the UI, or for `GET /api/health`.

## Ways in

| From                         | How                                                          | Credential                                                           |
| ---------------------------- | ------------------------------------------------------------ | -------------------------------------------------------------------- |
| A laptop (recommended)       | `~/.ferris/bin/ferris-cli mcp`, a local stdio server         | your OIDC login, refreshed by `ferris-cli`; needs the required group |
| A laptop with cluster access | `http://localhost:18080/mcp` while `ferris-cli connect` runs | same, injected by the proxy                                          |
| Anything else (headless)     | `https://ferris.example.com/mcp`                             | `Authorization: Bearer` with a static token                          |

`ferris-cli mcp` needs no cluster credentials and no process left running: the
client starts it, and it relays each message to `https://<public host>/mcp`
with your token. That URL is the `FERRIS_MCP_URL` that `ferris-cli install` saw,
kept in `~/.ferris/config.json`; `FERRIS_MCP_URL` in the client's environment
overrides it, and with neither `ferris-cli mcp` fails naming it. The token is the
offline one of `ferris-cli login`, so it is tied to you, never lands in a client
config, and survives idle days.

## Claude Code

```bash
claude mcp add --scope user rbe -- ~/.ferris/bin/ferris-cli mcp
```

`claude mcp list` shows `rbe: ... - ✔ Connected` when it works. The tools
load when a session starts. With `ferris-cli connect` running, the HTTP form
works too: `claude mcp add --transport http --scope user rbe http://localhost:18080/mcp`.

## opencode

```jsonc
// ~/.config/opencode/opencode.jsonc
{
  "mcp": {
    "rbe": {
      "type": "local",
      "command": ["/Users/<you>/.ferris/bin/ferris-cli", "mcp"],
      "enabled": true,
    },
  },
}
```

opencode's `remote` client has failed the handshake with this server (the
cause is not investigated yet); the local server avoids it.

## Any other client

A stdio client runs `~/.ferris/bin/ferris-cli mcp` as its command. A streamable
HTTP client takes `https://<public host>/mcp` and an `Authorization` header
with a static token.

## Checking the endpoint

```bash
curl -s -X POST http://localhost:18080/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"0"}}}'
```

| Answer                                  | Cause                                                              |
| --------------------------------------- | ------------------------------------------------------------------ |
| `200` with `serverInfo`                 | working                                                            |
| `401`                                   | no or expired token: `ferris-cli login`, or check the static token |
| `403 Host header is not allowed`        | a host outside `FERRIS_MCP_ALLOWED_HOSTS`                          |
| `403 Origin header is not allowed`      | the client sends `Origin` (a browser); MCP clients must not        |
| connection refused on `localhost:18080` | `ferris-cli connect` is not running                                |
