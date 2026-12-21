//! Check that an extracted entrypoint can run on this host.
//!
//! A release built for another OS or CPU extracts without error, and the
//! failure shows up only at spawn: Linux says "exec format error", while macOS
//! `posix_spawnp` falls back to `/bin/sh` on ENOEXEC and runs the ELF as a
//! shell script. The executable's own header names its OS and CPU, so read it
//! before starting anything and fail with a message that says what is wrong.

use alien_core::BinaryTarget;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Darwin,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cpu {
    X64,
    Arm64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Platform {
    pub os: Os,
    pub cpu: Cpu,
}

impl Platform {
    pub fn of_target(target: BinaryTarget) -> Self {
        match target {
            BinaryTarget::LinuxX64 => Self::new(Os::Linux, Cpu::X64),
            BinaryTarget::LinuxArm64 => Self::new(Os::Linux, Cpu::Arm64),
            BinaryTarget::DarwinArm64 => Self::new(Os::Darwin, Cpu::Arm64),
            BinaryTarget::WindowsX64 => Self::new(Os::Windows, Cpu::X64),
        }
    }

    const fn new(os: Os, cpu: Cpu) -> Self {
        Self { os, cpu }
    }

    /// `linux/arm64`, the way images name their platform.
    pub fn image_label(&self) -> String {
        let os = match self.os {
            Os::Linux => "linux",
            Os::Darwin => "darwin",
            Os::Windows => "windows",
        };
        let cpu = match self.cpu {
            Cpu::X64 => "amd64",
            Cpu::Arm64 => "arm64",
        };
        format!("{os}/{cpu}")
    }
}

/// The platforms an executable's header names. `None` for scripts and for
/// anything that is not a native executable: those cannot be judged here.
pub fn platforms_in_header(header: &[u8]) -> Option<Vec<Platform>> {
    // ELF: class byte 4, data byte 5 (1 = little endian), e_machine at 18.
    if header.starts_with(b"\x7fELF") && header.len() >= 20 && header[5] == 1 {
        let machine = u16::from_le_bytes([header[18], header[19]]);
        let cpu = match machine {
            0x3e => Cpu::X64,
            0xb7 => Cpu::Arm64,
            _ => return Some(Vec::new()),
        };
        return Some(vec![Platform::new(Os::Linux, cpu)]);
    }
    // Mach-O 64-bit little endian: cputype at 4.
    if header.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) && header.len() >= 8 {
        let cputype = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        return Some(macho_cpu(cputype).into_iter().collect());
    }
    // Universal (fat) Mach-O, big endian: nfat_arch at 4, 20-byte entries from 8.
    if header.starts_with(&[0xca, 0xfe, 0xba, 0xbe]) && header.len() >= 8 {
        let count = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
        // A Java class file shares these magic bytes; its "count" is a version.
        if count == 0 || count > 16 {
            return None;
        }
        let mut found = Vec::new();
        for entry in 0..count {
            let at = 8 + entry * 20;
            let Some(bytes) = header.get(at..at + 4) else {
                break;
            };
            let cputype = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            found.extend(macho_cpu(cputype));
        }
        return Some(found);
    }
    // PE: "MZ", e_lfanew at 0x3c, then "PE\0\0" and the machine.
    if header.starts_with(b"MZ") && header.len() >= 0x40 {
        let pe =
            u32::from_le_bytes([header[0x3c], header[0x3d], header[0x3e], header[0x3f]]) as usize;
        let signature = header.get(pe..pe + 6)?;
        if &signature[..4] != b"PE\0\0" {
            return None;
        }
        let cpu = match u16::from_le_bytes([signature[4], signature[5]]) {
            0x8664 => Cpu::X64,
            0xaa64 => Cpu::Arm64,
            _ => return Some(Vec::new()),
        };
        return Some(vec![Platform::new(Os::Windows, cpu)]);
    }
    None
}

fn macho_cpu(cputype: u32) -> Option<Platform> {
    match cputype {
        0x0100_0007 => Some(Platform::new(Os::Darwin, Cpu::X64)),
        0x0100_000c => Some(Platform::new(Os::Darwin, Cpu::Arm64)),
        _ => None,
    }
}

