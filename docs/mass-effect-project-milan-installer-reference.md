## Unreal package patch pipeline

Upstream behaviour has now been pinned down against the Milan installer and Legendary Explorer Core:

- MilanDelta package operations hash and patch the exact byte stream returned by `MEPackage.GetDecompressedPackageStream`, then reopen the patched stream with its original package path and save it with `SaveToStream(compress: true)`.
- Slash package operations first verify the original on-disk file size and SHA-256, then decompress and verify the manifest's source size/hash, apply JPatch, verify the decompressed destination size/hash, and re-save with the slash manifest's `compressed` flag.
- Package operations must not be sent through the raw-file JPatch path.
- Ferrum now has a typed `MilanPackageCodec` boundary and staged execution paths for package-mode MilanDelta and slash operations. The executor round-trips serialized slash packages through the codec before publishing them.

A first production bridge implementation is now in the repository: a self-contained win-x64 .NET helper references Legendary Explorer Core pinned at commit `96385b47d6849d2185a72f53946e0ad2f232fb09`, and the Rust module has a Wine/Proton process adapter implementing `MilanPackageCodec`. MilanDelta package patching now also reopens the exact serialized output through the codec and verifies its decompressed size and SHA-256 against the manifest destination, matching the existing slash-package round-trip check. The helper obtains Oodle from the user's installed LE3 game and caches it in Ferrum data; Ferrum does not redistribute the proprietary DLL. The bridge build workflow and Rust tests are running, but the helper has not yet been validated against real package fixtures under Wine/Proton. Synthetic identity-codec tests validate orchestration only, not Unreal package compatibility. Next: get the helper building, test it with real LE3/LMP packages, then compare decompressed and serialized output against LEC itself. The Rust bridge now also has read-only Steam Proton discovery for App ID 1328670: explicit per-game `CompatToolMapping` takes priority over the global `0` mapping, and the selected tool is resolved from installed Steam library Proton directories. If Steam omits both mappings, the resolver uses Steam's current built-in Default, Proton Experimental, rather than guessing from the prefix's last-used Proton version. This follows Steam's current Default behaviour; a user-customized global default is expected to appear as the `0` mapping and takes precedence. The game's actual Steam library is located from `appmanifest_1328670.acf`, and the game's compatdata path is derived there. When multiple Steam installations coexist (for example, native and Flatpak Steam), discovery now selects only the Steam root whose own or additional library contains `appmanifest_1328670.acf`; it no longer silently chooses the first detected client. If no detected Steam library contains the LE3 app manifest, Proton discovery fails with an actionable error rather than selecting an unrelated runner. Protontricks documents this selection precedence and its Proton Experimental fallback; Steam's own Proton repository documents the built-in and locally installed compatibility-tool layouts. The bridge launches `proton run` with `STEAM_COMPAT_CLIENT_INSTALL_PATH`, `STEAM_COMPAT_DATA_PATH`, and the LMP app ID set, using a separate Ferrum-owned compatdata directory. It never writes to the game's existing prefix. Resolving Steam's newer appinfo-based default runtime mapping and validating the selected runner on Bazzite remain outstanding.

## Platform scope

The initial Ferrum Mass Effect module target is Linux only. CI tests and packages the Linux x86_64 build. Keep the installer core in Rust and avoid unnecessary platform coupling, but do not add Windows CI or promise Windows support in this milestone. Windows support is a separate future project.

# Project Milan fresh-install installer compatibility reference

This document records the upstream ME3Tweaks implementation used as the compatibility reference for Ferrum's fresh-install LMP installer. It is deliberately a behavioural contract, not a substitute implementation. When code and this note disagree with the upstream source, re-check the upstream source and update this note.

## Upstream references

Repository: https://github.com/ME3Tweaks/ME3TweaksModManager/tree/Milan

