//! Process adapter for the pinned LEC helper. The helper is a self-contained
//! win-x64 .NET executable and is launched through Wine/Proton on Linux.
use crate::{installer::MilanPackageCodec, validate_relative_path};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static WORKSPACE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct WineLecPackageCodec {
    /// Wine, Proton, or a compatible runner executable.
    pub runner: PathBuf,
    /// Optional runner arguments, e.g. `run` for a Proton wrapper.
    pub runner_args: Vec<OsString>,
    /// Path to the self-contained Ferrum.LecBridge.exe.
    pub helper_executable: PathBuf,
    /// Selected LE3 root, normally the directory containing Binaries/Win64.
    pub game_root: PathBuf,
    /// Writable Ferrum-owned cache directory for the Oodle DLL copied by LEC.
    pub oodle_cache: PathBuf,
    /// Optional WINEPREFIX for ordinary Wine runners.
    pub wine_prefix: Option<PathBuf>,
    /// Proton's compatdata directory. This must be Ferrum-owned, not the game's prefix.
    pub steam_compat_data_path: Option<PathBuf>,
    /// Steam installation root required by Proton when run outside the client.
    pub steam_client_install_path: Option<PathBuf>,
}

impl WineLecPackageCodec {
    pub fn new(runner: impl Into<PathBuf>, helper_executable: impl Into<PathBuf>,
        game_root: impl Into<PathBuf>, oodle_cache: impl Into<PathBuf>) -> Self {
        Self {
            runner: runner.into(),
            runner_args: Vec::new(),
            helper_executable: helper_executable.into(),
            game_root: game_root.into(),
            oodle_cache: oodle_cache.into(),
            wine_prefix: None,
            steam_compat_data_path: None,
            steam_client_install_path: None,
        }
    }

    /// Build an adapter using the Proton tool Steam selected for Legendary Edition.
    /// The supplied compatdata path is Ferrum-owned and intentionally separate
    /// from the game's existing Steam prefix used only for read-only discovery.
    pub fn from_steam_selection(
        selection: &crate::proton::SteamProtonSelection,
        helper_executable: impl Into<PathBuf>,
        game_root: impl Into<PathBuf>,
        oodle_cache: impl Into<PathBuf>,
        ferrum_compat_data_path: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let compat_data = ferrum_compat_data_path.into();
        if compat_data.starts_with(&selection.compat_data_path) || selection.compat_data_path.starts_with(&compat_data) {
            return Err("Ferrum Proton compatdata must be separate from the game's Steam compatdata directory".into());
        }
        fs::create_dir_all(&compat_data)
            .map_err(|error| format!("cannot create Ferrum-owned Proton compatdata directory {}: {error}", compat_data.display()))?;
        let compat_data = compat_data.canonicalize()
            .map_err(|error| format!("cannot resolve Ferrum Proton compatdata directory: {error}"))?;
        if let Ok(game_prefix) = selection.compat_data_path.canonicalize() {
            if compat_data == game_prefix || compat_data.starts_with(&game_prefix) || game_prefix.starts_with(&compat_data) {
                return Err("Ferrum Proton compatdata resolves to a path overlapping the game's Steam compatdata directory".into());
            }
        }
        let mut codec = Self::new(&selection.proton_executable, helper_executable, game_root, oodle_cache);
        codec.runner_args.push(OsString::from("run"));
        codec.steam_compat_data_path = Some(compat_data);
        codec.steam_client_install_path = Some(selection.steam_root.clone());
        Ok(codec)
    }

    /// Locate the bridge bundled beside the Ferrum module executable.
    pub fn from_module_executable(
        runner: impl Into<PathBuf>,
        module_executable: &std::path::Path,
        game_root: impl Into<PathBuf>,
        oodle_cache: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let directory = module_executable.parent()
            .ok_or_else(|| "Ferrum module executable has no parent directory".to_string())?;
        let helper = directory.join("Ferrum.LecBridge.exe");
        if !helper.is_file() {
            return Err(format!("bundled LEC bridge is missing: {}", helper.display()));
        }
        Ok(Self::new(runner, helper, game_root, oodle_cache))
    }

    fn workspace(&self) -> Result<PathBuf, String> {
        for _ in 0..128 {
            let id = WORKSPACE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("ferrum-lec-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("cannot create LEC workspace {}: {error}", path.display())),
            }
        }
        Err("could not allocate a unique LEC workspace".into())
    }

