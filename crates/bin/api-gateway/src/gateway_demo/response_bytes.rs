use axum::body::Bytes;

struct BufferedResponse<Buffer, Guard> {
    body: Buffer,
    _guard: Guard,
}

impl<Buffer: AsRef<[u8]>, Guard> AsRef<[u8]> for BufferedResponse<Buffer, Guard> {
    fn as_ref(&self) -> &[u8] {
        self.body.as_ref()
    }
}

pub(super) fn from_vec(body: Vec<u8>, guard: impl Send + 'static) -> Bytes {
    // Retain the slot as long as the transport owns any view of the buffer.
    Bytes::from_owner(BufferedResponse { body, _guard: guard })
}

pub(super) fn from_bytes(body: Bytes, guard: impl Send + 'static) -> Bytes {
    Bytes::from_owner(BufferedResponse { body, _guard: guard })
}
