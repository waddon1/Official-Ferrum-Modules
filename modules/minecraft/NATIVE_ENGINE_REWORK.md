# Native Minecraft Engine Rework

## Decision

Replace the Theseus-owned Minecraft lifecycle with a Ferrum-owned Rust implementation inspired by Prism Launcher's instance and modpack workflows. Do not add Prism as a runtime dependency. Modrinth and CurseForge are first-class providers feeding one shared installer and instance model.

## Audit of the current Minecraft-Module branch

The branch already contains substantial reusable native code:

- `installer.rs` downloads Modrinth MRPack and CurseForge modpack archives, stages instance directories, installs vanilla Minecraft, installs supported loaders, applies overrides, resolves managed files, verifies hashes and writes instance metadata.
- `mrpack.rs` validates MRPack archives and their paths.
- `fme_archive.rs` imports/exports MRPack and CurseForge ZIP manifests.
- `fme_resolver.rs` resolves Modrinth and CurseForge files and dependencies.
- `fme.rs` defines the native manifest and lockfile, integrity checks and update policy.
- `loaders.rs` installs Fabric, Quilt, Forge and NeoForge profiles/libraries.
- `auth.rs` contains Microsoft account authentication and secure credential storage.

The current product does not use that native code as the owner of the game lifecycle:

- `theseus_bridge.rs` starts a persistent Theseus sidecar and communicates with it over a Unix socket.
- The RPC dispatch in `main.rs` routes installed-instance listing, modpack installation, instance management, content management, updates and launch to Theseus.
- `ui.rs` labels Modrinth installation as “Install with Theseus”, uses Theseus RPCs throughout the Library/content screen, and explicitly says CurseForge runtime support is unavailable.
- FME currently handles provider/manifest/mod-file work and parts of archive installation, but does not yet provide a complete native launch pipeline.

This split is the primary architectural defect: two systems exist, but Theseus owns the operations users need to work.

## Target architecture

Keep the implementation inside the existing Minecraft Rust package. Do not create another daemon, sidecar, external launcher dependency or parallel instance database.

1. **Provider adapters**: Modrinth and CurseForge search, version selection, archive metadata and downloads.
2. **Archive adapters**: MRPack and CurseForge manifest ZIP import, override extraction and validation.
3. **Shared installer**: staging, Minecraft version installation, loader installation, managed-file resolution, verification and atomic publication.
4. **Instance manager**: one native instance directory and metadata format; list, inspect, rename, duplicate, configure and delete.
5. **Launch manager**: resolve Java, authenticate Microsoft account, construct Mojang-compatible classpath/JVM/game arguments, start and monitor the game process.
6. **Update manager**: preview provider pack updates and apply only after explicit approval; preserve worlds, user configuration and unmanaged files.
7. **Shared cache**: reuse verified Minecraft libraries, assets and provider downloads across instances.

Provider-specific code must not own instance lifecycle. Both providers must feed the same installer, instance manager and launch manager.

## Migration order

1. Make native instance metadata and filesystem scanning authoritative.
2. Route Modrinth and CurseForge modpack installation through the existing native installer functions. (Implemented; CI and Bazzite validation still required.)
3. Replace Theseus Library operations with native instance list/inspect/rename/delete/duplicate/settings operations. (Core instance registry and management actions implemented.)
4. Complete native Minecraft launch and process monitoring. (Initial native launch, status and stop pipeline implemented; compatibility validation remains.)
5. Port mod enable/disable/remove and mod search/install to the native instance format. (Native inventory, enable/disable/remove, Modrinth/CurseForge search and exact-version installation implemented; updates remain.)
6. Implement approved native modpack and individual-mod updates, preserving user files and pins.
7. Connect Ferrum Core's Modpacks/Library flows to the native instance APIs.
8. Remove Theseus runtime packaging, bridge, RPCs, permissions, UI references and migration code only after native parity tests pass.

## Acceptance tests