- `MassEffectModManagerCore/modmanager/milan/MilanBaseInstaller.cs`
- `MassEffectModManagerCore/modmanager/milan/MilanInstallPlan.cs`
- `MassEffectModManagerCore/modmanager/milan/MilanDeltaManifest.cs`
- `MassEffectModManagerCore/modmanager/milan/TlkDeltaXml.cs`
- `MassEffectModManagerCore/modmanager/milan/slash/MilanSlashApplier.cs`
- `MassEffectModManagerCore/modmanager/milan/slash/MilanSlashManifest.cs`
- `MassEffectModManagerCore/modmanager/milan/slash/MilanFinalState.cs`

Package and TLK primitives are supplied by Legendary Explorer Core:
https://github.com/ME3Tweaks/LegendaryExplorer/tree/Beta/LegendaryExplorer/LegendaryExplorerCore

Relevant LEC files include `Packages/MEPackage.cs`, `Packages/MEPackageHandler.cs`, `TLK/ME2ME3/ME2ME3TalkFile.cs`, and `TLK/ME2ME3/HuffmanCompression.cs`.

## Required execution order

The upstream base installer builds an install plan before touching the destination. The plan resolves vanilla source files, decides which files are copied, records MilanDelta and slash operations, handles localization availability, and separates operations that depend on files installed by the Project Milan mod.

For each LE3 file copied into the new LMP target, the effective order is:

1. Resolve a vanilla LE3 source (including the upstream backup and MEM-marker rules).
2. Apply a MilanDelta entry against the original LE3 data, if present.
3. For package files, decompress with LEC, verify decompressed source size and SHA-256, apply JPatch, verify patched size and SHA-256, open the patched package with its real destination path, and save it through LEC compressed.
4. For raw files, apply JPatch to raw bytes. If the entry declares `tlk-xml-v1`, convert the source TLK to the canonical XML representation before hashing/patching and convert the patched XML back to a compressed TLK afterwards.
5. Apply Project Milan's package licensee conversion to every staged `.pcc` file: set byte `0x06` to `206`, then strip a trailing `LECL` trailer when present.
6. Apply any slash patch against the already converted final LMP file.
7. Write the resulting file to the staging/destination tree.

Large raw slash patches may be streamed directly from the LE3 source into the output; the upstream code has a special path for this to avoid loading very large shader-cache files into memory.

Slash builds are assembled from ranges in source files and payload files. They are not all post-install operations: the plan distinguishes builds that can be assembled while copying from post-install builds that need files supplied by the Project Milan mod. Likewise, slash patches targeting Project Milan mod outputs are applied as those files are installed. Deletions are deferred until the required data has been assembled.

## Project Milan mod and finalization

After the base files, base slash patches and inline builds are ready, the Rust transaction renames `Binaries/Win64/MassEffect3.exe` to `MassEffectMultiplayer.exe` and creates `Engine/Shaders`, matching the upstream pre-ModInstaller setup. It then installs the Project Milan CUSTOMDLC outputs, applies slash changes through the post-file-installed callback, installs the optional splash, and performs post-install builds/deletions. Linker-patch outputs are detected as a remaining finalization task.

Finalization order in the upstream installer is significant:

1. Rename `Binaries/Win64/MassEffect3.exe` to `MassEffectMultiplayer.exe`.
2. Install Project Milan into the standalone target.
3. Complete mod-output slash operations and post-install slash builds/deletions.
4. Run linker-patch merge if required and validate its outputs.
5. Run AutoTOC.
6. Run the read-only LMP target validation, matching ME3Tweaks' required multiplayer executable, `DLC_MOD_ProjectMilan/CookedPCConsole/BIOP_MP_Common.pcc`, and `cmm_vanilla` rejection checks; Ferrum also requires the generated basegame TOC and expected directory layout.
7. Attempt the Bink bypass installation (the upstream installer treats this as best-effort and does not abort the install if it fails).
8. Verify the manifest-declared final-file state (or record it in the development manifest-generation path).
9. Write the vanilla database and restore any settings changed during installation.

