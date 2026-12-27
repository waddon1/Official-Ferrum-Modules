# Minecraft runtime architecture

> Historical note: this document supersedes the former external-runtime migration plan. The chosen architecture is Ferrum's native Rust Minecraft engine; no Theseus process, sidecar, bridge or runtime package is part of the design.

The authoritative implementation status and release gates are maintained in [NATIVE_ENGINE_REWORK.md](../../modules/minecraft/NATIVE_ENGINE_REWORK.md).

## Architecture decision

The Minecraft module owns the complete client-instance lifecycle in its existing Rust process. It does not launch or communicate with another launcher backend. Modrinth and CurseForge are provider adapters feeding the same native engine. Prism Launcher is a behavioural reference only and is not a dependency.

## Runtime responsibilities

- Native instance registry and per-instance settings stored on disk.
- Native Modrinth/CurseForge pack and local archive installation.
- Shared Minecraft version, loader and dependency installation pipeline.
- FME manifests and lockfiles for verified managed provider files.
- Native mod/resource-pack/shader-pack inventory and file operations.
- Explicit individual-mod and modpack update previews and apply actions.
- Java resolution, Microsoft authentication, JVM/game argument generation, process launch/status/stop.
- Shared verified cache with safe reuse of artifacts only after integrity checks.

## Data and update safety

Installed instances and their worlds/options/configuration remain in the user's instance directories. FME lockfiles define the set of pack-managed files eligible for reconciliation. Update operations must not overwrite unmanaged files. If an update would change Minecraft or loader runtime, the in-place operation is rejected until a distinct runtime-migration flow is implemented.

Existing legacy runtime data is not removed automatically by this rework. The native engine uses its own instance registry and does not silently move or delete old instance data or credentials.

## Validation

Release readiness requires successful Linux CI, Windows compilation, and real Modrinth and CurseForge install/launch/update testing on Bazzite Flatpak. Compile/test success alone is not end-to-end validation.
