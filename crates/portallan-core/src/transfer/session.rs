use super::record_io::{spawn_record_io, SessionWriter};
use super::{BatchSendResult, FileSendOutcome, SendItem, SendSource};
use crate::error::CoreError;
use crate::storage::{
    db::StateDb, FileOpenSpec, FileSink, ReceiveStorage, SpaceRequest, StorageError,
    VolumeSpaceLedger,
};
use portallan_crypto::hash::StreamHasher;
use portallan_crypto::identity::to_hex;
use portallan_crypto::noise::NoiseTransport;
use portallan_proto::frame::{
    decode_chunk_done, decode_data_slice, decode_stream_eof, encode_chunk_done, encode_data_slice,
    encode_stream_eof, Frame, FrameType, FLAG_AGENT_INBOX, FLAG_SOURCE_MCP, FLAG_UNKNOWN_SIZE,
};
use portallan_proto::message::{
    bitmap_get, decode_cbor, encode_cbor, CancelReason, ChunkAckMsg, FileAcceptMsg, FileDoneMsg,
    FileOpenMsg, FileTransferError, ReceiveDestination, RejectReason, StreamCancelMsg, TextAckMsg,
    TextMsg, TransferAnswerMsg, TransferOfferMsg, TransferSource,
};
use portallan_proto::sanitize::sanitize_relative_path;
use portallan_proto::{
    CHUNK_SIZE, MAX_INFLIGHT_STREAMS, SLICE_SIZE, UNKNOWN_SIZE_RECHECK_INTERVAL_BYTES,
};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Semaphore};
use tokio::task::JoinSet;

/// Events emitted by the core engine for UI / MCP / integration tests.
#[derive(Debug, Clone)]
pub enum NodeEvent {
    PeerConnected {
        device_id: String,
    },
    PeerDisconnected {
        device_id: String,
    },
    FileReceived {
        peer_device_id: String,
        batch_id: String,
        file_id: u32,
        final_path: std::path::PathBuf,
        final_name: String,
        bytes_received: u64,
        destination: ReceiveDestination,
        source: TransferSource,
    },
    TextReceived {
        peer_device_id: String,
        msg_id: String,
        text: String,
        as_clipboard: bool,
        source: TransferSource,
    },
    RekeyCompleted {
        peer_device_id: String,
    },
}

enum OutboundStreamEvent {
    FileAccept(FileAcceptMsg),
    ChunkAck(ChunkAckMsg),
    FileDone(FileDoneMsg),
    Cancel(StreamCancelMsg),
}

struct IncomingStream {
    sink: Box<dyn FileSink>,
    batch_id: String,
    file_id: u32,
    rel_path: String,
    destination: ReceiveDestination,
    source: TransferSource,
    is_unknown_size: bool,
    bytes_since_space_check: u64,
    volume_key: String,
}

/// Optional test hook allowing deterministic fault injection (e.g. dropping TCP mid-transfer).
pub type SliceHook = Arc<dyn Fn(u32, u32, u32) -> bool + Send + Sync>;

/// Optional callback invoked with `(file_id, bytes_sent_for_file)` as slices are transmitted.
pub type ProgressCallback = Arc<dyn Fn(u32, u64) + Send + Sync>;

