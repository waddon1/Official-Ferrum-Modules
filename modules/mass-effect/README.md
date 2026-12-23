# Mass Effect Legendary Edition module

The Mass Effect module is a Linux-only, independently versioned Rust process module for Ferrum. It communicates with Ferrum Core through the existing versioned JSON-lines protocol used by the Minecraft module.

## Linux installation discovery

The first installation workflow targets Steam on Linux, including native Steam and Flatpak Steam:

- Checks common native Steam roots, XDG data locations and the Flatpak Steam data directory.
- Reads each Steam root's `steamapps/libraryfolders.vdf` to discover additional libraries.
- Identifies the Steam Legendary Edition app using Steam App ID `1328670`.
- Locates the game directory and its corresponding Proton prefix under `steamapps/compatdata/1328670/pfx`.
- Performs read-only structural inspection of the Mass Effect 3 Legendary Edition files.

Discovery does not modify game files, Steam metadata or Proton prefixes. A structurally recognised base game installation is not proof that LMP is installed. The `mass_effect.lmp.inspect` method separately checks a selected standalone LMP directory for the Mass Effect 3 executable and multiplayer DLC directories. It reads a version only from explicit LMP version metadata; it never mistakes the base game's executable version for the LMP release version. If the files identify LMP but no supported version marker is present, it reports `recognized_version_unknown`. The module currently reports the presence of the Proton prefix but does not inspect or change its contents.

Windows support is out of scope until explicitly planned.

## Initial scope

This implementation establishes the module process boundary and safe, read-only installation discovery and inspection. It does not yet install LMP, modify game files, import archives, or connect to Nexus Mods.

Planned delivery order:

1. Detect and adopt existing Linux Steam/Proton installations without changing their files.
2. Import manually downloaded LMP packages, Launcher Mod files and individual mod archives.
3. Verify, repair and update LMP, including SHA-256-verified delta updates.
4. Launch and manage LMP installations.
5. Add Nexus integration through Ferrum Core's shared provider service when public-app access is approved.

Manual downloads and local archive imports are intended to work independently of Nexus account/API access.

## Build and test

From the repository root:

```sh
cargo test --manifest-path modules/mass-effect/Cargo.toml --all-targets
cargo build --release --manifest-path modules/mass-effect/Cargo.toml
```

## Safety guarantees

- Steam discovery and existing-install inspection are read-only.
- No game, Steam or Proton files are created, moved, replaced or deleted.
- Selected installation roots are canonicalised before inspection; symlinked files are not accepted as game executables or required directories.
- Archive-relative paths reject absolute paths, traversal components and backslashes.
- File integrity uses SHA-256.
- No network, write, delete, repair or launch capability is currently exposed.

## Protocol

Module ID: `io.github.waddon1.mass-effect`

Protocol: `1.0`

Implemented methods:

- `initialize`
- `module.ui.describe`
- `mass_effect.install.discover_steam`
- `mass_effect.install.inspect_existing`\n- `mass_effect.lmp.inspect`
