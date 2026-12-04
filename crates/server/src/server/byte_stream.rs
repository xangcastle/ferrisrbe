//! Google `ByteStream` service over the CAS, for blobs too large for the
//! batch RPCs.
//!
//! Resource names follow REAPI: `blobs/<hash>/<size>` for reads and
//! `uploads/<uuid>/blobs/<hash>/<size>` for writes, and their
//! `compressed-blobs/zstd/<hash>/<size>` forms, which move the blob as zstd
//! ([`super::compression`]). Offsets and sizes in a resource name are
//! always those of the uncompressed blob.

use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use tracing::{debug, info, warn};

use rbe_proto::google::bytestream::{
    byte_stream_server::{ByteStream, ByteStreamServer},
    QueryWriteStatusRequest, QueryWriteStatusResponse, ReadRequest, ReadResponse, WriteRequest,
    WriteResponse,
};

use super::compression::{parse_resource, Compressor, Resource, StreamDecoder, StreamEncoder};
use bytes::Bytes;
use futures::StreamExt;
use rbe_core::types::DigestInfo;
use rbe_metrics::Metrics;
use rbe_storage::cas::{CasBackend, CasError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `ByteStream` over the same [`CasBackend`] as the CAS service.
///
/// Uploads stream from the gRPC request into the backend through a bounded
/// channel and are never buffered whole in memory, so blob size is limited by
/// disk, not RAM. Downloads stream chunk by chunk in the same way.
pub struct ByteStreamService {
    backend: Arc<dyn CasBackend>,
    metrics: Arc<Metrics>,
}

/// Upload chunks buffered between the gRPC stream and the backend writer.
/// A full buffer applies backpressure to the client.
const UPLOAD_CHANNEL_DEPTH: usize = 64;

/// Download chunks buffered between the backend reader and the client.
const READ_CHANNEL_DEPTH: usize = 10;

/// A stream open longer than this is logged at `warn`, which production keeps
/// for this module, with its resource name.
const SLOW_STREAM: Duration = Duration::from_secs(60);

/// An upload is aborted once it exceeds its declared size by this factor, so
/// a client cannot stream unbounded data into a temp file.
const MAX_UPLOAD_OVERRUN_FACTOR: i64 = 2;

/// Default gRPC message limit in both directions, overridable with
/// `FERRIS_MAX_GRPC_MSG_SIZE` (bytes).
const DEFAULT_MAX_GRPC_MSG_SIZE: usize = 100 * 1024 * 1024;

/// Compressed bytes an upload may send beyond its uncompressed size: zstd
/// frames a tiny or incompressible blob in a few more bytes than it holds.
const COMPRESSED_UPLOAD_SLACK: i64 = 4096;

/// The compressor and digest a resource name addresses, or
/// `INVALID_ARGUMENT`.
fn resource_digest(resource: &str) -> Result<(Compressor, DigestInfo), Status> {
    let Resource {
        compressor,
        hash,
        size,
    } = parse_resource(resource)
        .ok_or_else(|| Status::invalid_argument("Invalid resource name"))?;
    let digest = DigestInfo::new(&hash, size)
        .map_err(|e| Status::invalid_argument(format!("Invalid digest: {}", e)))?;
    Ok((compressor, digest))
}

/// The upload aborts once the client has sent more than this, so it cannot
/// stream unbounded data into a temp file.
fn max_upload_bytes(compressor: Compressor, size: i64) -> i64 {
    let overrun = size.saturating_mul(MAX_UPLOAD_OVERRUN_FACTOR);
    match compressor {
        Compressor::Identity => overrun,
        Compressor::Zstd => overrun.saturating_add(COMPRESSED_UPLOAD_SLACK),
    }
}

fn compression_error(e: std::io::Error) -> Status {
    Status::invalid_argument(format!("zstd: {e}"))
}

impl ByteStreamService {
    pub fn new(backend: Arc<dyn CasBackend>, metrics: Arc<Metrics>) -> Self {
        Self { backend, metrics }
    }

    /// The tonic server for this service, with message limits of
    /// [`DEFAULT_MAX_GRPC_MSG_SIZE`] unless `FERRIS_MAX_GRPC_MSG_SIZE` is set.
    pub fn into_service(self) -> ByteStreamServer<Self> {
        let max_msg_size =
            rbe_core::env::parsed_or("FERRIS_MAX_GRPC_MSG_SIZE", DEFAULT_MAX_GRPC_MSG_SIZE);
        ByteStreamServer::new(self)
            .max_decoding_message_size(max_msg_size)
            .max_encoding_message_size(max_msg_size)
    }

    /// The gRPC status for a CAS failure: missing blobs are `NOT_FOUND`,
    /// digest problems `INVALID_ARGUMENT`, everything else `INTERNAL`.
    fn to_status(err: CasError) -> Status {
        match err {
            CasError::NotFound(_) | CasError::MissingBlob(_) => Status::not_found(err.to_string()),
            CasError::Io(e) => Status::internal(format!("IO error: {}", e)),
            CasError::DigestMismatch { expected, actual } => Status::invalid_argument(format!(
                "Digest mismatch: expected {}, got {}",
                expected, actual
            )),
            CasError::InvalidDigest(msg) => Status::invalid_argument(msg),
            _ => Status::internal(err.to_string()),
        }
    }
}

#[tonic::async_trait]
impl ByteStream for ByteStreamService {
    type ReadStream = ReceiverStream<Result<ReadResponse, Status>>;

    async fn read(
        &self,
        request: Request<ReadRequest>,
    ) -> Result<Response<ReceiverStream<Result<ReadResponse, Status>>>, Status> {
        let start = Instant::now();
        let method = "Read";

        let result: Result<Response<Self::ReadStream>, Status> = async move {
            let req = request.into_inner();
            info!(
                "ByteStream::Read resource={} offset={} limit={}",
                req.resource_name, req.read_offset, req.read_limit
            );

            let (compressor, digest_info) = resource_digest(&req.resource_name)?;
            let (offset, limit) =
                read_window(req.read_offset, req.read_limit, digest_info.size).map_err(|e| *e)?;
            let mut encoder = match compressor {
                Compressor::Identity => None,
                Compressor::Zstd => {
                    Some(StreamEncoder::new().map_err(|e| Status::internal(format!("zstd: {e}")))?)
                }
            };
            let backend = self.backend.clone();
            let metrics = self.metrics.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(READ_CHANNEL_DEPTH);
            let open = self.metrics.open_byte_stream(method);

            tokio::spawn(async move {
                let _open = open;
                let send = |data: Bytes| {
                    let tx = tx.clone();
                    async move {
                        data.is_empty()
                            || tx
                                .send(Ok(ReadResponse {
                                    data: data.to_vec(),
                                }))
                                .await
                                .is_ok()
                    }
                };
                let (mut raw, mut wire) = (0u64, 0u64);
                match backend.read_stream(&digest_info, offset, limit).await {
                    Ok(Some(mut stream)) => loop {
                        let chunk_result = tokio::select! {
                            next = stream.next() => next,
                            _ = tx.closed() => {
                                debug!("Client disconnected while the backend was reading");
                                break;
                            }
                        };
                        let Some(chunk_result) = chunk_result else {
                            let Some(encoder) = encoder.take() else {
                                break;
                            };
                            match encoder.finish() {
                                Ok(tail) => {
                                    wire += tail.len() as u64;
                                    send(tail).await;
                                }
                                Err(e) => {
                                    let _ =
                                        tx.send(Err(Status::internal(format!("zstd: {e}")))).await;
                                }
                            }
                            break;
                        };
                        let data = match (chunk_result, encoder.as_mut()) {
                            (Ok(data), None) => data,
                            (Ok(data), Some(encoder)) => {
                                raw += data.len() as u64;
                                match encoder.push(&data) {
                                    Ok(packed) => packed,
                                    Err(e) => {
                                        let _ = tx
                                            .send(Err(Status::internal(format!("zstd: {e}"))))
                                            .await;
                                        break;
                                    }
                                }
                            }
                            (Err(e), _) => {
                                let _ = tx.send(Err(Self::to_status(e))).await;
                                break;
                            }
                        };
                        wire += data.len() as u64;
                        if !send(data).await {
                            debug!("Client disconnected during read");
                            break;
                        }
                    },
                    Ok(None) => {
                        let _ = tx.send(Err(Status::not_found("Blob not found"))).await;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(Self::to_status(e))).await;
                    }
                }

                if compressor == Compressor::Zstd {
                    metrics.record_zstd_transfer("read", raw, wire);
                }
                let elapsed = start.elapsed();
                if elapsed > SLOW_STREAM {
                    warn!(
                        "ByteStream::Read slow resource={} elapsed_ms={}",
                        req.resource_name,
                        elapsed.as_millis()
                    );
                } else {
                    info!(
                        "ByteStream::Read completed resource={} elapsed_ms={}",
                        req.resource_name,
                        elapsed.as_millis()
                    );
                }
            });

            Ok(Response::new(ReceiverStream::new(rx)))
        }
        .await;

        let status_label = if result.is_ok() { "ok" } else { "error" };
        self.metrics
            .record_grpc_request("byte_stream", method, start.elapsed(), status_label);
        result
    }

    async fn write(
        &self,
        request: Request<Streaming<WriteRequest>>,
    ) -> Result<Response<WriteResponse>, Status> {
        let start = Instant::now();
        let method = "Write";

        let _open = self.metrics.open_byte_stream(method);
        let result: Result<Response<WriteResponse>, Status> = async move {
            let mut stream = request.into_inner();

            let first_chunk = match stream.message().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => return Err(Status::invalid_argument("Empty stream")),
                Err(e) => return Err(Status::internal(format!("Stream error: {}", e))),
            };

            let WriteRequest {
                resource_name,
                write_offset,
                finish_write,
                data,
            } = first_chunk;
            if resource_name.is_empty() {
                return Err(Status::invalid_argument("Missing resource_name"));
            }

            let (compressor, digest_info) = resource_digest(&resource_name)?;
            let expected_size = digest_info.size;

            if write_offset != 0 {
                let stored = self
                    .backend
                    .contains(&digest_info)
                    .await
                    .map_err(Self::to_status)?;
                if stored && compressor == Compressor::Zstd {
                    return Ok(Response::new(WriteResponse { committed_size: -1 }));
                }
                if stored && write_offset == expected_size {
                    return Ok(Response::new(WriteResponse {
                        committed_size: expected_size,
                    }));
                }
                return Err(Status::invalid_argument(format!(
                    "write_offset {write_offset} is not the committed size of {resource_name}: \
                     QueryWriteStatus reports 0 until the blob is complete"
                )));
            }

            info!(
                "ByteStream::Write started resource={} size={}",
                resource_name, expected_size
            );

            let (data_tx, data_rx) =
                tokio::sync::mpsc::channel::<Result<Bytes, CasError>>(UPLOAD_CHANNEL_DEPTH);
            let data_stream = tokio_stream::wrappers::ReceiverStream::new(data_rx);

            let backend = self.backend.clone();
            let write_task = tokio::spawn(async move {
                backend
                    .write_stream(&digest_info, Box::pin(data_stream))
                    .await
            });

            let mut decoder = match compressor {
                Compressor::Identity => None,
                Compressor::Zstd => Some(
                    StreamDecoder::new(expected_size as u64).map_err(compression_error)?,
                ),
            };
            let max_received = max_upload_bytes(compressor, expected_size);
            let mut total_received: i64 = 0;
            let mut total_decompressed: i64 = 0;
            let mut cut_short = false;
            let mut chunk = Some((data, finish_write));
            while let Some((data, finish_write)) = chunk.take() {
                total_received += data.len() as i64;

                if total_received > max_received {
                    warn!(
                        "Upload size {} exceeds expected size {} by >2x, aborting",
                        total_received, expected_size
                    );
                    return Err(Status::invalid_argument(format!(
                        "Upload size {} exceeds expected {}",
                        total_received, expected_size
                    )));
                }

                let closed = match decoder.as_mut() {
                    None => data_tx.send(Ok(Bytes::from(data))).await.is_err(),
                    Some(decoder) => {
                        let mut closed = false;
                        for piece in decoder.feed(&data) {
                            let piece = piece.map_err(compression_error)?;
                            total_decompressed += piece.len() as i64;
                            if data_tx.send(Ok(piece)).await.is_err() {
                                closed = true;
                                break;
                            }
                        }
                        closed
                    }
                };
                if closed || finish_write {
                    cut_short = closed;
                    break;
                }
                chunk = stream
                    .message()
                    .await?
                    .map(|next| (next.data, next.finish_write));
            }

            drop(data_tx);

            let write_result = write_task
                .await
                .map_err(|e| Status::internal(format!("Write task failed: {}", e)))?;

            match write_result {
                Ok(()) => {
                    let elapsed = start.elapsed();
                    if elapsed > SLOW_STREAM {
                        warn!(
                            "ByteStream::Write slow resource={} bytes_received={} elapsed_ms={}",
                            resource_name,
                            total_received,
                            elapsed.as_millis()
                        );
                    } else {
                        info!(
                            "ByteStream::Write completed resource={} bytes_received={} elapsed_ms={}",
                            resource_name,
                            total_received,
                            elapsed.as_millis()
                        );
                    }
                    let size = self.backend.size_bytes();
                    let entries = self.backend.count_entries().await;
                    self.metrics.record_cas_stats(size, entries);
                    let committed_size = match compressor {
                        Compressor::Identity => expected_size,
                        Compressor::Zstd => {
                            self.metrics.record_zstd_transfer(
                                "write",
                                total_decompressed as u64,
                                total_received as u64,
                            );
                            if cut_short {
                                -1
                            } else {
                                total_received
                            }
                        }
                    };
                    Ok(Response::new(WriteResponse { committed_size }))
                }
                Err(e) => {
                    warn!(
                        "ByteStream::Write failed resource={} error={} elapsed_ms={}",
                        resource_name,
                        e,
                        start.elapsed().as_millis()
                    );
                    Err(Self::to_status(e))
                }
            }
        }
        .await;

        let status_label = if result.is_ok() { "ok" } else { "error" };
        self.metrics
            .record_grpc_request("byte_stream", method, start.elapsed(), status_label);
        result
    }

    async fn query_write_status(
        &self,
        request: Request<QueryWriteStatusRequest>,
    ) -> Result<Response<QueryWriteStatusResponse>, Status> {
        let start = Instant::now();
        let method = "QueryWriteStatus";

        let result: Result<Response<QueryWriteStatusResponse>, Status> = async move {
            let req = request.into_inner();
            let (_, digest_info) = resource_digest(&req.resource_name)?;
            let size = digest_info.size;

            let committed_size = match self.backend.contains(&digest_info).await {
                Ok(true) => size,
                Ok(false) => 0,
                Err(e) => return Err(Self::to_status(e)),
            };

            Ok(Response::new(QueryWriteStatusResponse {
                committed_size,
                complete: committed_size == size,
            }))
        }
        .await;

        let status_label = if result.is_ok() { "ok" } else { "error" };
        self.metrics
            .record_grpc_request("byte_stream", method, start.elapsed(), status_label);
        result
    }
}

