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

## Current Ferrum implementation status

The existing `modules/mass-effect/src/update.rs` implementation has been replaced with the upstream XML/MD5/LZMA workflow. The current reference extractor handles straightforward job file lists, custom-DLC source directories, additional deployment files/folders and banner images. Unsupported alternate, texture, headmorph and other complex ModDesc constructs deliberately fall back to a full directory inventory; those cases still need parity fixtures and may require additional reference extraction.

The next implementation milestone is a Rust compatibility layer with fixture-based tests for:

1. The exact update-check request and XML response parsing.
2. MD5 inventory and local file reuse.
3. Upstream LZMA payload decoding and both MD5/size checks.
4. Four-way incremental downloads and byte-accurate progress.
5. Staged application, obsolete-file handling and rollback.
6. End-to-end parity against real, redistributable LMP updater fixtures.
