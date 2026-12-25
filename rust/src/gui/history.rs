//! Per-user GUI defaults. Never persist the access key or write permissions.
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

pub(super) struct LastShare {
    pub port: u16,
    pub path: PathBuf,
    pub single: bool,
}

fn location() -> io::Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|base| base.is_absolute())
        .map(|base| base.join("LanShare").join("last-share.bin"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA"))
}

pub(super) fn load() -> Option<LastShare> {
    read_at(&location().ok()?)
}

fn read_at(file: &Path) -> Option<LastShare> {
    // Version, kind, port and byte length, followed by a lossless Windows path.
    let mut data = Vec::new();
    File::open(file)
        .ok()?
        .take(8 + u16::MAX as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    let header = data.get(..8)?;
    let bytes = &data[8..];
    let port = u16::from_le_bytes([header[4], header[5]]);
    let len = u16::from_le_bytes([header[6], header[7]]) as usize;
    if &header[..3] != b"LS\x01"
        || header[3] > 1
        || port < 1024
        || len != bytes.len()
        || len % 2 != 0
    {
        return None;
    }
    let wide: Vec<_> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let path = PathBuf::from(OsString::from_wide(&wide));
    if !path.is_absolute() || wide.contains(&0) {
        return None;
    }
    Some(LastShare {
        port,
        path,
        single: header[3] == 1,
    })
}

impl LastShare {
    // A removed file must never silently turn into a shared folder or link.
    pub fn still_valid(&self) -> bool {
        self.path.canonicalize().is_ok_and(|p| p == self.path)
            && if self.single {
                self.path.is_file()
            } else {
                self.path.is_dir()
            }
    }
}

pub(super) fn save(port: u16, path: &Path, single: bool) -> io::Result<()> {
    let file = location()?;
    fs::create_dir_all(file.parent().unwrap())?;
    write_at(&file, port, path, single)
}

fn write_at(file: &Path, port: u16, path: &Path, single: bool) -> io::Result<()> {
    let bytes: Vec<u8> = path
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect();
    let len = u16::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    // Replace the old record only after the full new record was written.
    let temp = file.with_extension(format!("{}.tmp", std::process::id()));
    let mut output = File::create_new(&temp)?;
    let result = (|| {
        output.write_all(b"LS\x01")?;
        output.write_all(&[single as u8])?;
        output.write_all(&port.to_le_bytes())?;
        output.write_all(&len.to_le_bytes())?;
        output.write_all(&bytes)?;
        drop(output);
        fs::rename(&temp, file)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_successful_file_or_directory_round_trips() {
        let dir = std::env::temp_dir().join(format!("LanShare 测试-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let record = dir.join("last-share.bin");
        let target = dir.join("资料 📂.txt");
        fs::write(&target, b"example").unwrap();
        assert!(read_at(&record).is_none());
        write_at(&record, 21000, &dir, false).unwrap();
        let folder = read_at(&record).unwrap();
        assert!(folder.still_valid() && !folder.single);
        assert_eq!((folder.port, folder.path), (21000, dir.clone()));
        let blocked = record.with_extension(format!("{}.tmp", std::process::id()));
        fs::create_dir(&blocked).unwrap();
        assert!(write_at(&record, 52001, &target, true).is_err());
        assert_eq!(read_at(&record).unwrap().port, 21000);
        fs::remove_dir(&blocked).unwrap();
        write_at(&record, 52001, &target, true).unwrap();
        let file = read_at(&record).unwrap();
        assert!(file.still_valid() && file.single);
        assert_eq!(file.port, 52001);
        assert_eq!(file.path, target);
        fs::remove_file(&target).unwrap();
        assert!(!file.still_valid());
        fs::create_dir(&target).unwrap();
        assert!(!file.still_valid());
        fs::remove_dir(&target).unwrap();
        fs::remove_file(&record).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn rejects_bad_settings_without_using_a_relative_path() {
        let file = std::env::temp_dir().join(format!("LanShare-bad-{}.bin", std::process::id()));
        File::create_new(&file)
            .unwrap()
            .write_all(b"LS\x01")
            .unwrap();
        assert!(read_at(&file).is_none());
        write_at(&file, 21000, Path::new("relative"), true).unwrap();
        assert!(read_at(&file).is_none());
        write_at(&file, 0, &file, true).unwrap();
        assert!(read_at(&file).is_none());
        fs::remove_file(&file).unwrap();
    }
}
