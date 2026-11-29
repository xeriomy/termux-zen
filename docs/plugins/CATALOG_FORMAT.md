# Signed catalog extension: revocation + dual-key pins

Canonical spec for the additive extension to the **API v2** signed index
(`schemaVersion: 2`). The same text is mirrored in the app checkout at
`docs/plugins/CATALOG_FORMAT.md`. Everything in this document is optional: an
index with no `revoked` list and one configured key verifies byte-for-byte as
before, and all existing plugin ZIPs stay valid.

## Wire format (exact fields)

Top level:

| Field | Type | Rules |
| --- | --- | --- |
| `schemaVersion` | integer | must be `2` |
| `repository` | string | 1..128 chars, no control chars |
| `plugins` | array | 0..500 API v2 entries (fields unchanged) |
| `revoked` | **optional** array | 0..100 revocation records; absent means empty |

Entry fields are unchanged: `id`, `name`, `version`, `description?`,
`minCoreVersion?`, `dependencies?`, `types?`, `url`, `sha256`, `size`.

Revocation record (all fields exact; unknown fields are rejected):

| Field | Type | Rules |
| --- | --- | --- |
| `id` | string | required; valid lowercase reverse-DNS plugin id, 3..128 chars; unique within `revoked` |
| `affected` | string | optional, 1..72 chars, no whitespace; see grammar below; **absent means all versions** |
| `reason` | string | optional, 1..256 chars, no control chars; shown to the user verbatim |

`affected` grammar:

- `*` — explicitly all versions of `id`.
- `<op><semver>` — matches a version `V` of `id` when `V <op> bound`, where
  `op` is one of `<`, `<=`, `=`, `>=`, `>` and `bound` is a strict Semver 2.0.0
  string (≤64 chars). Precedence follows `Semver` (prerelease ordering applies;
  build metadata is ignored, so `=1.0.0+build` matches `1.0.0`).
- No whitespace, no other operators, no ranges/comma lists. A malformed
  constraint fails closed when the index is parsed.

Generated indexes sort `revoked` by `id` ascending and contain at most one
record per `id`. A revocation may name an `id` that is **not** in `plugins`
(for example after the artifact was removed) — that is how an already-installed
copy is revoked.

## Behavior both repositories implement

- The signature is `SHA256withRSA` over the **exact** `index.json` bytes and may
  verify against **any one** of up to two configured public-key pins.
- A catalog entry whose own version matches a revocation cannot be newly
  installed or updated: artifact download is refused with a `revoked` error and
  the UI disables the action.
- An installed plugin whose `id` + version matches a revocation is **surfaced as
  revoked** (badge and reason in the hub). Its files, enabled state, version and
  user settings are **not** deleted or changed; user-configuration precedence is
  unchanged. The user may still disable, uninstall or customize it.
- No plugin capability is added; no expiry, replay counter or monotonic index
  version is introduced (those remain open limitations).

## App configuration (backward-compatible shape)

Build config string fields (empty = unset):

- `TERMUX_PLUGIN_REPOSITORY_URL`
- `TERMUX_PLUGIN_REPOSITORY_PUBLIC_KEY` — primary pin
- `TERMUX_PLUGIN_REPOSITORY_PUBLIC_KEY_2` — **optional second pin**

The catalog is enabled when the URL is set and at least one pin is set. Every
non-empty pin must be Base64 X.509 RSA ≥2048 bits; a malformed non-empty pin
fails closed. A build with only the primary pin behaves exactly as before.

**Rotation without a second app release:** ship a build that sets *both* pins
(current key + next key). A later index signed by either key alone is accepted
by that same build, so rotating the signing key then needs only a re-signed
index, not a new app release. No key value is committed in `app/build.gradle`;
setting the pins remains a build-time decision.

## Tooling configuration (plugins repository)

`catalog/config.json` keeps `repository` and `baseUrl` and may add:

- `revoked`: optional array of the records above (default `[]`).
- `signingPublicKeys`: optional array of 1..2 repository-relative `.b64` paths
  under `keys/` (default `["keys/repository_public_key.b64"]`).

`build-index` emits `revoked` only when non-empty. `verify-index` checks the
signature against any configured pin and rejects drift between the signed
`revoked` list and the config. Private keys stay local and untracked; only
public material is committed.
