//! ASM1, the on-disk format for one encrypted screenshot or audio chunk.
//!
//! Layout, big-endian. Version 2 (written since Phase 1):
//!
//! ```text
//! magic "ASM1" (4) | version u8 = 2 | content type u8 | key id (16) | nonce base (19)
//! | chunk size u32 | STREAM chunks
//! ```
//!
//! Version 1 (Phase 0, read only) has no content-type byte and is always JPEG:
//!
//! ```text
//! magic "ASM1" (4) | version u8 = 1 | key id (16) | nonce base (19) | chunk size u32
//! | STREAM chunks
//! ```
//!
//! Content types: `0` = JPEG (a screen frame), `1` = Ogg/Opus (an audio chunk),
//! `2` = a compiled lens component (Phase 2, ADR 0050), sealed with the lens's
//! own [`LensKey`] and bound to its lens id.
//!
//! Chunks use XChaCha20-Poly1305 STREAM (`EncryptorBE32` / `DecryptorBE32`).
//! The nonce base is the 19-byte STREAM prefix; the construction appends a
//! big-endian counter and a last-chunk flag. Every chunk's associated data is
//! the raw header (which, in version 2, includes the content type) followed by
//! the object id as 8 big-endian bytes: the frame id for JPEG, the audio chunk
//! id for Opus, the lens id for a compiled lens component. A changed header, content type, or id fails the tag. The writer
//! emits 64 KiB plaintext chunks. A reader rejects a chunk size above 1 MiB, an
//! unknown version or content type, a header of the wrong length for its
//! version, and a file whose content type is not the one the caller expects.
//!
//! Encryption holds one plaintext chunk plus its tag. Decryption holds one
//! ciphertext chunk and the plaintext it just opened. The file is committed
//! with [`aftersight_fs::AtomicWriter`]: a same-directory temporary file, mode
//! `0600`, fsync, rename, and an fsync of the parent. Dropping that writer
//! deletes the temporary file.

use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use aead::consts::{U19, U32};
use aead::generic_array::GenericArray;
use aead::stream::{DecryptorBE32, EncryptorBE32};
use aead::Payload;
use chacha20poly1305::XChaCha20Poly1305;
use zeroize::{Zeroize, Zeroizing};

use aftersight_core::{AudioChunkId, CoreError, FrameId, LensId};
use aftersight_fs::AtomicWriter;

use crate::random::random_bytes;
use crate::secret::{LensKey, SegmentKey};

/// File magic. A file that starts with anything else is rejected.
pub const ASM1_MAGIC: &[u8; 4] = b"ASM1";

/// The version this crate writes. Version 1 is still read.
pub const ASM1_VERSION: u8 = ASM1_VERSION_2;

/// Phase 0 format: no content-type byte, always JPEG. Read only.
pub const ASM1_VERSION_1: u8 = 1;

/// Phase 1 format with a content-type byte bound into the associated data.
pub const ASM1_VERSION_2: u8 = 2;

/// Plaintext bytes in every chunk except the last, which may be shorter.
pub const ASM1_CHUNK_SIZE: u32 = 64 * 1024;

/// Largest chunk size a reader will allocate. Larger values are rejected.
pub const ASM1_MAX_CHUNK_SIZE: u32 = 1024 * 1024;

/// Byte length of a version 2 header, the one this crate writes.
pub const ASM1_HEADER_LEN: usize = ASM1_HEADER_LEN_V1 + 1;

/// Byte length of a version 1 header.
pub const ASM1_HEADER_LEN_V1: usize = 4 + 1 + MediaKeyId::LEN + NONCE_BASE_LEN + 4;

const NONCE_BASE_LEN: usize = 19;
const TAG_LEN: usize = 16;
const OBJECT_ID_LEN: usize = 8;
const MAX_AAD_LEN: usize = ASM1_HEADER_LEN + OBJECT_ID_LEN;

/// What an ASM1 file holds. Stored as one byte in version 2 headers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentType {
    /// A JPEG screenshot. Byte `0`. Every version 1 file is JPEG.
    Jpeg,
    /// An Ogg/Opus audio chunk. Byte `1`.
    Opus,
    /// A compiled lens component (wasmtime's serialized form). Byte `2`.
    LensComponent,
    /// An installed lens package (`.alens`) or its re-encoded icon. Byte `3`.
    LensPackage,
}

impl ContentType {
    /// The header byte.
    #[must_use]
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Jpeg => 0,
            Self::Opus => 1,
            Self::LensComponent => 2,
            Self::LensPackage => 3,
        }
    }

    /// Parses a header byte. Unknown values are `None`.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Jpeg),
            1 => Some(Self::Opus),
            2 => Some(Self::LensComponent),
            3 => Some(Self::LensPackage),
            _ => None,
        }
    }
}

/// The object an ASM1 file belongs to. Its id is bound into every chunk, and
/// its kind fixes the content type, so a frame id cannot open an audio chunk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaObject {
    /// A screen frame, stored as JPEG.
    Frame(FrameId),
    /// An audio chunk, stored as Ogg/Opus.
    AudioChunk(AudioChunkId),
}

