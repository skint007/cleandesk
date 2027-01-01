use std::fs;
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::task::Poll;
use std::time::UNIX_EPOCH;

use tempfile::TempDir;
use tokio::io::{AsyncWriteExt, duplex, split};

use super::*;

fn dir() -> TempDir {
    tempfile::tempdir().unwrap()
}

/// Sends from one end of a connection to the other.
async fn transfer(items: Vec<PathBuf>, into: &Path) -> Result<Received> {
    let (mut here, mut there) = duplex(1000);
    let sending = tokio::spawn(async move { send(items, &mut here, |_| ()).await });
    let received = receive(into.to_owned(), &mut there, |_| ()).await;
    drop(there);
    sending.await.unwrap()?;
    received
}

/// Empty if there is no such folder.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn files_that_get_shorter_are_mentioned() {
    for both in [false, true] {
        let (from, to) = (dir(), dir());
        let path = |name: &str| from.path().join(name);
        // So large that sending it is far from done when it gets shorter.
        for name in ["log", "other log"] {
            fs::write(path(name), vec![1; CHUNK * 8]).unwrap();
        }
        fs::write(path("last"), "hello").unwrap();
        let (mut here, mut there) = duplex(1000);
        let items = ["log", "other log", "missing", "last"].map(path).to_vec();
        let sending = tokio::spawn(async move { send(items, &mut here, |_| ()).await });
        let shorten = |name| fs::File::options().write(true).open(path(name)).unwrap().set_len(10).unwrap();
        let on_progress = |progress: Progress| {
            if progress.done == CHUNK as u64 {
                shorten("log");
            }
            // No more than three parts of the first one were sent by then, so this is the other one.
            if both && progress.done >= 4 * CHUNK as u64 {
                shorten("other log");
            }
        };
        let received = receive(to.path().to_owned(), &mut there, on_progress).await.unwrap();
        sending.await.unwrap().unwrap();
        // The others arrive.
        assert_eq!(names(to.path()), ["last", "log", "other log"]);
        let size = |name| fs::metadata(to.path().join(name)).unwrap().len();
        assert!(size("log") < CHUNK as u64 * 8);
        assert_eq!(size("last"), 5);
        let note = received.note.unwrap();
        assert!(note.contains("missing"), "{note}");
        if both {
            assert!(note.contains("2 copies are incomplete"), "{note}");
        } else {
            assert_eq!(size("other log"), CHUNK as u64 * 8);
            assert!(note.contains("a copy is incomplete") && note.contains("log;"), "{note}");
        }
    }
}

#[tokio::test]
async fn files_and_folders_arrive_complete() {
    let (from, to) = (dir(), dir());
    let large: Vec<u8> = (0..CHUNK * 2 + 77).map(|i| (i % 251) as u8).collect();
    let trip = from.path().join("trip");
    fs::create_dir_all(trip.join("day 1/empty")).unwrap();
    fs::write(trip.join("day 1/large"), &large).unwrap();
    fs::write(trip.join("nothing"), "").unwrap();
    let single = from.path().join("notes.txt");
    fs::write(&single, "hello").unwrap();
    let modified = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    fs::File::options().write(true).open(&single).unwrap().set_modified(modified).unwrap();

    let received = transfer(vec![trip, single], to.path()).await.unwrap();
    assert_eq!(received.saved, [to.path().join("trip"), to.path().join("notes.txt")]);
    assert_eq!(received.note, None);
    assert!(fs::read(to.path().join("trip/day 1/large")).unwrap() == large);
    assert_eq!(fs::read(to.path().join("trip/nothing")).unwrap(), b"");
    assert!(to.path().join("trip/day 1/empty").is_dir());
    assert_eq!(fs::metadata(to.path().join("notes.txt")).unwrap().modified().unwrap(), modified);
}

#[tokio::test]
async fn nothing_is_overwritten() {
    let (from, to) = (dir(), dir());
    fs::write(from.path().join("a.txt"), "new").unwrap();
    fs::create_dir(from.path().join("b")).unwrap();
    fs::write(to.path().join("a.txt"), "old").unwrap();
    fs::create_dir(to.path().join("b")).unwrap();
    for _ in 0..2 {
        transfer(vec![from.path().join("a.txt"), from.path().join("b")], to.path()).await.unwrap();
    }
    assert_eq!(names(to.path()), ["a (1).txt", "a (2).txt", "a.txt", "b", "b (1)", "b (2)"]);
    assert_eq!(fs::read(to.path().join("a.txt")).unwrap(), b"old");
}

