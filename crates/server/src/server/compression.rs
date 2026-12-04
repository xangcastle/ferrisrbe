//! zstd on the wire for the CAS: the `compressed-blobs` ByteStream resources
//! and the `compressor` fields of the batch RPCs.
//!
//! Blobs are stored and addressed uncompressed. A read compresses on the way
//! out and a write decompresses on the way in, so the digest of the
//! decompressed data is checked as for any upload and every client shares one
//! copy whatever it asked for. The client chooses per call: Bazel asks for
//! `compressed-blobs` only under `--remote_cache_compression`.

use std::io::{self, Write};

use bytes::Bytes;
use zstd::stream::raw::{InBuffer, Operation, OutBuffer};

/// `Compressor.Value.IDENTITY`.
pub const IDENTITY: i32 = 0;

/// `Compressor.Value.ZSTD`.
pub const ZSTD: i32 = 1;

/// Level of the server's own compression, on reads. Level 1 compresses
/// several times faster than the default 3 for a slightly larger stream,
/// and every byte a build downloads passes through it.
const LEVEL: i32 = 1;

/// How a blob travels on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compressor {
    Identity,
    Zstd,
}

impl Compressor {
    /// The compressor of a `Compressor.Value`, or `None` for one not served.
    pub fn from_proto(value: i32) -> Option<Self> {
        match value {
            IDENTITY => Some(Self::Identity),
            ZSTD => Some(Self::Zstd),
            _ => None,
        }
    }

    /// The compressor a `compressed-blobs/<name>/...` resource names: the
    /// lowercase `Compressor.Value`.
    fn from_resource(name: &str) -> Option<Self> {
        (name == "zstd").then_some(Self::Zstd)
    }
}

/// What a ByteStream resource name addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub compressor: Compressor,
    pub hash: String,
    pub size: i64,
}

/// Parses `[<instance>/][uploads/<uuid>/]blobs/<hash>/<size>[/<metadata>]`
/// and its `compressed-blobs/<compressor>/<hash>/<size>` form. REAPI keeps
/// `blobs` and `compressed-blobs` out of instance names, so the first such
/// segment starts the address. `None` for anything else, including a
/// compressor not served.
pub fn parse_resource(name: &str) -> Option<Resource> {
    let segments: Vec<&str> = name.split('/').collect();
    let start = segments
        .iter()
        .position(|s| *s == "blobs" || *s == "compressed-blobs")?;
    let (compressor, rest) = if segments[start] == "blobs" {
        (Compressor::Identity, &segments[start + 1..])
    } else {
        let compressor = Compressor::from_resource(segments.get(start + 1)?)?;
        (compressor, &segments[start + 2..])
    };
    let [hash, size, ..] = rest else {
        return None;
    };
    Some(Resource {
        compressor,
        hash: (*hash).to_string(),
        size: size.parse().ok()?,
    })
}

/// zstd of a whole blob, for a batch response.
pub fn compress(data: &[u8]) -> io::Result<Vec<u8>> {
    zstd::bulk::compress(data, LEVEL)
}

/// The blob a batch request sent compressed, refused when it decompresses
/// to more than `size` bytes, the size its digest declares.
pub fn decompress(data: &[u8], size: u64) -> io::Result<Vec<u8>> {
    let mut decoder = StreamDecoder::new(size)?;
    let mut blob = Vec::new();
    for piece in decoder.feed(data) {
        blob.extend_from_slice(&piece?);
    }
    Ok(blob)
}

/// Compresses a blob chunk by chunk as it streams out of the CAS.
pub struct StreamEncoder(zstd::stream::write::Encoder<'static, Vec<u8>>);

impl StreamEncoder {
    pub fn new() -> io::Result<Self> {
        Ok(Self(zstd::stream::write::Encoder::new(Vec::new(), LEVEL)?))
    }

    /// Feeds `data` and returns the compressed bytes ready so far, which may
    /// be none: zstd emits a block once it has enough input.
    pub fn push(&mut self, data: &[u8]) -> io::Result<Bytes> {
        self.0.write_all(data)?;
        Ok(Bytes::from(std::mem::take(self.0.get_mut())))
    }

    /// Ends the frame and returns the bytes still held.
    pub fn finish(self) -> io::Result<Bytes> {
        Ok(Bytes::from(self.0.finish()?))
    }
}

/// Bytes of decompressed output per piece. zstd encodes a run of one byte
/// in a few bytes per 128 KiB block, so output is produced in bounded pieces
/// and checked against the declared size as it grows, never a whole message
/// at once.
const PIECE: usize = 128 * 1024;

/// Decompresses an upload chunk by chunk as it streams into the CAS, and
/// fails once it has produced more than the size the digest declares.
pub struct StreamDecoder {
    zstd: zstd::stream::raw::Decoder<'static>,
    limit: u64,
    produced: u64,
}

impl StreamDecoder {
    pub fn new(limit: u64) -> io::Result<Self> {
        Ok(Self {
            zstd: zstd::stream::raw::Decoder::new()?,
            limit,
            produced: 0,
        })
    }

    /// The decompressed pieces of compressed `data`, in order. A truncated
    /// stream is caught by the digest check of the decompressed blob.
    pub fn feed<'a>(&'a mut self, data: &'a [u8]) -> Pieces<'a> {
        Pieces {
            decoder: self,
            input: InBuffer::around(data),
            full: false,
        }
    }
}

/// Iterator of [`StreamDecoder::feed`].
pub struct Pieces<'a> {
    decoder: &'a mut StreamDecoder,
    input: InBuffer<'a>,
    full: bool,
}

