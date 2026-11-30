# Native action recovery wire interface

This controlled slice is start-only. It uses AHP 1.1 against a selected local
editor route; live fresh-session and skill-owner behavior remain unqualified.
Routes requiring client-served plugin skills are rejected before dispatch.
Existing `ahp submit/watch/result` commands and saved-chat targets are unchanged.

```
agent-delegation action <prepare|start|recover|reconcile|result> <store-directory> <request.json>
```

Each command prints one JSON value. Exit 0 includes an uncertain outcome; exit 2
means invalid identity, corrupt/missing storage, or invalid configuration. The
host owns authorization to the private store. References are addresses within
that store, not bearer credentials. The CLI is not a multi-user service.

Prepare, start and recover identify the original Glade operation with this object:

```json
{"reference":{"runId":"run","stepId":"step"},"submissionId":"submission","callId":"call","recordedInput":{"fable":"Review Fable","neon":"Review Neon","note":null}}
```

The object is called `original` below. Only reference/submissionId/callId form
the lookup address. Recorded input and action requests are validated at that
address. Rust canonicalizes JSON objects by sorted keys. Supported numbers are
safe integers (-9007199254740991 through 9007199254740991); floating point values
are rejected, so JS/Rust serialization cannot silently change identity. Null and
absent fields differ. The bridge must not compute its own digest.

## Requests

Prepare, before either delegate starts:

```json
{"original":{},"keys":["fable","neon"]}
```

Replace `{}` with the complete original object. Response:
`{"operation":"<stable hash>","keys":["fable","neon"]}`.

Start (config is read and captured only when this key has no action yet):

```json
{"original":{},"key":"fable","kind":"start","target":"work-fable","config":"/absolute/route.json","prompt":"Review Fable"}
```

The route config uses the existing AHP fields `cli`, `profile`, `instanceId`,
`workspace`, `provider`, `model` and optional `sessionPolicy`; `pluginRoot` must
be absent/null and `requiredSkills` empty for this acceptance-returning slice.
The config path and its later contents are not used for an existing action.
Target is a stable caller label, not a second lookup into a target registry.

Recover (offline; returns every expected key):

```json
{"original":{}}
```

Response:

```json
{"fable":{"status":"accepted","action":{"version":1,"operation":"<hash>","key":"fable","kind":"start"},"assignment":{"version":1,"operation":"<hash>","key":"fable","kind":"start"}},"neon":{"status":"uncertain","action":{"version":1,"operation":"<hash>","key":"neon","kind":"start"},"reason":"Acceptance has not been established."}}
```

Start returns the corresponding single-key outcome. A valid manifest with a key
never started returns `{"status":"not-recorded"}`. If the original owner closes
its claim after failed preflight, before either mutation, the outcome is
`{"status":"not-dispatched","action":<reference>,"reason":"The original owner closed before dispatch after preflight failed."}`.
This is a closed action, not authorization to reuse that address. These four
statuses (`accepted`, `uncertain`, `not-recorded`, `not-dispatched`) are exhaustive.
No command automatically retries a recorded action, including a prepared action
whose owner died. A claim whose owner may still advance remains uncertain even
before a mutation intent has been recorded.

Reconcile (read-only toward AHP; it may commit newly verified evidence locally):

```json
{"action":{"version":1,"operation":"<hash>","key":"neon","kind":"start"}}
```

Result (offline; retained exact terminal result, or an unknown value):

```json
{"assignment":{"version":1,"operation":"<hash>","key":"fable","kind":"start"}}
```

Response when terminal:

```json
{"status":"terminal","assignment":{"version":1,"operation":"<hash>","key":"fable","kind":"start"},"session":"ahp-session:/...","chat":"ahp-chat:/...","turnId":"...","turn":{"id":"...","state":"complete","message":{"text":"Review Fable"},"responseParts":[{"kind":"markdown","content":"review"}]}}
```

Otherwise: `{"status":"unknown","reason":"No retained terminal result."}`.
The server's exact turn is checked with the existing saved-result verifier;
result does not discover an editor or consult a mutable target/configuration.

## Scripted AHP host requirements

Discovery calls the configured CLI as `agent endpoints --user-data-dir PROFILE`.
Return `{"endpoints":[{"type":"editor","instanceId":"...","endpoint":{"type":"socket","path":"..."},"connectionToken":"fixture-only"}]}`.
No `agent ps` lookup is needed to create the new session.

The client opens the local authenticated WebSocket and sends initialize with
protocolVersions `["1.1.0"]`, subscribes `ahp-root://` to validate the selected
provider/model/reasoning, and sends createSession with a client-selected session
URI, provider, workingDirectories, config and activeClient. It subscribes the
session for defaultChat and verifies workingDirectories/provider. It then sends
`dispatchAction` with `chat/turnStarted`, a pre-recorded turnId/clientSeq and exact
prompt/model, then subscribes the chat. The fixture can return the exact turn in
`turns` with terminal state and message (including model), or activeTurn with the
same id/message (active turns have no terminal `state`). Acceptance requires that
exact turn, prompt, model and reasoning configuration; an empty chat
is uncertain. To exercise lost acknowledgement, close the socket after recording
the turnStarted action. Reconcile initializes a fresh observer and only subscribes
the recorded session/chat; it never creates a session or sends an action.

Store layout: `<store>/<operation>/record.json`, protected by a separate OS lock
file. The manifest includes the action map; the server can inspect it to assert
that each mutation is preceded by a committed typed intent. The record contains
no endpoint tokens. A storage lock releases on crash, but cannot recreate an
action's single dispatch claim.

Reconcile and result resolve references without the original Glade call, so later
tool calls can collect Fable independently. The host controls access to the store.
