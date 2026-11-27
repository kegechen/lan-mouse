//! Windows → Linux 方向的接收侧（跨平台纯逻辑，可在任意平台单测）。
//!
//! 时序：
//! 1. Windows 复制文件 → 发 FILE_OFFER（清单）
//! 2. 本机 [`IncomingCtx::accept_offer`]：校验清单、检查总大小上限、在缓存目录下建好
//!    `<base>/<session>/` 目录树（目录与空文件直接建），登记待接收文件，回 FILE_PULL
//! 3. Windows 经数据端口逐个推送（`UploadReq`），`data_server` 写到 `.part` 再改名，
//!    全部到齐后把顶层路径经 `done` 通道交给剪贴板写入任务
//!
//! 为什么先整体传完再上剪贴板：Linux 文件管理器粘贴时直接按路径拷贝，没有 Windows 那种
//! 按需拉取的虚拟文件机制；路径先上剪贴板、文件还没传完就粘贴会拷到半截文件。

use crate::file::data_server::ServerState;
use crate::proto::Manifest;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 一次接收中的 session。
#[derive(Debug)]
pub struct Incoming {
    pub session_id: u32,
    /// file_id → (目标路径, 字节数)；只含还没收到的非空文件
    pub files: HashMap<u32, (PathBuf, u64)>,
    /// 顶层条目（复制时选中的那几个文件/目录），传完后放上剪贴板
    pub roots: Vec<PathBuf>,
}

/// 全部到齐的通知：(session, 顶层路径)。
pub type DoneSender = tokio::sync::mpsc::UnboundedSender<(u32, Vec<PathBuf>)>;

/// 接收侧上下文：控制连接收到 FILE_OFFER 时用它准备接收。
pub struct IncomingCtx {
    pub state: Arc<tokio::sync::Mutex<ServerState>>,
    pub base: PathBuf,
    pub max_bytes: u64,
    pub done: DoneSender,
}

impl IncomingCtx {
    /// 准备接收一个 offer。返回 `Ok(Some(session))` 表示需要回 FILE_PULL 让对端推送；
    /// `Ok(None)` 表示没有要传的字节（只有目录/空文件），已直接完成。
    pub async fn accept_offer(&self, m: Manifest) -> Result<Option<u32>, String> {
        let base = self.base.clone();
        let max = self.max_bytes;
        let inc = tokio::task::spawn_blocking(move || prepare(&base, &m, max))
            .await
            .map_err(|e| format!("prepare task: {e}"))??;
        let session = inc.session_id;
        let roots = inc.roots.clone();
        let nothing_to_pull = inc.files.is_empty();
        self.state.lock().await.incoming = Some(inc);
        if nothing_to_pull {
            let _ = self.done.send((session, roots));
            Ok(None)
        } else {
            Ok(Some(session))
        }
    }
}

/// 默认接收目录：`$XDG_CACHE_HOME/clipsync/incoming`，退回 `~/.cache/clipsync/incoming`。
pub fn default_incoming_dir() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    cache.join("clipsync").join("incoming")
}

/// 校验清单 + 建目录树，产出待接收状态。
///
/// 只保留最新一次复制：先删掉 `base` 下旧的 session 目录（名字全是数字的子目录，
/// 别的东西一概不碰）。
pub fn prepare(base: &Path, m: &Manifest, max_bytes: u64) -> Result<Incoming, String> {
    m.validate()?;
    let total = m
        .entries
        .iter()
        .filter(|e| !e.is_dir)
        .fold(0u64, |acc, e| acc.saturating_add(e.size));
    if total > max_bytes {
        return Err(format!(
            "offer too large: {} MiB > limit {} MiB (--max-incoming-mb)",
            total >> 20,
            max_bytes >> 20
        ));
    }

    remove_old_sessions(base);
    let dir = base.join(m.session_id.to_string());
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;

    let mut files = HashMap::new();
    let mut roots = Vec::new();
    for e in &m.entries {
        // validate 已挡住空段/`..`/绝对路径；relpath 用 `/` 分隔
        let mut p = dir.clone();
        for seg in e.relpath.split('/') {
            p.push(seg);
        }
        if e.is_dir {
            std::fs::create_dir_all(&p).map_err(|err| format!("mkdir {}: {err}", p.display()))?;
        } else {
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("mkdir {}: {err}", parent.display()))?;
            }
            if e.size == 0 {
                std::fs::File::create(&p).map_err(|err| format!("create {}: {err}", p.display()))?;
            } else {
                files.insert(e.file_id, (p.clone(), e.size));
            }
        }
        if !e.relpath.contains('/') {
            roots.push(p);
        }
    }
    Ok(Incoming {
        session_id: m.session_id,
        files,
        roots,
    })
}

