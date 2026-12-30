use super::{Context, installed, set_path, unhealthy};
use bella_core::platform::Capability;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const CAPABILITY: &str = "unreal-engine";

pub(super) fn detect(_: &Context) -> Vec<Capability> {
    if !cfg!(windows) {
        return Vec::new();
    }

    // The Launcher uses Program Files by default. Local build hosts also
    // keep Unreal directly under C:\Epic Games to shorten build paths.
    let mut libraries = BTreeSet::from([PathBuf::from(r"C:\Epic Games")]);
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        libraries.insert(PathBuf::from(program_files).join("Epic Games"));
    }
    libraries
        .iter()
        .flat_map(|path| scan_library(path))
        .collect()
}

fn scan_library(path: &Path) -> Vec<Capability> {
    let Ok(entries) = path.read_dir() else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("UE_"))
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .map(|path| probe_install(&path))
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BuildVersion {
    major_version: u32,
    minor_version: u32,
    patch_version: u32,
}

fn probe_install(root: &Path) -> Capability {
    let engine = root.join("Engine");
    let version = std::fs::read(engine.join("Build/Build.version"))
        .ok()
        .and_then(|contents| {
            let json = contents.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&contents);
            serde_json::from_slice::<BuildVersion>(json).ok()
        })
        .map(|v| {
            format!(
                "{}.{}.{}",
                v.major_version, v.minor_version, v.patch_version
            )
        });

    let mut entry = match version {
        None => unhealthy(
            CAPABILITY,
            None,
            "missing or invalid Engine/Build/Build.version",
        ),
        Some(version) if !engine.join("Build/BatchFiles/Build.bat").is_file() => unhealthy(
            CAPABILITY,
            Some(version),
            "missing Unreal Windows build script",
        ),
        Some(version)
            if !engine
                .join("Binaries/DotNET/UnrealBuildTool/UnrealBuildTool.dll")
                .is_file()
                && !engine
                    .join("Source/Programs/UnrealBuildTool/UnrealBuildTool.csproj")
                    .is_file() =>
        {
            unhealthy(CAPABILITY, Some(version), "missing UnrealBuildTool")
        }
        Some(version) => installed(CAPABILITY, version),
    };
    set_path(&mut entry, root);
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::platform::CapabilityState;

    fn write(root: &Path, path: &str, contents: &[u8]) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn finds_unreal_build_versions_and_rejects_partial_installs() {
        let library = tempfile::tempdir().unwrap();
        let binary = library.path().join("UE_5.9");
        let source = library.path().join("UE_Source");
        let partial = library.path().join("UE_5.7");
        let malformed = library.path().join("UE_5.6");
        let unrelated = library.path().join("Launcher");
        for (root, version) in [(&binary, b'9'), (&source, b'8'), (&partial, b'7')] {
            let json = [
                b"\xef\xbb\xbf{\"MajorVersion\":5,\"MinorVersion\":".as_slice(),
                &[version],
                b",\"PatchVersion\":2}",
            ]
            .concat();
            write(root, "Engine/Build/Build.version", &json);
            write(root, "Engine/Build/BatchFiles/Build.bat", b"");
        }
        write(
            &binary,
            "Engine/Binaries/DotNET/UnrealBuildTool/UnrealBuildTool.dll",
            b"",
        );
        write(
            &source,
            "Engine/Source/Programs/UnrealBuildTool/UnrealBuildTool.csproj",
            b"",
        );
        write(&malformed, "Engine/Build/Build.version", b"{}");
        std::fs::create_dir(unrelated).unwrap();

        let mut capabilities = scan_library(library.path());
        capabilities.sort_by(|a, b| a.version.cmp(&b.version));
        assert_eq!(capabilities.len(), 4);
        assert_eq!(capabilities[0].state, CapabilityState::Unhealthy);
        assert_eq!(capabilities[1].version.as_deref(), Some("5.7.2"));
        assert_eq!(capabilities[1].state, CapabilityState::Unhealthy);
        assert_eq!(capabilities[2].version.as_deref(), Some("5.8.2"));
        assert_eq!(capabilities[2].state, CapabilityState::Installed);
        assert_eq!(capabilities[3].version.as_deref(), Some("5.9.2"));
        assert_eq!(capabilities[3].state, CapabilityState::Installed);
        assert_eq!(capabilities[3].attributes["path"], binary.to_string_lossy());
    }
}
