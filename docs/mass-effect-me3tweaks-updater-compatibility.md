# ME3Tweaks incremental updater compatibility

## Requirement

The Mass Effect Legendary Edition module must reproduce the ME3Tweaks Mod Manager classic mod updater's incremental update behaviour in Rust. This is a compatibility implementation, not a new Ferrum manifest format.

The reference implementation is on the `ModManager-Next` branch of `ME3Tweaks/ME3TweaksModManager`, principally. This branch is the updater reference for Ferrum; do not substitute the `M3Core` default branch or the separate `Milan` installer branch:

- `MassEffectModManagerCore/modmanager/me3tweaks/services/UpdaterService.cs`
- `MassEffectModManagerCore/modmanager/loaders/ModUpdater.cs`

Ferrum must preserve the upstream wire format and file semantics. Rust is an implementation-language change only.

## Update-check protocol

The reference client POSTs JSON to:

```
https://me3tweaks.com/mods/updatecheck
```

The request contains the updater identifiers in the corresponding collections:

- `classic`: classic updater service update codes.
- `modmaker`: ModMaker identifiers.
- `nexus`: Nexus game IDs mapped to Nexus mod IDs (for the other supported update-check path).

For the classic updater path, Ferrum must send the same `classic` update code and parse the returned XML. The response's `mod` element carries:

- `version`
- `changelog`
- `updatecode`
- `folder` (server storage folder)

Each `sourcefile` element carries its relative path as element text and attributes:

- `hash`: MD5 of the uncompressed target file.
- `lzmahash`: MD5 of the compressed payload.
- `size`: expected uncompressed byte size.
- `lzmasize`: expected compressed payload byte size.
- `timestamp`: optional .NET `DateTime` tick value, applied as the file's UTC last-write time (not a Unix timestamp).

The response can also include `blacklistedfile` entries. Treat these as explicit obsolete-file instructions, subject to safe path validation and ownership rules.

## Local inventory and incremental plan

The reference implementation first inventories `Mod.GetAllRelativeReferences(true)` (installation-job source files, alternate assets, custom-DLC assets, additional deployment files/folders and the ModDesc itself). If ModDesc parsing/reference extraction fails, it falls back to recursively enumerating the mod directory. It records:

- Relative path.
- MD5 of the file contents.
- File size.
- For supported compressed original-game package handling, both the decompressed package MD5 and the on-disk compressed MD5.

For every server `sourcefile`:

1. If the same relative path already has the expected MD5, leave it untouched.
2. If a supported package's on-disk compressed MD5 matches the server's target hash, leave it untouched.
3. Otherwise search the entire local inventory for a file whose content hash matches the target hash. If found, stage a local clone at the target path. This supports moves, renames and duplicate-content reuse without downloading.
4. If no reusable file exists, download the compressed payload.

The updater calculates download size from the sum of `lzmasize` for files that actually need downloading, not from the full mod size.

The upstream implementation also calculates obsolete files by comparing the installed file inventory with the response manifest, and includes explicit `blacklistedfile` entries. Ferrum must preserve this behaviour while protecting files outside the managed mod root and avoiding traversal/symlink escapes.

## Payload transport and decoding

Payload URL construction in the reference implementation is:

```
https://me3tweaks.com/mods/updates/{folder}/{relativefilepath}.lzma
```

Path separators in relative paths are converted to URL separators.

The reference implementation downloads up to four payloads concurrently. It validates the compressed payload against `lzmahash`, decompresses the LZMA stream, then validates:

- Decompressed byte length equals `size`.
- MD5 of decompressed bytes equals `hash`.

The updater service's LZMA payload format must be reproduced exactly. Its upload helper writes the five LZMA properties bytes, followed by an eight-byte size header, then the remaining compressed stream. The downloader/decompressor must be verified against real service payload fixtures; do not assume a generic .lzma container is interchangeable.

After validation, each changed or cloned file is staged at its final relative path. The reference code applies staged files, removes files listed as blacklisted and any other installed files absent from the server file list, then removes empty directories. Ferrum must preserve this resulting file set while limiting deletion to the managed mod root and presenting removals for approval.

## Ferrum integration requirements

- Use MD5 for all upstream-compatible file and compressed-payload hash fields. SHA-256 must not replace these fields. Ferrum's separate approval-plan fingerprint uses SHA-256 and is not sent to ME3Tweaks.
- Preserve the upstream update-code, XML manifest, folder, relative-path, LZMA, size and timestamp semantics.
- Support the same local content reuse before downloading.
- Support a four-download concurrency limit unless a compatibility test demonstrates a different upstream constraint.
- Report the true incremental download size and per-file progress.
- Stage all changed files before applying any of them.
- Keep explicit user approval before mutating an installation, as required by Ferrum's product policy.
- Keep Ferrum's safety improvements (path traversal rejection, symlink checks, safe staging and rollback) without changing upstream wire compatibility. Bind approval to the exact XML response and complete local inventory so any change after review requires a fresh check.
- Do not require a Ferrum-specific `.ferrum-lmp-version` marker to determine upstream version state. Use the installed mod's actual version metadata and the updater response.
- Do not silently interpret an unrecognised installed file as disposable. The upstream delete calculation must be constrained to the managed LMP/mod root and reviewed as part of the proposed update.

