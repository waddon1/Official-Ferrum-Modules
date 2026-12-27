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
- Module-owned Microsoft device-code sign-in with background polling, persisted public login status, cancellation on sign-out, account status, logout and launch sessions. Refresh tokens remain in the OS credential store; launch access tokens are not returned to Ferrum Core.
- Per-instance memory, Java path, JVM arguments and game arguments.
- Native mods/resource packs/shader packs inventory, enable, disable and remove.
- Modrinth and CurseForge mod search, compatible version selection and exact-version mod installation.
- Required dependency resolution and a managed-content registry containing provider/project/version identity, file path, size and SHA-256.
- Persistent per-mod update pins, read-only update checks and explicit apply actions.
- Verified dependency/cache reuse when existing files match their expected size and hashes.
- Modpack update preview and explicit apply for Modrinth/CurseForge releases across runtime profiles. The preview includes candidate Minecraft and loader metadata.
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
- Modpack updates can migrate Minecraft and loader profiles transactionally. The selected release is staged, the base and child version JSON/inheritance IDs are checked, and required client JARs must exist before commit. New runtime profiles are published in the same rollback-capable transaction as the lockfile, managed mods, overrides and instance metadata. Previous profiles remain available when IDs differ. Runtime profile IDs reject traversal, Windows device names and non-portable trailing characters.
- Device-code sign-in starts background polling on the module's long-lived Tokio runtime, so the UI RPC returns the QR/code without waiting for user approval. Sign-out increments a generation token to cancel a pending login and prevent late approval from recreating credentials.
- This is a clean break from the previous Theseus-backed implementation: old Theseus instances are not imported or migrated. The native registry defaults to its own launcher-data-root/minecraft-native-instances directory and starts empty. It uses a new native_instance_directory preference key and ignores the previous implementation's instance_directory setting. Both the migrated runtime/modules/io.github.waddon1.minecraft/theseus-runtime directory and its older modules/io.github.waddon1.minecraft/theseus-runtime location are deliberately left untouched: their database may contain account or other runtime state, so it is not safe to treat them as instance-only data. The native module uses its own secure credential store, so a fresh Microsoft sign-in may be required.

## Verification status

The Minecraft module has separate GitHub Actions workflows for Linux x86_64 and Windows x86_64. Both workflows run the full module/FME test suite and build every module binary for their target. The current pull-request checks are the source of truth for the latest run results.

The suite includes pack override import and reconciliation, user-file preservation, provider ownership changes, transactional rollback, process recovery and stop, and Minecraft/loader runtime migration. It also rejects incomplete staged client runtimes and unsafe runtime profile IDs. A clean-start regression test verifies that the native registry remains empty when legacy Theseus data exists at both the current and pre-migration runtime paths, that neither legacy database is deleted, and that an old custom instance_directory preference and its instance.json are neither reused nor deleted.

CI test/build results do not replace end-to-end game testing. Real Modrinth and CurseForge installation, Microsoft sign-in, launch, content updates and runtime-changing pack updates still need validation on Bazzite Flatpak.

## Remaining release gates

- Validate Microsoft device-code login, refresh, cancellation/sign-out and launch-session behaviour on Bazzite.
- Test Modrinth and CurseForge modpack install, local MRPack and CurseForge ZIP import, launch, mod updates and pack updates on Bazzite Flatpak.
- Test runtime-changing updates on Bazzite, including vanilla, Fabric, Quilt, Forge and NeoForge profiles, Java runtime selection, assets and native-library edge cases.
- Verify Ferrum Core's Library/Modpacks controls against the native instance and update APIs.
- Verify the first-run native registry is empty on Bazzite. Legacy Theseus runtime data and legacy custom instance directories remain unreferenced and untouched so account state and unrelated game data are not accidentally deleted.

Keep the pull request in draft and do not publish a module version until these release gates have been met.