pub struct ActiveSession {
    pub peer_device_id: String,
    writer: SessionWriter,
    next_stream_id: AtomicU32,
    offer_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<TransferAnswerMsg>>>>,
    stream_waiters: Arc<Mutex<HashMap<u32, mpsc::Sender<OutboundStreamEvent>>>>,
    text_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<TextAckMsg>>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl ActiveSession {
    pub fn spawn(
        peer_device_id: String,
        stream: TcpStream,
        transport: NoiseTransport,
        storage: Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>>,
        ledger: VolumeSpaceLedger,
        db: StateDb,
        events: broadcast::Sender<NodeEvent>,
    ) -> Arc<Self> {
        let (rh, wh) = stream.into_split();
        let (writer, mut incoming_rx) = spawn_record_io(rh, wh, transport);

        let offer_waiters = Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<TransferAnswerMsg>>::new()));
        let stream_waiters = Arc::new(Mutex::new(HashMap::<u32, mpsc::Sender<OutboundStreamEvent>>::new()));
        let text_waiters = Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<TextAckMsg>>::new()));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let session = Arc::new(Self {
            peer_device_id: peer_device_id.clone(),
            writer: writer.clone(),
            next_stream_id: AtomicU32::new(1),
            offer_waiters: offer_waiters.clone(),
            stream_waiters: stream_waiters.clone(),
            text_waiters: text_waiters.clone(),
            closed: closed.clone(),
        });

        let _ = events.send(NodeEvent::PeerConnected {
            device_id: peer_device_id.clone(),
        });

        tokio::spawn(async move {
            let mut incoming_streams: HashMap<u32, IncomingStream> = HashMap::new();
            while let Some(res) = incoming_rx.recv().await {
                let frame = match res {
                    Ok(f) => f,
                    Err(_) => break,
                };
                match frame.frame_type {
                    FrameType::Rekey => {
                        let _ = events.send(NodeEvent::RekeyCompleted {
                            peer_device_id: peer_device_id.clone(),
                        });
                    }
                    FrameType::Ping => {
                        let _ = writer
                            .send_ctrl(Frame::new(FrameType::Pong, 0, frame.payload))
                            .await;
                    }
                    FrameType::Goodbye => break,
                    FrameType::TransferOffer => {
                        if let Ok(offer) = decode_cbor::<TransferOfferMsg>(&frame.payload) {
                            let answer = TransferAnswerMsg {
                                batch_id: offer.batch_id,
                                accepted: true,
                                reject_reason: None,
                            };
                            if let Ok(p) = encode_cbor(&answer) {
                                let _ = writer
                                    .send_ctrl(Frame::new(FrameType::TransferAnswer, 0, p))
                                    .await;
                            }
                        }
                    }
                    FrameType::TransferAnswer => {
                        if let Ok(ans) = decode_cbor::<TransferAnswerMsg>(&frame.payload) {
                            if let Some(tx) = offer_waiters.lock().await.remove(&ans.batch_id) {
                                let _ = tx.send(ans);
                            }
                        }
                    }
                    FrameType::FileOpen => {
                        let cur_storage = storage.read().unwrap().clone();
                        handle_file_open(
                            frame.stream_id,
                            &frame.payload,
                            &writer,
                            &cur_storage,
                            &ledger,
                            &mut incoming_streams,
                        )
                        .await;
                    }
                    FrameType::FileAccept => {
                        if let Ok(msg) = decode_cbor::<FileAcceptMsg>(&frame.payload) {
                            if let Some(tx) = stream_waiters.lock().await.get(&frame.stream_id) {
                                let _ = tx.send(OutboundStreamEvent::FileAccept(msg)).await;
                            }
                        }
                    }
                    FrameType::DataSlice => {
                        let cur_storage = storage.read().unwrap().clone();
                        handle_data_slice(
                            frame.stream_id,
                            &frame.payload,
                            &writer,
                            &cur_storage,
                            &ledger,
                            &mut incoming_streams,
                        )
                        .await;
                    }
                    FrameType::ChunkDone => {
                        handle_chunk_done(
                            frame.stream_id,
                            &frame.payload,
                            &writer,
                            &mut incoming_streams,
                        )
                        .await;
                    }
                    FrameType::ChunkAck => {
                        if let Ok(msg) = decode_cbor::<ChunkAckMsg>(&frame.payload) {
                            if let Some(tx) = stream_waiters.lock().await.get(&frame.stream_id) {
                                let _ = tx.send(OutboundStreamEvent::ChunkAck(msg)).await;
                            }
                        }
                    }
                    FrameType::StreamEof => {
                        handle_stream_eof(
                            frame.stream_id,
                            &frame.payload,
                            &peer_device_id,
                            &writer,
                            &db,
                            &events,
                            &mut incoming_streams,
                        )
                        .await;
                    }
                    FrameType::FileDone => {
                        if let Ok(msg) = decode_cbor::<FileDoneMsg>(&frame.payload) {
                            if let Some(tx) = stream_waiters.lock().await.get(&frame.stream_id) {
                                let _ = tx.send(OutboundStreamEvent::FileDone(msg)).await;
                            }
                        }
                    }
                    FrameType::StreamCancel => {
                        if let Ok(msg) = decode_cbor::<StreamCancelMsg>(&frame.payload) {
                            if let Some(s) = incoming_streams.remove(&frame.stream_id) {
                                let keep = matches!(
                                    msg.reason,
                                    CancelReason::PeerDisconnected | CancelReason::Timeout
                                );
                                let _ = s.sink.abort(keep).await;
                            } else if let Some(tx) =
                                stream_waiters.lock().await.get(&frame.stream_id)
                            {
                                let _ = tx.send(OutboundStreamEvent::Cancel(msg)).await;
                            }
                        }
                    }
                    FrameType::TextMsg => {
                        if let Ok(msg) = decode_cbor::<TextMsg>(&frame.payload) {
                            let ack = TextAckMsg {
                                msg_id: msg.msg_id.clone(),
                                accepted: true,
                                copied: msg.as_clipboard,
                            };
                            let _ = events.send(NodeEvent::TextReceived {
                                peer_device_id: peer_device_id.clone(),
                                msg_id: msg.msg_id,
                                text: msg.text,
                                as_clipboard: msg.as_clipboard,
                                source: msg.source,
                            });
                            if let Ok(p) = encode_cbor(&ack) {
                                let _ = writer.send_ctrl(Frame::new(FrameType::TextAck, 0, p)).await;
                            }
                        }
                    }
                    FrameType::TextAck => {
                        if let Ok(ack) = decode_cbor::<TextAckMsg>(&frame.payload) {
                            if let Some(tx) = text_waiters.lock().await.remove(&ack.msg_id) {
                                let _ = tx.send(ack);
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Preserve all incomplete `.part` + `.resume` files on disconnect for seamless resume!
            for (_, st) in incoming_streams.drain() {
                let _ = st.sink.abort(true).await;
            }
            closed.store(true, Ordering::SeqCst);
            offer_waiters.lock().await.clear();
            stream_waiters.lock().await.clear();
            text_waiters.lock().await.clear();
            let _ = events.send(NodeEvent::PeerDisconnected {
                device_id: peer_device_id,
            });
        });

        session
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub async fn force_rekey(&self) -> Result<(), CoreError> {
        self.writer
            .send_ctrl(Frame::new(FrameType::Rekey, 0, Vec::new()))
            .await
    }

    pub async fn close_gracefully(&self) {
        let _ = self
            .writer
            .send_ctrl(Frame::new(FrameType::Goodbye, 0, Vec::new()))
            .await;
        self.closed.store(true, Ordering::SeqCst);
    }

    pub async fn send_text(
        &self,
        text: String,
        as_clipboard: bool,
        source: TransferSource,
    ) -> Result<TextAckMsg, CoreError> {
        let msg_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.text_waiters.lock().await.insert(msg_id.clone(), tx);
        let msg = TextMsg {
            msg_id,
            text,
            as_clipboard,
            source,
        };
        let payload = encode_cbor(&msg)?;
        let flags = if source == TransferSource::Mcp {
            FLAG_SOURCE_MCP
        } else {
            0
        };
        self.writer
            .send_ctrl(Frame::new(FrameType::TextMsg, 0, payload).with_flags(flags))
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(10), rx)
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(|_| CoreError::SessionClosed)
    }

    pub async fn send_batch(
        &self,
        batch_id: String,
        items: Vec<SendItem>,
        destination: ReceiveDestination,
        source: TransferSource,
        note: Option<String>,
        slice_hook: Option<SliceHook>,
    ) -> Result<BatchSendResult, CoreError> {
        self.send_batch_controlled(
            batch_id,
            items,
            destination,
            source,
            note,
            slice_hook,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_batch_controlled(
        &self,
        batch_id: String,
        items: Vec<SendItem>,
        destination: ReceiveDestination,
        source: TransferSource,
        note: Option<String>,
        slice_hook: Option<SliceHook>,
        cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
        progress_cb: Option<ProgressCallback>,
    ) -> Result<BatchSendResult, CoreError> {
        let total_known_bytes: u64 = items.iter().filter_map(|i| i.total_size).sum();
        let has_unknown_size = items.iter().any(|i| i.total_size.is_none());

        let (offer_tx, offer_rx) = oneshot::channel();
        self.offer_waiters
            .lock()
            .await
            .insert(batch_id.clone(), offer_tx);

        let offer = TransferOfferMsg {
            batch_id: batch_id.clone(),
            file_count: items.len() as u32,
            total_known_bytes,
            has_unknown_size,
            destination,
            source,
            note,
        };
        let mut flags = 0u8;
        if destination == ReceiveDestination::AgentInbox {
            flags |= FLAG_AGENT_INBOX;
        }
        if source == TransferSource::Mcp {
            flags |= FLAG_SOURCE_MCP;
        }
        self.writer
            .send_ctrl(Frame::new(FrameType::TransferOffer, 0, encode_cbor(&offer)?).with_flags(flags))
            .await?;

        let ans = tokio::time::timeout(std::time::Duration::from_secs(15), offer_rx)
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(|_| CoreError::SessionClosed)?;
        if !ans.accepted {
            return Err(CoreError::TransferRejected(
                ans.reject_reason.unwrap_or(RejectReason::UserRejected),
            ));
        }

        // Pipeline up to MAX_INFLIGHT_STREAMS (16) concurrent file streams over this TCP connection.
        let sem = Arc::new(Semaphore::new(MAX_INFLIGHT_STREAMS));
        let mut join_set = JoinSet::new();

        for item in items {
            let permit = sem.clone().acquire_owned().await.unwrap();
            let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
            let writer = self.writer.clone();
            let waiters = self.stream_waiters.clone();
            let bid = batch_id.clone();
            let hook = slice_hook.clone();
            let cflag = cancel_flag.clone();
            let pcb = progress_cb.clone();

            join_set.spawn(async move {
                let _permit = permit;
                let (ev_tx, ev_rx) = mpsc::channel(32);
                waiters.lock().await.insert(stream_id, ev_tx);
                let out = send_single_stream(
                    stream_id,
                    bid,
                    item,
                    destination,
                    source,
                    writer,
                    ev_rx,
                    hook,
                    cflag,
                    pcb,
                )
                .await;
                waiters.lock().await.remove(&stream_id);
                out
            });
        }

        let mut outcomes = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(outcome) = res {
                outcomes.push(outcome);
            }
        }
        outcomes.sort_by_key(|o| match o {
            FileSendOutcome::Completed { file_id, .. }
            | FileSendOutcome::SkippedDuplicate { file_id, .. }
            | FileSendOutcome::Rejected { file_id, .. }
            | FileSendOutcome::Cancelled { file_id, .. }
            | FileSendOutcome::Failed { file_id, .. } => *file_id,
        });

        Ok(BatchSendResult {
            batch_id,
            outcomes,
            destination,
            source,
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_single_stream(
    stream_id: u32,
    batch_id: String,
    item: SendItem,
    destination: ReceiveDestination,
    source: TransferSource,
    writer: SessionWriter,
    mut ev_rx: mpsc::Receiver<OutboundStreamEvent>,
    slice_hook: Option<SliceHook>,
    cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    progress_cb: Option<ProgressCallback>,
) -> FileSendOutcome {
    let file_id = item.file_id;
    let rel_path = item.rel_path.clone();

    let mut flags = 0u8;
    if item.total_size.is_none() {
        flags |= FLAG_UNKNOWN_SIZE;
    }
    if destination == ReceiveDestination::AgentInbox {
        flags |= FLAG_AGENT_INBOX;
    }
    if source == TransferSource::Mcp {
        flags |= FLAG_SOURCE_MCP;
    }

    let open = FileOpenMsg {
        batch_id,
        file_id,
        rel_path: item.rel_path,
        total_size: item.total_size,
        mime: item.mime,
        mtime_unix: None,
        dedup_hash: item.dedup_hash,
        destination,
        source,
    };
    let Ok(payload) = encode_cbor(&open) else {
        return FileSendOutcome::Failed {
            file_id,
            rel_path,
            error: FileTransferError::StorageIo {
                message: "encode FileOpen failed".into(),
            },
        };
    };
    if writer
        .send_data(Frame::new(FrameType::FileOpen, stream_id, payload).with_flags(flags))
        .await
        .is_err()
    {
        return FileSendOutcome::Cancelled {
            file_id,
            rel_path,
            reason: "session closed".into(),
            shortfall_bytes: None,
            reclaimable_orphan_bytes: None,
        };
    }

    let accept = match ev_rx.recv().await {
        Some(OutboundStreamEvent::FileAccept(a)) => a,
        Some(OutboundStreamEvent::Cancel(c)) => {
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: c.detail.unwrap_or_else(|| format!("{:?}", c.reason)),
                shortfall_bytes: c.shortfall_bytes,
                reclaimable_orphan_bytes: c.reclaimable_orphan_bytes,
            };
        }
        _ => {
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: "no FileAccept received".into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            };
        }
    };

    let verified_bitmap = match accept {
        FileAcceptMsg::AcceptNew => Vec::new(),
        FileAcceptMsg::Resume { verified_chunks, .. } => verified_chunks,
        FileAcceptMsg::SkipDuplicate => {
            return FileSendOutcome::SkippedDuplicate { file_id, rel_path };
        }
        FileAcceptMsg::Reject { reason } => {
            return FileSendOutcome::Rejected {
                file_id,
                rel_path,
                reason,
            };
        }
    };

    // Stream logical 1 MiB chunks split into exact 32 KiB slices (32 slices per full chunk).
    let mut file_hasher = StreamHasher::new();
    let mut total_bytes = 0u64;
    let mut bytes_sent = 0u64;
    let mut chunk_idx = 0u32;

    let mut chunk_buf = vec![0u8; CHUNK_SIZE];
    let mut file_reader = match &item.source {
        SendSource::Path(p) => match std::fs::File::open(p) {
            Ok(f) => Some(f),
            Err(e) => {
                return FileSendOutcome::Failed {
                    file_id,
                    rel_path,
                    error: FileTransferError::StorageIo {
                        message: e.to_string(),
                    },
                };
            }
        },
        _ => None,
    };
    let mut mem_offset = 0usize;

    loop {
        let n = match &item.source {
            SendSource::Path(_) => {
                let f = file_reader.as_mut().unwrap();
                match read_full_chunk_sync(f, &mut chunk_buf) {
                    Ok(n) => n,
                    Err(e) => {
                        return FileSendOutcome::Failed {
                            file_id,
                            rel_path,
                            error: FileTransferError::StorageIo {
                                message: e.to_string(),
                            },
                        };
                    }
                }
            }
            SendSource::OpenFile { file } => {
                let mut f = file.lock().unwrap();
                match read_full_chunk_sync(&mut f, &mut chunk_buf) {
                    Ok(n) => n,
                    Err(e) => {
                        return FileSendOutcome::Failed {
                            file_id,
                            rel_path,
                            error: FileTransferError::StorageIo {
                                message: e.to_string(),
                            },
                        };
                    }
                }
            }
            SendSource::Bytes(data) => {
                if mem_offset >= data.len() {
                    0
                } else {
                    let take = (data.len() - mem_offset).min(CHUNK_SIZE);
                    chunk_buf[..take].copy_from_slice(&data[mem_offset..mem_offset + take]);
                    mem_offset += take;
                    take
                }
            }
            SendSource::UnknownStream { reader } => {
                let mut guard = reader.lock().await;
                match read_full_chunk_async(guard.as_mut(), &mut chunk_buf).await {
                    Ok(n) => n,
                    Err(e) => {
                        return FileSendOutcome::Failed {
                            file_id,
                            rel_path,
                            error: FileTransferError::StorageIo {
                                message: e.to_string(),
                            },
                        };
                    }
                }
            }
        };

        if n == 0 {
            break;
        }

        file_hasher.update(&chunk_buf[..n]);
        total_bytes = total_bytes.saturating_add(n as u64);

        if bitmap_get(&verified_bitmap, chunk_idx) {
            chunk_idx += 1;
            continue;
        }

        // Send slices of exact 32 KiB (32 slices = 1 MiB).
        let mut slice_offset = 0usize;
        while slice_offset < n {
            // Check asynchronously for early cancel / disk_full from receiver.
            if let Ok(ev) = ev_rx.try_recv() {
                if let OutboundStreamEvent::Cancel(c) = ev {
                    return FileSendOutcome::Cancelled {
                        file_id,
                        rel_path,
                        reason: c.detail.unwrap_or_else(|| format!("{:?}", c.reason)),
                        shortfall_bytes: c.shortfall_bytes,
                        reclaimable_orphan_bytes: c.reclaimable_orphan_bytes,
                    };
                }
            }

            if cancel_flag
                .as_ref()
                .is_some_and(|f| f.load(Ordering::SeqCst))
            {
                send_cancel(
                    &writer,
                    stream_id,
                    CancelReason::UserCancelled,
                    "cancelled by caller",
                    None,
                    None,
                )
                .await;
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: "cancelled by caller".into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }

            let take = (n - slice_offset).min(SLICE_SIZE);
            if let Some(ref hook) = slice_hook {
                if !hook(file_id, chunk_idx, slice_offset as u32) {
                    return FileSendOutcome::Cancelled {
                        file_id,
                        rel_path,
                        reason: "fault injected drop".into(),
                        shortfall_bytes: None,
                        reclaimable_orphan_bytes: None,
                    };
                }
            }

            let payload = encode_data_slice(
                chunk_idx,
                slice_offset as u32,
                &chunk_buf[slice_offset..slice_offset + take],
            );
            if writer
                .send_data(Frame::new(FrameType::DataSlice, stream_id, payload).with_flags(flags))
                .await
                .is_err()
            {
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: "connection dropped".into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }
            slice_offset += take;
            bytes_sent = bytes_sent.saturating_add(take as u64);
            if let Some(ref cb) = progress_cb {
                cb(file_id, bytes_sent);
            }
        }

        let mut ch = StreamHasher::new();
        ch.update(&chunk_buf[..n]);
        let chunk_digest = ch.finalize();
        if writer
            .send_data(Frame::new(
                FrameType::ChunkDone,
                stream_id,
                encode_chunk_done(chunk_idx, n as u32, &chunk_digest),
            ))
            .await
            .is_err()
        {
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: "connection dropped".into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            };
        }

        // Wait for chunk ack / cancel so disk_full cancels promptly on unknown-length streams.
        loop {
            match ev_rx.recv().await {
                Some(OutboundStreamEvent::ChunkAck(ack)) if ack.chunk_idx == chunk_idx && ack.ok => {
                    break;
                }
                Some(OutboundStreamEvent::Cancel(c)) => {
                    return FileSendOutcome::Cancelled {
                        file_id,
                        rel_path,
                        reason: c.detail.unwrap_or_else(|| format!("{:?}", c.reason)),
                        shortfall_bytes: c.shortfall_bytes,
                        reclaimable_orphan_bytes: c.reclaimable_orphan_bytes,
                    };
                }
                Some(OutboundStreamEvent::FileDone(done)) if !done.ok => {
                    return FileSendOutcome::Failed {
                        file_id,
                        rel_path,
                        error: done.error.unwrap_or(FileTransferError::HashMismatch),
                    };
                }
                None => {
                    return FileSendOutcome::Cancelled {
                        file_id,
                        rel_path,
                        reason: "connection closed waiting for chunk ack".into(),
                        shortfall_bytes: None,
                        reclaimable_orphan_bytes: None,
                    };
                }
                _ => {}
            }
        }

        chunk_idx += 1;
    }

    let file_digest = file_hasher.finalize();
    if writer
        .send_data(Frame::new(
            FrameType::StreamEof,
            stream_id,
            encode_stream_eof(total_bytes, &file_digest),
        ))
        .await
        .is_err()
    {
        return FileSendOutcome::Cancelled {
            file_id,
            rel_path,
            reason: "connection dropped before EOF".into(),
            shortfall_bytes: None,
            reclaimable_orphan_bytes: None,
        };
    }

    loop {
        match ev_rx.recv().await {
            Some(OutboundStreamEvent::FileDone(done)) => {
                if done.ok {
                    return FileSendOutcome::Completed {
                        file_id,
                        rel_path,
                        final_name: done.final_name.unwrap_or_default(),
                        bytes_sent,
                    };
                } else {
                    return FileSendOutcome::Failed {
                        file_id,
                        rel_path,
                        error: done.error.unwrap_or(FileTransferError::HashMismatch),
                    };
                }
            }
            Some(OutboundStreamEvent::Cancel(c)) => {
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: c.detail.unwrap_or_else(|| format!("{:?}", c.reason)),
                    shortfall_bytes: c.shortfall_bytes,
                    reclaimable_orphan_bytes: c.reclaimable_orphan_bytes,
                };
            }
            None => {
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: "connection closed waiting for FileDone".into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }
            _ => {}
        }
    }
}

fn read_full_chunk_sync(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

async fn read_full_chunk_async(
    reader: &mut (dyn AsyncRead + Unpin + Send),
    buf: &mut [u8],
) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Optional helper to compute file SHA/BLAKE3 for sender dedup hints.
pub fn compute_file_blake3(path: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(0))?;
    let mut hasher = StreamHasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

async fn handle_file_open(
    stream_id: u32,
    payload: &[u8],
    writer: &SessionWriter,
    storage: &Arc<dyn ReceiveStorage>,
    ledger: &VolumeSpaceLedger,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
) {
    let Ok(open) = decode_cbor::<FileOpenMsg>(payload) else {
        return;
    };
    let send_accept = |msg: FileAcceptMsg| {
        let w = writer.clone();
        async move {
            if let Ok(p) = encode_cbor(&msg) {
                let _ = w
                    .send_ctrl(Frame::new(FrameType::FileAccept, stream_id, p))
                    .await;
            }
        }
    };

    let safe_rel = match sanitize_relative_path(&open.rel_path) {
        Ok(p) => p,
        Err(e) => {
            send_accept(FileAcceptMsg::Reject {
                reason: RejectReason::InvalidPath {
                    message: e.to_string(),
                },
            })
            .await;
            return;
        }
    };

    if let Some(ref dedup_hash) = open.dedup_hash {
        if storage
            .find_duplicate(open.destination, dedup_hash)
            .await
            .unwrap_or(false)
        {
            send_accept(FileAcceptMsg::SkipDuplicate).await;
            return;
        }
    }

    let resume = storage
        .probe_resume(&open.batch_id, open.file_id, open.destination, &safe_rel)
        .await
        .ok()
        .flatten();
    let already_written_bytes = resume.as_ref().map_or(0, |r| r.already_written_bytes);

    let space_info = match storage.query_space() {
        Ok(i) => i,
        Err(e) => {
            send_accept(FileAcceptMsg::Reject {
                reason: RejectReason::StorageUnavailable {
                    message: e.to_string(),
                },
            })
            .await;
            return;
        }
    };
    let orphans = storage.reclaimable_orphan_bytes().unwrap_or(0);
    let reservation = match ledger.reserve(
        &space_info,
        &SpaceRequest {
            total_size: open.total_size,
            already_written_bytes,
            is_duplicate_skip: false,
        },
        orphans,
    ) {
        Ok(r) => r,
        Err(rej) => {
            send_accept(FileAcceptMsg::Reject {
                reason: RejectReason::DiskFull {
                    shortfall_bytes: rej.shortfall_bytes,
                    available_bytes: rej.available_bytes,
                    required_bytes: rej.required_bytes,
                    reclaimable_orphan_bytes: rej.reclaimable_orphan_bytes,
                },
            })
            .await;
            return;
        }
    };

    let spec = FileOpenSpec {
        batch_id: open.batch_id.clone(),
        file_id: open.file_id,
        safe_rel_path: safe_rel,
        total_size: open.total_size,
        destination: open.destination,
        dedup_hash: open.dedup_hash,
        resume_existing: resume.is_some(),
    };
    let sink = match storage.open_sink(spec, reservation).await {
        Ok(s) => s,
        Err(e) => {
            let reason = match e {
                StorageError::SymlinkDetected(m) | StorageError::PathRejected(m) => {
                    RejectReason::InvalidPath { message: m }
                }
                other => RejectReason::StorageUnavailable {
                    message: other.to_string(),
                },
            };
            send_accept(FileAcceptMsg::Reject { reason }).await;
            return;
        }
    };

    let reply = if let Some(r) = resume {
        FileAcceptMsg::Resume {
            verified_chunks: r.verified_chunks,
            already_written_bytes: r.already_written_bytes,
        }
    } else {
        FileAcceptMsg::AcceptNew
    };

    incoming_streams.insert(
        stream_id,
        IncomingStream {
            sink,
            batch_id: open.batch_id,
            file_id: open.file_id,
            rel_path: open.rel_path,
            destination: open.destination,
            source: open.source,
            is_unknown_size: open.total_size.is_none(),
            bytes_since_space_check: 0,
            volume_key: space_info.volume_key,
        },
    );
    send_accept(reply).await;
}

async fn handle_data_slice(
    stream_id: u32,
    payload: &[u8],
    writer: &SessionWriter,
    storage: &Arc<dyn ReceiveStorage>,
    ledger: &VolumeSpaceLedger,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
) {
    let Ok((chunk_idx, slice_offset, data)) = decode_data_slice(payload) else {
        return;
    };
    if data.len() > SLICE_SIZE || (slice_offset as usize).saturating_add(data.len()) > CHUNK_SIZE {
        if let Some(st) = incoming_streams.remove(&stream_id) {
            let _ = st.sink.abort(false).await;
            send_cancel(writer, stream_id, CancelReason::ProtocolError, "slice out of bounds", None, None).await;
        }
        return;
    }

    let Some(st) = incoming_streams.get_mut(&stream_id) else {
        return;
    };

    if let Err(e) = st.sink.write_slice(chunk_idx, slice_offset, data).await {
        let st = incoming_streams.remove(&stream_id).unwrap();
        let _ = st.sink.abort(false).await;
        let orphans = storage.reclaimable_orphan_bytes().unwrap_or(0);
        send_cancel(
            writer,
            stream_id,
            CancelReason::DiskFull,
            &e.to_string(),
            Some(0),
            Some(orphans),
        )
        .await;
        return;
    }

    // Periodic disk-headroom guard every 16 MiB for `UNKNOWN_SIZE` streams.
    if st.is_unknown_size {
        st.bytes_since_space_check = st.bytes_since_space_check.saturating_add(data.len() as u64);
        if st.bytes_since_space_check >= UNKNOWN_SIZE_RECHECK_INTERVAL_BYTES {
            st.bytes_since_space_check = 0;
            let other_reserved = ledger.reserved_for(&st.volume_key);
            if let Err(rej) = storage.check_unknown_stream_headroom(other_reserved) {
                let st = incoming_streams.remove(&stream_id).unwrap();
                // Abort and delete the active stream's temp file FIRST so orphan count
                // reflects only pre-existing orphan staging files.
                let _ = st.sink.abort(false).await;
                let orphans = storage.reclaimable_orphan_bytes().unwrap_or(0);
                send_cancel(
                    writer,
                    stream_id,
                    CancelReason::DiskFull,
                    "unknown-size stream crossed safety watermark",
                    Some(rej.shortfall_bytes),
                    Some(orphans),
                )
                .await;
            }
        }
    }
}

async fn handle_chunk_done(
    stream_id: u32,
    payload: &[u8],
    writer: &SessionWriter,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
) {
    let Ok((chunk_idx, chunk_len, expected_digest)) = decode_chunk_done(payload) else {
        return;
    };
    let Some(st) = incoming_streams.get_mut(&stream_id) else {
        return;
    };
    match st.sink.commit_chunk(chunk_idx, chunk_len, &expected_digest).await {
        Ok(()) => {
            let ack = ChunkAckMsg {
                chunk_idx,
                ok: true,
                window_credit: 4,
            };
            if let Ok(p) = encode_cbor(&ack) {
                let _ = writer
                    .send_ctrl(Frame::new(FrameType::ChunkAck, stream_id, p))
                    .await;
            }
        }
        Err(StorageError::ChunkHashMismatch(_)) => {
            let st = incoming_streams.remove(&stream_id).unwrap();
            let _ = st.sink.abort(false).await;
            let done = FileDoneMsg {
                ok: false,
                error: Some(FileTransferError::ChunkHashMismatch { chunk_idx }),
                final_name: None,
                bytes_received: 0,
            };
            if let Ok(p) = encode_cbor(&done) {
                let _ = writer
                    .send_ctrl(Frame::new(FrameType::FileDone, stream_id, p))
                    .await;
            }
        }
        Err(e) => {
            let st = incoming_streams.remove(&stream_id).unwrap();
            let _ = st.sink.abort(false).await;
            send_cancel(
                writer,
                stream_id,
                CancelReason::DiskFull,
                &e.to_string(),
                None,
                None,
            )
            .await;
        }
    }
}

async fn handle_stream_eof(
    stream_id: u32,
    payload: &[u8],
    peer_device_id: &str,
    writer: &SessionWriter,
    db: &StateDb,
    events: &broadcast::Sender<NodeEvent>,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
) {
    let Ok((final_total_size, expected_digest)) = decode_stream_eof(payload) else {
        return;
    };
    let Some(st) = incoming_streams.remove(&stream_id) else {
        return;
    };
    let batch_id = st.batch_id;
    let file_id = st.file_id;
    let rel_path = st.rel_path;
    let destination = st.destination;
    let source = st.source;

    let done = match st.sink.finalize(final_total_size, &expected_digest).await {
        Ok(fin) => {
            let _ = db.record_dedup(
                destination,
                &to_hex(&fin.file_digest),
                &fin.final_path.to_string_lossy(),
                fin.bytes_received,
            );
            let _ = db.record_history(&crate::storage::db::TransferHistoryRecord {
                id: uuid::Uuid::new_v4().to_string(),
                batch_id: batch_id.clone(),
                peer_device_id: peer_device_id.to_string(),
                direction: "recv".to_string(),
                rel_path,
                final_path: Some(fin.final_path.to_string_lossy().to_string()),
                size_bytes: fin.bytes_received,
                blake3_hex: Some(to_hex(&fin.file_digest)),
                source,
                destination,
                status: "completed".to_string(),
                error: None,
                created_at_unix: crate::storage::db::now_unix(),
            });
            let _ = events.send(NodeEvent::FileReceived {
                peer_device_id: peer_device_id.to_string(),
                batch_id,
                file_id,
                final_path: fin.final_path,
                final_name: fin.final_name.clone(),
                bytes_received: fin.bytes_received,
                destination,
                source,
            });
            FileDoneMsg {
                ok: true,
                error: None,
                final_name: Some(fin.final_name),
                bytes_received: fin.bytes_received,
            }
        }
        Err(e) => {
            let err = match e {
                StorageError::FileHashMismatch => FileTransferError::HashMismatch,
                StorageError::SizeMismatch { .. } => FileTransferError::SizeMismatch,
                StorageError::SymlinkDetected(m) | StorageError::PathRejected(m) => {
                    FileTransferError::PathRejected { message: m }
                }
                other => FileTransferError::StorageIo {
                    message: other.to_string(),
                },
            };
            FileDoneMsg {
                ok: false,
                error: Some(err),
                final_name: None,
                bytes_received: 0,
            }
        }
    };
    if let Ok(p) = encode_cbor(&done) {
        let _ = writer
            .send_ctrl(Frame::new(FrameType::FileDone, stream_id, p))
            .await;
    }
}

async fn send_cancel(
    writer: &SessionWriter,
    stream_id: u32,
    reason: CancelReason,
    detail: &str,
    shortfall_bytes: Option<u64>,
    reclaimable_orphan_bytes: Option<u64>,
) {
    let msg = StreamCancelMsg {
        reason,
        detail: Some(detail.to_string()),
        shortfall_bytes,
        reclaimable_orphan_bytes,
    };
    if let Ok(p) = encode_cbor(&msg) {
        let _ = writer
            .send_ctrl(Frame::new(FrameType::StreamCancel, stream_id, p))
            .await;
    }
}