Ferrum must preserve this dependency order while using a separate LMP destination. The user's ordinary Steam LE3 installation is a read-only source and must never become the installation destination.

## Required LMP native support

The official ME3Tweaks ASI catalogue marks **MilanHost** as required for LMP. The base Project Milan ModInstaller currently leaves LMP ASI installation as a TODO, so Ferrum must not assume that importing/extracting the LMP package installs it.

The current official MilanHost release is `MilanHost-v25.0`, whose release notes explicitly add LMP 1.1.1 support. Its published GitHub release asset has SHA-256 `eb5fd3a1dd90a43e62dc6f58468f0ae01f9e2e538f08e55ccd00858810064927`. Install the official `LMPMilanHost-v25.0.asi` into `Binaries/Win64/ASI`, after verifying that digest.

MilanHost needs the x64 Bink ASI loader. ME3TweaksCore's pinned `Bink.InstallBinkBypass` implementation installs `bink2w64.dll` and `bink2w64_enhanced.dll` as `bink2w64.dll` and `bink2w64_original.dll` in `Binaries/Win64`. It identifies the supported loader as version 2.0.0.15 with upstream MD5 `f748fbf1a07c311f357e863937cd41a9`. Ferrum should fetch the two assets from the pinned ME3TweaksCore commit and verify SHA-256 before staging them.

For Wine/Proton ASI loading, ME3TweaksCore's `ASIWine` helper downloads `vc145.zip` and extracts the runtime DLLs into the game's executable directory; it explicitly avoids modifying the Wine prefix. The official ME3TweaksAssets release publishes SHA-256 `abbe01fb7c250cf1bbb16c6f6e0f264d49a6ff413d0174aff9a0bf444d60e107` for that archive. Ferrum should verify this digest and safely extract only the expected runtime files into the staged `Binaries/Win64` directory.

The separate Project Milan Launcher mod is not the same thing as the required MilanHost ASI. Its companion `Milan Launcher` ASI is an optional integration for launching through that mod; it should not be conflated with the required multiplayer host plugin.

## LE3 source vanilla database

ME3TweaksCore's `VanillaDatabaseService.LoadDatabaseFor(MEGame.LE3)` loads the embedded `ME3TweaksCore.Assets.VanillaDatabase.le3.bin` resource. Ferrum now downloads that same resource from the pinned ME3TweaksCore-Next commit `f02727a4343596f8050abdce37a9c6ca5557cc04`, verifies SHA-256 `c1b6cd0555bf4efe4dcefdb7493cc4feb0bbb1c160ba7f55c4e7ea08551aec3f`, caches it under the Mass Effect module data directory, and parses it through the existing MD5T reader. The CI suite downloads the actual upstream file and exercises the parser against it. This is the source LE3 database used by CopyManifest resolution; it is distinct from the generated LMP VDB2 target database below.

## LMP vanilla database generation

The upstream `MilanBaseInstaller.WriteVanillaDatabase` builds the target database from the slash manifest's final-file list after filtering every entry through `MilanFinalState.IsExcluded`. It selects MD5 only when every included final-file entry supplies an MD5 value; otherwise it selects SHA-256 for the whole database.

The exact VDB2 wire format is now ported in `target_database.rs` from ME3TweaksCore-Next `VanillaDatabaseService.WriteTargetDatabase`:

- ASCII magic `VDB2`, little-endian Int32 version 1, one algorithm byte (0 = MD5, 1 = SHA-256), and the decompressed table length.
- LZMA-compressed table containing an Int32 filename count, ASCII NUL-terminated relative filenames, an Int32 record count, then records of filename index, Int32 file size, and the selected 16-byte MD5 or 32-byte SHA-256 hash.
- Target filename `cmm_vanilladb.bin`, written after final-state verification and excluded from that state comparison.

