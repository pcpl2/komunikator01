//! Taking a new release over the network (`komunikator-publish/1`; see docs/updates.md). There
//! is no login: the release key's signature is the permission, checked before any of the file
//! is read. Clients still trust only their own check, so a mistake here cannot reach them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use protocol::update::{
    is_newer, release_file_name, verify_manifest, Manifest, PublishReply, MAX_MANIFEST, MAX_RELEASE_SIZE,
};
use quinn::{Connection, RecvStream, SendStream, VarInt};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

use crate::conn::CLOSE_PROTOCOL;
use crate::slots::Slots;
use crate::updates::{read_manifest, CLOSE_BUSY, LINGER, REQUEST_TIMEOUT, TRANSFER_TIMEOUT};

const PER_IP: usize = 4;
const TOTAL: usize = 20;
/// Names starting with a dot are never handed out (`plain_file_name`).
const FILE_TMP: &str = ".release.tmp";
const MANIFEST_TMP: &str = ".manifest.tmp";

/// Where releases arrive (`data_dir/updates`).
pub(crate) struct Inbox {
    dir: PathBuf,
    key: Option<[u8; 32]>,
    slots: Arc<Slots>,
    /// Held while a release is received: one at a time.
    writing: tokio::sync::Mutex<()>,
}

impl Inbox {
    pub(crate) fn new(data_dir: &Path, key: Option<[u8; 32]>) -> Inbox {
        Inbox { dir: data_dir.join("updates"), key, slots: Slots::new(PER_IP, TOTAL), writing: Default::default() }
    }

    /// Everything after the manifest has arrived; the answer to finish with.
    async fn receive(&self, bytes: &[u8], send: &mut SendStream, recv: &mut RecvStream) -> PublishReply {
        let Some(key) = &self.key else { return PublishReply::Disabled };
        let Ok(m) = verify_manifest(key, bytes) else { return PublishReply::Rejected };
        if m.file != release_file_name(m.version) || !(1..=MAX_RELEASE_SIZE).contains(&m.size) {
            return PublishReply::Rejected;
        }
        let Ok(_writing) = self.writing.try_lock() else { return PublishReply::Busy };
        if let Some(current) = read_manifest(&self.dir).await {
            if current == bytes {
                // Without its whole file it is no release yet: take the file again.
                if tokio::fs::metadata(self.dir.join(&m.file)).await.is_ok_and(|f| f.len() == m.size) {
                    return PublishReply::AlreadyPublished;
                }
            } else if verify_manifest(key, &current).is_ok_and(|c| !is_newer(m.version, c.version)) {
                return PublishReply::NotNewer;
            }
        }
        let result = self.store(&m, bytes, send, recv).await;
        for tmp in [FILE_TMP, MANIFEST_TMP] {
            let _ = tokio::fs::remove_file(self.dir.join(tmp)).await;
        }
        match result {
            Ok(()) => PublishReply::Published,
            Err(reply) => reply,
        }
    }

    /// The file first and the manifest last, each renamed into place when complete: a client
    /// never sees a manifest whose file is missing or partial.
    async fn store(
        &self,
        m: &Manifest,
        manifest: &[u8],
        send: &mut SendStream,
        recv: &mut RecvStream,
    ) -> Result<(), PublishReply> {
        let storage = |e: std::io::Error| {
            tracing::warn!(dir = %self.dir.display(), "cannot store the release: {e}");
            PublishReply::Storage
        };
        let mut file = create(&self.dir.join(FILE_TMP)).await.map_err(storage)?;
        let gone = PublishReply::WrongFile;
        send.write_all(&[PublishReply::Send as u8]).await.map_err(|_| gone)?;
        let transfer = async {
            let (mut hash, mut left) = (Sha256::new(), m.size);
            while let Some(chunk) = recv.read_chunk(64 * 1024, true).await.map_err(|_| gone)? {
                left = left.checked_sub(chunk.bytes.len() as u64).ok_or(gone)?;
                hash.update(&chunk.bytes);
                file.write_all(&chunk.bytes).await.map_err(storage)?;
            }
            let whole = left == 0 && <[u8; 32]>::from(hash.finalize()) == m.sha256;
            whole.then_some(()).ok_or(gone)
        };
        timeout(TRANSFER_TIMEOUT, transfer).await.unwrap_or(Err(gone))?;
        file.sync_all().await.map_err(storage)?;
        drop(file);
        tokio::fs::rename(self.dir.join(FILE_TMP), self.dir.join(&m.file)).await.map_err(storage)?;

        let mut file = create(&self.dir.join(MANIFEST_TMP)).await.map_err(storage)?;
        file.write_all(manifest).await.map_err(storage)?;
        file.sync_all().await.map_err(storage)?;
        drop(file);
        tokio::fs::rename(self.dir.join(MANIFEST_TMP), self.dir.join("manifest.bin")).await.map_err(storage)
    }
}

/// A new file, never one that is already there (it could be a link to somewhere else).
async fn create(path: &Path) -> std::io::Result<tokio::fs::File> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    tokio::fs::OpenOptions::new().write(true).create_new(true).open(path).await
}

pub(crate) async fn serve(conn: Connection, inbox: Arc<Inbox>) {
    let ip = conn.remote_address().ip();
    let Some(_slot) = inbox.slots.take(ip) else {
        tracing::info!(%ip, "publish connection refused: too many");
        conn.close(VarInt::from_u32(CLOSE_BUSY), b"busy");
        return;
    };
    let read = async {
        let (send, mut recv) = conn.accept_bi().await.ok()?;
        let mut len = [0u8; 4];
        recv.read_exact(&mut len).await.ok()?;
        let len = u32::from_le_bytes(len) as usize;
        if !(1..=MAX_MANIFEST).contains(&len) {
            return None;
        }
        let mut manifest = vec![0u8; len];
        recv.read_exact(&mut manifest).await.ok()?;
        Some((send, recv, manifest))
    };
    let Ok(Some((mut send, mut recv, manifest))) = timeout(REQUEST_TIMEOUT, read).await else {
        conn.close(VarInt::from_u32(CLOSE_PROTOCOL), b"protocol violation");
        return;
    };
    conn.set_max_concurrent_bi_streams(VarInt::from_u32(0));
    let reply = inbox.receive(&manifest, &mut send, &mut recv).await;
    tracing::info!(%ip, ?reply, "release upload");
    let answer = async {
        send.write_all(&[reply as u8]).await.ok()?;
        send.finish().ok()?;
        send.stopped().await.ok()
    };
    let _ = timeout(LINGER, answer).await;
    conn.close(VarInt::from_u32(0), b"");
}
