//! clipsync — 跨平台双向剪贴板同步 daemon。
//!
//! 设计：单 TCP 连接 + TLV 帧协议 + 防 echo（hash 去重）+ 500ms 轮询。
//!
//! ## 帧协议（version 1）
//!
//! 每帧独立：
//! ```text
//! [u8 type][u32 BE length][N bytes payload]
//! ```
//!
//! type:
//!   - `0x01` = UTF-8 text
//!   - `0x02` = PNG image（≤ 64 MiB；其它帧 ≤ 16 MiB）
//!   - `0x03` = files list   (RESERVED, not used — 文件走 0x10..0x12)
//!   - `0x10`/`0x11`/`0x12` = FILE_OFFER / FILE_REVOKE / FILE_PULL
//!
//! ## 扩展点
//!
//! 添加新 clipboard 类型时改 4 个地方：
//! 1. `ClipboardItem` enum 加 variant
//! 2. `ClipboardItem::type_byte()` / `payload()` 加分支
//! 3. `handle_connection()` 收帧处加 type 分支
//! 4. `LocalClipboard::read()` / `write_local_clipboard()` 加平台实现
//!
//! 剪贴板条目与平台读写在 `clipboard_text`，图片编解码在 `clipboard_image`；
//! 文件传输协议/清单在 `proto` / `file`。

use clap::Parser;
use clipsync::clipboard_image::MAX_PNG_BYTES;
use clipsync::clipboard_text::{write_local_clipboard, ClipboardItem, LocalClipboard, LocalRead};
use log::{debug, error, info, warn};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;

#[cfg(windows)]
use clipsync::file::clipboard_owner::{run_owner, OwnerMsg};

/// 收到对端文件帧时的处理句柄。
///
/// Windows：FILE_OFFER/FILE_REVOKE 转给 STA owner 线程上剪贴板（Linux → Windows）；
/// FILE_PULL 交给 `uploader` 把本机复制的文件推过去（Windows → Linux）。
#[cfg(windows)]
#[derive(Clone)]
struct FileSink {
    owner: std::sync::mpsc::Sender<OwnerMsg>,
    /// 未配置 --data-key 时为 `None`（不发本机文件 offer）
    uploader: Option<Arc<clipsync::file::upload::Uploader>>,
}

/// Linux：收到 Windows 的 FILE_OFFER 时准备接收；文件功能关闭（无 --data-key）时为 `None`。
#[cfg(unix)]
type FileSink = Option<Arc<clipsync::file::incoming::IncomingCtx>>;

/// 本机文件 offer 来源：本机文件剪贴板轮询产出的 `Manifest` 通道（`watch`，始终保留
/// 最新一次复制的清单）。两端都有：Linux 复制 → 发给 Windows，Windows 复制 → 发给 Linux。
///
/// `handle_connection` 在 `select!` 里监听它，一旦本机复制了新文件就写
/// FILE_OFFER(0x10) 帧给 peer。
type FileOfferSource = watch::Receiver<Option<clipsync::proto::Manifest>>;

#[derive(Parser, Debug)]
#[command(about = "Tiny bidirectional clipboard sync (text, images, files)")]
struct Args {
    /// 监听模式：listen 在指定地址等对端连接（被动端，如 UOS）
    #[arg(long, value_name = "IP:PORT", group = "mode")]
    listen: Option<String>,

    /// 连接模式：connect 到对端地址（主动端，如 Windows）
    #[arg(long, value_name = "HOST:PORT", group = "mode")]
    connect: Option<String>,

    /// 轮询本地剪贴板的间隔（毫秒）
    #[arg(long, default_value_t = 500)]
    poll_ms: u64,

    /// 重连间隔（仅 connect 模式生效）
    #[arg(long, default_value_t = 3000)]
    reconnect_ms: u64,

    /// 文件数据连接端口：Windows 粘贴时连对端此端口按需拉文件字节（与 Linux 端一致）。
    #[arg(long, default_value_t = 4645)]
    file_data_port: u16,

    /// 数据连接 HMAC 共享密钥（与对端 authentication_key 一致）。空串仅用于测试，不安全。
    #[arg(long, default_value = "")]
    data_key: String,