Ferrum retains the separate LE3 `MD5T` parser for reading the source game's vanilla database and loads the pinned ME3Tweaks resource described above. It does not reuse that format for the LMP target. Rust tests cover MD5/SHA-256 selection, exact exclusions, parsing and writing; the module CI also emits both fixture variants and asks the pinned LEC bridge to decompress and validate them. The ME3TweaksCore-Next source reference is pinned at `f02727a4343596f8050abdce37a9c6ca5557cc04`.


## Package-mode slash semantics

A slash patch with mode `package` applies its JPatch stream to the LEC-decompressed package bytes, not the on-disk compressed package bytes. The upstream implementation verifies:

- on-disk source file size and SHA-256 (when requested);
- decompressed source size and SHA-256;
- patched decompressed destination size and SHA-256.

It then opens the patched bytes through `MEPackageHandler.OpenMEPackageFromStream(patched, packagePath)` and serializes with `SaveToStream(patch.Compressed)`. The real package path is supplied because package serializers may depend on the file extension. The `compressed` manifest field controls the final package serialization.

Raw slash mode patches the file bytes as-is. It is intended for uncompressed files and large streaming workloads.

## TLK XML v1 contract

The exact format literal is `tlk-xml-v1`.

The upstream converter uses LEC's `ME2ME3TalkFile` to read the compressed TLK and emits a stable XML document:

- root element: `tlkFile`;
- one `String` child per TLK entry, in original order;
- `id` attribute is the invariant-culture string ID;
- for non-negative IDs, element text is the entry's data;
- for negative IDs, element text is the invariant-culture flags value (negative IDs encode offsets/sentinels, not localized text);
- UTF-8 without BOM, two-space indentation, LF newlines, and XML newline entitization;
- no tool-version metadata or generated comments.

On conversion back, the root must be `tlkFile`; each `String` is read in document order as an integer `id` plus element text. LEC's `HuffmanCompression.SaveToTlkStream` produces the compressed TLK. Do not replace this with a generic XML serializer or reorder entries: the XML bytes are the delta input and must be deterministic.

## LMP licensee conversion contract

