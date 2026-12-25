//! Handing a new release to a running server (`komunikator-publish/1`).

use std::path::PathBuf;
use std::time::Duration;

use client_core::update::{fetch_file, fetch_manifest, publish};
use ed25519_dalek::SigningKey;
use protocol::update::{release_file_name, sign_manifest, Manifest, PublishReply, Version, MAX_MANIFEST, PUBLISH_ALPN};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use server::{RunningServer, ServerConfig};
use sha2::{Digest, Sha256};
use tokio::time::timeout;

struct Rig {
    dir: tempfile::TempDir,
    srv: RunningServer,
    addr: String,
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[3; 32])
}

impl Rig {
    async fn new(release_key: Option<[u8; 32]>) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let config = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            data_dir: dir.path().to_owned(),
            users: vec![],
            public_address: None,
        };
        let srv = server::start_with_release_key(config, release_key).await.unwrap();
        let addr = srv.local_addr().to_string();
        std::fs::create_dir_all(dir.path().join("updates")).unwrap();
        Rig { dir, srv, addr }
    }

    async fn ready() -> Rig {
        Rig::new(Some(key().verifying_key().to_bytes())).await
    }

    fn updates(&self) -> PathBuf {
        self.dir.path().join("updates")
    }

    /// File names in `updates`, sorted.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.updates())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    async fn publish(&self, manifest: &[u8], file: &[u8]) -> PublishReply {
        publish(&self.addr, self.srv.fingerprint(), manifest, file).await.unwrap()
    }

    async fn manifest(&self) -> Option<Vec<u8>> {
        fetch_manifest(&self.addr, self.srv.fingerprint()).await.unwrap()
    }

    async fn open(&self) -> (Endpoint, Connection, SendStream, RecvStream) {
        let mut endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let config = client_core::net::client_config_with_alpn(self.srv.fingerprint(), PUBLISH_ALPN).unwrap();
        endpoint.set_default_client_config(config);
        let conn =
            endpoint.connect(self.srv.local_addr(), client_core::net::SERVER_NAME).unwrap().await.unwrap();
        let (send, recv) = conn.open_bi().await.unwrap();
        (endpoint, conn, send, recv)
    }
}

fn content(seed: u32) -> Vec<u8> {
    // Longer than the server's receive window, not a multiple of any power of two.
    (0..400_001u32).map(|i| (i.wrapping_mul(7) + seed) as u8).collect()
}

fn describe(version: &str, file: &[u8]) -> Manifest {
    let version = Version::parse(version).unwrap();
    Manifest {
        version,
        file: release_file_name(version),
        size: file.len() as u64,
        sha256: Sha256::digest(file).into(),
    }
}

fn signed(version: &str, file: &[u8]) -> Vec<u8> {
    sign_manifest(&key(), &describe(version, file))
}

fn framed(manifest: &[u8]) -> Vec<u8> {
    [&(manifest.len() as u32).to_le_bytes()[..], manifest].concat()
}

#[tokio::test]
async fn a_signed_release_reaches_the_clients() {
    let rig = Rig::ready().await;
    let file = content(1);
    let manifest = signed("0.2.0", &file);
    assert_eq!(rig.publish(&manifest, &file).await, PublishReply::Published);
    assert_eq!(rig.manifest().await, Some(manifest));
    let got = fetch_file(&rig.addr, rig.srv.fingerprint(), "komunikator-0.2.0.exe", file.len() as u64).await;
    assert!(got.unwrap() == file, "file content differs");
    assert_eq!(rig.files(), ["komunikator-0.2.0.exe", "manifest.bin"], "nothing temporary is left");
}

#[tokio::test]
async fn a_newer_release_replaces_the_current_one() {
    let rig = Rig::ready().await;
    let (old, new) = (content(1), content(2));
    assert_eq!(rig.publish(&signed("0.1.9", &old), &old).await, PublishReply::Published);
    let manifest = signed("0.1.10", &new);
    assert_eq!(rig.publish(&manifest, &new).await, PublishReply::Published);
    assert_eq!(rig.manifest().await, Some(manifest));
}

#[tokio::test]
async fn an_older_or_different_same_version_is_refused() {
    let rig = Rig::ready().await;
    let (a, b) = (content(1), content(2));
    let current = signed("0.2.0", &a);
    assert_eq!(rig.publish(&current, &a).await, PublishReply::Published);
    assert_eq!(rig.publish(&signed("0.1.9", &b), &b).await, PublishReply::NotNewer);
    assert_eq!(rig.publish(&signed("0.2.0", &b), &b).await, PublishReply::NotNewer);
    assert_eq!(rig.manifest().await, Some(current));
}

