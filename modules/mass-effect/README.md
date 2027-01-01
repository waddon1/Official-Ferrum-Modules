# Mass Effect Legendary Edition module

Ferrum's Mass Effect module is a Linux-first Rust process module for managing Mass Effect Legendary Edition (LE) and Legendary Edition Multiplayer (LMP). It targets native and Flatpak Steam on Linux and uses the selected Steam Proton installation for upstream Legendary Explorer Core (LEC) operations.

## Fresh Project Milan installation

The installer expects:

- An installed Mass Effect Legendary Edition game, with the original LE3 game directory selected as the source.
- The official combined Project Milan package archive (`.7z` or `.zip`) containing the LMP game ModDesc, companion `LELAUNCHER` ModDesc, MilanDelta manifest and slash manifest.
- A separate destination for the new LMP game installation. Ferrum does not overwrite the original LE3 installation.

The workflow is deliberately split into **Inspect / Preflight** and **Install**:

1. Import and inspect the combined package. Ferrum identifies both mod descriptors and the Project Milan manifests; incomplete packages are not accepted by the one-step installer.
2. Select the original LE3 game directory and a separate LMP destination.
3. Run read-only preflight. It validates the package and manifests, required source files and backup resolution, Steam/Proton selection, and the sibling Legendary Edition Launcher target. The Launcher target must contain the six expected upstream files, including `MassEffectLauncher.exe` and the required `Content` assets.
4. Explicitly execute the install. Ferrum stages and builds the LMP target using the pinned LEC bridge: source resolution, MilanDelta, package licensee conversion, slash operations, ModInstaller output, linker-patch merge where required, final-state checks and AutoTOC.
5. Ferrum installs the companion Project Milan Launcher mod into the separate `Launcher/Content` tree, then installs the latest verified official MilanHost ASI and Milan Launcher ASI support, Bink proxy/original DLLs and VC145 runtime.
6. Ferrum records the imported combined package and source Mod Manager library copy as managed update inputs.

The LMP game build is transactional. The separate Launcher directory is managed with its own backups and rollback, but the LMP and Launcher roots are **not one cross-directory transaction**. If the Launcher stage fails after the LMP game has committed, Ferrum reports an explicit launcher warning instead of claiming the complete installation succeeded. Actual game launch and multiplayer-session verification on Bazzite remains an end-to-end test requirement.

Native dependencies are fetched from official ME3Tweaks releases/sources and verified against published hashes. Ferrum does not bundle or redistribute the MilanHost, Milan Launcher, Bink or VC145 binaries.

## LMP updates

Ferrum exposes three distinct update routes. They must not be confused with one another.

### Official ME3Tweaks LMP Delta v2

The primary Ferrum update route checks the official ME3Tweaks LMP update manifest and looks for a direct stable, non-playtest Delta from the installed version to the latest stable version.

- Downloads multipart archives from HTTPS mirrors and verifies each part's declared size and SHA-256, then verifies the joined archive.
- Extracts the official 7z container and validates the `.lmpmanifest`, `.lmpdelta`, LMPD header, manifest binding, bundle size and payload hashes.
- Implements the format-v2 `write`, `copy`, `rawdelta`, `pkgdelta` and `tfcbuild` operations.
- Verifies source inventory hashes before applying operations and checks every final file against the declared final inventory.
- Uses the pinned LEC codec for package decompression/recompression and the module JPatch implementation for binary patches.
- Builds an isolated updated source library, repacks the combined Project Milan package while preserving the companion Launcher mod and other package entries, then runs the normal installer into a new LMP staging directory.
- Refreshes MilanHost and Milan Launcher support as part of the LMP update, verifies the rebuilt installation, swaps it into place and retains the previous game directory as a rollback backup.

The original source library is not modified in place. Delta updates are blocked if the installed game version and Ferrum-managed source-library version do not match. Existing installations that were not installed by Ferrum do not have the immutable source-package binding required for this route; use the full-package route once to establish Ferrum-managed tracking.

### Full-package replacement

If no direct stable Delta exists, or the installation has no Ferrum source-package metadata, use the full-package fallback. Select the latest complete combined Project Milan archive, the original LE3 source directory and the existing LMP target. Ferrum preflights the archive and rebuilds into a sibling staging directory. It verifies the new installation before swapping it into place and retains the old game directory as a rollback backup. A `.lmpdelta` file is not a full package and must not be passed to this route.

### ME3Tweaks classic updater

A separate compatibility path implements the classic ME3Tweaks XML incremental updater. It requires the numeric classic update code from the installed ModDesc or the original source ModDesc for older installations. It checks the manifest, presents the file plan, then applies only after a separate user action. The short-lived pending plan is bound to the installation and revalidated before writes. This classic updater is not a substitute for the newer LMP Delta v2 format.

## MilanHost updates

MilanHost has its own independent check/apply workflow. It checks the official stable release metadata, compares the installed managed `LMPMilanHost-v*.asi` version, verifies the downloaded release asset using SHA-256, and replaces only Ferrum-managed MilanHost ASI files. Unrelated ASI plugins are preserved. Updating MilanHost independently does not reinstall or change the LMP game version. An LMP full-package or Delta update may also refresh MilanHost to the version required by that LMP release.

## Milan Launcher updates

The Project Milan Launcher integration is updated independently from both LMP and MilanHost. Its check/apply workflow verifies the official LExASIs release metadata and installed ASI hash, plus the managed Bink proxy/original DLLs and VC145 runtime. Apply stages and verifies the assets, snapshots affected files and restores the prior managed files if publication fails. Only Ferrum-managed `LELMilanLauncher-v*.asi` files are replaced; unrelated Launcher ASI plugins are preserved. The UI discovers the sibling `Launcher` directory from a unique LMP installation or provides a manual folder-picker fallback.

