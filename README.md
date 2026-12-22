# Shizuku Relay

One Rust server, one Kotlin app. AI clients call MCP tools. The phone runs the
tools through Shizuku. The phone connects out, so there is no open port on the
phone and no adb host.

```
AI client --HTTP--> relay (Render) <--WebSocket-- phone app --Shizuku--> Android
```

## What is in the box

| Part        | Path          | Language | Job                                        |
| ----------- | ------------- | -------- | ------------------------------------------ |
| Gateway     | `relay/`      | Rust     | MCP over HTTP, multi-device link, serial queue |
| Device app  | `android/`    | Kotlin   | Shizuku shell, approval, heartbeat, retry  |
| Deploy file | `render.yaml` | -        | Render free plan, Docker, health check     |

Tools: `doctor`, `adb_shell`, `device_info`, `ui_dump`, `screenshot`, `input`,
`current_app`, `screen_state`, `observe`, `notifications`, `connected_devices_online`
plus the arena groups: `say`/`chat`/`read`/`wait`/`alert`/`channels` (group
chat), `shortcuts`/`shortcut_add`/`shortcut_remove`/`shortcut_toggle`/`shortcut_run`
(saved commands), `logs` (activity log), and `click`/`long_press`/`scroll`/
`swipe`/`type_text`/`key`/`screen_text`/`screen_size`/`run` (device screen tools).

Every device tool takes an optional `device` (device id, or name/model): omit it
when one device is connected; required when several are. `connected_devices_online`
lists who is online.

## Code Mode (`execute`)

Tool 33 is `execute`: send JavaScript, the relay runs it in a QuickJS sandbox
(no network, imports, or timers), and only `console.log` output plus the return
value come back. Inside the script, every other tool is an async function on
`shizuku` — the `execute` tool description carries the generated TypeScript
signatures. Limits: code 16 KB, max 10 `shizuku.*` calls, 240 s total, output
capped at 256 KB. Each device command inside a script still prompts for phone
approval, one by one. All 32 direct tools stay available unchanged.

```js
const ctx = await shizuku.current_app({});
const out = await shizuku.adb_shell({command: "dumpsys window | grep mCurrentFocus"});
console.log(ctx, out.trim());
```

## Multi-device

The relay accepts many phone WebSocket links, keyed by a stable Android
`device_id` (`Settings.Secure.ANDROID_ID`, sent by the app in `hello`). Each
device runs one command at a time; different devices run in parallel. The agent
picks the target device per call with `device`; the relay picks it only when one
device is connected. Reconnecting the same device replaces its old link.

Open `GET /devices.html` for a live device list page (paste your MCP_HTTP_TOKEN
into the page; the underlying `GET /devices` JSON requires it).

## 1. Deploy the relay to Render

1. Push this folder to a GitHub repo.
2. In Render: **New > Blueprint**, pick the repo. Render reads `render.yaml`.
3. Set two secrets when Render asks:

```
MCP_HTTP_TOKEN=<random 48 hex chars>
RELAY_TOKEN=<random 48 hex chars>
```

Make them with `openssl rand -hex 24`. Use different values. Both must be 32+
chars or the server exits.

4. Deploy. The image is built from `relay/Dockerfile`. The health path is
   `/healthz`.

Free plan facts: 512 MB RAM, the service sleeps after about 15 minutes with no
traffic, and it wakes on the next request in about 30 seconds. The phone link
drops when the service sleeps. The app reconnects by itself.

## 2. Build the phone app

The app needs an Android SDK. This device has none. Two ways:

- **GitHub**: push, then open **Actions > android**. The workflow builds
  `app-release.apk`. Download it from the run page or from Releases.
- **Local**: `gradle -p android assembleDebug` with a JDK 17 and Android SDK 35.

Install the APK. Install and start the Shizuku app first. Shizuku must be
started through wireless debugging or adb; Shizuku shows how.

In the app:

1. URL: `wss://<your-service>.onrender.com/relay`
2. Relay token: the `RELAY_TOKEN` value.
3. Keep **Ask before each command** on. You get a notification with
   Approve/Deny for each command. No answer in 30 s means deny.
4. Press **Start** and grant Shizuku permission.

Allow notifications for the app. Without it, approval prompts cannot show and
commands are denied. The app shows a fixed notification while it runs. It stops after 30 idle
minutes, or from the **Stop** action.

## 3. Connect an MCP client

HTTP MCP endpoint: `https://<your-service>.onrender.com/mcp`, header
`Authorization: Bearer <MCP_HTTP_TOKEN>`.

Claude Code / generic JSON config:

```json
{
  "mcpServers": {
    "android": {
      "type": "http",
      "url": "https://<your-service>.onrender.com/mcp",
      "headers": { "Authorization": "Bearer <MCP_HTTP_TOKEN>" }
    }
  }
}
```

For clients that support a static header, use the config above with the
`/mcp` URL. ChatGPT, Gemini, and other connector UIs that cannot send a static
Bearer header use OAuth below.

Then ask the model: *"Run doctor."* You should get a UID and an SDK number from
the phone.

### ChatGPT custom MCP server

