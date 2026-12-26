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
2. Route Modrinth and CurseForge modpack installation through the existing native installer functions.
3. Replace Theseus Library operations with native instance list/inspect/rename/delete/duplicate/settings operations.
4. Complete native Minecraft launch and process monitoring.
5. Port mod enable/disable/remove and approved modpack updates to the native instance format.
6. Remove Theseus runtime packaging, bridge, RPCs, permissions, UI references and migration code only after native parity tests pass.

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

## Protected Microsoft authentication boundary

Microsoft authentication is a release-critical, protected subsystem. The native-engine migration must not rewrite, reset, migrate, or replace it as part of installer or instance-manager work.

The current active RPC path in `main.rs` delegates account status, device-code login, logout and launch-session retrieval to the Theseus-backed functions in `auth.rs` (`theseus_status`, `theseus_begin_login`, `theseus_complete_login`, `theseus_logout`, and `theseus_launch_session`). Those functions use the Theseus account store through `theseus_bridge`. The older module-local OAuth/keyring implementation in the same file is explicitly treated as legacy and is cleared by `clear_legacy_microsoft_auth`; it is not safe to assume that the old `session_token()` path represents the account currently signed in through the UI.

Migration rules:

- Do not edit `auth.rs`, the Microsoft account RPC routes, the account UI, keyring identifiers, token refresh behaviour, or Theseus account storage while implementing installation/instance management.
- Native launch must initially call the existing `minecraft.account.launch_session` flow and consume its short-lived session response. It must not ask the user to sign in again or introduce a second account store.
- Keep the Theseus authentication/account component available as a compatibility service while replacing the game lifecycle. Removing the full Theseus runtime is blocked until an independently tested authentication adapter can read or safely migrate the currently active account without losing sign-in state.
- Add regression checks that the account UI RPC names and permissions remain unchanged, and test: already-signed-in status, launch-session retrieval, device-code login, logout, and restart persistence.
- Any future authentication migration must be a separate, reviewable change with an explicit rollback path and user-visible proof that existing signed-in accounts remain signed in.

The native installer, instance scanner, mod manager and update manager must remain independent of Microsoft credentials. They must not clear, rewrite or require authentication state. Only the final launch boundary should request the existing launch session.
