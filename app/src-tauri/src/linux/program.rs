//! A process as the program the rows name. A Windows program under Wine or Proton goes by its
//! `.exe` file name, lowercased, exactly as the Windows tracker names it, so a game played on both
//! machines lands on the same rows; its label is the same `FileDescription` Windows reads. Any other
//! program goes by its executable's file name.
use crate::tracker::Front;
use std::path::{Path, PathBuf};

pub fn front(pid: u32) -> Option<Front> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv0 = String::from_utf8_lossy(cmdline.split(|b| *b == 0).next()?).into_owned();
    if let Some(exe) = windows_name(&argv0) {
        let label = wine_path(pid, &argv0).and_then(|p| description(&p));
        return Some(Front { exe, label });
    }
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let exe = exe.file_name()?.to_string_lossy().to_lowercase();
    Some(Front { exe: windows_twin(&exe).map_or(exe, str::to_string), label: None })
}

/// Linux programs that also run on Windows, by the name the Windows tracker records, so their time
/// lands on the same rows. Steam only, so far: its client and the helper that draws its menus.
fn windows_twin(exe: &str) -> Option<&'static str> {
    match exe {
        "steam" => Some("steam.exe"),
        "steamwebhelper" => Some("steamwebhelper.exe"),
        _ => None,
    }
}

/// `S:\steamapps\common\Game\Game.exe` → `game.exe`. None for a Linux program.
fn windows_name(argv0: &str) -> Option<String> {
    let name = argv0.rsplit(['\\', '/']).next()?.to_lowercase();
    name.ends_with(".exe").then_some(name)
}

/// The Linux path of a Wine program's file: its drive letter through the prefix's `dosdevices`.
fn wine_path(pid: u32, argv0: &str) -> Option<PathBuf> {
    let path = argv0.strip_prefix(r"\\?\").unwrap_or(argv0);
    if path.starts_with('/') {
        return Some(PathBuf::from(path));
    }
    let (drive, rest) = path.split_once(':')?;
    if drive.len() != 1 {
        return None;
    }
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = environ.split(|b| *b == 0).find_map(|v| v.strip_prefix(b"WINEPREFIX="))?;
    let mut file = PathBuf::from(String::from_utf8_lossy(prefix).into_owned()).join("dosdevices").join(format!("{}:", drive.to_lowercase()));
    file.extend(rest.split('\\').filter(|p| !p.is_empty()));
    Some(file)
}

/// The product name a Windows program file carries, read as `win.rs` reads it: the first language's
/// `FileDescription`.
fn description(path: &Path) -> Option<String> {
    let map = pelite::FileMap::open(path).ok()?;
    let file = pelite::PeFile::from_bytes(&map).ok()?;
    let info = file.resources().ok()?.version_info().ok()?;
    let lang = *info.translation().first()?;
    let name = info.value(lang, "FileDescription")?;
    let name = name.trim_end_matches('\0').trim();
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::windows_name;

    #[test]
    fn a_proton_game_keeps_its_windows_name() {
        assert_eq!(windows_name(r"S:\steamapps\common\BLUE REFLECTION Quartet\BLUE REFLECTION Quartet.exe").as_deref(), Some("blue reflection quartet.exe"));
        assert_eq!(windows_name(r"\\?\S:\steamapps\common\Proton 11.0\files\share\wine/../xalia/xalia.exe").as_deref(), Some("xalia.exe"));
        assert_eq!(windows_name("/usr/bin/konsole"), None);
    }
}
