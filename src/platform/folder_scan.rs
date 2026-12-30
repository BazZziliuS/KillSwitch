//! Finds every program in a folder and its subfolders, and notices when that set may have changed.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FindCloseChangeNotification, FindFirstChangeNotificationW,
    FindNextChangeNotification,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// Sorted, with links resolved: Windows identifies a running program by its real path.
    pub programs: Vec<PathBuf>,
    /// The folder itself does not exist.
    pub missing: bool,
    /// Some folder could not be read, so programs may be absent from the list.
    pub incomplete: bool,
}

/// Lets an elevated process list folders such as `C:\Program Files\WindowsApps`, whose permissions leave administrators
/// out. Reading for backup is what the privilege is for; without it such folders are reported as incomplete.
pub fn allow_protected_folders() {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_err() {
            return;
        }
        let mut entry = LUID_AND_ATTRIBUTES { Attributes: SE_PRIVILEGE_ENABLED, ..Default::default() };
        if LookupPrivilegeValueW(PCWSTR::null(), SE_BACKUP_NAME, &mut entry.Luid).is_ok() {
            let privileges = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [entry] };
            let _ = AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None);
        }
        let _ = CloseHandle(token);
    }
}

/// `None` when cancelled. Junctions and links are followed, because Windows keeps apps installed on another drive behind
/// them; each real folder is read once, so loops end.
pub fn programs(folder: &Path, cancel: &AtomicBool) -> Option<Found> {
    let root = match std::fs::canonicalize(folder) {
        Ok(root) => plain(root),
        Err(error) => {
            let missing = error.kind() == ErrorKind::NotFound;
            return Some(Found { missing, incomplete: !missing, ..Found::default() });
        }
    };
    let mut found = Found::default();
    let mut seen = HashSet::from([root.clone()]);
    let mut pending = vec![root];
    while let Some(dir) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if is_windows_path(&dir) {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                found.incomplete |= error.kind() != ErrorKind::NotFound;
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                found.incomplete = true;
                continue;
            };
            let Ok(kind) = entry.file_type() else { continue };
            let (path, is_dir) = if kind.is_symlink() {
                // A link leading nowhere hides no program.
                let Ok(target) = std::fs::canonicalize(entry.path()) else { continue };
                let is_dir = target.is_dir();
                (plain(target), is_dir)
            } else {
                (entry.path(), kind.is_dir())
            };
            if is_dir {
                if seen.insert(path.clone()) {
                    pending.push(path);
                }
            // An empty .exe is a Store launch alias: the program it starts has a file of its own.
            } else if is_program(&path) && (kind.is_symlink() || entry.metadata().map_or(true, |data| data.len() > 0)) {
                found.programs.push(path);
            }
        }
    }
    found.programs.sort();
    found.programs.dedup();
    Some(found)
}

fn is_program(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

/// Drops the `\\?\` prefix that resolving a path adds.
pub fn plain(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{share}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

/// Windows' own components carry DNS, DHCP and the VPN itself, so folder rules leave them alone.
pub fn is_windows_path(path: &Path) -> bool {
    std::env::var_os("SystemRoot").is_some_and(|root| is_inside(path, Path::new(&root)))
}

fn is_inside(path: &Path, folder: &Path) -> bool {
    let (path, folder) = (path.to_string_lossy().to_lowercase(), folder.to_string_lossy().to_lowercase());
    path.strip_prefix(folder.trim_end_matches('\\')).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

/// Signals when files or folders are added, renamed or removed anywhere under a folder.
pub struct ChangeWatch(HANDLE);

impl ChangeWatch {
    pub fn new(folder: &Path) -> Option<Self> {
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
        unsafe { FindFirstChangeNotificationW(&HSTRING::from(folder.as_os_str()), true, filter) }.ok().map(Self)
    }

    /// Whether anything changed since the last call. An error means the folder can no longer be watched.
    pub fn changed(&self) -> windows::core::Result<bool> {
        if unsafe { WaitForSingleObject(self.0, 0) } != WAIT_OBJECT_0 {
            return Ok(false);
        }
        unsafe { FindNextChangeNotification(self.0) }.map(|()| true)
    }
}

impl Drop for ChangeWatch {
    fn drop(&mut self) {
        unsafe {
            let _ = FindCloseChangeNotification(self.0);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A folder of its own for one test, removed afterwards.
    pub struct TempFolder(pub PathBuf);

    impl TempFolder {
        pub fn new(name: &str) -> Self {
            let folder = std::env::temp_dir().join(format!("KillSwitch-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).unwrap();
            Self(plain(std::fs::canonicalize(folder).unwrap()))
        }

        pub fn file(&self, path: &str, content: &str) -> PathBuf {
            let file = self.0.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, content).unwrap();
            file
        }
    }

    impl Drop for TempFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scan(folder: &Path) -> Found {
        programs(folder, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn finds_programs_in_every_subfolder() {
        let folder = TempFolder::new("scan");
        let top = folder.file("chrome.exe", "x");
        let deep = folder.file(r"Vendor.App_1.0_x64\app\ChatGPT.EXE", "x");
        folder.file("readme.txt", "x");
        folder.file("alias.exe", "");
        let found = scan(&folder.0);
        assert_eq!(found.programs, {
            let mut expected = [top, deep];
            expected.sort();
            expected
        });
        assert!(!found.missing && !found.incomplete);
    }

    #[test]
    fn junctions_are_resolved_and_loops_end() {
        let (folder, other) = (TempFolder::new("junction"), TempFolder::new("junction-target"));
        let real = other.file("chat.exe", "x");
        for (link, target) in [("elsewhere", &other.0), ("loop", &folder.0)] {
            let status = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(folder.0.join(link)).arg(target).output().unwrap();
            assert!(status.status.success());
        }
        assert_eq!(scan(&folder.0).programs, [real]);
    }

    #[test]
    fn a_missing_folder_is_reported() {
        let found = scan(Path::new(r"C:\no such folder\at all"));
        assert!(found.missing && !found.incomplete && found.programs.is_empty());
    }

    #[test]
    fn a_cancelled_scan_returns_nothing() {
        let folder = TempFolder::new("cancel");
        assert_eq!(programs(&folder.0, &AtomicBool::new(true)), None);
    }

    #[test]
    fn windows_folder_is_recognized_by_whole_names() {
        assert!(is_inside(Path::new(r"C:\WINDOWS\System32\svchost.exe"), Path::new(r"C:\Windows")));
        assert!(is_inside(Path::new(r"C:\Windows"), Path::new(r"C:\Windows\")));
        assert!(!is_inside(Path::new(r"C:\WindowsApps\chat.exe"), Path::new(r"C:\Windows")));
        assert!(!is_inside(Path::new(r"C:\Program Files\WindowsApps\chat.exe"), Path::new(r"C:\Windows")));
    }

    #[test]
    fn resolved_paths_lose_their_prefix() {
        assert_eq!(plain(r"\\?\C:\a\b.exe".into()), Path::new(r"C:\a\b.exe"));
        assert_eq!(plain(r"\\?\UNC\server\share".into()), Path::new(r"\\server\share"));
        assert_eq!(plain(r"C:\a".into()), Path::new(r"C:\a"));
    }

    #[test]
    fn a_new_file_deep_inside_is_noticed() {
        let folder = TempFolder::new("watch");
        folder.file(r"a\b\old.exe", "x");
        let watch = ChangeWatch::new(&folder.0).unwrap();
        assert!(!watch.changed().unwrap());
        folder.file(r"a\b\new.exe", "x");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !watch.changed().unwrap() {
            assert!(Instant::now() < deadline, "no notification");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