fn remove_old_sessions(base: &Path) {
    let Ok(rd) = std::fs::read_dir(base) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let is_session = name
            .to_str()
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if is_session && ent.file_type().is_ok_and(|t| t.is_dir()) {
            if let Err(e) = std::fs::remove_dir_all(ent.path()) {
                log::warn!("remove old incoming {}: {e}", ent.path().display());
            }
        }
    }
}

/// 本地路径 → `file://` URI（除 RFC 3986 unreserved 与 `/` 外一律 percent-encode）。
pub fn path_to_file_uri(p: &Path) -> String {
    let mut s = String::from("file://");
    for &b in p.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// 文件剪贴板的两种表示：
/// - `text/uri-list`：通用（每行一个 URI，CRLF 结尾）
/// - `x-special/gnome-copied-files`：`copy\n<uri>\n<uri>`，deepin 文件管理器靠它判断
///   是复制还是剪切——只有 uri-list 时它不认（实测 dde-file-manager 6.6 粘贴无反应）
pub fn clipboard_payloads(paths: &[PathBuf]) -> (String, String) {
    let uris: Vec<String> = paths.iter().map(|p| path_to_file_uri(p)).collect();
    let uri_list: String = uris.iter().map(|u| format!("{u}\r\n")).collect();
    let gnome = format!("copy\n{}", uris.join("\n"));
    (uri_list, gnome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Entry;

    fn entry(id: u32, rel: &str, size: u64, is_dir: bool) -> Entry {
        Entry {
            file_id: id,
            relpath: rel.into(),
            size,
            is_dir,
        }
    }

    #[test]
    fn prepare_builds_tree_and_pending_set() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("incoming");
        // 旧 session 目录会被清掉，非数字目录不动
        std::fs::create_dir_all(base.join("7").join("old")).unwrap();
        std::fs::create_dir_all(base.join("keep")).unwrap();

        let m = Manifest {
            session_id: 3,
            entries: vec![
                entry(0, "dir", 0, true),
                entry(1, "dir/sub/a.bin", 10, false),
                entry(2, "dir/empty.txt", 0, false),
                entry(3, "top.txt", 4, false),
            ],
        };
        let inc = prepare(&base, &m, 1 << 20).unwrap();
        let dir = base.join("3");
        assert!(!base.join("7").exists());
        assert!(base.join("keep").exists());
        assert!(dir.join("dir").join("sub").is_dir());
        assert!(dir.join("dir").join("empty.txt").is_file());
        assert_eq!(inc.roots, vec![dir.join("dir"), dir.join("top.txt")]);
        assert_eq!(inc.files.len(), 2);
        assert_eq!(inc.files[&1], (dir.join("dir").join("sub").join("a.bin"), 10));
        assert_eq!(inc.files[&3], (dir.join("top.txt"), 4));
    }

    #[test]
    fn prepare_rejects_oversize_and_unsafe() {
        let tmp = tempfile::tempdir().unwrap();
        let big = Manifest {
            session_id: 1,
            entries: vec![entry(0, "a", 2 << 20, false)],
        };
        assert!(prepare(tmp.path(), &big, 1 << 20).is_err());
        let evil = Manifest {
            session_id: 1,
            entries: vec![entry(0, "../x", 1, false)],
        };
        assert!(prepare(tmp.path(), &evil, 1 << 20).is_err());
    }

    #[test]
    fn uri_and_payloads() {
        let p = PathBuf::from("/home/u/.cache/clipsync/incoming/1/a b 中.txt");
        assert_eq!(
            path_to_file_uri(&p),
            "file:///home/u/.cache/clipsync/incoming/1/a%20b%20%E4%B8%AD.txt"
        );
        let (uri_list, gnome) =
            clipboard_payloads(&[PathBuf::from("/t/a"), PathBuf::from("/t/b")]);
        assert_eq!(uri_list, "file:///t/a\r\nfile:///t/b\r\n");
        assert_eq!(gnome, "copy\nfile:///t/a\nfile:///t/b");
    }
}
