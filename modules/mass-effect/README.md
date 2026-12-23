# Mass Effect Legendary Edition module

The Mass Effect module is an independently versioned Rust process module for Ferrum. It communicates with Ferrum Core through the existing versioned JSON-lines protocol used by the Minecraft module.

## Initial scope

The first implementation establishes the module process boundary and safe, read-only installation inspection. It does not yet install LMP, modify game files, import archives, or connect to Nexus Mods.

Planned delivery order:

1. Detect and adopt existing LMP installations without changing their files.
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

## Safety guarantees in this foundation

- Existing-install inspection is read-only.
- Selected installation roots must be real directories, not symlinks.
- Archive-relative paths reject absolute paths, traversal components and backslashes.
- File integrity uses SHA-256.
- No network, write, delete, repair or launch capability is currently exposed.

## Protocol

Module ID: `io.github.waddon1.mass-effect`

Protocol: `1.0`

Implemented methods:

- `initialize`
- `module.ui.describe`
- `mass_effect.install.inspect_existing`

The inspection currently recognises common Legendary Edition ME3 directory layouts. This is a preliminary structural check, not proof that LMP is installed or compatible. A later LMP-specific verifier will check the actual package, Launcher Mod and version metadata.