#[tokio::test]
async fn the_longest_names_can_be_copied_twice() {
    let (from, to) = (dir(), dir());
    let file = from.path().join("x".repeat(255));
    fs::write(&file, "x").unwrap();
    for count in 1..=2 {
        transfer(vec![file.clone()], to.path()).await.unwrap();
        assert_eq!(names(to.path()).len(), count);
    }
}

#[tokio::test]
async fn an_interrupted_file_is_removed() {
    let to = dir();
    let (mut here, mut there) = duplex(1000);
    let receiving = receive(to.path().to_owned(), &mut there, |_| ());
    let sending = async {
        for name in ["complete", "partial"] {
            write_msg(&mut here, &FileMsg::File { name: name.into(), modified: None }).await.unwrap();
            write_msg(&mut here, &FileMsg::Data(vec![1; 100])).await.unwrap();
            if name == "complete" {
                write_msg(&mut here, &FileMsg::End).await.unwrap();
            }
        }
        here.shutdown().await.unwrap();
    };
    let (result, ()) = tokio::join!(receiving, sending);
    assert!(result.is_err());
    assert_eq!(names(to.path()), ["complete"]);
}

/// Windows does not allow that while the file is open.
#[cfg(unix)]
#[tokio::test]
async fn an_interrupted_file_is_removed_from_a_folder_with_a_new_name() {
    let dir = dir();
    let (old, new) = (dir.path().join("old"), dir.path().join("new"));
    fs::create_dir(&old).unwrap();
    let (mut here, mut there) = duplex(1000);
    let receiving = tokio::spawn({
        let old = old.clone();
        async move { receive(old, &mut there, |_| ()).await }
    });
    write_msg(&mut here, &FileMsg::File { name: "a".into(), modified: None }).await.unwrap();
    while names(&old).is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    fs::rename(&old, &new).unwrap();
    drop(here);
    assert!(receiving.await.unwrap().is_err());
    assert_eq!(names(&new), [""; 0]);
}

/// Cancels a transfer at every step on another thread, both before it runs and when it is over but nobody has taken
/// the result.
#[test]
fn a_cancelled_transfer_leaves_only_complete_files() {
    let contents = vec![7; 5000];
    let msgs = [
        FileMsg::Folder { name: "folder".into() },
        FileMsg::File { name: "a".into(), modified: None },
        FileMsg::Data(contents.clone()),
        FileMsg::End,
        FileMsg::End,
        FileMsg::File { name: "b".into(), modified: Some(1) },
        FileMsg::Data(contents[..1000].to_vec()),
        FileMsg::Data(contents[1000..].to_vec()),
        FileMsg::End,
        FileMsg::Done { note: None },
    ];
    // Checking the folder, looking for space, one for the folder, three for "a" and four for "b".
    const STEPS: usize = 10;
    for before_step in [true, false] {
        for cancelled in 0..=STEPS {
            let to = dir();
            // With a single thread for the disk, we can tell when it gets to a step.
            let runtime =
                tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).build().unwrap();
            let finished = runtime.block_on(async {
                let (mut here, mut there) = duplex(1 << 20);
                for msg in &msgs {
                    write_msg(&mut here, msg).await.unwrap();
                }
                let look: receive::Look = Arc::new(|_, _| Some(1 << 40));
                let folder = to.path().to_owned();
                let mut receiving = Box::pin(receive::receive_with(look, folder, &mut there, |_| ()));
                for step in 0.. {
                    let (go_on, wait) = std::sync::mpsc::channel::<()>();
                    tokio::task::spawn_blocking(move || wait.recv());
                    if let Poll::Ready(result) = poll_fn(|cx| Poll::Ready(receiving.as_mut().poll(cx))).await
                    {
                        result.unwrap();
                        return true;
                    }
                    if before_step && step == cancelled {
                        drop(receiving);
                        drop(go_on);
                        return false;
                    }
                    drop(go_on);
                    tokio::task::spawn_blocking(|| ()).await.unwrap();
                    if step == cancelled {
                        return false;
                    }
                }
                unreachable!()
            });
            assert_eq!(finished, cancelled == STEPS);
            // Waits for what is still running.
            drop(runtime);
            for folder in [to.path().to_owned(), to.path().join("folder")] {
                for name in names(&folder).iter().filter(|name| *name != "folder") {
                    assert!(["a", "b"].contains(&&**name), "{name} is left after step {cancelled}");
                    assert_eq!(fs::read(folder.join(name)).unwrap(), contents);
                }
            }
        }
    }
}

