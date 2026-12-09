# CI workflows and scripts — index

Short map of what runs where. The workflow **name** below is the exact name shown
in the GitHub Actions badge/UI; do not rename it.

| Workflow file | Workflow name | Trigger | Purpose / outputs |
| --- | --- | --- | --- |
| `.github/workflows/ci.yml` | `Build & Test` | push to **every** branch; PR to `master`/`android-10`; dispatch — but **not** for docs-only changes (`paths-ignore: '**/*.md', 'docs/**'` on push and PR; workflow-file changes still trigger) | Five jobs, all former gates verbatim: `apk` (both bootstrap variants via `scripts/build-apks.sh`, uploads the five `apt-android-7` APKs as `zen-<abi>`, 1 day), `lint` (`lintDebug`, `lint-report` 3 days), `emulator-smoke` (API 34 x86_64, `emulator-smoke-evidence` 3 days; **manual-only — runs only on `workflow_dispatch`**, still gated on `needs: apk` + `apk_built`), `wrapper-validation` (Gradle wrapper checksum), `unit-tests` (all JVM gates: `:app:pluginCoreTest` min 95, app suite min 104 incl. `PluginCatalogExtensionTest`, terminal emulator suite min 146, release-variant suites; uploads `unit-test-reports`, 3 days). The two former Unit-tests jobs keep their old push-branch restriction (`master`/`android-10`/`plugins-system`) via a job-level `if`; PRs and dispatch always run them. |

This single workflow consolidates the former `Build` (`debug_build.yml`) and
`Unit tests` (`run_tests.yml`) workflows, modelled on xeriomy/mihon's
[`build.yml`](https://github.com/xeriomy/mihon/blob/main/.github/workflows/build.yml)
(one workflow named `Build & Test`, workflow-level `contents: read`, one
cancel-in-progress concurrency group, PR path filtering that excludes Markdown).
Job names, needs and steps are preserved verbatim from the two former workflows;
no gate was removed in the consolidation. The only trigger changes are the
docs-only `paths-ignore` above and the former Unit-tests branch restriction
moving from workflow triggers to a job-level `if`. Mihon's own workflow filters
only PRs (via `paths:` negations) and runs on `main` pushes only; this
repository keeps its every-branch push trigger and adds `paths-ignore` to both
push and PR as stated above.

Earlier duplicate workflows `Validate Gradle Wrapper` and
`Plugin verification (x86_64)` were consolidated into the former
`run_tests.yml`/`debug_build.yml` pair. `Dev build`,
`Automatic Dependency Submission`, `Attach Debug APKs To Release`
and `Trigger Termux Library Builds on Jitpack` were removed. The first was folded
into the `apk` job; the other three were inherited from upstream and are inert here —
this fork publishes no versioned releases, and the Jitpack URLs pointed at
upstream `termux/termux-app`.

| Script | Purpose |
| --- | --- |
| `scripts/build-apks.sh` | Single source of version-name handling, `assembleDebug`, five-APK validation, SHA-256 manifest and staged `dist/<variant>/`. Used by the `apk` job in `Build & Test`. |
| `scripts/check-unit-tests.py` | Gate helper: checks JUnit XML for a minimum test count and required classes, and folds in the Gradle exit code. Every count gate in the `unit-tests` job uses it. |
| `scripts/emulator-smoke.sh` | Runs inside the API 34 x86_64 emulator against the downloaded `apt-android-7` universal/split APK. |

## Build artifacts

Each `Build & Test` run uploads five APK artifacts from the `apt-android-7` variant:
`zen-universal`, `zen-arm64-v8a`, `zen-armeabi-v7a`, `zen-x86_64` and `zen-x86`.
The `apt-android-5` variant is still built but has no CI artifact.
Artifacts are scoped to their workflow run, and `overwrite: true` lets a re-run
replace the previous attempt's copies. APK artifacts use `retention-days: 1`;
`lint-report`, `emulator-smoke-evidence` and `unit-test-reports` use 3 days.
APK uploads use `if-no-files-found: error`; report uploads use `warn`.

## Version policy

Actions are upgraded together, with the exact major tags and resolved patch
versions recorded in [CI_TOOL_UPGRADES.md](CI_TOOL_UPGRADES.md). That document
also holds the staged plan for the Gradle/AGP/Kotlin/NDK/Compose/JDK jumps that
are deliberately **not** part of this push.
