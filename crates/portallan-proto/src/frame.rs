use crate::{FRAME_HEADER_LEN, MAX_FRAME_LEN, MAX_FRAME_PAYLOAD_LEN, PROTO_VERSION};
use thiserror::Error;

pub const FLAG_END_STREAM: u8 = 0x01;
pub const FLAG_HAS_PADDING: u8 = 0x02;
pub const FLAG_UNKNOWN_SIZE: u8 = 0x04;
pub const FLAG_AGENT_INBOX: u8 = 0x08;
pub const FLAG_SOURCE_MCP: u8 = 0x10;

/// Inner multiplexed frame types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Hello = 0x01,
    Ping = 0x02,
    Pong = 0x03,
    PairSubmit = 0x04,
    PairResult = 0x05,
    Rekey = 0x06,
    Goodbye = 0x07,
    SpeedLimitUpdate = 0x08,

    TransferOffer = 0x10,
    TransferAnswer = 0x11,

    FileOpen = 0x20,
    FileAccept = 0x21,
    DataSlice = 0x22,
    ChunkDone = 0x23,
    ChunkAck = 0x24,
    StreamEof = 0x25,
    FileDone = 0x26,
    StreamCancel = 0x27,

    TextMsg = 0x30,
    TextAck = 0x31,

    RemoteGrant = 0x41,
    RemoteCmd = 0x42,
    RemotePointer = 0x43,
    RemoteAck = 0x44,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::Hello),
            0x02 => Some(Self::Ping),
            0x03 => Some(Self::Pong),
            0x04 => Some(Self::PairSubmit),
            0x05 => Some(Self::PairResult),
            0x06 => Some(Self::Rekey),
            0x07 => Some(Self::Goodbye),
            0x08 => Some(Self::SpeedLimitUpdate),
            0x10 => Some(Self::TransferOffer),
            0x11 => Some(Self::TransferAnswer),
            0x20 => Some(Self::FileOpen),
            0x21 => Some(Self::FileAccept),
            0x22 => Some(Self::DataSlice),
            0x23 => Some(Self::ChunkDone),
            0x24 => Some(Self::ChunkAck),
            0x25 => Some(Self::StreamEof),
            0x26 => Some(Self::FileDone),
            0x27 => Some(Self::StreamCancel),
            0x30 => Some(Self::TextMsg),
            0x31 => Some(Self::TextAck),
            0x41 => Some(Self::RemoteGrant),
            0x42 => Some(Self::RemoteCmd),
            0x43 => Some(Self::RemotePointer),
            0x44 => Some(Self::RemoteAck),
            _ => None,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("frame too short: {0} bytes")]
    TooShort(usize),
    #[error("frame exceeds maximum size: {0} > {MAX_FRAME_LEN}")]
    TooLarge(usize),
    #[error("unsupported protocol version: 0x{0:02x}")]
    UnsupportedVersion(u8),
    #[error("unknown frame type: 0x{0:02x}")]
    UnknownFrameType(u8),
    #[error("invalid padding length: {pad_len} exceeds payload {payload_len}")]
    InvalidPadding { pad_len: usize, payload_len: usize },
    #[error("invalid data slice payload")]
    InvalidDataSlice,
    #[error("invalid chunk done payload")]
    InvalidChunkDone,
    #[error("invalid stream eof payload")]
    InvalidStreamEof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame_type: FrameType,
    pub flags: u8,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(frame_type: FrameType, stream_id: u32, payload: Vec<u8>) -> Self {
        Self {
            frame_type,
            flags: 0,
            stream_id,
            payload,
        }
    }

    pub fn with_flags(mut self, flags: u8) -> Self {
        self.flags = flags;
        self
    }

    pub fn encode(&self) -> Result<Vec<u8>, FrameError> {
        if self.payload.len() > MAX_FRAME_PAYLOAD_LEN {
            return Err(FrameError::TooLarge(FRAME_HEADER_LEN + self.payload.len()));
        }
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + self.payload.len());
        buf.push(PROTO_VERSION);
        buf.push(self.frame_type as u8);
        buf.push(self.flags);
        buf.push(0); // reserved
        buf.extend_from_slice(&self.stream_id.to_be_bytes());
        buf.extend_from_slice(&self.payload);
        Ok(buf)
    }

    /// Encodes a frame with trailing zero padding (total padding length appended as u16 BE).
    pub fn encode_with_padding(&self, pad_bytes: usize) -> Result<Vec<u8>, FrameError> {
        if pad_bytes == 0 {
            return self.encode();
        }
        let extra = pad_bytes
            .checked_add(2)
            .ok_or(FrameError::TooLarge(usize::MAX))?;
        let total_payload = self
            .payload
            .len()
            .checked_add(extra)
            .ok_or(FrameError::TooLarge(usize::MAX))?;
        if total_payload > MAX_FRAME_PAYLOAD_LEN {
            return Err(FrameError::TooLarge(
                FRAME_HEADER_LEN.saturating_add(total_payload),
            ));
        }
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + total_payload);
        buf.push(PROTO_VERSION);
        buf.push(self.frame_type as u8);
        buf.push(self.flags | FLAG_HAS_PADDING);
        buf.push(0);
        buf.extend_from_slice(&self.stream_id.to_be_bytes());
        buf.extend_from_slice(&self.payload);
        buf.resize(buf.len() + pad_bytes, 0);
        buf.extend_from_slice(&(pad_bytes as u16).to_be_bytes());
        Ok(buf)
    }

    pub fn decode(raw: &[u8]) -> Result<Self, FrameError> {
        if raw.len() < FRAME_HEADER_LEN {
            return Err(FrameError::TooShort(raw.len()));
        }
        if raw.len() > MAX_FRAME_LEN {
            return Err(FrameError::TooLarge(raw.len()));
        }
        let ver = raw[0];
        if ver != PROTO_VERSION {
            return Err(FrameError::UnsupportedVersion(ver));
        }
        let frame_type =
            FrameType::from_u8(raw[1]).ok_or(FrameError::UnknownFrameType(raw[1]))?;
        let flags = raw[2];
        let stream_id = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let mut payload = &raw[FRAME_HEADER_LEN..];

        if (flags & FLAG_HAS_PADDING) != 0 {
            if payload.len() < 2 {
                return Err(FrameError::InvalidPadding {
                    pad_len: 2,
                    payload_len: payload.len(),
                });
            }
            let pad_len = u16::from_be_bytes([payload[payload.len() - 2], payload[payload.len() - 1]])
                as usize;
            if pad_len + 2 > payload.len() {
                return Err(FrameError::InvalidPadding {
                    pad_len,
                    payload_len: payload.len(),
                });
            }
            payload = &payload[..payload.len() - pad_len - 2];
        }

        Ok(Self {
            frame_type,
            flags,
            stream_id,
            payload: payload.to_vec(),
        })
    }
}

