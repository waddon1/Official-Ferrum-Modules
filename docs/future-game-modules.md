# Future Game Module Roadmap

This document records candidate game modules for Ferrum beyond the modules currently in active development. These are planning targets, not commitments to a release date or a fixed feature set.

## Current priority

**Mass Effect Legendary Edition remains the active module.** Work on the titles below must not divert effort from the current Mass Effect milestone unless that priority is explicitly changed.

Minecraft is planned to move into this repository only after its implementation in Ferrum Launcher is complete and validated.

## Red Dead Redemption 2

**Status:** Planned future module  
**Primary focus:** enRAGE and gameplay/world modification  
**Platform consideration:** Linux, including Steam/Proton and Bazzite, should be considered from the architecture stage.

### Intended scope

- **enRAGE first:** make installation, dependency handling, verification, updating and removal of enRAGE a primary use case.
- **Trainers:** support trainer-style mods, with Rampage Trainer as an initial candidate.
- **Scripting and plugin foundations:** manage ScriptHookRDR2 and the dependencies required by supported ASI and DLL-based mods.
- **Other gameplay mods:** provide a general route for installing and managing compatible RDR2 mods, rather than hard-coding the module around only one mod.
- **Potential co-op support:** investigate support for the RDR2 co-op multiplayer mod. This is exploratory and is not a confirmed initial-release requirement.

### Technical areas to investigate

- Game installation and the correct Steam/Proton prefix, including non-default Steam libraries and Flatpak Steam.
- Wine/Proton compatibility for installers, DLLs, script runtimes and mod loaders.
- Mod-specific dependencies, supported game versions and compatibility conflicts.
- Safe installation, backup, verification, rollback and clean removal.
- Conflicts between ASI plugins, trainers and other files installed into the game directory.

The module should distinguish between a mod being installed and being confirmed functional under Proton. Compatibility claims must be based on testing, not merely on successful file placement.

## Fallout: New Vegas

**Status:** Candidate future module  
**Platform consideration:** Linux/Proton compatibility should be evaluated; Windows support can be considered as the wider Ferrum platform roadmap develops.

### Potential scope

- Detect and adopt existing Fallout: New Vegas installations and existing mod setups.
- Import manually downloaded mod archives and support browser-based download workflows.
- Support common archive and installer formats used by the New Vegas modding ecosystem, subject to safe and reliable handling.
- Manage mod installation, removal, profiles and file conflicts.
- Investigate load-order management and plugin metadata.
- Support relevant script extender and foundational dependencies, including NVSE and commonly used extensions, where compatibility and licensing permit.
- Provide verification, repair and user-approved updates.

### Technical areas to investigate

- Differences between Steam and other supported game distributions.
- Existing mod-manager installations and whether their metadata can be safely adopted.
- Plugin/load-order formats, archive layouts, FOMOD-style installers and scripted installers.
- The interaction between game version, script extender version and dependent mods.
- Proton-specific paths, case sensitivity, symlinks and executable launching.

The exact supported tools, installers and dependency set should be selected after a technical survey. Do not promise compatibility with every New Vegas mod or installer.

## Shared design principles

Future game modules should reuse Ferrum's shared infrastructure wherever possible rather than implementing separate provider and account systems.

- Keep game-specific compatibility rules, dependency graphs, installation destinations and conflict semantics inside the relevant game module.
- Reuse shared provider integrations and archive-management primitives from Ferrum Core/FME where supported.
- Keep manual browser downloads and local archive import available independently of optional provider-account integrations.
- Inspect archives and validate paths before writing files; prevent path traversal and unsafe symlink handling.
- Stage changes, verify expected outputs and provide rollback where practical.
- Never modify, replace, update or remove an existing game or mod installation without clear user approval.
- Make update proposals visible before applying them; preserve pinned versions and reproducible mod state.
- Report the difference between detected, installed, verified and runtime-tested compatibility.
- Treat Linux/Proton as a first-class engineering concern for these candidates, while documenting platform limitations honestly.

## Suggested order

1. Complete and validate the Mass Effect module's current Linux-first milestones.
2. Complete the planned Minecraft migration after its current implementation is validated.
3. Reassess candidate module priorities and perform technical discovery for RDR2 and Fallout: New Vegas.
4. Select the next module based on feasibility, user demand, dependency availability and testability.

This roadmap is intentionally revisable. Individual features, supported mod loaders and release scope require further investigation before implementation.
