# ADR-021: Integrations, local apps on the launcher, and launcher groups

- Status: accepted
- Date: 2026-11-18 (launcher groups added 2026-11-27)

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
its action list); its actions then go on the launcher, by default in a
group named after the app (see "Launcher groups"). Pressing an entry sends an
empty request to the app.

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

Integration actions appear wherever the user put them in the launcher tree
(next section). A newly approved app gets a group named after it with its
approved actions, Lock first. Entries of an app that is not running, not
answering, hidden or locked out stay where they are, greyed with a short
reason, and do nothing until the app is back.

### 7. The user stays in control

- Two approvals: pairing (code confirmed in the app's own window) and the
  action list (in Phorminx).
- The app's key is pinned at pairing. A different key under the same id shows
  **Key changed** and nothing is sent until the user pairs again.
- Settings → Integrations lists every app with its state, port, key
  fingerprint, actions and where they are on the launcher, and lets the user
  hide it, pair again or remove it. Settings → Launcher arranges the keys.
- Phorminx announces a newly registered app once ("wants to join your
  launcher"); nothing is paired automatically.

## Launcher groups

This replaces the first version's rule of one free key per app (with a
shared **Integrations** key when they did not fit).

### Model

The profile keeps `launcher-tree.json`:

```json
{"v":1,
 "root":{"5":{"kind":"group","name":"Work","children":{
           "1":{"kind":"action","target":{"type":"integration","app_id":"vault","action_id":"lock"},"label":"Lock now"},
           "2":{"kind":"group","name":"Reports","children":{
             "1":{"kind":"action","target":{"type":"http_action","id":"a1"},"label":""}}}}},
         "6":{"kind":"action","target":{"type":"integration","app_id":"vault","action_id":"save"},"label":"Save secret"}},
 "placed_apps":["vault"]}
```

- `root` maps a main-panel key to a node. The tree may use keys 3-9 that
  saved HTTP actions with their own key, Messages (and promoted contacts) and
  Investigations do not use; these are computed exactly as the launcher does
  (`launcher_tree::fixed_rows`).
- A node is an **action** (`integration` app and action id, or a saved
  `http_action` id, started exactly like its own launcher key: recording,
  transcript, webhook) or a **group** with a name and children on keys 1-9.
- Rules, checked in Rust on every change (`LauncherTree::apply`): one entry
  per key, keys in range, a new or changed main-panel key must be free, group
  names 1-40 characters, groups at most 4 levels deep, a group never moves
  into itself. A refused change leaves the file untouched. A file that fails
  the rules or has another `v` is reported on the Launcher page and never
  overwritten.
- `label` is the last label seen, shown while the app is away.
- Stale entries (app removed, not running, not answering, hidden, key
  changed, pair again; action no longer offered, not approved, only while
  locked/unlocked; HTTP action deleted) stay in the tree, render greyed with
  the reason and do nothing when pressed. They work again when the cause goes
  away. A main-panel key that something else takes later hides that tree
  entry; the Launcher page asks the user to give it another key.

### Default places

When an app is approved (and on every launcher opening, so existing
approvals from the first version migrate), each app not in `placed_apps` with
at least one approved action gets a group named after it with its approved
actions on 1-9, Lock first:

1. on a free main-panel key, its old preferred key when free;
2. the last free main-panel key becomes an **Apps** group that holds this
   app's group and later ones (the main panel is never filled with apps
   alone);
3. with no free key and no room in **Apps**, the app is not placed; the
   Launcher page lists its actions under "Not on the launcher".

An app whose actions are already somewhere in the tree is not placed again.
Placement never moves or renames anything, and an app is placed once: a
group the user deleted stays deleted. Removing an app in Integrations forgets
that it was placed, so pairing it again gives it a place if nothing of it is
left.

### Launcher and keyboard hook

A main-panel key with an action fires it (integration actions at once: an
empty POST, no recording, no history). A group key opens a panel titled with
the breadcrumb ("Work › Reports") listing its entries on 1-9; groups end in
"›". **Backspace** goes up one level (from a first-level group, back to the
main panel), **Esc** closes.

The keyboard hook has one generic tree panel mode instead of the
integration-panel mode: it keeps the path of keys pressed and a mask per
panel (keys that act, keys that open a group). The masks of first-level
groups are published when the launcher opens; deeper panels are published
by the app tagged with their path, and the hook uses a mask only while its
own path matches, so a fast key into a panel the app has not shown yet is
swallowed rather than guessed. Keys of unavailable entries are not in the
mask (they are swallowed and the launcher stays open), and unavailable
main-panel entries are swallowed the same way.

### Settings → Launcher

Shows keys 3-9 with what is on each (keys used by others read-only), the
groups as an indented tree, and a preview of the launcher panel. The user can
add a group or an action (a picker with every approved action of each
allowed app and every saved Action), change a key (only free keys are
offered), rename a group, move an entry to the main panel or into another
group, and delete (with an Undo toast). The Integrations cards say where each
app's actions are and no longer offer a key choice.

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
