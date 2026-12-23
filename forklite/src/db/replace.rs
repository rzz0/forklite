//! A file put in the place of another, whole or not at all.
//!
//! What is written goes to a temporary file in the directory of the
//! destination, which is synced and renamed over it. An error means
//! that the destination is as it was. Which destinations are refused, and
//! what the new file has of the old one, is said at the functions that see
//! to it; `Snapshot::export_file` says it to its caller.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(unix, windows))]
use crate::ffi::access_list::AccessList;
#[cfg(windows)]
use crate::ffi::{access_list, open_file};

/// The number in the name of the next temporary file, less the multiples of
/// [`NUMBERS`]. Every process begins somewhere else, so that those that
/// write to one directory are not in each other's way, nor in that of the
/// files that processes which were killed have left there.
static NEXT: LazyLock<AtomicU64> =
    LazyLock::new(|| AtomicU64::new(RandomState::new().hash_one("forklite")));

/// Rights to a file, as Windows numbers them.
#[cfg(windows)]
const GENERIC_WRITE: u32 = 0x4000_0000;
#[cfg(windows)]
const DELETE: u32 = 0x0001_0000;

/// How many names there are for a temporary file.
const NUMBERS: u64 = 10_000;

/// How many names are tried, and how often an export begins again.
const TRIES: usize = 100;

/// Puts what `write` writes at `path`. On an error, of `write` or of a step
/// here, what was at `path` is untouched and the temporary file is removed.
/// If it cannot be, it is left empty, unless on Windows another program has
/// it open.
///
/// `write` is called again, with another file, if what is at `path` has
/// changed so that the first file does not do.
pub(super) fn replace(path: &Path, write: impl Fn(&mut File) -> io::Result<()>) -> io::Result<()> {
    // The path is used several times, and the process may change its working
    // directory in between.
    let mut whole = std::path::absolute(path)?;
    if cfg!(unix) && path.as_os_str().as_encoded_bytes().ends_with(b"/.") {
        // What this names has to be a directory, which is lost otherwise.
        whole.push("");
    }
    let path = &whole;
    let directory = path.parent().ok_or_else(|| refusal(path, "does not name a file"))?;
    for _ in 0..TRIES {
        if replace_what_is_there(path, directory, &write)? {
            return Ok(());
        }
    }
    Err(refusal(path, "is there and gone again every time an export looks"))
}

/// Looks at what is at `path` and replaces it. The answer is no if that is
/// no longer so in the end: a file is there that was not, or none is that
/// was. What was found out does not hold then, and the export begins again.
fn replace_what_is_there(
    path: &Path,
    directory: &Path,
    write: impl Fn(&mut File) -> io::Result<()>,
) -> io::Result<bool> {
    let is_there = file_at(path)?;
    let last = path.as_os_str().as_encoded_bytes().last().map(|byte| char::from(*byte));
    let names_a_directory = last.is_some_and(std::path::is_separator);
    if names_a_directory && !is_there {
        // A file would be made, under the name without its end.
        return Err(refusal(path, "names a directory"));
    }
    let path = &if is_there && !names_a_directory { own_name(path)? } else { path.to_owned() };
    refuse_beside_a_journal(path)?;
    let old = match is_there.then(|| ask_to_write(path)).transpose() {
        // It was there a moment ago.
        Err(e) if e.kind() == ErrorKind::NotFound && !names_a_directory => return Ok(false),
        old => old?,
    };
    let (temporary, file) = create_temporary(path, directory, old.as_ref())?;
    put(path, (&temporary, file), old.as_ref(), write)
}

/// Writes the temporary file and puts it in the place of what is at `path`.
///
/// If there is no `old` file, there may be none now either. It is looked for
/// before anything is written, because on a file system that has several
/// names for one file it could be the temporary one, which would be found
/// there unfinished. It is looked for again when that is written, because
/// another program can have made one, and the new file has not the access to
/// that. A moment is left between this and the rename.
fn put(
    path: &Path,
    (temporary, mut file): (&Path, File),
    old: Option<&Access>,
    write: impl Fn(&mut File) -> io::Result<()>,
) -> io::Result<bool> {
    let is_as_it_was = || {
        let there = fs::symlink_metadata(path);
        old.is_some() || there.is_err_and(|e| e.kind() == ErrorKind::NotFound)
    };
    let written = if is_as_it_was() {
        fill((temporary, &mut file), old, write)
            // Again, because writing took its time. A moment is left in
            // which a journal can still appear.
            .and_then(|()| refuse_beside_a_journal(path))
            .map(|()| is_as_it_was())
    } else {
        Ok(false)
    };
    let mut file = Some(file);
    if cfg!(windows) && matches!(written, Ok(true)) {
        // Windows renames no file that is open as this one is.
        drop(file.take());
    }
    let placed = match written {
        Ok(true) => fs::rename(temporary, path).map(|()| true),
        not => not,
    };
    if let Ok(true) = placed {
        sync_directory(path);
        return placed;
    }
    let discarded = discard(temporary, file);
    // What went wrong first is the error, whatever became of this.
    placed.and_then(|_| discarded.map(|()| false))
}