## Nexus file-chain reference

The LMP Updates screen has a user-triggered **Fetch Nexus LMP metadata** action. It routes through Ferrum Core using the exact `mass_effect.nexus.lmp_files` RPC, whose manifest declaration requires both `network_access` and `use_stored_credentials`. The host re-checks the installed module version's user-approved grants, accepts only the fixed Mass Effect Legendary Edition LMP mod request, makes the Nexus API call in Core, and returns a whitelisted projection of file and author-declared update metadata. The API key and any download URL remain in Core; the module receives no credential or CDN link. The metadata request itself is read-only. A separate explicit row action can download a selected ZIP/7z archive through Core into the module's managed data directory; it does not install or apply the archive.

Ferrum now uses the user's connected Nexus account to retrieve the live LMP file list and author-declared file-update relationships when checking an installed version. Core follows only the explicit `old_file_id -> new_file_id` graph, and refuses to guess when there are ambiguous branches, missing file entries, cycles or archived/deleted targets. Each resulting file is shown as an ordered download action; this does not infer binary-patch semantics. A separate credential-free catalogue scaffold and maintainer-only synchronisation script remain for reference, but scheduled GitHub Actions scraping has been removed and the script refuses to run unless the maintainer sets `NEXUS_CATALOGUE_REHOSTING_APPROVED=true` after written Nexus permission to republish that metadata. The developer's personal API key is supplied through a local hidden environment variable and is not stored in GitHub Actions or the repository. The maintainer must also supply the actual core launcher version through `FERRUM_NEXUS_APPLICATION_VERSION`. API requests identify Ferrum consistently, are paced, are size-limited and do not automatically retry rate-limit responses. The catalogue preserves the confirmed initial sequence `14807 -> 14988`.

This Nexus view is a **manual recovery/reference path**, not the official ME3Tweaks LMP Delta v2 updater. The live update plan follows only Nexus's author-declared file relationships and explicitly does not assume that a ZIP/7z archive is a binary delta. Archives are downloaded only after a user action and are not automatically extracted, applied or installed by this Nexus path. Free-account downloads may require the short-lived `key` and `expires` values from the website's Download with Manager flow; Ferrum does not fabricate those tokens. Until Nexus grants written permission for metadata republication, leave the synchronisation script unused and rely on the manually confirmed file references.


## ME3Tweaks Manager (primary LMP workflow)

The module ships the upstream ME3Tweaks Linux bootstrap v2.0.0 in `data/M3Bootstrap.sh`; installation does not require Ferrum to fetch and execute a mutable shell script first. The **Install ME3Tweaks** action runs the bundled script, restricted to Steam AppID `1328670` (Mass Effect Legendary Edition). The bootstrap discovers Steam libraries, locates the matching Proton prefix, installs/configures ME3Tweaks Mod Manager, and adds Steam launch integration so opening MELE starts the Manager. It may shut down and restart Steam. It also configures the `proton_11` compatibility mapping. The bootstrap's own Python component and bootstrap self-update checks remain upstream-managed.

**LMP installation is performed in ME3Tweaks Mod Manager**, not through Ferrum's archive picker or native fresh installer. Ferrum should expose setup/repair and open/reopen Manager actions, then rescan the installation after the Manager closes. The Manager is Windows-only and Linux operation through Proton is community-supported/best-effort.

Ferrum's intended update split is: Ferrum detects the installed LMP version and offers a managed update when a reliable official update path is available; otherwise it clearly offers opening ME3Tweaks for the update. Do not silently apply an unverified archive or treat a Nexus full package as a binary delta. LMP discovery must be anchored to the Steam game install and search its sibling/nested LMP layouts, while Proton-prefix discovery must follow the bootstrap's Steam-library scan across every configured library. This avoids assuming that the game and compatdata prefix are in the same Steam library.

MilanHost remains independently detected and updated by Ferrum. After any LMP update, rescan MilanHost and Milan Launcher metadata because Manager operations may replace related files.

## Linux Steam discovery

- Checks native and Flatpak Steam roots and reads `steamapps/libraryfolders.vdf` for additional libraries.
- Identifies Mass Effect Legendary Edition using Steam App ID `1328670`.
- Locates the game directory and corresponding Proton prefix under `steamapps/compatdata/1328670/pfx`.
- Performs read-only structural inspection of the Mass Effect 3 Legendary Edition files and searches for LMP installations.

Discovery and inspection do not modify game files, Steam metadata or Proton prefixes. The module currently reports the Proton prefix but does not inspect or change its contents. Windows support is out of scope.

## Build and test

From the repository root:

```sh
cargo test --manifest-path modules/mass-effect/Cargo.toml --all-targets
cargo build --release --manifest-path modules/mass-effect/Cargo.toml --bin ferrum-mass-effect-module
```

The Mass Effect module CI workflow builds the Linux x86_64 binary and uploads a module package containing `module.json` and `bin/ferrum-mass-effect-module`. Publishing a release is a separate action.

## Safety and limitations

- Discovery, inspection and preflight are read-only with respect to the game installation.
- Update writes require an explicit apply action and use root-confined paths, symlink checks, staging and rollback.
- Archive and update-manifest paths reject traversal, absolute paths, drive-prefixed names and duplicate case-insensitive paths.
- Upstream-compatible updater fields use MD5 where ME3Tweaks requires it; SHA-256 verification is additionally used for official release assets and Delta integrity.
- CI passing proves the automated Linux tests and release build pass. It does not prove a real LMP package has installed and launched successfully on the user's Bazzite machine; that live-game verification is still required.
