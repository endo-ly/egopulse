//! 検査済みパスに固定したファイル操作。
//!
//! 検査と操作の間にパスの要素が symlink へ差し替えられても、検査した場所の外へ
//! 到達しないことを保証する。

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

/// 途中のディレクトリを開くフラグ。Linux では検索権限だけで足りる `O_PATH` を使う。
#[cfg(target_os = "linux")]
const TRAVERSE_FLAGS: OFlags = OFlags::PATH;
#[cfg(not(target_os = "linux"))]
const TRAVERSE_FLAGS: OFlags = OFlags::RDONLY;

/// `path_guard` の検査に合格した、symlink を含まない正規パス。
///
/// 操作のたびにルートから 1 要素ずつ symlink をたどらずに開く。正規パスに symlink は
/// ないため、途中で見つかった symlink は検査後の差し替えであり、エラーになる。
#[derive(Debug, Clone)]
pub(crate) struct CheckedPath(PathBuf);

impl CheckedPath {
    /// `canonical` は検査に合格した正規化済みの絶対パスでなければならない。
    pub(crate) fn new(canonical: PathBuf) -> Self {
        Self(canonical)
    }

    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }

    /// 既存のファイルを読み取り用に開く。
    pub(crate) fn open(&self) -> io::Result<File> {
        self.open_leaf(OFlags::RDONLY, Missing::Fail)
    }

    /// 空のファイルを書き込み用に開く。ファイルと親ディレクトリは必要に応じて作る。
    pub(crate) fn create(&self) -> io::Result<File> {
        self.open_leaf(
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC,
            Missing::CreateDirs,
        )
    }

    /// ディレクトリ直下の名前と、それがディレクトリかどうかを返す。
    pub(crate) fn read_dir(&self) -> io::Result<Vec<(OsString, bool)>> {
        use std::os::unix::ffi::OsStrExt;

        let parent = open_dir(&self.0, Missing::Fail)?;
        let dir = rustix::fs::openat(
            &parent,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut entries = Vec::new();
        for entry in Dir::read_from(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let file_type = match entry.file_type() {
                FileType::Unknown => rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map_or(FileType::Unknown, |stat| {
                        FileType::from_raw_mode(stat.st_mode)
                    }),
                known => known,
            };
            entries.push((
                OsStr::from_bytes(name.to_bytes()).to_os_string(),
                file_type == FileType::Directory,
            ));
        }
        Ok(entries)
    }

    /// 通常ファイルだけを開く。FIFO の相手待ちで止まらないよう `NONBLOCK` で開き、
    /// 種別は差し替えの影響を受けない fd に対して検査する。
    fn open_leaf(&self, flags: OFlags, missing: Missing) -> io::Result<File> {
        let (Some(parent), Some(name)) = (self.0.parent(), self.0.file_name()) else {
            return Err(Errno::ISDIR.into());
        };
        let parent = open_dir(parent, missing)?;
        let file = rustix::fs::openat(
            &parent,
            name,
            flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o666),
        )?;
        let file = File::from(file);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    Fail,
    CreateDirs,
}

fn open_dir(path: &Path, missing: Missing) -> io::Result<OwnedFd> {
    let flags = TRAVERSE_FLAGS | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = rustix::fs::openat(CWD, "/", flags, Mode::empty())?;
    for component in path.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(Errno::INVAL.into()),
        };
        dir = match rustix::fs::openat(&dir, name, flags, Mode::empty()) {
            Err(Errno::NOENT) if missing == Missing::CreateDirs => {
                match rustix::fs::mkdirat(&dir, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                rustix::fs::openat(&dir, name, flags, Mode::empty())?
            }
            result => result?,
        };
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::fs::symlink;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = std::fs::canonicalize(dir.path()).expect("canonical root");
            std::fs::create_dir_all(root.join("open/sub")).expect("open dir");
            std::fs::write(root.join("open/sub/file"), "allowed").expect("allowed file");
            std::fs::create_dir_all(root.join("protected")).expect("protected dir");
            std::fs::write(root.join("protected/file"), "secret").expect("protected file");
            Self { _dir: dir, root }
        }

        fn checked(&self, relative: &str) -> CheckedPath {
            CheckedPath::new(self.root.join(relative))
        }

        /// 検査後に、途中のディレクトリを保護領域への symlink に差し替える。
        fn swap_parent(&self) {
            std::fs::rename(self.root.join("open/sub"), self.root.join("moved")).expect("rename");
            symlink(self.root.join("protected"), self.root.join("open/sub")).expect("symlink");
        }
    }

    #[test]
    fn operations_stay_on_the_checked_path() {
        // Arrange
        let fixture = Fixture::new();

        // Act
        let mut content = String::new();
        fixture
            .checked("open/sub/file")
            .open()
            .expect("open")
            .read_to_string(&mut content)
            .expect("read");
        for text in ["long first content", "short"] {
            fixture
                .checked("open/new/deep/file")
                .create()
                .expect("create")
                .write_all(text.as_bytes())
                .expect("write");
        }
        let mut entries = fixture.checked("open").read_dir().expect("read dir");
        entries.sort();

        // Assert
        assert_eq!(content, "allowed");
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("open/new/deep/file")).expect("written"),
            "short"
        );
        assert_eq!(
            entries,
            vec![(OsString::from("new"), true), (OsString::from("sub"), true)]
        );
    }

    #[test]
    fn operations_fail_when_a_parent_becomes_a_symlink() {
        // Arrange
        let fixture = Fixture::new();
        let file = fixture.checked("open/sub/file");
        let nested = fixture.checked("open/sub/new/file");
        let directory = fixture.checked("open/sub");
        fixture.swap_parent();

        // Act / Assert
        assert!(file.open().is_err());
        assert!(file.create().is_err());
        assert!(nested.create().is_err());
        assert!(directory.read_dir().is_err());
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("protected/file")).expect("protected"),
            "secret"
        );
        assert!(!fixture.root.join("protected/new").exists());
    }

    #[test]
    fn fifo_is_rejected_without_blocking() {
        // Arrange: no process holds the other end, so a blocking open would hang.
        let fixture = Fixture::new();
        let fifo = fixture.checked("open/fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(fifo.as_path())
            .status()
            .expect("run mkfifo");
        assert!(status.success());
        let (sender, receiver) = std::sync::mpsc::channel();

        // Act
        std::thread::spawn(move || {
            let _ = sender.send((fifo.open().map(drop), fifo.create().map(drop)));
        });
        let (read, write) = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("opening a fifo must not block");

        // Assert
        assert_eq!(
            read.expect_err("read side").kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(write.is_err());
    }

    #[test]
    fn operations_fail_when_the_file_becomes_a_symlink() {
        // Arrange
        let fixture = Fixture::new();
        let file = fixture.checked("open/sub/file");
        std::fs::remove_file(file.as_path()).expect("remove");
        symlink(fixture.root.join("protected/file"), file.as_path()).expect("symlink");

        // Act / Assert
        assert!(file.open().is_err());
        assert!(file.create().is_err());
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("protected/file")).expect("protected"),
            "secret"
        );
    }
}
