# Unofficial claude.ai API map for Claude Design

This file maps the internal claude.ai web APIs behind Claude Design (Design artifacts
in chats and Cowork sessions). It shows how an MCP server could create and iterate
designs without clicking the composer UI. None of these APIs is documented or stable.
Anthropic can change them in any web release (the build captured here is
`anthropic-client-build=1797255280`).

**How it was made (2026-12-15).** Network traffic was captured with CDP from a signed-in
headless Chrome while two Design chats were opened. Only read-only views were exercised,
and the only extra requests were read-only GETs. Every JavaScript chunk that page loads,
plus every chunk listed in the shell manifest `shell-files-<hash>.json` (about 1,700
files), was downloaded and searched statically. No prompt was sent and nothing was
created, renamed, deleted, uploaded or published.

**Live tests (later on 2026-12-15).** The write paths were then exercised on a second
account, through its own background tab in an already-running browser: throw-away designs,
one Design System and their sessions were created, prompted and deleted again. Results are
tagged `verified (live)` below.

> The chat requested for this capture returned `404 chat_conversation_not_found` (the
> artifact manifest also returned 404) for the signed-in account, so the capture used
> another Design chat of the same account. The second account's profile was signed out.

**Tags used below**

- `verified (captured)`: the request was seen in this capture, or issued as a GET, and
  the response shape below is the one observed.
- `verified (live)`: sent in the live tests; the request and the response shape below were
  observed.
- `verified (existing impl)`: the Node or Rust implementation already calls it successfully.
  It was not re-issued here.
- `found in bundle`: the request builder exists in the shipped JavaScript. The method, path
  and body come from the code, but the request was never sent.
- `unverified`: found only in part (for example, the response shape or one field is
  inferred). The smallest live test that would settle it is given.

All identifiers are placeholders: `<org>` (organization uuid), `<chatId>`, `<artifactId>`
(also called `slug`), `<cse>` (Cowork session id, `cse_…`), `<ver>` (artifact version,
`<digits>-<hex4>`), `<assetToken>`, `<designTypeSlug>` / `<dsTypeSlug>` (frame type
uuids; discover them with `GET /api/frame/types`, titles `Design` and `Design System`).

Bundle names in evidence lines are content-hashed chunk files from
`https://assets-proxy.anthropic.com/claude-ai/v2/assets/v1/`. They change with every release.
Search for the quoted snippet, not the file name.

---

## 1. Auth model

### Cookies

Every web request is a same-origin `fetch(..., { credentials: 'include' })`. No bearer token
is used. Cookie names seen on `claude.ai` (values never recorded):

| Cookie | Role |
|---|---|
| `sessionKey`, `sessionKeyV3` (httpOnly) | Login session. Required by every `/api`, `/v1`, `/claudeai-rpc` call. |
| `lastActiveOrg` (JS-readable) | Current organization uuid. The web app and this MCP read `<org>` from it. |
| `cf_clearance`, `__cf_bm`, `_cfuvid` (httpOnly) | Cloudflare bot management. `cf_clearance` is bound to the browser that solved the challenge. |
| `routingHint` (httpOnly), `anthropic-device-id`, `activitySessionId`, `__Host-*` | Routing, device and telemetry. Not needed by the endpoints below as far as observed. |

### Headers the web app adds (observed)

- On most `/api/...` calls: `anthropic-client-platform: web_claude_ai`,
  `anthropic-client-version`, `anthropic-client-sha`, `anthropic-client-build`,
  `anthropic-device-id`, `anthropic-anonymous-id`, `x-activity-session-id` and, optionally,
  `x-expected-account` (when present and the account differs, writes answer 409). These are
  not needed for reads: the existing implementation reads without them.
- On `/api/frame/...` calls: `x-frame-platform: web`, `x-frame-surface: chat|cowork|code`,
  `x-frame-cp: go`, plus optional `x-frame-thumb-host: 1`, `x-frame-thumb-session: 1`,
  `x-frame-session-id: <random uuid per tab>` and `x-frame-client-version: <build>`.
- On `/v1/code/...` (CCR, Cowork): `anthropic-beta: ccr-byoc-2025-07-29`,
  `anthropic-version: 2023-06-01`, `x-organization-uuid: <org>`, optionally
  `anthropic-client-feature: ccr` and `anthropic-client-request-reason`. `/v1/code/triggers`
  uses `anthropic-beta: ccr-triggers-2026-01-30`. Event posts can carry an optional
  `X-Device-Attestation` header and a per-event `device_attestation`. Both are dropped when
  the client has no device key, and the existing implementation posts without them.
- On Connect RPC (`/claudeai-rpc/<package>.<Service>/<Method>`): `connect-protocol-version: 1`,
  `x-organization-uuid: <org>`, `content-type: application/connect+proto` (streaming) or
  `application/proto` (unary). Bodies are protobuf.

### Organization conventions

- `/api/organizations/<org>/...`: org in the path.
- `/api/frame/...?org=<org>`: org in the query string.
- `/v1/code/...`: org in the `x-organization-uuid` header.
- `/api/<org>/upload`, `/api/<org>/files/<fileId>/thumbnail`: org as the first path segment.

### Calls from outside the page (Cloudflare)

Measured 2026-12-15:

- Without cookies, `curl` gets plain origin JSON (`401`/`403`/`404`, no `cf-mitigated`
  header). API paths are not challenged by default.
- With the browser's cookies **and the browser's User-Agent** sent from a non-browser HTTP
  client, every call answered `403` with `cf-mitigated: challenge` (the "Just a moment…"
  page). `cf_clearance` is tied to the TLS fingerprint and User-Agent that earned it.
- With the same cookies and the HTTP client's own default User-Agent, the same call answered `200`.

Conclusion: outside-page calls can work today, but they depend on Cloudflare's current
rules and can stop at any time. Keep issuing calls with `fetch` inside a signed-in claude.ai
page (what this MCP does now). The browser is still needed for login, for refreshing
`cf_clearance`/`__cf_bm`, and as the HTTP client. It is not needed for the UI.

---

## 2. Endpoints by area

### 2.1 Frame: artifacts, types, files

All take `?org=<org>` and the `x-frame-*` headers from §1.

**GET `/api/frame/types`** · `verified (captured)`
Response: `{ types: [{ slug, url, title, icon, tint, icon_key, description, listings: [{scope, tier}], release: {version}, owner: {kind, org}, connector_domains_withheld: [], show_in_create_menus, required_ability? }] }`.
The titles seen were Design, Design System, Slides, Docs, Sheets, Data, Whiteboard and Widgets, among others. The `slug` of `Design` is `<designTypeSlug>` and the `slug` of `Design System` is `<dsTypeSlug>`.
Evidence: captured 200. Node `types.mjs` already uses it.

**GET `/api/frame/types/defaults`** · `verified (captured)`
Response: `{ defaults: [], pins: [], types: [{slug, url, title, favicon, icon, tint}], can_set }`.