/// Removes a temporary file that is not put in place. The handle to it can do
/// that where the directory lets nobody.
#[cfg(windows)]
fn discard(temporary: &Path, file: Option<File>) -> io::Result<()> {
    if file.is_some_and(|file| open_file::remove(&file).is_ok()) {
        return Ok(());
    }
    remove(temporary)
}

/// Removes a temporary file that is not put in place, or empties it, since a
/// directory can let files be made and not removed. So can the access list of
/// the old file on macOS, which this one has by now: an entry that denies
/// deleting a file goes before what the directory allows. If the name is
/// gone, the file is left alone: a file server can answer that a rename
/// failed which it did, and the file is then the one at the destination.
#[cfg(not(windows))]
fn discard(temporary: &Path, file: Option<File>) -> io::Result<()> {
    let removed = remove(temporary);
    if let (Err(e), Some(file)) = (&removed, file)
        && e.kind() != ErrorKind::NotFound
    {
        file.set_len(0).ok();
    }
    removed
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

/// Whether there is something at `path`, which is a file or a directory.
///
/// A rename puts a file in the place of whatever has the name, so what a
/// plain write would not write over is looked for here. A link is refused,
/// since its target would stay as it was. On Windows a junction is one, and
/// so is every reparse point that stands for another name. One that stands
/// for the file itself, as a deduplicated file or one kept in the cloud
/// does, is a file like any other. A device, a pipe or a socket is refused:
/// an ordinary file would take its place. (On Windows a device such as `NUL`
/// is in no directory, and is refused for that.)
///
/// The rename comes later, and another program can change what is there in
/// between. This is a rule about what an export is asked to replace, and no
/// defence against such a program.
fn file_at(path: &Path) -> io::Result<bool> {
    let there = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        there => there?,
    };
    if there.file_type().is_symlink() {
        return Err(refusal(path, "is a link, and an export does not write through one"));
    }
    if !there.is_file() && !there.is_dir() {
        return Err(refusal(path, "is not a regular file"));
    }
    Ok(true)
}

/// The path of the file at `path` by the name it has in its directory.
///
/// Windows finds a file by its short name as well, such as `ALONGN~1.DB`,
/// and in letters of either case. A plain write leaves the name as it is, and
/// so does an export: a rename to the short name would take the long one
/// away, and the journals of the file have the long one.
#[cfg(windows)]
fn own_name(path: &Path) -> io::Result<PathBuf> {
    with_name_of(path, fs::canonicalize(path))
}

/// `path` with the name that `found` ends with. If the system could not tell
/// it, as on some volumes, `path` as it is, unless its name could be a short
/// one.
#[cfg(windows)]
fn with_name_of(path: &Path, found: io::Result<PathBuf>) -> io::Result<PathBuf> {
    if let Some(name) = found.as_deref().ok().and_then(Path::file_name) {
        return Ok(path.with_file_name(name));
    }
    if path.file_name().is_some_and(|name| name.as_encoded_bytes().contains(&b'~')) {
        return Err(refusal(path, "may be a short name of a file, whose own is not known"));
    }
    Ok(path.to_owned())
}

/// The name of a file is taken to be the one that is given. On a volume of
/// Windows that Linux has mounted, that can be a short name, and the file then
/// has no other afterwards.
#[cfg(not(windows))]
fn own_name(path: &Path) -> io::Result<PathBuf> {
    Ok(path.to_owned())
}

/// Who may do what with the file that is replaced, which the new one takes.
#[cfg(unix)]
struct Access {
    /// Has the owner, the group and the mode.
    file: fs::Metadata,
    list: AccessList,
}

/// The access list of the file that is replaced, if its volume keeps lists.
#[cfg(windows)]
type Access = Option<AccessList>;

#[cfg(not(any(unix, windows)))]
type Access = ();

