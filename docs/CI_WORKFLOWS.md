# CI workflows and scripts — index

Short map of what runs where. Workflow **names** below are the exact names shown
in the GitHub Actions badge/UI and used by the canary gate; do not rename them.

| Workflow file | Workflow name | Trigger | Purpose / outputs |
| --- | --- | --- | --- |
| `.github/workflows/run_tests.yml` | `Unit tests` | push to `master`, `android-10`, `plugins-system`; PR to `master`/`android-10`; dispatch | All JVM gates: Gradle wrapper validation, `:app:pluginCoreTest` (min 95), app suite (min 104, includes `PluginCatalogExtensionTest`), terminal emulator suite (min 146), release-variant suites. Uploads `unit-test-reports`. |
| `.github/workflows/debug_build.yml` | `Build` | push to `master`, `plugins-system`, `github-releases/**`; PR to `master`/`android-10`; dispatch | Both bootstrap variants via `scripts/build-apks.sh` with SHA-256 manifests; `lintDebug`; API 34 x86_64 emulator smoke. Uploads `termux-debug-apk-apt-android-7`, `termux-debug-apk-apt-android-5`, `lint-report`, `emulator-smoke-evidence`. |
| `.github/workflows/dev_build.yml` | `Dev build` | **every** branch push + dispatch | Same shared build helper for both variants; each of the five APKs per variant uploaded as its **own** artifact. No releases, tags or publishing. See artifact naming below. |
| `.github/workflows/canary.yml` | `Canary release` | `workflow_run` of `Build` + `Unit tests` on `master`, nightly 03:17 UTC, dispatch | Trust gate first, then build and refresh the single rolling `canary` pre-release via `scripts/canary-publish.sh`. See [CANARY.md](CANARY.md). |
| `.github/workflows/attach_debug_apks_to_release.yml` | `Attach Debug APKs To Release` | release published | Builds both variants and attaches five APKs + `sha256sums` to that release. Failure does not delete the release or tag. |
| `.github/workflows/dependency-submission.yml` | `Automatic Dependency Submission` | push to `master`, dispatch | Submits the Gradle dependency graph via `gradle/actions/dependency-submission@v6`. |
| `.github/workflows/trigger_library_builds_on_jitpack.yml` | `Trigger Termux Library Builds on Jitpack` | release published | Requests the three Jitpack POMs after a new release tag is detected. |

Earlier duplicate workflows `Validate Gradle Wrapper` and
`Plugin verification (x86_64)` were consolidated: the wrapper checksum gate now
lives in `run_tests.yml`, and their unit-test/lint/APK/emulator gates now live in
`run_tests.yml` and `debug_build.yml`. No gate was removed in the consolidation.

| Script | Purpose |
| --- | --- |
| `scripts/build-apks.sh` | Single source of version-name handling, `assembleDebug`, five-APK validation, SHA-256 manifest and staged `dist/<variant>/`. Used by `Build`, `Dev build`, `Canary release` and release attachment. |
| `scripts/check-unit-tests.py` | Gate helper: checks JUnit XML for a minimum test count and required classes, and folds in the Gradle exit code. Every count gate in `Unit tests` uses it. |
| `scripts/canary-publish.sh` | The only script that mutates GitHub state: moves `refs/tags/canary`, uploads clobbering assets and writes the release body. Supports `DRY_RUN=1`. |
| `scripts/emulator-smoke.sh` | Runs inside the API 34 x86_64 emulator against the downloaded `apt-android-7` universal/split APK. |

## Dev-build artifacts

Artifact name: `dev-apk-<branch>-<short-sha>-<run-id>-<attempt>-<variant>-<abi>`,
where `<branch>` is `GITHUB_REF_NAME` with anything outside `[A-Za-z0-9._-]`
replaced by `-` (max 40 chars), `<short-sha>` is the first 12 hex digits,
`<run-id>` is `GITHUB_RUN_ID`, `<attempt>` is `github.run_attempt`, `<variant>`
is `apt-android-7` / `apt-android-5`, and `<abi>` is `universal`, `arm64-v8a`,
`armeabi-v7a`, `x86_64` or `x86`. Run id plus attempt guarantees uniqueness
across branches, pushes and re-runs. `retention-days: 1`;
`if-no-files-found: error`. All other artifact-upload steps use
`retention-days: 3`.

## Version policy

Actions are upgraded together, with the exact major tags and resolved patch
versions recorded in [CI_TOOL_UPGRADES.md](CI_TOOL_UPGRADES.md). That document
also holds the staged plan for the Gradle/AGP/Kotlin/NDK/Compose/JDK jumps that
are deliberately **not** part of this push.
