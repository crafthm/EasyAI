# Signed Community Catalog Repository

This document describes the repository-side contribution flow and the
client-side sync path for the independent signed catalog (ROADMAP Phase 4.4).
The scaffold for the catalog repository lives in `catalog-repo/`.

## Repository layout

```
catalog-repo/
  recipes/<id>.json        # one recipe per app; file name must match recipe id
  index.json               # generated, deterministic index of recipes
  index.json.sig           # detached base64 Ed25519 signature over index.json bytes
  fixtures/<id>/           # optional pinned smoke fixtures
  .github/workflows/gate.yml   # PR lint + smoke gate (required status check)
  .github/workflows/sign.yml   # workflow_dispatch: rebuild + sign index
```

## Contribution flow (repository side)

1. Produce a candidate with `smoke generate <repo-url> --out <review-dir>` or
   `smoke convert`, or write a recipe by hand.
2. Pass `smoke lint recipes` and `smoke run recipes/<id>.json --image ubuntu:24.04`
   for every method. `smoke generate` already runs lint + pinned host smoke
   before staging a candidate; passing candidates still require human review.
3. Open a PR in the catalog repository. `gate.yml` runs schema/safety lint on
   all recipes and a smoke run on every changed recipe (pinned fixtures when
   present, otherwise live). Branch protection requires this check, so a PR
   without a passing smoke run cannot be merged.
4. After merge, a maintainer dispatches `sign.yml`. It runs
   `smoke catalog-index --recipes recipes --out index.json --signature index.json.sig`
   with the `EASYAI_CATALOG_SIGNING_KEY` secret (base64 32-byte Ed25519 seed)
   and commits the signed index.

## Index format

```json
{
  "version": 1,
  "generated_at": "1798761600",
  "recipes": [
    {
      "id": "demo",
      "path": "recipes/demo.json",
      "sha256": "<64 hex chars>",
      "source_url": "https://github.com/owner/demo",
      "verified_scopes": ["linux-x86_64 / ubuntu:24.04 / package-manager"]
    }
  ]
}
```

`index.json.sig` is the standard-base64 Ed25519 signature over the exact bytes
of `index.json` (a trailing newline counts). `smoke catalog-index` writes both
files; `smoke catalog-verify <index.json> <signature>` verifies them against
the pinned public key.

Validation rejects unsupported index versions, duplicate or unsafe ids,
absolute/`..`/backslash paths, non-`.json` paths, and malformed sha256 values.

## Client side

- Pinned public key: `src/signed_catalog.rs::PINNED_PUBLIC_KEY_B64`. Rotating
  the key requires shipping a new EasyAI release.
- Explicit sync: the Tauri command `sync_community_catalog` (Settings →
  Catalog → Update community catalog) and the authoring CLI
  `smoke catalog-sync --app-data <dir>` fetch `index.json` and `index.json.sig`
  through the `ArtifactSource` seam, verify the signature, verify each recipe
  file's sha256 and schema, then atomically activate them in
  `<app-data>/catalog/community/`. Recipes no longer listed in the verified
  index are removed from that cache.
- Any signature, fetch, checksum or validation failure aborts before writing,
  leaving the previously cached community catalog unchanged.
- Runtime catalog listing, install, start and stop never fetch the index; they
  read bundled recipes and local imported/community files only, preserving
  offline determinism.
- `smoke catalog-sync --fixtures tests/fixtures/signed_catalog` can exercise
  the client path offline; `tests/fixtures/signed_catalog/` contains an index
  signed by the pinned key and `tests/signed_catalog.rs` verifies it.