/// Refuses a file this process may not write, one that is read-only
/// included, and a directory, each with the error of opening it. On Windows
/// so is one it may not delete, whose name the rename could not take. Gives
/// the access to the file.
///
/// On Unix this has a price: when a process closes a file, the system drops
/// every lock that process has on it, those of its SQLite connections too.
/// Nothing in the standard library asks without opening. A connection in WAL
/// mode has such a lock for as long as it is open, so this comes after
/// [`refuse_beside_a_journal`], which sees its log. Of the files SQLite has,
/// it locks the database and the `-shm` file, and no journal.
fn ask_to_write(path: &Path) -> io::Result<Access> {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.access_mode(GENERIC_WRITE | DELETE);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "asks whether the file to replace may be written, and writes nothing"
    )]
    let file = options.open(path)?;
    access_to(&file)
}

#[cfg(unix)]
fn access_to(file: &File) -> io::Result<Access> {
    Ok(Access { file: file.metadata()?, list: AccessList::of(file)? })
}

#[cfg(windows)]
fn access_to(file: &File) -> io::Result<Access> {
    AccessList::of(file)
}

#[cfg(not(any(unix, windows)))]
fn access_to(_file: &File) -> io::Result<Access> {
    Ok(())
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

/// Makes a file in `directory` that was not there. One that replaces an `old`
/// file is private until it is given the access to that.
///
/// It must not be found at `path` before it is finished, so it may have no
/// other name than this one, and the destination has to have another. The
/// first is why it has at most eight letters before the dot and three after
/// it: Windows, or a file server, gives a file with a longer name a second
/// one that has this form, such as `FORKLI~1.TMP`. The second is seen by the
/// digits. A file system may take two names for one that differ in case or in
/// how an accent is written, but not two that differ in a digit. (One that
/// also takes a digit of another width for the plain one is the exception.
/// [`put`] sees that the file is at the destination, where it was empty for a
/// moment.)
fn create_temporary(
    path: &Path,
    directory: &Path,
    old: Option<&Access>,
) -> io::Result<(PathBuf, File)> {
    let digits = |name: &OsStr| -> Vec<u8> {
        name.as_encoded_bytes().iter().copied().filter(u8::is_ascii_digit).collect()
    };
    let taken = path.file_name().map(digits);
    for _ in 0..TRIES {
        let name = temporary_name(NEXT.fetch_add(1, Ordering::Relaxed));
        if taken == Some(digits(OsStr::new(&name))) {
            continue;
        }
        let temporary = directory.join(name);
        match create(&temporary, old) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            made => return Ok((temporary, made?)),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        format!("{TRIES} names for a temporary file are taken in {}", directory.display()),
    ))
}

fn temporary_name(number: u64) -> String {
    format!("fork{:04}.tmp", number % NUMBERS)
}

/// Gives the temporary file the access the old file had, then its contents,
/// and syncs it, which on macOS is `F_FULLFSYNC` and an error on a volume
/// without it.
fn fill(
    (temporary, file): (&Path, &mut File),
    old: Option<&Access>,
    write: impl Fn(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(old) = old {
        take_access(file, old)?;
    }
    ask_to_rename(temporary)?;
    write(file)?;
    file.sync_all()
}

/// Refuses a directory that lets files be made and not deleted, before
/// anything is written: the rename would fail there. The system asks this
/// before it says that the file is open elsewhere, as the temporary one is.
#[cfg(windows)]
fn ask_to_rename(temporary: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    #[expect(
        clippy::disallowed_methods,
        reason = "asks whether the temporary file may be renamed, and does nothing with it"
    )]
    match OpenOptions::new().access_mode(DELETE).open(temporary) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(e),
        _ => Ok(()),
    }
}

/// Nothing says this beforehand. Where the rename fails for it, the image
/// was written, and [`discard`] empties the file.
#[cfg(not(windows))]
fn ask_to_rename(_temporary: &Path) -> io::Result<()> {
    Ok(())
}

/// Makes a file at `path`, where nothing may be. If it is to replace an
/// `old` one, nobody but its owner can open it: whoever could before it has
/// the right group and mode could read what is written later. That goes for
/// the entries of an access list on Linux, which the mode limits. On macOS it
/// does not, and [`AccessList::set_on`] sees to it.
#[cfg(unix)]
fn create(path: &Path, old: Option<&Access>) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    if old.is_some() {
        options.mode(0o600);
    }
    #[expect(clippy::disallowed_methods, reason = "the file an export is written to")]
    options.open(path)
}

