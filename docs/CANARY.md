# Canary builds

## One link to remember

**https://github.com/xeriomy/termux-zen/releases/tag/canary**

That page is permanent. Every time it is updated, the same download links point at the new
APKs, so you can bookmark it and come back later.

## What "canary" means

Canary is the testing channel. It is a **pre-release** built automatically from the current
`master` branch, not a versioned stable release. It is meant for people who want to try a fix
or feature right away. Expect rough edges, and keep a backup of anything you care about.

The APKs are `debuggable` and signed with the repository's shared test key — the same key used
by GitHub CI builds. Read the security warning in the [README](../README.md#github) before
installing. Do not treat a canary as a verified, official stable build.

## Which APK should I install?

The Downloads table on the canary page lists one row per **bootstrap variant** and **ABI**.
Install exactly one row:

| Your Android version | Bootstrap variant | If unsure which ABI |
| --- | --- | --- |
| 7 or newer | `apt-android-7` | use the `universal` APK |
| 5 or 6 | `apt-android-5` | use the `universal` APK |

`universal` runs on every supported device; picking your device's ABI (`arm64-v8a`,
`armeabi-v7a`, `x86_64` or `x86`) gives a smaller install. Installing an APK over an existing
GitHub test build works; installing over an F-Droid or Play Store build does not.

The two bootstrap variants are not interchangeable: Android 7+ devices must use
`apt-android-7`, and Android 5/6 devices must use `apt-android-5`.

## How often does it change?

- On every push to `master` **after both** CI workflows — `Build` (APKs, lint, emulator smoke)
  and `Unit tests` (all JVM suites with their count gates) — pass for that commit.
- Nightly at 03:17 UTC, so a quiet repository still gets a fresh build of the latest `master`.
- On demand with the "Run workflow" button on the
  [Canary release workflow](https://github.com/xeriomy/termux-zen/actions/workflows/canary.yml).

If CI is red, the canary page is left untouched: a failing build is never published. Running
the workflow again is safe — it replaces the tag pointer, the notes and the assets in place
instead of creating a second release.

## How is this different from stable releases and CI artifacts?

| | Canary | Stable release | CI artifacts |
| --- | --- | --- | --- |
| Where | One pre-release at tag `canary` | Versioned tags such as `v0.118.3` | A workflow run's Artifacts section |
| URL | Always the same | Changes with each version | Changes with each run |
| Updated | After green CI on `master`, nightly, or manually | When a maintainer tags a release | On every push/PR |
| Access | Public, no sign-in | Public, no sign-in | Requires a signed-in GitHub account |
| Lifetime | Replaced in place | Kept forever | Expires after 3 days (`Dev build`: 1 day) |
| Purpose | Try the newest code | Install a known-good version | Debug one specific commit or PR |

Stable releases and their tags are never created, moved or deleted by the canary workflow.
The canary is the only tag this automation touches.

## Checking a download

The `SHA256SUMS.txt` asset on the canary page lists the SHA-256 digest of every APK. On a
computer with `sha256sum`, verify a downloaded file with:

```sh
sha256sum termux-zen-canary-apt-android-7-universal.apk
```

Compare the printed hash with the row for that file in `SHA256SUMS.txt` (or in the Downloads
table). `BUILD_INFO.txt` on the same page records the exact commit, version and build time.
