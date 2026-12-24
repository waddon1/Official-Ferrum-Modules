# Mass Effect Legendary Edition module

The Mass Effect module is a Linux-only, independently versioned Rust process module for Ferrum. Its manifest follows Ferrum Core's module schema and its process handshake, request envelopes, responses and declarative UI contribution follow Core protocol 1.0.

## Shared Aurora UI

The module contributes its Installations, Install LMP, LMP Updates and MilanHost Updates screens through Core's schema-v1 declarative UI renderer. Each workflow uses a shared Aurora group surface. The Installations screen further separates Mass Effect game discovery/inspection from LMP discovery/inspection into distinct nested groups, so users can distinguish the two installation roots while retaining the same read-only discovery and inspection actions. Existing RPC method names and input IDs are unchanged. The LMP Updates screen also separates automatic Steam-discovered update actions from the manual installation fallback, keeping the manual path picker and its inspect/check/apply actions together. Existing action IDs, RPC parameters and explicit update approval are preserved. Each automatic and manual action now has an adjacent result panel so inspection, update-check and apply responses stay with the workflow that produced them. MilanHost Updates follows the same layout, with separate automatic and manual update sections and result panels for each check and apply action.

## Linux installation discovery

The first installation workflow targets Steam on Linux, including native Steam and Flatpak Steam:

- Checks common native Steam roots, XDG data locations and the Flatpak Steam data directory.
- Reads each Steam root's `steamapps/libraryfolders.vdf` to discover additional libraries.
- Identifies the Steam Legendary Edition app using Steam App ID `1328670`.
- Locates the game directory and its corresponding Proton prefix under `steamapps/compatdata/1328670/pfx`.
- Performs read-only structural inspection of the Mass Effect 3 Legendary Edition files.

Discovery does not modify game files, Steam metadata or Proton prefixes. A structurally recognised base game installation is not proof that LMP is installed. The `mass_effect.lmp.discover` method automatically checks each discovered Steam game directory and conventional LMP subdirectories for the 64-bit Mass Effect 3 executable and an installed custom DLC whose ModDesc identifies it as Legendary Edition Multiplayer or Project Milan. Automatic detection is the primary path. The UI also retains an optional manual LMP folder picker as a fallback if discovery misses an installation; selecting a folder invokes the same read-only `mass_effect.lmp.inspect` validation. It reads the release version from the LMP DLC ModDesc or ME3Tweaks deployment metadata (`_metacmm.txt`, including the deployed LMP layout); it never mistakes the base game's executable version for the LMP release version. If the files identify LMP but no supported version marker is present, it reports `recognized_version_unknown`. The module currently reports the presence of the Proton prefix but does not inspect or change its contents.

Windows support is out of scope until explicitly planned.

## Initial scope

This implementation establishes the module process boundary, read-only installation discovery and inspection, and an updater prototype that is being replaced with a Rust-compatible implementation of the ME3Tweaks incremental updater. It now inspects and imports manually downloaded full LMP 7z/ZIP packages (not incremental update archives) into Ferrum's private module library. It does not yet build the standalone LMP game installation or install the imported package into that target. Nexus API integration is not required for this manual-download workflow.

Planned delivery order:

1. Detect and adopt existing Linux Steam/Proton installations without changing their files.
2. Import and inspect manually downloaded LMP archives, identifying the LMP ModDesc and its installer manifests.
3. Port the Project Milan base-installer plan: validate the LE3 source/backup, resolve required source files, apply MilanDelta patches, convert package licensee versions, apply the upstream slash manifest, and build a separate LMP target.
4. Verify, register, launch and manage LMP installations.
5. Complete the ME3Tweaks incremental updater compatibility work, including real LMP fixtures and live service validation.
6. Add Nexus integration through Ferrum Core's shared provider service when public-app access is approved.

Manual downloads and local archive imports are intended to work independently of Nexus account/API access.

