//! A file put in the place of another, whole or not at all.
//!
//! What is written goes to a temporary file in the directory of the
//! destination, which is synced, closed and renamed over it. An error means
//! that the destination is as it was. Which destinations are refused, and
//! what the new file has of the old one, is said at the functions that see
//! to it; `Snapshot::export_file` says it to its caller.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The number in the name of the next temporary file of this process. With
/// the number of the process it is a name no other export of this machine
/// has at the same time.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// How many names are tried, and how often an export begins again. A name is
/// taken when a process that was killed left its file and this one was given
/// its number, or when a machine or a container that counts its processes
/// apart writes to the same directory.
const TRIES: usize = 100;

/// Puts what `write` writes at `path`. On an error, of `write` or of a step
/// here, what was at `path` is untouched and the temporary file is removed,
/// unless another program has it open and Windows keeps it for that.
pub(super) fn replace(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    // The path is used several times, and the process may change its working
    // directory in between.
    let path = &std::path::absolute(path)?;
    for _ in 0..TRIES {
        let old = file_at(path)?;
        refuse_beside_a_journal(path)?;
        if old.is_some() {
            ask_to_write(path)?;
        }
        let directory = path.parent().ok_or_else(|| refusal(path, "does not name a file"))?;
        if let Some(temporary) = create_beside(path, directory, old.is_some())? {
            return put(path, directory, temporary, old.as_ref(), write);
        }
        // Another export has put its file there since.
    }
    Err(refusal(path, "is there and gone again every time an export looks"))
}

/// Writes the temporary file and puts it in the place of what is at `path`.
fn put(
    path: &Path,
    directory: &Path,
    (temporary, file): (PathBuf, File),
    old: Option<&Metadata>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let placed = fill(file, old, write)
        // Again, because writing took its time. A moment is left in which a
        // journal can still appear.
        .and_then(|()| refuse_beside_a_journal(path))
        .and_then(|()| fs::rename(&temporary, path));
    if placed.is_ok() {
        sync_directory(directory);
    } else {
        // What went wrong first is the error, whatever becomes of this.
        remove(&temporary).ok();
    }
    placed
}

fn remove(temporary: &Path) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "a temporary file that is not put in place, which this call made"
    )]
    fs::remove_file(temporary)
}

fn refusal(path: &Path, why: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, format!("{} {why}", path.display()))
}

/// What there is at `path`, which is nothing, a file or a directory.
///
/// A rename puts a file in the place of whatever has the name, so what a
/// plain write would not write over is looked for here. A link is refused,
/// since its target would stay as it was. On Windows a junction is one, and
/// so is every reparse point that stands for another name. One that stands
/// for the file itself, as a deduplicated file or one kept in the cloud
/// does, is a file like any other. A device, a pipe or a socket is refused:
/// an ordinary file would take its place. (Windows says nothing of a device
/// such as `NUL`, and its error is the refusal.)
///
/// The rename comes later, and another program can change what is there in
/// between. This is a rule about what an export is asked to replace, and no
/// defence against such a program.
fn file_at(path: &Path) -> io::Result<Option<Metadata>> {
    let there = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        there => there?,
    };
    if there.file_type().is_symlink() {
        return Err(refusal(path, "is a link, and an export does not write through one"));
    }
    if !there.is_file() && !there.is_dir() {
        return Err(refusal(path, "is not a regular file"));
    }
    Ok(Some(there))
}

/// Refuses a file this process may not write, one that is read-only
/// included, and a directory, each with the error of opening it.
///
/// On Unix this has a price: when a process closes a file, the system drops
/// every lock that process has on it, those of its SQLite connections too.
/// Nothing in the standard library asks without opening. A connection in WAL
/// mode has such a lock for as long as it is open, so this comes after
/// [`refuse_beside_a_journal`], which sees its log. Of the files SQLite has,
/// it locks the database and the `-shm` file, and no journal.
fn ask_to_write(path: &Path) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "asks whether the file to replace may be written, and writes nothing"
    )]
    OpenOptions::new().write(true).open(path).map(drop)
}