    /// Run the pinned Legendary Explorer TOCCreator against an unpublished LMP staging tree.
    /// The selected LE3 source is never modified; targets overlapping it are rejected.
    pub fn run_milan_autotoc(&self, target_root: &Path) -> Result<(), String> {
        if !self.helper_executable.is_file() {
            return Err(format!("LEC bridge executable is missing: {}", self.helper_executable.display()));
        }
        if !self.runner.is_file() && self.runner.to_string_lossy().contains('/') {
            return Err(format!("Wine/Proton runner is missing: {}", self.runner.display()));
        }
        let target = target_root.canonicalize()
            .map_err(|e| format!("cannot resolve staged LMP target: {e}"))?;
        let target_meta = fs::symlink_metadata(&target)
            .map_err(|e| format!("cannot inspect staged LMP target: {e}"))?;
        if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
            return Err("staged LMP target must be a real directory".into());
        }
        let game = self.game_root.canonicalize()
            .map_err(|e| format!("cannot resolve protected LE3 source: {e}"))?;
        if target == game || target.starts_with(&game) || game.starts_with(&target) {
            return Err("refusing to run AutoTOC on a target that overlaps the original LE3 installation".into());
        }

        let mut command = Command::new(&self.runner);
        command.args(&self.runner_args)
            .arg(&self.helper_executable)
            .arg("autotoc")
            .arg("--target-root")
            .arg(&target);
        if let Some(prefix) = &self.wine_prefix {
            command.env("WINEPREFIX", prefix);
        }
        if let Some(path) = &self.steam_compat_data_path {
            command.env("STEAM_COMPAT_DATA_PATH", path)
                .env("STEAM_COMPAT_APP_ID", crate::proton::LMP_GAME_APP_ID)
                .env("SteamAppId", crate::proton::LMP_GAME_APP_ID);
        }
        if let Some(path) = &self.steam_client_install_path {
            command.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", path);
        }

