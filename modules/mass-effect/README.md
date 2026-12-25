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

This implementation establishes the module process boundary, read-only installation discovery and inspection, and a Nexus update-chain planner that lists the required manual incremental downloads in order. It now inspects and imports manually downloaded full LMP 7z/ZIP packages (not incremental update archives) into Ferrum's private module library. It does not yet build the standalone LMP game installation or install the imported package into that target. Nexus API integration is not required for this manual-download workflow.

Planned delivery order:

1. Detect and adopt existing Linux Steam/Proton installations without changing their files.
2. Import and inspect manually downloaded LMP archives, identifying the LMP ModDesc and its installer manifests.
3. Port the Project Milan base-installer plan: validate the LE3 source/backup, resolve required source files, apply MilanDelta patches, convert package licensee versions, apply the upstream slash manifest, and build a separate LMP target.
4. Verify, register, launch and manage LMP installations.
5. Complete Nexus update-chain integration and validate real LMP archive formats before automating any archive application.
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

## Automatic Nexus update downloads

The LMP Updates screen can request Nexus v3 signed CDN links for every step in the detected update chain and stage the archives in chain order. The user supplies their own Nexus API key in a masked field. The Mass Effect module does not save the key; it is passed only with the selected download action. The downloaded archives are written to a private per-installation staging directory under `$XDG_DATA_HOME/ferrum/mass-effect/lmp-updates` (or `~/.local/share/ferrum/mass-effect/lmp-updates`), with restrictive directory/file permissions on Linux. Existing staged files are reused only when their recorded size matches the catalogue.

The downloader validates the Nexus response, accepts only HTTPS CDN links, checks the expected archive size when Nexus provides one, calculates a local SHA-256 digest, and leaves completed downloads staged if a later step fails. It does not extract or apply any archive. Automatic application remains blocked until the real incremental archive format and the correct per-step installer behavior have been verified against real LMP files.

Direct API download links are available to Nexus Premium users and files with direct download enabled. Free-account downloads require the short-lived `key` and `expires` values generated by the website's per-file **Download with Manager** flow. Ferrum does not yet capture or submit those NXM tokens; a free-account download currently reports this limitation rather than attempting an unauthorised or guessed download. The API key is a user-provided personal credential, not a shared repository secret.

## Independent MilanHost updater

MilanHost is a required component of a fresh LMP installation and must also have an updater that can operate independently of LMP updates. The fresh-install pipeline stages the official, SHA-256-verified MilanHost ASI and its required ASI-loading dependencies. That initial installation does not constitute an updater.

A dedicated MilanHost updater is required alongside the Nexus-based LMP update-chain planner:

- Discover and check official MilanHost releases independently of LMP update checks.
- Track the installed MilanHost version separately from the installed LMP version.
- Download and SHA-256 verify the correct official release asset before staging it.
- Update or roll back the MilanHost ASI without reinstalling, modifying, or changing the version of LMP.
- An LMP update is allowed to update or replace the installed MilanHost version as part of the LMP update. This is intentional and must not be treated as a conflict with MilanHost's independent updater.
- Keep separate update status, release information, and user-triggered update actions in the LMP management interface.

The initial LMP installation installs the required MilanHost version. After installation, users must be able to update MilanHost separately without updating or modifying LMP. LMP updates may also update or overwrite MilanHost as part of the LMP update process; the independent updater exists so MilanHost can receive updates between LMP releases, not to prevent LMP updates from replacing it.

The independent MilanHost updater is implemented: it checks the official latest release, detects the installed `LMPMilanHost-v*.asi` version, verifies the downloaded asset with SHA-256, and replaces only Ferrum-managed MilanHost ASI files. It is exposed through separate check and apply protocol methods and does not modify unrelated ASI plugins. LMP updates remain free to replace MilanHost as part of their own update.

## Independent Milan Launcher updater

The Project Milan Launcher integration is managed independently from the LMP game and MilanHost. Ferrum checks the official ME3Tweaks LExASIs stable release metadata, compares the installed version and SHA-256, and also checks the managed Bink proxy/original DLLs and required VC145 runtime files. Apply stages all downloads, validates the published asset digests, snapshots every affected target, and restores the original managed files if publication fails. Only Ferrum-managed `LELMilanLauncher-v*.asi` files are replaced; unrelated launcher ASI plugins are preserved. The UI supports automatic discovery of the sibling `Launcher` directory from a unique detected LMP install and an explicit folder-picker fallback.

## Nexus LMP incremental update chains

The Nexus file-chain view and the classic updater are separate paths. The classic updater requires the original ME3Tweaks update code; the Nexus file-chain view does not. It reads the locally installed LMP release version and retrieves Ferrum's credential-free Nexus update-chain catalogue from the official module repository.

The catalogue is generated by `.github/workflows/sync-lmp-nexus-update-chain.yml`:

- Runs daily and can be triggered manually.
- Uses the Nexus Mods API v3 to discover all file groups and their versions.
- Records Nexus file-group identity and numeric version position, rather than guessing order from filenames or upload dates.
- Preserves the confirmed initial file sequence `14807 -> 14988`.
- Opens a pull request when new versions or chain metadata are discovered.
- Requires the repository Actions secret `NEXUS_API_KEY`; the key is used only in GitHub Actions and is never shipped in Ferrum.
- Validates the confirmed seed files and refuses to publish incomplete or contradictory metadata.

Nexus currently marks the v3 file-chain endpoints experimental. The synchroniser therefore validates the response shape and fails closed. The module matches the installed release version against the confirmed chain and returns the remaining Nexus file-page links in order. Downloaded Nexus packages remain staged; they are not interpreted as update deltas or automatically applied.

**Important:** Nexus chain order identifies the intended file sequence; it does not prove that every archive is a binary delta or that it can be applied by generic extraction. Archive-format inspection and a tested per-step installer are required before Ferrum can automate archive application. Until then, users download and install the listed files in order.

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
