# Security policy

## Reporting a vulnerability

Report it privately through GitHub's security advisories: on this repository, open **Security › Report a
vulnerability** (<https://github.com/oxyc/den-atlas/security/advisories/new>). Please do not open a public issue,
pull request or discussion for it.

Say which route is affected, what an attacker gains, and how to reproduce it against a local atlas (`cargo run`
with a fetched dataset, or the image); do not test against anyone else's deployment. Den is maintained by one
person, so allow a few days for a first reply. Fixes land on `main` and ship in the next release; only the latest
release is supported.

## Threat model

Atlas is a public, read-only addon. It holds no accounts, tokens or per-user state: its answers come from a
published dataset and public catalog data, and the install URL carries only a region and a list of services, in
plain text. The one personal input is the body of `POST /recommend`, which a client fills from its household's
library to rank a billboard; atlas uses it for that answer and keeps it only where its operator opts in
(`RECOMMEND_FIXTURES`).

## Scope

- **Request handling**: a request that crashes atlas, reads out of bounds, or costs time or memory out of
  proportion to its size (search, filters, `/index/*`, `/recommend`).
- **Recommendation bodies**: a household's library from `POST /recommend` reaching a log, a cache shared with
  other clients, or another client's answer, beyond what `LOG_IDENTITY` and `RECOMMEND_FIXTURES` document.
- **Dataset authenticity**: atlas or `scripts/fetch-dataset.sh` accepting a dataset whose manifest was not signed
  by [den-dataset](https://github.com/oxyc/den-dataset)'s publishing workflow, or a store whose hash does not match
  that manifest.
- **Outbound requests**: making atlas fetch anything other than its configured upstreams.
- **Release images**: a published image that is not the one its tag's CI built and signed.

## Out of scope

- The quality or accuracy of the dataset; open a normal issue in den-dataset.
- That the catalog's public data (titles, years, rankings) can be read by anyone: it is public by design.
- Volumetric denial of service.