## Scope boundaries

This document specifies the classic ME3Tweaks updater-service path. Nexus API update checks and ModMaker update checks are separate paths in the reference source and must not be confused with the classic file-level incremental downloader.

The reference code is a compatibility specification, not proof that every legacy endpoint remains available. Before enabling production update checks, verify current endpoint availability and obtain a real LMP update-code response and payload fixtures. Do not substitute a custom JSON manifest if the upstream protocol is unavailable.

## LMP validation target

The public [Legendary Edition Multiplayer Nexus page](https://www.nexusmods.com/masseffectlegendaryedition/mods/2009?tab=files) currently lists LMP 1.1 and a separate 1.0.36-to-1.1 delta update intended for ME3Tweaks Mod Manager 10.0.5 or newer. Use that version transition as the first real-world parity test. The public listing does not expose the installed ModDesc update code or the live updater XML/payload fixtures, so a local LMP ModDesc and a real update response are still required before claiming end-to-end compatibility.

## Deployed game-root ownership safety

A deployed LMP installation is a standalone LE3 game root, not the isolated source-mod folder used by the classic ModManager updater. The root is detected through `BioGame/DLC/*/_metacmm.txt`; its `SOURCEMODDESC` points to an external source descriptor that is not present at the game root. In this layout, Ferrum cannot safely infer ownership of every file in the tree.

For that deployment layout, Ferrum therefore:
- Updates and verifies only paths explicitly present in the upstream source-file manifest.
- Applies explicit `blacklistedfile` removals after showing them in the reviewed plan.
- Preserves all other game files, including vanilla LE3 content, Bink loader/runtime files and unrelated ASI plugins.
- Does not infer that every file absent from the server manifest is obsolete.

The classic full-directory obsolete-file calculation is retained only when the selected root is a self-contained mod directory with its own root-level `ModDesc.ini`. A full `force=true` check is available in the UI to hash manifest paths and generate a repair plan even when the version number is already current.

## Classic update-code source and Ferrum metadata

The standard ME3Tweaks `_metacmm.txt` file does **not** contain the classic updater-service code. Its `[NEXUSUPDATECODE]` field is the Nexus mod ID and is used for diagnostics; it must never be sent in the `classic` collection to `/mods/updatecheck`.

The classic code is read from the source `ModDesc.ini`:
- `[UPDATES] UpdateCode` is the current location.
- `[MODINFO] UpdateCode` is accepted as the legacy location.

For fresh Ferrum installs, the module reads this code from the imported archive's ModDesc and writes it with the installed version and archive digest to the Ferrum-owned `.ferrum-lmp/installation.json` sidecar. The sidecar is excluded from the classic updater's local file inventory and obsolete-file calculation. After a successful incremental update, Ferrum advances the sidecar version so an older external `_metacmm.txt` version does not keep triggering the same update.

For installations created outside Ferrum that have no sidecar or root ModDesc, the UI accepts the classic update code manually. Ferrum deliberately refuses to substitute `NEXUSUPDATECODE` when no classic code is available.

## Current Ferrum implementation status

The Rust implementation is wired into the Mass Effect module RPC and its LMP Updates UI. It implements the classic update-check request, XML manifest parsing, MD5 inventory, local-content reuse, four concurrent compressed downloads, LZMA decoding, compressed and decompressed hash/size verification, .NET file timestamps, reviewed-plan fingerprints, staged writes, obsolete-file handling, post-apply manifest verification and rollback. A completed update also returns the manifest's full managed path set to Ferrum Core for the LMP installation receipt.

The installed LMP version and classic update code are read from the deployed `_metacmm.txt` metadata when the original ModDesc is not present at the root. MilanHost is updated through a separate official GitHub release check and versioned ASI path; it is not coupled to the LMP manifest update operation.

The reference extractor handles straightforward job file lists, custom-DLC source directories, additional deployment files/folders and banner images. Unsupported alternate, texture, headmorph and other complex ModDesc constructs deliberately fall back to a full directory inventory rather than guessing at ownership.

## Remaining production verification

The implementation has deterministic unit coverage for XML parsing, MD5, LZMA-alone payload decoding, local reuse, version comparison, reviewed-plan invalidation inputs, rollback, and tracking-path output. The following require external fixtures or a real installation and cannot be established from synthetic tests alone:

1. Compare a captured, redistributable ME3Tweaks LMP manifest and payload set against the reference client, including renamed files and blacklisted-file deletion.
2. Run a complete LMP version transition (the 1.0.36-to-1.1 delta is the documented first target) and verify the resulting file set in-game.
3. Exercise a failed download and failed file replacement against a disposable LMP copy, confirming rollback leaves the original tree intact.
4. Verify that the live ME3Tweaks update service still serves the required update code and payloads.
5. Verify the independent MilanHost update against the current official release metadata and a real ASI installation.

Do not describe the updater as end-to-end tested until those external checks pass.