    /// （Linux 端）对端复制的文件总大小超过此值（MiB）就不自动接收。
    /// Windows → Linux 是复制时就整体传过来（Linux 文件管理器粘贴不支持按需拉取），
    /// 上限防止在 Windows 上随手复制个大文件就占满网络和磁盘。
    #[arg(long, default_value_t = 1024)]
    max_incoming_mb: u64,
}

// ===========================================================================
// Frame I/O
// ===========================================================================

/// 写一帧任意 `type/payload`（线上格式 `[u8 type][u32 BE len][payload]`）。
/// 文本 / 图片 / FILE_OFFER 帧都走它，保证线上编码一致。
async fn write_raw_frame<W: AsyncWrite + Unpin>(
    stream: &mut W,
    type_byte: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut head = [0u8; 5];
    head[0] = type_byte;
    head[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    stream.write_all(&head).await?;
    // 图片帧几 MB，别为了拼帧头再拷一遍
    stream.write_all(payload).await?;
    stream.flush().await
}

async fn write_frame<W: AsyncWrite + Unpin>(
    stream: &mut W,
    item: &ClipboardItem,
) -> std::io::Result<()> {
    write_raw_frame(stream, item.type_byte(), item.payload()).await
}

/// 单帧上限：图片帧放宽到 [`MAX_PNG_BYTES`]，其它帧仍是 16 MiB。
fn frame_limit(type_byte: u8) -> usize {
    match type_byte {
        0x02 => MAX_PNG_BYTES,
        _ => 16 * 1024 * 1024,
    }
}

/// 取本机下一次文件 offer（供 `handle_connection` 的 `select!` 使用）。
///
/// 等 `watch` 通道产生新 `Manifest`；通道被关闭（文件功能未启用时发送端被丢弃）
/// 时退化为永挂，避免忙轮询。
async fn next_file_offer(rx: &mut FileOfferSource) -> Option<clipsync::proto::Manifest> {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
    rx.borrow().clone()
}

/// Windows → Linux：轮询本机剪贴板里资源管理器复制的文件，有新复制就建清单、
/// 交给 `uploader` 记下待推送文件，并经 `offer_tx` 让控制连接发 FILE_OFFER。
#[cfg(windows)]
fn spawn_windows_file_poll(
    uploader: Arc<clipsync::file::upload::Uploader>,
    offer_tx: watch::Sender<Option<clipsync::proto::Manifest>>,
    poll_ms: u64,
) {
    use clipsync::file::detect_win::{clipboard_seq, probe_clipboard_files, Probe};
    tokio::spawn(async move {
        // 启动前就在剪贴板里的内容不算新复制：否则每次重启 clipsync 都会把 Windows
        // 剪贴板里的旧文件推一遍、把 Linux 剪贴板覆盖掉
        let mut last_seq = Some(clipboard_seq());
        let mut last_hash: Option<u64> = None;
        let mut session: u32 = 0;
        loop {
            let seq = clipboard_seq();
            if Some(seq) != last_seq {
                match probe_clipboard_files() {
                    Probe::Busy => {} // 剪贴板被占用：不记序号，下轮重试
                    Probe::NotFiles => {
                        last_seq = Some(seq);
                        last_hash = None;
                    }
                    Probe::Files(paths) => {
                        last_seq = Some(seq);
                        let h = clipsync::file::manifest::files_hash(&paths);
                        if Some(h) != last_hash {
                            last_hash = Some(h);
                            session = session.wrapping_add(1);
                            let s = session;
                            match tokio::task::spawn_blocking(move || {
                                clipsync::file::manifest::build_manifest(s, &paths)
                            })
                            .await
                            {
                                Ok(built) => {
                                    info!(
                                        "local file copy: session {s}, {} entries",
                                        built.manifest.entries.len()
                                    );
                                    uploader
                                        .set_outgoing(s, clipsync::file::upload::files_to_push(&built));
                                    let _ = offer_tx.send(Some(built.manifest));
                                }
                                Err(e) => warn!("build manifest failed: {e}"),
                            }
                        }
                    }
                }
            }
            sleep(Duration::from_millis(poll_ms)).await;
        }
    });
}

/// 读一帧的原始 `(type_byte, payload)`，由调用方按类型分发（Text/Image/FileOffer/…）。
///
/// 不是 cancel-safe 的（读到一半被取消，帧就断在中间了），所以只在专门的读任务里调用，
/// 不能直接放进 `select!`：图片帧要好几秒才收完，期间本机剪贴板一变就会把它打断。
async fn read_raw_frame<R: AsyncRead + Unpin>(stream: &mut R) -> std::io::Result<(u8, Vec<u8>)> {
    let type_byte = stream.read_u8().await?;
    let len = stream.read_u32().await? as usize;
    if len > frame_limit(type_byte) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame too large: {len} (type 0x{type_byte:02x})"),
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok((type_byte, buf))
}

/// 连接结束时停掉读任务（它持有读半边，停掉后 socket 才真正关闭）。
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 控制连接认证用的一次性 nonce：wall-clock 纳秒(8B) + 进程内递增计数(8B)，
/// 保证每次连接 nonce 新鲜（防重放）。挑战-应答的安全性来自 key，而非 nonce
/// 不可预测性，故无需密码学随机数。
fn make_ctrl_nonce() -> [u8; 16] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let ctr = CTR.fetch_add(1, Ordering::Relaxed);
    let mut n = [0u8; 16];
    n[0..8].copy_from_slice(&nanos.to_be_bytes());
    n[8..16].copy_from_slice(&ctr.to_be_bytes());
    n
}

