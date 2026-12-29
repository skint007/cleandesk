use std::fs;
use std::path::Path;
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

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> =
        fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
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
    ] {
        let (here, there) = duplex(1000);
        tokio::spawn(async move {
            let (mut input, mut output) = split(there);
            serve(request, &mut input, &mut output).await;
        });
        let (mut input, _output) = split(here);
        let msg: FileMsg = read_msg(&mut input, TRANSFER_LIMIT).await.unwrap();
        assert!(format!("{msg:?}").starts_with(expected), "{msg:?}");
    }
}
