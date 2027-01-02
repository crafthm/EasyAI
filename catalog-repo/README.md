# EasyAI Community Catalog (signed)

This repository is the independent, signed community catalog consumed by
EasyAI. Recipes are plain JSON data validated by `schema/recipe.schema.json`
from the EasyAI repository; the app ships no app-specific code for them.

## Contribution flow

1. Add or update one file per app at `recipes/<id>.json` (file name must match
   the recipe `id`).
2. Run the authoring gates locally with the EasyAI `smoke` binary:
   ```bash
   cargo build --no-default-features --features smoke --bin smoke
   smoke lint recipes
   smoke run recipes/<id>.json --image ubuntu:24.04 --mode live
   ```
   `smoke generate <repo-url> --out <review-dir>` can produce a candidate from
   repository metadata (LLM is authoring-time only). Passing the gate still
   requires human review before a PR is opened.
3. Open a pull request. The `Catalog gate` workflow runs `smoke lint recipes`
   and `smoke run` for every changed recipe. Branch protection must require
   this check; **a PR without a passing smoke run cannot be merged**.
4. After merge, a maintainer dispatches `Sign catalog index`. It rebuilds
   `index.json` deterministically and signs it with the Ed25519 key stored in
   the `EASYAI_CATALOG_SIGNING_KEY` repository secret, committing
   `index.json` and `index.json.sig`.

## Index and signature

- `index.json` lists `{id, path, sha256, source_url?, verified_scopes?}` for
  every recipe.
- `index.json.sig` is a detached base64 Ed25519 signature over the exact
  bytes of `index.json`.
- Clients pin the public key `vnW+0IB0Rmdmv0pbF2a6zmPINqPWZYjtWw/YBiYzdq4=`
  (`src/signed_catalog.rs`). Rotating the key requires an EasyAI release.
- Clients verify the signature, then verify each recipe's sha256 and schema
  before activating it under `<app-data>/catalog/community/`. Runtime listing
  and installation remain offline and read only the local cache.

## Review checklist

- [ ] Recipe came from `smoke generate` or a metadata converter, or was
      reviewed by hand.
- [ ] `smoke lint recipes` passes (no dangerous commands, host mounts, or
      paths outside the app boundary).
- [ ] `smoke run` passes for every declared method and records the verified
      scope in the recipe.
- [ ] Source URL and uninstall behavior are accurate.
