# claude-design-mcp

An MCP server and CLI, written in Rust, that lets coding agents work with **Claude Design** on claude.ai:
create a design from a prompt, iterate on it, read and pull its files, render previews, and keep a
Design System in sync. It drives the real claude.ai web app through **your own signed-in Chrome
profile** over the Chrome DevTools Protocol. There is no API key and no local imitation: every design
is made by Claude Design on your account.

[한국어 설명](README.ko.md)

> [!WARNING]
> This is an unofficial tool. It automates the claude.ai web app, which can change at any time and
> break it. Use it only with your own account, mind your plan's usage limits and the daily Artifact
> publish limit (200 per account), and check that automated use is acceptable under the terms that
> apply to your account.

## Status

- The read tools (`design_list`, `design_get`, `design_status`, `design_history`, `design_check`,
  `design_usage`, `design_pull`, `design_preview`) are verified against the live claude.ai service.
- The write tools (`design_create`, `design_iterate`, `design_edit`, `design_variants`,
  `design_system_sync`) call the claude.ai APIs mapped in [docs/unofficial-api.md](docs/unofficial-api.md)
  and are covered by unit tests. They were checked live on 2026-12-15 (results in
  [section 4](docs/unofficial-api.md#4-what-the-mcp-write-tools-do-now) of that document).
- The review tools (`design_measure`, `design_annotate`) render boards locally or from a design; the
  comment tools (`design_comments`, `design_comment`, `design_comment_resolve`) use the comment
  routes mapped in [section 2.7](docs/unofficial-api.md#27-comments-pinned-review-threads), checked
  live on 2026-12-15.

## How it works

- Each account gets its own Chrome profile and DevTools port (`main` on 9377, `sub` on 9378, more on
  9379+). Chrome runs headless with the user agent of the same headed Chrome build; it closes itself
  after 20 idle minutes and starts again on the next call.
- Reads (list, get, status, history, check, pull) are `fetch` calls made inside a background
  claude.ai page, so they carry your session cookies and never focus or navigate a visible tab.
- Writes (create, iterate, edit, variants, Design System sync) are claude.ai API calls from the
  same background page, with no clicking: create the artifact, start its Cowork session with the
  requested model and effort, bind the Design System, upload attachments and post the prompt to
  the session, then follow the turn until it finishes. Tool permission prompts in the
  turn are answered the way the web app's Allow button does (`CLAUDE_DESIGN_AUTO_APPROVE=0` turns
  that off); questions Claude asks are left for you.

## Install

You need Google Chrome (or set `CLAUDE_DESIGN_CHROME` to a Chromium-based browser) and Rust 1.88 or newer.

```sh
cargo install --git https://github.com/llaaccop2/claude-design-mcp
```

or build from a clone with `cargo build --release` (the binary is `target/release/claude-design-mcp`).

## Sign in once

```sh
claude-design-mcp login
```

A Chrome window opens on claude.ai. Sign in; the window closes and the profile is kept in
`~/.cache/claude-design-mcp/chrome-profile`. A second account: `claude-design-mcp login --account sub`
(or any lowercase name, which registers a new account).

An account can also live in a browser you already run, reached through its DevTools WebSocket
(for example a CDP relay):

```sh
claude-design-mcp login --account work --ws 'ws://127.0.0.1:9333/devtools/browser/<id>?token={token}' --token-file ~/.relay-token
```

This only records the endpoint (`{token}` is read from `--token-file` on each connection, so the
token is never stored) and checks the sign-in once; no window opens. The server never launches or
closes that browser and never touches its tabs: it works in background pages it opens itself and
closes them when idle or on exit.

## Use it from an MCP client

The server speaks MCP over stdio when it is started without arguments.

```json
{
  "mcpServers": {
    "claude-design": {
      "command": "claude-design-mcp",
      "env": { "CLAUDE_DESIGN_CHROME": "/path/to/chrome" }
    }
  }
}
```

`CLAUDE_DESIGN_CHROME` is only needed when Chrome is not in its usual place. Long generations can
take many minutes, so turn off or raise your client's tool timeout.

## Tools

| Tool | What it does |
|---|---|
| `design_login` | Open Chrome to sign in (`account` registers a new account) |
| `design_list` | List your Design artifacts (`limit`, `details`, `detailsFor`, `includeDesignSystems`) |
| `design_create` | Create a design from a prompt; pass `designSystem` or `withoutDesignSystem: true`; `attachments`, `model`, `effort`, `wait: false` |
| `design_iterate` | Send a follow-up prompt to a design; `attachments`, `model`, `effort`, `designSystem`, `wait: false` |
| `design_variants` | Several variants of one prompt in parallel (at most 3 at once) |
| `design_edit` | Literal string edits to one file, verified after the turn |
| `design_check` | State of the latest turn: `generating`, `awaiting_input`, `done`, `no_output`, `interrupted`, `stalled` |
| `design_status` | Conversation summary and last message role |
| `design_history` | Prompt turns with their cost |
| `design_get` | Read one file |
| `design_pull` | Download a design into a folder (or a zip) |
| `design_preview` | Render a design page to a PNG at its declared board size (optional `clip`, `fullPage`, `?query`/`#hash` paths) |
| `design_measure` | Layout facts of one board (a design file or a local HTML file): font sizes x weights, text left edges, numeric right edges, control heights under 44px, radii, colours |
| `design_annotate` | Review sheet PNG: findings boxed and numbered on the real elements, guides, legend; `postComments: true` pins each finding as a comment |
| `design_comments` | List a design's pinned comment threads with their board, anchor and replies |
| `design_comment` | Pin a comment on the element a `selector`, `text` or `point` picks, or reply with `threadId` |
| `design_comment_resolve` | Resolve (`resolved: false` reopens, `delete: true` deletes) a comment thread |
| `design_delete` | Delete a design (`confirm: true`, only when the user asked) |
| `design_system_list` | List your Design Systems |
| `design_system_sync` | Publish a design-system package folder (`package.json` + `styles.css`) to a Design System and verify every file by SHA-256 |
| `design_usage` | Today's Artifact publishes per account against the daily limit |

Generation defaults to Opus 5.5 with extra effort; `model` and `effort` (`low`, `medium`, `high`,
`extra`, `max`) change it per call. `design_history` returns whole replies; `replyChars` cuts them.

## Design review

`design_measure` and `design_annotate` render boards in the account's browser. A board is a file
of a design (`path`, with `projectId` or `name`) or a local HTML file (`file`, for example a pulled
`*.dc.html`; its folder is served with it, so `support.js` and `ds/` load). Its size is the
`$preview` size the board declares, unless `width`/`height` say otherwise.

```json
{
  "title": "Pick list v1 review",
  "out": "./review.png",
  "boards": [
    { "file": "./pull/PickList-dark.dc.html", "label": "PickList · dark" },
    { "path": "Main.dc.html", "label": "PickList · light" }
  ],
  "projectId": "<projectId>",
  "guides": [{ "board": "PickList · dark", "x": 16, "label": "16" }],
  "findings": [
    { "n": 1, "board": "PickList · dark", "target": { "text": "Write a pick" }, "note": "Brand-filled header button is the loudest element", "severity": "P1" },
    { "n": 2, "board": ["PickList · dark", "PickList · light"], "target": { "selector": "[aria-label=\"Filters\"]" }, "note": "Two tab rows push the first card down", "severity": "P2" },
    { "n": 3, "board": "PickList · light", "target": { "rect": { "x": 0, "y": 600, "w": 390, "h": 120 } }, "all": false, "note": "Empty band" }
  ]
}
```

Renders hide scrollbars, as a phone does: no capture shows one, and a scrolling frame lays out at
the board's full width instead of losing a scrollbar's width. Every step is bounded, and a stuck
call fails with the step it was in: a board render after 90 s (`board Main: render timed out after
90s while waiting for network idle on Main.dc.html (1 request in flight: https://…)`), the whole
call after the browser session and file loading allowance plus 90 s per board
(`design_measure timed out after 270s while starting the browser session of account main`).
`design_preview` is bounded the same way.

A `text` target is the smallest element that contains the text; `selector` takes any CSS selector
(`all: true` boxes every match). Targets that match nothing or fall outside the board are listed in
`unresolved` and marked in the legend. With `postComments: true` each finding is also pinned as a
Claude Design comment on the same element. Claude Design reads open comments with its
`read_comments` tool when a prompt asks it to address them, for example
`design_iterate { prompt: "Apply the open comments on this design and publish." }`. Comments
posted by this server are not "sent to Claude", so Claude answers in the conversation rather than
replying in the threads. A title with Hangul switches the legend's fixed wording to Korean.

## CLI

Every tool also runs from the command line:

```sh
claude-design-mcp list --limit 5
claude-design-mcp create "A pricing page for a coffee subscription" "Coffee pricing" --without-design-system
claude-design-mcp iterate <projectId> "Match the attached screenshot" --attach ./shot.png --effort low
claude-design-mcp check <projectId>
claude-design-mcp pull <projectId> ./out
claude-design-mcp preview <projectId> ./shots 1280
claude-design-mcp preview <projectId> ./shots --full-page
claude-design-mcp measure ./pull/Main.dc.html
claude-design-mcp annotate ./review.json --out ./review.png
claude-design-mcp comments <projectId>
claude-design-mcp sync ./my-design-system --timeout-ms 1500000
claude-design-mcp call design_get '{"projectId":"<id>","path":"index.html"}'
claude-design-mcp --help
```

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `CLAUDE_DESIGN_CHROME` | the installed Google Chrome | Browser executable |
| `CLAUDE_DESIGN_HEADLESS` | on | `0` uses an off-screen window instead of headless Chrome |
| `CLAUDE_DESIGN_USER_AGENT` | headed UA of the installed build | User agent for headless Chrome |
| `CLAUDE_DESIGN_STATE_DIR` | `~/.cache/claude-design-mcp` | Profiles, account registry, artifacts index, usage cache |
| `CLAUDE_DESIGN_PROFILE`, `CLAUDE_DESIGN_CDP_PORT` | `<state>/chrome-profile`, `9377` | `main` account |
| `CLAUDE_DESIGN_SUB_PROFILE`, `CLAUDE_DESIGN_SUB_CDP_PORT` | `<state>/chrome-profile-sub`, `9378` | `sub` account |
| `CLAUDE_DESIGN_DIR` | current directory | Where `design_pull` writes without `dir` |
| `CLAUDE_DESIGN_HISTORY_DIR` | `~/.local/share/claude-design-mcp/history` | Call history and pull revisions |
| `CLAUDE_DESIGN_IDLE_CLOSE_MS` | `1200000` | Close an idle Chrome after this long (`0` never) |
| `CLAUDE_DESIGN_AUTO_APPROVE` | on | `0` leaves tool permission prompts for a human |
| `CLAUDE_DESIGN_STALL_MS`, `CLAUDE_DESIGN_CHAT_STALL_MS` | `600000`, `3600000` | Silence after which a turn counts as stalled |
| `CLAUDE_DESIGN_RPC_TIMEOUT_MS` | `30000` | Timeout of one claude.ai request |
| `CLAUDE_DESIGN_LAUNCH_TIMEOUT_MS`, `CLAUDE_DESIGN_READY_TIMEOUT_MS` | `15000`, `45000` | Chrome start and sign-in probe |

It keeps the state directory, account registry, artifacts index and history formats of the earlier
Node.js `claude.design-mcp`, so it can take over an existing setup and its signed-in profiles.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## License

MIT