        let output = command.output().map_err(|e| format!(
            "could not start LEC AutoTOC through {}: {e}", self.runner.display()
        ))?;
        if !output.status.success() {
            return Err(format!(
                "LEC AutoTOC failed ({}): {}{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout),
            ));
        }
        if !String::from_utf8_lossy(&output.stdout).contains("OK TOC") {
            return Err("LEC AutoTOC exited successfully without its completion marker".into());
        }
        Ok(())
    }

    /// Run the ME3Tweaks-compatible LMP linker-patch merge against the unpublished staging tree.
    /// The LEC bridge validates every source package and original export, then returns
    /// only relative paths of files it created beneath the staging root.
    pub fn run_lmp_linker_patch_merge(&self, target_root: &Path) -> Result<Vec<String>, String> {
        if !self.helper_executable.is_file() {
            return Err(format!("LEC bridge executable is missing: {}", self.helper_executable.display()));
        }
        if !self.runner.is_file() && self.runner.to_string_lossy().contains('/') {
            return Err(format!("Wine/Proton runner is missing: {}", self.runner.display()));
        }

        let target = target_root.canonicalize()
            .map_err(|error| format!("cannot resolve staged LMP linker-patch target: {error}"))?;
        let target_metadata = fs::symlink_metadata(&target)
            .map_err(|error| format!("cannot inspect staged linker-patch target: {error}"))?;
        if target_metadata.file_type().is_symlink() || !target_metadata.is_dir() {
            return Err("staged linker-patch target must be a real directory".into());
        }
        let game = self.game_root.canonicalize()
            .map_err(|error| format!("cannot resolve protected LE3 source for linker patches: {error}"))?;
        if target == game || target.starts_with(&game) || game.starts_with(&target) {
            return Err("refusing to run linker-patch merge on a target that overlaps the original LE3 installation".into());
        }

        let mut command = Command::new(&self.runner);
        command.args(&self.runner_args)
            .arg(&self.helper_executable)
            .arg("linker-patch-merge")
            .arg("--target-root").arg(&target)
            .arg("--game-root").arg(&game)
            .arg("--oodle-cache").arg(&self.oodle_cache);
        if let Some(prefix) = &self.wine_prefix {
            command.env("WINEPREFIX", prefix);
        }
        if let Some(path) = &self.steam_compat_data_path {
            command.env("STEAM_COMPAT_DATA_PATH", path)
                .env("STEAM_COMPAT_APP_ID", crate::proton::LMP_GAME_APP_ID)
                .env("SteamAppId", crate::proton::LMP_GAME_APP_ID);
        }
        if let Some(path) = &self.steam_client_install_path {
            command.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", path);
        }

        let output = command.output().map_err(|error| format!(
            "could not start LEC linker-patch merge through {}: {error}", self.runner.display()
        ))?;
        if !output.status.success() {
            return Err(format!(
                "LMP linker-patch merge failed ({}): {}{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout),
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let payload = stdout.lines()
            .find_map(|line| line.strip_prefix("FERRUM_LINKER_PATCH_FILES="))
            .ok_or_else(|| format!(
                "LEC linker-patch merge exited successfully without its file-list marker: {stdout}"
            ))?;
        let files: Vec<String> = serde_json::from_str(payload)
            .map_err(|error| format!("LEC linker-patch merge returned an invalid file list: {error}"))?;
        for relative in &files {
            let relative_path = crate::validate_relative_path(relative)
                .map_err(|error| format!("LEC linker-patch merge returned an unsafe path: {error}"))?;
            let file_path = target.join(relative_path);
            let metadata = fs::symlink_metadata(&file_path)
                .map_err(|error| format!("LEC linker-patch merge output is missing ({relative}): {error}"))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(format!("LEC linker-patch merge output is not a regular file: {relative}"));
            }
        }
        Ok(files)
    }

    fn invoke_tlk_decode(&self, compressed: &[u8]) -> Result<Vec<u8>, String> {
        if !self.helper_executable.is_file() {
            return Err(format!("LEC bridge executable is missing: {}", self.helper_executable.display()));
        }
        if !self.runner.is_file() && self.runner.to_string_lossy().contains('/') {
            return Err(format!("Wine/Proton runner is missing: {}", self.runner.display()));
        }
        let workspace = self.workspace()?;
        let result = (|| -> Result<Vec<u8>, String> {
            let input_path = workspace.join("input.tlk");
            let output_path = workspace.join("output.tlk.xml");
            let mut input_file = OpenOptions::new().write(true).create_new(true).open(&input_path)
                .map_err(|e| format!("cannot create LEC TLK input: {e}"))?;
            input_file.write_all(compressed).map_err(|e| format!("cannot write LEC TLK input: {e}"))?;
            input_file.sync_all().map_err(|e| format!("cannot sync LEC TLK input: {e}"))?;
            drop(input_file);

            let mut command = Command::new(&self.runner);
            command.args(&self.runner_args)
                .arg(&self.helper_executable)
                .arg("tlk-decode")
                .arg("--input").arg(&input_path)
                .arg("--output").arg(&output_path);
            if let Some(prefix) = &self.wine_prefix {
                command.env("WINEPREFIX", prefix);
            }
            if let Some(path) = &self.steam_compat_data_path {
                command.env("STEAM_COMPAT_DATA_PATH", path)
                    .env("STEAM_COMPAT_APP_ID", crate::proton::LMP_GAME_APP_ID)
                    .env("SteamAppId", crate::proton::LMP_GAME_APP_ID);
            }
            if let Some(path) = &self.steam_client_install_path {
                command.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", path);
            }

            let output = command.output().map_err(|e| format!(
                "could not start LEC TLK decoder through {}: {e}", self.runner.display()
            ))?;
            if !output.status.success() {
                return Err(format!(
                    "LEC TLK decoder failed ({}): {}{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr),
                    String::from_utf8_lossy(&output.stdout),
                ));
            }
            let metadata = fs::symlink_metadata(&output_path)
                .map_err(|e| format!("LEC TLK decoder reported success without output: {e}"))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 {
                return Err("LEC TLK decoder produced an empty or non-regular output".into());
            }
            fs::read(&output_path).map_err(|e| format!("cannot read LEC TLK XML output: {e}"))
        })();
        let _ = fs::remove_dir_all(&workspace);
        result
    }

    fn invoke_tlk_encode(&self, xml: &[u8]) -> Result<Vec<u8>, String> {
        if !self.helper_executable.is_file() {
            return Err(format!("LEC bridge executable is missing: {}", self.helper_executable.display()));
        }
        if !self.runner.is_file() && self.runner.to_string_lossy().contains('/') {
            return Err(format!("Wine/Proton runner is missing: {}", self.runner.display()));
        }
        let workspace = self.workspace()?;
        let result = (|| -> Result<Vec<u8>, String> {
            let input_path = workspace.join("input.tlk.xml");
            let output_path = workspace.join("output.tlk");
            let mut input_file = OpenOptions::new().write(true).create_new(true).open(&input_path)
                .map_err(|e| format!("cannot create LEC TLK XML input: {e}"))?;
            input_file.write_all(xml).map_err(|e| format!("cannot write LEC TLK XML input: {e}"))?;
            input_file.sync_all().map_err(|e| format!("cannot sync LEC TLK XML input: {e}"))?;
            drop(input_file);

            let mut command = Command::new(&self.runner);
            command.args(&self.runner_args)
                .arg(&self.helper_executable)
                .arg("tlk-encode")
                .arg("--input").arg(&input_path)
                .arg("--output").arg(&output_path);
            if let Some(prefix) = &self.wine_prefix {
                command.env("WINEPREFIX", prefix);
            }
            if let Some(path) = &self.steam_compat_data_path {
                command.env("STEAM_COMPAT_DATA_PATH", path)
                    .env("STEAM_COMPAT_APP_ID", crate::proton::LMP_GAME_APP_ID)
                    .env("SteamAppId", crate::proton::LMP_GAME_APP_ID);
            }
            if let Some(path) = &self.steam_client_install_path {
                command.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", path);
            }

            let output = command.output().map_err(|e| format!(
                "could not start LEC TLK encoder through {}: {e}", self.runner.display()
            ))?;
            if !output.status.success() {
                return Err(format!(
                    "LEC TLK encoder failed ({}): {}{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr),
                    String::from_utf8_lossy(&output.stdout),
                ));
            }
            let metadata = fs::symlink_metadata(&output_path)
                .map_err(|e| format!("LEC TLK encoder reported success without output: {e}"))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 {
                return Err("LEC TLK encoder produced an empty or non-regular output".into());
            }
            fs::read(&output_path).map_err(|e| format!("cannot read LEC TLK output: {e}"))
        })();
        let _ = fs::remove_dir_all(&workspace);
        result
    }

    fn invoke(&self, operation: &str, package_path: &str, input: &[u8], compress: Option<bool>) -> Result<Vec<u8>, String> {
        let relative = validate_relative_path(package_path)
            .map_err(|error| format!("invalid package path for LEC: {error}"))?;
        if !self.helper_executable.is_file() {
            return Err(format!("LEC bridge executable is missing: {}", self.helper_executable.display()));
        }
        if !self.runner.is_file() && self.runner.to_string_lossy().contains('/') {
            return Err(format!("Wine/Proton runner is missing: {}", self.runner.display()));
        }

        let workspace = self.workspace()?;
        let result = (|| -> Result<Vec<u8>, String> {
            let input_path = workspace.join("input.package");
            let output_path = workspace.join("output.package");
            let mut input_file = OpenOptions::new().write(true).create_new(true).open(&input_path)
                .map_err(|e| format!("cannot create LEC input file: {e}"))?;
            input_file.write_all(input).map_err(|e| format!("cannot write LEC input: {e}"))?;
            input_file.sync_all().map_err(|e| format!("cannot sync LEC input: {e}"))?;
            drop(input_file);
            fs::create_dir_all(&self.oodle_cache)
                .map_err(|e| format!("cannot create LEC Oodle cache: {e}"))?;

            let mut command = Command::new(&self.runner);
            command.args(&self.runner_args)
                .arg(&self.helper_executable)
                .arg(operation)
                .arg("--package-path").arg(relative.to_string_lossy().as_ref())
                .arg("--input").arg(&input_path)
                .arg("--output").arg(&output_path)
                .arg("--game-root").arg(&self.game_root)
                .arg("--oodle-cache").arg(&self.oodle_cache);
            if let Some(compress) = compress {
                command.arg("--compress").arg(if compress { "true" } else { "false" });
            }
            if let Some(prefix) = &self.wine_prefix {
                command.env("WINEPREFIX", prefix);
            }
            if let Some(path) = &self.steam_compat_data_path {
                command.env("STEAM_COMPAT_DATA_PATH", path)
                    .env("STEAM_COMPAT_APP_ID", crate::proton::LMP_GAME_APP_ID)
                    .env("SteamAppId", crate::proton::LMP_GAME_APP_ID);
            }
            if let Some(path) = &self.steam_client_install_path {
                command.env("STEAM_COMPAT_CLIENT_INSTALL_PATH", path);
            }

            let output = command.output().map_err(|e| format!(
                "could not start LEC bridge through {}: {e}", self.runner.display()
            ))?;
            if !output.status.success() {
                return Err(format!(
                    "LEC bridge {operation} failed ({}): {}{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr),
                    String::from_utf8_lossy(&output.stdout),
                ));
            }
            let metadata = fs::symlink_metadata(&output_path)
                .map_err(|e| format!("LEC bridge reported success without an output file: {e}"))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 {
                return Err("LEC bridge produced an empty or non-regular package output".into());
            }
            fs::read(&output_path).map_err(|e| format!("cannot read LEC output: {e}"))
        })();
        let _ = fs::remove_dir_all(&workspace);
        result
    }
}

impl MilanPackageCodec for WineLecPackageCodec {
    fn decompress_package(&self, package_path: &str, compressed: &[u8]) -> Result<Vec<u8>, String> {
        self.invoke("decompress", package_path, compressed, None)
    }

    fn serialize_package(&self, package_path: &str, decompressed: &[u8], compress: bool) -> Result<Vec<u8>, String> {
        self.invoke("serialize", package_path, decompressed, Some(compress))
    }

    fn decode_tlk(&self, compressed: &[u8]) -> Result<Vec<crate::tlk::TlkXmlEntry>, String> {
        let xml = self.invoke_tlk_decode(compressed)?;
        crate::tlk::parse_tlk_xml_v1(&xml)
    }

    fn encode_tlk(&self, entries: &[crate::tlk::TlkXmlEntry]) -> Result<Vec<u8>, String> {
        let xml = crate::tlk::serialize_tlk_xml_v1(entries);
        self.invoke_tlk_encode(&xml)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, time::{SystemTime, UNIX_EPOCH}};

    #[test]
    fn autotoc_runs_only_on_a_separate_staged_target() {
        let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!("ferrum-lec-autotoc-{}-{nonce}",std::process::id()));
        let game=root.join("game");
        let target=root.join("staging");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&target).unwrap();
        let runner=root.join("fake-wine");
        let helper=root.join("Ferrum.LecBridge.exe");
        fs::write(&helper,b"fake helper").unwrap();
        fs::write(&runner,"#!/bin/sh\n[ \"$2\" = autotoc ] || exit 3\nprintf 'OK TOC\\n'\n").unwrap();
        let mut permissions=fs::metadata(&runner).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&runner,permissions).unwrap();

        let codec=WineLecPackageCodec::new(&runner,&helper,&game,root.join("cache"));
        codec.run_milan_autotoc(&target).unwrap();
        let error=codec.run_milan_autotoc(&game).unwrap_err();
        assert!(error.contains("overlaps the original LE3 installation"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wine_adapter_passes_package_operation_and_round_trips_files() {
        let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!("ferrum-lec-adapter-{}-{nonce}",std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let runner=root.join("fake-wine");
        let helper=root.join("Ferrum.LecBridge.exe");
        let game=root.join("game");
        let cache=root.join("cache");
        fs::write(&helper,b"fake helper").unwrap();
        let script=r#"#!/bin/sh
shift
operation="$1"
shift
while [ "$#" -gt 0 ]; do
  case "$1" in
    --input) input="$2"; shift 2 ;;
    --output) output="$2"; shift 2 ;;
    --compress) compress="$2"; shift 2 ;;
    *) shift 2 ;;
  esac
done
cp "$input" "$output"
"#;
        fs::write(&runner,script).unwrap();
        let mut permissions=fs::metadata(&runner).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&runner,permissions).unwrap();
        let codec=WineLecPackageCodec::new(&runner,&helper,&game,&cache);
        assert_eq!(codec.decompress_package("BioGame/Test.pcc",b"package").unwrap(),b"package");
        assert_eq!(codec.serialize_package("BioGame/Test.pcc",b"patched",true).unwrap(),b"patched");
        assert!(codec.decompress_package("../outside.pcc",b"x").is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
