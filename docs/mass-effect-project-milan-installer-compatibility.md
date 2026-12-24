# Project Milan / Legendary Edition Multiplayer installer compatibility

This document defines the fresh-install port target for Ferrum. The implementation must reproduce the official ME3Tweaks Project Milan base-installer workflow rather than extracting the Nexus archive over the user's existing Steam game.

## Upstream references

Compatibility reference: the `Milan` branch of [ME3Tweaks/ME3TweaksModManager](https://github.com/ME3Tweaks/ME3TweaksModManager/tree/Milan). This branch contains the Project Milan fresh-install implementation. The `ModManager-Next` branch is consulted separately for the incremental updater; it is not a replacement for this installer reference.

- `MassEffectModManagerCore/modmanager/milan/MilanBaseInstaller.cs`
- `MassEffectModManagerCore/modmanager/milan/MilanInstallPlan.cs`
- `MassEffectModManagerCore/modmanager/milan/MilanDeltaManifest.cs`
- `MassEffectModManagerCore/modmanager/milan/slash/MilanSlashManifest.cs`
- `MassEffectModManagerCore/modmanager/milan/slash/MilanSlashApplier.cs`
- `MassEffectModManagerCore/modmanager/milan/slash/MilanFinalState.cs`
- `ME3TweaksCore/Targets/GameTarget.cs` (LMP target validation)
- `ME3TweaksCore/Targets/Bink.cs` (best-effort Bink bypass)
- `ME3TweaksCore/Services/VanillaDatabaseService.cs` (vanilla database format and generation)

Nexus package: [Legendary Edition Multiplayer](https://www.nexusmods.com/masseffectlegendaryedition/mods/2009).

The Nexus page currently distinguishes the full 1.1 package (5.2 GB) from the 1.0.36-to-1.1 delta package (497.4 MB). A fresh install must use the full package; the delta is only for an existing 1.0.36 installation. LMP requires an unmodded LE3 source or an LE3 backup created by ME3Tweaks Mod Manager. It creates a dedicated game installation separate from the normal Legendary Edition installation.

## Required installation semantics

1. Import the original full LMP mod archive into Ferrum's managed package library. Do not modify or delete the user's downloaded source archive.
2. Validate the LMP mod descriptor and its MilanDelta and slash manifests before creating or clearing the destination.
3. Resolve source files from the selected LE3 installation. For every file tracked by the LE3 vanilla database, match the expected vanilla size and MD5. If the selected source file is modified, use the corresponding file from the ME3Tweaks LE3 backup when available. Preserve the upstream special handling for unchecked files and MEM texture markers.
4. Build a deterministic copy plan from the upstream copy manifests and the LMP mod's actual ModDesc installation jobs. Do not replace these manifests with a generic whole-game copy.
5. Apply MilanDelta JPatch deltas to the exact planned files. Verify the decompressed source size and SHA-256 before patching, then verify destination size and SHA-256.
6. Apply the upstream Milan slash manifest. Its ordered signable body contains `milanslash`, `version`, `builds`, `patches`, `deletions`, and `finalfiles`. The upstream field is named `signature`, but ME3Tweaks computes it as SHA-256 over the upstream-compatible JSON serialization of that body. This is an integrity digest, not a cryptographic publisher signature: it detects corruption but cannot authenticate a manifest against an attacker who can rewrite both the body and digest. Preserve the exact build-segment format `[sourceIndex, offset, length]`, package/raw patch modes, and all source/destination size and hash checks.
7. Only after the full preflight succeeds, prepare a new, dedicated destination. Copy planned vanilla LE3 files, apply deltas, and apply the slash plan in the upstream order.
8. Rename the copied `Binaries/Win64/MassEffect3.exe` to `Binaries/Win64/MassEffectMultiplayer.exe`.
9. Install the LMP mod using its ModDesc job mappings and ModInstaller-equivalent semantics. Include its splash file when present. Do not hand-copy an assumed list of DLC files.
10. Finish any post-install slash operations, run AutoTOC, validate the LMP target, install the Bink bypass, verify the manifest-declared final-file state, and write the LMP vanilla database.
11. The optional Project Milan Launcher is a separate mod. If present in the user's imported/managed mod library, ME3Tweaks installs it into the sibling `Game/Launcher` target. It is not assumed to be bundled inside the LMP archive.
12. Register the new LMP target only after verification succeeds.

## Failure and safety behavior

- Never install into or overwrite the user's normal Steam LE3 directory.
- Never clear the selected destination until archive, manifests, source files, vanilla database and the complete plan have passed preflight.
- Require an explicit user confirmation before starting the write phase and show the exact destination.
- Stage all writes and keep a recovery/rollback strategy. If the build fails after destination preparation, remove only the incomplete dedicated LMP target; never delete or roll back source LE3 files.
- Preserve existing LMP user settings when reinstalling where the upstream installer does so.
- Ask the user before omitting unavailable language files; do not silently produce a partial language set.
- Reject absolute paths, traversal, symlinks/reparse points and case-insensitive path collisions in archive entries and manifest paths.
- Treat all upstream hashes and manifest digests as mandatory integrity checks. The MilanDelta/slash `signature` field is an upstream-compatible SHA-256 body digest, not an asymmetric authenticity signature. SHA-256 is used for MilanDelta/slash content; the LE3 vanilla database uses the upstream size/MD5 rules.
- Report the exact failed validation step. Do not register or expose a partially built installation as launchable.

## Ferrum implementation status

- Implemented: manual 7z/ZIP archive selection, inspection, ModDesc discovery, content-addressed import and persistent package listing.
- Implemented: Steam LE3 discovery and LMP-specific installation inspection.
- Implemented in the fresh-install foundation: ordered CopyManifest planning, vanilla MD5T/backup resolution, JPatch, MilanDelta and slash parsing/application, licensee conversion, TLK bridge integration, Project Milan ModInstaller mapping/extraction, transactional staging/publication and final-state verification.
- Implemented since the initial installer foundation: the pinned LEC bridge exposes upstream `TOCCreator` for staged LMP targets; Rust validates the exact LMP executable/DLC identity; Bink proxy, MilanHost v25.0 and VC145 runtime are fetched from official ME3Tweaks sources with SHA-256 verification and safely staged for Proton. Bink is installed before final-state verification; MilanHost/VC145 follow it.
- Implemented: exact VDB2 target database writer/parser from ME3TweaksCore-Next, including upstream MD5-versus-SHA256 selection and final-state exclusions. CI generates MD5 and SHA-256 VDB2 fixtures and validates both with the pinned LEC decompressor.
- Implemented: conservative linker-patch requirement detection using ME3Tweaks `LinkerPatchMerge.NeedsMerged` conditions. Actual linker-patch merging remains unsupported; the installer now fails closed if a package requires it and no merge executor is available.
- Still required before a usable release: wire the prepared transaction into the module protocol/UI; implement linker-patch merging if a supported LMP package actually requires it; add safe managed reinstall and GamerSettings preservation; and validate the actual full LMP archive, LE3 source/backup and end-to-end Proton install.
- Existing non-empty targets are refused rather than overwritten; managed reinstall and settings-preserving replacement remain future work.
- Live validation against the actual Nexus full 1.1 archive is still required before claiming package compatibility.
