//! 数据服务（tokio）：独立数据连接的服务端。
//!
//! 跨平台（tokio + std::fs）：Linux 侧运行以按 offset 流式回传文件字节，
//! 集成测试在任意平台（含 Windows）跑得通。握手认证走 HMAC-SHA256
//! （见 `crate::proto::DataReq`），并校验 session_id 防旧会话串读。
//!
//! 线上时序（拉取，Linux → Windows）：
//! 1. 客户端连上 → 发 53 字节握手 `DataReq::encode`
//! 2. 服务端 `decode_and_verify`：HMAC 不过 → 静默断连（不回 status）
//! 3. session/file 校验：不匹配 → 回单字节非零 status 后断
//! 4. OK → 回 status=0，然后从 `offset` 起用固定 256KB 缓冲 pump 到 EOF
//!
//! 推送（Windows → Linux）：握手换成 `UploadReq`（魔数 `LMFU`，同为 53 字节）。
//! 校验通过回 status=0 → 对端发恰好 `size` 字节 → 写 `.part` 后改名 → 回 status=0 确认。
//! 该 session 的文件全部到齐后经 `incoming_done` 通知剪贴板写入任务。

use crate::file::incoming::{DoneSender, Incoming};
use crate::proto::{DataReq, UploadReq, UPLOAD_MAGIC};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// 推送数据流单次读超时：对端停住不发也不断时及时放弃，别永久占住连接。
const UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 数据服务共享状态：当前有效 session 及其 file_id → 绝对路径映射。
///
/// 与控制侧共享（`Arc<Mutex<..>>`）：复制新一组文件时递增 `session_id`
/// 并替换 `paths`，旧 session 的请求随即被拒（stale）。
pub struct ServerState {
    pub session_id: u32,
    pub paths: HashMap<u32, PathBuf>,
    /// Windows → Linux：正在接收的 session（新 offer 到来时整体替换）
    pub incoming: Option<Incoming>,
    /// 接收完成通知（未启用推送接收时为 `None`）
    pub incoming_done: Option<DoneSender>,
}

impl ServerState {
    pub fn new(incoming_done: Option<DoneSender>) -> Self {
        Self {
            session_id: 0,
            paths: HashMap::new(),
            incoming: None,
            incoming_done,
        }
    }
}

/// 接受数据连接的主循环：每个连接派生一个 task 走 `handle`。
pub async fn serve(listener: TcpListener, state: Arc<Mutex<ServerState>>, key: Vec<u8>) {
    loop {
        let (sock, _) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                // accept 持续失败（如 FD 耗尽）时退避，避免 100% CPU 空转
                log::warn!("data accept error: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let state = state.clone();
        let key = key.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(sock, state, key).await {
                log::debug!("data conn ended: {e}");
            }
        });
    }
}

async fn handle(
    mut sock: TcpStream,
    state: Arc<Mutex<ServerState>>,
    key: Vec<u8>,
) -> std::io::Result<()> {
    let _ = sock.set_nodelay(true);
    let mut hs = [0u8; 53];
    // 握手读超时：防 slow-loris（连上只发 <53 字节再挂起，永久占住 task/FD）。
    match tokio::time::timeout(std::time::Duration::from_secs(10), sock.read_exact(&mut hs)).await {
        Ok(r) => r?,
        Err(_) => {
            log::warn!("data handshake read timed out");
            return Ok(());
        }
    };
    if &hs[0..4] == UPLOAD_MAGIC {
        return handle_upload(sock, &hs, state, &key).await;
    }
    let req = match DataReq::decode_and_verify(&hs, &key) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("handshake reject: {e}");
            return Ok(()); // 认证失败直接断，不回 status
        }
    };
    // 查 session + file_id
    let path = {
        let st = state.lock().await;
        if st.session_id != req.session_id {
            drop(st);
            let _ = sock.write_u8(1).await;
            return Ok(());
        }
        match st.paths.get(&req.file_id).cloned() {
            Some(p) => p,
            None => {
                drop(st);
                let _ = sock.write_u8(2).await;
                return Ok(());
            }
        }
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            let _ = sock.write_u8(3).await;
            return Ok(());
        }
    };
    if req.offset > 0 {
        file.seek(std::io::SeekFrom::Start(req.offset)).await?;
    }
    sock.write_u8(0).await?; // status OK
                             // 固定缓冲 pump，内存恒定
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        sock.write_all(&buf[..n]).await?;
    }
    sock.flush().await?;
    Ok(())
}