/// What comes of these messages, and what is in the folder afterwards.
async fn receive_all(msgs: Vec<FileMsg>) -> (Result<Received>, Vec<String>) {
    let to = dir();
    let (mut here, mut there) = duplex(1000);
    let sending = tokio::spawn(async move {
        for msg in msgs {
            if write_msg(&mut here, &msg).await.is_err() {
                return;
            }
        }
    });
    let result = receive(to.path().to_owned(), &mut there, |_| ()).await;
    drop(there);
    sending.await.unwrap();
    (result, names(to.path()))
}

#[tokio::test]
async fn the_other_side_cannot_fill_the_disk() {
    let file = || FileMsg::File { name: "small".into(), modified: None };
    let mut msgs = vec![FileMsg::Total(10), file()];
    msgs.extend((0..300).map(|_| FileMsg::Data(vec![0; CHUNK])));
    let (result, names) = receive_all(msgs).await;
    assert!(result.unwrap_err().to_string().contains("much more"));
    assert_eq!(names, [""; 0]);
    let (result, _) = receive_all(vec![FileMsg::Total(u64::MAX / 2)]).await;
    assert!(result.unwrap_err().to_string().contains("not enough space"));
    // Not the way out of it either.
    let (result, _) = receive_all(vec![FileMsg::Total(10), file(), FileMsg::End, FileMsg::Total(99)]).await;
    assert!(result.is_err());
}

const MB: u64 = 1024 * 1024;
const RESERVE: u64 = 100 * MB;

/// A small disk that everything in `folder` is on, and what others have written there.
struct Disk {
    folder: TempDir,
    size: u64,
    others: AtomicU64,
    /// What it says is free. Some are late to say it.
    says: AtomicU64,
    /// How often somebody has looked, and how often they wanted to know it exactly.
    looks: AtomicUsize,
    exact: AtomicUsize,
}

impl Disk {
    fn new(size: u64) -> Arc<Self> {
        let (others, looks, exact) = Default::default();
        Arc::new(Self { folder: dir(), size, others, says: size.into(), looks, exact })
    }

    fn free(&self) -> u64 {
        let files = fs::read_dir(self.folder.path()).unwrap();
        // Not what the folder says, because on Windows, that is out of date for a file that is still open. They can go while
        // we look.
        let sizes = files.filter_map(|file| fs::metadata(file.ok()?.path()).ok());
        self.size - self.others.load(Relaxed) - sizes.map(|file| file.len()).sum::<u64>()
    }

    /// Starts to send a file to it that is announced with this size.
    async fn receive(self: &Arc<Self>, name: &str, size: u64, late: bool) -> Sending {
        let disk = self.clone();
        let look: receive::Look = Arc::new(move |_, exact| {
            disk.looks.fetch_add(1, Relaxed);
            disk.exact.fetch_add(usize::from(exact), Relaxed);
            if exact || !late {
                disk.says.store(disk.free(), Relaxed);
            }
            Some(disk.says.load(Relaxed))
        });
        send_to(look, self.folder.path(), name, size).await
    }
}

/// Starts to send a file there that is announced with this size.
async fn send_to(look: receive::Look, folder: &Path, name: &str, size: u64) -> Sending {
    let (mut to, mut from) = duplex(1000);
    let folder = folder.to_owned();
    let received = tokio::spawn(async move {
        receive::receive_with(look, folder, &mut from, |_| ()).await.map(|received| received.saved)
    });
    write_msg(&mut to, &FileMsg::Total(size)).await.unwrap();
    write_msg(&mut to, &FileMsg::File { name: name.into(), modified: None }).await.unwrap();
    Sending { to, received }
}

struct Sending {
    to: tokio::io::DuplexStream,
    received: tokio::task::JoinHandle<Result<Vec<PathBuf>>>,
}