#[tokio::test]
async fn sending_the_same_release_again_is_fine() {
    let rig = Rig::ready().await;
    let file = content(1);
    let manifest = signed("0.2.0", &file);
    assert_eq!(rig.publish(&manifest, &file).await, PublishReply::Published);
    assert_eq!(rig.publish(&manifest, &file).await, PublishReply::AlreadyPublished);
    // The manifest without its file is no release: sending it again repairs it.
    std::fs::remove_file(rig.updates().join("komunikator-0.2.0.exe")).unwrap();
    assert_eq!(rig.publish(&manifest, &file).await, PublishReply::Published);
    assert_eq!(rig.files(), ["komunikator-0.2.0.exe", "manifest.bin"]);
}

#[tokio::test]
async fn only_the_release_key_counts() {
    let rig = Rig::ready().await;
    let file = content(1);
    let foreign = sign_manifest(&SigningKey::from_bytes(&[4; 32]), &describe("0.2.0", &file));
    assert_eq!(rig.publish(&foreign, &file).await, PublishReply::Rejected);
    assert_eq!(rig.publish(b"not a manifest", &file).await, PublishReply::Rejected);
    assert_eq!(rig.files(), [""; 0]);
}

#[tokio::test]
async fn a_signed_manifest_must_name_its_own_release_file() {
    let rig = Rig::ready().await;
    let file = content(1);
    for name in ["manifest.bin", "komunikator-0.3.0.exe", "a.exe"] {
        let m = Manifest { file: name.into(), ..describe("0.2.0", &file) };
        assert_eq!(rig.publish(&sign_manifest(&key(), &m), &file).await, PublishReply::Rejected, "{name}");
    }
    for size in [0, protocol::update::MAX_RELEASE_SIZE + 1] {
        let m = Manifest { size, ..describe("0.2.0", &file) };
        assert_eq!(rig.publish(&sign_manifest(&key(), &m), &file).await, PublishReply::Rejected, "{size}");
    }
    assert_eq!(rig.files(), [""; 0]);
}

#[tokio::test]
async fn a_file_that_does_not_match_changes_nothing() {
    let rig = Rig::ready().await;
    let (good, mut bad) = (content(1), content(1));
    let current = signed("0.1.0", &good);
    assert_eq!(rig.publish(&current, &good).await, PublishReply::Published);
    let next = signed("0.2.0", &good);
    bad[399_999] ^= 1;
    assert_eq!(rig.publish(&next, &bad).await, PublishReply::WrongFile);
    assert_eq!(rig.publish(&next, &good[..good.len() - 1]).await, PublishReply::WrongFile);
    assert_eq!(rig.publish(&next, &[&good[..], b"x"].concat()).await, PublishReply::WrongFile);
    assert_eq!(rig.manifest().await, Some(current));
    assert_eq!(rig.files(), ["komunikator-0.1.0.exe", "manifest.bin"]);
}

#[tokio::test]
async fn a_broken_upload_changes_nothing_and_frees_the_server() {
    let rig = Rig::ready().await;
    let file = content(1);
    let manifest = signed("0.2.0", &file);
    let (_endpoint, conn, mut send, mut recv) = rig.open().await;
    send.write_all(&framed(&manifest)).await.unwrap();
    let mut reply = [9u8];
    recv.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [PublishReply::Send as u8]);
    send.write_all(&file[..100_000]).await.unwrap();
    // Meanwhile a second upload has to wait its turn.
    assert_eq!(rig.publish(&manifest, &file).await, PublishReply::Busy);
    assert_eq!(rig.manifest().await, None);
    conn.close(0u32.into(), b"");
    let mut last = PublishReply::Busy;
    for _ in 0..50 {
        last = rig.publish(&manifest, &file).await;
        if last != PublishReply::Busy {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(last, PublishReply::Published);
    assert_eq!(rig.files(), ["komunikator-0.2.0.exe", "manifest.bin"]);
}

#[tokio::test]
async fn a_server_without_the_key_takes_nothing() {
    let rig = Rig::new(None).await;
    let file = content(1);
    assert_eq!(rig.publish(&signed("0.2.0", &file), &file).await, PublishReply::Disabled);
    assert_eq!(rig.files(), [""; 0]);
}

#[tokio::test]
async fn an_unwritable_directory_is_reported() {
    let rig = Rig::ready().await;
    std::fs::remove_dir(rig.updates()).unwrap();
    std::fs::write(rig.updates(), b"not a directory").unwrap();
    let file = content(1);
    assert_eq!(rig.publish(&signed("0.2.0", &file), &file).await, PublishReply::Storage);
}

#[tokio::test]
async fn a_malformed_request_is_cut_off() {
    let rig = Rig::ready().await;
    for bad in [&0u32.to_le_bytes()[..], &(MAX_MANIFEST as u32 + 1).to_le_bytes(), &[1, 0]] {
        let (_endpoint, _conn, mut send, mut recv) = rig.open().await;
        send.write_all(bad).await.unwrap();
        send.finish().unwrap();
        let got = timeout(Duration::from_secs(5), recv.read_to_end(16)).await.expect("closed at once");
        assert!(got.is_err(), "{bad:?}");
    }
}