impl MediaObject {
    /// The content type this object is stored as.
    #[must_use]
    pub const fn content_type(self) -> ContentType {
        match self {
            Self::Frame(_) => ContentType::Jpeg,
            Self::AudioChunk(_) => ContentType::Opus,
        }
    }

    const fn raw_id(self) -> i64 {
        match self {
            Self::Frame(id) => id.as_raw(),
            Self::AudioChunk(id) => id.as_raw(),
        }
    }
}

/// 16-byte identifier stored in the ASM1 header.
///
/// The bytes name the segment key. They are not secret, and every chunk
/// authenticates them as part of the header.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct MediaKeyId([u8; MediaKeyId::LEN]);

impl MediaKeyId {
    /// Length of a key id, in bytes.
    pub const LEN: usize = 16;

    /// Wraps an existing 16-byte id.
    pub const fn new(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The stored bytes.
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

/// Parsed ASM1 header. The nonce base is file metadata, not a secret.
pub struct AsmHeader {
    version: u8,
    content_type: ContentType,
    key_id: MediaKeyId,
    nonce_base: [u8; NONCE_BASE_LEN],
    chunk_size: u32,
    raw: [u8; ASM1_HEADER_LEN],
    raw_len: usize,
}

impl AsmHeader {
    /// Header version. Writers emit [`ASM1_VERSION`]; version 1 is read only.
    pub const fn version(&self) -> u8 {
        self.version
    }

    /// Content type. Always [`ContentType::Jpeg`] for version 1.
    pub const fn content_type(&self) -> ContentType {
        self.content_type
    }

    /// Key id copied from the header.
    pub const fn key_id(&self) -> MediaKeyId {
        self.key_id
    }

    /// STREAM nonce prefix.
    pub const fn nonce_base(&self) -> &[u8; NONCE_BASE_LEN] {
        &self.nonce_base
    }

    /// Plaintext chunk size declared by the file.
    pub const fn chunk_size(&self) -> u32 {
        self.chunk_size
    }

    /// Header bytes that each chunk authenticates: 44 bytes for version 1,
    /// 45 for version 2.
    pub fn as_bytes(&self) -> &[u8] {
        &self.raw[..self.raw_len]
    }
}

/// Checks `bytes` as an ASM1 header.
///
/// The buffer must be exactly one header: 44 bytes for version 1, 45 for
/// version 2. A wrong length, a wrong magic, an unknown version or content
/// type, a zero chunk size, or a chunk size above [`ASM1_MAX_CHUNK_SIZE`] is
/// an integrity error.
pub fn parse_header(bytes: &[u8]) -> Result<AsmHeader, CoreError> {
    // Shorter than the smallest header is incomplete, before any other check,
    // as in Phase 0.
    let Some(prefix) = bytes.get(..5).filter(|_| bytes.len() >= ASM1_HEADER_LEN_V1) else {
        return Err(CoreError::integrity("media file header is incomplete"));
    };
    if prefix.get(..4) != Some(ASM1_MAGIC.as_slice()) {
        return Err(CoreError::integrity("media file header is invalid"));
    }
    let version = prefix[4];
    let expected = header_len(version)?;
    if bytes.len() != expected {
        return Err(CoreError::integrity("media file header is incomplete"));
    }
    let mut raw = [0u8; ASM1_HEADER_LEN];
    raw[..expected].copy_from_slice(bytes);
    // Offset of the key id: right after the version byte, plus one for the
    // content type in version 2.
    let (content_type, at) = if version == ASM1_VERSION_1 {
        (ContentType::Jpeg, 5)
    } else {
        let Some(content_type) = ContentType::from_byte(raw[5]) else {
            return Err(CoreError::integrity("media file content type is not supported"));
        };
        (content_type, 6)
    };
    let mut key_bytes = [0u8; MediaKeyId::LEN];
    key_bytes.copy_from_slice(&raw[at..at + MediaKeyId::LEN]);
    let at = at + MediaKeyId::LEN;
    let mut nonce_base = [0u8; NONCE_BASE_LEN];
    nonce_base.copy_from_slice(&raw[at..at + NONCE_BASE_LEN]);
    let at = at + NONCE_BASE_LEN;
    let mut size_bytes = [0u8; 4];
    size_bytes.copy_from_slice(&raw[at..at + 4]);
    let chunk_size = u32::from_be_bytes(size_bytes);
    if chunk_size == 0 || chunk_size > ASM1_MAX_CHUNK_SIZE {
        return Err(CoreError::integrity("media file chunk size is not allowed"));
    }
    Ok(AsmHeader {
        version,
        content_type,
        key_id: MediaKeyId::new(key_bytes),
        nonce_base,
        chunk_size,
        raw,
        raw_len: expected,
    })
}

fn header_len(version: u8) -> Result<usize, CoreError> {
    match version {
        ASM1_VERSION_1 => Ok(ASM1_HEADER_LEN_V1),
        ASM1_VERSION_2 => Ok(ASM1_HEADER_LEN),
        _ => Err(CoreError::integrity("media file version is not supported")),
    }
}

/// Encrypts a JPEG frame and atomically replaces `dest`. Writes version 2.
///
/// The reader is pulled one chunk at a time. The destination is unchanged
/// until the temporary file is synced and renamed.
pub fn encrypt_to_file(
    key: &SegmentKey,
    key_id: &MediaKeyId,
    frame_id: FrameId,
    plaintext: impl Read,
    dest: &Path,
) -> Result<(), CoreError> {
    encrypt_media_to_file(key, key_id, MediaObject::Frame(frame_id), plaintext, dest)
}

/// Encrypts a frame or an audio chunk and atomically replaces `dest`.
///
/// The content type comes from `object`: JPEG for a frame, Opus for an audio
/// chunk. Writes version 2.
pub fn encrypt_media_to_file(
    key: &SegmentKey,
    key_id: &MediaKeyId,
    object: MediaObject,
    plaintext: impl Read,
    dest: &Path,
) -> Result<(), CoreError> {
    let mut writer = AtomicWriter::create(dest)?;
    let raw = key.with_key(|bytes| Zeroizing::new(*bytes));
    seal(&raw, key_id, object.content_type(), object.raw_id(), plaintext, &mut writer)?;
    writer.commit()
}

/// Decrypts a JPEG frame (version 1 or 2), checking each chunk before any of
/// its plaintext is returned.
///
/// A truncated file, a reordered chunk, a duplicated chunk, a wrong frame id,
/// a file that holds audio, or a wrong key returns an error. Bytes already
/// copied out of an earlier chunk must be discarded when a later read fails.
/// Header failures return before the reader is created.
pub fn decrypt_stream<R: Read>(
    key: &SegmentKey,
    frame_id: FrameId,
    src: R,
) -> Result<AsmReader<R>, CoreError> {
    decrypt_media_stream(key, MediaObject::Frame(frame_id), src)
}

/// Decrypts the ASM1 file of `object`.
///
/// The header's content type must match `object` (version 1 files are JPEG
/// and open only as a frame). Every chunk then authenticates the header and
/// the object id, so editing the content-type byte also fails the tag.
pub fn decrypt_media_stream<R: Read>(
    key: &SegmentKey,
    object: MediaObject,
    mut src: R,
) -> Result<AsmReader<R>, CoreError> {
    let header = read_header(&mut src)?;
    if header.content_type() != object.content_type() {
        return Err(CoreError::integrity("media file content type does not match"));
    }
    let aad = aad_bytes(header.as_bytes(), object.raw_id());
    let decryptor = key.with_key(|bytes| open_decryptor(bytes, header.nonce_base()));
    Ok(AsmReader {
        src,
        decryptor: Some(decryptor),
        aad,
        chunk_size: header.chunk_size() as usize,
        pending: Vec::new(),
        pending_pos: 0,
        scratch: Vec::new(),
        done: false,
        failed: None,
    })
}

/// Encrypts the compiled form of one lens's component under that lens's key
/// and atomically replaces `dest` (ADR 0050, compiled-component cache).
///
/// The content type is [`ContentType::LensComponent`] and every chunk binds
/// `lens`, so the entry opens only with the same lens key and lens id.
pub fn encrypt_lens_component_to_file(
    key: &LensKey,
    key_id: &MediaKeyId,
    lens: LensId,
    plaintext: impl Read,
    dest: &Path,
) -> Result<(), CoreError> {
    encrypt_lens_file(key, key_id, ContentType::LensComponent, lens, plaintext, dest)
}

/// Encrypts an installed lens package, or its re-encoded icon, under that
/// lens's key and atomically replaces `dest` (ADR 0051, install).
///
/// The content type is [`ContentType::LensPackage`] and every chunk binds
/// `lens`. Crypto-shredding the lens key makes the file unreadable.
pub fn encrypt_lens_package_to_file(
    key: &LensKey,
    key_id: &MediaKeyId,
    lens: LensId,
    plaintext: impl Read,
    dest: &Path,
) -> Result<(), CoreError> {
    encrypt_lens_file(key, key_id, ContentType::LensPackage, lens, plaintext, dest)
}

fn encrypt_lens_file(
    key: &LensKey,
    key_id: &MediaKeyId,
    content_type: ContentType,
    lens: LensId,
    plaintext: impl Read,
    dest: &Path,
) -> Result<(), CoreError> {
    let mut writer = AtomicWriter::create(dest)?;
    let raw = key.with_key(|bytes| Zeroizing::new(*bytes));
    seal(&raw, key_id, content_type, lens.as_raw(), plaintext, &mut writer)?;
    writer.commit()
}

/// Decrypts a compiled lens component written by
/// [`encrypt_lens_component_to_file`].
///
/// A media file, another lens's entry, a wrong key or any edited byte fails
/// with an integrity error before its plaintext is returned.
pub fn decrypt_lens_component_stream<R: Read>(
    key: &LensKey,
    lens: LensId,
    src: R,
) -> Result<AsmReader<R>, CoreError> {
    decrypt_lens_stream(key, ContentType::LensComponent, lens, src)
}

/// Decrypts a lens package or icon written by [`encrypt_lens_package_to_file`].
///
/// A compiled-component entry, a media file, another lens's file, a wrong key
/// or any edited byte fails with an integrity error.
pub fn decrypt_lens_package_stream<R: Read>(
    key: &LensKey,
    lens: LensId,
    src: R,
) -> Result<AsmReader<R>, CoreError> {
    decrypt_lens_stream(key, ContentType::LensPackage, lens, src)
}

fn decrypt_lens_stream<R: Read>(
    key: &LensKey,
    expected: ContentType,
    lens: LensId,
    mut src: R,
) -> Result<AsmReader<R>, CoreError> {
    let header = read_header(&mut src)?;
    if header.content_type() != expected {
        return Err(CoreError::integrity("media file content type does not match"));
    }
    let aad = aad_bytes(header.as_bytes(), lens.as_raw());
    let decryptor = key.with_key(|bytes| open_decryptor(bytes, header.nonce_base()));
    Ok(AsmReader {
        src,
        decryptor: Some(decryptor),
        aad,
        chunk_size: header.chunk_size() as usize,
        pending: Vec::new(),
        pending_pos: 0,
        scratch: Vec::new(),
        done: false,
        failed: None,
    })
}

/// Streaming plaintext of one ASM1 file.
///
/// [`Read`](std::io::Read) yields a chunk only after that chunk's tag verifies.
/// A later failure is [`ErrorKind::InvalidData`](std::io::ErrorKind::InvalidData)
/// carrying a [`CoreError`] of kind integrity. It is not a clean end of file.
pub struct AsmReader<R> {
    src: R,
    decryptor: Option<DecryptorBE32<XChaCha20Poly1305>>,
    aad: Vec<u8>,
    chunk_size: usize,
    pending: Vec<u8>,
    pending_pos: usize,
    scratch: Vec<u8>,
    done: bool,
    failed: Option<&'static str>,
}

impl<R: Read> Read for AsmReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if let Some(message) = self.failed {
            return Err(integrity_io(message));
        }
        while self.pending_pos >= self.pending.len() {
            if self.done {
                return Ok(0);
            }
            if let Err(err) = self.pull_chunk() {
                self.failed = Some(err.message());
                return Err(integrity_io(err.message()));
            }
        }
        let available = &self.pending[self.pending_pos..];
        let n = available.len().min(out.len());
        out[..n].copy_from_slice(&available[..n]);
        self.pending_pos += n;
        if self.pending_pos == self.pending.len() {
            self.pending.zeroize();
            self.pending_pos = 0;
        }
        Ok(n)
    }
}

