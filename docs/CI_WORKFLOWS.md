# CI workflows and scripts — index

Short map of what runs where. Workflow **names** below are the exact names shown
in the GitHub Actions badge/UI and used by the canary gate; do not rename them.

| Workflow file | Workflow name | Trigger | Purpose / outputs |
| --- | --- | --- | --- |
| `.github/workflows/run_tests.yml` | `Unit tests` | push to `master`, `android-10`, `plugins-system`; PR to `master`/`android-10`; dispatch | All JVM gates: Gradle wrapper validation, `:app:pluginCoreTest` (min 95), app suite (min 104, includes `PluginCatalogExtensionTest`), terminal emulator suite (min 146), release-variant suites. Uploads `unit-test-reports` (3 days). |
| `.github/workflows/debug_build.yml` | `Build` | **every** branch push; PR to `master`/`android-10`; dispatch | APKs for both bootstrap variants via `scripts/build-apks.sh`, one artifact per variant; `lintDebug`; API 34 x86_64 emulator smoke. Uploads `zen-apt-android-7`, `zen-apt-android-5` (1 day), `lint-report` and `emulator-smoke-evidence` (3 days). |
| `.github/workflows/canary.yml` | `Canary release` | `workflow_run` of `Build` + `Unit tests` on `master`, nightly 03:17 UTC, dispatch | Trust gate first, then build and refresh the single rolling `canary` pre-release via `scripts/canary-publish.sh`. See [CANARY.md](CANARY.md). |

Earlier duplicate workflows `Validate Gradle Wrapper` and
`Plugin verification (x86_64)` were consolidated: the wrapper checksum gate now
lives in `run_tests.yml`, and their unit-test/lint/APK/emulator gates now live in
`run_tests.yml` and `debug_build.yml`. No gate was removed in the consolidation.

`Dev build`, `Automatic Dependency Submission`, `Attach Debug APKs To Release`
and `Trigger Termux Library Builds on Jitpack` were removed. The first was folded
into `Build`; the other three were inherited from upstream and are inert here —
this fork publishes no versioned releases, and the Jitpack URLs pointed at
upstream `termux/termux-app`. Canary is the published build channel.

| Script | Purpose |
| --- | --- |
| `scripts/build-apks.sh` | Single source of version-name handling, `assembleDebug`, five-APK validation, SHA-256 manifest and staged `dist/<variant>/`. Used by `Build` and `Canary release`. |
| `scripts/check-unit-tests.py` | Gate helper: checks JUnit XML for a minimum test count and required classes, and folds in the Gradle exit code. Every count gate in `Unit tests` uses it. |
| `scripts/canary-publish.sh` | The only script that mutates GitHub state: moves `refs/tags/canary`, uploads clobbering assets and writes the release body. Supports `DRY_RUN=1`. |
| `scripts/emulator-smoke.sh` | Runs inside the API 34 x86_64 emulator against the downloaded `apt-android-7` universal/split APK. |

## Build artifacts

Each `Build` run uploads two APK artifacts: `zen-apt-android-7` and
`zen-apt-android-5`. Each contains the five ABI APKs, the SHA-256 manifest and
the build metadata for that variant. Artifacts are scoped to their workflow run,
and `overwrite: true` lets a re-run replace the previous attempt's copies.
APK artifacts use `retention-days: 1`; `lint-report`,
`emulator-smoke-evidence` and `unit-test-reports` use 3 days. APK uploads use
`if-no-files-found: error`; report uploads use `warn`.

## Version policy

Actions are upgraded together, with the exact major tags and resolved patch
versions recorded in [CI_TOOL_UPGRADES.md](CI_TOOL_UPGRADES.md). That document
also holds the staged plan for the Gradle/AGP/Kotlin/NDK/Compose/JDK jumps that
are deliberately **not** part of this push.