/// Refuses a destination with a write-ahead log beside it, or with a rollback
/// journal that is not empty. SQLite applies what they hold to the new file
/// when that is next opened, and shows the old database or a corrupt one.
/// They belong to another program, so they are not removed.
///
/// What they hold is not looked at, because it says too little. A connection
/// in WAL mode has a log, if an empty one, and writes to it next. One that
/// is in a transaction has a journal that can start with zeros until the
/// commit, as if it held nothing, and on Unix that commit would succeed in
/// the old file, which has no name by then. The journal that
/// `journal_mode=PERSIST` keeps starts with zeros too and is refused with
/// them. `TRUNCATE` keeps an empty one, which is in nobody's way.
fn refuse_beside_a_journal(path: &Path) -> io::Result<()> {
    for suffix in ["-wal", "-journal"] {
        let mut beside = path.as_os_str().to_owned();
        beside.push(suffix);
        let beside = Path::new(&beside);
        match fs::metadata(beside) {
            // The database has a name the system takes, or this would not be
            // asked. If it is too long with the suffix, SQLite has no such
            // file either.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidFilename) => {}
            Err(e) => return Err(e),
            Ok(file) if suffix == "-journal" && file.len() == 0 => {}
            Ok(_) => {
                return Err(refusal(
                    beside,
                    "belongs to a database that is open or was left with it",
                ));
            }
        }
    }
    Ok(())
}

/// Makes the temporary file of an export to `path`, or none if a file has
/// come to be at `path` that was not there before.
///
/// Where nothing was, the temporary file could itself be what is at `path`
/// now, and be found there unfinished: one file can have several names.
/// [`create_temporary`] keeps clear of those it can tell. The file system
/// knows them all, such as the short name `FORKLI~1.TMP` that Windows gives
/// a file with a long one, so it is asked. What is at `path` then is this
/// file or another's. A second one is made while the first still has its
/// names, and only another's is still there when the first is gone.
fn create_beside(
    path: &Path,
    directory: &Path,
    replaces: bool,
) -> io::Result<Option<(PathBuf, File)>> {
    let is_free =
        || matches!(fs::symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound);
    let first = create_temporary(path, directory, replaces)?;
    if replaces || is_free() {
        return Ok(Some(first));
    }
    let second = create_temporary(path, directory, replaces);
    drop(first.1);
    let removed = remove(&first.0);
    let second = second?;
    if removed.is_ok() && is_free() {
        return Ok(Some(second));
    }
    drop(second.1);
    remove(&second.0).ok();
    removed.map(|()| None)
}

/// Makes a file in `directory` that was not there, under a name that says
/// what it is to whoever finds it after a crash. One that `replaces` a file
/// is private until it is given the access that file has.
///
/// The name has other digits than that of `path`. A file system may take
/// two names for one that differ in case or in how an accent is written, but
/// not two that differ in a digit.
fn create_temporary(path: &Path, directory: &Path, replaces: bool) -> io::Result<(PathBuf, File)> {
    let digits = |name: &OsStr| -> Vec<u8> {
        name.as_encoded_bytes().iter().copied().filter(u8::is_ascii_digit).collect()
    };
    let taken = path.file_name().map(digits);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    limit(&mut options, replaces);
    for _ in 0..TRIES {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("forklite-export-{}-{number}.tmp", std::process::id());
        if taken == Some(digits(OsStr::new(&name))) {
            continue;
        }
        let temporary = directory.join(name);
        #[expect(clippy::disallowed_methods, reason = "the file an export is written to")]
        match options.open(&temporary) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            made => return Ok((temporary, made?)),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        format!("{TRIES} names for a temporary file are taken in {}", directory.display()),
    ))
}

/// Gives `file` its contents and the access the old file had, and syncs it,
/// which on macOS is `F_FULLFSYNC` and an error on a volume without it.
/// It is closed when this returns, so the rename is of a file that nobody
/// writes to.
fn fill(
    mut file: File,
    old: Option<&Metadata>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(old) = old {
        take_access(&file, old)?;
    }
    write(&mut file)?;
    file.sync_all()
}

/// Has a file that `replaces` another made so that nobody but its owner can
/// open it. Whoever could open it before it has the right group and mode
/// could read what is written later.
#[cfg(unix)]
fn limit(options: &mut OpenOptions, replaces: bool) {
    use std::os::unix::fs::OpenOptionsExt;
    if replaces {
        options.mode(0o600);
    }
}

/// Has a file made that nobody else can read or write until it is closed.
#[cfg(windows)]
fn limit(options: &mut OpenOptions, _replaces: bool) {
    use std::os::windows::fs::OpenOptionsExt;
    options.share_mode(0);
}

#[cfg(not(any(unix, windows)))]
fn limit(_options: &mut OpenOptions, _replaces: bool) {}