impl Sending {
    /// Returns whether the other side still takes it.
    async fn send(&mut self, size: u64) -> bool {
        for _ in 0..size / CHUNK as u64 {
            if write_msg(&mut self.to, &FileMsg::Data(vec![0; CHUNK])).await.is_err() {
                return false;
            }
        }
        true
    }

    async fn finish(mut self) -> Result<Vec<PathBuf>> {
        for msg in [FileMsg::End, FileMsg::Done { note: None }] {
            let _ = write_msg(&mut self.to, &msg).await;
        }
        self.received.await.unwrap()
    }
}

#[tokio::test]
async fn two_transfers_at_once_do_not_fill_the_disk() {
    for late in [false, true] {
        // Room for one of them.
        let disk = Disk::new(RESERVE + 50 * MB);
        let mut first = disk.receive("first", 40 * MB, late).await;
        let mut second = disk.receive("second", 40 * MB, late).await;
        assert!(second.send(2 * MB).await && first.send(28 * MB).await);
        // It notices although nobody tells it, and long before the disk is full.
        assert!(!second.send(40 * MB).await);
        assert!(second.finish().await.unwrap_err().to_string().contains("not enough space"));
        assert!(disk.free() > RESERVE);
        // The other one has the room for itself then.
        assert!(first.send(12 * MB).await);
        assert_eq!(first.finish().await.unwrap(), [disk.folder.path().join("first")]);
        assert_eq!(names(disk.folder.path()), ["first"]);
        assert!(disk.free() >= RESERVE);
    }
}

#[tokio::test]
async fn a_transfer_stops_when_something_else_fills_the_disk() {
    let disk = Disk::new(RESERVE + 100 * MB);
    let mut sending = disk.receive("complete", 90 * MB, false).await;
    assert!(sending.send(10 * MB).await);
    write_msg(&mut sending.to, &FileMsg::End).await.unwrap();
    write_msg(&mut sending.to, &FileMsg::File { name: "partial".into(), modified: None }).await.unwrap();
    assert!(sending.send(10 * MB).await);
    disk.others.store(75 * MB, Relaxed);
    assert!(!sending.send(70 * MB).await);
    assert!(sending.finish().await.unwrap_err().to_string().contains("not enough space"));
    assert_eq!(names(disk.folder.path()), ["complete"]);

    // It only counts if it is still so when the room is needed.
    disk.others.store(0, Relaxed);
    let mut sending = disk.receive("another", 40 * MB, false).await;
    assert!(sending.send(10 * MB).await);
    disk.others.store(50 * MB, Relaxed);
    assert!(sending.send(20 * MB).await);
    disk.others.store(0, Relaxed);
    // More than announced.
    assert!(sending.send(60 * MB).await);
    sending.finish().await.unwrap();
}

#[tokio::test]
async fn what_fits_exactly_is_not_refused() {
    const ITEM_SIZE: u64 = 4096;
    let disk = Disk::new(RESERVE + 30 * MB + ITEM_SIZE);
    let mut sending = disk.receive("a", 30 * MB, false).await;
    assert!(sending.send(30 * MB).await);
    sending.finish().await.unwrap();
    assert!(disk.free() >= RESERVE);
}

#[tokio::test]
async fn it_does_not_look_more_often_than_it_has_to() {
    // At the start, and every 64 MB. Exactly only if there is less than there can be without the disk saying so.
    for (size, expected) in [(1 << 40, (3, 0)), (8 << 30, (6, 3))] {
        let disk = Disk::new(size);
        let mut sending = disk.receive("a", 130 * MB, true).await;
        assert!(sending.send(130 * MB).await);
        sending.finish().await.unwrap();
        assert_eq!((disk.looks.load(Relaxed), disk.exact.load(Relaxed)), expected);
    }
}

#[tokio::test]
async fn a_transfer_goes_on_if_another_one_gives_up() {
    let looks = AtomicUsize::new(0);
    // Twice at the start, and twice before it waits.
    let look: receive::Look = Arc::new(move |_, _| {
        let is_full = (2..4).contains(&looks.fetch_add(1, Relaxed));
        Some(if is_full { RESERVE } else { RESERVE + 30 * MB })
    });
    let to = dir();
    let mut sending = send_to(look, to.path(), "a", 20 * MB).await;
    assert!(sending.send(20 * MB).await);
    sending.finish().await.unwrap();
}

