# GS Wiki connector for `antigravity`

No dependencies. Copy `gswiki_msp.py` next to `gswiki_connector.py` and import it.

## Wiring

Four calls, one per harness hook:

| Call | Harness hook | Effect |
|---|---|---|
| `beforeTask(prompt)` | task start / pre-step | returns the memory injection to prepend |
| `afterSuccess(...)` | task finished well | records a reusable approach |
| `afterFailure(...)` | task failed | records the lesson, ideally with the correction |
| `endSession()` | session ends | **settles** the staged observations |

`endSession()` is not optional: until it runs, everything recorded stays in the
staging area and is never retrieved again.

## Credential

Write operations need the local owner token. The SDK looks for `GSWIKI_AUTH_TOKEN`
first, then `<GSWIKI_ROOT>/owner.token`. Read-only use works without one.

## Protocol

See `docs/MSP.md` in the GS Wiki repository for the full event contract.