/// Makes a file at `path`, where nothing may be, that nobody else can open
/// until it is closed. If it is to replace an `old` one with an access list,
/// its own lets nobody in until it is given that, and then whom that lets
/// read.
///
/// On a network share a process may be allowed to write files and not to set
/// their lists. The file then has the list its directory gives, and
/// [`take_access`] sees whether that will do.
#[cfg(windows)]
fn create(path: &Path, old: Option<&Access>) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    if let Some(Some(_)) = old {
        match access_list::create_closed(path) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {}
            made => return made,
        }
    }
    let mut options = OpenOptions::new();
    // With the right to delete it, which `discard` uses.
    options.write(true).create_new(true).share_mode(0).access_mode(GENERIC_WRITE | DELETE);
    #[expect(clippy::disallowed_methods, reason = "the file an export is written to")]
    options.open(path)
}

#[cfg(not(any(unix, windows)))]
fn create(path: &Path, _old: Option<&Access>) -> io::Result<File> {
    #[expect(clippy::disallowed_methods, reason = "the file an export is written to")]
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Gives `file` the owner, the group, the access list and the mode of the
/// file it replaces, in an order in which nobody can open it at any moment
/// who could not open that one. An error means that they are not the same
/// and that nothing was written.
///
/// As a rule only root gives a file away, and only to a group of its own does
/// a process give one. Without the owner the file is this process's. Without
/// the group see [`without_the_group`]. A process of Linux can have the right
/// to give a file away, `CAP_CHOWN`, and not the one to change the mode of a
/// file of another user, `CAP_FOWNER`. It fails here, unless that mode is the
/// `0600` the file was made with.
///
/// The list comes before the mode. A file is made with the entries its
/// directory has for new files, and on Linux the mode is what they are
/// limited by.
#[cfg(unix)]
fn take_access(file: &File, old: &Access) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
    let (new, Access { file: old, list }) = (file.metadata()?, old);
    let (mut mode, mut list) = (old.mode() & 0o777, list.clone());
    if (new.uid(), new.gid()) != (old.uid(), old.gid())
        && fchown(file, Some(old.uid()), Some(old.gid())).is_err()
        && fchown(file, None, Some(old.gid())).is_err()
    {
        (mode, list) = (without_the_group(mode), list.without_the_group()?);
    }
    list.set_on(file)?;
    let mode = list.mode().unwrap_or(mode);
    // A file system that has one mode for all its files may refuse to set it.
    if file.metadata()?.mode() & 0o777 != mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    if AccessList::of(file)? == list { Ok(()) } else { Err(another_list()) }
}

/// The mode of a file whose group is not the one that `mode` was set for. The
/// group gets nothing. The members of the old one are among the others now,
/// who get no more than it had: they may have been the ones to keep out.
#[cfg(unix)]
fn without_the_group(mode: u32) -> u32 {
    (mode & 0o700) | (mode & (mode >> 3) & 0o007)
}

/// Gives `file` the access list of the file it replaces, entry for entry.
/// An error means that the two lists differ and that nothing was written.
///
/// The owner is this process's, as that of any file it makes: to give a file
/// to another takes a right few processes have. The entries that have access
/// recorded and the integrity label are not kept either. The first take a
/// right to be read, and the second one to be set.
#[cfg(windows)]
fn take_access(file: &File, old: &Access) -> io::Result<()> {
    let has = |list| Ok::<_, io::Error>(AccessList::of(file)?.as_ref() == Some(list));
    let Some(list) = old else { return Ok(()) };
    if has(list)? {
        return Ok(());
    }
    list.set_on(file)?;
    if has(list)? { Ok(()) } else { Err(another_list()) }
}

/// A file server can take a list and make another of it, or give a file one
/// that this process cannot set.
#[cfg(any(unix, windows))]
fn another_list() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        "the new file does not take the access list of the one it replaces",
    )
}

#[cfg(not(any(unix, windows)))]
fn take_access(_file: &File, _old: &Access) -> io::Result<()> {
    Ok(())
}

