<div align="center">

<img src="./crates/app/assets/p4d-icon-512.png" width="88" height="88" alt="Pocket4D">

<h1>Pocket4D · 哆啦A梦的四次元口袋</h1>

<p><strong>Every tool you need, right inside a four-dimensional pocket.</strong></p>

<p>An open, native Rust &amp; GPUI platform for coding agent harnesses (formerly SchrodingerBox).<br>Run different agents side by side in one workspace with unified delegation, approvals, and result collection.</p>

<p>
  <a href="https://github.com/biground/SchrodingerBox/releases/tag/v0.1.17"><img alt="Latest Release · v0.1.17" src="https://img.shields.io/badge/Release-v0.1.17-0D9488?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/blob/v0.1.17/rust-toolchain.toml"><img alt="Rust 1.100.0" src="https://img.shields.io/badge/Rust-1.100.0-B45309?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/tree/v0.1.17/third_party/gpui-pre"><img alt="GPUI 0.3.16" src="https://img.shields.io/badge/GPUI-0.3.16-635BDB?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/blob/v0.1.17/.github/workflows/release.yml"><img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Platform-Windows_%7C_Linux_%7C_macOS-334155?style=flat-square"></a>
  <a href="./LICENSE"><img alt="License · MITNC-1.0" src="https://img.shields.io/badge/License-MITNC--1.0-0F766E?style=flat-square"></a>
</p>

<p>
  <a href="./README.md">简体中文</a> · <strong>English</strong> · <a href="./CHANGELOG.md">Changelog</a>
</p>

<p>
  <a href="#features">Features</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#install">Install</a> ·
  <a href="#build-from-source">Build from source</a> ·
  <a href="#roadmap">Roadmap</a>
</p>

</div>

<p align="center">
  <img src="./docs/assets/hero-showcase.png" alt="Pocket4D desktop preview showing multi-harness parallel delegation tree, unified composer dock, and cross-host collaboration" width="100%">
</p>

---

Pocket4D (`p4d`) is a desktop workbench that schedules coding agents through each harness’s official CLI protocol. It leaves requests from the harness to the model provider untouched. Choose a harness for each session and share one session tree, delegation workflow, approval flow, and local search index.

