//! The user's Downloads folder, and showing a saved file in File Explorer.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_Downloads, FOLDERID_Windows, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    // SAFETY: The folder id is a valid static GUID and no impersonation token is used.
    let raw = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }.ok()?;
    // SAFETY: SHGetKnownFolderPath returns a NUL-terminated allocation owned by CoTaskMem.
    let text = unsafe { raw.to_string() };
    // SAFETY: `raw` was allocated by SHGetKnownFolderPath and is released exactly once.
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    let path = PathBuf::from(text.ok()?);
    path.is_absolute().then_some(path)
}

/// The signed-in user's Downloads folder, wherever they moved it.
pub fn downloads_folder() -> Option<PathBuf> {
    known_folder(&FOLDERID_Downloads)
}

/// Opens File Explorer with `path` selected. `path` must be an existing file;
/// Windows paths cannot contain quotes, so quoting it is safe.
pub fn show_in_folder(path: &Path) -> Result<(), ()> {
    use std::os::windows::process::CommandExt;
    if !path.is_file() || path.to_string_lossy().contains('"') {
        return Err(());
    }
    let explorer = known_folder(&FOLDERID_Windows)
        .map(|windows| windows.join("explorer.exe"))
        .ok_or(())?;
    std::process::Command::new(explorer)
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .map(|_| ())
        .map_err(|_| ())
}