/// `Err(image platform)` when the file at `path` is a native executable that
/// cannot run on `host`. Scripts, missing files and unknown formats pass: the
/// spawn reports those itself.
pub fn check_runs_on(path: &Path, host: Platform) -> Result<(), String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Ok(());
    };
    let mut header = vec![0u8; 4096];
    let Ok(read) = file.read(&mut header) else {
        return Ok(());
    };
    header.truncate(read);
    match platforms_in_header(&header) {
        Some(platforms) if !platforms.contains(&host) => Err(platforms
            .first()
            .map(Platform::image_label)
            .unwrap_or_else(|| "an unsupported CPU".to_string())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elf(machine: u16) -> Vec<u8> {
        let mut h = vec![0u8; 64];
        h[..4].copy_from_slice(b"\x7fELF");
        h[4] = 2;
        h[5] = 1;
        h[18..20].copy_from_slice(&machine.to_le_bytes());
        h
    }

    fn macho(cputype: u32) -> Vec<u8> {
        let mut h = vec![0xcf, 0xfa, 0xed, 0xfe];
        h.extend(cputype.to_le_bytes());
        h.resize(32, 0);
        h
    }

    fn pe(machine: u16) -> Vec<u8> {
        let mut h = vec![0u8; 0x80];
        h[..2].copy_from_slice(b"MZ");
        h[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        h[0x40..0x44].copy_from_slice(b"PE\0\0");
        h[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
        h
    }

    const DARWIN_ARM64: Platform = Platform::new(Os::Darwin, Cpu::Arm64);
    const LINUX_ARM64: Platform = Platform::new(Os::Linux, Cpu::Arm64);
    const LINUX_X64: Platform = Platform::new(Os::Linux, Cpu::X64);

    #[test]
    fn headers_name_their_platform() {
        assert_eq!(platforms_in_header(&elf(0xb7)), Some(vec![LINUX_ARM64]));
        assert_eq!(platforms_in_header(&elf(0x3e)), Some(vec![LINUX_X64]));
        assert_eq!(
            platforms_in_header(&macho(0x0100_000c)),
            Some(vec![DARWIN_ARM64])
        );
        assert_eq!(
            platforms_in_header(&pe(0x8664)),
            Some(vec![Platform::new(Os::Windows, Cpu::X64)])
        );
        assert_eq!(platforms_in_header(b"#!/bin/sh\necho hi\n"), None);
        assert_eq!(platforms_in_header(b""), None);
    }

    #[test]
    fn a_universal_binary_lists_every_slice() {
        let mut fat = vec![0xca, 0xfe, 0xba, 0xbe];
        fat.extend(2u32.to_be_bytes());
        for cputype in [0x0100_0007u32, 0x0100_000c] {
            fat.extend(cputype.to_be_bytes());
            fat.extend([0u8; 16]);
        }
        assert_eq!(
            platforms_in_header(&fat),
            Some(vec![Platform::new(Os::Darwin, Cpu::X64), DARWIN_ARM64])
        );
        // A Java class file starts with the same four bytes.
        let java = [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0x34];
        assert_eq!(platforms_in_header(&java), None);
    }

    #[test]
    fn a_linux_elf_does_not_run_on_a_mac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent");
        std::fs::write(&path, elf(0xb7)).unwrap();
        assert_eq!(
            check_runs_on(&path, DARWIN_ARM64),
            Err("linux/arm64".to_string())
        );
        assert_eq!(check_runs_on(&path, LINUX_ARM64), Ok(()));
        // Wrong CPU, same OS.
        assert_eq!(
            check_runs_on(&path, LINUX_X64),
            Err("linux/arm64".to_string())
        );
    }

    #[test]
    fn scripts_and_missing_files_are_left_to_the_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(check_runs_on(&script, DARWIN_ARM64), Ok(()));
        assert_eq!(
            check_runs_on(&dir.path().join("missing"), DARWIN_ARM64),
            Ok(())
        );
    }
}
