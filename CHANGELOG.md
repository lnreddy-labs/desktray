# Changelog

All notable changes to **DeskTray** are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-31

### Added
- Pure-Rust local actuation daemon listening on `127.0.0.1:4831` — the **Hands** companion to **VoxTray** (`:4829`) and **FrameTray** (`:4830`).
- Native Windows UI Automation 3 (`IUIAutomation`) backend (`windows-rs`) compressing windows into compact `@e1..@eN` ref-indexed action graphs, with `Invoke`/`Value` patterns, `SendInput`, `ShellExecuteW`, and a global `F12` kill-switch hotkey.
- Deterministic cross-platform `mock` backend for development and CI on Linux/macOS.
- Zero-Playwright raw Chrome DevTools Protocol (`CDP`) WebSocket client (`tokio-tungstenite`) extracting `Accessibility.getFullAXTree` as `@w1..@wN` refs.
- Optional **FrameTray** visual verification client (`POST /api/v1/capture` on `:4830`) comparing pre/post action UIA SHA-256 hashes and perceptual `dhash` values (gracefully degrades if offline).
- Hard local safety policy engine (`observe` / `confirm` / `execute`), risky-label approval gating (`send`, `delete`, `pay`, `submit`, etc.), hard-blocked executables, URL scheme guards, and instant `CancellationToken` kill switch.
- SQLite (WAL + FTS5) persistence for full-text searchable action audits, approval queue, and HMAC-SHA256 webhooks.
- Dual-transport native JSON-RPC 2.0 MCP server (`POST/GET/DELETE /mcp` Streamable HTTP and `desktray mcp [--bridge]` stdio) exposing **14 tools**, **4 resources**, and **2 prompts**.
- REST (`/api/v1/*`), SSE (`/api/v1/stream/sse`), and WebSocket (`/api/v1/stream/ws`) APIs with optional bearer auth.
- Optional native system tray (`--features tray`) with programmatic 32×32 RGBA status badges (Slate = Idle, Cyan = Acting, Amber = Approval, Crimson = Halted).
- Responsive GitHub Pages showcase site ([lnreddy-labs.github.io/desktray](https://lnreddy-labs.github.io/desktray/)) with interactive action-graph preview, safety simulator, and quickstart snippets.
- Unified CI & Release GitHub Actions workflow building `win-x64`, `linux-x64`, `osx-arm64`, and `osx-x64` binaries with `SHA256SUMS.txt` and SemVer tag verification.
