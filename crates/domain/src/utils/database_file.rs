use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::ports::database_provider::DatabaseFile;

#[derive(Debug)]
pub struct ClosedDatabaseFile {
    file: File,
    path: PathBuf,
}

impl ClosedDatabaseFile {
    pub fn open(path: &Path, format: &DatabaseFile) -> Result<Self, String> {
        let given = path;
        let path = given.canonicalize().map_err(|e| e.to_string())?;
        if !path.is_file() {
            return Err("it is not a regular file".into());
        }
        let mut file = File::open(&path).map_err(|e| e.to_string())?;
        refuse_a_file_locked_for_writing(&file)?;

        let mut magic = vec![0; format.magic.len()];
        file.seek(SeekFrom::Start(format.magic_offset))
            .map_err(|e| e.to_string())?;
        if file.read_exact(&mut magic).is_err() || magic != format.magic {
            return Err(format!("it is not a {} database", format.engine));
        }

        // DuckDB 1.2 names the log after the symlink it was opened through, 1.5 after the real file.
        for opened_as in [given, &path] {
            let mut log = opened_as.as_os_str().to_owned();
            log.push(format.log_suffix);
            let log = PathBuf::from(log);
            if log.metadata().is_ok_and(|m| m.len() > 0) {
                return Err(format!(
                    "'{}' holds changes that are not in the database file yet; open '{}' \
                     with {}, run CHECKPOINT, close it, then try again",
                    log.display(),
                    opened_as.display(),
                    format.engine
                ));
            }
        }
        Ok(Self { file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn copy_to(&self, target: &Path) -> io::Result<()> {
        let mut source = &self.file;
        source.seek(SeekFrom::Start(0))?;
        let mut copy = File::options().write(true).create_new(true).open(target)?;
        io::copy(&mut source, &mut copy)?;
        copy.sync_all()
    }
}

#[cfg(unix)]
fn refuse_a_file_locked_for_writing(file: &File) -> Result<(), String> {
    use std::os::fd::AsRawFd;

    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_RDLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } != -1 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EAGAIN) => {
            Err("another program has it open; close it there, then try again".into())
        }
        _ => Err(format!("cannot tell whether it is in use: {error}")),
    }
}

#[cfg(not(unix))]
fn refuse_a_file_locked_for_writing(_: &File) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: DatabaseFile = DatabaseFile {
        engine: "TestDB",
        name: "db.test",
        magic_offset: 2,
        magic: b"MAGIC",
        log_suffix: ".wal",
        flush_command: "true",
    };

    fn database(dir: &Path) -> PathBuf {
        let path = dir.join("mine.test");
        std::fs::write(&path, b"..MAGIC and data").unwrap();
        path
    }

    #[test]
    fn a_closed_database_is_copied_whole_and_never_over_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = ClosedDatabaseFile::open(&database(dir.path()), &FORMAT).unwrap();
        let target = dir.path().join("copy");

        source.copy_to(&target).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"..MAGIC and data");
        assert!(source.copy_to(&target).is_err());
    }

    #[test]
    fn what_is_not_a_database_of_this_engine_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "hello, this is text").unwrap();
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "").unwrap();

        for path in [&text, &empty] {
            let refused = ClosedDatabaseFile::open(path, &FORMAT).unwrap_err();
            assert!(refused.contains("not a TestDB database"), "{refused}");
        }
        assert!(ClosedDatabaseFile::open(dir.path(), &FORMAT).is_err());
        assert!(ClosedDatabaseFile::open(&dir.path().join("absent"), &FORMAT).is_err());
    }

    #[test]
    fn a_database_with_changes_left_in_its_log_is_refused_until_they_are_merged() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(dir.path());
        let log = dir.path().join("mine.test.wal");

        std::fs::write(&log, "pending").unwrap();
        let refused = ClosedDatabaseFile::open(&path, &FORMAT).unwrap_err();
        assert!(refused.contains("CHECKPOINT"), "{refused}");

        std::fs::write(&log, "").unwrap();
        ClosedDatabaseFile::open(&path, &FORMAT).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_log_left_beside_a_symlink_or_beside_its_target_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(dir.path());
        let link = dir.path().join("link.test");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        ClosedDatabaseFile::open(&link, &FORMAT).unwrap();

        for name in ["link.test.wal", "mine.test.wal"] {
            let log = dir.path().join(name);
            std::fs::write(&log, "pending").unwrap();
            let refused = ClosedDatabaseFile::open(&link, &FORMAT).unwrap_err();
            assert!(refused.contains(name), "{refused}");
            std::fs::remove_file(&log).unwrap();
        }
    }
}
