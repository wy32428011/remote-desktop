use rd_core::{unix_ms, RdError, Result};
use rd_network::connection::PeerConnection;
use rd_protocol::{pb, ChannelId};
use rd_storage::{FileTransferRecord, Storage};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::limiter::TransferRateLimiter;
use crate::sandbox::{make_part_path, resolve_safe_receive_path};

pub const FILE_CHUNK_SIZE: usize = 64 * 1024; // 64 KiB maximum chunk size
pub const PROGRESS_THROTTLE_INTERVAL: Duration = Duration::from_millis(150);

/// Throttles intermediate `TransferProgress` callbacks to prevent flooding Tauri/UI event channels,
/// while always emitting the initial update and the final `completed` update.
#[derive(Debug, Clone)]
pub struct ProgressThrottler {
    min_interval: Duration,
    last_emit: Option<Instant>,
}

impl Default for ProgressThrottler {
    fn default() -> Self {
        Self::new(PROGRESS_THROTTLE_INTERVAL)
    }
}

impl ProgressThrottler {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emit: None,
        }
    }

    pub fn should_emit(&mut self, completed: bool) -> bool {
        self.should_emit_at(Instant::now(), completed)
    }

    pub fn should_emit_at(&mut self, now: Instant, completed: bool) -> bool {
        if completed {
            self.last_emit = Some(now);
            return true;
        }
        match self.last_emit {
            None => {
                self.last_emit = Some(now);
                true
            }
            Some(prev) if now.saturating_duration_since(prev) >= self.min_interval => {
                self.last_emit = Some(now);
                true
            }
            Some(_) => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferProgress {
    pub transfer_id: u64,
    pub file_name: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub rate_bytes_per_sec: u64,
    pub completed: bool,
    pub resumed_from: u64,
}

#[derive(Debug, Clone)]
pub struct IncomingTransferPlan {
    pub transfer_id: u64,
    pub record_key: String,
    pub file_name: String,
    pub final_path: PathBuf,
    pub part_path: PathBuf,
    pub total_bytes: u64,
    pub resume_offset: u64,
    pub expected_hash: [u8; 32],
}

pub fn compute_file_blake3(path: &Path) -> Result<(u64, [u8; 32])> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| RdError::FileTransfer(format!("打开源文件失败 ({}): {e}", path.display())))?;
    let meta = f
        .metadata()
        .map_err(|e| RdError::FileTransfer(format!("读取源文件大小失败: {e}")))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; FILE_CHUNK_SIZE];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| RdError::FileTransfer(format!("计算文件 BLAKE3 读取失败: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((meta.len(), *hasher.finalize().as_bytes()))
}

pub fn prepare_outgoing_offer(
    source_path: &Path,
    transfer_id: u64,
    is_upload: bool,
) -> Result<(pb::FileOffer, [u8; 32])> {
    let file_name = source_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| RdError::FileTransfer("源文件路径不包含有效 UTF-8 文件名".into()))?
        .to_string();
    let (total_bytes, hash) = compute_file_blake3(source_path)?;
    Ok((
        pb::FileOffer {
            transfer_id,
            file_name,
            total_bytes,
            blake3_hash: hash.to_vec(),
            resume_offset: 0,
            is_upload,
        },
        hash,
    ))
}