The current upstream reference is `ProjectMilanCore/MilanLicensee.cs` in [ME3Tweaks/ProjectMilan](https://github.com/ME3Tweaks/ProjectMilan/blob/db1160f42e1e39c33c7ee286dae0d16dc81ac977/ProjectMilanCore/MilanLicensee.cs). `RunPipeline` enumerates every `*.pcc` under the target tree, writes `MEPackage.LMPLicenseeVersion` (`206`) at byte offset `0x06`, then checks the final four bytes for the ASCII `LECL` marker. If present, it reads the signed 32-bit little-endian payload length from eight bytes before EOF and truncates the payload, length field, and marker (`payload length + 8` bytes total). The source's separate `SetGame` helper accepts only LE3/LMP package licensee values (`205`/`206`); the bulk pipeline does not call that helper and writes `206` unconditionally for every `.pcc` it enumerates.

Ferrum's `licensee.rs` mirrors this staged-tree transformation, rejects symbolic links, mirrors the unconditional licensee-byte write, and validates trailer lengths before truncation, and reports converted package/trailer counts. It must run only against the unpublished transaction staging tree. This is based on the current Project Milan source; fixture comparisons against actual LE3/LMP packages remain necessary.

## Raw MilanDelta execution boundary

The mixed MilanDelta executor dispatches raw-file JPatch, Unreal package operations through the LEC package codec, and `tlk-xml-v1` operations through the native LEC-compatible TLK codec. TLK manifest source/destination hashes describe canonical XML; the staged output is the re-encoded compressed TLK. The executor verifies the XML delta hashes and the TLK path now decodes the re-encoded result to ensure it preserves the patched canonical XML. Raw/package execution resolves vanilla sources through MD5T and the optional backup, uses bounded reads for verified MEM markers, verifies manifest-declared source/destination hashes, and stages each result through a temporary file. Exact compressed-byte parity with LEC and real fixture comparisons remain outstanding.

The raw-only executor rejects package and TLK operations by design. The package-aware executor supports raw, Unreal package and `tlk-xml-v1` deltas; the resolved-copy/core-stage pipeline connects CopyManifest staging, those delta operations, LMP licensee conversion, and scheduled slash work. The native Project Milan CUSTOMDLC archive installer and transactional orchestration are now present, while linker merge, AutoTOC, target validation, Bink bypass, vanilla database generation, settings restoration, and real-archive validation remain outstanding.

## Current Ferrum implementation boundary

Ferrum now has manifest preflight, typed install planning, a pinned/cached LE3 MD5T source database, MD5T/backup source resolution, CopyManifest expansion and staging, raw/package/TLK XML MilanDelta execution, LMP licensee conversion, package-aware slash patching, slash build/patch/deletion scheduling, Project Milan CUSTOMDLC archive installation, exact LMP target validation, AutoTOC, Bink proxy installation, VDB2 target database generation, required MilanHost/VC145 native support, full final-state verification, and transactional publication. Remaining release gates are module protocol/UI wiring, a linker-patch merge executor if a supported package requires one, managed-reinstall GamerSettings preservation, real full-LMP archive validation, and end-to-end Proton installation/launch testing.

The slash executor consumes typed install-plan operations with raw or package-mode patches, builds and deletions. Package patches are delegated to the LEC codec and round-trip verified after serialization. Lifecycle scheduling is now implemented: base patches and inline builds run before ModInstaller, mod-output patches run during the post-file-installed callback, and ModInstaller-dependent builds/deletions run after ModInstaller. Final-file verification remains a separate transaction gate after game finalization.

The incremental LMP updater is a separate workflow and must not be changed as part of this fresh-install installer work.


## Ferrum TLK implementation status

The Rust module now contains native LEC-compatible ME2/ME3/LE2/LE3 TLK v3 reader and writer primitives:
- validates the 28-byte header, version pair, entry counts, tree bounds, and data bounds;
- reads and writes male/female reference tables and breadth-first Huffman node tables;
- decodes and encodes the least-significant-bit-first Huffman stream, including UTF-16 strings and null terminators;
- preserves negative string-reference IDs and their stored offset/flags value for the Milan XML representation;
- sorts entries using LEC's calculated-ID ordering and places duplicate IDs into male/female tables;
- exposes separate decoder/encoder adapters and a combined `LecTlkCodec`.

Synthetic native-codec tests cover Huffman decoding, malformed input, negative references, encoder round trips, duplicate male/female IDs, Unicode text, and a one-symbol alphabet. A staged MilanDelta test exercises decode → canonical XML → JPatch → re-encode and verifies that the compressed output decodes to the exact patched canonical XML. The production `WineLecPackageCodec` delegates both TLK decoding (`ME2ME3TalkFile`) and encoding (`HuffmanCompression.SaveToTlkStream`) to the pinned LEC bridge, preserving upstream XML and Huffman behaviour; the native codec remains a fallback for tests and non-Proton adapters. Real LEC TLK fixtures are still required to validate the full production path and native fallback parity.


## Slash operation scheduling and lifecycle

The typed plan now has a detailed scheduler that partitions slash operations using resolved CopyManifest sources, MilanDelta modifications, optional-localization availability and archive-derived ModInstaller outputs. It mirrors upstream `PlanSlash`: vanilla files replaced by inline builds or deletions are omitted from staging; builds that use only unmodified vanilla/payload sources are inline; source sizes are checked against resolved vanilla lengths; builds cannot read MilanDelta-modified sources; base-file patches run after delta/licensee conversion; patches targeting ModInstaller outputs are reserved for the post-file-installed callback; and builds/deletions involving ModInstaller outputs are deferred until ModInstaller completes.

The pipeline exposes separate execution boundaries for the scheduled base-file stages, one ModInstaller-created file patch, and post-install builds/deletions. Inline and post-install vanilla sources use the exact MD5T/backup resolution selected during CopyManifest planning, re-check accepted MD5T hashes immediately before use, and honor bounded effective lengths when a verified MEM marker is present. ModInstaller outputs are read from staging, and verified slash builds may replace a file that ModInstaller already installed.

The native ModInstaller path now parses the Project Milan LMP ModDesc, expands its CUSTOMDLC source/destination mapping, rejects unsupported alternate/non-CUSTOMDLC jobs, blocks executable/native-code payloads, derives the exact ModOutputs set (including the optional splash), and streams supported 7z/ZIP payload files into staging without materializing large payloads in memory. The imported archive SHA-256 is checked before and after extraction. Each installed custom-DLC file invokes the post-file-installed slash callback; the splash is staged separately and published only after those callbacks finish, matching upstream order. The transaction orchestrator checks the archive-derived outputs against the schedule and runs deferred slash work before finalization. Real Project Milan archive parity remains unverified; the implementation deliberately fails closed on ModDesc features it does not yet support.

## Transactional publication primitive

Ferrum now has a same-filesystem directory-swap primitive in `transaction.rs`. It creates an empty staging directory beside the selected LMP target, leaves any existing target untouched while work is prepared, and publishes the completed tree only when `commit` is called. If replacing an existing target, it first moves the old directory to a unique sibling backup and attempts to restore it if publication fails. An uncommitted transaction removes only its staging directory when dropped.

The fresh-install orchestrator now routes resolved CopyManifest files filtered to the manifest-declared final state (plus upstream exclusions), MilanDelta/licensee work, backup-aware inline and post-install slash builds, scheduled slash patches/deletions, Project Milan ModInstaller extraction/callbacks, and a caller-supplied finalizer through this transaction. Final-state verification checks every manifest-declared file's size and hash, tolerates missing optional non-INT localization files, rejects unexpected files, and applies the upstream exclusions for generated TOCs, executables, Bink, ASI support files and DRM activation DLLs. The pre-verification finalizer returns exact additional paths such as the linker build record; the post-verification callback returns files such as the generated vanilla database. Both sets must exist, and the manifest-declared final files plus complete tree are reverified before publication. The current implementation does not preserve an existing installation by copying it into staging; it builds a complete replacement tree and leaves the previous target untouched until the new tree passes verification.

## Typed installation plan

Ferrum now converts the MilanDelta and slash manifests using the upstream SHA-256 body digests into a typed `MilanInstallPlan` after read-only preflight. The plan retains each delta's source/destination size and SHA-256 requirements, TLK preprocessing marker, slash build source/segment definitions, raw/package patch mode and compression flag, deferred deletions, and final-file SHA-256/optional MD5 inventory.

The plan loader re-verifies both signatures against the exact manifest bytes it parses, so a manifest replaced between preflight and plan construction is rejected. The plan also has a fail-closed capability gate: execution must not begin unless the required TLK/package codecs and the mandatory LMP licensee conversion, Project Milan mod installation, linker merge, AutoTOC, and Bink bypass steps are available.

Plan loading remains read-only: it verifies and constructs operations but does not execute them. The transaction orchestrator connects resolved-copy staging, raw/package/TLK delta operations, LMP licensee conversion, scheduled slash work, and the supported Project Milan ModInstaller stage. Linker patch merge, AutoTOC, target validation and Bink bypass must be supplied by the pre-verification finalizer; vanilla database generation and GamerSettings restoration belong in the post-verification callback before publication.

## Base CopyManifest expansion and staging

Ferrum now has a typed CopyManifest layer in `copy_manifest.rs`. It expands explicit filenames and the simple extension patterns used by the upstream manifests (for example `*.tfc` and `*.usf`), preserves manifest order and later-manifest destination overrides, supports flattened or source-relative destination paths, and records missing required files. Missing explicit files may resolve to localized filename variants only when the caller confirms those candidates against the vanilla MD5T database. Wildcard matches are likewise filtered through that database so user-installed mod files are not pulled into the standalone target.

The low-level staging primitive copies plain files into an `InstallTransaction` staging root and rejects symlinked paths and existing destinations. It is complemented by resolved-copy staging, which checks MD5T/backup sources, handles optional localization availability and verified MEM-marker stripping. The fresh-install transaction now connects these copies to supported raw/package/TLK delta, licensee conversion, detailed slash scheduling, target preparation, the native CUSTOMDLC ModInstaller path, Bink/ASI/VC145 native support, VDB2 generation and post-install slash work. The remaining major gaps are orchestration through the module protocol/UI, optional linker-patch merging and real-package validation.

## CopyManifest localization and output planning

The CopyManifest planner now accepts a separate `CopyPlanOptions` input for selected VO localizations, Project Milan mod outputs, and slash-generation TFC retention. Explicit PCC/AFC files pull both supported localized filename styles (`File_LOC_LANG.ext` and `File_LANG.ext`) for each selected language. Localization detection follows Legendary Explorer's LE3 language suffixes; non-INT localizations are optional, while INT remains required. Missing optional localization files mark that language unavailable and remove its other localized copies. Missing `Activation.dll` or `Activation64.dll` files are recorded as skipped DRM files, matching `MilanFinalState.IsDRMFile`. Project Milan mod outputs are excluded from the LE3 copy list. In slash-generation mode, basegame `BioGame/CookedPCConsole/*.tfc` entries can be separated into `left_in_source` for the slash builder; delta-patched TFCs remain in the copy plan. Those retained TFCs are also resolved through MD5T and the optional backup, but remain in the original LE3 tree rather than being staged into the LMP target.

Localized candidates are included even if they are not directly present in MD5T because the later source-check stage must be allowed to recover a vanilla copy from the LE3 backup. The planner exposes `validate_optional_localization_sources`; its resolver callback must check both the installed LE3 source and its backup. If any optional file in a language has no vanilla source, the whole language is removed and the missing/modified files are reported. The module now exposes `resolve_copy_sources`, which connects the plan to the MD5T-backed `resolve_vanilla_source` implementation and its backup fallback. It produces source-root-aware copy entries with the verified effective byte length, and `stage_resolved_copies` stages from the verified game or backup source while stripping only a verified MEM marker. Staging re-hashes the temporary output against the accepted MD5T record(s), so a source modified after preflight is not published. Required source failures abort before staging; missing optional vanilla localizations remove the entire affected language. The resolved-copy and core-stage functions connect this inventory to raw/package/TLK delta, licensee and slash executors. The transaction orchestrator now includes the supported ModInstaller and post-install slash lifecycle. TFC retention must only be enabled when generating a slash manifest, never while applying one.

## Audited upstream base-file inventory

`upstream_manifest.rs` now carries the five ordered base CopyManifest definitions from ME3Tweaks' `MilanBaseInstaller.cs`, pinned to upstream commit `f2b6dbfcf75135935a25d5adb3be4c1737eacede`: 9 Binaries files, 284 CookedPCConsole files plus vanilla `*.tfc` expansion, 2 Patch02 files redirected into CookedPCConsole, 3 startup movies, and vanilla `Engine/Shaders/*.usf` expansion. The source manifest order is preserved so later destination collisions retain upstream's later-manifest-wins behaviour. This is the base inventory; optional localization/DRM classification, VO selection, MD5T source resolution and backup fallback are implemented in the adjacent CopyManifest and source modules. The native ModInstaller path and slash lifecycle are implemented for the supported CUSTOMDLC subset. Linker-patch requirement detection is implemented, but the merge executor remains unavailable; AutoTOC, Bink bypass and VDB2 generation are implemented. Managed-reinstall settings preservation and real-archive validation remain.
