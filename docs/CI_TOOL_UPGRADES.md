# CI toolchain upgrades (staged, NOT applied in this push)

This push upgrades **GitHub Actions only**. The Gradle wrapper, AGP, Kotlin,
Compose, NDK, `compileSdk` and JDK are deliberately left at the versions below.
Each jump is a separate, reviewable change with its own x86_64 CI run. No gate
is weakened, re-baselined without approval, or deleted along the way.

## Current pins (unchanged in this push)

| Tool | Current value | Where |
| --- | --- | --- |
| Gradle wrapper | `9.2.1` | `gradle/wrapper/gradle-wrapper.properties` |
| Android Gradle plugin | `8.13.2` | root `build.gradle` |
| Kotlin / Compose compiler plugin | `2.4.21` | root `build.gradle` |
| Compose BOM | `2025.10.00` | `app/build.gradle` |
| NDK | `29.0.14206865` | `gradle.properties`, the `sdkmanager` steps |
| `compileSdk` / `minSdk` / `targetSdk` | `36` / `21` / `28` | `gradle.properties` |
| JDK on CI | Temurin 17 | every `actions/setup-java` step |
| Robolectric | `4.10` | `app/build.gradle` |

## Action upgrades in this push (before → after)

Verified by resolving both the floating major tag and the patch tag with the
GitHub git-ref API on 2026-11-29; the major and patch tags point at the same
commit.

| Action | Before | Resolved before | After | Resolved after | Note |
| --- | --- | --- | --- | --- | --- |
| `actions/checkout` | `@v6` | `v6.1.0` | `@v7` | `v7.0.1` (`3d3c42e`) | Node 24, ESM. Refuses fork-PR checkout in `workflow_run` / `pull_request_target` unless `allow-unsafe-pr-checkout: true`; we do **not** opt in. |
| `actions/setup-java` | `@v5` | `v5.x` | `@v6` | `v6.3.0` (`d1374f8`) | ESM; Java problem matchers now opt-in (`problem-matcher`). Keeping `temurin` / `17`. |
| `actions/upload-artifact` | `@v6` | `v6.x` | `@v7` | `v7.0.2` (`cf430e0`) | Inputs unchanged (`name`, `path`, `if-no-files-found`, `retention-days`). |
| `gradle/actions/setup-gradle`, `gradle/actions/wrapper-validation` | `@v6` | latest stable | `@v6` | unchanged | Floating v6 already includes the recent fixes. |
| `android-actions/setup-android` | `@v4` | latest stable | `@v4` | unchanged | |
| `actions/download-artifact` | `@v8` | latest stable | `@v8` | unchanged | |
| `reactivecircus/android-emulator-runner` | `@v2` | latest stable | `@v2` | unchanged | |

The `Automatic Dependency Submission` workflow was removed in the later cleanup,
so `gradle/actions/dependency-submission` is no longer used by any workflow.

### Canary trust gate and checkout v7

`canary.yml` previously checked out `workflow_run.head_sha` **before** its trust
gate. Checkout v7 would refuse that ref for a fork pull request and fail the job
before the gate could skip it. The gate now runs **first**; checkout and version
resolution are `if: steps.gate.outputs.ready == 'true'`. The gate itself is
unchanged: still `push` to this repository only, still requires both `Build` and
`Unit tests` to be green for the exact SHA, still skips an already-current
release. No untrusted ref is fetched, and `allow-unsafe-pr-checkout` is never set.

## Staged plan — each stage is its own PR, with all gates green before the next

**Stage 0 — done in this push.** Actions, catalog wiring, the dev-build workflow,
3-day/1-day artifact retention, docs. Zero toolchain changes.

**Stage 1 — Gradle wrapper `9.2.1` → `9.7.x`.** Kotlin 2.4.21 is supported on
Gradle 7.6.3–9.7.0, so this is the safe ceiling for the current KGP. Verify:
`:app:pluginCoreTest`, `verifyUnitTests` (all count gates), `:app:lintDebug`,
both `scripts/build-apks.sh` variants, and the API 34 x86_64 emulator smoke.
Do not go past 9.7 until Stage 3.

**Stage 2 — AGP `8.13.2` → `9.x`.** Blockers in this tree:
`applicationVariants.all` in `app/build.gradle` (APK file naming and the
`downloadBootstraps` dependency) is removed in AGP 9 with no direct
replacement, and `getDefaultProguardFile('proguard-android.txt')` is no longer
allowed (`proguard-android-optimize.txt` is required). Migrate both to the new
Variant API, then rerun the full x86_64 gate set. KGP 2.4.21 supports AGP only
through `9.3.1`; do not pair a later AGP with it.

**Stage 3 — Kotlin / Compose compiler `2.4.21` → `2.5.x`.** Only after Stage 1
is above 9.7 and Stage 2 is at AGP ≥ 9.3.1, per the KGP compatibility table.
Recheck Compose compiler compatibility and every unit-test count gate.

**Stage 4 — NDK `29.0.14206865` → r30.** `app/build.gradle` passes `-Werror` to
ndk-build, so new r30 warnings become hard build failures. Build **both**
bootstrap variants on x86_64 and run the emulator smoke; native code cannot be
assembled or validated on this aarch64 host.

**Stage 5 — Compose BOM `2025.10.00` → a newer BOM / Compose 1.13.** The current
BOM is the newest line that still supports `minSdk 21`. A newer line changes
that floor and deprecates/changes APIs used by the plugin hub UI. Requires lint
plus an x86_64 emulator smoke on the lowest supported device, not just API 34.

**Stage 6 — Robolectric `4.10` → `4.16+` and JDK `17` → `21`.** Robolectric 4.16
supports SDK 36 but drops SDK 21/22 and needs Java 21 for SDK 36; this tree has
`minSdk 21` and CI on JDK 17. Move these together, rerun all JVM suites, and
only then discuss any test-count change as an explicit, separately approved
gate update. The current minimums (plugin core 95, app 104, terminal emulator
146) stay as they are.

## Sources

- AGP 9 removed APIs / compatibility: https://developer.android.com/build/releases/agp-9-0-0-release-notes#android-gradle-plugin-removed-apis
- AGP DSL/API migration timeline: https://developer.android.com/build/releases/gradle-plugin-roadmap
- Kotlin blog, AGP 9 migration (incl. `proguard-android-optimize.txt`): https://blog.jetbrains.com/kotlin/2026/01/update-your-projects-for-agp9/
- KGP/Gradle/AGP compatibility table: https://kotlinlang.org/docs/gradle-configure-project.html
- Gradle ↔ Java compatibility: https://docs.gradle.org/current/userguide/compatibility.html
- Gradle 9 upgrade guide: https://docs.gradle.org/9.0.0/userguide/upgrading_major_version_9.html
- NDK r30 changelog: https://github.com/android/ndk/wiki/Changelog-r30
- Robolectric compatibility table: https://robolectric.org/compatibility_table/
- Compose releases/BOM list: https://developer.android.com/jetpack/androidx/releases/compose#boms
- checkout v7 (fork-PR checkout, ESM): https://github.com/actions/checkout/blob/v7/README.md
- setup-java v6 (problem matcher opt-in, ESM): https://github.com/actions/setup-java/blob/v6/README.md
- upload-artifact v7: https://github.com/actions/upload-artifact/tree/v7
