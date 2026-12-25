# Rust backend

NightOwl's session logic runs in `nightowl-backend`, a Rust binary built from
`backend/`. The terminal UI (`packages/cli`) starts it as a child process and
talks to it over stdin/stdout. The UI never touches SQLite, provider HTTP APIs,
or API keys.

| Module | Responsibility |
|---|---|
| `server.rs` | JSON-lines RPC loop, request dispatch, cancellation |
| `controller.rs` | Session lifecycle: send, stop, switch, resume, compact, checkpoints |
| `store.rs` | SQLite schema v3, migrations with backup, ownership, transactions |
| `context.rs` | Token budget, excerpts, task notes, request assembly |
| `chat.rs` | OpenAI-compatible streaming client (OpenRouter, Ollama) |
| `registry.rs` / `settings.rs` | Provider state, model catalogs, saved settings and credentials |
| `portable.rs` | JSON session export/import |

The TypeScript side lives in `packages/cli/src/backend`: `process.ts` finds and
spawns the binary, and `session.ts` mirrors the session snapshot for React.

## Finding the binary

`NIGHTOWL_BACKEND`, then `nightowl-backend(.exe)` next to the running
executable (release builds), then `backend/target/release`, then
`backend/target/debug`.

## Protocol

One JSON object per line in each direction.

- Request: `{"id": 1, "method": "send", "params": {"text": "hi"}}`
- Response: `{"id": 1, "result": ...}` or `{"id": 1, "error": {"message": "..."}}`
- Event: `{"event": "snapshot", "data": {...}}` (full session state, without API
  keys) or `{"event": "delta", "data": {"messageId": "...", "text": "..."}}`
  (streamed text appended to a message).

A line that is not a valid request has no usable id, so it is answered with
`{"event": "error", "data": {"message": "..."}}`.

Events caused by a request are written before its response. Long provider calls
(`providers.models`, `providers.validate`, `providers.configureKey`,
`providers.configureOllama`) run in the background and can be cancelled with
`{"method": "cancel", "params": {"request": <id>}}`.

Closing stdin, or calling `shutdown`, saves any partial reply as interrupted,
releases session ownership, and exits.

Main methods: `hello`, `open`, `send`, `stop`, `reset`, `sessions`, `resume`,
`rename`, `exportSession`, `importSession`, `switchModel`, `previewContext`,
`setNotes`, `setContextLimits`, `restoreFullContext`, `compact`,
`providers.state`, `providers.rememberSelection`, and the one-shot
`workspace.sessions/import/export/rename` used by command-line flags.

## Workspaces and replies

Conversations are grouped by folder. The UI resolves links before sending `cwd`;
on Windows the backend only makes it absolute and lower case, so conversations
saved by earlier versions keep the same key.

A reply counts as complete only if the provider sent a `finish_reason`. If the
connection closes first, the visible text is kept and the reply is marked failed.

## Testing

`cargo test` covers storage, migration, recovery, context, SSE parsing,
providers, and the controller against mock HTTP servers. The UI tests in
`packages/cli` spawn the debug backend against a local mock provider. Debug
builds accept `NIGHTOWL_TEST_OPENROUTER_BASE_URL` (loopback only) so tests never
reach OpenRouter; release builds ignore it.