- Install a real Modrinth MRPack and a real CurseForge modpack ZIP through the same installer.
- Validate manifest paths, loader compatibility, overrides, required dependencies and checksums.
- Reuse cached verified libraries/assets across two instances.
- Restart Ferrum and rediscover both instances from disk without a runtime database or sidecar.
- Launch each instance with Microsoft authentication and monitor/stop the process.
- Update a pack only after explicit approval; preserve worlds, saves, options, configs and unmanaged files.
- Run the tests in Linux CI and verify Flatpak operation on Bazzite.

## Safety and migration

Do not delete or move existing Theseus data during the transition. The new engine must use a distinct native instance directory until it can import/copy existing user instances safely. Keep the old path available for rollback until native install, discovery and launch have passed end-to-end tests.

## Native Microsoft authentication extraction (required)

Microsoft authentication must become a first-class subsystem owned by the Minecraft module. Theseus must not remain the authenticator or the long-term account/token store.

The module already contains a dormant native Microsoft device-code implementation in `auth.rs`: Microsoft OAuth device flow, Xbox Live/XSTS exchange, Minecraft Services authentication, Java entitlement/profile checks, refresh-token rotation in the OS credential store, launch-session generation, logout, and secure pending-login state. The current RPC dispatch does not use that implementation: it calls `theseus_status`, `theseus_begin_login`, `theseus_complete_login`, `theseus_logout`, and `theseus_launch_session`, which proxy to the Theseus runtime. It also calls `clear_legacy_microsoft_auth`, which deletes the old module-owned Microsoft refresh token and profile. This deletion must be removed as part of extraction; it must never run during account status checks.

Extraction requirements:

- Make the module-owned `auth.rs` implementation authoritative for `minecraft.account.status`, `begin_login`, `complete_login`, `logout`, and `launch_session`. Preserve the existing RPC names, response fields, UI flow, permissions, Microsoft client ID, secure OS keyring use, device-code polling semantics, Xbox/XSTS exchange, entitlement validation, and refresh-token rotation.
- The native launch manager must request a short-lived launch session from this module API and pass its access token, username and UUID to the normal Minecraft launch arguments. The refresh token must never leave the module or be written to instance metadata, logs, or the host protocol.
- Keep CurseForge credentials isolated from Microsoft credentials. Preserve the current keyring service/account identifiers or perform a deliberate, tested migration; deleting Microsoft credentials during status checks is prohibited.
- Existing Theseus account state must remain untouched during development and rollback. Before removing the Theseus runtime, provide an explicit one-time account migration path if its stored refresh credential can be exported safely. If it cannot, disclose that a one-time Microsoft sign-in will be required; do not silently discard the old account or claim seamless migration.
- The account subsystem must be usable without starting Theseus. Native instance install, discovery, mod management and updates must not require sign-in; only online-authenticated game launch should request a launch session.
- Regression tests must cover signed-in status, QR/device-code login, polling/slow-down/expiry/decline, Xbox/XSTS errors, Java entitlement and profile validation, refresh-token rotation, logout, restart persistence, and launch-session secrecy.
- Remove the Theseus auth RPC routes and permissions only after all callers have been moved to the module-owned API and the native auth tests pass. Keep instance lifecycle migration separate from this authentication extraction so failures can be isolated and rolled back.

The native installer, instance scanner, mod manager and update manager must remain independent of Microsoft credentials. They must not clear, rewrite or require authentication state. Only the final launch boundary should request the existing launch session.


## Native launch pipeline (implementation stage)

The native launch manager is implemented in `src/launch.rs` and is exposed through the native instance RPCs. It resolves inherited Minecraft version JSON, merges loader libraries and JVM/game arguments, applies OS/architecture/feature rules, builds the classpath, extracts the platform-native libraries, obtains a short-lived Microsoft launch session inside the module, and starts the game process directly from the instance game directory. Process status and stop are also module-owned. The access token is kept out of RPC responses, logs and instance metadata.