/// Compact binary DATA_SLICE payload: [chunk_idx: u32 BE][slice_offset: u32 BE][data...].
pub fn encode_data_slice(chunk_idx: u32, slice_offset: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data.len());
    out.extend_from_slice(&chunk_idx.to_be_bytes());
    out.extend_from_slice(&slice_offset.to_be_bytes());
    out.extend_from_slice(data);
    out
}

pub fn decode_data_slice(payload: &[u8]) -> Result<(u32, u32, &[u8]), FrameError> {
    if payload.len() < 8 {
        return Err(FrameError::InvalidDataSlice);
    }
    let chunk_idx = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let slice_offset = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    Ok((chunk_idx, slice_offset, &payload[8..]))
}

/// Compact binary CHUNK_DONE payload: [chunk_idx: u32 BE][chunk_len: u32 BE][blake3: 32B].
pub fn encode_chunk_done(chunk_idx: u32, chunk_len: u32, digest: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(&chunk_idx.to_be_bytes());
    out.extend_from_slice(&chunk_len.to_be_bytes());
    out.extend_from_slice(digest);
    out
}

pub fn decode_chunk_done(payload: &[u8]) -> Result<(u32, u32, [u8; 32]), FrameError> {
    if payload.len() != 40 {
        return Err(FrameError::InvalidChunkDone);
    }
    let chunk_idx = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let chunk_len = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&payload[8..40]);
    Ok((chunk_idx, chunk_len, digest))
}