impl<R> Drop for AsmReader<R> {
    fn drop(&mut self) {
        self.pending.zeroize();
        self.scratch.zeroize();
    }
}

impl<R: Read> AsmReader<R> {
    fn pull_chunk(&mut self) -> Result<(), CoreError> {
        let full = self.chunk_size + TAG_LEN;
        let mut buf = Vec::with_capacity(full);
        buf.append(&mut self.scratch);
        let eof = read_until(&mut self.src, &mut buf, full)?;
        if buf.len() < TAG_LEN {
            buf.zeroize();
            return Err(CoreError::integrity("media file could not be opened"));
        }
        let last = if eof || buf.len() < full {
            true
        } else {
            let mut extra = [0u8; 1];
            let n = read_one(&mut self.src, &mut extra)?;
            if n == 0 {
                true
            } else {
                self.scratch.push(extra[0]);
                false
            }
        };
        let aad = &self.aad;
        let opened = if last {
            let Some(decryptor) = self.decryptor.take() else {
                buf.zeroize();
                return Err(CoreError::integrity("media file could not be opened"));
            };
            decryptor.decrypt_last(Payload { msg: &buf, aad })
        } else {
            let Some(decryptor) = self.decryptor.as_mut() else {
                buf.zeroize();
                return Err(CoreError::integrity("media file could not be opened"));
            };
            decryptor.decrypt_next(Payload { msg: &buf, aad })
        };
        buf.zeroize();
        let plain = opened.map_err(|_| CoreError::integrity("media file could not be opened"))?;
        self.pending = plain;
        self.pending_pos = 0;
        if last {
            self.done = true;
        }
        Ok(())
    }
}

