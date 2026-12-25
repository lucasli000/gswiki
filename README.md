# GS Wiki

Local-first knowledge graph and 3D Gaussian Splatting workbench. GS Wiki keeps Canonical knowledge as the source of truth and treats search indexes, vectors, visualizations, and projections as rebuildable derived data.

## Features

- Auditable knowledge revisions, evidence links, identity redirects, and cleaning changesets.
- Evidence-bound relation, summary, and deduplication proposals with human review gates.
- Lexical and optional vector retrieval, budgeted recall, spaced-repetition review, and graph navigation.
- HTTP, MCP, and Memory Service Protocol (MSP) interfaces plus Python and TypeScript connectors.
- Synthetic demo and evaluation fixtures; no production knowledge corpus is required to build or test.

## Security model

The service binds to loopback by default. Remote access and mutation routes require explicit authentication and capability configuration. Model API keys belong in local secret files and are never required by the test suite.

Derived search, vector, and visualization data can be rebuilt from Canonical objects. Lifecycle transitions remove inactive objects from active retrieval projections.

## Quick start

Requirements: a recent stable Rust toolchain and Node.js 22.6 or newer (Node.js 24 recommended for the TypeScript strip-types SDK tests).

```bash
git clone https://github.com/lucasli000/gswiki.git gswiki
cd gswiki
cargo build -p gswiki --release
cd web && npm ci && npm run build && cd ..
./target/release/gswiki showcase --root runtime/showcase
./target/release/gswiki serve \
  --root runtime/showcase \
  --web web/dist \
  --listen 127.0.0.1:18092
```

Open `http://127.0.0.1:18092`. The showcase writes synthetic data only and refuses to initialize over an active non-synthetic database.

For a private local data root, use `./target/release/gswiki serve --root YOUR_DATA_ROOT --web web/dist`. Keep that directory outside the repository.

## Data hygiene

Do not commit live knowledge assets, memory exports, databases, allowlists containing real knowledge identifiers, credentials, owner tokens, secret configuration, runtime logs, or local deployment metadata.

The DSH memory bridge ships without a knowledge allowlist. Allowlist mode fails closed until `inject.allowlistFile` or `inject.allowlist` is explicitly configured. Use `inject.scope: "corpus"` only when whole-corpus retrieval is intended.

See `docs/MSP.md` for the connector protocol. `docs/STATUS.md` is generated from an empty synthetic instance and contains version baselines only.

## Development

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/ci.sh
```

The CI script also builds the web shell, exercises plugin and connector contracts, runs security and memory-loop smoke tests, and checks synthetic evaluation fixtures. Slow packaging steps can be skipped during iteration with `scripts/ci.sh --fast`.

## License

MIT License with Non-Commercial Restriction (custom MIT + NonCommercial license). Personal study, non-commercial academic research, and non-profit experimentation are permitted; commercial use requires prior express written permission from the copyright holders. This is a source-available non-commercial license, not an OSI-approved open source license. See `LICENSE` for the full terms.

This change applies to distributions made after the license switch; copies of earlier releases already obtained under the MIT License remain governed by MIT for those recipients. Third-party dependencies retain their own licenses.
