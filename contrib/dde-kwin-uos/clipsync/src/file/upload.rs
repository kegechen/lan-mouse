//! Windows → Linux 推送的发送侧（跨平台 tokio，可在任意平台单测）。
//!
//! Windows 复制文件后先发 FILE_OFFER；对端准备好后回 FILE_PULL，这里收到后在后台
//! 把该 session 的文件逐个推到对端数据端口（每个文件一条连接，握手见 `UploadReq`）。
//! 数据端口开在 Linux 侧，Windows 只发起出站连接，不需要防火墙放行入站。

use crate::file::manifest::BuiltOffer;
use crate::proto::UploadReq;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct OutFile {
    pub file_id: u32,
    pub path: PathBuf,
    pub size: u64,
}

/// 清单里需要传字节的文件（目录与空文件对端直接建，不用传）。
pub fn files_to_push(built: &BuiltOffer) -> Vec<OutFile> {
    built
        .manifest
        .entries
        .iter()
        .filter(|e| !e.is_dir && e.size > 0)
        .filter_map(|e| {
            Some(OutFile {
                file_id: e.file_id,
                path: built.paths.get(&e.file_id)?.clone(),
                size: e.size,
            })
        })
        .collect()
}

pub struct Uploader {
    target: String,
    key: Vec<u8>,
    /// 最新一次本机复制的 session；推送途中变了（用户又复制了别的）就放弃旧的
    current: Arc<AtomicU32>,
    outgoing: Mutex<Option<(u32, Vec<OutFile>)>>,
}

impl Uploader {
    /// `target` 为对端 "host:data_port"。
    pub fn new(target: String, key: Vec<u8>) -> Self {
        Self {
            target,
            key,
            current: Arc::new(AtomicU32::new(0)),
            outgoing: Mutex::new(None),
        }
    }

    /// 本机复制了新一组文件（已发 offer）：记下待推送清单。
    pub fn set_outgoing(&self, session: u32, files: Vec<OutFile>) {
        self.current.store(session, Ordering::SeqCst);
        *self.outgoing.lock().unwrap() = Some((session, files));
    }

    /// 收到 FILE_PULL：后台推送该 session 的全部文件。须在 tokio 运行时内调用。
    pub fn start(&self, session: u32) {
        let files = match &*self.outgoing.lock().unwrap() {
            Some((s, f)) if *s == session => f.clone(),
            _ => {
                log::warn!("FILE_PULL for stale session {session}; ignored");
                return;
            }
        };
        let target = self.target.clone();
        let key = self.key.clone();
        let current = self.current.clone();
        tokio::spawn(async move {
            let total: u64 = files.iter().map(|f| f.size).sum();
            let started = Instant::now();
            match push_session(&target, &key, session, &files, &current).await {
                Ok(()) => log::info!(
                    "pushed session {session}: {} files, {} KiB in {:.1}s",
                    files.len(),
                    total >> 10,
                    started.elapsed().as_secs_f32()
                ),
                Err(e) => log::warn!("push session {session} failed: {e}"),
            }
        });
    }
}

/// 逐个推送；任一文件失败即中止（对端那个 session 就不会上剪贴板）。
pub async fn push_session(
    target: &str,
    key: &[u8],
    session: u32,
    files: &[OutFile],
    current: &AtomicU32,
) -> std::io::Result<()> {
    for f in files {
        push_file(target, key, session, f, current)
            .await
            .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", f.path.display())))?;
    }
    Ok(())
}

fn superseded() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "superseded by a newer copy",
    )
}

async fn push_file(
    target: &str,
    key: &[u8],
    session: u32,
    f: &OutFile,
    current: &AtomicU32,
) -> std::io::Result<()> {
    if current.load(Ordering::SeqCst) != session {
        return Err(superseded());
    }
    let mut file = tokio::fs::File::open(&f.path).await?;
    let mut sock = timeout(IO_TIMEOUT, TcpStream::connect(target)).await??;
    sock.set_nodelay(true).ok();
    let req = UploadReq {
        session_id: session,
        file_id: f.file_id,
        size: f.size,
    };
    sock.write_all(&req.encode(key)).await?;
    let status = timeout(IO_TIMEOUT, sock.read_u8()).await??;
    if status != 0 {
        return Err(std::io::Error::other(format!("peer refused (status {status})")));
    }
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = f.size;
    while remaining > 0 {
        if current.load(Ordering::SeqCst) != session {
            return Err(superseded());
        }
        let want = remaining.min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..want]).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "file shrank since it was copied",
            ));
        }
        timeout(IO_TIMEOUT, sock.write_all(&buf[..n])).await??;
        remaining -= n as u64;
    }
    sock.flush().await?;
    // 对端落盘后回 0；期间来了新 offer 时对端直接断开
    match timeout(IO_TIMEOUT, sock.read_u8()).await? {
        Ok(0) => Ok(()),
        Ok(s) => Err(std::io::Error::other(format!("peer failed to store (status {s})"))),
        Err(_) => Err(superseded()),
    }
}