/// Seals `plaintext` under the raw key bytes `key`.
fn seal(
    key: &[u8; 32],
    key_id: &MediaKeyId,
    content_type: ContentType,
    object_id: i64,
    mut plaintext: impl Read,
    dest: &mut impl Write,
) -> Result<(), CoreError> {
    let nonce_base: [u8; NONCE_BASE_LEN] = random_bytes()?;
    let mut encryptor = Some(open_encryptor(key, &nonce_base));
    let header = header_bytes(key_id, content_type, &nonce_base, ASM1_CHUNK_SIZE);
    let aad = aad_bytes(&header, object_id);
    write_all(dest, &header)?;

    let chunk_size = ASM1_CHUNK_SIZE as usize;
    let mut buf = Vec::with_capacity(chunk_size + TAG_LEN);
    loop {
        let eof = read_until(&mut plaintext, &mut buf, chunk_size)?;
        if eof {
            finish_last(&mut encryptor, &aad, &mut buf, dest)?;
            break;
        }
        let mut extra = [0u8; 1];
        let n = read_one(&mut plaintext, &mut extra)?;
        if n == 0 {
            finish_last(&mut encryptor, &aad, &mut buf, dest)?;
            break;
        }
        seal_next(&mut encryptor, &aad, &mut buf, dest)?;
        buf.zeroize();
        buf.push(extra[0]);
    }
    buf.zeroize();
    Ok(())
}