/// 接收一个推送文件。status：1 = session 不对，2 = 文件不在待收清单/大小不符，
/// 3 = 本地建文件失败；0 = 可以发 / 已落盘。
async fn handle_upload(
    mut sock: TcpStream,
    hs: &[u8],
    state: Arc<Mutex<ServerState>>,
    key: &[u8],
) -> std::io::Result<()> {
    let req = match UploadReq::decode_and_verify(hs, key) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("upload handshake reject: {e}");
            return Ok(()); // 认证失败直接断，不回 status
        }
    };
    let dest = {
        let st = state.lock().await;
        let Some(inc) = st.incoming.as_ref().filter(|i| i.session_id == req.session_id) else {
            drop(st);
            let _ = sock.write_u8(1).await;
            return Ok(());
        };
        match inc.files.get(&req.file_id) {
            Some((p, size)) if *size == req.size => p.clone(),
            _ => {
                drop(st);
                let _ = sock.write_u8(2).await;
                return Ok(());
            }
        }
    };
    let part = {
        let mut name = dest.file_name().unwrap_or_default().to_os_string();
        name.push(".clipsync-part");
        dest.with_file_name(name)
    };
    let mut file = match tokio::fs::File::create(&part).await {
        Ok(f) => f,
        Err(e) => {
            log::warn!("create {}: {e}", part.display());
            let _ = sock.write_u8(3).await;
            return Ok(());
        }
    };
    sock.write_u8(0).await?;

    let received = receive_exact(&mut sock, &mut file, req.size).await;
    drop(file);
    if let Err(e) = received {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e);
    }

    // 落盘：仍是当前 session 才改名（期间来了新 offer 就丢弃）
    let mut guard = state.lock().await;
    let st = &mut *guard;
    let Some(inc) = st
        .incoming
        .as_mut()
        .filter(|i| i.session_id == req.session_id)
    else {
        drop(guard);
        let _ = tokio::fs::remove_file(&part).await;
        return Ok(());
    };
    tokio::fs::rename(&part, &dest).await?;
    inc.files.remove(&req.file_id);
    let done = if inc.files.is_empty() {
        Some((inc.session_id, inc.roots.clone(), st.incoming_done.clone()))
    } else {
        None
    };
    drop(guard);
    let _ = sock.write_u8(0).await;
    if let Some((session, roots, Some(tx))) = done {
        let _ = tx.send((session, roots));
    }
    Ok(())
}

async fn receive_exact(
    sock: &mut TcpStream,
    file: &mut tokio::fs::File,
    size: u64,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = size;
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = match tokio::time::timeout(UPLOAD_READ_TIMEOUT, sock.read(&mut buf[..want])).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "upload stalled",
                ))
            }
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("upload ended early, {remaining} bytes missing"),
            ));
        }
        file.write_all(&buf[..n]).await?;
        remaining -= n as u64;
    }
    file.flush().await
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::DataReq;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Mutex;

    async fn spawn_server(
        paths: HashMap<u32, std::path::PathBuf>,
        session: u32,
        key: Vec<u8>,
    ) -> u16 {
        let mut st = ServerState::new(None);
        st.session_id = session;
        st.paths = paths;
        let state = Arc::new(Mutex::new(st));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve(listener, state, key));
        port
    }

    #[tokio::test]
    async fn serves_bytes_from_offset_and_rejects_bad_key() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a.bin");
        std::fs::write(&f, b"0123456789").unwrap();
        let mut paths = HashMap::new();
        paths.insert(1u32, f);
        let key = b"k".to_vec();
        let port = spawn_server(paths, 7, key.clone()).await;

        // 正确请求：从 offset=3 读
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(
            &DataReq {
                session_id: 7,
                file_id: 1,
                offset: 3,
            }
            .encode(&key),
        )
        .await
        .unwrap();
        let status = s.read_u8().await.unwrap();
        assert_eq!(status, 0);
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"3456789");

        // 错误 key：连接被拒（读不到 status=0）
        let mut s2 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s2.write_all(
            &DataReq {
                session_id: 7,
                file_id: 1,
                offset: 0,
            }
            .encode(b"wrong"),
        )
        .await
        .unwrap();
        assert!(s2.read_u8().await.is_err() || s2.read_u8().await.unwrap() != 0);

        // stale session：拒
        let mut s3 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s3.write_all(
            &DataReq {
                session_id: 999,
                file_id: 1,
                offset: 0,
            }
            .encode(&key),
        )
        .await
        .unwrap();
        assert_ne!(s3.read_u8().await.unwrap(), 0);
    }

    /// Windows → Linux：offer → 建目录 → 推送 → 全部到齐通知；旧 session 推送被拒。
    #[tokio::test]
    async fn upload_roundtrip_notifies_when_complete() {
        use crate::file::incoming::IncomingCtx;
        use crate::file::manifest::build_manifest;
        use crate::file::upload::{files_to_push, push_session};
        use std::sync::atomic::AtomicU32;

        // 发送侧（模拟 Windows）：一个目录 + 一个大于缓冲区的文件 + 空文件
        let src = tempfile::tempdir().unwrap();
        let folder = src.path().join("folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        let big: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(folder.join("sub").join("big.bin"), &big).unwrap();
        std::fs::write(folder.join("empty"), b"").unwrap();
        let top = src.path().join("top.txt");
        std::fs::write(&top, b"hello").unwrap();
        let built = build_manifest(4, &[folder, top]);

        // 接收侧（模拟 Linux）
        let dst = tempfile::tempdir().unwrap();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(ServerState::new(Some(done_tx.clone()))));
        let key = b"k".to_vec();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(serve(listener, state.clone(), key.clone()));
        let ctx = IncomingCtx {
            state: state.clone(),
            base: dst.path().to_path_buf(),
            max_bytes: 1 << 30,
            done: done_tx,
        };
        let session = ctx.accept_offer(built.manifest.clone()).await.unwrap();
        assert_eq!(session, Some(4));

        // 推错 session：对端拒绝
        let files = files_to_push(&built);
        assert_eq!(files.len(), 2);
        let stale = AtomicU32::new(3);
        assert!(push_session(&target, &key, 3, &files, &stale).await.is_err());

        let current = AtomicU32::new(4);
        push_session(&target, &key, 4, &files, &current).await.unwrap();
        let (s, roots) = done_rx.recv().await.unwrap();
        let base = dst.path().join("4");
        assert_eq!(s, 4);
        assert_eq!(roots, vec![base.join("folder"), base.join("top.txt")]);
        assert_eq!(
            std::fs::read(base.join("folder").join("sub").join("big.bin")).unwrap(),
            big
        );
        assert_eq!(std::fs::read(base.join("top.txt")).unwrap(), b"hello");
        assert!(base.join("folder").join("empty").is_file());
    }
}