/// Such as a network folder, at first or at some point.
#[tokio::test]
async fn a_disk_that_does_not_say_what_is_free_is_no_reason_to_stop() {
    for answers in [0, 2] {
        let looks = AtomicUsize::new(0);
        let look: receive::Look =
            Arc::new(move |_, _| (looks.fetch_add(1, Relaxed) < answers).then_some(RESERVE + 30 * MB));
        let to = dir();
        let mut sending = send_to(look, to.path(), "a", 20 * MB).await;
        assert!(sending.send(20 * MB).await);
        sending.finish().await.unwrap();
    }
}

#[tokio::test]
async fn endless_folders_are_refused() {
    let folder = || FileMsg::Folder { name: "a".into() };
    let (result, _) = receive_all((0..1000).map(|_| folder()).collect()).await;
    assert!(result.unwrap_err().to_string().contains("inside each other"));
}

#[tokio::test]
async fn endless_names_are_refused() {
    let started = std::time::Instant::now();
    let name = "x".repeat(300_000);
    let (result, names) = receive_all(vec![FileMsg::File { name, modified: None }]).await;
    assert!(result.is_err() && names.is_empty());
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn very_deep_folders_are_left_out() {
    let (from, to) = (dir(), dir());
    let mut deepest = from.path().join("top");
    for _ in 0..230 {
        deepest.push("d");
    }
    fs::create_dir_all(&deepest).unwrap();
    let received = transfer(vec![from.path().join("top")], to.path()).await.unwrap();
    let note = received.note.unwrap();
    assert!(note.contains("too many folders"), "{note}");
}

#[tokio::test]
async fn unreadable_items_are_mentioned() {
    let (from, to) = (dir(), dir());
    fs::write(from.path().join("good"), "x").unwrap();
    let missing = from.path().join("missing");
    let received = transfer(vec![from.path().join("good"), missing.clone()], to.path()).await.unwrap();
    assert!(received.note.unwrap().contains("missing"));
    assert!(transfer(vec![missing], to.path()).await.unwrap_err().to_string().contains("missing"));
}

#[cfg(unix)]
#[tokio::test]
async fn links_do_not_lead_in_circles() {
    let (from, to) = (dir(), dir());
    let folder = from.path().join("folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("file"), "x").unwrap();
    std::os::unix::fs::symlink(&folder, folder.join("loop")).unwrap();
    std::os::unix::fs::symlink(folder.join("file"), folder.join("link")).unwrap();
    let received = transfer(vec![folder], to.path()).await.unwrap();
    assert!(received.note.unwrap().contains("loop"));
    assert_eq!(names(&to.path().join("folder")), ["file", "link"]);
}

/// Something that was a file when it was looked at can be a pipe when it is its turn.
#[cfg(unix)]
#[tokio::test]
async fn a_file_that_becomes_a_pipe_is_left_out() {
    let (from, to) = (dir(), dir());
    let (large, other) = (from.path().join("large"), from.path().join("other"));
    fs::write(&large, vec![1; 100_000]).unwrap();
    fs::write(&other, "x").unwrap();
    let (mut here, mut there) = duplex(1000);
    let items = vec![large, other.clone()];
    let sending = tokio::spawn(async move { send(items, &mut here, |_| ()).await });
    // The plan is made by now, and the large file does not fit into the connection.
    let msg: FileMsg = read_msg(&mut there, TRANSFER_LIMIT).await.unwrap();
    assert!(matches!(msg, FileMsg::Total(100_001)), "{msg:?}");
    fs::remove_file(&other).unwrap();
    rustix::fs::mkfifoat(rustix::fs::CWD, &other, rustix::fs::Mode::RWXU).unwrap();
    let receiving = receive(to.path().to_owned(), &mut there, |_| ());
    let received = tokio::time::timeout(Duration::from_secs(10), receiving).await.unwrap().unwrap();
    sending.await.unwrap().unwrap();
    let note = received.note.unwrap();
    assert!(note.contains("other") && note.contains("not a normal file"), "{note}");
    assert_eq!(names(to.path()), ["large"]);
}

/// Asks for something in the way that a viewer does.
fn ask(request: FileRequest) -> tokio::io::DuplexStream {
    let (here, there) = duplex(1000);
    tokio::spawn(async move {
        let (mut input, mut output) = split(there);
        serve(request, &mut input, &mut output).await;
    });
    here
}

// macOS does not allow such names.
#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn names_that_are_not_unicode_lead_to_the_right_place() {
    use std::ffi::OsString;
    #[cfg(unix)]
    let name = |last| std::os::unix::ffi::OsStringExt::from_vec(vec![b'x', 0xe9, last]);
    #[cfg(windows)]
    let name = |last: u8| std::os::windows::ffi::OsStringExt::from_wide(&[0x78, 0xd800, last.into()]);
    let (from, to) = (dir(), dir());
    // They all look the same with a replacement character, and the last one is called that.
    let folders: [OsString; 2] = [name(b'1'), "x\u{fffd}1".into()];
    for (index, folder) in folders.iter().enumerate() {
        let folder = from.path().join(folder);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(name(b'2')), format!("{index}")).unwrap();
    }

    let listing = list(from.path().to_str()).unwrap();
    assert_eq!(listing.entries.len(), 2);
    for entry in &listing.entries {
        assert_eq!(readable(&entry.name), "x\u{fffd}1");
        let index = usize::from(entry.name == "x\u{fffd}1");
        let folder = from.path().join(&folders[index]);

        let path = listing.path_of(&entry.name);
        let mut there = ask(FileRequest::List { folder: Some(path.clone()) });
        let FileMsg::Listing(inside) = read_msg(&mut there, TRANSFER_LIMIT).await.unwrap() else { panic!() };
        assert_eq!(inside.path, path);
        assert_eq!(inside.parent.as_deref(), from.path().to_str());

        let into = to.path().join(index.to_string());
        fs::create_dir(&into).unwrap();
        let mut there = ask(FileRequest::Download { path: inside.path_of(&inside.entries[0].name) });
        receive(into.clone(), &mut there, |_| ()).await.unwrap();
        assert_eq!(names(&into), ["x\u{fffd}2"]);
        assert_eq!(fs::read(into.join("x\u{fffd}2")).unwrap(), index.to_string().as_bytes());

        let mut there = ask(FileRequest::Upload { folder: path });
        send(vec![into.join("x\u{fffd}2")], &mut there, |_| ()).await.unwrap();
        let answer: FileMsg = read_msg(&mut there, TRANSFER_LIMIT).await.unwrap();
        assert!(matches!(answer, FileMsg::Done { note: None }), "{answer:?}");
        assert_eq!(fs::read(folder.join("x\u{fffd}2")).unwrap(), index.to_string().as_bytes());
    }
}

