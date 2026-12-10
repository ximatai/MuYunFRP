//! Experimental v1 wire protocol. A WebSocket binary message carries one frame.

use bytes::{BufMut, Bytes, BytesMut};

pub const HELLO: &[u8] = b"MuYunFRP-local/1\0";
pub const AUTHENTICATED: &[u8] = b"MuYunFRP-local/1\0ok";
pub const BAD_VERSION: &[u8] = b"unsupported experimental protocol";
pub const BAD_TOKEN: &[u8] = b"invalid agent token";
pub const MAX_TOKEN: usize = 256;

pub const MAX_STREAMS: usize = 32;
pub const WINDOW: usize = 4;
pub const MAX_DATA: usize = 16 * 1024;
const HEADER: usize = 5;
pub const MAX_MESSAGE: usize = HEADER + MAX_DATA;

pub type StreamId = u32;

#[derive(Debug)]
pub enum Frame {
    Open,
    Opened,
    OpenFailed,
    Data(Bytes),
    Credit,
    Fin,
    Reset,
}

impl Frame {
    pub fn encode(self, id: StreamId) -> Bytes {
        let (kind, data) = match self {
            Self::Open => (1, Bytes::new()),
            Self::Opened => (2, Bytes::new()),
            Self::OpenFailed => (3, Bytes::new()),
            Self::Data(data) => (4, data),
            Self::Credit => (5, Bytes::new()),
            Self::Fin => (6, Bytes::new()),
            Self::Reset => (7, Bytes::new()),
        };
        let mut message = BytesMut::with_capacity(HEADER + data.len());
        message.put_u8(kind);
        message.put_u32(id);
        message.extend_from_slice(&data);
        message.freeze()
    }

    pub fn decode(message: Bytes) -> Result<(StreamId, Self), &'static str> {
        let &[kind, a, b, c, d, ref body @ ..] = message.as_ref() else {
            return Err("missing stream frame header");
        };
        let id = StreamId::from_be_bytes([a, b, c, d]);
        if id == 0 {
            return Err("stream ID must be nonzero");
        }
        let frame = match (kind, body.len()) {
            (1, 0) => Self::Open,
            (2, 0) => Self::Opened,
            (3, 0) => Self::OpenFailed,
            (4, 1..=MAX_DATA) => Self::Data(message.slice(HEADER..)),
            (5, 0) => Self::Credit,
            (6, 0) => Self::Fin,
            (7, 0) => Self::Reset,
            _ => return Err("unknown stream frame or invalid payload length"),
        };
        Ok((id, frame))
    }
}