/// Gives `file` the owner, the group and the mode of the file it replaces.
///
/// A file somebody had made private would otherwise be readable by whoever
/// may read a new one. Only root gives a file away, and only to a group of
/// its own does a process give one. Without the owner the file is this
/// process's. Without the group its members get nothing, because they are
/// not the ones the mode was set for.
///
/// The standard library neither reads an access list nor says that there is
/// one. It is lost, and the group bits of the mode, which are the most the
/// list lets anybody but the owner do, become what the group may do.
#[cfg(unix)]
fn take_access(file: &File, old: &Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
    let new = file.metadata()?;
    let mut mode = old.mode() & 0o777;
    if (new.uid(), new.gid()) != (old.uid(), old.gid())
        && fchown(file, Some(old.uid()), Some(old.gid())).is_err()
        && fchown(file, None, Some(old.gid())).is_err()
    {
        mode &= !0o070;
    }
    // A file system that has one mode for all its files may refuse to set it.
    if new.mode() & 0o777 != mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Elsewhere access to a file is a list the standard library neither reads
/// nor sets, and a new file takes that of its directory.
#[cfg(not(unix))]
fn take_access(_file: &File, _old: &Metadata) -> io::Result<()> {
    Ok(())
}

/// Asks for the new name to be written to the disk too, where a directory
/// can be synced. The file is in place by now, and an error of the export
/// says that it is not, so one of this is not reported: that a file
/// outlives a loss of power is not promised.
#[cfg(unix)]
fn sync_directory(directory: &Path) {
    #[expect(clippy::disallowed_methods, reason = "syncs the directory of the exported file")]
    let opened = File::open(directory);
    opened.and_then(|directory| directory.sync_all()).ok();
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Path) {}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "these tests are of what is done to files")]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    /// An empty directory for one test, removed with what is in it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let name = format!("forklite-replace-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::remove_dir_all(&path).ok();
            fs::create_dir(&path).unwrap();
            Scratch(path)
        }

        /// The paths of what is there, but for `out.db`.
        fn others(&self) -> Vec<PathBuf> {
            let paths = fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().path());
            paths.filter(|path| !path.ends_with("out.db")).collect()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    /// A device takes a write and has nothing to sync, and Windows syncs no
    /// file that is open to be read. Put in the place of the temporary file
    /// it makes the sync fail and nothing before it.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_file_that_cannot_be_synced_is_not_put_in_place() {
        let scratch = Scratch::new("sync");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        let device = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let swapped = replace(&path, |file| {
            file.write_all(b"new")?;
            *file = File::open(device)?;
            Ok(())
        });
        assert!(swapped.is_err(), "the file was not synced");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
    }

    /// What a program that opens the old database meanwhile does.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_journal_or_a_log_that_appears_during_the_write_is_seen() {
        for suffix in ["-journal", "-wal"] {
            let scratch = Scratch::new(&format!("meanwhile{suffix}"));
            let path = scratch.0.join("out.db");
            let beside = scratch.0.join(format!("out.db{suffix}"));
            fs::write(&path, "old").unwrap();
            let error = replace(&path, |file| {
                fs::write(&beside, "changes")?;
                file.write_all(b"new")
            })
            .unwrap_err();
            assert!(error.to_string().contains(suffix), "{error}");
            // The next one is told before anything is written.
            assert!(replace(&path, |_| panic!("the export went on")).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert_eq!(scratch.others(), [beside]);
        }
    }

    /// Takes the temporary file of an export away while it is written, with
    /// `file`, which has it open, turned into another.
    fn take_away(scratch: &Scratch, file: &mut File) -> io::Result<()> {
        let [temporary] = &scratch.others()[..] else { panic!("no temporary file") };
        *file = File::create(scratch.0.join("another"))?;
        fs::remove_file(temporary)
    }

    /// A disk that is full, say.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_write_that_fails_partway_leaves_the_file_that_was_there() {
        let scratch = Scratch::new("partway");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        let error = replace(&path, |file| {
            file.write_all(b"new")?;
            Err(io::Error::other("the write"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "the write");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
    }

    /// Without the temporary file there is nothing to rename. Nobody has
    /// taken the old one away to make room for it.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_rename_that_fails_leaves_the_file_that_was_there() {
        let scratch = Scratch::new("rename");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        let error = replace(&path, |file| take_away(&scratch, file)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    /// The temporary file is taken away before the write fails, so that
    /// removing it fails too. That says nothing about the export.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn the_error_is_the_first_one_and_not_that_of_the_removal() {
        let scratch = Scratch::new("first-error");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        let error = replace(&path, |file| {
            take_away(&scratch, file)?;
            Err(io::Error::other("the write"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "the write");
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    /// Held by the tests in which it matters which number is next. The others
    /// use a few meanwhile.
    fn numbers() -> MutexGuard<'static, ()> {
        static NUMBERS: Mutex<()> = Mutex::new(());
        NUMBERS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The name the next export of this process would use, unless another
    /// test uses it first.
    fn next_name() -> String {
        format!("forklite-export-{}-{}.tmp", std::process::id(), NEXT.load(Ordering::Relaxed))
    }

    /// Exports to paths where nothing is and where the temporary file would
    /// be made, by its name, by that in other letters and by the short one
    /// Windows gives it. A reader that looks while it is written finds
    /// nothing there.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn the_temporary_file_is_never_at_the_destination() {
        let _numbers = numbers();
        let names: [fn() -> String; 3] =
            [next_name, || next_name().to_uppercase(), || "FORKLI~1.TMP".to_owned()];
        for name in names {
            for _ in 0..5 {
                let scratch = Scratch::new("own-name");
                let path = scratch.0.join(name());
                replace(&path, |file| {
                    file.write_all(b"ne")?;
                    assert!(!path.exists(), "{} is there unfinished", path.display());
                    file.write_all(b"w")
                })
                .unwrap();
                assert_eq!(fs::read(&path).unwrap(), b"new");
                assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
            }
        }
    }

    /// The first two are not even there for the moment before the file system
    /// is asked, when they would be found empty.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_temporary_file_is_not_made_under_the_name_of_the_destination() {
        let _numbers = numbers();
        for _ in 0..5 {
            for name in [next_name(), next_name().to_uppercase()] {
                let scratch = Scratch::new("own-digits");
                let path = scratch.0.join(name);
                let (temporary, _file) = create_temporary(&path, &scratch.0, false).unwrap();
                assert!(!path.exists(), "{} is {}", path.display(), temporary.display());
            }
        }
    }

    /// Another export was first. Its file is one to replace, with what that
    /// asks for, and not one to write over unseen.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_file_that_has_come_to_be_at_the_destination_is_seen() {
        let scratch = Scratch::new("come-to-be");
        let path = scratch.0.join("out.db");
        fs::write(&path, "another's").unwrap();
        assert!(create_beside(&path, &scratch.0, false).unwrap().is_none());
        assert_eq!(fs::read(&path).unwrap(), b"another's");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
    }

    /// Not even whoever may read every file in the directory.
    #[cfg(windows)]
    #[test]
    fn nobody_else_opens_the_file_that_is_written() {
        let scratch = Scratch::new("shared");
        for _ in 0..2 {
            replace(&scratch.0.join("out.db"), |file| {
                let [temporary] = &scratch.others()[..] else { panic!("no temporary file") };
                file.write_all(b"new")?;
                // ERROR_SHARING_VIOLATION
                assert_eq!(File::open(temporary).unwrap_err().raw_os_error(), Some(32));
                Ok(())
            })
            .unwrap();
        }
    }

    /// Files with the names the next exports of this process would use, of
    /// which other tests may use a few meanwhile.
    fn take_names(scratch: &Scratch, how_many: u64) -> Vec<PathBuf> {
        let next = NEXT.load(Ordering::Relaxed);
        let name = |number| format!("forklite-export-{}-{number}.tmp", std::process::id());
        let numbers = (next..).zip(0..how_many).map(|(number, _)| number);
        let taken = numbers.map(|number| scratch.0.join(name(number)));
        taken.inspect(|path| fs::write(path, "somebody's").unwrap()).collect()
    }

    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_name_that_is_taken_is_left_alone_and_another_is_tried() {
        let _numbers = numbers();
        let scratch = Scratch::new("taken");
        let path = scratch.0.join("out.db");
        let taken = take_names(&scratch, 50);
        replace(&path, |file| file.write_all(b"new")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(scratch.others().len(), taken.len());

        // The tries end.
        fs::write(&path, "old").unwrap();
        let taken = [taken, take_names(&scratch, 300)].concat();
        let error = replace(&path, |file| file.write_all(b"new")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("temporary"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(taken.iter().all(|path| fs::read(path).unwrap() == b"somebody's"));
    }

    /// It is not enough that the file ends with the mode of the old one:
    /// whoever opens it before that reads what is written to it later.
    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn the_file_that_replaces_another_is_never_more_open_than_it() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let scratch = Scratch::new("private");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let (_, made) = create_temporary(&path, &scratch.0, true).unwrap();
        assert_eq!(made.metadata().unwrap().mode() & 0o777, 0o600, "as it is made");
        replace(&path, |file| {
            assert_eq!(file.metadata()?.mode() & 0o777, 0o640, "as it is written");
            file.write_all(b"new")
        })
        .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    }
}
