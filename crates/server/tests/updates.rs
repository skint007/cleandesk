//! Programs that get a new version from a real server over loopback.

use std::path::Path;

use cleandesk_proto::{ServerSetting, UpdateRequest, net, read_msg, write_msg};
use cleandesk_server::Db;
use cleandesk_update::{File, Release, Signed, Source, Version, platform, sha256};
use minisign::{KeyAlgorithm, KeyPair};
use tokio::net::TcpListener;

struct World {
    source: Source,
    keys: KeyPair,
    folder: tempfile::TempDir,
}

async fn world() -> World {
    let folder = tempfile::tempdir().unwrap();
    let db = Db::open(&folder.path().join("server.db")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = listener.local_addr().unwrap().to_string();
    tokio::spawn(cleandesk_server::serve(listener, db, folder.path().join("updates")));
    let keys = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap();
    World { source: Source { server, publisher: keys.pk.to_base64() }, keys, folder }
}

impl World {
    /// Puts a release there, as `packaging/release.sh` does.
    fn publish(&self, version: &str, contents: &[u8]) -> Release {
        let updates = self.folder.path().join("updates");
        let folder = updates.join(version);
        std::fs::create_dir_all(&folder).unwrap();
        let name = "agent_test".to_owned();
        std::fs::write(folder.join(&name), contents).unwrap();
        let release = Release {
            version: version.parse().unwrap(),
            files: vec![File {
                program: "agent".into(),
                platform: platform(),
                size: contents.len() as u64,
                sha256: sha256(&folder.join(&name)).unwrap(),
                name,
            }],
        };
        let text = serde_json::to_string(&release).unwrap();
        let signature = minisign::sign(None, &self.keys.sk, text.as_bytes(), None, None).unwrap();
        let latest = Signed { release: text, signature: signature.into_string() };
        std::fs::write(updates.join("latest"), serde_json::to_vec(&latest).unwrap()).unwrap();
        release
    }

    fn change(&self, version: &str, contents: &[u8]) {
        std::fs::write(self.folder.path().join("updates").join(version).join("agent_test"), contents)
            .unwrap();
    }
}

fn is_empty(folder: &Path) -> bool {
    std::fs::read_dir(folder).unwrap().next().is_none()
}

#[tokio::test]
async fn a_program_gets_what_was_published() {
    let world = world().await;
    assert_eq!(world.source.latest().await.unwrap(), None);
    let contents: Vec<u8> = (0..700_000).map(|i| (i % 251) as u8).collect();
    let published = world.publish("9.8.7", &contents);
    let release = world.source.latest().await.unwrap().unwrap();
    assert_eq!(release, published);
    assert_eq!(release.version, Version::new(9, 8, 7));

    let to = tempfile::tempdir().unwrap();
    let program = to.path().join("program");
    // Whatever was left there from the last time.
    std::fs::write(&program, "old").unwrap();
    world.source.download(release.program("agent").unwrap(), &program).await.unwrap();
    assert_eq!(std::fs::read(&program).unwrap(), contents);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(program.metadata().unwrap().permissions().mode() & 0o777, 0o755);
    }
}

#[tokio::test]
async fn a_server_that_was_broken_into_cannot_change_anything() {
    let world = world().await;
    let release = world.publish("9.8.7", b"the real one");
    let file = release.program("agent").unwrap();
    let to = tempfile::tempdir().unwrap();
    let program = to.path().join("program");
    // One of the same size, a longer one and a shorter one.
    for other in [&b"another one!"[..], b"the real one and more", b"the"] {
        world.change("9.8.7", other);
        assert!(world.source.download(file, &program).await.is_err());
        assert!(is_empty(to.path()));
    }
    // Signed by someone else.
    let other = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap();
    let source = Source { publisher: other.pk.to_base64(), ..world.source.clone() };
    assert!(source.latest().await.unwrap_err().to_string().contains("not from the publisher"));
}

#[tokio::test]
async fn only_published_files_can_be_downloaded() {
    let world = world().await;
    let release = world.publish("9.8.7", b"the real one");
    let to = tempfile::tempdir().unwrap();
    for name in ["../../server.db", "../latest", "latest", "", "agent"] {
        let file = File { name: name.into(), ..release.files[0].clone() };
        let e = world.source.download(&file, &to.path().join("program")).await.unwrap_err();
        assert!(e.to_string().contains("does not have"), "{name}: {e}");
    }
}

#[tokio::test]
async fn an_admin_can_stop_updates() {
    let world = world().await;
    let release = world.publish("9.8.7", b"a bad one");
    let to = tempfile::tempdir().unwrap();
    let program = to.path().join("program");
    // Opened a second time, as the server has it open already.
    let db = Db::open(&world.folder.path().join("server.db")).unwrap();
    let offer = |offer_updates| {
        db.change_setting(ServerSetting::OfferUpdates(offer_updates)).unwrap();
    };
    offer(false);
    assert_eq!(world.source.latest().await.unwrap(), None);
    // Also for those who heard of it before.
    assert!(world.source.download(release.program("agent").unwrap(), &program).await.is_err());
    assert!(is_empty(to.path()));
    offer(true);
    assert_eq!(world.source.latest().await.unwrap(), Some(release));
}

#[tokio::test]
async fn updates_stop_for_those_who_are_connected_already() {
    let world = world().await;
    world.publish("9.8.7", b"a bad one");
    let (mut reader, mut writer) = net::open_updates(&world.source.server).await.unwrap();
    // Time for the server to notice the connection.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let db = Db::open(&world.folder.path().join("server.db")).unwrap();
    db.change_setting(ServerSetting::OfferUpdates(false)).unwrap();
    write_msg(&mut writer, &UpdateRequest::File("agent_test".into())).await.unwrap();
    assert_eq!(read_msg::<Option<u64>>(&mut reader, 1024).await.unwrap(), None);
}

#[tokio::test]
async fn updates_stop_for_those_who_are_downloading() {
    let world = world().await;
    // Much more than what is on its way at any time.
    let contents = vec![7; 64 << 20];
    world.publish("9.8.7", &contents);
    let (mut reader, mut writer) = net::open_updates(&world.source.server).await.unwrap();
    write_msg(&mut writer, &UpdateRequest::File("agent_test".into())).await.unwrap();
    assert_eq!(read_msg::<Option<u64>>(&mut reader, 1024).await.unwrap(), Some(contents.len() as u64));
    let db = Db::open(&world.folder.path().join("server.db")).unwrap();
    db.change_setting(ServerSetting::OfferUpdates(false)).unwrap();
    let mut received = Vec::new();
    // Can also end with an error.
    let _ = tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut received).await;
    assert!(received.len() < contents.len(), "{}", received.len());
}