#[test]
fn listing() {
    let dir = dir();
    for folder in ["b", "A", ".hidden"] {
        fs::create_dir(dir.path().join(folder)).unwrap();
    }
    fs::write(dir.path().join("0.txt"), "four").unwrap();
    let listing = list(dir.path().to_str()).unwrap();
    let entries: Vec<_> = listing.entries.iter().map(|e| (&*e.name, e.folder, e.size)).collect();
    assert_eq!(entries, [("A", true, 0), ("b", true, 0), ("0.txt", false, 4), (".hidden", true, 0)]);
    assert_eq!(Path::new(&listing.path_of("A")), dir.path().join("A"));
    assert_eq!(listing.parent.as_deref(), dir.path().parent().unwrap().to_str());
    assert!(list(Some("/does/not/exist")).is_err());
    assert!(!list(None).unwrap().entries.is_empty());
}

#[tokio::test]
async fn requests_are_answered() {
    let dir = dir();
    fs::write(dir.path().join("a"), "contents").unwrap();
    for (request, expected) in [
        (FileRequest::List { folder: Some(dir.path().to_str().unwrap().into()) }, "Listing"),
        (FileRequest::Download { path: dir.path().join("missing").to_str().unwrap().into() }, "Failed"),
        (FileRequest::Upload { folder: dir.path().join("missing").to_str().unwrap().into() }, "Failed"),
        (FileRequest::Upload { folder: "relative".into() }, "Failed"),
        // Neither a name that is not written right, nor one that seems to be somewhere else.
        (FileRequest::List { folder: Some("/tmp\0".into()) }, "Failed"),
        (FileRequest::Download { path: "/tmp\x0002f..".into() }, "Failed"),
    ] {
        let msg: FileMsg = read_msg(&mut ask(request), TRANSFER_LIMIT).await.unwrap();
        assert!(format!("{msg:?}").starts_with(expected), "{msg:?}");
    }
}
