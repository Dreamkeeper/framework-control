//! Windows package hints. Only a real RyzenAdj probe can establish readiness.
use crate::types::RyzenAdjStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Backend {
    PawnIo,
    WinRing,
    Other,
}

impl Backend {
    // RyzenAdj has no backend flag. The PawnIO port resolves these exports dynamically.
    // Check the executable, not leftover DLLs or modules from a previous installation.
    fn identify(image: &[u8]) -> Self {
        let contains = |needle: &[u8]| image.windows(needle.len()).any(|s| s.eq_ignore_ascii_case(needle));
        if contains(b"pawnio_open") && contains(b"pawnio_load") {
            Self::PawnIo
        } else if contains(b"WinRing0x64.dll") {
            Self::WinRing
        } else {
            Self::Other
        }
    }

    fn status(self, module: bool, pawnio: bool, legacy_driver: bool) -> RyzenAdjStatus {
        use RyzenAdjStatus::*;
        match self {
            Self::PawnIo if !module => ModuleMissing,
            Self::PawnIo if !pawnio => PawnioMissing,
            Self::PawnIo => PawnioReady,
            Self::WinRing if !legacy_driver => LegacyDriverMissing,
            _ => Ready,
        }
    }
}

#[cfg(windows)]
fn pawnio_installed() -> bool {
    use std::path::PathBuf;
    use winreg::{enums::*, RegKey};

    let machine = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(driver) = machine.open_subkey(r"SYSTEM\CurrentControlSet\Services\PawnIO") else {
        return false;
    };
    if matches!(driver.get_value::<u32, _>("Start"), Ok(4)) {
        return false;
    }
    // Match RyzenAdj's 64-bit uninstall key and Program Files fallback.
    let dir = machine
        .open_subkey_with_flags(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PawnIO",
            KEY_READ | KEY_WOW64_64KEY,
        )
        .and_then(|key| key.get_value::<String, _>("InstallLocation"))
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("ProgramFiles").map(|dir| PathBuf::from(dir).join("PawnIO")));
    dir.is_some_and(|p| p.join("PawnIOLib.dll").is_file())
}

#[cfg(windows)]
pub(super) fn inspect(exe: &std::path::Path) -> RyzenAdjStatus {
    use std::io::Read;

    let mut image = Vec::new();
    if std::fs::File::open(exe)
        .and_then(|file| file.take(1024 * 1024).read_to_end(&mut image))
        .is_err()
    {
        return RyzenAdjStatus::ProbeFailed;
    }
    let backend = Backend::identify(&image);
    backend.status(
        exe.with_file_name("RyzenSMU.bin").is_file(),
        backend == Backend::PawnIo && pawnio_installed(),
        exe.with_file_name("WinRing0x64.sys").is_file(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use RyzenAdjStatus::*;

    #[test]
    fn pawnio_requires_both_dependencies_even_after_an_in_place_upgrade() {
        let backend = Backend::identify(b"pawnio_open\0pawnio_load\0WinRing0x64.dll");
        assert_eq!(backend.status(false, true, true), ModuleMissing);
        assert_eq!(backend.status(true, false, true), PawnioMissing);
        assert_eq!(backend.status(true, true, false), PawnioReady);
    }

    #[test]
    fn pawnio_installation_does_not_convert_a_legacy_executable() {
        let legacy = Backend::identify(b"WINRING0x64.DLL");
        assert_eq!(legacy.status(true, true, false), LegacyDriverMissing);
        assert_eq!(legacy.status(false, false, true), Ready);
    }

    #[test]
    fn unknown_helpers_still_get_a_normal_probe() {
        assert_eq!(Backend::identify(b"pawnio_open").status(false, false, false), Ready);
    }
}