impl Iterator for Pieces<'_> {
    type Item = io::Result<Bytes>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.full || self.input.pos() < self.input.src.len() {
            let mut piece = vec![0u8; PIECE];
            let mut output = OutBuffer::around(piece.as_mut_slice());
            if let Err(e) = self.decoder.zstd.run(&mut self.input, &mut output) {
                self.input.set_pos(self.input.src.len());
                self.full = false;
                return Some(Err(e));
            }
            let produced = output.pos();
            self.full = produced == PIECE;
            self.decoder.produced += produced as u64;
            if self.decoder.produced > self.decoder.limit {
                self.input.set_pos(self.input.src.len());
                self.full = false;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "decompresses to more than the {} bytes of its digest",
                        self.decoder.limit
                    ),
                )));
            }
            if produced > 0 {
                piece.truncate(produced);
                return Some(Ok(Bytes::from(piece)));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource(compressor: Compressor, hash: &str, size: i64) -> Option<Resource> {
        Some(Resource {
            compressor,
            hash: hash.to_string(),
            size,
        })
    }

    #[test]
    fn resource_names_of_reads_and_writes_in_both_forms() {
        use Compressor::*;
        assert_eq!(
            parse_resource("blobs/abc/100"),
            resource(Identity, "abc", 100)
        );
        assert_eq!(
            parse_resource("main/uploads/u-1/blobs/def/200/meta"),
            resource(Identity, "def", 200)
        );
        assert_eq!(
            parse_resource("compressed-blobs/zstd/abc/100"),
            resource(Zstd, "abc", 100)
        );
        assert_eq!(
            parse_resource("main/uploads/u-1/compressed-blobs/zstd/def/200"),
            resource(Zstd, "def", 200)
        );
        assert_eq!(parse_resource("compressed-blobs/deflate/abc/100"), None);
        assert_eq!(parse_resource("compressed-blobs/zstd/abc"), None);
        assert_eq!(parse_resource("blobs/abc"), None);
        assert_eq!(parse_resource("blobs/abc/big"), None);
        assert_eq!(parse_resource("invalid"), None);
    }

    #[test]
    fn a_streamed_frame_decompresses_to_the_input() {
        let input: Vec<u8> = (0..300_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let mut encoder = StreamEncoder::new().unwrap();
        let mut wire = Vec::new();
        for chunk in input.chunks(7_000) {
            wire.extend_from_slice(&encoder.push(chunk).unwrap());
        }
        wire.extend_from_slice(&encoder.finish().unwrap());
        assert!(wire.len() < input.len() / 10);

        let mut decoder = StreamDecoder::new(input.len() as u64).unwrap();
        let mut output = Vec::new();
        for chunk in wire.chunks(1_000) {
            for piece in decoder.feed(chunk) {
                output.extend_from_slice(&piece.unwrap());
            }
        }
        assert_eq!(output, input);
    }

    #[test]
    fn a_stream_stops_in_bounded_pieces_once_past_its_declared_size() {
        let zeros = vec![0u8; 64 << 20];
        let packed = compress(&zeros).unwrap();
        assert!(packed.len() < 64 << 10);
        let mut decoder = StreamDecoder::new(1 << 20).unwrap();
        let mut produced = 0;
        let mut pieces = decoder.feed(&packed);
        let error = loop {
            match pieces.next().unwrap() {
                Ok(piece) => {
                    assert!(piece.len() <= PIECE);
                    produced += piece.len();
                }
                Err(e) => break e,
            }
        };
        assert!(produced <= 1 << 20);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(pieces.next().is_none());
    }

    #[test]
    fn a_batch_blob_larger_than_its_digest_is_refused() {
        let data = vec![7u8; 4096];
        let packed = compress(&data).unwrap();
        assert_eq!(decompress(&packed, 4096).unwrap(), data);
        assert!(decompress(&packed, 4095).is_err());
    }
}