pub fn prepare_incoming_receive(
    base_dir: &Path,
    storage: Option<&Storage>,
    peer_id: &str,
    offer: &pb::FileOffer,
    max_single_file_bytes: u64,
) -> Result<IncomingTransferPlan> {
    if max_single_file_bytes > 0 && offer.total_bytes > max_single_file_bytes {
        return Err(RdError::FileTransfer(format!(
            "文件大小 {} 超出单文件上限 {}",
            offer.total_bytes, max_single_file_bytes
        )));
    }
    if offer.blake3_hash.len() != 32 {
        return Err(RdError::FileTransfer("FILE_OFFER 缺少 32 字节 BLAKE3 摘要".into()));
    }
    let mut expected_hash = [0u8; 32];
    expected_hash.copy_from_slice(&offer.blake3_hash);

    let final_path = resolve_safe_receive_path(base_dir, &offer.file_name)?;
    let part_path = make_part_path(&final_path);
    let hash_hex = hex::encode(expected_hash);
    let record_key = format!("{peer_id}:{hash_hex}");

    let mut resume_offset = 0u64;
    if part_path.exists() {
        let on_disk_len = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        if on_disk_len > 0 && on_disk_len <= offer.total_bytes {
            if let Some(st) = storage {
                if let Ok(Some(rec)) = st.get_file_transfer(&record_key) {
                    if rec.hash == hash_hex
                        && rec.total_bytes == offer.total_bytes
                        && rec.status != "completed"
                    {
                        resume_offset = on_disk_len;
                    }
                }
            }
        }
    }

    if let Some(st) = storage {
        let _ = st.upsert_file_transfer(&FileTransferRecord {
            transfer_id: record_key.clone(),
            peer_id: peer_id.to_string(),
            file_name: offer.file_name.clone(),
            direction: if offer.is_upload {
                "download".into()
            } else {
                "upload".into()
            },
            total_bytes: offer.total_bytes,
            hash: hash_hex,
            offset: resume_offset,
            status: "in_progress".into(),
            updated_at: unix_ms() as i64,
        });
    }

    Ok(IncomingTransferPlan {
        transfer_id: offer.transfer_id,
        record_key,
        file_name: offer.file_name.clone(),
        final_path,
        part_path,
        total_bytes: offer.total_bytes,
        resume_offset,
        expected_hash,
    })
}

/// Writes file bytes starting at `start_offset` to `writer` using dynamic budget-aware chunk sizing
/// (4 KiB / 16 KiB / 64 KiB) and throttled progress callbacks (>= 150 ms or terminal completion).
#[allow(clippy::too_many_arguments)]
pub async fn write_file_stream_to<W, F>(
    writer: &mut W,
    source_path: &Path,
    transfer_id: u64,
    start_offset: u64,
    total_bytes: u64,
    limiter: &TransferRateLimiter,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
    F: FnMut(TransferProgress),
{
    if start_offset > total_bytes {
        return Err(RdError::FileTransfer("续传偏移量超出文件总长度".into()));
    }
    let file_name = source_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();

    let mut file = std::fs::File::open(source_path)
        .map_err(|e| RdError::FileTransfer(format!("打开待发送文件失败: {e}")))?;
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|e| RdError::FileTransfer(format!("定位发送文件续传偏移失败: {e}")))?;

    writer
        .write_all(&transfer_id.to_be_bytes())
        .await
        .map_err(|e| RdError::Network(format!("写入文件传输 ID 失败: {e}")))?;
    writer
        .write_all(&start_offset.to_be_bytes())
        .await
        .map_err(|e| RdError::Network(format!("写入文件起始偏移失败: {e}")))?;

    let mut sent_total = start_offset;
    let start_ts = Instant::now();
    let mut throttler = ProgressThrottler::default();
    let mut buf = vec![0u8; FILE_CHUNK_SIZE];

    if sent_total >= total_bytes {
        on_progress(TransferProgress {
            transfer_id,
            file_name,
            transferred_bytes: sent_total,
            total_bytes,
            rate_bytes_per_sec: 0,
            completed: true,
            resumed_from: start_offset,
        });
        return Ok(());
    }

    while sent_total < total_bytes {
        if cancel.load(Ordering::Relaxed) {
            return Err(RdError::Cancelled("文件传输已取消".into()));
        }
        let dynamic_chunk = limiter.recommended_chunk_size().clamp(1024, FILE_CHUNK_SIZE);
        let to_read = ((total_bytes - sent_total) as usize).min(dynamic_chunk);
        let n = file
            .read(&mut buf[..to_read])
            .map_err(|e| RdError::FileTransfer(format!("读取发送文件分块失败: {e}")))?;
        if n == 0 {
            break;
        }

        limiter.wait_for_chunk(n, cancel).await?;
        writer
            .write_all(&buf[..n])
            .await
            .map_err(|e| RdError::Network(format!("发送文件分块失败: {e}")))?;
        sent_total += n as u64;

        let completed = sent_total >= total_bytes;
        if throttler.should_emit(completed) {
            let elapsed = start_ts.elapsed().as_secs_f64().max(0.001);
            let rate = ((sent_total - start_offset) as f64 / elapsed) as u64;
            on_progress(TransferProgress {
                transfer_id,
                file_name: file_name.clone(),
                transferred_bytes: sent_total,
                total_bytes,
                rate_bytes_per_sec: rate,
                completed,
                resumed_from: start_offset,
            });
        }
    }
    Ok(())
}

