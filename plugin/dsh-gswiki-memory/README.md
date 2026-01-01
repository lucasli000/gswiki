# dsh-gswiki-memory

Connects session lifecycle events to a local GS Wiki service.

- `agent/pre-step` requests bounded recall and optionally injects it into the turn.
- `agent/turn-stopping` can request an explicit review before capturing observations.
- The default `shadow` mode records metadata without modifying prompts.

No knowledge identifiers or production allowlist are bundled. In the default allowlist
scope, injection fails closed until the operator configures a private JSON file:

```json
{
  "inject": {
    "scope": "allowlist",
    "allowlistFile": "/path/to/private/allowlist.json"
  }
}
```

An inline `inject.allowlist` array is also supported. Whole-corpus recall requires the
explicit setting `inject.scope: "corpus"`.

```bash
./install.sh
GSWIKI_BRIDGE_MODE=active ./install.sh
./uninstall.sh
node --test test/bridge.test.mjs
```

Logs contain operational metadata only, not prompts, knowledge text, or credentials.
