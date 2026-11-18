# ADR-021: Integrations, local apps with their own launcher panel

- Status: accepted
- Date: 2026-11-18

## Context

HTTP Actions (launcher keys 3-9) record speech and post the transcript to a
webhook. That suits "speak and send", but not an app such as a local secrets
vault: its commands (lock, save, unlock) must fire on one key press, must
never carry speech, and should come from the app rather than be typed into
Phorminx by hand. Phorminx should offer one generic way for any local app to
plug in, with no per-app code in Phorminx and no server inside Phorminx.

## Decision

Phorminx gets **Integrations**. An app that runs on the same computer
registers by writing a small file; the user allows it twice (pairing, then
its action list); it then gets a launcher key that opens its own second
panel, like Messages. Pressing an entry sends an empty request to the app.

Phorminx never listens on a port. It reads files in the user's own folder and
only ever connects to `127.0.0.1`.

### 1. Registration file

The app writes, when it starts, and deletes when it exits:

`%LOCALAPPDATA%\Phorminx\integrations\<id>.json` (UTF-8, at most 4 KB)

```json
{"v":1,"id":"vault","name":"Vault","port":47800,"pid":1234,"public_key":"<base64>"}
```

- `id`: `^[a-z0-9][a-z0-9_-]{0,31}$`, equal to the file name.
- `name`: 1-40 characters, shown in the launcher and on the Integrations page.
- `port`: 1024-65535. The file carries a port, never a host or URL; Phorminx
  always connects to `http://127.0.0.1:<port>`.
- `pid`: the app's process id. A file whose process is not running is ignored.
- `public_key`: standard base64 of the 32 raw bytes of an Ed25519 public key.
  Phorminx shows its fingerprint (first 8 bytes of its SHA-256) when asking.

Other versions, wrong ids and invalid keys make Phorminx ignore the file.
Unknown fields are ignored here and in every response, so apps may add their
own; a host or URL in them is never used. Phorminx never edits or deletes files in this folder. The
folder is the same for every Phorminx profile.

### 2. Signed status (no token)

```
GET /v1/status
X-Integration-Challenge: <base64 of 32 random bytes, new for every request>
```

The answer is `200` with a JSON body, at most 64 KB:

```json
{"v":1,"id":"vault","version":"1.0.0","locked":true,"paired":false}
```

and the header `X-Integration-Signature: <base64 of the 64-byte Ed25519
signature>` over the UTF-8 bytes of

```
"phorminx-integration-status-v1\n" + <challenge header value exactly as sent> + "\n" + <lowercase hex SHA-256 of the exact body bytes>
```

`id` must equal the file's id. `locked` is optional, for apps without a lock.
Phorminx never sends its token with a status request (the check exists to
decide whether the token may be sent at all). It learns that a token was
revoked from a `401` on a later request. A `paired` field may be included but
is not used.

**Proof rule.** Phorminx makes a fresh, signed status check on the port
before every request that carries the token (actions, triggers, unpairing)
and before pairing. If the check fails (no answer, wrong signature, wrong
id), nothing else is sent. A program that takes the port after the app stops
can never obtain the token. Status checks made for the launcher time out
after 150 ms; the launcher never waits for them (it shows the last result and
refreshes in the background, and every 15 seconds).

### 3. Pairing

1. On the Integrations page the user chooses **Allow and pair**.
2. `POST /v1/pair` with `{"app":"phorminx","app_name":"Phorminx"}` returns
   `202 {"pair_id":"<1-64 of [A-Za-z0-9_-]>","code":"123456","expires_in":120}`.
   The app opens its **own** confirmation window showing the code; Phorminx
   shows the same code.
3. Phorminx polls `GET /v1/pair/<pair_id>` about once a second:
   `202 {"status":"pending"}`, `200 {"token":"...","scopes":[...]}`,
   `403` (declined) or `410` (expired).
4. The token (printable ASCII, at most 512 characters) is stored only as
   Windows DPAPI ciphertext (current user) in the profile's
   `integrations.json`. It may only trigger actions: no scope can read app data
   or wipe anything.

Unpairing: **Remove** deletes the token in Phorminx and sends
`DELETE /v1/pair` with the token (any 2xx; failures are ignored). The app may
also revoke the token itself; Phorminx then gets `401` and shows **Pair
again**.

### 4. Actions (registration of commands)

```
GET /v1/actions
Authorization: Bearer <token>
```

returns a bare JSON array of at most 9 entries:

```json
[{"id":"lock","label":"Lock now","when":"always"},
 {"id":"save","label":"Save secret","when":"unlocked"},
 {"id":"unlock","label":"Unlock","when":"locked"}]
```

`id` follows the id pattern, `label` is 1-40 characters, `when` is
`locked`, `unlocked` or `always` (default). After pairing, the user ticks the
actions that may appear in the launcher. An id the user has not approved
(including one the app adds later) stays hidden until the user ticks it.
`lock` is always listed first. If the list fails to load while the signed
status passes, the last approved list stays in the launcher.

### 5. Triggers

```
POST /v1/trigger/<id>
Authorization: Bearer <token>
Idempotency-Key: <UUID v4>
Content-Length: 0
```

The body is empty: no speech, no transcript, nothing typed. Any `2xx` is
success and shows a short confirmation. Errors may carry
`{"error":code,"message"}`; Phorminx shows its own short line for `400`,
`401` (pair again), `403`, `404`, `409`, `413`, `429`, `503` and for no
answer. Redirects are never followed, proxies are never used, requests time
out after 2 seconds.

### 6. Launcher

Each paired, running, enabled app with at least one approved action that
applies now takes a free main-panel key 3-9 after saved HTTP actions,
Messages and Investigations (its chosen key when free). The key opens the
app's panel with its actions on 1-9. If there are more apps than free keys,
one **Integrations** key opens a list of apps first. The keyboard hook has
one generic integration-panel mode, so a fast key sequence never leaks into
the focused window.

### 7. The user stays in control

- Two approvals: pairing (code confirmed in the app's own window) and the
  action list (in Phorminx).
- The app's key is pinned at pairing. A different key under the same id shows
  **Key changed** and nothing is sent until the user pairs again.
- Settings → Integrations lists every app with its state, port, key
  fingerprint and actions, and lets the user change its key, hide it, pair
  again or remove it.
- Phorminx announces a newly registered app once ("wants to join your
  launcher"); nothing is paired automatically.

## Example: a local secrets vault

The vault offers `lock` (always; never rate-limited), `save` (opens the
vault's own save dialog, the secret is typed there), `unlock` and `open`
(bring the vault's own windows forward; Phorminx never sees the master
password or any secret). Wiping is not offered to any token. The vault keeps
its own panic paths (its hotkey, tray, auto-lock); the Phorminx key is a
convenience.

## Consequences

- Any local app can add a launcher panel with no change to Phorminx.
- No listening port in Phorminx; the integrations folder and loopback are
  limited to the same Windows account.
- Speech never reaches an integration; HTTP Actions stay as they are for
  speak-and-send webhooks.
- Pairing and approval add two steps per app, by design.