/// Sends file bytes starting at `start_offset` over a dedicated channel 6 uni stream
/// using dynamic budget-aware chunks (4 KiB on low bandwidth, up to 64 KiB on high bandwidth).
#[allow(clippy::too_many_arguments)]
pub async fn send_file_stream<F>(
    conn: &PeerConnection,
    session_epoch: u32,
    source_path: &Path,
    transfer_id: u64,
    start_offset: u64,
    total_bytes: u64,
    limiter: &TransferRateLimiter,
    cancel: &AtomicBool,
    on_progress: F,
) -> Result<()>
where
    F: FnMut(TransferProgress),
{
    if start_offset > total_bytes {
        return Err(RdError::FileTransfer("续传偏移量超出文件总长度".into()));
    }
    let mut send = conn
        .open_channel_uni(ChannelId::FileTransfer, session_epoch)
        .await?;
    write_file_stream_to(
        &mut send,
        source_path,
        transfer_id,
        start_offset,
        total_bytes,
        limiter,
        cancel,
        on_progress,
    )
    .await?;

    send.finish()
        .map_err(|e| RdError::Network(format!("结束文件发送流失败: {e}")))?;
    Ok(())
}

/// Receives 64KiB file chunks on channel 6, writes `.rdpart`, verifies full BLAKE3 hash,
/// and atomically promotes `.rdpart` to final destination inside sandbox.
pub async fn recv_file_stream<R, F>(
    mut recv: R,
    plan: &IncomingTransferPlan,
    storage: Option<&Storage>,
    peer_id: &str,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<PathBuf>
where
    R: AsyncRead + Unpin,
    F: FnMut(TransferProgress),
{
    let mut id_buf = [0u8; 8];
    let mut off_buf = [0u8; 8];
    AsyncReadExt::read_exact(&mut recv, &mut id_buf)
        .await
        .map_err(|e| RdError::FileTransfer(format!("读取文件流 ID 失败: {e}")))?;
    AsyncReadExt::read_exact(&mut recv, &mut off_buf)
        .await
        .map_err(|e| RdError::FileTransfer(format!("读取文件流起始偏移失败: {e}")))?;

    let stream_tid = u64::from_be_bytes(id_buf);
    let stream_off = u64::from_be_bytes(off_buf);
    if stream_tid != plan.transfer_id || stream_off != plan.resume_offset {
        return Err(RdError::FileTransfer(format!(
            "文件流元数据不匹配: tid=({stream_tid} vs {}), offset=({stream_off} vs {})",
            plan.transfer_id, plan.resume_offset
        )));
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&plan.part_path)
        .map_err(|e| RdError::FileTransfer(format!("打开 .rdpart 文件失败: {e}")))?;
    if plan.resume_offset == 0 {
        file.set_len(0)
            .map_err(|e| RdError::FileTransfer(format!("重置 .rdpart 长度失败: {e}")))?;
    } else {
        file.set_len(plan.resume_offset)
            .map_err(|e| RdError::FileTransfer(format!("对齐 .rdpart 断点长度失败: {e}")))?;
    }
    file.seek(SeekFrom::Start(plan.resume_offset))
        .map_err(|e| RdError::FileTransfer(format!("定位 .rdpart 写入位置失败: {e}")))?;

    let mut received_total = plan.resume_offset;
    let start_ts = Instant::now();
    let mut last_persist = Instant::now();
    let mut throttler = ProgressThrottler::default();
    let mut buf = vec![0u8; FILE_CHUNK_SIZE];
    let hash_hex = hex::encode(plan.expected_hash);

    while received_total < plan.total_bytes {
        if cancel.load(Ordering::Relaxed) {
            let _ = file.flush();
            if let Some(st) = storage {
                let _ = st.upsert_file_transfer(&FileTransferRecord {
                    transfer_id: plan.record_key.clone(),
                    peer_id: peer_id.to_string(),
                    file_name: plan.file_name.clone(),
                    direction: "download".into(),
                    total_bytes: plan.total_bytes,
                    hash: hash_hex.clone(),
                    offset: received_total,
                    status: "paused".into(),
                    updated_at: unix_ms() as i64,
                });
            }
            return Err(RdError::Cancelled("文件接收已暂停，保留断点 .rdpart".into()));
        }

        let max_want = ((plan.total_bytes - received_total) as usize).min(FILE_CHUNK_SIZE);
        let n = AsyncReadExt::read(&mut recv, &mut buf[..max_want])
            .await
            .map_err(|e| RdError::FileTransfer(format!("读取文件流数据失败: {e}")))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| RdError::FileTransfer(format!("写入 .rdpart 失败: {e}")))?;
        received_total += n as u64;

        if throttler.should_emit(false) {
            let elapsed = start_ts.elapsed().as_secs_f64().max(0.001);
            let rate = ((received_total - plan.resume_offset) as f64 / elapsed) as u64;
            on_progress(TransferProgress {
                transfer_id: plan.transfer_id,
                file_name: plan.file_name.clone(),
                transferred_bytes: received_total,
                total_bytes: plan.total_bytes,
                rate_bytes_per_sec: rate,
                completed: false,
                resumed_from: plan.resume_offset,
            });
        }

        if last_persist.elapsed().as_millis() >= 300 {
            last_persist = Instant::now();
            if let Some(st) = storage {
                let _ = st.upsert_file_transfer(&FileTransferRecord {
                    transfer_id: plan.record_key.clone(),
                    peer_id: peer_id.to_string(),
                    file_name: plan.file_name.clone(),
                    direction: "download".into(),
                    total_bytes: plan.total_bytes,
                    hash: hash_hex.clone(),
                    offset: received_total,
                    status: "in_progress".into(),
                    updated_at: unix_ms() as i64,
                });
            }
        }
    }

    // Ensure no trailing extra bytes beyond declared total_bytes
    let mut eof_probe = [0u8; 1];
    if let Ok(extra) = AsyncReadExt::read(&mut recv, &mut eof_probe).await {
        if extra > 0 {
            return Err(RdError::FileTransfer("文件流长度超出声明大小".into()));
        }
    }

    file.flush()
        .map_err(|e| RdError::FileTransfer(format!("刷新 .rdpart 磁盘缓存失败: {e}")))?;
    drop(file);

    if received_total != plan.total_bytes {
        if let Some(st) = storage {
            let _ = st.upsert_file_transfer(&FileTransferRecord {
                transfer_id: plan.record_key.clone(),
                peer_id: peer_id.to_string(),
                file_name: plan.file_name.clone(),
                direction: "download".into(),
                total_bytes: plan.total_bytes,
                hash: hash_hex,
                offset: received_total,
                status: "incomplete".into(),
                updated_at: unix_ms() as i64,
            });
        }
        return Err(RdError::FileTransfer(format!(
            "文件传输未完成 ({received_total}/{})，已保留断点数据",
            plan.total_bytes
        )));
    }

    let (actual_len, actual_hash) = compute_file_blake3(&plan.part_path)?;
    if actual_len != plan.total_bytes || actual_hash != plan.expected_hash {
        return Err(RdError::FileTransfer(
            "全文件 BLAKE3 完整性校验失败，拒绝落盘为正式文件".into(),
        ));
    }

    if plan.final_path.exists() {
        let _ = std::fs::remove_file(&plan.final_path);
    }
    std::fs::rename(&plan.part_path, &plan.final_path)
        .map_err(|e| RdError::FileTransfer(format!("提交最终文件失败: {e}")))?;

    if let Some(st) = storage {
        let _ = st.upsert_file_transfer(&FileTransferRecord {
            transfer_id: plan.record_key.clone(),
            peer_id: peer_id.to_string(),
            file_name: plan.file_name.clone(),
            direction: "download".into(),
            total_bytes: plan.total_bytes,
            hash: hash_hex,
            offset: received_total,
            status: "completed".into(),
            updated_at: unix_ms() as i64,
        });
    }

    on_progress(TransferProgress {
        transfer_id: plan.transfer_id,
        file_name: plan.file_name.clone(),
        transferred_bytes: received_total,
        total_bytes: plan.total_bytes,
        rate_bytes_per_sec: ((received_total - plan.resume_offset) as f64
            / start_ts.elapsed().as_secs_f64().max(0.001)) as u64,
        completed: true,
        resumed_from: plan.resume_offset,
    });

    Ok(plan.final_path.clone())
}