/// Compact binary STREAM_EOF payload: [total_size: u64 BE][file_blake3: 32B].
pub fn encode_stream_eof(total_size: u64, file_digest: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(&total_size.to_be_bytes());
    out.extend_from_slice(file_digest);
    out
}

pub fn decode_stream_eof(payload: &[u8]) -> Result<(u64, [u8; 32]), FrameError> {
    if payload.len() != 40 {
        return Err(FrameError::InvalidStreamEof);
    }
    let mut sz = [0u8; 8];
    sz.copy_from_slice(&payload[0..8]);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&payload[8..40]);
    Ok((u64::from_be_bytes(sz), digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_and_padding() {
        let f = Frame::new(FrameType::TextMsg, 0, b"hello".to_vec()).with_flags(FLAG_SOURCE_MCP);
        let raw = f.encode().unwrap();
        assert_eq!(Frame::decode(&raw).unwrap(), f);

        let padded = f.encode_with_padding(32).unwrap();
        assert_eq!(padded.len(), raw.len() + 34);
        let dec = Frame::decode(&padded).unwrap();
        assert_eq!(dec.frame_type, FrameType::TextMsg);
        assert_eq!(dec.payload, b"hello");
        assert_eq!(dec.flags & FLAG_SOURCE_MCP, FLAG_SOURCE_MCP);
    }

    #[test]
    fn frame_rejects_bad_inputs() {
        assert!(matches!(Frame::decode(&[1, 2]), Err(FrameError::TooShort(2))));
        let mut raw = vec![0x99, 0x01, 0, 0, 0, 0, 0, 0];
        assert!(matches!(
            Frame::decode(&raw),
            Err(FrameError::UnsupportedVersion(0x99))
        ));
        raw[0] = PROTO_VERSION;
        raw[1] = 0xFE;
        assert!(matches!(
            Frame::decode(&raw),
            Err(FrameError::UnknownFrameType(0xFE))
        ));
    }

    #[test]
    fn binary_payload_roundtrips() {
        let s = encode_data_slice(3, 65_536, b"abc");
        let (c, off, data) = decode_data_slice(&s).unwrap();
        assert_eq!((c, off, data), (3, 65_536, b"abc".as_slice()));

        let digest = [7u8; 32];
        let cd = encode_chunk_done(2, 1024, &digest);
        assert_eq!(decode_chunk_done(&cd).unwrap(), (2, 1024, digest));

        let eof = encode_stream_eof(9_999_999, &digest);
        assert_eq!(decode_stream_eof(&eof).unwrap(), (9_999_999, digest));
    }

    #[test]
    fn speed_limit_update_frame_type_roundtrips() {
        assert_eq!(FrameType::from_u8(0x08), Some(FrameType::SpeedLimitUpdate));
        let f = Frame::new(FrameType::SpeedLimitUpdate, 3, vec![1, 2, 3]);
        let raw = f.encode().unwrap();
        assert_eq!(raw[1], 0x08);
        assert_eq!(Frame::decode(&raw).unwrap(), f);
    }

    #[test]
    fn remote_control_frame_types_roundtrip() {
        for (byte, ty) in [
            (0x41, FrameType::RemoteGrant),
            (0x42, FrameType::RemoteCmd),
            (0x43, FrameType::RemotePointer),
            (0x44, FrameType::RemoteAck),
        ] {
            assert_eq!(FrameType::from_u8(byte), Some(ty));
            let f = Frame::new(ty, 0, vec![byte]);
            let raw = f.encode().unwrap();
            assert_eq!(raw[1], byte);
            assert_eq!(Frame::decode(&raw).unwrap(), f);
        }
        assert_eq!(FrameType::from_u8(0x45), None);
    }
}
