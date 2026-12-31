use crate::CoreError;
use portallan_crypto::noise::NoiseTransport;
use portallan_proto::frame::{Frame, FrameType};
use portallan_proto::{HandshakeMode, MAX_NOISE_RECORD_LEN, NOISE_TAG_LEN};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};

fn decrypt_and_decode(
    transport: &mut NoiseTransport,
    ciphertext: &[u8],
) -> Result<Frame, CoreError> {
    let plain = transport.decrypt(ciphertext).map_err(CoreError::Crypto)?;
    if plain.len() >= 2 && plain[1] == FrameType::Rekey as u8 {
        transport.rekey_incoming();
    }
    Frame::decode(&plain).map_err(CoreError::Frame)
}

/// Reads and decrypts a single framed record from `reader`, advancing incoming rekey state on `Rekey`.
pub(crate) async fn read_single_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    transport: &mut NoiseTransport,
) -> Result<Frame, CoreError> {
    let ct = read_raw_record(reader).await?;
    decrypt_and_decode(transport, &ct)
}

/// Encodes, encrypts, and writes a single framed record to `writer`, advancing outgoing rekey state on `Rekey`.
pub(crate) async fn write_single_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    transport: &mut NoiseTransport,
    frame: &Frame,
) -> Result<(), CoreError> {
    let is_rekey = frame.frame_type == FrameType::Rekey;
    let plain = frame.encode().map_err(CoreError::Frame)?;
    let ciphertext = transport.encrypt(&plain).map_err(CoreError::Crypto)?;
    if is_rekey {
        transport.rekey_outgoing();
    }
    let len_prefix = (ciphertext.len() as u16).to_be_bytes();
    writer.write_all(&len_prefix).await?;
    writer.write_all(&ciphertext).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn write_handshake_mode(stream: &mut TcpStream, mode: HandshakeMode) -> Result<(), CoreError> {
    stream.write_all(&[mode as u8]).await?;
    stream.flush().await?;
    Ok(())
}

pub async fn read_handshake_mode(stream: &mut TcpStream) -> Result<HandshakeMode, CoreError> {
    let mut b = [0u8; 1];
    stream.read_exact(&mut b).await?;
    HandshakeMode::from_byte(b[0]).ok_or(CoreError::InvalidHandshakeMode(b[0]))
}

pub async fn write_raw_record<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> Result<(), CoreError> {
    if bytes.len() > MAX_NOISE_RECORD_LEN {
        return Err(CoreError::InvalidArgument(format!(
            "record too large: {}",
            bytes.len()
        )));
    }
    let len = (bytes.len() as u16).to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_raw_record<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<Vec<u8>, CoreError> {
    let mut len_buf = [0u8; 2];
    reader.read_exact(&mut len_buf).await?;
    let len = u16::from_be_bytes(len_buf) as usize;
    if len < NOISE_TAG_LEN || len > MAX_NOISE_RECORD_LEN {
        return Err(CoreError::InvalidArgument(format!(
            "invalid Noise record length: {len}"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

pub async fn read_handshake_msg(stream: &mut TcpStream) -> Result<Vec<u8>, CoreError> {
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await?;
    let len = u16::from_be_bytes(len_buf) as usize;
    if len > MAX_NOISE_RECORD_LEN {
        return Err(CoreError::InvalidArgument(format!(
            "handshake msg too large: {len}"
        )));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

pub async fn write_handshake_msg(stream: &mut TcpStream, bytes: &[u8]) -> Result<(), CoreError> {
    let len = (bytes.len() as u16).to_be_bytes();
    stream.write_all(&len).await?;
    stream.write_all(bytes).await?;
    stream.flush().await?;
    Ok(())
}

/// Sender half for a multiplexed encrypted session with a priority control lane
/// so `REKEY`, `STREAM_CANCEL`, and `TEXT_MSG` cut ahead of bulk `DATA_SLICE` traffic.
#[derive(Clone)]
pub struct SessionWriter {
    ctrl_tx: mpsc::Sender<Frame>,
    data_tx: mpsc::Sender<Frame>,
}

impl SessionWriter {
    pub async fn send_ctrl(&self, frame: Frame) -> Result<(), CoreError> {
        self.ctrl_tx
            .send(frame)
            .await
            .map_err(|_| CoreError::SessionClosed)
    }

    pub async fn send_data(&self, frame: Frame) -> Result<(), CoreError> {
        self.data_tx
            .send(frame)
            .await
            .map_err(|_| CoreError::SessionClosed)
    }
}

pub fn spawn_record_io(
    read_half: OwnedReadHalf,
    write_half: OwnedWriteHalf,
    transport: NoiseTransport,
) -> (SessionWriter, mpsc::Receiver<Result<Frame, CoreError>>) {
    let transport = Arc::new(Mutex::new(transport));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Frame>(128);
    let (data_tx, mut data_rx) = mpsc::channel::<Frame>(256);
    let (incoming_tx, incoming_rx) = mpsc::channel::<Result<Frame, CoreError>>(256);

    // Dedicated writer task: strictly serializes encrypt + optional rekey_outgoing + TCP write.
    let t_write = transport.clone();
    tokio::spawn(async move {
        let mut w = write_half;
        loop {
            let frame_opt = tokio::select! {
                biased;
                c = ctrl_rx.recv() => c,
                d = data_rx.recv() => d,
            };
            let Some(frame) = frame_opt else {
                break;
            };
            let is_rekey = frame.frame_type == FrameType::Rekey;
            let plain = match frame.encode() {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(
                        "dropping unencodable outgoing frame ({:?}, stream_id={}): {e}",
                        frame.frame_type,
                        frame.stream_id
                    );
                    continue;
                }
            };
            let (ciphertext, auto_rekey) = {
                let mut tr = t_write.lock().await;
                let ct = match tr.encrypt(&plain) {
                    Ok(c) => c,
                    Err(_) => break,
                };
                if is_rekey {
                    tr.rekey_outgoing();
                }
                let need_auto = !is_rekey && tr.should_rekey_outgoing();
                (ct, need_auto)
            };
            let len_prefix = (ciphertext.len() as u16).to_be_bytes();
            if w.write_all(&len_prefix).await.is_err() || w.write_all(&ciphertext).await.is_err() {
                break;
            }
            if ctrl_rx.is_empty() && data_rx.is_empty() && w.flush().await.is_err() {
                break;
            }
            if auto_rekey {
                let rf = Frame::new(FrameType::Rekey, 0, Vec::new());
                let Ok(rp) = rf.encode() else { break };
                let rct = {
                    let mut tr = t_write.lock().await;
                    let Ok(c) = tr.encrypt(&rp) else { break };
                    tr.rekey_outgoing();
                    c
                };
                let lp = (rct.len() as u16).to_be_bytes();
                if w.write_all(&lp).await.is_err()
                    || w.write_all(&rct).await.is_err()
                    || w.flush().await.is_err()
                {
                    break;
                }
            }
        }
    });

    // Dedicated reader task: strictly serializes TCP read + decrypt + optional rekey_incoming.
    let t_read = transport;
    tokio::spawn(async move {
        let mut r = read_half;
        loop {
            let ct = match read_raw_record(&mut r).await {
                Ok(c) => c,
                Err(e) => {
                    let _ = incoming_tx.send(Err(e)).await;
                    break;
                }
            };
            let frame = {
                let mut tr = t_read.lock().await;
                match decrypt_and_decode(&mut tr, &ct) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = incoming_tx.send(Err(e)).await;
                        break;
                    }
                }
            };
            if incoming_tx.send(Ok(frame)).await.is_err() {
                break;
            }
        }
    });

    (SessionWriter { ctrl_tx, data_tx }, incoming_rx)
}