The fresh-install port requirements are tracked in [the Project Milan installer compatibility specification](../../docs/mass-effect-project-milan-installer-compatibility.md). This is a separate base-game build workflow, not a normal archive extraction.

## Project Milan fresh-install foundation

The module now contains a staged fresh-install execution pipeline for the upstream Project Milan sequence: resolved LE3 CopyManifest sources, MilanDelta, licensee conversion, slash operations, ModInstaller output callbacks, final-state verification and transactional publication. The LEC bridge also exposes the pinned upstream AutoTOC implementation for a staged LMP target through Wine/Proton.

Native runtime dependencies are fetched at install time from the official ME3Tweaks GitHub sources/releases, pinned to exact revisions and SHA-256 verified. Ferrum does not bundle or redistribute the Bink proxy, MilanHost ASI, or VC145 runtime archive in its module package.

This is not yet a user-accessible fresh installer. The module protocol does not currently expose the execution pipeline, and the pipeline now stages the hash-verified official Bink ASI loader, MilanHost v25.0 ASI, and VC145 runtime; writes the exact ME3Tweaks VDB2 target database; and detects linker-patch merge requirements. Managed-reinstall GamerSettings preservation, the linker-patch merge executor (if needed by a supported package), module protocol/UI wiring, and real-archive/LEC validation remain outstanding. Non-empty target directories are refused; managed reinstall is not yet supported.

## Automated Nexus LMP update-chain discovery

Ferrum's LMP update catalogue is synchronised from the Nexus Mods API v3. The scheduled GitHub Actions workflow discovers the LMP mod's file groups, reads every version in each group, and records Nexus's native `mod_file_id` and numeric `position` metadata. It preserves the confirmed starting file sequence `14807 -> 14988` and refuses to publish a catalogue if either seed disappears or Nexus reports a contradictory order within a shared chain.

The workflow runs daily and can also be started manually. It requires a repository Actions secret named `NEXUS_API_KEY`, containing a personal Nexus Mods API key with read access. Add it under the repository's Settings -> Secrets and variables -> Actions. The key is used only by the workflow and is never written to the catalogue or shipped in the Ferrum module.

The Nexus v3 update-chain endpoints are currently marked experimental. The synchroniser validates required fields and stops on incomplete responses rather than replacing a valid catalogue with partial data. It opens a pull request when the catalogue changes. The catalogue contains metadata and Nexus file-page links only; it does not download archives or infer that a file is a binary delta. Ferrum must still validate archive format and installation compatibility before applying an update.

## Independent MilanHost updater

MilanHost is a required component of a fresh LMP installation and must also have an updater that can operate independently of LMP updates. The fresh-install pipeline stages the official, SHA-256-verified MilanHost ASI and its required ASI-loading dependencies. That initial installation does not constitute an updater.

A dedicated MilanHost updater is required alongside the ME3Tweaks-compatible LMP updater:

- Discover and check official MilanHost releases independently of LMP update checks.
- Track the installed MilanHost version separately from the installed LMP version.
- Download and SHA-256 verify the correct official release asset before staging it.
- Update or roll back the MilanHost ASI without reinstalling, modifying, or changing the version of LMP.
- An LMP update is allowed to update or replace the installed MilanHost version as part of the LMP update. This is intentional and must not be treated as a conflict with MilanHost's independent updater.
- Keep separate update status, release information, and user-triggered update actions in the LMP management interface.

The initial LMP installation installs the required MilanHost version. After installation, users must be able to update MilanHost separately without updating or modifying LMP. LMP updates may also update or overwrite MilanHost as part of the LMP update process; the independent updater exists so MilanHost can receive updates between LMP releases, not to prevent LMP updates from replacing it.

The independent MilanHost updater is implemented: it checks the official latest release, detects the installed `LMPMilanHost-v*.asi` version, verifies the downloaded asset with SHA-256, and replaces only Ferrum-managed MilanHost ASI files. It is exposed through separate check and apply protocol methods and does not modify unrelated ASI plugins. LMP updates remain free to replace MilanHost as part of their own update.