fn finish_last(
    encryptor: &mut Option<EncryptorBE32<XChaCha20Poly1305>>,
    aad: &[u8],
    buf: &mut Vec<u8>,
    dest: &mut impl Write,
) -> Result<(), CoreError> {
    let Some(encryptor) = encryptor.take() else {
        return Err(CoreError::crypto("media chunk could not be sealed"));
    };
    encryptor
        .encrypt_last_in_place(aad, buf)
        .map_err(|_| CoreError::crypto("media chunk could not be sealed"))?;
    write_all(dest, buf)
}

fn seal_next(
    encryptor: &mut Option<EncryptorBE32<XChaCha20Poly1305>>,
    aad: &[u8],
    buf: &mut Vec<u8>,
    dest: &mut impl Write,
) -> Result<(), CoreError> {
    let Some(encryptor) = encryptor.as_mut() else {
        return Err(CoreError::crypto("media chunk could not be sealed"));
    };
    encryptor
        .encrypt_next_in_place(aad, buf)
        .map_err(|_| CoreError::crypto("media chunk could not be sealed"))?;
    write_all(dest, buf)
}

/// A version 2 header.
fn header_bytes(
    key_id: &MediaKeyId,
    content_type: ContentType,
    nonce_base: &[u8; NONCE_BASE_LEN],
    chunk_size: u32,
) -> [u8; ASM1_HEADER_LEN] {
    let mut out = [0u8; ASM1_HEADER_LEN];
    out[..4].copy_from_slice(ASM1_MAGIC);
    out[4] = ASM1_VERSION_2;
    out[5] = content_type.as_byte();
    out[6..22].copy_from_slice(key_id.as_bytes());
    out[22..41].copy_from_slice(nonce_base);
    out[41..45].copy_from_slice(&chunk_size.to_be_bytes());
    out
}

fn aad_bytes(header: &[u8], object_id: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAX_AAD_LEN);
    out.extend_from_slice(header);
    out.extend_from_slice(&object_id.to_be_bytes());
    out
}

fn read_header(src: &mut impl Read) -> Result<AsmHeader, CoreError> {
    // Every version's header is at least the version 1 length, so read that
    // much first; a short file is incomplete, as in Phase 0.
    let mut bytes = [0u8; ASM1_HEADER_LEN];
    read_header_part(src, &mut bytes[..ASM1_HEADER_LEN_V1])?;
    if bytes[..4] != ASM1_MAGIC[..] {
        return Err(CoreError::integrity("media file header is invalid"));
    }
    let len = header_len(bytes[4])?;
    read_header_part(src, &mut bytes[ASM1_HEADER_LEN_V1..len])?;
    parse_header(&bytes[..len])
}

fn read_header_part(src: &mut impl Read, buf: &mut [u8]) -> Result<(), CoreError> {
    match src.read_exact(buf) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => {
            Err(CoreError::integrity("media file header is incomplete"))
        }
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

fn open_encryptor(
    raw: &[u8; 32],
    nonce_base: &[u8; NONCE_BASE_LEN],
) -> EncryptorBE32<XChaCha20Poly1305> {
    let mut cipher_key = GenericArray::<u8, U32>::default();
    cipher_key.copy_from_slice(raw);
    let nonce = nonce_array(nonce_base);
    let encryptor = EncryptorBE32::<XChaCha20Poly1305>::new(&cipher_key, &nonce);
    cipher_key.as_mut_slice().zeroize();
    encryptor
}

fn open_decryptor(
    raw: &[u8; 32],
    nonce_base: &[u8; NONCE_BASE_LEN],
) -> DecryptorBE32<XChaCha20Poly1305> {
    let mut cipher_key = GenericArray::<u8, U32>::default();
    cipher_key.copy_from_slice(raw);
    let nonce = nonce_array(nonce_base);
    let decryptor = DecryptorBE32::<XChaCha20Poly1305>::new(&cipher_key, &nonce);
    cipher_key.as_mut_slice().zeroize();
    decryptor
}

fn nonce_array(bytes: &[u8; NONCE_BASE_LEN]) -> GenericArray<u8, U19> {
    let mut nonce = GenericArray::<u8, U19>::default();
    nonce.copy_from_slice(bytes);
    nonce
}

fn write_all(dest: &mut impl Write, bytes: &[u8]) -> Result<(), CoreError> {
    dest.write_all(bytes).map_err(|err| CoreError::from_io(&err))
}

/// Reads until `buf` reaches `target` bytes.
///
/// Returns `true` when the reader hit end of file first.
fn read_until(reader: &mut impl Read, buf: &mut Vec<u8>, target: usize) -> Result<bool, CoreError> {
    while buf.len() < target {
        let mut tmp = [0u8; 8192];
        let max = target.saturating_sub(buf.len()).min(tmp.len());
        if max == 0 {
            break;
        }
        match reader.read(&mut tmp[..max]) {
            Ok(0) => {
                tmp.zeroize();
                return Ok(true);
            }
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                tmp.zeroize();
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(CoreError::from_io(&err)),
        }
    }
    Ok(false)
}

fn read_one(reader: &mut impl Read, byte: &mut [u8; 1]) -> Result<usize, CoreError> {
    loop {
        match reader.read(byte) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(CoreError::from_io(&err)),
        }
    }
}