| Harness | Protocol | Adapter | Status |
| --- | --- | --- | --- |
| **Codex** | `app-server` | [`codex.rs`](./crates/core/src/harness/codex.rs) | Built-in |
| **Antigravity** (`agy`) | `ACP` | [`agy.rs`](./crates/core/src/harness/agy.rs) | Built-in |
| **Pi** | `RPC` | [`pi.rs`](./crates/core/src/harness/pi.rs) | Built-in |
| **More harnesses** | Open adapter layer | [`crates/core/src/harness`](./crates/core/src/harness) | Planned (see [Roadmap](#roadmap)) |

## Features

- **In-place cross-engine handoff** — Retry rate-limited turns with a single click on a fallback harness, or switch in place between Codex, Pi, and Antigravity mid-conversation while preserving prior native sessions so you can switch back anytime. The sidebar keeps each handoff chain on one row and top tabs update their harness badge in place.
- **Parallel delegation, cross-session messaging & lifecycle-bound Watch** — Child sessions can delegate further, the sidebar shows the full hierarchy, and Git worktrees isolate concurrent edits. Cross-session `thread send` supports sibling and cross-workspace main-session collaboration while forbidding child-to-parent/ancestor sends, self-sends, and sends from read-only review sessions. Persistent [Watch](./crates/core/src/watch) removes wall-clock timeouts and settles all abnormal terminal states across all three harnesses, with a dedicated **Watching** status in the sidebar for supervising sessions. **Fork from here** uses a unified truncation boundary across Codex, Pi, and Antigravity with no trailing message leaks.
- **System-level scheduled tasks, multi-engine fallback & CLI CRUD** — Integrates with Windows Task Scheduler, macOS `launchd`, and Linux `systemd`/`crontab` ([`crates/core/src/schedule`](./crates/core/src/schedule)) so jobs trigger independently even after the app closes or the machine reboots. Supports multi-engine fallback chains (automatically switching to backup harnesses, models, and thinking levels on configured triggers), a minimalist adaptive create/edit modal with confirm-sheet save guards and receipt attribution, and full `p4d-cli schedule` CRUD (`create`, `update`, `delete`, `list`, `status`, `trigger`, `sync`). A dedicated **Scheduled Tasks** sidebar section stays silent on healthy runs and highlights failures clearly.
- **Native desktop todo notifications & deep links** — Sends OS-native notifications when unfocused, displays pending todo counts on the taskbar badge, and jumps directly to the target host, session, or approval card when clicking `p4d-notify://` notifications.
- **Desktop layout & pinned session order** — The resizable settings window opens at 1200×800 by default. Pinned main sessions keep a fixed order without jumping on selection or activity and support persistent drag-and-drop reordering. The sidebar limits running summaries and hover tooltip lines to one line while tool cards retain the full command.
- **Unified composer, inline Skill capsules & full thinking levels** — Switch harnesses and models with per-model thinking levels displayed and passed through in full for Pi and Antigravity (`agy`, including `xhigh`, `max`, `ultra`, etc.), with new Antigravity session permission modes staged before Turn 1 launch and per-model-family rules directory isolation (`~/.p4d-rules/gemini` via native `additionalDirectories` / `--add-dir` with automatic clean native session rebuild on cross-family switches and zero `systemPrompt` edits). Inside the composer, Skills render as atomic in-place `InlineToken` jade-cyan capsules with a Zap icon (no longer detached to the attachment bar), preventing double spaces without breaking Undo/Redo, expanding in place across all three harnesses, and matching jade-cyan highlights in user bubbles. Edit queued messages or drag in another session to reference its context, press `Enter` to submit drafts containing only annotations, and use `Ctrl+Enter` (`Cmd+Enter` on macOS) to bypass the queue and send immediately or steer a running turn.
- **[Composer predictions](#composer-predictions)** — Uses a `dsh-predict`-style ephemeral lightweight sideband single-turn call on idle main sessions (zero tools, thinking disabled, zero `[SB1]` prompt injection, and no fake historical-input ghost text). Pick any Harness (Auto preferring Pi / Pi / Codex / agy) and model under **Settings → Engines**, and inspect prediction token/cost usage separately under **Settings → Usage**.
- **Right panel, media library & global scratchpad** — Four tabs stay visible in the right panel (**Review**, **Files**, **Session**, and **Scratchpad**). The session media library probes local files asynchronously to auto-hide missing media, renders aspect-preserving `scale-down` 480 px Lanczos3 thumbnails (never upscaled) over light/dark-adaptive transparency checkerboards, opens the original file in the system default app on whole-card click while retaining a compact in-app lightbox icon, and uses single-line truncated paths with tighter placeholder states. **Scratchpad** saves text and attachments for reuse across sessions with prompt-before-overwrite protection.
- **File links in chat** — Click a local path or `file:///` link to reveal and highlight the target in **Files** without launching the system’s default app. This also works for build artifacts such as `.apk` files in Git-ignored directories like `dist/`. Files outside the workspace require an explicit action to locate or open.
- **Quotes, annotations, pinned facts & side conversations** — Select text in prose or nested tables to bring up the floating annotation pill reliably for quoting, annotating, one-click pinning as a **Pinned fact** (`固定事实`, with in-place edits taking effect on the next turn), or asking follow-up questions in a separate read-only `/btw` session. The exchange stays out of the main session history and conclusions can be quoted back.
- **Full-height live scrub-peek prompt rail** — Hover the right edge of the transcript for zero-delay live scrub-peek navigation with an invisible right-third forgiving exit zone, click-to-lock, a `↩` return-to-origin bookmark, and instant `Esc` jump-back; prompt summaries fall back smartly across **body text → Skill → annotation → attachment filename**, eliminating empty-prompt placeholders.
- **Pure-Rust rich media & CJK-ready native LaTeX math** — Native zero-WebView rendering keeps the zero-overhead 2x HiDPI STIX Two Math `RenderImage` fast path (128-entry LRU cache and GPU texture reclamation) for pure-ASCII LaTeX formulas while adding native hybrid CJK formula rendering via `latex-rust` SVG + `resvg` system CJK fonts, alongside CJK-ready Mermaid architecture diagrams (lightbox zoom and source toggle), SVG vector blocks, GitHub Callouts, footnote preservation, Diff semantic coloring, and horizontally scrollable tables in narrow viewports, staying compatible with streaming, text selection, and annotations.
- **Local search & usage ledger** — SQLite FTS5 indexes user prompts and final assistant replies locally. Track token counts and estimated spend across custom date ranges, then export to CSV.
- **Quota panel & pace forecast** — The 480 px icon-first quota popover displays unified Antigravity and Codex window cards with a 2 px remaining-time baseline tick, pace-based depletion ETA or headroom estimates, local spend back-calculation, and a single-row context, cost, and active-stream TPS strip whose last readings and snapshots persist across session reclaim and restarts.
- **Background watchdog** — Defaults to non-terminal stall alerts for idle sessions and can ask a model for a second opinion. Sessions waiting on human approval are exempt from timeouts.
- **Remote access & turnkey self-hosted relay** — Open **Settings → Remote access** to share this computer, connect to a remote host, or configure the MCP gateway. Deploy your own relay with [`scripts/install-relay.sh`](./scripts/install-relay.sh) or [`Dockerfile`](./crates/relay/Dockerfile) / [`docker-compose.yml`](./crates/relay/docker-compose.yml), generate a `p4d-relay://` URI with `p4d-relay link`, and paste it for one-click import in desktop Settings. Desktop `p4dpair2:` scoped pairing supports asynchronous remote handshake over Relay tunnels and direct mTLS with `issuer_fp` certificate pinning, constant-time `grant_digest` verification, local transactional persistence with trust sync, and standalone online probing without `ListThreads` permission, while preserving full compatibility with legacy `p4dpair1:` codes and desktop-to-desktop pairing. Backed by SQLite Schema v25 (`allow_all_workspaces`), full-workspace pairings dynamically include newly created workspaces (auto-shared via `INSERT OR IGNORE` without overriding explicit opt-outs), and paired-device permissions can be edited live in Settings with immediate effect.
- **Android client v2** — Scan the desktop QR code or paste a `p4dpair2:` code (legacy `sbpair2:` / `wbpair2:` codes remain supported) to follow streaming output, send messages, and handle approvals. A foreground service keeps the connection open in the background. Tap a completion or approval notification to open the session.
- **Android themes & sessions** — The dark matte graphite and light warm paper themes match the desktop palette. Home shows only main sessions by default. Open the **Subsessions** drawer inside a session to browse the delegation tree, filter by **Pending**, or view **Scheduled & automated** tasks for the workspace.
- **Android file previews & downloads** — With [desktop permission](#remote-access), the native viewer lets you preview and download images, PDFs, text (including code and Markdown), and HTML. The HTML sandbox disables scripts and network access.
- **External MCP gateway** — Connect clients such as ChatGPT Dot, Claude Desktop, Cursor, and n8n over Streamable HTTP. Clients that support MCP Events can subscribe to new messages, task completions, and approval requests without polling.
- **Remote sessions & files** — Click `+` next to a remote workspace in the sidebar to start a session, follow streaming output, stop a running turn, or change the model and reasoning effort; sidebar host tabs automatically hide mobile and non-controllable inbound-only peers while keeping full management in Settings. The right panel offers read-only browsing, file previews, and a list of confirmed changes within authorized directories.
- **Session context injection & long-session optimization** — Off by default per local session; turn on **Long-session optimization** (`超长会话优化`) at the far right of the composer usage bar. It unifies context injection and genuine native compaction across Codex, Pi, and Antigravity with Antigravity 1x quota protection, two-phase delivery receipts, cross-harness handoff recovery, active approval cards for **Pinned facts** (`固定事实`) and credential guides, one-click pinning from the text-selection annotation pill with next-turn sync on in-place edits, per-topic timeline deduplication retaining the latest state, dual-route host delegation with strict read-only Codex review isolation, live credential scanning/redaction, and a minimalist three-entry context UI. Click `?` to see current thresholds and open settings.
- **Long-run resource control** — The desktop app bounds off-screen Markdown entity caches and offloads large completed tool payloads to anonymous temp files. Safely idle delegated sessions reclaim early, and Antigravity background task tracking, dual-queue dequeuing, and cross-turn plans verify against native state to prevent memory growth and stuck runs over long sessions.
- **Verified in-app updates** — Checks for new releases on startup and verifies downloaded installers against published SHA-256 checksums.

## Architecture

The [GPUI desktop app](./crates/app) and [core runtime](./crates/core) run inside a single native process. The [harness adapter layer](./crates/core/src/harness) translates each engine's native wire protocol into a shared set of session commands and events, letting new integrations reuse the session tree, composer, and approval UI.

```mermaid
flowchart LR
    subgraph Local["Local Process"]
        UI["p4d · GPUI"] <-->|"UiCommand / CoreEvent"| Core["CoreRuntime"]
    end

    CLI["p4d-cli"] <-->|"Control Pipe"| Core
    MCP["MCP Client"] <-->|"Streamable HTTP"| Core
    Core <--> DB[("SQLite · FTS5")]

    subgraph Adapters["Harness Adapter Layer"]
        A["Unified Adapters"]
        A <-->|"app-server"| Codex["Codex"]
        A <-->|"ACP"| Agy["Antigravity"]
        A <-->|"RPC"| Pi["Pi"]
        A -.-> More["More Harnesses"]
    end
    Core <--> A

    subgraph Mesh["Multi-Host Mesh"]
        Peer["Paired Host or Android Device"]
        Relay["p4d-relay"]
    end
    Core <-->|"Direct · mTLS 1.3"| Peer
    Core <-->|"WSS · Encrypted Frames"| Relay
    Relay <--> Peer

    classDef core fill:#0f766e,stroke:#14b8a6,color:#ffffff,stroke-width:2px
    classDef future stroke-dasharray: 4 4
    class Core core
    class More future
```

Managed sessions talk to the local control pipe through [`p4d-cli`](./crates/cli) to delegate child sessions, read state, register watches, and manage scheduled tasks.

Paired devices can connect directly over a LAN, Tailscale, or a custom public address, or use a self-hosted [`p4d-relay`](./crates/relay) (see [Self-Hosted Relay Guide](./docs/selfhost-relay.md)). Initial pairing uses the `sb-pair/1` handshake. Subsequent connections use mutual TLS 1.3 (mTLS). The relay forwards only encrypted frames over WSS.

The [Android client](./mobile/android) uses Jetpack Compose and calls the Rust [`p4d-mobile-peer-client`](./mobile/peer-client) library through JNI to share the desktop pairing and session protocols. The conversation view targets 60 fps while streaming.

## Install

> **What's new in v0.1.17:** Redesigned session media library cards with aspect-preserving `scale-down` 480 px Lanczos3 thumbnails (never upscaled), light/dark transparency checkerboards, whole-card system default-app open, compact in-app lightbox icon, single-line path truncation, and tighter placeholders (WO-171); added native hybrid CJK LaTeX formula rendering via `latex-rust` SVG + `resvg` system CJK fonts while keeping the zero-overhead pure-ASCII fast path intact (WO-172); introduced atomic in-place `InlineToken` jade-cyan Skill capsules with a Zap icon directly in the composer—no longer detached to the attachment bar, double-space safe, Undo-friendly, expanding in place across all three harnesses with matching user-bubble highlights (WO-173); rebuilt the right-edge prompt rail into a full-height live scrub-peek navigator with an invisible right-third forgiving exit zone, zero-delay entry, click-to-lock, `↩` origin bookmark, instant `Esc` jump-back, and smart body → Skill → annotation → attachment fallback summaries (WO-174); isolated Antigravity (`agy`) rules per model family via `~/.p4d-rules/gemini` and native `additionalDirectories` / `--add-dir` with automatic clean native session rebuild on cross-family switches and zero `systemPrompt` changes (WO-175); upgraded "Must-keep" (`必留`) terminology to **Pinned facts** (`固定事实`), moved the pin button into the floating text-selection annotation pill, and synced in-place edits into the next turn (WO-176); and upgraded remote pairing to Schema v25 (`allow_all_workspaces`) to dynamically include newly created workspaces (`INSERT OR IGNORE` auto-share without overriding explicit opt-outs) with live online permission editing for paired devices taking effect immediately (WO-177). Upgrading in place from legacy SchrodingerBox (`v0.1.11` and earlier) continues to preserve and migrate your local SQLite database (`~/.sb` → `~/.p4d`), Ed25519 peer identity, paired hosts, and preferences on both desktop and Android.

| Platform | [v0.1.17 prebuilt downloads](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.17) | Installation |
| --- | --- | --- |
| Windows x64 | [Installer](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-windows-x64-v0.1.17-setup.exe) · [Portable ZIP](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-windows-x64-v0.1.17.zip) | Run the installer, or extract the full archive. |
| Ubuntu / Debian x64 | [Debian package](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d_0.1.17_amd64.deb) | `sudo apt install ./p4d_0.1.17_amd64.deb` |
| Linux x64 | [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-linux-x64-v0.1.17.tar.gz) | Extract the archive and run `./install.sh`. |
| macOS · Apple Silicon (arm64) | [App ZIP](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-macos-arm64-v0.1.17.zip) · [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-macos-arm64-v0.1.17.tar.gz) | Extract the ZIP and drag `Pocket4D.app` to Applications. Use the tar.gz archive for the CLI and portable binaries. |
| Android · ARM64 | [APK](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/p4d-android-arm64-v0.1.17.apk) | Download and install the APK directly (preserves legacy `applicationId` for in-place upgrades), or build locally with [`./scripts/build-android.ps1`](./scripts/build-android.ps1). |

Verify downloads against [SHA256SUMS.txt](https://github.com/biground/SchrodingerBox/releases/download/v0.1.17/SHA256SUMS.txt).

If macOS blocks the unsigned app, verify the download source and checksum before running this command.

```sh
xattr -dr com.apple.quarantine /Applications/Pocket4D.app
```

### Quick start

1. Install and sign in to at least one supported agent CLI locally (`codex`, `agy`, or `pi`).
2. Launch Pocket4D (`p4d`), click **Add workspace** (`添加工作区`), and select a project directory.
3. Choose a harness from the menu next to **New session** (`新建会话`) to start working.

### Composer predictions

Enable **Next-message prediction** (`输入框下一句预测`, off by default) under **Settings → Appearance & motion → Composer** or **Settings → Engines**. Predictions run as a `dsh-predict`-style ephemeral lightweight sideband single-turn call on idle main sessions: zero tools, thinking disabled, a 20-second hard timeout, a 64-entry 60-second LRU cache, and immediate cancellation on typing, submission, session switching, or `Esc`. Legacy `[SB1]` suffix injection on new turns and fake historical-input ghost text have been retired (ghost text displays only real model predictions, `↑`/`↓` handles input history, and legacy `[SB1]` sanitization remains intact for older sessions).

- **Custom harness & model** — Under **Settings → Engines**, choose any Harness (**Auto (prefer Pi)**, **Pi**, **Codex**, or **agy**) and select or type a custom lightweight model via the searchable picker.
- **Isolated usage ledger** — Prediction token counts and estimated costs are recorded exclusively in the `composer_prediction_usage` table and shown in a dedicated accounting card under **Settings → Diagnostics → Usage**, separate from main session billing.
- **Cycle, accept, or undo** — When multiple candidates are returned, click `1/3 ›` or press `Alt+[` / `Alt+]` to cycle; clearing a partially typed draft restores the current round's cached prediction immediately. Press `Tab` to accept and `Ctrl+Z` to undo the entire completion. IME composition and open `@` or `/` menus take priority. Press `Esc` to dismiss the current round's prediction until the next turn.

### Remote access

Open **Settings → Remote access** (`远程访问`) and choose a tab.

- **Share this computer** (`共享本机`) — Choose a self-hosted encrypted relay, the same Wi-Fi network, Tailscale, or a custom public address. For a self-hosted relay, deploy with [`scripts/install-relay.sh`](./scripts/install-relay.sh) or Docker Compose, generate a `p4d-relay://` URI via `p4d-relay link`, and paste it into Settings for one-click import (or copy the AI deployment prompt). New grants default to dynamic all-workspaces access (`allow_all_workspaces`), automatically including newly created workspaces (auto-shared via `INSERT OR IGNORE` without overriding explicit opt-outs) alongside all harnesses, models, and basic actions. Narrow the scope before generating a single-use code, or adjust already-paired device permissions live at any time with immediate effect. The device access switch controls both direct and relayed connections.
- **Read original files** (`读取文件原件`) — This separate permission (`allow_read_file_bytes`) is off by default. To let Android read original files, open **Share this computer**, enable **Restrict access** (`限制访问范围`), expand the individual permissions, and select **Read original files**. Transfers stay within authorized workspaces and use SHA-256 verification, with a maximum of 192 KiB per chunk and 16 MiB per file.
- **Remote hosts** (`远程主机`) — On another desktop, paste the `p4dpair2:` code and review the permissions before connecting. The desktop app includes a dependency-free QR code generator for mobile pairing. It issues `p4dpair2:` and `p4dpair1:` codes and still accepts legacy `sbpair2:`, `sbpair1:`, `wbpair2:`, and `wbpair1:` codes.
- **MCP gateway** (`MCP 网关`) — The gateway is off by default. Enable it and enter the local endpoint (default `http://127.0.0.1:41235/mcp`) and Bearer token in your client. The tab includes a generic MCP configuration and a ChatGPT Dot subscription prompt. For cloud clients, use Tailscale Funnel to expose a public HTTPS endpoint.

The gateway pushes events to subscribers via MCP Events (SEP-3415). It signs HTTPS callbacks with HMAC-SHA256 using Standard Webhooks and checks callback destinations for SSRF. The default `external_reply` mode writes back to the original session without starting the local harness or emitting another `p4d.message.created` event, preventing reply loops.

## Build from source

Install Git and rustup; the [toolchain file](./rust-toolchain.toml) pins Rust `1.100.0`. Windows requires the MSVC C++ build tools and Windows SDK. On Ubuntu, run [`bash scripts/build-ubuntu.sh --deps-only`](./scripts/build-ubuntu.sh) from the repository root to verify system dependencies.

```sh
git clone https://github.com/biground/SchrodingerBox.git
cd SchrodingerBox

# Build the desktop app only
cargo build --release --bin p4d

# Build the desktop app, CLI, and relay (outputs in target/release/)
cargo build --release --workspace --bins --locked
```

On macOS, run [`bash scripts/package-macos.sh --arch arm64`](./scripts/package-macos.sh) after a full workspace build to produce a `Pocket4D.app` bundle.

The Android client supports ARM64 devices running Android 9 or later. On Windows, install JDK 17, Android SDK 35, the NDK, and the `aarch64-linux-android` Rust target, then run [`./scripts/build-android.ps1`](./scripts/build-android.ps1) to build a debug APK.

### Binaries & environment

- **Executables:** `p4d`, `p4d-cli`, `p4d-relay` (`p4d.exe`, `p4d-cli.exe`, `p4d-relay.exe` on Windows)
- **Session control variables:** `P4D_CLI_PATH`, `P4D_CONTROL_PIPE`, `P4D_SESSION_TOKEN`, `P4D_PARENT_PID` (reads fall back to legacy `SB_*` and `WORKBENCH_*`)
- **User data directories:** `~/.p4d/` and platform data directory `p4d/` (automatically migrated from legacy installs on startup, preserving `peer_identity/`, SQLite/WAL, attachments, and preferences)

## Roadmap

- **Broader harness support** — Expand beyond Codex, Antigravity, and Pi; candidates include Claude Code, Gemini CLI, OpenCode, Cursor, and Aider.
- **In-app diff review & commits** — Review changes and commit to Git directly from the diff view.
- **Batch task tracking** — Coordinate groups of parallel child tasks with `watch-all`.
- **Structured cross-harness context summaries** — Build on in-place cross-engine handoff to transfer up to 16 KiB of structured context automatically across harnesses.
- **Lightweight control channel** — Build on native desktop notifications with a lightweight messaging control channel.

---

See [CHANGELOG.md](./CHANGELOG.md) for release history. Pocket4D is licensed under the [MIT + NO CLAUDE License (MITNC-1.0)](./LICENSE). Anyone except the Excluded Parties defined in Section 2 may use, modify, distribute, and sell the work under the terms of the license.
