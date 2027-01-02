//! Small platform seam for process lifecycle and filesystem permissions.
//!
//! The engine runs on Linux, macOS and Windows. Everything that differs
//! between Unix process groups/signals/permission bits and Windows job
//! behaviour lives here so the rest of the engine stays portable.

use std::io;
use std::path::Path;
use std::process::Command;

/// Places a spawned command in its own process group so Stop can signal the
/// whole tree instead of only the direct child.
pub fn detach_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
}

/// Terminates a process group. `force` sends an immediate kill instead of a
/// graceful termination request.
pub fn terminate_process_group(pid: i32, force: bool) {
    if pid <= 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(-pid, if force { libc::SIGKILL } else { libc::SIGTERM });
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("taskkill");
        command.args(["/PID", &pid.to_string(), "/T"]);
        if force {
            command.arg("/F");
        }
        let _ = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Whether a PID still refers to a live process.
pub fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid, 0) == 0 }
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if handle.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok != 0 && code == STILL_ACTIVE
        }
    }
}

/// Whether the current process already has administrative privileges. On
/// Windows UAC handles elevation for package managers, so no `sudo` prefix is
/// used there.
pub fn is_elevated() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Whether an elevation request needs a `sudo -n` prefix. On Windows the
/// package manager raises its own UAC prompt, so commands are never wrapped in
/// `sudo`.
pub fn needs_sudo_prefix(elevation: bool) -> bool {
    #[cfg(unix)]
    {
        elevation && !is_elevated()
    }
    #[cfg(not(unix))]
    {
        let _ = elevation;
        false
    }
}

/// Marks an installed file executable where the filesystem requires it.
pub fn make_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)
            .map_err(|err| format!("Failed to read {} metadata: {err}", path.display()))?
            .permissions();
        permissions.set_mode(permissions.mode() | 0o755);
        std::fs::set_permissions(path, permissions)
            .map_err(|err| format!("Failed to make {} executable: {err}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Whether a regular file can be executed as a command.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| is_windows_executable_name(name))
    }
}

/// Windows executable extensions. Kept pure so tests can check the mapping on
/// every host platform.
pub fn is_windows_executable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".exe", ".bat", ".cmd", ".com"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// Candidate executable names for a PATH lookup. On Windows a bare command
/// such as `winget` resolves through PATHEXT (`.exe`, `.cmd`, ...); on Unix
/// the name is used as-is.
pub fn path_candidate_names(name: &str, pathext: Option<&str>) -> Vec<String> {
    #[cfg(windows)]
    {
        let mut names = vec![name.to_string()];
        let extensions = pathext
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .map(|item| item.trim())
            .filter(|item| !item.is_empty());
        if !name.contains('.') {
            for extension in extensions {
                let extension = extension.trim_start_matches('.');
                names.push(format!("{name}.{extension}"));
            }
        }
        names
    }
    #[cfg(not(windows))]
    {
        let _ = pathext;
        vec![name.to_string()]
    }
}

/// Free space at `path` in MB. Returns 0 when the platform query is not
/// available, so disk requirements are skipped rather than misreported.
pub fn free_disk_mb(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let Ok(path) = CString::new(path.to_string_lossy().as_bytes()) else {
            return 0;
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::statvfs(path.as_ptr(), &mut stat) };
        if result != 0 {
            return 0;
        }
        (stat.f_bavail as u64)
            .saturating_mul(stat.f_frsize as u64)
            .saturating_div(1024 * 1024)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::{is_windows_executable_name, path_candidate_names};

    #[test]
    fn recognizes_windows_executable_extensions() {
        assert!(is_windows_executable_name("winget.exe"));
        assert!(is_windows_executable_name("TOOL.EXE"));
        assert!(is_windows_executable_name("install.bat"));
        assert!(is_windows_executable_name("script.cmd"));
        assert!(!is_windows_executable_name("README.md"));
        assert!(!is_windows_executable_name("tool"));
    }

    #[test]
    fn resolves_bare_command_names_per_platform() {
        let names = path_candidate_names("winget", Some(".COM;.EXE;.BAT;.CMD"));
        if cfg!(windows) {
            assert!(names.contains(&"winget.exe".to_string()));
            assert!(names.contains(&"winget.cmd".to_string()));
        } else {
            assert_eq!(names, vec!["winget".to_string()]);
        }
    }
}
