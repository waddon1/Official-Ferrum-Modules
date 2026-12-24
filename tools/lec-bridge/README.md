# Ferrum LEC package bridge

This is a small Windows-targeted helper built against a pinned Legendary Explorer Core source checkout. Ferrum invokes the self-contained win-x64 executable through Wine/Proton on Linux.

The helper implements the package and TLK operations required by Project Milan:

- `decompress`: open a package with its real relative path and emit the exact LEC `SaveToStream(false)` decompressed stream.
- `serialize`: reopen the patched decompressed stream with its real relative path and save with the requested compression flag.
- `tlk-decode`: decode a compressed ME2/ME3/LE2/LE3 TLK with `ME2ME3TalkFile` and emit the canonical `tlk-xml-v1` XML representation.
- `tlk-encode`: parse `tlk-xml-v1` and compress it with LEC's `HuffmanCompression.SaveToTlkStream`, preserving upstream Huffman tree ordering and output bytes.
- `autotoc`: run LEC's `TOCCreator.CreateTOCForGame(MEGame.LMP, ..., targetRoot)` against an unpublished LMP staging tree. The helper checks the expected LMP executable/layout and rejects filesystem reparse points before TOC traversal.
- `vdb2-verify`: CI interoperability check that asks LEC's own LZMA decoder to read a Rust-generated Project Milan VDB2 target database.
- `md5t-verify`: CI interoperability check for the pinned upstream LE3 MD5T source database.

LE3/LMP compressed package saving uses Oodle Leviathan. The helper asks LEC to locate and load the game's `oo2core_8_win64.dll` from the selected LE3 installation, caching a copy in Ferrum data. Ferrum must not redistribute that proprietary game DLL.

## Prepare and build

The upstream LEC source is pinned in `prepare-lec.sh` rather than vendored into this repository. This keeps the upstream project and its GPL-3.0 license intact.

```sh
tools/lec-bridge/prepare-lec.sh
dotnet publish tools/lec-bridge/Ferrum.LecBridge.csproj -c Release -r win-x64 --self-contained true
```

The resulting executable is intended to run under Wine/Proton. It is not a native Linux process.

## Invocation

```text
Ferrum.LecBridge.exe decompress --package-path BioGame/CookedPCConsole/Core.pcc --input source.pcc --output decompressed.pcc --game-root /path/to/LE3 --oodle-cache /path/to/ferrum/oodle
Ferrum.LecBridge.exe serialize --package-path BioGame/CookedPCConsole/Core.pcc --input patched.pcc --output serialized.pcc --compress true --game-root /path/to/LE3 --oodle-cache /path/to/ferrum/oodle
Ferrum.LecBridge.exe tlk-decode --input source.tlk --output source.tlk.xml
Ferrum.LecBridge.exe tlk-encode --input patched.tlk.xml --output patched.tlk
Ferrum.LecBridge.exe autotoc --target-root /path/to/staged/LMP
Ferrum.LecBridge.exe vdb2-verify --input cmm_vanilladb.bin
Ferrum.LecBridge.exe md5t-verify --input le3.bin
```

The TLK commands do not require `--package-path`, `--game-root`, or `--oodle-cache`; they use the pinned LEC TLK implementation directly.

For `serialize`, the bridge reopens the exact serialized output through LEC before publishing it, so a successful save is not accepted unless the resulting compressed package can be parsed again. The bridge writes output only after LEC completes successfully. Exit code zero and an `OK <size>` line indicate success. Errors are written to stderr and return a non-zero exit code.

Legendary Explorer Core is GPL-3.0. Retain its license and make the corresponding source available when distributing the bridge.