The implementation still needs provider and loader compatibility validation on real Modrinth/CurseForge packs, asset-index edge-case handling, JVM feature/rule parity against Prism, and Bazzite Flatpak end-to-end testing. Theseus routes and packaging remain in the repository pending that validation.


## Current implementation status (27 December 2026)

Implemented in the native branch:

- Native instance discovery, inspect, rename, duplicate and delete with filesystem/path validation.
- Native Modrinth and CurseForge modpack installation through the shared Rust installer, plus native vanilla instance installation.
- Native launch metadata resolution, JVM/game argument generation, classpath construction, platform-native library extraction, Java resolution, direct process launch, status and stop.
- Module-owned Microsoft account status, login/logout and short-lived launch-session calls.
- Native content inventory, enable/disable and remove for mods, resource packs and shader packs.
- Modrinth and CurseForge mod search for a selected modded instance, compatible version selection, required dependency expansion, provider-hash/SHA-256 verification, staged publication and a per-instance managed-content registry.

Still outstanding:

- Local MRPack and CurseForge archive import directly into a native instance.
- Native pack-update preview and approval, individual managed-mod updates, pin controls and asset/download cache reuse for provider mods.
- Full Mojang asset-index and loader-launch compatibility testing, especially Forge/NeoForge edge cases and Java runtime selection.
- Process monitoring across module/launcher restarts and robust crash recovery.
- Migration of Ferrum Core Library/Modpacks flows and removal of the Theseus sidecar, bridge, runtime build, RPC routes, permissions and legacy UI.
- Passing Linux CI on the final combined implementation, Windows build validation and real Modrinth/CurseForge install-and-launch tests on Bazzite Flatpak.

Do not release or merge while the PR is still marked draft or while any of those acceptance gates remain unverified.


## Native update and content-management status (27 December 2026)

The native branch now includes:

- Modrinth and CurseForge compatible mod search, exact-version installation and required-dependency resolution through FME.
- A per-instance managed-content registry for installed provider mods, including verified hashes, provider/project/version identity and persistent update pins.
- Read-only individual-mod update checks and a separate explicit apply action. Pinned entries are excluded. Apply revalidates the chosen provider version and the installed file hash before changing anything.
- Reuse of previously installed provider artifacts only after size and published provider hashes (plus SHA-256) verify. Invalid cache candidates fall back to a fresh download.
- Local MRPack and CurseForge ZIP import paths through the native installer.
- Read-only modpack update previews and explicit apply for Modrinth/CurseForge instances.
- A transactional FME lockfile reconciliation test covering successful managed-file replacement/removal while preserving user options, and rollback when a candidate conflicts with an unmanaged file.

Modpack update limits are deliberate:

- The existing and candidate instance must retain the same Minecraft version, loader and loader profile. Runtime migrations are rejected without changing the existing instance.
- Only files recorded by the FME lockfile are reconciled. Worlds, options, user configuration and other unmanaged files remain untouched; pack override/config changes are not currently applied during an in-place update.
- Existing and candidate FME manifests/lockfiles and all locked files must validate before publication.

## Verification status

GitHub Actions run [#130](https://github.com/waddon1/Official-Ferrum-Modules/actions/runs/52106042077) completed successfully for the Minecraft module/FME job: all tests passed, every Minecraft module binary built, and the artifact was staged and uploaded. This is CI build/test verification only; it is not a substitute for Modrinth and CurseForge install, launch and update testing on Bazzite.

Still outstanding before release:

- End-to-end Modrinth and CurseForge install/launch/update testing on Bazzite Flatpak.
- Runtime migration when Minecraft or the loader profile changes.
- Full pack override reconciliation with safe managed/unmanaged file tracking.
- Ferrum Core Library/Modpacks UI integration with the native instance/update RPCs.
- Native Java/runtime settings parity and process recovery across module/launcher restarts.
- Complete removal of Theseus runtime packaging, bridge, routes, permissions and legacy UI after parity acceptance tests pass.

Keep this pull request in draft. Do not merge or bump the module version until those release gates are met.
