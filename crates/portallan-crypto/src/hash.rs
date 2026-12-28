/// Computes a 32-byte BLAKE3 digest of an in-memory buffer.
pub fn blake3_digest(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// Streaming BLAKE3 hasher for chunks and whole files.
#[derive(Clone, Default)]
pub struct StreamHasher {
    inner: blake3::Hasher,
}

impl StreamHasher {
    pub fn new() -> Self {
        Self {
            inner: blake3::Hasher::new(),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finalize(&self) -> [u8; 32] {
        *self.inner.finalize().as_bytes()
    }
}
