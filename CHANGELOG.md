# Changelog

## Unreleased

Move the backend to Rust. Configuration, provider discovery/validation,
streaming chat, context building, and SQLite persistence now run in a
`nightowl-backend` process; the OpenTUI interface talks to it over JSON lines
on stdin/stdout and never receives API keys. The SQLite schema (version 3),
settings files, and export format are unchanged, so existing sessions open as
before. Building from source now requires a Rust toolchain, and release
archives include `nightowl-backend.exe` next to `nightowl.exe`.

Interface: styled Markdown with nested lists and aligned tables, `/copy`,
keyboard scrolling, titles and paths typed after `/rename`, `/export` and
`/import`, a filter in `/sessions`, a progress indicator and context usage in
the status bar, and layouts that fit small terminals. Entering a model ID by
hand moved from Ctrl+M, which terminals cannot tell apart from Enter, to Ctrl+O.
Fixed: clicking the conversation stopped typing, the command menu was drawn
behind messages, and pressing Enter twice could import a conversation twice.

## 0.1.0-alpha.2 — 2026-11-11

Fix Windows release ZIP extraction. The alpha.1 archive contained a `./` root
directory and `./`-prefixed paths from the packaging command. Windows Explorer
rejected it as invalid, and WinRAR could report a folder-creation error.
Archives now contain ordinary relative paths. Release smoke checks reject dot
directories and extract with PowerShell's ZIP reader instead of the packager's
tar reader. The app's chat behavior and saved-data format are unchanged.

## 0.1.0-alpha.1 — 2026-11-11

First continuity alpha: local terminal chat with OpenRouter and Ollama, provider
switching within a saved conversation, SQLite persistence/recovery, explicit
task notes, and local context compaction. Includes a context inspector, portable
JSON export/import, session renaming, basic Markdown/code display, and a chat
layout that uses the available terminal width.

Windows x64 is the initial binary target. This release does not edit files, run
commands, provide Plan/Build agents, or use subscription/OAuth authentication.
Compaction is lossy and uses conservative estimates; pin essential task facts
in `/memory`. See README.md and docs for setup, privacy, and known limitations.