## ME3Tweaks incremental updater

The Mass Effect module now contains a Rust implementation of the ME3Tweaks classic updater-service workflow:

- POSTs the classic update code to `https://me3tweaks.com/mods/updatecheck` and parses the upstream XML response.
- Reads the classic `ModDesc.ini` version and update code (or accepts explicit values), then inventories files in the selected managed mod root and compares their MD5 hashes with the server manifest.
- Reuses matching local file content for moves, renames and duplicate files before downloading.
- Calculates the actual incremental download size from the manifest's compressed payload sizes.
- Downloads only required `.lzma` payloads, with a maximum of four concurrent transfers.
- Verifies compressed payload size and MD5, decompresses the upstream LZMA stream, then verifies uncompressed size and MD5.
- Preserves upstream timestamps, blacklisted-file handling and removal of files absent from the server manifest.
- Stages downloads and local clones before applying them. Approval is bound to a SHA-256 fingerprint of the exact reviewed manifest and complete local file inventory; upstream file and payload hashes remain MD5. Update application and obsolete-file removal require explicit user approval.

The exact compatibility target and upstream source files are documented in [the updater compatibility specification](../../docs/mass-effect-me3tweaks-updater-compatibility.md). The check response returns the reviewed XML manifest and a plan fingerprint; the apply request must submit both unchanged, along with explicit approval.

This implementation has passing fixture tests and a successful release build at the last verified commit, but it is not yet verified against a live LMP update code or a real LMP ModDesc/payload fixture. Complex alternate, texture and headmorph reference layouts remain to be validated. Live per-file progress and cancellation notifications also still need integration with Ferrum Core's module protocol. It must pass fixture-based compatibility tests and a successful build before being considered production-ready. The upstream update-check service and storage endpoints must also remain available for this workflow to function.

## Build and test

From the repository root:

```sh
cargo test --manifest-path modules/mass-effect/Cargo.toml --all-targets
cargo build --release --manifest-path modules/mass-effect/Cargo.toml --bin ferrum-mass-effect-module
```

The Mass Effect module CI workflow builds the Linux x86_64 binary and uploads a package artifact containing `module.json` and `bin/ferrum-mass-effect-module`. The separate manual publish workflow creates an immutable GitHub Release, generates SHA-256 release metadata, and adds the published version to the official module catalogue. Core will list the source and CI build before a release exists; installable versions appear after the publish workflow succeeds.

## Safety guarantees

- Steam discovery and existing-install inspection are read-only.
- Discovery and inspection do not modify game, Steam or Proton files.
- Update writes must remain behind explicit user approval and safe, installation-root-confined path validation. The current updater prototype is not production-ready or ME3Tweaks-compatible.
- Selected installation roots are canonicalised before inspection; symlinked files are not accepted as game executables or required directories.
- Archive inspection rejects absolute paths, traversal components, drive-prefixed names and duplicate case-insensitive paths; ZIP symbolic-link entries are rejected. Archive contents are not extracted into the game.
- Upstream-compatible updater fields use MD5 exactly where ME3Tweaks requires it; SHA-256 may be supplementary but must not replace upstream hashes.
- Updater writes require explicit approval and retain path traversal protection, symlink checks, staging and rollback.

## Protocol

Module ID: `io.github.waddon1.mass-effect`

Protocol: `1.0`

Implemented methods:

- Core startup handshake (module identity, version and protocol negotiation)
- mass_effect.lmp.package.inspect (read-only 7z/ZIP signature, entry and ModDesc inspection)
- mass_effect.lmp.package.import (content-addressed archive import into Ferrum module data)
- mass_effect.lmp.package.list (list previously imported package archives)
- `module.ui.describe`
- `mass_effect.install.discover_steam`
- `mass_effect.install.inspect_existing`
- `mass_effect.lmp.discover`
- `mass_effect.lmp.inspect`
- `mass_effect.update.check`
- `mass_effect.update.apply`
