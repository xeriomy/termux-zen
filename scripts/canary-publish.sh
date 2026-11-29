#!/usr/bin/env bash
# Stage the ten canary APKs, write the release notes and refresh the single
# rolling `canary` pre-release. This script is the only place that mutates
# GitHub state; the build itself is done by scripts/build-apks.sh.
#
# Inputs (environment):
#   REPO / GITHUB_REPOSITORY   owner/name                         (required)
#   TARGET_SHA                commit the APKs were built from     (required)
#   CANARY_VERSION            display version for these notes    (required)
#   BUILD_DATE                ISO-8601 UTC build timestamp        (required)
#   ARTIFACTS_DIR             downloaded artifact root           (default: artifacts)
#   STAGE_DIR                 staging directory                   (default: canary-stage)
#   DRY_RUN=1                 stage + write notes, print but do not run gh
#   GH_BIN                    gh executable                       (default: gh)
#
# Asset names are intentionally version-independent: `gh release upload
# --clobber` replaces them on every run, so the download URLs below never
# change and old assets do not pile up. The tag pointer, release body and
# assets are the only GitHub objects this script ever touches, and all of
# them belong to the `canary` tag.
set -euo pipefail

die() { printf '::error::%s\n' "$*" >&2; exit 1; }
log() { printf '%s\n' "$*"; }

REPO=${REPO:-${GITHUB_REPOSITORY:-}}
TARGET_SHA=${TARGET_SHA:-}
CANARY_VERSION=${CANARY_VERSION:-}
BUILD_DATE=${BUILD_DATE:-}
ARTIFACTS_DIR=${ARTIFACTS_DIR:-artifacts}
STAGE_DIR=${STAGE_DIR:-canary-stage}
DRY_RUN=${DRY_RUN:-0}
GH_BIN=${GH_BIN:-gh}
RELEASE_NAME="Termux: Zen Canary $CANARY_VERSION"

VARIANTS=(apt-android-7 apt-android-5)
ABIS=(universal arm64-v8a armeabi-v7a x86_64 x86)

[ -n "$REPO" ] || die "REPO (or GITHUB_REPOSITORY) is required"
[ -n "$TARGET_SHA" ] || die "TARGET_SHA is required"
[ -n "$CANARY_VERSION" ] || die "CANARY_VERSION is required"
[ -n "$BUILD_DATE" ] || die "BUILD_DATE is required"

# Print planned mutations in dry-run mode; execute them otherwise.
gh_call() {
    if [ "$DRY_RUN" = 1 ]; then
        log "[dry-run] gh $*"
        return 0
    fi
    "$GH_BIN" "$@"
}

# Same as gh_call but captures stdout (used when we need a value back).
gh_capture() {
    if [ "$DRY_RUN" = 1 ]; then
        log "[dry-run] gh $*" >&2
        return 0
    fi
    "$GH_BIN" "$@"
}

log "Staging canary assets for $TARGET_SHA"
mkdir -p "$STAGE_DIR"
: > "$STAGE_DIR/SHA256SUMS.txt"
ROWS="$STAGE_DIR/.rows.tmp"
: > "$ROWS"

for variant in "${VARIANTS[@]}"; do
    src="$ARTIFACTS_DIR/canary-apk-$variant"
    [ -d "$src" ] || die "Missing downloaded artifact directory '$src'"

    # build-apks.sh writes a five-line SHA-256 manifest. Use it as the source
    # of truth and cross-check every copied APK against it.
    manifest=$(find "$src" -maxdepth 1 -type f -name '*_sha256sums' -print -quit)
    [ -n "$manifest" ] || die "No *_sha256sums manifest in '$src'"
    [ "$(wc -l < "$manifest")" -eq 5 ] || die "Manifest '$manifest' does not list five APKs"

    case "$variant" in
        apt-android-7) android="Android 7+" ;;
        apt-android-5) android="Android 5/6" ;;
    esac

    for abi in "${ABIS[@]}"; do
        versioned=$(awk -v abi="$abi" '$2 ~ ("_" abi ".apk$") { print $2; exit }' "$manifest")
        [ -n "$versioned" ] || die "No '$abi' APK listed in '$manifest'"
        [ -f "$src/$versioned" ] || die "Missing APK '$src/$versioned'"

        asset="termux-zen-canary-$variant-$abi.apk"
        cp "$src/$versioned" "$STAGE_DIR/$asset"
        actual=$(sha256sum "$STAGE_DIR/$asset" | awk '{ print $1 }')
        expected=$(awk -v f="$versioned" '$2 == f { print $1; exit }' "$manifest")
        [ "$actual" = "$expected" ] \
            || die "Checksum mismatch for '$asset': helper says '$expected', file is '$actual'"

        printf '%s  %s\n' "$actual" "$asset" >> "$STAGE_DIR/SHA256SUMS.txt"
        printf '| %s (%s) | %s | [APK](https://github.com/%s/releases/download/canary/%s) | `%s` |\n' \
            "$variant" "$android" "$abi" "$REPO" "$asset" "$actual" >> "$ROWS"
    done