// ===========================================================================
// 主循环
// ===========================================================================

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    // 防 echo：刚刚同步过的内容 hash（双向都用此 hash 拒收/拒发）
    let last_hash: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));

    // 本地剪贴板变化通知 channel（watch = 始终保留最新值，丢弃旧的）
    let (clip_tx, clip_rx) = watch::channel::<Option<ClipboardItem>>(None);

    // 启动本地 clipboard 轮询任务
    {
        let last_hash = last_hash.clone();
        let poll_ms = args.poll_ms;
        tokio::spawn(async move {
            let mut local = LocalClipboard::new();
            let mut last_seen: Option<u64> = None;
            loop {
                // 读剪贴板会起子进程 / 解码图片，挪出 async 线程跑
                match tokio::task::block_in_place(|| local.read()) {
                    LocalRead::Item(item) => {
                        let h = item.hash();
                        let synced_h = *last_hash.lock().unwrap();
                        // 跳过自己刚 write 进去的（peer 推过来的，会触发 read 检测到）
                        if Some(h) == synced_h {
                            last_seen = Some(h);
                        } else if Some(h) != last_seen {
                            match &item {
                                ClipboardItem::Image(img) => info!("local image copied: {img:?}"),
                                ClipboardItem::Text(_) => debug!("local clipboard changed (hash {h:x})"),
                            }
                            last_seen = Some(h);
                            let _ = clip_tx.send(Some(item));
                        }
                    }
                    LocalRead::Unchanged => {}
                    LocalRead::Empty => {
                        // 剪贴板变成空 / 文件 / 不支持的格式：清掉记录，之后再复制同一段文本也要
                        // 重新同步（否则「复制 abc → 复制文件 → 再复制 abc」第二次 abc 不会发出去）
                        last_seen = None;
                    }
                }
                sleep(Duration::from_millis(poll_ms)).await;
            }
        });
    }

    // 本机文件复制产生的 offer（两端各自的轮询任务发，handle_connection 转成 FILE_OFFER）
    #[allow(unused_variables)] // 文件功能未启用时发送端不会被移走
    let (file_offer_tx, file_offer_rx) = watch::channel::<Option<clipsync::proto::Manifest>>(None);

    // Windows：启动 STA 剪贴板 owner 线程 + 建 mpsc 通道；handle_connection 收到
    // FILE_OFFER/FILE_REVOKE 时经 file_sink 转给它。数据目标 = connect 主机 + 数据端口。
    // 反方向（Windows → Linux）：轮询本机复制的文件发 offer，对端回 FILE_PULL 后推送。
    #[cfg(windows)]
    let file_sink: FileSink = {
        let (tx, rx) = std::sync::mpsc::channel::<OwnerMsg>();
        let host = args
            .connect
            .as_deref()
            .and_then(|c| c.rsplit_once(':').map(|(h, _)| h.to_string()))
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let target = format!("{host}:{}", args.file_data_port);
        let key = args.data_key.clone().into_bytes();
        if key.is_empty() {
            warn!("--data-key empty: file paste will fail against a secured peer (data pulls are HMAC-authenticated)");
        }
        // Windows 设计为 --connect 端：数据 target 从 --connect 主机推导。
        // 若以 --listen 运行，target 退化为 127.0.0.1，文件拉取将失败。
        if args.connect.is_none() && !key.is_empty() {
            warn!("Windows 应作为 --connect 端；--listen 模式下文件拉取 target 无法确定，文件粘贴将失败");
        }
        {
            let target = target.clone();
            let key = key.clone();
            std::thread::spawn(move || run_owner(rx, target, key));
        }
        info!(
            "clipboard file-offer owner thread spawned (data target {}:{})",
            host, args.file_data_port
        );
        let uploader = if key.is_empty() {
            None
        } else {
            let up = Arc::new(clipsync::file::upload::Uploader::new(target, key));
            spawn_windows_file_poll(up.clone(), file_offer_tx, args.poll_ms);
            Some(up)
        };
        FileSink { owner: tx, uploader }
    };

    // Linux(unix)：起独立数据服务（0.0.0.0:file_data_port，HMAC=data_key）。
    // - 发送（Linux → Windows）：文件剪贴板轮询检测到新一组复制文件时递增 session、
    //   重建 manifest、更新与 data_server 共享的 ServerState，并把 Manifest 经 watch
    //   通道送 handle_connection 发 FILE_OFFER；Windows 粘贴时来数据端口按需拉。
    // - 接收（Windows → Linux）：handle_connection 收到 FILE_OFFER 后经 IncomingCtx
    //   建接收目录并回 FILE_PULL；Windows 推送到数据端口，收齐后放上本机剪贴板。
    #[cfg(unix)]
    let file_sink: FileSink = {
        use clipsync::file::manifest::files_set_hash;

        // fail-closed：空 HMAC key 下任何主机都能伪造合法握手拉文件 → 不启用文件功能
        // （文本同步不受影响）。
        let file_enabled = !args.data_key.is_empty();
        if !file_enabled {
            error!("file transfer DISABLED: --data-key is required (empty key would let any LAN host pull files); text sync unaffected");
        }

        // 与 data_server 共享：复制新文件组时递增 session_id 并替换 paths，
        // 旧 session 的数据请求随即被拒（stale）；incoming 记录正在接收的对端文件。
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        let server_state = Arc::new(tokio::sync::Mutex::new(
            clipsync::file::data_server::ServerState::new(Some(done_tx.clone())),
        ));

        // 防回环：刚从对端收来放上剪贴板的那组文件，本机轮询看到时别当成新复制发回去
        let received_files: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));

        // 数据服务：按需回传文件字节（Windows 粘贴时连本机此端口）
        if file_enabled {
            let state = server_state.clone();
            let key = args.data_key.clone().into_bytes();
            let port = args.file_data_port;
            tokio::spawn(async move {
                match TcpListener::bind(("0.0.0.0", port)).await {
                    Ok(listener) => {
                        info!("file data server listening on 0.0.0.0:{port}");
                        clipsync::file::data_server::serve(listener, state, key).await;
                    }
                    Err(e) => error!("file data server bind 0.0.0.0:{port} failed: {e}"),
                }
            });
        }

        // 文件剪贴板轮询（500ms）：检测 uri-list → 去重 → 建 manifest → 更新
        // 共享 state + 经通道送 offer。
        if file_enabled {
            let server_state = server_state.clone();
            let received_files = received_files.clone();
            tokio::spawn(async move {
                let mut session_counter: u32 = 0;
                let mut last_files_hash: Option<u64> = None;
                loop {
                    if let Some(paths) = clipsync::file::detect_x11::read_clipboard_files() {
                        let h = clipsync::file::detect_x11::files_hash(&paths);
                        let from_peer =
                            Some(files_set_hash(&paths)) == *received_files.lock().unwrap();
                        if from_peer {
                            last_files_hash = Some(h);
                        } else if Some(h) != last_files_hash {
                            last_files_hash = Some(h);
                            session_counter += 1;
                            let built =
                                clipsync::file::manifest::build_manifest(session_counter, &paths);
                            {
                                let mut st = server_state.lock().await;
                                st.session_id = session_counter;
                                st.paths = built.paths;
                            }
                            info!(
                                "file clipboard changed: session {}, {} entries",
                                session_counter,
                                built.manifest.entries.len()
                            );
                            let _ = file_offer_tx.send(Some(built.manifest));
                        }
                    } else {
                        // 剪贴板里已不是文件：清掉记录，之后再复制同一批文件要重新发 offer
                        last_files_hash = None;
                    }
                    sleep(Duration::from_millis(500)).await;
                }
            });
        }

        // 对端文件收齐 → 放上本机剪贴板
        if file_enabled {
            let received_files = received_files.clone();
            tokio::spawn(async move {
                while let Some((session, roots)) = done_rx.recv().await {
                    *received_files.lock().unwrap() = Some(files_set_hash(&roots));
                    let n = roots.len();
                    let r = tokio::task::spawn_blocking(move || {
                        clipsync::file::wl_selection::write_clipboard_files(&roots)
                    })
                    .await;
                    match r {
                        Ok(Ok(())) => info!(
                            "files from peer are on clipboard: session {session}, {n} items"
                        ),
                        Ok(Err(e)) => warn!("put received files on clipboard failed: {e}"),
                        Err(e) => warn!("clipboard task failed: {e}"),
                    }
                }
            });
        }

        file_enabled.then(|| {
            let base = clipsync::file::incoming::default_incoming_dir();
            info!(
                "receiving peer files into {} (limit {} MiB)",
                base.display(),
                args.max_incoming_mb
            );
            Arc::new(clipsync::file::incoming::IncomingCtx {
                state: server_state,
                base,
                max_bytes: args.max_incoming_mb.saturating_mul(1 << 20),
                done: done_tx,
            })
        })
    };

    // 网络主循环：listen 或 connect，断开自动重连
    loop {
        let stream_result = if let Some(addr) = &args.listen {
            accept_one(addr).await
        } else if let Some(addr) = &args.connect {
            connect_one(addr).await
        } else {
            error!("must specify --listen or --connect");
            return Ok(());
        };

        let mut stream = match stream_result {
            Ok(s) => s,
            Err(e) => {
                warn!("connection error: {e}; retry in {}ms", args.reconnect_ms);
                sleep(Duration::from_millis(args.reconnect_ms)).await;
                continue;
            }
        };

        info!("connected: {:?}", stream.peer_addr().ok());
        // 控制连接认证：仅在配置了共享 key（文件功能启用）时强制；双方对称配置故一致。
        // 认证保护整条控制通道（含 FILE_OFFER），堵住未授权 LAN 主机注入 offer/文本。
        if !args.data_key.is_empty() {
            // 10s 超时：防 stall 的对端（或两端 key 配置不一致）令握手 read_exact 永挂、
            // 卡死主循环（与 data_server 握手超时一致）。超时/失败均丢连接重连。
            let hs = clipsync::proto::control_handshake(
                &mut stream,
                args.data_key.as_bytes(),
                make_ctrl_nonce(),
            );
            match tokio::time::timeout(Duration::from_secs(10), hs).await {
                Ok(Ok(())) => info!("control channel authenticated"),
                Ok(Err(e)) => {
                    warn!("control auth failed: {e}; dropping connection");
                    sleep(Duration::from_millis(args.reconnect_ms)).await;
                    continue;
                }
                Err(_) => {
                    warn!("control auth timed out; dropping connection");
                    sleep(Duration::from_millis(args.reconnect_ms)).await;
                    continue;
                }
            }
        }
        #[allow(unused_mut)]
        let mut offer_rx = file_offer_rx.clone();
        // Windows 的文件 offer 不在重连时补发：补发会让 Linux 把同一批文件再整体传一遍、
        // 并覆盖 Linux 当前剪贴板（Linux → Windows 方向是按需拉取，补发无传输开销，保留原行为）
        #[cfg(windows)]
        offer_rx.mark_unchanged();
        if let Err(e) = handle_connection(
            stream,
            clip_rx.clone(),
            last_hash.clone(),
            file_sink.clone(),
            offer_rx,
        )
        .await
        {
            warn!("session ended: {e}");
        }
        sleep(Duration::from_millis(args.reconnect_ms)).await;
    }
}