fn integrity_io(message: &'static str) -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, CoreError::integrity(message))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::io::{Cursor, Read};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use aftersight_core::{AudioChunkId, ErrorKind, FrameId};
    use aftersight_fs::secure_open_read;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    use tempfile::tempdir;

    use super::*;

    fn key() -> SegmentKey {
        SegmentKey::new([0x11; 32])
    }

    fn key_id() -> MediaKeyId {
        MediaKeyId::new([0x22; 16])
    }

    fn frame() -> FrameId {
        FrameId::from_raw(7)
    }

    fn plaintext(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(31)) as u8).collect()
    }

    fn seal_bytes(bytes: &[u8]) -> Vec<u8> {
        seal_object(bytes, MediaObject::Frame(frame()))
    }

    fn seal_object(bytes: &[u8], object: MediaObject) -> Vec<u8> {
        let mut out = Vec::new();
        let raw = key().with_key(|bytes| Zeroizing::new(*bytes));
        seal(&raw, &key_id(), object.content_type(), object.raw_id(), Cursor::new(bytes), &mut out)
            .unwrap();
        out
    }

    fn open_object(bytes: &[u8], object: MediaObject) -> Result<Vec<u8>, CoreError> {
        let mut reader = decrypt_media_stream(&key(), object, Cursor::new(bytes))?;
        let mut out = Vec::new();
        match reader.read_to_end(&mut out) {
            Ok(_) => Ok(out),
            Err(_) => {
                out.zeroize();
                Err(CoreError::integrity("media file could not be opened"))
            }
        }
    }

    fn fixture(name: &str) -> Vec<u8> {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
        std::fs::read(path).unwrap()
    }

    fn open_bytes(bytes: &[u8], frame_id: FrameId) -> Result<Vec<u8>, CoreError> {
        let mut reader = decrypt_stream(&key(), frame_id, Cursor::new(bytes))?;
        let mut out = Vec::new();
        match reader.read_to_end(&mut out) {
            Ok(_) => Ok(out),
            Err(err) => {
                out.zeroize();
                let message = err
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<CoreError>())
                    .map(CoreError::message)
                    .unwrap_or("media file could not be opened");
                Err(CoreError::integrity(message))
            }
        }
    }

    #[test]
    fn round_trip_covers_empty_and_chunk_boundaries() {
        let chunk = ASM1_CHUNK_SIZE as usize;
        let sizes = [0, 1, chunk - 1, chunk, chunk + 1, 5 * 1024 * 1024];
        for size in sizes {
            let plain = plaintext(size);
            let opened = open_bytes(&seal_bytes(&plain), frame()).unwrap();
            assert_eq!(opened, plain, "size {size}");
        }
    }

    #[test]
    fn encrypt_to_file_is_private_and_round_trips() {
        let dir = tempdir().unwrap();
        let dest = dir.path().join("frame.asm");
        let plain = plaintext(1000);
        encrypt_to_file(&key(), &key_id(), frame(), Cursor::new(plain.clone()), &dest).unwrap();
        #[cfg(unix)]
        assert_eq!(std::fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
        let file = secure_open_read(&dest).unwrap();
        let mut reader = decrypt_stream(&key(), frame(), file).unwrap();
        let mut opened = Vec::new();
        reader.read_to_end(&mut opened).unwrap();
        assert_eq!(opened, plain);
        assert!(!std::fs::read(&dest).unwrap().windows(plain.len()).any(|window| window == plain));
    }

    #[test]
    fn tamper_truncation_reorder_and_duplicate_fail() {
        let chunk = ASM1_CHUNK_SIZE as usize;
        let sealed = seal_bytes(&plaintext(chunk + 8));
        let first_end = ASM1_HEADER_LEN + chunk + TAG_LEN;
        assert!(first_end < sealed.len());

        let mut cases = Vec::new();
        let mut header_bit = sealed.clone();
        header_bit[0] ^= 0x01;
        cases.push(header_bit);

        let mut chunk_bit = sealed.clone();
        chunk_bit[ASM1_HEADER_LEN + 3] ^= 0x01;
        cases.push(chunk_bit);

        let mut second_bit = sealed.clone();
        second_bit[first_end + 3] ^= 0x01;
        cases.push(second_bit);

        let mut tag_bit = sealed.clone();
        let last = tag_bit.len() - 1;
        tag_bit[last] ^= 0x01;
        cases.push(tag_bit);

        cases.push(sealed[..sealed.len() - 1].to_vec());
        cases.push(sealed[..first_end].to_vec());

        let mut swapped = sealed[..ASM1_HEADER_LEN].to_vec();
        swapped.extend_from_slice(&sealed[first_end..]);
        swapped.extend_from_slice(&sealed[ASM1_HEADER_LEN..first_end]);
        cases.push(swapped);

        let mut duplicated = sealed.clone();
        duplicated.extend_from_slice(&sealed[ASM1_HEADER_LEN..first_end]);
        cases.push(duplicated);

        for case in cases {
            let err = open_bytes(&case, frame()).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Integrity, "{}", err.message());
        }
    }

    #[test]
    fn wrong_frame_id_fails() {
        let sealed = seal_bytes(b"frame");
        let err = open_bytes(&sealed, FrameId::from_raw(8)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Integrity);
    }

    #[test]
    fn strict_header_rejects_version_size_and_length() {
        for version in [0_u8, 3, 255] {
            let mut sealed = seal_bytes(b"frame");
            sealed[4] = version;
            assert_eq!(
                open_bytes(&sealed, frame()).unwrap_err().message(),
                "media file version is not supported"
            );
        }

        let mut sealed = seal_bytes(b"frame");
        sealed[41..45].copy_from_slice(&(ASM1_MAX_CHUNK_SIZE + 1).to_be_bytes());
        assert_eq!(
            open_bytes(&sealed, frame()).unwrap_err().message(),
            "media file chunk size is not allowed"
        );

        let mut zero = seal_bytes(b"frame");
        zero[41..45].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(
            open_bytes(&zero, frame()).unwrap_err().message(),
            "media file chunk size is not allowed"
        );

        let Err(short) = parse_header(&[0u8; 10]) else {
            panic!("short header was accepted");
        };
        assert_eq!(short.message(), "media file header is incomplete");
        let Err(truncated) = decrypt_stream(&key(), frame(), Cursor::new([0u8; 8])) else {
            panic!("truncated header was accepted");
        };
        assert_eq!(truncated.message(), "media file header is incomplete");
    }

    #[test]
    fn nonce_bases_and_ciphertexts_do_not_repeat() {
        let mut nonces = HashSet::new();
        let mut bodies = HashSet::new();
        for _ in 0..10_000 {
            let sealed = seal_bytes(b"same");
            let header = parse_header(&sealed[..ASM1_HEADER_LEN]).unwrap();
            assert!(nonces.insert(*header.nonce_base()));
            assert!(bodies.insert(sealed));
        }
        assert_eq!(nonces.len(), 10_000);
    }

    #[test]
    fn writer_emits_version_2_with_the_content_type() {
        let frame_file = seal_bytes(b"jpeg");
        let header = parse_header(&frame_file[..ASM1_HEADER_LEN]).unwrap();
        assert_eq!(header.version(), ASM1_VERSION_2);
        assert_eq!(header.content_type(), ContentType::Jpeg);
        assert_eq!(frame_file[5], 0);
        assert_eq!(header.as_bytes().len(), ASM1_HEADER_LEN);

        let audio = MediaObject::AudioChunk(AudioChunkId::from_raw(7));
        let audio_file = seal_object(b"OggS", audio);
        let header = parse_header(&audio_file[..ASM1_HEADER_LEN]).unwrap();
        assert_eq!(header.content_type(), ContentType::Opus);
        assert_eq!(audio_file[5], 1);
    }

    #[test]
    fn version_1_fixture_from_phase_0_still_decrypts() {
        let sealed = fixture("asm1-v1-frame7.asm");
        let plain = fixture("asm1-v1-frame7.plain");
        assert_eq!(sealed[4], ASM1_VERSION_1);
        let header = parse_header(&sealed[..ASM1_HEADER_LEN_V1]).unwrap();
        assert_eq!(header.version(), ASM1_VERSION_1);
        assert_eq!(header.content_type(), ContentType::Jpeg);
        assert_eq!(header.key_id().as_bytes(), key_id().as_bytes());
        assert_eq!(open_bytes(&sealed, frame()).unwrap(), plain);
        // A version 1 file is JPEG only: it never opens as audio.
        let as_audio = MediaObject::AudioChunk(AudioChunkId::from_raw(7));
        assert_eq!(open_object(&sealed, as_audio).unwrap_err().kind(), ErrorKind::Integrity);
        // Tampering with the version 1 file still fails closed.
        let mut flipped = sealed.clone();
        flipped[ASM1_HEADER_LEN_V1 + 10] ^= 0x01;
        assert_eq!(open_bytes(&flipped, frame()).unwrap_err().kind(), ErrorKind::Integrity);
        assert_eq!(
            open_bytes(&sealed, FrameId::from_raw(8)).unwrap_err().kind(),
            ErrorKind::Integrity
        );
    }

    #[test]
    fn opus_and_jpeg_round_trip_across_chunk_sizes() {
        let chunk = ASM1_CHUNK_SIZE as usize;
        for size in [0, 1, chunk - 1, chunk, chunk + 1, 3 * chunk + 5] {
            let plain = plaintext(size);
            let audio = MediaObject::AudioChunk(AudioChunkId::from_raw(41));
            assert_eq!(open_object(&seal_object(&plain, audio), audio).unwrap(), plain, "{size}");
            let jpeg = MediaObject::Frame(frame());
            assert_eq!(open_object(&seal_object(&plain, jpeg), jpeg).unwrap(), plain, "{size}");
        }
    }

    #[test]
    fn changing_the_content_type_byte_fails_integrity() {
        let audio = MediaObject::AudioChunk(AudioChunkId::from_raw(7));
        let mut sealed = seal_object(b"OggS audio", audio);
        // Relabel Opus as JPEG and open it as frame 7: the header parses, the
        // content type matches the caller, and the tag still fails.
        sealed[5] = ContentType::Jpeg.as_byte();
        let err = open_bytes(&sealed, frame()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Integrity);

        let mut sealed = seal_bytes(b"jpeg");
        sealed[5] = ContentType::Opus.as_byte();
        let as_audio = MediaObject::AudioChunk(AudioChunkId::from_raw(7));
        assert_eq!(open_object(&sealed, as_audio).unwrap_err().kind(), ErrorKind::Integrity);

        let mut unknown = seal_bytes(b"jpeg");
        unknown[5] = 9;
        assert_eq!(
            open_bytes(&unknown, frame()).unwrap_err().message(),
            "media file content type is not supported"
        );
    }

    #[test]
    fn a_file_of_the_other_kind_is_refused_before_decrypting() {
        let audio = MediaObject::AudioChunk(AudioChunkId::from_raw(7));
        let sealed = seal_object(b"OggS", audio);
        assert_eq!(
            decrypt_stream(&key(), frame(), Cursor::new(&sealed[..])).err().map(|e| e.message()),
            Some("media file content type does not match")
        );
        // Same raw id, different kind: the content type is part of the binding.
        let frame_file = seal_bytes(b"jpeg");
        assert!(decrypt_media_stream(&key(), audio, Cursor::new(&frame_file[..])).is_err());
    }

    #[test]
    fn version_1_and_2_header_lengths_are_enforced() {
        let v2 = seal_bytes(b"x");
        assert!(parse_header(&v2[..ASM1_HEADER_LEN_V1]).is_err());
        let v1 = fixture("asm1-v1-frame7.asm");
        assert!(parse_header(&v1[..ASM1_HEADER_LEN]).is_err());
        assert!(parse_header(&v1[..4]).is_err());
    }

    #[test]
    fn garbage_inputs_do_not_panic() {
        let mut rng = StdRng::seed_from_u64(9);
        let mut bytes = [0u8; 128];
        for _ in 0..200 {
            let len = rng.random_range(0..bytes.len());
            rng.fill(&mut bytes[..len]);
            let _ = open_bytes(&bytes[..len], frame());
        }
    }

    fn lens_sealed(lens: i64, bytes: &[u8]) -> Vec<u8> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lens.asm");
        let key = LensKey::from_bytes([0x33; 32]);
        encrypt_lens_component_to_file(&key, &key_id(), LensId::from_raw(lens), bytes, &path)
            .unwrap();
        std::fs::read(&path).unwrap()
    }

    fn lens_open(key: [u8; 32], lens: i64, file: &[u8]) -> Result<Vec<u8>, CoreError> {
        let key = LensKey::from_bytes(key);
        let mut reader = decrypt_lens_component_stream(&key, LensId::from_raw(lens), file)?;
        let mut out = Vec::new();
        reader.read_to_end(&mut out).map_err(|err| CoreError::from_io(&err))?;
        Ok(out)
    }

    #[test]
    fn a_lens_component_round_trips_only_with_its_key_and_lens_id() {
        let bytes = plaintext(200_000);
        let file = lens_sealed(5, &bytes);
        assert_eq!(file[5], ContentType::LensComponent.as_byte());
        assert_eq!(lens_open([0x33; 32], 5, &file).unwrap(), bytes);
        assert!(lens_open([0x34; 32], 5, &file).is_err(), "another lens's key");
        assert!(lens_open([0x33; 32], 6, &file).is_err(), "another lens id");
        let mut edited = file.clone();
        let last = edited.len() - 1;
        edited[last] ^= 1;
        assert!(lens_open([0x33; 32], 5, &edited).is_err(), "an edited byte");
    }

    #[test]
    fn lens_components_and_media_never_open_as_each_other() {
        let lens_file = lens_sealed(7, b"compiled");
        assert!(decrypt_media_stream(&key(), MediaObject::Frame(frame()), lens_file.as_slice())
            .is_err());
        let frame_file = seal_bytes(b"jpeg");
        assert!(lens_open([0x11; 32], 7, &frame_file).is_err());
    }

    #[test]
    fn lens_packages_and_compiled_components_never_open_as_each_other() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pkg.asm");
        let key = LensKey::from_bytes([0x33; 32]);
        let lens = LensId::from_raw(7);
        encrypt_lens_package_to_file(&key, &key_id(), lens, &b"package"[..], &path).unwrap();
        let package = std::fs::read(&path).unwrap();
        assert_eq!(package[5], ContentType::LensPackage.as_byte());
        let open = |lens: i64, file: &[u8]| -> Result<Vec<u8>, CoreError> {
            let mut reader = decrypt_lens_package_stream(&key, LensId::from_raw(lens), file)?;
            let mut out = Vec::new();
            reader.read_to_end(&mut out).map_err(|err| CoreError::from_io(&err))?;
            Ok(out)
        };
        assert_eq!(open(7, &package).unwrap(), b"package");
        assert!(lens_open([0x33; 32], 7, &package).is_err(), "package opened as component");
        assert!(open(7, &lens_sealed(7, b"compiled")).is_err(), "component opened as package");
        assert!(open(8, &package).is_err(), "another lens id");
    }
}
