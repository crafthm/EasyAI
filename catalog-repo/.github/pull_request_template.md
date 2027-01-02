## Catalog recipe

- App id:
- Upstream repository:
- Source of recipe: `smoke generate` / converter / manual review

## Gate checklist

- [ ] `smoke lint recipes` passes locally
- [ ] `smoke run recipes/<id>.json --image ubuntu:24.04` passes for every method
- [ ] Recipe reviewed by a maintainer; no unsafe commands or out-of-bound paths
- [ ] Signed index updated only after merge by the `Sign catalog index` workflow
