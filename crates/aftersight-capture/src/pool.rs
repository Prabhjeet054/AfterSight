//! Reusable RGBA buffers. Grab and diff borrow one; they do not allocate a `Vec`.

use std::sync::{Arc, Mutex, MutexGuard};

/// One pooled RGBA frame.
///
/// `prepare` grows the allocation only when the pixel count does not fit.
/// A later frame of the same size reuses the bytes.
pub struct RgbaBuffer {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    len: usize,
    shown: Option<crate::region::ScreenRect>,
}

impl RgbaBuffer {
    /// An empty buffer. The first [`prepare`](Self::prepare) allocates.
    #[must_use]
    pub fn new() -> Self {
        Self { bytes: Vec::new(), width: 0, height: 0, len: 0, shown: None }
    }

    /// Sets the dimensions. Returns whether the `Vec` grew.
    pub fn prepare(&mut self, width: u32, height: u32) -> bool {
        let pixels = usize::try_from(width)
            .unwrap_or(0)
            .saturating_mul(usize::try_from(height).unwrap_or(0));
        let needed = pixels.saturating_mul(4);
        let grew = self.bytes.len() < needed;
        if grew {
            self.bytes.resize(needed, 0);
        }
        self.width = width;
        self.height = height;
        self.len = needed;
        self.shown = None;
        grew
    }

    /// Width in pixels.
    /// Records the area of global screen space, in points, this image
    /// shows. [`prepare`](Self::prepare) clears it, so a backend sets it after
    /// every grab. Without it accessibility boxes cannot be placed and a
    /// frame with an accessibility hit is stored without its image.
    pub fn set_shown(&mut self, shown: Option<crate::region::ScreenRect>) {
        self.shown = shown;
    }

    /// See [`set_shown`](Self::set_shown).
    #[must_use]
    pub const fn shown(&self) -> Option<crate::region::ScreenRect> {
        self.shown
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Packed RGBA for the prepared rectangle.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len.min(self.bytes.len())]
    }

    /// Mutable packed RGBA for the prepared rectangle.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        let len = self.len.min(self.bytes.len());
        &mut self.bytes[..len]
    }
}

impl Default for RgbaBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// A small set of [`RgbaBuffer`] values.
///
/// Checkout does not allocate after the pool has been filled and the buffers
/// have grown to the frame size.
pub struct BufferPool {
    free: Mutex<Vec<RgbaBuffer>>,
}

impl BufferPool {
    /// `slots` buffers. Each starts empty and grows on first use.
    #[must_use]
    pub fn new(slots: usize) -> Arc<Self> {
        let slots = slots.max(1);
        let mut free = Vec::with_capacity(slots);
        for _ in 0..slots {
            free.push(RgbaBuffer::new());
        }
        Arc::new(Self { free: Mutex::new(free) })
    }

    /// Takes a buffer, creating one only if every slot is checked out.
    pub fn checkout(self: &Arc<Self>) -> PooledBuffer {
        let buffer = lock(&self.free).pop().unwrap_or_default();
        PooledBuffer { buffer: Some(buffer), pool: Arc::clone(self) }
    }

    /// Buffers in the pool now (not checked out).
    #[must_use]
    pub fn available(&self) -> usize {
        lock(&self.free).len()
    }

    fn recycle(&self, buffer: RgbaBuffer) {
        let mut free = lock(&self.free);
        if free.len() < free.capacity() {
            free.push(buffer);
        }
    }
}

/// A buffer that returns to the pool when dropped.
pub struct PooledBuffer {
    buffer: Option<RgbaBuffer>,
    pool: Arc<BufferPool>,
}

impl PooledBuffer {
    /// The buffer. Present until [`into_inner`](Self::into_inner).
    #[must_use]
    pub fn get(&self) -> &RgbaBuffer {
        self.buffer.as_ref().unwrap_or(&EMPTY)
    }

    /// Mutable buffer.
    pub fn get_mut(&mut self) -> &mut RgbaBuffer {
        self.buffer.get_or_insert_with(RgbaBuffer::new)
    }

    /// Detaches the buffer so dropping this handle does not recycle it.
    #[must_use]
    pub fn into_inner(mut self) -> RgbaBuffer {
        self.buffer.take().unwrap_or_default()
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            self.pool.recycle(buffer);
        }
    }
}

static EMPTY: RgbaBuffer =
    RgbaBuffer { bytes: Vec::new(), width: 0, height: 0, len: 0, shown: None };

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