/// The offset and optional limit of a read of a `size`-byte blob, rejecting
/// what the ByteStream contract forbids: an offset that is negative or past
/// the end (`OUT_OF_RANGE`) and a negative limit. A zero limit means none.
fn read_window(offset: i64, limit: i64, size: i64) -> Result<(usize, Option<usize>), Box<Status>> {
    if offset < 0 || offset > size {
        return Err(Box::new(Status::out_of_range(format!(
            "read_offset {offset} is outside the {size}-byte blob"
        ))));
    }
    if limit < 0 {
        return Err(Box::new(Status::invalid_argument(format!(
            "read_limit {limit} is negative"
        ))));
    }
    Ok((offset as usize, (limit > 0).then_some(limit as usize)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::sync::Notify;

    /// Streams `first`, then stalls until `release` is notified, like a read
    /// through to an object store whose connection hangs.
    struct StallingCas {
        first: Bytes,
        release: Arc<Notify>,
    }

    #[tonic::async_trait]
    impl CasBackend for StallingCas {
        async fn contains(&self, _: &DigestInfo) -> rbe_storage::cas::CasResult<bool> {
            Ok(true)
        }
        async fn read(&self, _: &DigestInfo) -> rbe_storage::cas::CasResult<Option<Bytes>> {
            unimplemented!()
        }
        async fn read_stream(
            &self,
            _: &DigestInfo,
            _: usize,
            _: Option<usize>,
        ) -> rbe_storage::cas::CasResult<
            Option<futures::stream::BoxStream<'static, rbe_storage::cas::CasResult<Bytes>>>,
        > {
            let release = self.release.clone();
            let rest = futures::stream::once(async move {
                release.notified().await;
                Ok(Bytes::from_static(b"rest"))
            });
            Ok(Some(
                futures::stream::once(futures::future::ready(Ok(self.first.clone())))
                    .chain(rest)
                    .boxed(),
            ))
        }
        async fn write(&self, _: &DigestInfo, _: Bytes) -> rbe_storage::cas::CasResult<()> {
            unimplemented!()
        }
        async fn write_stream(
            &self,
            _: &DigestInfo,
            _: futures::stream::BoxStream<'static, rbe_storage::cas::CasResult<Bytes>>,
        ) -> rbe_storage::cas::CasResult<()> {
            unimplemented!()
        }
        async fn delete(&self, _: &DigestInfo) -> rbe_storage::cas::CasResult<()> {
            unimplemented!()
        }
        async fn local_path(&self, _: &DigestInfo) -> rbe_storage::cas::CasResult<Option<PathBuf>> {
            Ok(None)
        }
    }

    fn open_reads(metrics: &Metrics) -> String {
        metrics
            .gather()
            .lines()
            .find(|l| l.starts_with("rbe_byte_stream_open_streams{method=\"Read\"}"))
            .and_then(|l| l.split_whitespace().last())
            .unwrap()
            .to_string()
    }

    async fn stalled_read(
        metrics: &Arc<Metrics>,
        release: &Arc<Notify>,
    ) -> ReceiverStream<Result<ReadResponse, Status>> {
        let backend = Arc::new(StallingCas {
            first: Bytes::from_static(b"first"),
            release: release.clone(),
        });
        let service = ByteStreamService::new(backend, metrics.clone());
        let mut stream = service
            .read(Request::new(ReadRequest {
                resource_name: format!("blobs/{}/9", "a".repeat(64)),
                read_offset: 0,
                read_limit: 0,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(stream.next().await.unwrap().unwrap().data, b"first");
        stream
    }

    async fn until_no_open_reads(metrics: &Metrics) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while open_reads(metrics) != "0" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the read is still counted as open");
    }

    #[tokio::test]
    async fn a_stalled_read_stays_open_until_the_backend_resumes() {
        let metrics = Arc::new(Metrics::new());
        let release = Arc::new(Notify::new());
        let mut stream = stalled_read(&metrics, &release).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(open_reads(&metrics), "1");

        release.notify_one();
        assert_eq!(stream.next().await.unwrap().unwrap().data, b"rest");
        assert!(stream.next().await.is_none());
        until_no_open_reads(&metrics).await;
    }

    #[tokio::test]
    async fn a_client_that_leaves_a_stalled_read_releases_it() {
        let metrics = Arc::new(Metrics::new());
        let release = Arc::new(Notify::new());
        let stream = stalled_read(&metrics, &release).await;
        assert_eq!(open_reads(&metrics), "1");

        drop(stream);
        until_no_open_reads(&metrics).await;
    }

    #[test]
    fn a_negative_or_huge_size_neither_wraps_nor_overflows_the_upload_limit() {
        let negative = "uploads/u/compressed-blobs/zstd/abababababababababababababababababababababababababababababababab/-2000".to_string();
        assert_eq!(
            resource_digest(&negative).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            max_upload_bytes(Compressor::Zstd, i64::MAX),
            i64::MAX,
            "saturates instead of wrapping"
        );
        assert_eq!(
            max_upload_bytes(Compressor::Identity, 1000),
            1000 * MAX_UPLOAD_OVERRUN_FACTOR
        );
    }

    #[test]
    fn a_read_window_outside_the_blob_is_rejected() {
        assert_eq!(read_window(0, 0, 10).unwrap(), (0, None));
        assert_eq!(read_window(4, 3, 10).unwrap(), (4, Some(3)));
        assert_eq!(read_window(10, 0, 10).unwrap(), (10, None));
        assert_eq!(
            read_window(-1, 0, 10).unwrap_err().code(),
            tonic::Code::OutOfRange
        );
        assert_eq!(
            read_window(11, 0, 10).unwrap_err().code(),
            tonic::Code::OutOfRange
        );
        assert_eq!(
            read_window(0, -1, 10).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }
}