**GET `/api/frame/types/<dsTypeSlug>/instances?limit=200`** · `verified (captured)`
Lists the Design Systems the user can pick. Response: `{ instances: [{ slug, url, title, favicon, icon, tint, icon_key, created_at, published_at, audience, rel, owner: {kind, account_uuid}, current_type_version }], default: { org, user, effective, scope, user_none } }`.
Evidence: captured while a Design chat loaded (the composer's design-system picker).

**PUT | DELETE `/api/frame/types/<dsTypeSlug>/default/user`** · `found in bundle`
PUT body `{ artifact_slug: <dsArtifactId> }` or `{ none: true }`. DELETE clears the user default.
Evidence: `cb18d18c…-packc0N5258991433.js`: `` `/api/frame/types/${…}/default/user?${new URLSearchParams({org:o})}` ``, `{method:"PUT",…,body:JSON.stringify(r==="none"?{none:!0}:{artifact_slug:r})}`, logged as `design_system_own_default_write_failed`.

**POST `/api/frame/types/<typeSlug>/create?org=<org>[&idempotency_key=<uuid>]`** · `verified (live)`
Creates a new artifact of a type: a Design with `<designTypeSlug>`, a Design System with `<dsTypeSlug>`.
Headers: `X-Frame-CP: go`, `X-Frame-Surface`, `X-Frame-Platform: web`, `X-Frame-Thumb-Host: 1`, `X-Frame-Thumb-Session: 1`, `X-Frame-Client-Version`, `X-Frame-Session-Id`, `Content-Type: application/json`, `anthropic-client-platform: web_claude_ai`, `anthropic-client-version`.
Body: `{ title: string, target_type_version: null, entrypoint: string, conversation_uuid?: <chatId> }`. Entrypoints seen: `page_menu`, `row_actions`, `slash_command`, `design_system_picker`, and `template` (the Design card on the Artifacts page, title `"Untitled"`).
Response `200 { slug: <artifactId>, title, type: {slug, target, current}, version, seq, history: [], manifest: { <path>: {sha256, size, contentType, src} }, capabilities: {…}, owned, owner_account_id, contract, … }`. A repeat with the same idempotency key answers `200` with the same `slug` and `replayed: true`. On failure the status is 403/404/422 with a `reason`.
Evidence: `code-pack-00988-LaBAWn7Q.js` and `c534569db-RON9JEYy.js`: `a:"/api/frame/types/"+encodeURIComponent(e)+"/create?org="+…+"&idempotency_key="…, b:"POST", … d:JSON.stringify({title:r,target_type_version:null,entrypoint:a,conversation_uuid:…})`. The caller in `cb18d18c…-packc0N5258991433.js` reads `H.slug` and logs `frame_create_from_type_failed`, `frame_create_from_type_chat_failed`, `frame_create_from_type_task_failed`.

**GET `/api/frame/<artifactId>?via=user_open&bk=initial&actor=id&vt=1[&rw=1]`** · `verified (captured)`
The manifest. Keys observed: `viewerPath, viewerOrigin, kind, ver, assetToken, syncToken, files: [{path, size, contentType, sha256, src: {slug, ver}}], fileCount, title, favicon, icon, tint, perm{…}, author{account_uuid, email}, created_at, updated_at, live, history: [<ver>…], last_edit: { chat|cowork: [<cse>] }, dbUsage, assetUsage, runtime, capabilities{artifact, assets, comments, db, downloads, paste, room, sample, user}, appFlags{…}, consent{…}, handoffToken, consentToken`. The web app reads `manageServer` (the artifact MCP endpoint and token) and other tokens out of it when present. It was absent in this capture and also, live, in the `rw=1` manifest of an owned Design. `last_edit` is set for Designs worked on in a chat (`last_edit.chat: [<cse>]`, the chat's Cowork session); Designs whose session was started with the API had no `last_edit`.
`bk=probe` (also `via=hover_card|model_read|share_link`) returns a lighter variant. A missing artifact returns `404` with body `Not found\n`.

**GET `/api/frame/versions/<artifactId>`** · `verified (captured)`
Response: `{ live: <ver>, shared: <ver>, history: [<ver>…], versions: { <ver>: { title, favicon, author?, created_at, seq } } }`.

**GET `/api/frame/artifacts?…`** · `verified (captured)`
Queries seen: `rel=mine&type=<typeSlug>&limit=N`, `ids=<a>,<b>&rel=all&view=lean`, `rel=all&kind=page,document&limit=100&q=<text>`, `rel=favorited`. Response: `{ artifacts: [{ kind, id, rel, updated_at, created_at, open_url, title, icon, icon_key, type_slug, type_title, source, last_edit: {chat|cowork: [<cse>]}, audience, renamable, deletable, duplicable, … }], next_page_token, … }`.

**GET `/api/frame/frames?limit=48&view=compact`** · `verified (captured)`
Response: `{ frames: [{ slug, title, type_slug, type_title, source_surface: chat|cowork, rel, updatedAt, created_at, last_edit: {chat|cowork: [<cse>]}, renamable, deletable, … }], thumbsEnabled, starsEnabled, view }`.
`last_edit.*[0]` is the Cowork/CCR session that last edited the artifact, for chat surfaces too.

**GET `/api/frame/resident/<artifactId>?shell=2&docs=1&jobs=1&…&after=0`** · `verified (captured)`
Response `{ available, knowsChat, alone, wordsInTab, cursor, entries: [] }`. This is the artifact's activity feed.

**POST `/api/frame/retitle/<artifactId>?org=<org>`** · `verified (existing impl)` / `found in bundle`
Body `{ title, if_unnamed?: boolean }`. Failure reasons include `content_refused` and `title_invalid`.
Evidence: `shared-075-flUYMx4t.js`: `k_(d,`/api/frame/retitle/${…}`,{a:"POST",b:{title:s,if_unnamed:a},d:l&&["rename_artifact",{slug:r,title:s}]})`.

**DELETE `/api/frame/<artifactId>?org=<org>`** · `verified (existing impl)` / `found in bundle`
A `409` with `reason:"in_trash"` means the artifact was already deleted.
Evidence: `frame-shell-common-Csavq89a.js`: `fetch(`/api/frame/${encodeURIComponent(e)}?org=${…}`,{method:"DELETE",…})`.

**POST `/api/frame/duplicate/<artifactId>?org=<org>&as_page=1`** · `found in bundle`
Response `{ slug }`. Failure gives `reason` and `dailyCap`.

**Frame file host `https://<artifactId>.frame.claudeusercontent.com`** · `verified (captured)`
- `GET /_warmup`, then `POST /_f/<ver>/` with form body `__frame_t=<assetToken>&__frame_v=manifest.<hash>.json`. This is the document load and sets the host cookie.
- `GET /_f/<ver>/_files.json` returns `{ ver, files: { <path>: { sha256, size, contentType } } }`.
- `GET /_f/<ver>/<path>?__frame_t=<assetToken>` for project files, for example `project/canvas.json`.
- `GET /_cas/<sha>/artifact-type/<file>` for type runtime assets.
- `GET https://thumbs.frame.claudeusercontent.com/<artifactId>/_f/<ver>/_thumb.img?__frame_t=<token>` for the thumbnail.

**WebSocket `wss://claude.ai/api/frame/sync?slug=<artifactId>`** · `verified (captured)`
The client sends `{"kind":"join","slug":<artifactId>}`. The server answers
`{"kind":"ctrl:joined","payload":{"lane":"v1","stores":[…],…}}`, then
`{"kind":"ctrl:invalidate","payload":{"ver":<ver>,"tag":…,"replay":true}}` (sent again whenever a
new version is published), `{"kind":"roster",…}` and presence messages. This is a push signal
for "new version published".

**Artifact MCP: POST `/api/artifacts/mcp?org=<org>`** (and `/api/artifacts/mcp/data`) · `found in bundle`, not reachable
A JSON-RPC MCP endpoint (`tools/call` with `{name, arguments}`). The web app prefers it for
`rename_artifact` and `delete_artifact` and falls back to the REST routes above. It is
authorized with a token from the manifest's `manageServer`. The tool names are those of the
`mcp__claude-artifacts__*` server that Claude uses inside Design sessions: `publish_version`,
`edit_version`, `publish_files`, `copy_file`, `copy_library_asset`, `create_from_type`,
`declare_capabilities`, `authorize_upload`, `get_artifact`, `read_artifact`, `read_declaration`,
`list_artifacts`, `list_types`, `describe_type`, `list_files`, `read_file`, `delete_artifact`,
`upload_asset`, `list_assets`, `read_asset`, `db_*`, `guide`, `describe_capabilities`,
`read_comments`, `reply_comment`, `resolve_comment`, `pin_artifact`, `unpin_artifact`.
The captured chat history shows the inputs Claude used: `read_file {slug, path}`,
`list_files {slug}`, `read_artifact {slug}`, `guide {topic}`,
`publish_files {title, icon, files: [{path, as}]}`. Paths in `publish_files` refer to files in
the session sandbox, so a client outside the sandbox cannot use it as-is.
Evidence: `shared-030-D35qDu2u.js`: `zs=new F([["publish_version","publish"],["edit_version","publish"],["publish_files","publish"],…])`. `frame-shell-common-Csavq89a.js`: `Mg="/api/artifacts/mcp"`, `Ig(e,"rename_artifact",{slug:e,title:n},r)`.
Live: the `rw=1` manifest of an owned Design carried no `manageServer`, so there is no token for this endpoint and it was not called.

**Telemetry the UI sends on its own** (captured; not needed by the MCP): `POST /api/frame/page-health/<artifactId>`, `POST /api/frame/telemetry`, `POST /api/frame/track`, `POST /claudeai-rpc/anthropic.bard.api.v1alpha.ConversationService/ReportViewing`, `POST /api/organizations/<org>/chat_conversations/<chatId>/read_state {"state":"read"}`, `POST /api/event_logging/v2/batch`.

### 2.2 Design Systems

A Design System is an artifact of type `<dsTypeSlug>`.

- **List**: `GET /api/frame/types/<dsTypeSlug>/instances?limit=200` (§2.1) · `verified (captured)`.
- **Create**: `POST /api/frame/types/<dsTypeSlug>/create` with `entrypoint:"design_system_picker"` (§2.1) · `verified (live)`.
- **User default**: `PUT/DELETE /api/frame/types/<dsTypeSlug>/default/user` (§2.1) · `found in bundle`.
- **Attach to a chat**: the chat settings key `design_systems` · `found in bundle`, not used by the Design chat (live).
  It is sent in the create-conversation settings (`…,design_systems:e.design_systems,started_as_artifact_type_id:e.started_as_artifact_type_id,…` in `shared-978-AJ3a5x0h.js` and similar chunks).
  It is mirrored in the protobuf conversation settings as `designSystems?` next to `startedWithArtifact {artifactId, typeId}` and `startedAsArtifactTypeId` (message `#7.38.8` in `code-pack-04907-s_FNec5d.js`). The captured chats had `design_systems: null`.
  Live: picking a Design System in a new Design chat sent no request. On send, the choice travelled only inside the `PerformAction` message, as a hidden note: "The user wants what you make in this session — decks, designs, pages — built with their design system at https://claude.ai/code/artifact/<dsArtifactId> (selected on the Artifacts page); treat that as their explicit instruction …", followed by reading rules (`project/README.md`, else `project/tokens.json`, the README's card index, …). Afterwards the chat's `settings.design_systems` was still `null` and its Cowork session had no `client_metadata`.
- **Attach to a Cowork session**: `PUT /v1/code/sessions/<cse>` with body `{ client_metadata: { design_systems: { ids: [<dsArtifactId>…], at: <ms> } } }` · `verified (live)`: `GET /v1/code/sessions/<cse>` returns the same `client_metadata.design_systems {ids, at}`. A design turn in that session (prompt with the hidden note above) read the Design System's files before publishing.
  Evidence: `h(e.rawFetch,e.orgUuid,t,{client_metadata:{design_systems:c}},r)` with the warning `"[design systems] not kept with the task: the list cannot be written whole"` (ids capped at 200).
- **Composer deep link**: the new-design composer encodes its picks as `?create=<pickId>&ds=<id,id>|none` (`query:k.cgwPickId&&new URLSearchParams({create:k.cgwPickId,...k.cgwPickDs&&{ds:k.cgwPickDs.join()||"none"}})`) · `found in bundle`.
  This is a URL a browser could open with the picks preset. It is not an API.


### 2.3 Chats (REST, `/api/organizations/<org>/...`)

**GET `chat_conversations_v2?limit=30&offset=0&archived=false[&consistency=strong|eventual]`** · `verified (captured)`
Response `{ data: [{ uuid, name, model, created_at, updated_at, is_temporary, project, workspace_session_id: <cse>, settings: { effort_level, thinking_mode, design_systems, started_with_artifact: {artifact_uuid, type_id}, started_as_artifact_type_id, paprika_mode, … }, … }] }`.

**GET `chat_conversations/<chatId>?tree=True&rendering_mode=messages&render_all_tools=true`** · `verified (captured)`
Response keys: `uuid, name, summary, model, settings{…}, effective_thinking_mode, current_leaf_message_uuid, chat_messages: [{ uuid, sender: human|assistant, index, text, content: [text|thinking|image|tool_use|tool_result…], stop_reason, attachments, files: [{file_kind, file_uuid, file_name, size_bytes, media_type, preview_url, …}], sync_sources, parent_message_uuid, created_at, updated_at }], unavailable_actions`.
An unknown chat returns `404 {"error":{"details":{"error_code":"chat_conversation_not_found"}}}`.

**GET `chat_conversations/<chatId>/completion_status?poll=false`** · `verified (captured)`
Response `{ is_pending, is_error, error_detail, error_code }`.

**GET `chat_conversations/<chatId>/pending_client_action`** · `verified (captured)`
Returns `null` when idle. Otherwise it is an object with `approval_key` (a tool permission request).

**GET `chat_conversations/<chatId>/serving`** · `verified (captured)`
Response `{ workspace_served, source: "ccrproxy", workspace_session_id: <cse>, workspace_upgrade_boundary_index, send_refusal?: { remedy, message, unavailable_actions: [CONVERSATION_USER_ACTION_SEND_MESSAGE, …] }, takes_side_questions }`.
Design chats are backed by a CCR (Cowork) session. The captured older Design chat had `send_refusal {remedy:"reopen"}`. Live, a brand-new Design chat that the web app had just sent to answered the same `send_refusal {remedy:"reopen", unavailable_actions:[…SEND_MESSAGE…]}`: it concerns the legacy REST send, not whether the chat can take prompts, and is not a usable signal.

**GET `chat_conversations/<chatId>/composer_notices`** · `verified (captured)`
Response `{ notices: [], removed_notice_ids: [] }`.

**POST `chat_conversations`** · `verified (live)` (sent by the web app)
Creates a chat bound to an artifact. Body
`{ uuid: <new chatId>, name: "", name_is_placeholder?: true, model?: <modelId>, started_with_artifact: { artifact_uuid: <artifactId> }, started_as_artifact_type_id?: <typeSlug>, chat_memory_mode?: "disabled", design_systems?: …, paprika_mode?, is_temporary?, project_uuid? }`.
Live, the Design card on the Artifacts page sent `{ uuid, name: "", model, started_as_artifact_type_id: <designTypeSlug>, started_with_artifact: { artifact_uuid, type_id } }` right after `create` (`entrypoint:"template"`), then opened `/chat/<chatId>?artifact=<artifactId>`.
Evidence: `frame-shell-chrome-hKwTmY_d.js`: `d(l,{uuid:s,name:r,name_is_placeholder:!0,started_with_artifact:{artifact_uuid:e},chat_memory_mode:"disabled"},"application/json")`. A second builder has `{name:i?.name??"",model,started_with_artifact:{artifact_uuid:n.toLowerCase()},started_as_artifact_type_id:i.startedAsTypeId}`.

**POST `chat_conversations/<chatId>/completion`** (`Accept: text/event-stream`) · `found in bundle`
Sends a turn. The body for the artifact "ask" flow:
`{ prompt, timezone, rendering_mode: "messages", attachments: [], files: [], tools: [], tool_allowlist: ["Artifact","view"], artifact_only: <artifactId> }`.
The main composer sends `{ prompt, parent_message_uuid, timezone, locale, model?, attachments: [{file_name, extracted_content}], files: [<file_uuid>], sync_sources, turn_message_uuids: {human_message_uuid, assistant_message_uuid}, completion_request_id, rendering_mode: "messages", create_conversation_params?: {…settings, is_temporary, project_uuid}, pending_upload_keys? }`.
Stream events: `message_start`, `content_block_start|delta|stop` (`text_delta`, `input_json_delta`, `flag_delta`), `message_delta`, `message_stop`, `message_limit`, `error`, `ping`.
Evidence: `frame-shell-chrome-hKwTmY_d.js`: `` d(`${u}/completion`,{prompt:…,timezone:…,rendering_mode:"messages",attachments:[],files:[],tools:[],tool_allowlist:["Artifact","view"],artifact_only:e},"text/event-stream") ``. `shared-474-C1AteHd7.js`: `a={...a,...A,completion_request_id:_,…,rendering_mode:"messages",…,create_conversation_params:b,…pending_upload_keys:i.keys}`.
Live: the Design chat composer does not use `/completion`. It sends with `ConversationService/PerformAction` (Connect RPC, `application/proto`); the proxy turns that into a `user` event on the chat's Cowork session (§2.4), whose `content` is three text blocks: the hidden artifact note (`<system-reminder>Context the user's app attached to this message:</system-reminder>` + `<system-reminder>The user just created a new, empty Design artifact at https://claude.ai/code/artifact/<artifactId> … update it in place … do not create or publish a new artifact unless the user explicitly asks for one …</system-reminder>`, plus the Design System note when one is picked), a timezone reminder, then the prompt. The web app also posts `set_max_thinking_tokens 31999`, `apply_flag_settings {switchModelsOnFlag:true}`, `set_permission_mode acceptEdits` and `claim_session`.

**POST `chat_conversations/<chatId>/stop_response`** · `found in bundle`
Body `{ completion_request_id }`. `404` is accepted as "already stopped".
Evidence: `` e.ask(e.at+"/stop_response"+a,{method:"POST",body:ya({completion_request_id:t})…}) ``.

**POST `chat_conversations/<chatId>/tool_approval`** · `found in bundle`
Answers `pending_client_action` (body is the approval object built from it).

**DELETE `chat_conversations/<chatId>`** · `found in bundle`.

**Connect RPC `anthropic.bard.api.v1alpha.ConversationService`** (`/claudeai-rpc/…`, and `/v1/code/rpc/…` for CCR-served chats) · `StreamTimeline`, `ReportViewing` `verified (captured)`, the rest `found in bundle`
Methods: `StreamTimeline` (server-streaming), `PerformAction`, `ReadCoworkSession`, `ReadConversationHistory`, `ReadConversation`, `SearchConversation`, `StreamConversationList`, `WatchConversationList`, `ListConversations`, `GetNewConversationDefaults`, `ReportViewing`, `PrepareSend`, `SendAndSettle`, `ReadComposerNotice`, `ActOnComposerNotice`, `CopyChatFromCCR`, `UpdateChatSpendTags`, and others.
`SendAndSettle` takes `{ header, sendMessage?, maxWait? }` and returns `{ update, version, settled, ack? }`. `PrepareSend` takes `{ conversationId, messageId, assistantMessageId?, inputMode, card?, timezone, settings: {mutationVersion, safetyControlsAllOff, modelAutoFallbackOff} }`. The `sendMessage` message itself lives in a chunk that was not loaded, so its fields are unknown.
The schemas use an obfuscated protobuf DSL with anonymous type names (`X("#7.11.82","header> sendMessage?> _?> maxWait?>")` in `shared-913-CZRKN01_.js`).
Not recommended for the MCP: it needs hand-written protobuf for messages with unknown fields.

### 2.4 Cowork sessions (CCR v2)

**POST `/api/organizations/<org>/cowork/sessions`** · warm path `verified (live)`, inline `message` `found in bundle`
Starts a Cowork session, optionally with the first message. JSON body (all optional except as noted):
```
{ message?: string, message_uuid?: <uuid>, surface?: string, origin_artifact_id?: <artifactId>,
  model?: <modelId>, effort_level?: low|medium|high|xhigh|max, extended_thinking_enabled?: bool,
  title?: string, permission_mode?: string, opening_permission_mode?: string, memory_mode?: string,
  started_as_artifact_type_id?: <typeSlug>, started_from?: string, timezone?: string,
  system_reminders?: [...], images?: [{ base64, media_type }], file_attachments?: [...],
  staged_files?: [...], project_uuid?, spend_tags?, has_space?, local_mcps?, session_type?,
  computer_tools?, browser_tools?, browser_preference?, target_device_id? | no_target_device?: true,
  user_declared_urls?: [...] }
```
Response `{ session: { id: <cse>, bound_device_uuid?, tags: [...], config: { model } } }`. With `origin_artifact_id`, the tags include `config:origin-artifact:<artifactId>`.
`title:"__warming__"` without `message` pre-warms a session (the `warmRemoteCoworkSession` path). The first message then goes through `/events`.
Evidence: `shared-075-flUYMx4t.js`, function `startRemoteCoworkSession`: `` e_(e.rawFetch)(`/api/organizations/${e.orgUuid}/cowork/sessions`,{method:"POST",…body:ed({…message:r.a,…message_uuid:r.b,…surface,…origin_artifact_id:r.c,…model,…effort_level:t.m,…extended_thinking_enabled,…title,…permission_mode,…started_as_artifact_type_id:t.G.id,…timezone,…images:t.n.map(e=>({base64:e.base64,media_type:e.mimeType})),…file_attachments:t.b,…})}) ``, and `a.c?.includes(`config:origin-artifact:${t.F.toLowerCase()}`)`.
Live: the warm path (`title:"__warming__"`, then `PUT {add_tags:["config:origin-artifact:<id>"]}`, `PUT {title}` and the opening `/events` batch) worked; the tag alone did not make Claude publish into that artifact (see the artifact note in §4). The artifact's `last_edit` did not list such a session.

**GET `/v1/code/sessions/<cse>[?omit_bound_device=true]`** · `verified (captured)`
The response is wrapped in `{ response_shape: {…} }` with keys `id, status, status_bucket, worker_status, connection_status, last_event_at, title, tags, config: { model, effort_level, permission_mode, append_system_prompt, mcp_connector_ids }, external_metadata: { artifacts: [{artifact_id, kind, title, url, updated_at}], model, last_served_model, permission_mode, usage: {input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd}, context_usage, rate_limit_info: {status, rateLimitType, resetsAt, isUsingOverage}, post_turn_summary }, requires_action_details_list: [], post_turn_summary, environment_kind, …`.

**GET `/v1/code/sessions/<cse>/events?limit=N[&cursor=…][&sort_order=desc][&exclude_types=…]`** · `verified (captured)`
Response `{ data: [{ event_id, event_type: user|assistant|system|result|…, sequence_num, created_at, source, sent_by_account_id, device_attestation_status, payload: {type, uuid, session_id, message?, …} }], next_cursor, resume_cursor }`.

**POST `/v1/code/sessions/<cse>/events`** · `verified (live)`
Body `{ events: [ { payload: <event>, user_declared_urls?: [...] } ] }`. One batch can mix control requests and the user message. The web app's follow-up/opening send is, in order:
```
{ payload: { type: "control_request", request_id: "set-perm-mode-<id>", request: { subtype: "set_permission_mode", mode } } }
{ payload: { type: "control_request", request_id: "set-model-<id>",     request: { subtype: "set_model", model } } }
{ payload: { type: "control_request", request_id: "set-effort-<id>",    request: { subtype: "apply_flag_settings", settings: { effortLevel } } } }
{ payload: { type: "control_request", request_id: "set-thinking-<id>",  request: { subtype: "set_max_thinking_tokens", max_thinking_tokens: 31999 | 0 } } }
{ payload: { type: "user", uuid: <uuid>, session_id: <cse>, parent_tool_use_id: null,
             message: { role: "user", content: <string | content blocks> },
             file_attachments?: [...], staged_files?: [...] } }
```
Response `{ results: [{ event_id, sequence_num, duplicate }], attestation_feedback }`. `content` as an array of `{type:"text", text}` blocks was accepted. `set_permission_mode` with `bypassPermissions` is answered by a `control_response` error: "The multi-tenant host does not accept bypassPermissions; a tenant may not disable the permission gate"; the web app uses `acceptEdits`, and tool prompts still need `control_response` approvals.
Other control subtypes: `interrupt` (stop the turn; live: `control_response success`, a `result` with `subtype:"error_during_execution"`, and `worker_status:"idle"` within 2 s), `rename_session {title}`, `mcp_toggle {serverName, enabled}`, `initialize`, `add_directory`, `reload_skills`, `reload_plugins`, `attach_device_signature`. Answers to tool prompts are `control_response` (already implemented in `auto-approve`).
Evidence: `shared-282-CCZDwhfm.js`: `` d.push({payload:{type:"control_request",request_id:`set-model-${q()}`,request:{subtype:"set_model",model:a}}}),u&&d.push(bi(u)),n.B!==void 0&&d.push(ci(n.B)) ``, `function fv(t,n,r,a){return[…,{payload:{type:"user",uuid:a,session_id:t,parent_tool_use_id:null,message:{role:"user",content:nu(r,n.n,n.r)},…file_attachments:n.b,…staged_files:n.s},userDeclaredUrls:n.w}]}`, `function bi(h,r,a){…request:{subtype:"apply_flag_settings",settings:{effortLevel:h}}…}`, `function ci(h,r){…request:{subtype:"set_max_thinking_tokens",max_thinking_tokens:h?31999:0}…}`. Interrupt: `` Pu(r,t,lA(t),`interrupt-${Date.now()}-…`,{subtype:"interrupt"},…) ``.
Live: `[apply_flag_settings{effortLevel}, set_model, user]` in an idle session changed `config.model`, `config.effort_level`, `external_metadata.model` and `last_served_model`, and the turn ended with a `result`.

**PUT `/v1/code/sessions/<cse>`** · `verified (live)`
Body `{ title }`, `{ add_tags: [...] }` or `{ client_metadata: {...} }`. Evidence: `async function aW(e,r,s,t,i){var a=await vW(e,r,sm(s),t,{method:"PUT",…});…q("updateCcrV2Session")`.

**DELETE `/v1/code/sessions/<cse>`** · `verified (existing impl)` (create-cleanup in `generate.mjs`). Optional device-attestation query.

**POST `/v1/code/sessions/<cse>/archive` | `/unarchive` | `/ping`** · `found in bundle`.

**GET `/v1/code/sessions?tags=cowork-remote&limit=30&statuses=active&statuses=paused&statuses=failed&omit_bound_device=true`** · `verified (captured)`.

**GET `/v1/code/sessions/watch?exclude_tags=-&resume_token=…&include_trigger_sessions=true&channels_changed=true&chats_changed=true&client_visibility=visible&client_focus=focused&keepalive_tolerance_seconds=135`** · `verified (captured)`
An SSE stream (`text/event-stream`) of session-list changes.

**GET `/api/organizations/<org>/cowork_settings`** · `verified (captured)`
Response `{ enabled, can_be_enabled, skip_approvals_enabled, auto_mode_enabled, … }`.

### 2.5 Uploads

**POST `/api/<org>/upload`** (multipart, field `file`) · `found in bundle`
Org-level file upload. The response includes `file_uuid` and `sanitized_name`. The client rejects files over 31,457,280 bytes (30 MiB). The `file_uuid` is what `completion` takes in `files: [...]`. The captured human messages carry `files[]` with `file_kind`, `file_uuid`, `preview_url` and `thumbnail_url`.
Evidence: `` fetch(`/api/${encodeURIComponent(e.org)}/upload`,{method:"POST",credentials:"include",body:n}) `` with `n.append("file",t,t.name)`, then `n.file_uuid`, `n.sanitized_name`. Size check: `vD(e){if(e.size>31457280)throw …"file_too_large"}`.

**POST `/api/organizations/<org>/projects/<projectId>/upload`** (multipart `file`) · `found in bundle`.

**POST `/api/organizations/<org>/cowork/attachments`** (multipart `file`) · `verified (live)`
Cowork composer attachments. Response `{ uuid, file_uuid, file_name, file_kind (image|…), media_type, size_bytes, success, created_at, path, sanitized_name, user_uuid }`; the object goes as-is into the `user` event's `file_attachments`, and the file appears in the session sandbox under `/mnt/user-data/uploads/` (a PNG and a zip were tested). Evidence: `` i=`/api/organizations/${n}/cowork/attachments`;return Pt(e,i,r,a,l) `` with `Pt` → `n.append("file",…)`, `method:"POST"`.

**Chat direct filestore upload** · `found in bundle`
1. `POST /api/organizations/<org>/conversations/<chatId>/files/prepare-upload` with body `{ files: [{ name, media_type, size_bytes_hint }] }`. Response `{ uploads: [{ filesystem_id, path, file_uuid, file_name }] }`.
2. `POST /v1/filestore/fs/createFile` (header `x-organization-uuid`). Multipart: `params` is a JSON blob `{filesystem_id, path, media_type, metadata: {wiggle_upload: true}, overwrite_existing: true}`, and `file` is the bytes. The file then appears in the sandbox at `/mnt/user-data<path>`.

**Cowork session sandbox upload** · `found in bundle`
1. `POST /v1/code/sessions/<cse>/files/uploads` with body `{}`. Response `{ filesystem_id, filestore_jwt, upload_dir, mount_dir: "/uploads/…" }`.
2. Bytes go to the filestore (`createFile`, multipart `params` + `file`).
3. `POST /v1/code/sessions/<cse>/files` with body `{ direct_upload: true, mount_path }`. Response `{ file: { size_bytes }, stage_dispatched }`.
`GET /v1/code/sessions/<cse>/files` answered `501` in this capture (listing not served for this session).
Evidence: `code-pack-06283-Z5bNvlTt.js`: `` n(`/v1/code/sessions/${y(i)}/files/uploads`,{method:"POST",…body:"{}"}) `` → `{filesystem_id:o,filestore_jwt:s,upload_dir:c,mount_dir:u}`, and `` n(`/v1/code/sessions/${y(i)}/files`,{method:"POST",…body:JSON.stringify({direct_upload:!0,mount_path:a})}) ``.

**POST `/api/organizations/<org>/convert_document`** · `found in bundle` (document to text extraction for attachments).

**Inline images on session start**: `images: [{ base64, media_type }]` in `POST …/cowork/sessions` (§2.4).

### 2.6 Usage, limits, models

**GET `/api/organizations/<org>/usage?skip_spend=1`** · `verified (captured)`
Response `{ five_hour, seven_day: { utilization, utilization_precise, resets_at, … }, seven_day_opus, seven_day_sonnet, seven_day_cowork, …, pace, indicator, … }`. Many keys are `null` for a plan.

**GET `/edge-api/bootstrap/<org>/app_start?…`** · `verified (captured)`
Contains `claude_ai_available_models.models: [{ model_id, minimum_tier }]` and `model_selector_state: [{ id: chat|cowork|design|code|…, model, thinking: { type: effort|effort_and_mode, effort, mode } }]`. The `design` surface has its own saved model and effort. Model ids seen: `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5`, `claude-fable-5-2`, and others.
Effort values: `low`, `medium`, `high`, `xhigh`, `max` (`fm=new uO(["low","medium","high","xhigh","max"])`).

**PUT `/api/organizations/<org>/model_selector_state/<surface>`** · `found in bundle` (GET answers `405`, captured). This saves the composer's default model and effort for a surface. Not needed when model and effort are sent per request.

**GET `/api/organizations/<org>/subscription_details?cached=true`** · `verified (captured)`.

The live per-session rate limit is in `external_metadata.rate_limit_info` of `GET /v1/code/sessions/<cse>`.

### 2.7 Comments (pinned review threads)

**How it was made (2026-12-15).** On the second account, in a background tab of its own, a
throw-away Design was opened; a comment was pinned on a board element through the web UI's comment
mode, replied to, resolved and deleted while CDP recorded requests, response bodies and the frame
WebSocket. The shell chunks the artifact page loads (`frame-shell-common-*`, `frame-shell-broker-*`,
`frame-shell-comments-*`) and the Design type runtime (`artifact-type/app.js`, served from the frame
host like any artifact file) were searched for the builders. Then every route was replayed with
`fetch` from the page. The throw-away Design was deleted afterwards.

The manifest (`GET /api/frame/<artifactId>`) carries `capabilities.comments: { composer_only: true,
customAnchors: true }` and flags such as `commentsEnabled`, `commentsEmpty`, `commentPinsOutsideMode`
and `commentClientIds`. The thread store belongs to the claude.ai shell. The Design canvas inside the
frame only supplies anchors (`customAnchors`), through `claude.use("comments")`.

All routes take `?org=<org>` and the `x-frame-*` headers from §1. The web app also sends
`Accept: application/json, application/vnd.ant.frame-refusal+json`. Thread and comment ids are
lowercase v4 uuids chosen by the client and sent as `id`. The shell retries a failed post with the
same `id`, so a repeated call stays idempotent.

**GET `/api/frame/comments/<artifactId>[?names=1|&include=photos]`** · `verified (captured)`
Response `200 { v: 1, threads: [{ id: <threadId>, anchor: { path, x, y, pin?: {x, y}, label?, detail?, file, file_sha, path_unreadable? }, created_at, resolved_at?, comments: [{ id: <commentId>, author: { account: <accountHandle> }, text, created_at }] }], viewer: <accountHandle>, authoredByOthers }` with an `ETag`; the web app revalidates with `If-None-Match` (`304`). An artifact without threads answers `{ v: 1, threads: [] }`. The server fills `file` (the artifact's entry, `index.html` for a Design) and `file_sha`.
Evidence: `frame-shell-common-*.js`: `` fetch(`/api/frame/comments/${encodeURIComponent(e)}?org=${…}${r?"&names=1":""}`,{credentials:"same-origin",headers:i?{...Xm,"If-None-Match":i}:Xm,…}) ``.

**POST `/api/frame/comments/<artifactId>`** · `verified (live)` (web UI and replayed)
New thread. Body `{ text, anchor, id: <threadId> }`. The web UI sent:
```
{ "text": "…", "id": "<threadId>",
  "anchor": { "path": "#dc-root > div:nth-of-type(1) > div:nth-of-type(1) > button:nth-of-type(1) > dcf<fp>:nth-of-type(1) > dcf<fp>:nth-of-type(1) > dct:nth-of-type(8) > dce<fileHash><fx><fy>:nth-of-type(1)",
              "x": 0.528, "y": 0.416, "pin": { "x": 0.5, "y": 0.5 },
              "label": "<board title> › text \"OK\"", "detail": "Main.dc.html: #7:1/2 text \"OK\"", "path_unreadable": true } }
```
Response `201 { thread_id, comment_id, payload: <the list response>, authoredByOthers, outsideWriter }`.
Limits from the shell's validator: `text` non-blank and at most 8,000 characters; `anchor.path` at most 1,024 bytes; `x`/`y` finite numbers from 0 to 1; `label` at most 128 and `detail` at most 512 characters. Optional body fields (`found in bundle`): `to_claude: true` (with `presence`, `host_handoff`, `host_taker`) or `to_resident: true` to send the comment to Claude at once (the composer's "Send to Claude" box), and `images`.
Evidence: `frame-shell-broker-*.js`: `case"create":{…return t===null||e===null?Q("invalid","create takes {anchor: {path, x, y}, text}")…}` and `n.kind==="create"?{text:n.text,anchor:n.anchor,token:r,...i,...a}`.

**Anchor model** (`artifact-type/app.js`, functions that build and parse anchors) · `verified (live)`
`anchor.path` is a selector the canvas resolves. Its last segment is `dc<kind><data>:nth-of-type(1)`:
- `dca<fileHash><fx><fy>`: a point on a board. `fx`/`fy` are fractions of the board as four digits (`round(f × 9999)`, `0000`–`9999`).
- `<element path> > dce<fileHash><fx><fy>`: a point on an element. The element path starts at `#dc-root` (the element `support.js` puts in place of `<x-dc>` in a `.dc.html` board) and continues with `tag:nth-of-type(n)` segments, at most 8 in all. The web app inserts optional fingerprint (`dcf<…>`) and text-index (`dct:nth-of-type(n)`) segments before the last one. Without them the anchor still resolves.
- Other kinds: `n` (sticky note), `o` (note area), `c` (canvas point, after `dcp<pageHash>`), `g` (area), `b` (multi-board box), `d`/`s` (board pixel points).
- `<fileHash>` is a 53-bit `cyrb53` hash of the board's file name (`Main.dc.html`) over UTF-16 units, as 14 hex digits keeping the last 12.
- `x`/`y` are the point as fractions of the viewer, and `pin` is the pin position inside the anchor. When `path` resolves, the canvas places the pin by `path`.
Live: anchors built this way without fingerprints (an element path plus `dce…`, and a bare `dca…`) were pinned on the right element and board point in the web UI.

**POST `/api/frame/comments/<artifactId>/<threadId>`** · `verified (live)`
Reply. Body `{ text, id: <commentId> }`. Response `201 { thread_id, comment_id, payload }`. Replying to a resolved thread reopens it.

**POST `/api/frame/comments/<artifactId>/<threadId>/resolve`** · `verified (live)`
Body `{ resolved: true|false, from?: "card" }`; `false` reopens. Response `200 { thread_id, comment_id: "", payload }`. The list then shows `resolved_at`.

**POST `/api/frame/comments/<artifactId>/<threadId>/delete`** · `verified (live)`
Body `{}`. Deletes the thread with its replies. Response `200 { …, payload: { v: 1, threads: [] } }`. The web UI asks for confirmation first.

**Other comment routes** · `found in bundle`
`…/<threadId>/<commentId>/edit {text}`, `…/<threadId>/<commentId>/delete {}` (one comment; answered `404` when replayed), `…/<threadId>/<commentId>/to-claude {to_claude}` (send or unsend one comment), `…/<threadId>/move {anchor}`, `…/<threadId>/activate {activated}`, `POST /api/frame/comments/<artifactId>/to-claude {host_taker, threads?}` (send open threads to Claude), `GET|POST /api/frame/comments/<artifactId>/reads` (read state), `GET /api/frame/comments/<artifactId>/people` (mention candidates), `POST /api/frame/blob/<artifactId>/comment-image` (image upload).

**Push signal** · `verified (captured)`: the frame WebSocket (`/api/frame/sync`, §2.1) sends `{"kind":"ctrl:comment","slug":<artifactId>}` after every comment change.

**How Claude sees them** · `verified (live)`
In a Design session, `mcp__claude-artifacts__read_comments {slug}` returns `{ notice, threads: [{ id, created_at, sent_by_user, anchor: { label, detail, file }, comment_count, last_comment_at, first_comment: { id, author_id, author_name, author_access, text, created_at, by_user } }] }`. Every text field is wrapped in an `<untrusted-comment-…>` tag. The anchor `path` is not shown, so `label` and `detail` are the only location hints Claude gets. The tool's notice tells Claude to act on threads with `sent_by_user: false` (posted without "Send to Claude") only when the user's own message asks. In that state `reply_comment` answers `403 "Claude is not activated on this thread"`.

---

## 3. Sequences the web app uses

### 3.1 Open an existing Design chat (`/chat/<chatId>?artifact=<artifactId>`), captured order

1. `GET /edge-api/bootstrap/<org>/app_start` and `GET chat_conversations_v2?limit=30…` (sidebar).
2. `POST /claudeai-rpc/…ConversationService/StreamTimeline` (protobuf; chat id in field 1). This is the conversation timeline. The REST `chat_conversations/<chatId>` GET was not used by the page in this build, but it still answers.
3. `GET /api/frame/frames?limit=48&view=compact`, then `GET /api/frame/<artifactId>?via=user_open&bk=initial&actor=id&vt=1&rw=1` (manifest).
4. Inner document `GET /code/artifact/<artifactId>?m=light&vf=anthropic&chrome=none&hostcaps=…`, then `<artifactId>.frame.claudeusercontent.com` `/_warmup` and `POST /_f/<ver>/` (`__frame_t`), then `_files.json` and `project/canvas.json`.
5. `GET /api/frame/artifacts?ids=…&rel=all&view=lean`, `GET /v1/code/sessions/<cse>?omit_bound_device=true`, `GET chat_conversations/<chatId>/serving`, `GET /api/frame/types/<dsTypeSlug>/instances?limit=200` (picker), `GET /api/frame/resident/<artifactId>?…`.
6. `wss://claude.ai/api/frame/sync?slug=<artifactId>` (live versions) and `GET /v1/code/sessions/watch` (SSE).

### 3.2 Create a new Design and send the first prompt (model, effort, Design System)

Reconstructed from the bundles (`useCreateArtifactFromType` and the Cowork starter) and checked live: the Cowork warm path as the MCP uses it (§4), and the chat path as the web app's Design card uses it (§2.3).

1. `POST /api/frame/types/<designTypeSlug>/create?org=<org>&idempotency_key=<uuid>` with `{ title, target_type_version: null, entrypoint }` returns `slug` = `<artifactId>`. Then `POST /api/frame/retitle/<artifactId>` if the title must change (the Node flow already does this).
2. The web app then opens the work surface, chosen by gates and the `preferChat` option:
   - **Cowork** (URL `/cowork/<cse>?artifact=<artifactId>`): `POST /api/organizations/<org>/cowork/sessions` with `{ message, message_uuid, origin_artifact_id: <artifactId>, started_as_artifact_type_id: <designTypeSlug>, model, effort_level, extended_thinking_enabled?, timezone, file_attachments?/images?, title? }`. Alternatively, warm first (`title:"__warming__"`) and post the opening batch to `/events` as in §2.4.
   - **Chat** (URL `/chat/<chatId>?artifact=<artifactId>`): `POST chat_conversations` with `{ uuid, name, model, started_with_artifact: {artifact_uuid}, started_as_artifact_type_id, design_systems? }`, then `POST …/completion`. Alternatively, the CCR-backed chat path (`startEmptyChatAtCcr`), whose send goes through Connect RPC (§2.3).
3. Design System: chat settings `design_systems` (chat), or `PUT /v1/code/sessions/<cse> { client_metadata: { design_systems: { ids, at } } }` (Cowork). The web app does this when the type declares design systems (`er(m).designSystems&&Un(q)`).
4. The MCP then posts `set_permission_mode: acceptEdits` to the session `events`, as the web app does (`bypassPermissions` is refused by the multi-tenant host, §2.4); tool prompts are answered by auto-approval.

### 3.3 Follow-up prompt

- **Cowork**: one `POST /v1/code/sessions/<cse>/events` with optional `set_model` / `apply_flag_settings{effortLevel}` / `set_max_thinking_tokens` control requests followed by the `type:"user"` event (§2.4). Only send when `GET /v1/code/sessions/<cse>` shows `worker_status:"idle"`.
- **Chat**: the web app sends with `ConversationService/PerformAction` (protobuf). The MCP posts the same `/events` batch to the chat's `workspace_session_id` (from `GET …/serving`; its `send_refusal` is ignored, §2.3). Live, that turn ran and updated the artifact, but the prompt did not appear in the chat transcript (`chat_messages` unchanged, not shown in the chat UI).

### 3.4 Attach files

- Cowork: upload to `/api/organizations/<org>/cowork/attachments` and pass the results in `file_attachments` (`verified (live)`, on an opening prompt and on a follow-up). Alternatively, stage into the sandbox with `/v1/code/sessions/<cse>/files/uploads`, then the filestore `createFile`, then `/v1/code/sessions/<cse>/files`, and pass `staged_files`. Small images can go inline as `images: [{base64, media_type}]` on session start.
- Chat: `POST /api/<org>/upload` (multipart `file`) gives `file_uuid`, which goes in `files: [file_uuid]` on `completion`. Alternatively, the `prepare-upload` + `createFile` filestore path.

### 3.5 How completion is detected

Use any of these, most direct first:
1. Cowork session: `GET /v1/code/sessions/<cse>` → `worker_status: "idle"` and a finished `status_bucket`, plus a `result` event (`payload.type:"result"`, `subtype:"success"`, `total_cost_usd`) newer than the prompt's `user` event in `/events`. `requires_action_details_list` non-empty means it is waiting on a tool approval (already handled by `auto-approve`).
2. Artifact: the frame WebSocket sends `ctrl:invalidate {ver}` when a version is published, and `GET /api/frame/<artifactId>` shows a new `ver` / `history[0]` / file `sha256` set. `GET /api/frame/versions/<artifactId>` shows the new `<ver>`.
3. Chat: `completion_status.is_pending == false`, and the newest assistant message has a terminal `stop_reason` (`end_turn`, `stop_sequence`, `max_tokens`, `refusal`). `pending_client_action` non-null means waiting on an approval (answer with `tool_approval`).
4. The `completion` SSE ends with `message_stop` (only when the client holds the stream).

---

## 4. What the MCP write tools do now

The write tools no longer drive the composer UI. Every step is a request made with `fetch`
inside a signed-in claude.ai page (cookies + Cloudflare): the browser is the transport, not the
interface. The request builders are in `src/tools/generate/requests.rs` and the sequences in
`flow.rs` / `ds_sync.rs`.

**Session order.** A new session is started warm and named, and the first prompt goes through
`/events`. The first prompt is not sent inline in `POST …/cowork/sessions`. The bundle shows two
start paths: `startRemoteCoworkSession`, which carries `message` inline, and the warm path
(`warmRemoteCoworkSession`, then `recordRemoteCoworkOriginArtifact` via
`PUT {add_tags:["config:origin-artifact:<id>"]}`, then the opening `/events` batch). The
Design System binding is a separate `PUT … {client_metadata}`. Only the warm path lets the binding
land before the first turn reads it, so it is used for every create.

**Artifact note.** Tagging the session with its artifact is not enough: without more, Claude
published the first prompt to a new page artifact. Like the web app (§2.3), every prompt now
carries hidden `<system-reminder>` text before the prompt itself: for a new artifact the
"just created a new, empty Design (System) artifact at <url>" note, for later turns a short
"this conversation works on the artifact at <url>; update it in place; do not create or publish
a new artifact unless asked" note, and, when a Design System is bound (remembered in the index
as `designSystemId`), the web app's Design System note. With the note, turns published into the
intended artifact.

| Tool | Requests, in order | Confidence |
|---|---|---|
| `design_create` | `GET /edge-api/bootstrap/<org>/app_start` (model id; refused before anything exists if unavailable) → Design System titles via `types/<dsTypeSlug>/instances` (when `designSystem`) → `POST /api/frame/types/<designTypeSlug>/create?idempotency_key=<uuid>` `{title, target_type_version:null, entrypoint:"page_menu"}` → `POST /api/organizations/<org>/cowork/sessions` `{title:"__warming__", model, effort_level, started_as_artifact_type_id, timezone}` → `PUT /v1/code/sessions/<cse>` `{add_tags:["config:origin-artifact:<id>"]}` → `PUT … {title}` → `PUT … {client_metadata:{design_systems:{ids:[<dsId>], at}}}` (only with `designSystem`) → `POST /api/organizations/<org>/cowork/attachments` per file (multipart `file`) → `POST /v1/code/sessions/<cse>/events` `[user {content: [artifact note, prompt], file_attachments?}]` → `set_permission_mode acceptEdits` → wait/monitor with auto-approval. The index entry is `surface:"cowork"`. A failure before the prompt is posted deletes the artifact, the session and the index entry. | `verified (live)` |
| `design_iterate` | Cowork surface: `GET /v1/code/sessions/<cse>` (must be `idle`) → optional `PUT {client_metadata}` → `POST /api/organizations/<org>/cowork/attachments` per file (with `attachments`) → `/events` `[set_model?, apply_flag_settings{effortLevel}?, user]`, with the control requests only when the session's `config` differs and the uploads in the `user` event's `file_attachments`. Chat surface (a chat in the index, or a Design whose listing has `last_edit.chat`): `GET …/serving` for the `workspace_session_id` (its `send_refusal` is ignored), then the same batch posted there. | `verified (live)`; a chat-surface prompt does not appear in the chat transcript |
| `design_edit` | A `design_iterate` turn with literal replacements, then a manifest re-read. | as `design_iterate` |
| `design_variants` | N independent `design_create` calls, at most 3 at once. | as `design_create` |
| `design_system_sync` | New system: `create` on `<dsTypeSlug>` (`entrypoint:"design_system_picker"`), then a warm session as above. Existing system: its session from the index or listing (`resolve_session_id`), otherwise a new warm session tagged with the artifact. Then the zip goes to `cowork/attachments` and the sync prompt is a `user` event; the corrective turn is a second `user` event. Verification by manifest and `sha256` is unchanged. | `verified (live)` (new system, update, unchanged skip) |
| `design_login` | Local accounts: a visible browser for sign-in, MFA and Cloudflare. External accounts (`ws` given): records the browser's DevTools WebSocket and probes the sign-in once in a background tab; no window is opened. | n/a |

Model and effort mapping: model names (`opus-5.5`, `claude-opus-5-5`, `Opus 5.5`, `opus`) resolve to
an id in `claude_ai_available_models`, the exact version or the newest of the family. Efforts
`low|medium|high|extra|max` (also `xhigh` and the Korean labels) map to the API values
`low|medium|high|xhigh|max`. Results echo the model id and the canonical effort name.
`extended_thinking_enabled` and `set_max_thinking_tokens` are not sent: the Design models use
effort levels (`thinking.type` `effort`/`effort_and_mode` in `model_selector_state`).

**Still needs the browser:** login and session refresh; `cf_clearance` / `__cf_bm` refresh; acting
as the HTTP client so requests carry the browser TLS fingerprint and cookies. Calls from a plain
HTTP client with copied cookies worked only without a spoofed Chrome User-Agent and are not a
supported mode.

**Live test results (2026-12-15)**, all with throw-away names, deleted afterwards:
1. `create` with an idempotency key: `200` (shape in §2.1); the repeat returned the same `slug` with `replayed: true`; `DELETE` → `204`, then the manifest → `404`.
2. `design_create {withoutDesignSystem, wait}` on the warm path: without the artifact note the turn published a new page artifact (`no_output`); with the note it published into the Design (`done`).
3. `design_iterate` with another model and effort: `apply_flag_settings` + `set_model` changed the session config; the turn ended `done`.
4. `design_create {designSystem}`: `client_metadata.design_systems {ids, at}` read back; the turn read the Design System's files.
5. Attachments: a PNG (`file_kind:"image"`) and the sync zip went through `cowork/attachments` → `file_attachments`.
6. The web app's own Design chat: create `entrypoint:"template"`, `POST chat_conversations`, send by `PerformAction` with hidden notes (§2.2, §2.3).
7. `interrupt`: the worker was idle within 2 s.
8. `rw=1` manifest: no `manageServer`.
9. `design_iterate` on a Design made in the web app's chat: the turn ran in the chat's Cowork session and updated the artifact; the prompt is not in the chat transcript.
10. `design_system_sync`: new system created and verified; an update reused its session; an unchanged package was skipped.
11. Comments (§2.7): `design_comment` (text target) and `design_annotate { postComments: true }` pinned one comment each on a board element. Both pins showed on their elements in the web UI. A `design_iterate` (Sonnet, low effort, $0.15) asked to apply the open comments called `read_comments`, then `edit_version` with both changes. Its `reply_comment` calls were refused (`403`, threads not sent to Claude). `design_comment_resolve` resolved both threads; a reply reopened one.
12. `design_iterate { attachments: [<png>] }` (Haiku 5.5, low effort) on a throw-away Design: the `user` event carried `file_attachments` (`file_kind:"image"`, `media_type:"image/png"`). Claude read the file at `/mnt/user-data/uploads/<prefix>-<name>.png`, uploaded it into the artifact with `upload_asset` (a `/_blob/<id>` asset of the same size), used it as the page's banner, and described its colours, shapes and text correctly. The create and two follow-ups cost $0.12 together.

**Comment and review tools.** `design_comments` lists `GET /api/frame/comments/<id>` and maps each
anchor's file hash back to a board file through the manifest. `design_comment` renders the board,
resolves the target to an element below `#dc-root`, and posts `{text, anchor, id}` with an
element anchor (`dca…` on the board when the target is outside a `.dc.html` root). The pin goes
at the target's top-right corner, or at the given point. `label` is `<board> › <tag> "<text>"`
and `detail` is the board file (with the finding's note for `design_annotate`), because those are
what `read_comments` shows Claude.
`design_comment_resolve` posts `…/resolve` or `…/delete`. `design_annotate { postComments }`
posts one thread per finding the same way, with ids chosen before the call so a retry does not
duplicate threads. No tool sets `to_claude`. To have Claude act on comments, ask it in a
`design_iterate` prompt.