/// Asks for the new name to be written to the disk too, where a directory
/// can be synced. The file is in place by now, and an error of the export
/// says that it is not, so one of this is not reported: that a file
/// outlives a loss of power is not promised.
#[cfg(unix)]
fn sync_directory(path: &Path) {
    let Some(directory) = path.parent() else { return };
    #[expect(clippy::disallowed_methods, reason = "syncs the directory of the exported file")]
    let opened = File::open(directory);
    opened.and_then(|directory| directory.sync_all()).ok();
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) {}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "these tests are of what is done to files")]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Write;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    #[cfg(target_os = "linux")]
    use crate::ffi::access_list::text::set_default;
    #[cfg(windows)]
    use crate::ffi::access_list::text::{list_at, remove_all, set_at};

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
            #[cfg(windows)]
            remove_all(&self.0);
            #[cfg(not(windows))]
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
        temporary_name(NEXT.load(Ordering::Relaxed))
    }

    /// The name Windows would give that file besides, if it had a long one.
    fn next_short_name() -> String {
        format!("{}~1.TMP", next_name().to_uppercase().split_at(6).0)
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
            [next_name, || next_name().to_uppercase(), next_short_name];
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

    /// There it would be found empty for a moment, before [`put`] sees it.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_temporary_file_is_not_made_under_the_name_of_the_destination() {
        let _numbers = numbers();
        let names: [fn() -> String; 2] = [next_name, || next_name().to_uppercase()];
        for name in names {
            // Often, since another test can take the number in between.
            for _ in 0..5 {
                let scratch = Scratch::new("own-digits");
                let path = scratch.0.join(name());
                let (temporary, _file) = create_temporary(&path, &scratch.0, None).unwrap();
                assert!(!path.exists(), "{} is {}", path.display(), temporary.display());
            }
        }
    }

    /// A name of this form is the only one its file has.
    #[test]
    fn the_name_of_a_temporary_file_is_short_enough_to_be_the_only_one() {
        for number in [0, 1, NUMBERS - 1, NUMBERS, u64::MAX] {
            let name = temporary_name(number);
            let (before, after) = name.split_once('.').unwrap();
            assert!(before.len() <= 8 && after.len() <= 3, "{name}");
            assert!(name.bytes().all(|b| b == b'.' || b.is_ascii_alphanumeric()), "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_gives_the_temporary_file_no_second_name() {
        let scratch = Scratch::new("second-name");
        let path = scratch.0.join("out.db");
        let (temporary, _file) = create_temporary(&path, &scratch.0, None).unwrap();
        fs::write(scratch.0.join("a name that is long.tmp"), "").unwrap();
        let mut dir = std::process::Command::new("cmd");
        let listed = dir.args(["/c", "dir", "/x"]).current_dir(&scratch.0).output().unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        let line = |name: &str| listed.lines().find(|line| line.ends_with(name)).unwrap();
        // Volumes can be set to give none. The one these tests run on for a
        // pull request is not.
        let gives_any = line("a name that is long.tmp").contains('~');
        assert!(gives_any || std::env::var_os("CI").is_none(), "{listed}");
        let name = temporary.file_name().unwrap().to_str().unwrap();
        assert!(!line(name).contains('~'), "{listed}");
    }

    /// Another program was first, or another export. Its file is one to
    /// replace, with what that asks for, and not one to rename over unseen.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_file_that_has_come_to_be_at_the_destination_is_seen() {
        let scratch = Scratch::new("come-to-be");
        let path = scratch.0.join("out.db");
        let nobody_writes = |_: &mut File| -> io::Result<()> { panic!("it is written to") };
        // Before anything is written.
        let (temporary, file) = create_temporary(&path, &scratch.0, None).unwrap();
        fs::write(&path, "another's").unwrap();
        assert!(!put(&path, (&temporary, file), None, nobody_writes).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"another's");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
        fs::remove_file(&path).unwrap();

        // While it is written. The second time that is one to replace.
        let times = Cell::new(0);
        replace(&path, |file| {
            times.set(times.get() + 1);
            if times.get() == 1 {
                fs::write(&path, "another's")?;
                make_private(&path);
            }
            file.write_all(b"new")
        })
        .unwrap();
        assert_eq!(times.get(), 2);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_private(&path);
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
    }

    #[cfg(unix)]
    fn make_private(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(unix)]
    fn assert_private(path: &Path) {
        use std::os::unix::fs::MetadataExt;
        let mode = fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
    }

    #[cfg(windows)]
    const PRIVATE: &str = "D:P(A;;FA;;;ME)";

    #[cfg(windows)]
    fn make_private(path: &Path) {
        set_at(path, PRIVATE);
    }

    /// Both lists are as Windows writes them. A user is not always a number
    /// there: the administrator that every machine has is `LA`.
    #[cfg(windows)]
    fn assert_private(path: &Path) {
        assert_eq!(list_at(path), AccessList::from_text(PRIVATE).text());
    }

    /// The answer of a file server can be that a rename failed which it did,
    /// and the name of the temporary file is gone. The file is in place then.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_file_without_its_name_is_not_emptied() {
        let scratch = Scratch::new("in-place");
        let path = scratch.0.join("out.db");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"new").unwrap();
        discard(&scratch.0.join("gone"), Some(file)).unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    /// Nothing says before the write that the rename will fail. The file
    /// cannot be removed either.
    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_temporary_file_that_has_to_stay_is_left_empty() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("has-to-stay");
        let mode = |mode| fs::set_permissions(&scratch.0, fs::Permissions::from_mode(mode));
        let path = scratch.0.join("out.db");
        let exported = replace(&path, |file| {
            file.write_all(b"new")?;
            mode(0o500)
        });
        mode(0o700).unwrap();
        let left: Vec<u64> =
            scratch.others().iter().map(|path| fs::metadata(path).unwrap().len()).collect();
        match exported {
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::PermissionDenied);
                assert!(!path.exists());
                assert_eq!(left, [0]);
            }
            // The root user is not kept from anything.
            Ok(()) => assert_eq!((fs::read(&path).unwrap(), left), (b"new".to_vec(), vec![])),
        }
    }

    /// For an export that has to be refused before it writes. If it is not, a
    /// list lets it, and this says which there are.
    #[cfg(windows)]
    fn not_to_be_written(directory: &Path) -> impl Fn(&mut File) -> io::Result<()> {
        move |file| {
            let list = AccessList::of(file).unwrap().unwrap().text();
            panic!("it is written to, with {list} in {}", list_at(directory))
        }
    }

    /// The process may read, write and make files, and not delete them, as in
    /// a directory for backups. The list has nobody else. With an entry for
    /// the administrators, a test that runs as one could delete them.
    #[cfg(windows)]
    #[test]
    fn a_directory_that_lets_no_file_be_deleted_is_refused_at_once() {
        let scratch = Scratch::new("no-delete-new");
        let path = scratch.0.join("out.db");
        set_at(&scratch.0, "D:P(A;OICI;0x1201bf;;;ME)");
        for _ in 0..2 {
            let error = replace(&path, not_to_be_written(&scratch.0)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::PermissionDenied);
            assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);
        }
    }

    /// Some volumes do not tell the name of an open file.
    #[cfg(windows)]
    #[test]
    fn a_name_that_may_be_a_short_one_is_refused_if_the_own_one_is_not_known() {
        let known = |path| with_name_of(Path::new(path), Ok(r"\\?\D:\x\A long name.db".into()));
        let unknown = |path| with_name_of(Path::new(path), Err(io::Error::from_raw_os_error(1)));
        assert_eq!(known(r"C:\y\ALONGN~1.DB").unwrap(), Path::new(r"C:\y\A long name.db"));
        assert_eq!(unknown(r"C:\y\out.db").unwrap(), Path::new(r"C:\y\out.db"));
        let error = unknown(r"C:\y\ALONGN~1.DB").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    /// Not to write, and to read only if it replaces a file they may read.
    #[cfg(windows)]
    #[test]
    fn nobody_else_writes_to_the_file_that_is_written() {
        const ERROR_SHARING_VIOLATION: Option<i32> = Some(32);
        let scratch = Scratch::new("shared");
        for replaces in [false, true] {
            replace(&scratch.0.join("out.db"), |file| {
                let [temporary] = &scratch.others()[..] else { panic!("no temporary file") };
                file.write_all(b"new")?;
                let written = OpenOptions::new().write(true).open(temporary);
                assert_eq!(written.unwrap_err().raw_os_error(), ERROR_SHARING_VIOLATION);
                if !replaces {
                    let read = File::open(temporary);
                    assert_eq!(read.unwrap_err().raw_os_error(), ERROR_SHARING_VIOLATION);
                }
                Ok(())
            })
            .unwrap();
        }
    }

    /// The directory lets everybody read the files made in it, and the file
    /// that is there lets in one user.
    #[cfg(windows)]
    fn private_in_an_open_directory(scratch: &Scratch) -> PathBuf {
        set_at(&scratch.0, "D:PAI(A;OICI;FR;;;WD)(A;OICI;FA;;;ME)");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        set_at(&path, "D:P(A;;FA;;;ME)");
        path
    }

    #[cfg(windows)]
    #[test]
    fn the_file_that_replaces_another_has_its_access_list_before_it_is_written() {
        let scratch = Scratch::new("list");
        let path = private_in_an_open_directory(&scratch);
        let old = ask_to_write(&path).unwrap();
        let (_, made) = create_temporary(&path, &scratch.0, Some(&old)).unwrap();
        assert_eq!(AccessList::of(&made).unwrap().unwrap().text(), "D:P", "as it is made");
        let list = list_at(&path);
        replace(&path, |file| {
            assert_eq!(AccessList::of(file)?.unwrap().text(), list, "as it is written");
            file.write_all(b"new")
        })
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(list_at(&path), list);
    }

    /// As on a network share that lets a process write files and not set
    /// their lists: the handle has no right to.
    #[cfg(windows)]
    #[test]
    fn a_list_that_cannot_be_set_has_to_be_that_of_the_directory() {
        let scratch = Scratch::new("no-right");
        let path = private_in_an_open_directory(&scratch);
        let without = |name: &str| {
            let temporary = scratch.0.join(name);
            let file = OpenOptions::new().write(true).create_new(true).open(&temporary).unwrap();
            (temporary, file)
        };
        let old = ask_to_write(&path).unwrap();
        let (temporary, file) = without("a");
        let error = put(&path, (&temporary, file), Some(&old), |_| panic!("it is written to"));
        assert_eq!(error.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);

        fs::remove_file(&path).unwrap();
        fs::write(&path, "old").unwrap();
        let old = ask_to_write(&path).unwrap();
        let (temporary, file) = without("b");
        assert!(put(&path, (&temporary, file), Some(&old), |file| file.write_all(b"new")).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    /// NTFS writes down what a generic right stands for and not the right, as
    /// a file server can make another list of the one it takes.
    #[cfg(windows)]
    #[test]
    fn a_list_that_is_not_taken_as_it_is_ends_the_export() {
        let scratch = Scratch::new("another-list");
        let path = private_in_an_open_directory(&scratch);
        let old = Some(AccessList::from_text("D:P(A;;GA;;;ME)"));
        let (temporary, file) = create_temporary(&path, &scratch.0, Some(&old)).unwrap();
        let error = put(&path, (&temporary, file), Some(&old), |_| panic!("it is written to"));
        assert_eq!(error.unwrap_err().kind(), ErrorKind::Unsupported);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
    }

    /// The process learns this before the write, as it does of every file that
    /// it may not replace.
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_file_that_is_read_only_is_refused_at_once() {
        let scratch = Scratch::new("read-only");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        let writable = fs::metadata(&path).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&path, read_only).unwrap();
        // The root user of a Unix system writes to it all the same.
        if OpenOptions::new().write(true).open(&path).is_err() {
            let error = replace(&path, |_| panic!("it is written to")).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::PermissionDenied);
            assert_eq!(fs::read(&path).unwrap(), b"old");
        }
        fs::set_permissions(&path, writable).unwrap();
    }

    /// As a connection of SQLite has it open. The rename would be refused.
    #[cfg(windows)]
    #[test]
    fn a_file_that_is_open_and_not_shared_for_deletion_is_refused_at_once() {
        use std::os::windows::fs::OpenOptionsExt;
        const TO_READ_AND_WRITE: u32 = 1 | 2;
        const ERROR_SHARING_VIOLATION: Option<i32> = Some(32);
        let scratch = Scratch::new("open");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        let _open =
            OpenOptions::new().read(true).share_mode(TO_READ_AND_WRITE).open(&path).unwrap();
        let error = replace(&path, |_| panic!("it is written to")).unwrap_err();
        assert_eq!(error.raw_os_error(), ERROR_SHARING_VIOLATION);
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    /// The rename could not take its name from it, nor could the temporary
    /// file be removed once it has the same list.
    #[cfg(windows)]
    #[test]
    fn a_file_that_may_be_written_and_not_deleted_is_refused_at_once() {
        let scratch = Scratch::new("no-delete");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        // In a directory that lets files be made and not deleted.
        set_at(&path, "D:P(D;;SD;;;ME)(A;;0x1201bf;;;ME)");
        set_at(&scratch.0, "D:P(A;;0x1201bf;;;ME)");
        let error = replace(&path, not_to_be_written(&scratch.0)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
    }

    /// Files with the names the next exports of this process would use, of
    /// which other tests may use a few meanwhile.
    fn take_names(scratch: &Scratch, how_many: u64) -> Vec<PathBuf> {
        let next = NEXT.load(Ordering::Relaxed);
        let taken = (0..how_many).map(|more| temporary_name(next.wrapping_add(more)));
        let taken = taken.map(|name| scratch.0.join(name));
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
        let old = ask_to_write(&path).unwrap();
        let (_, made) = create_temporary(&path, &scratch.0, Some(&old)).unwrap();
        assert_eq!(made.metadata().unwrap().mode() & 0o777, 0o600, "as it is made");
        replace(&path, |file| {
            assert_eq!(file.metadata()?.mode() & 0o777, 0o640, "as it is written");
            file.write_all(b"new")
        })
        .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn a_mode_without_its_group_lets_nobody_do_more() {
        for (mode, without) in [(0o640, 0o600), (0o604, 0o600), (0o646, 0o604), (0o664, 0o604)] {
            assert_eq!(without_the_group(mode), without, "{mode:o}");
        }
    }

    /// The file of another user, to whose group this process does not belong,
    /// unless it is run by root.
    #[cfg(target_os = "linux")]
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_group_that_cannot_be_given_gets_nothing() {
        use std::os::unix::fs::MetadataExt;
        let scratch = Scratch::new("no-group");
        let list = "u::rw-,u:12345:rw-,g::r--,m::rw-,o::r--";
        let old = |list| Access { file: fs::metadata("/etc/passwd").unwrap(), list };
        let none = AccessList::of(&File::open("/etc/passwd").unwrap()).unwrap();
        let file = File::create(scratch.0.join("plain")).unwrap();
        take_access(&file, &old(none)).unwrap();
        let new = file.metadata().unwrap();
        let has_group = new.gid() == 0;
        assert_eq!(new.mode() & 0o777, if has_group { 0o644 } else { 0o604 });

        if !set_default(&scratch.0, list) {
            return;
        }
        let file = File::create(scratch.0.join("listed")).unwrap();
        take_access(&file, &old(AccessList::from_text(list))).unwrap();
        let wanted = if has_group { list } else { "u::rw-,u:12345:rw-,g::---,m::rw-,o::r--" };
        assert!(AccessList::of(&file).unwrap() == AccessList::from_text(wanted));
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o664);
    }

    /// A directory can have entries for the files made in it.
    #[cfg(target_os = "linux")]
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn the_file_that_replaces_another_has_its_access_list_before_it_is_written() {
        use std::os::unix::fs::MetadataExt;
        let scratch = Scratch::new("list");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        make_private(&path);
        if !set_default(&scratch.0, "u::rwx,u:12345:rwx,g::rwx,m::rwx,o::rwx") {
            return;
        }
        for list in [None, Some("u::rw-,u:23456:r--,g::---,m::r--,o::---")] {
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            if let Some(list) = list {
                AccessList::from_text(list).set_on(&file).unwrap();
            }
            let mode = if list.is_some() { 0o640 } else { 0o600 };
            let is_kept = |file: &File| {
                let kept = AccessList::of(file).unwrap();
                let is_list = list.map_or(kept.is_none(), |l| kept == AccessList::from_text(l));
                is_list && file.metadata().unwrap().mode() & 0o777 == mode
            };
            assert!(is_kept(&file));

            // As it is made, the entry of the directory lets nobody in.
            let old = ask_to_write(&path).unwrap();
            let (temporary, made) = create_temporary(&path, &scratch.0, Some(&old)).unwrap();
            assert_eq!(AccessList::of(&made).unwrap().mode(), Some(0o600));
            fs::remove_file(temporary).unwrap();
            replace(&path, |file| {
                assert!(is_kept(file), "as it is written");
                file.write_all(b"new")
            })
            .unwrap();
            assert!(is_kept(&File::open(&path).unwrap()));
            assert_eq!(scratch.others(), [] as [PathBuf; 0]);
        }
    }

    /// The kernel keeps a list that says no more than a mode as a mode, as a
    /// file server can make another list of the one it takes.
    #[cfg(target_os = "linux")]
    #[test]
    #[cfg_attr(miri, ignore = "writes files, which Miri keeps from the system")]
    fn a_list_that_is_not_taken_as_it_is_ends_the_export() {
        let scratch = Scratch::new("another-list");
        let path = scratch.0.join("out.db");
        fs::write(&path, "old").unwrap();
        if !set_default(&scratch.0, "u::rwx,g::r-x,o::---") {
            return;
        }
        let list = AccessList::from_text("u::rw-,g::r--,o::---");
        let old = Access { file: fs::metadata(&path).unwrap(), list };
        let (temporary, file) = create_temporary(&path, &scratch.0, Some(&old)).unwrap();
        let error = put(&path, (&temporary, file), Some(&old), |_| panic!("it is written to"));
        assert_eq!(error.unwrap_err().kind(), ErrorKind::Unsupported);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(scratch.others(), [] as [PathBuf; 0]);
    }
}
