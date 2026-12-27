# Native Minecraft Engine

## Goal

The Minecraft module is a Ferrum-owned Rust implementation of Minecraft instance and modpack management, following the established launcher workflows used by Prism. Prism is a behavioural reference only; it is not a runtime dependency.

Modrinth and CurseForge are first-class providers feeding one shared installer, instance registry, content manager, update engine and launch pipeline. The module owns all game lifecycle operations. It must not start another daemon or depend on an external manager to install, update, configure or launch Minecraft.

## Architecture

1. **Provider adapters** retrieve Modrinth and CurseForge project/version metadata and validate compatibility with the instance's Minecraft version and loader.
2. **Archive adapters** import Modrinth MRPack and CurseForge manifest ZIP packages into the same internal pack model.
3. **Shared installer** resolves Minecraft versions, loaders, dependencies, downloads, hashes, staging directories and atomic instance publication.
4. **Native instance registry** discovers, inspects, renames, duplicates, configures and deletes instances using on-disk metadata.
5. **Native launch manager** resolves Java, Minecraft version inheritance, classpath, native libraries, JVM/game arguments, Microsoft launch sessions and process lifecycle.
6. **Native content manager** searches, installs, lists, enables, disables and removes mods, resource packs and shader packs.
7. **Native update manager** provides read-only previews and explicit apply actions for individual mods and supported modpacks. FME lockfiles determine managed files; user data and unmanaged files are preserved.
8. **Shared verified cache** reuses artifacts only after file-size and published hash verification.

Provider-specific code must not own instance lifecycle. Modrinth and CurseForge both feed the shared engine.

## Current implementation

- Native instance discovery, inspect, rename, duplicate and delete with path, metadata and symlink validation.
- Native Modrinth and CurseForge modpack search and install.
- Native vanilla instance installation.
- Native local MRPack and CurseForge ZIP import.
- Native game launch, process status and stop.
- Module-owned Microsoft device-code sign-in, account status, logout and launch sessions.
- Per-instance memory, Java path, JVM arguments and game arguments.
- Native mods/resource packs/shader packs inventory, enable, disable and remove.
- Modrinth and CurseForge mod search, compatible version selection and exact-version mod installation.
- Required dependency resolution and a managed-content registry containing provider/project/version identity, file path, size and SHA-256.
- Persistent per-mod update pins, read-only update checks and explicit apply actions.
- Verified dependency/cache reuse when existing files match their expected size and hashes.
- Modpack update preview and explicit apply for supported Modrinth/CurseForge releases.
- Transactional lockfile reconciliation with tests for successful managed-file replacement, unmanaged-file preservation and rollback after a destination collision.
- Client-side pack overrides, including bundled local mod JARs, are installed after provider-managed FME files and tracked in a SHA-256 registry. Provider lockfile destinations take precedence. Updates replace or remove only unchanged files Ferrum previously installed; locally modified and untracked files remain user-owned. Override changes share the modpack transaction backup/rollback path.
- Persistent process records capture PID, OS process-start identity, Java executable and game working directory. Status and Stop can recover a process after the module restarts, with identity checks to avoid acting on a recycled PID.
- Core Modpacks/Library installed cards now come from the native instance registry and use the native Play action.

## Update safety rules

- Individual-mod checks do not modify files. Applying an update is a separate explicit action.
- Pinned mods are excluded from update checks and cannot be updated until unpinned.
- Managed files are rechecked against their recorded hashes before replacement.
- A destination already owned by an unmanaged file is never overwritten.
- Modpack updates reconcile FME lockfile-managed provider files and separately reconcile tracked client-side pack overrides. Files that no longer match Ferrum's recorded SHA-256 are treated as user-owned and preserved.
- Existing untracked files are never adopted or overwritten by a pack update. Pack overrides that collide with existing user files are skipped and remain untracked.
- Bundled local JARs and other client override files are tracked by the override registry. When a destination is also present in the provider lockfile, the provider-managed artifact wins and the override registry relinquishes ownership of that path.
- Modpack updates can migrate Minecraft and loader profiles transactionally. The new base/loader version JSON and client JAR are validated and published with the lockfile, managed mods, overrides and metadata; prior version profiles remain in the instance when their IDs differ.
- Legacy account, instance and game data is not deleted during this rework. A new sign-in may be required because the native module uses its own secure credential store.

## Verification status

GitHub Actions run [#165](https://github.com/waddon1/Official-Ferrum-Modules/actions/runs/52115501179) passed the Linux module/FME tests, all Minecraft binary builds and artifact upload. This includes the recovered-process status/stop integration test.

The pack override import and update transaction tests are being validated in a subsequent CI run. Linux CI results do not replace real Modrinth and CurseForge installation, Microsoft sign-in, launch and update testing on Bazzite Flatpak.

## Remaining release gates

- Run a new full CI build after removing the old bridge and runtime packaging.
- Validate Microsoft device-code login, refresh and launch-session behaviour on Bazzite.
- Test Modrinth and CurseForge modpack install, local archive import, launch, mod updates and pack updates on Bazzite Flatpak.
- Test vanilla, Fabric, Quilt, Forge and NeoForge launch profiles, including Java runtime selection and asset/native-library edge cases.
- Complete managed pack override/config reconciliation without overwriting user data.
- Complete process recovery and status tracking across module/launcher restarts.
- Verify Ferrum Core's Library/Modpacks controls against the native instance and update APIs.
- Build and validate the Windows module target.

Keep the pull request in draft and do not publish a module version until these release gates have been met.