done

[ "$(wc -l < "$STAGE_DIR/SHA256SUMS.txt")" -eq 10 ] \
    || die "SHA256SUMS.txt does not list all ten APKs"

{
    printf 'Canary version: %s\n' "$CANARY_VERSION"
    printf 'Commit: %s\n' "$TARGET_SHA"
    printf 'Built (UTC): %s\n' "$BUILD_DATE"
    printf 'Variants: apt-android-7 (Android 7+), apt-android-5 (Android 5/6)\n'
    printf 'Source: https://github.com/%s/tree/%s\n' "$REPO" "$TARGET_SHA"
} > "$STAGE_DIR/BUILD_INFO.txt"

short_sha=${TARGET_SHA:0:7}
commit_url="https://github.com/$REPO/commit/$TARGET_SHA"
{
    printf '## Termux: Zen Canary\n\n'
    printf '**Version:** `%s`  \n' "$CANARY_VERSION"
    printf '**Commit:** [`%s`](%s)  \n' "$short_sha" "$commit_url"
    printf '**Built:** %s (UTC)\n\n' "$BUILD_DATE"
    printf 'Rolling pre-release rebuilt from `master` and replaced whenever both CI\n'
    printf 'workflows (`Build` and `Unit tests`) are green for the commit above. Expect\n'
    printf 'rough edges; this is a test build, not a stable release.\n\n'
    printf '### Downloads\n\n'
    printf '| Bootstrap (Android) | ABI | File | SHA-256 |\n'
    printf '| --- | --- | --- | --- |\n'
    cat "$ROWS"
    printf '\nInstall **one** row. `universal` works on every supported device; the other\n'
    printf 'ABIs are smaller. Use `apt-android-7` on Android 7+ and `apt-android-5` on\n'
    printf 'Android 5/6. These APKs are `debuggable` and use the shared test key described\n'
    printf 'in the repository README security warning.\n\n'
    printf '**Checksums:** [SHA256SUMS.txt](https://github.com/%s/releases/download/canary/SHA256SUMS.txt)' "$REPO"
    printf ' · **Build info:** [BUILD_INFO.txt](https://github.com/%s/releases/download/canary/BUILD_INFO.txt)\n' "$REPO"
} > "$STAGE_DIR/RELEASE_BODY.md"
rm -f "$ROWS"

log "Wrote $STAGE_DIR/RELEASE_BODY.md and SHA256SUMS.txt"

if [ "${GITHUB_STEP_SUMMARY:-}" != "" ]; then
    {
        printf '### Canary release prepared\n\n'
        cat "$STAGE_DIR/RELEASE_BODY.md"
    } >> "$GITHUB_STEP_SUMMARY"
fi

# Move the single lightweight `canary` tag. No other ref is touched.
if gh_capture api --silent "repos/$REPO/git/ref/tags/canary" >/dev/null 2>&1; then
    gh_call api -X PATCH "repos/$REPO/git/refs/tags/canary" -f sha="$TARGET_SHA" -f force=true
else
    gh_call api -X POST "repos/$REPO/git/refs" -f ref="refs/tags/canary" -f sha="$TARGET_SHA"
fi

# Find (or create) the release attached to that tag. The first version of the
# notes is deliberately minimal: if asset upload fails, the body still points
# at the previous good build, so the next run will not consider itself done.
release_id=$(gh_capture api "repos/$REPO/releases/tags/canary" --jq '.id' 2>/dev/null || true)
if [ -z "$release_id" ]; then
    release_id=$(gh_capture api -X POST "repos/$REPO/releases" \
        -f tag_name=canary -f name="Termux: Zen Canary (preparing)" \
        -f body="Preparing canary build..." -f target_commitish="$TARGET_SHA" \
        -f prerelease=true -f draft=false -f make_latest=false \
        --jq '.id' 2>/dev/null || true)
    # PATCH also accepts the tag name, which keeps the dry-run plan readable.
    [ -n "$release_id" ] || [ "$DRY_RUN" = 1 ] \
        || die "Could not create the canary release"
    release_id=${release_id:-canary}
fi

assets=()
for variant in "${VARIANTS[@]}"; do
    for abi in "${ABIS[@]}"; do
        assets+=("$STAGE_DIR/termux-zen-canary-$variant-$abi.apk")
    done
done
assets+=("$STAGE_DIR/SHA256SUMS.txt" "$STAGE_DIR/BUILD_INFO.txt")

# --clobber replaces same-named assets instead of accumulating versions.
gh_call release upload canary "${assets[@]}" --repo "$REPO" --clobber

# Publish the final notes last: the commit SHA in the body is the marker that
# prepare uses to skip redundant re-runs of an already-current canary.
gh_call api -X PATCH "repos/$REPO/releases/$release_id" \
    -f name="$RELEASE_NAME" \
    -f "body=@$STAGE_DIR/RELEASE_BODY.md" \
    -f target_commitish="$TARGET_SHA" \
    -f prerelease=true -f draft=false -f make_latest=false

log "Canary release refreshed: https://github.com/$REPO/releases/tag/canary"
