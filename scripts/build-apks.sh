#!/usr/bin/env bash
# Build, validate and checksum the five debug APKs for one bootstrap variant.
#
# Shared by .github/workflows/debug_build.yml (CI) and
# .github/workflows/attach_debug_apks_to_release.yml (release). Keeping the
# version-name handling, APK validation and SHA-256 manifest in one place means
# the two build paths cannot drift apart.
#
# Inputs (environment):
#   PACKAGE_VARIANT   apt-android-7 | apt-android-5                (required)
#   BUILD_MODE        ci (default) | release
#   GITHUB_SHA, GITHUB_EVENT_NAME, PR_HEAD_SHA   used in ci mode
#   GITHUB_REF        used in release mode
#   DIST_DIR          staging directory (default: dist/$PACKAGE_VARIANT)
#
# Outputs: exports APK_DIR_PATH, APK_VERSION_TAG, APK_BASENAME_PREFIX,
# RELEASE_VERSION_NAME to GITHUB_ENV and as step outputs to GITHUB_OUTPUT when
# those files are present (i.e. when run from GitHub Actions).
set -euo pipefail

die() { printf '::error::%s\n' "$*" >&2; exit 1; }

PACKAGE_VARIANT=${PACKAGE_VARIANT:-}
case "$PACKAGE_VARIANT" in
    apt-android-7 | apt-android-5) ;;
    *) die "PACKAGE_VARIANT must be apt-android-7 or apt-android-5 (got '${PACKAGE_VARIANT}')" ;;
esac

BUILD_MODE=${BUILD_MODE:-ci}
case "$BUILD_MODE" in
    ci | release) ;;
    *) die "BUILD_MODE must be ci or release (got '${BUILD_MODE}')" ;;
esac

# The version name is authored in app/build.gradle and validated by Gradle.
# Read the same value here so the APK file names and the embedded version agree.
CURRENT_VERSION_NAME_REGEX='\s+versionName "([^"]+)"$'
CURRENT_VERSION_NAME="$(grep -m 1 -E "$CURRENT_VERSION_NAME_REGEX" ./app/build.gradle | sed -r "s/$CURRENT_VERSION_NAME_REGEX/\1/")"
[ -n "$CURRENT_VERSION_NAME" ] || die "Could not read versionName from ./app/build.gradle"

if [ "$BUILD_MODE" = release ]; then
    RELEASE_VERSION_NAME=${GITHUB_REF:-}
    RELEASE_VERSION_NAME=${RELEASE_VERSION_NAME/refs\/tags\//}
    [ -n "$RELEASE_VERSION_NAME" ] || die "GITHUB_REF is required in release mode"
    APP_VERSION_NAME=${RELEASE_VERSION_NAME#v}
    APK_VERSION_TAG="$RELEASE_VERSION_NAME+$PACKAGE_VARIANT-github-debug"
else
    COMMIT_SHA=${GITHUB_SHA:-}
    if [ "${GITHUB_EVENT_NAME:-}" = pull_request ]; then
        # Do not use the synthetic merge commit for PR artifacts.
        COMMIT_SHA=${PR_HEAD_SHA:-$COMMIT_SHA}
    fi
    [ -n "$COMMIT_SHA" ] || die "GITHUB_SHA is required in ci mode"
    APP_VERSION_NAME=$CURRENT_VERSION_NAME
    RELEASE_VERSION_NAME="v$APP_VERSION_NAME+${COMMIT_SHA:0:7}"
    APK_VERSION_TAG="$RELEASE_VERSION_NAME-$PACKAGE_VARIANT-github-debug"
fi

# Semver 2.0.0, the same expression used by validateVersionName() in Gradle.
python3 - "$APP_VERSION_NAME" "$RELEASE_VERSION_NAME" <<'PY' || die "Version name is not valid Semver 2.0.0"
import re
import sys

pattern = (r'^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)'
           r'(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)'
           r'(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?'
           r'(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$')
for value in sys.argv[1:]:
    # The leading "v" of a tag is a tag convention, not part of the version.
    if not re.fullmatch(pattern, value.lstrip('v')):
        print(f'::error::Invalid Semver 2.0.0 version: {value}', file=sys.stderr)
        raise SystemExit(1)
PY

APK_DIR_PATH="./app/build/outputs/apk/debug"
APK_BASENAME_PREFIX="termux-app_$APK_VERSION_TAG"
DIST_DIR=${DIST_DIR:-"dist/$PACKAGE_VARIANT"}
ABIS=(universal arm64-v8a armeabi-v7a x86_64 x86)

printf 'Building %s (%s)\n' "$APK_VERSION_TAG" "$PACKAGE_VARIANT"
export TERMUX_APP_VERSION_NAME="$APP_VERSION_NAME"
export TERMUX_APK_VERSION_TAG="$APK_VERSION_TAG"
export TERMUX_PACKAGE_VARIANT="$PACKAGE_VARIANT"

./gradlew assembleDebug --console=plain || die "Build failed for '$APK_VERSION_TAG'"

printf 'Validating APKs\n'
for abi in "${ABIS[@]}"; do
    apk="$APK_DIR_PATH/${APK_BASENAME_PREFIX}_$abi.apk"
    [ -f "$apk" ] || die "Missing APK '$apk'. Files found: $(ls "$APK_DIR_PATH" 2>/dev/null)"
done

# Reproducibility: publish the digests alongside the artifacts.
(cd "$APK_DIR_PATH" && sha256sum \
    "${APK_BASENAME_PREFIX}_universal.apk" \
    "${APK_BASENAME_PREFIX}_arm64-v8a.apk" \
    "${APK_BASENAME_PREFIX}_armeabi-v7a.apk" \
    "${APK_BASENAME_PREFIX}_x86_64.apk" \
    "${APK_BASENAME_PREFIX}_x86.apk" \
    > "${APK_BASENAME_PREFIX}_sha256sums")
[ "$(wc -l < "$APK_DIR_PATH/${APK_BASENAME_PREFIX}_sha256sums")" -eq 5 ] \
    || die "SHA-256 manifest does not list all five APKs"

# Stage a self-contained artifact: the APKs, their digests and the AGP metadata.
mkdir -p "$DIST_DIR"
for abi in "${ABIS[@]}"; do
    cp "$APK_DIR_PATH/${APK_BASENAME_PREFIX}_$abi.apk" "$DIST_DIR/"
done
cp "$APK_DIR_PATH/${APK_BASENAME_PREFIX}_sha256sums" "$DIST_DIR/"
cp "$APK_DIR_PATH/output-metadata.json" "$DIST_DIR/"

if [ -n "${GITHUB_ENV:-}" ]; then
    {
        echo "APK_DIR_PATH=$APK_DIR_PATH"
        echo "APK_VERSION_TAG=$APK_VERSION_TAG"
        echo "APK_BASENAME_PREFIX=$APK_BASENAME_PREFIX"
        echo "RELEASE_VERSION_NAME=$RELEASE_VERSION_NAME"
    } >> "$GITHUB_ENV"
fi
if [ -n "${GITHUB_OUTPUT:-}" ]; then
    {
        echo "apk_dir_path=$APK_DIR_PATH"
        echo "apk_version_tag=$APK_VERSION_TAG"
        echo "apk_basename_prefix=$APK_BASENAME_PREFIX"
        echo "release_version_name=$RELEASE_VERSION_NAME"
        echo "dist_dir=$DIST_DIR"
    } >> "$GITHUB_OUTPUT"
fi

printf 'Built and staged %s in %s\n' "$APK_VERSION_TAG" "$DIST_DIR"