ChatGPT's custom MCP server form has no field for a static `Authorization`
header. Use OAuth:

1. Deploy the relay on public HTTPS (Render).
2. In ChatGPT, open **Plugins**, select **+ > Add custom MCP server**, and set:
   - Server URL: `https://<your-service>.onrender.com/mcp`
   - Authentication: **OAuth**
   - Leave client ID and client secret empty so ChatGPT uses Dynamic Client
     Registration.
3. Create the plugin/app, then click **Connect** if ChatGPT asks.
4. The browser opens the relay consent page. Enter `MCP_HTTP_TOKEN` and approve.
5. In a chat with the plugin enabled, ask it to *"Run doctor."*

The relay advertises RFC 9207 issuer identification, so ChatGPT uses the stable
callback `https://chatgpt.com/connector_platform_oauth_redirect`. It also accepts
ChatGPT's per-app callback form
`https://chatgpt.com/connector/oauth/<callback_id>` when displayed by ChatGPT.
OAuth tokens are bound to the audience `https://<your-service>.onrender.com/mcp`.

### Gemini custom Connected Apps

Gemini cannot send a static Bearer header. The relay exposes OAuth 2.1
discovery, Dynamic Client Registration, PKCE, refresh, and revocation:

- `/.well-known/oauth-protected-resource` (also `/.well-known/oauth-protected-resource/mcp`)
- `/.well-known/oauth-authorization-server`
- `/register`, `/authorize`, `/token`, `/revoke`

Setup:

1. Deploy the relay on public HTTPS (Render).
2. In the Gemini web app, open **Settings > Connected Apps > Custom apps** and
   add `https://<your-service>.onrender.com/mcp`.
3. The browser opens the relay consent page. Enter `MCP_HTTP_TOKEN` and approve.
4. In chat, mention the connected app (`@...`) and ask it to *"Run doctor."*

OAuth clients and tokens are signed with a key derived from `MCP_HTTP_TOKEN`, so
they survive Render sleep, restart, and redeploy. Rotating `MCP_HTTP_TOKEN`
invalidates every OAuth client and token. Authorization codes stay in memory for
5 minutes; if the service restarts during linking, retry the link. Revocation is
best-effort while the process lives; rotate `MCP_HTTP_TOKEN` to revoke tokens
that must not survive a restart. Dynamic registration only accepts Google OAuth
redirect URLs (`oauth-redirect*.googleusercontent.com/r/*` or `/a/*`), ChatGPT
redirect URLs (`chatgpt.com/connector_platform_oauth_redirect` and
`chatgpt.com/connector/oauth/<callback_id>`), and localhost for local testing.

To use fixed credentials instead of Dynamic Client Registration, set
`OAUTH_CLIENT_ID` and `OAUTH_CLIENT_SECRET` on Render, then enter the same two
values under Gemini's **Additional settings**. The secret may be sent as
`client_secret_post` or HTTP Basic. Redirect URIs still must be a Google,
ChatGPT, or localhost URL.

## 4. Check by hand

```
curl -s https://<service>.onrender.com/healthz
# {"ok":true}

curl -s https://<service>.onrender.com/mcp \
  -H "Authorization: Bearer $MCP_HTTP_TOKEN" \
  -H "content-type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

## Rules that the code enforces

- MCP calls need `MCP_HTTP_TOKEN` or a live OAuth access token. OAuth access
  tokens are bound to the `{origin}/mcp` audience and OAuth consent asks for
  `MCP_HTTP_TOKEN`; PKCE is S256 only and refresh tokens are not rotated. The
  device link needs `RELAY_TOKEN`. Token compare has no early exit.
- One command runs at a time. The relay waits up to 75 s (30 s approval + 30 s shell), then fails.
- Output cap: 256 KB. Screenshot cap: 8 MB. Command cap: 4096 bytes.
- `input text` accepts ASCII letters, digits and `.,:/@_+-` only. Spaces become
  `%s`. Shell text is never passed through.
- Command activity is logged to `activity.jsonl` (24 h TTL). Shortcuts live in `state.json` and chat in `chat.jsonl`. On Render's free plan the disk is ephemeral, so persisted state is lost when the service sleeps or redeploys.
- The phone link drops after 5 minutes of silence. The server sends a WebSocket
  ping every 30 s to check the link. The link accepts the token in the
  `Authorization: Bearer` header only.

## Limits (known, not hidden)

- **First run is the real test.** The relay passes its tests, but Shizuku paths
  are untested on hardware from here. Run `doctor` first.
- The release APK is signed with the key in the repo secrets. Updates install
  over the old version. Keep the keystore safe: a new key means a new app.
- No update checker and no in-app update flow yet.
- The free Render plan has no persistent disk. `state.json`, `chat.jsonl` and `activity.jsonl` are written to the working directory but are wiped when the service sleeps or redeploys; treat them as ephemeral caches.
- `adb_shell` is a full shell. Guard `MCP_HTTP_TOKEN` like a password. Keep
  approval on. With approval on, a command must be 800 characters or less, and
  the phone must be unlocked.
- `notifications` reads unredacted notification text. This includes one-time
  codes from other apps.
