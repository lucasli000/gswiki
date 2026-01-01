# GS Wiki connector for `orca`

No build step and no runtime dependencies. Run the files directly on Node 22.6+, Bun or Deno — Node strips the types at load time.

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

## Compiling to JavaScript

The connector imports `./gswiki_msp.ts`. If your project compiles TypeScript to
JavaScript, either enable `rewriteRelativeImportExtensions` (TypeScript 5.7+) so the
emitted import points at `./gswiki_msp.js`, or change that one specifier by hand.
The import is the only thing that differs between the two setups.