async fn accept_one(addr: &str) -> std::io::Result<TcpStream> {
    let listener = TcpListener::bind(addr).await?;
    info!("listening on {addr}, waiting for peer...");
    let (stream, _) = listener.accept().await?;
    Ok(stream)
}

async fn connect_one(addr: &str) -> std::io::Result<TcpStream> {
    info!("connecting to {addr}...");
    TcpStream::connect(addr).await
}

async fn handle_connection(
    stream: TcpStream,
    mut clip_rx: watch::Receiver<Option<ClipboardItem>>,
    last_hash: Arc<Mutex<Option<u64>>>,
    file_sink: FileSink,
    mut file_offer_rx: FileOfferSource,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    // 读半边交给专门的任务，收到的帧经通道送进来（通道 recv 是 cancel-safe 的）。
    // 写半边留在这里：发几 MB 的图片时本循环卡在写上，读任务照样在收，两端同时发大图也不会互相堵死。
    let (mut rd, mut stream) = stream.into_split();
    let (frame_tx, mut frame_rx) = mpsc::channel::<std::io::Result<(u8, Vec<u8>)>>(4);
    let _reader = AbortOnDrop(tokio::spawn(async move {
        loop {
            let r = read_raw_frame(&mut rd).await;
            let failed = r.is_err();
            if frame_tx.send(r).await.is_err() || failed {
                break;
            }
        }
    }));
    loop {
        tokio::select! {
            // 本地 clipboard 变了 → 写到 peer
            r = clip_rx.changed() => {
                if r.is_err() { break; }
                let item_opt = clip_rx.borrow().clone();
                if let Some(item) = item_opt {
                    let h = item.hash();
                    {
                        let synced = *last_hash.lock().unwrap();
                        if Some(h) == synced {
                            // 这条本身就是 peer 刚送来的，别再回送（防 echo）
                            continue;
                        }
                    }
                    let started = std::time::Instant::now();
                    if let Err(e) = write_frame(&mut stream, &item).await {
                        warn!("write_frame failed: {e}");
                        return Err(e);
                    }
                    match &item {
                        ClipboardItem::Image(img) => info!(
                            "sent image to peer: {img:?} in {} ms",
                            started.elapsed().as_millis()
                        ),
                        ClipboardItem::Text(_) => debug!("sent to peer (hash {h:x}, type 0x01)"),
                    }
                }
            }
            // 本机文件剪贴板产生新 offer → 写 FILE_OFFER 帧
            offer = next_file_offer(&mut file_offer_rx) => {
                if let Some(manifest) = offer {
                    let bytes = manifest.to_json_bytes();
                    if bytes.len() > clipsync::proto::MAX_OFFER_BYTES {
                        // 超帧上限的 offer 直接跳过 + 明确日志，别发一个 peer 必拒的帧
                        // 导致 read_raw_frame「frame too large」→ 断连 → 重连循环。
                        warn!(
                            "FILE_OFFER too large: {} bytes / {} entries — skipped (peer frame cap 16MB)",
                            bytes.len(),
                            manifest.entries.len()
                        );
                        continue;
                    }
                    if let Err(e) = write_raw_frame(&mut stream, 0x10, &bytes).await {
                        warn!("write FILE_OFFER failed: {e}");
                        return Err(e);
                    }
                    debug!(
                        "sent FILE_OFFER (session {}, {} entries)",
                        manifest.session_id,
                        manifest.entries.len()
                    );
                }
            }
            // peer 推来一帧 → 按类型分发
            r = frame_rx.recv() => {
                let Some(r) = r else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "frame reader stopped",
                    ));
                };
                let (type_byte, payload) = r?;
                match type_byte {
                    // 0x01 文本：写本地剪贴板（原有路径，行为不变）
                    0x01 => match ClipboardItem::from_frame(type_byte, payload) {
                        Ok(item) => {
                            // 先规范换行再算 hash：本地写入后轮询读回的就是这个形态
                            let item = item.canonical();
                            let h = item.hash();
                            *last_hash.lock().unwrap() = Some(h);
                            if let Err(e) = write_local_clipboard(&item) {
                                warn!("write_local_clipboard failed: {e}");
                            } else {
                                debug!("received text from peer (hash {h:x})");
                            }
                        }
                        Err(e) => warn!("bad text frame: {e}"),
                    },
                    // 0x02 图片：解码 + 写剪贴板放到阻塞线程（4K 截图要几十上百毫秒）
                    0x02 => {
                        let n = payload.len();
                        let last_hash = last_hash.clone();
                        let started = std::time::Instant::now();
                        let r = tokio::task::spawn_blocking(move || {
                            clipsync::clipboard_image::apply_incoming(payload, &last_hash)
                        })
                        .await;
                        match r {
                            Ok(Ok((w, h))) => info!(
                                "received image from peer: {w}x{h}, {n} bytes PNG, on clipboard in {} ms",
                                started.elapsed().as_millis()
                            ),
                            Ok(Err(e)) => warn!("image from peer ({n} bytes) not applied: {e}"),
                            Err(e) => warn!("image clipboard task failed: {e}"),
                        }
                    }
                    // 0x10 FILE_OFFER：Windows 交 owner 线程上剪贴板（按需拉取）；
                    // Linux 建接收目录后回 FILE_PULL 让对端推送
                    0x10 => {
                        #[cfg(windows)]
                        match clipsync::proto::Manifest::from_json_bytes(&payload) {
                            Ok(m) => match m.validate() {
                                // 控制通道无认证，恶意/MITM 可注入伪造 offer；relpath 校验挡住
                                // 「粘贴到投放目录之外」的任意写入原语，条目上限防超大 offer。
                                Err(why) => warn!("rejecting FILE_OFFER: {why}"),
                                Ok(()) => {
                                    info!(
                                        "received FILE_OFFER: session {}, {} entries",
                                        m.session_id,
                                        m.entries.len()
                                    );
                                    if file_sink.owner.send(OwnerMsg::SetOffer(m)).is_err() {
                                        warn!("owner thread gone; cannot set file offer");
                                    }
                                }
                            },
                            Err(e) => warn!("bad FILE_OFFER manifest: {e}"),
                        }
                        #[cfg(unix)]
                        match (&file_sink, clipsync::proto::Manifest::from_json_bytes(&payload)) {
                            (None, _) => debug!("ignoring FILE_OFFER: file transfer disabled"),
                            (Some(_), Err(e)) => warn!("bad FILE_OFFER manifest: {e}"),
                            (Some(ctx), Ok(m)) => {
                                let (session, n) = (m.session_id, m.entries.len());
                                match ctx.accept_offer(m).await {
                                    Ok(Some(s)) => {
                                        info!("received FILE_OFFER: session {session}, {n} entries; pulling");
                                        let pull = clipsync::proto::encode_pull(s);
                                        if let Err(e) = write_raw_frame(&mut stream, 0x12, &pull).await {
                                            warn!("write FILE_PULL failed: {e}");
                                            return Err(e);
                                        }
                                    }
                                    Ok(None) => info!(
                                        "received FILE_OFFER: session {session}, {n} entries (nothing to transfer)"
                                    ),
                                    Err(why) => warn!("not receiving FILE_OFFER session {session}: {why}"),
                                }
                            }
                        }
                    }
                    // 0x11 FILE_REVOKE：清空 Windows 剪贴板文件 offer
                    0x11 => {
                        #[cfg(windows)]
                        {
                            if file_sink.owner.send(OwnerMsg::Clear).is_err() {
                                warn!("owner thread gone; cannot clear file offer");
                            }
                        }
                        #[cfg(not(windows))]
                        debug!("ignoring FILE_REVOKE on non-windows peer");
                    }
                    // 0x12 FILE_PULL：对端准备好接收本机复制的文件 → 后台推送
                    0x12 => {
                        let session = clipsync::proto::decode_pull(&payload);
                        #[cfg(windows)]
                        match (&file_sink.uploader, session) {
                            (Some(up), Some(s)) => up.start(s),
                            (None, _) => debug!("ignoring FILE_PULL: file transfer disabled"),
                            (_, None) => warn!("bad FILE_PULL frame ({} bytes)", payload.len()),
                        }
                        #[cfg(not(windows))]
                        debug!("ignoring FILE_PULL on non-windows peer (session {session:?})");
                    }
                    other => warn!(
                        "unknown frame type 0x{other:02x} ({} bytes) ignored",
                        payload.len()
                    ),
                }
            }
        }
    }
    Ok(())
}
